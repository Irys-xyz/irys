//! Consecutive segment range proofs (spec §5, §9).

use proptest::prelude::*;

use super::strategies;
use super::{chunk_root_item, verify_chunk_root_range, verify_segment, verify_segment_range};
use crate::error::{ProofError, SizeError, VerifyError};
use crate::geometry::SubtreeHeight;
use crate::hash::{chunk_leaf, data_commitment, empty, leaf, node};
use crate::range::{
    boundary_hash_count, chunk_range_part_len, in_chunk_boundary_len, validate_segment_range,
};
use crate::shape::climb;
use crate::types::{CHUNK_ROOT_ITEM_SIZE, DataCommitment, DataRoot, NodeHash};
use crate::{
    DataPath, DataTree, Geometry, HASH_SIZE, MAX_CHUNK_COUNT, chunk_root_range_proof, depth,
    segment_range_proof_from_chunk_proofs, segment_range_proof_from_chunk_range_part,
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
fn one_segment_range_proof_is_the_segment_proof_without_the_index() {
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
        let range_proof = tree.segment_range_proof(global, 1, chunk, chunk).unwrap();
        let segment_proof = tree
            .segment_proof(chunk_index, segment_index, chunk)
            .unwrap();
        let embedded = u16::try_from(segment_index).unwrap().to_be_bytes();
        assert_eq!(
            &segment_proof[..size_of::<u16>()],
            &embedded,
            "global segment {global}"
        );
        assert_eq!(
            &segment_proof[size_of::<u16>()..],
            range_proof.as_bytes(),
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
        for byte_index in 0..proof.len() {
            let mut changed_proof = proof.clone().into_bytes();
            changed_proof[byte_index] ^= 1;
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
        Err(VerifyError::ChunkRootMismatch)
    );

    for byte_index in 0..proof.len() {
        let mut flipped = proof.clone().into_bytes();
        flipped[byte_index] ^= 1;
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
fn stored_chunk_paths_make_the_full_tree_proof_for_every_range() {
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
                let chunk_paths = stored_paths(&tree, first_index, last_index + 1);
                let from_paths = segment_range_proof_from_chunk_proofs(
                    &geometry,
                    &tree.data_commitment(),
                    tree.data_size(),
                    first,
                    count,
                    &chunk_paths,
                    first_bytes,
                    last_bytes,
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
    // 5 TiB at the mainnet chunk size. Counting boundary siblings by walking
    // every chunk would visit 20,971,520 interiors that add nothing. The v2
    // part also carries one chunk-root item per covered chunk. That item list
    // is the format. The boundary walk stays on the two ends.
    let chunk_count: u32 = 20_971_520;
    let data_size = u64::from(chunk_count) * geometry.chunk_size();
    let segment_count = data_size / geometry.segment_size();
    let first = 1_u64;
    let count = segment_count - 2;
    let range = validate_segment_range(&geometry, data_size, first, count).unwrap();
    let width = geometry.segments_per_chunk();
    let first_chunk = range.first_chunk(&geometry);
    let last_chunk = range.last_chunk(&geometry);
    let (first_start, first_end) = range.in_chunk(&geometry, first_chunk);
    let (last_start, last_end) = range.in_chunk(&geometry, last_chunk);
    let in_chunk_hashes = boundary_hash_count(first_start, first_end, width)
        + boundary_hash_count(last_start, last_end, width);
    assert_eq!(
        in_chunk_boundary_len(&geometry, range),
        in_chunk_hashes * HASH_SIZE
    );
    let chunk_boundary = boundary_hash_count(first_chunk, last_chunk + 1, chunk_count);
    let chunks = range.chunks(&geometry);
    let part = chunk_range_part_len(chunk_count, chunks).unwrap();
    let items = usize::try_from(chunks.end - chunks.start).unwrap() * CHUNK_ROOT_ITEM_SIZE;
    assert_eq!(part, items + chunk_boundary * HASH_SIZE);
    assert!(last_chunk - first_chunk > 1_000_000);
    assert!(
        in_chunk_hashes + chunk_boundary < 128,
        "a span of {chunk_count} chunks counted {} boundary siblings",
        in_chunk_hashes + chunk_boundary
    );
}

#[test]
fn stored_chunk_path_builder_rejects_changed_bytes_and_paths() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let (first, count) = (3, 7);
    let (first_bytes, last_bytes) = range_chunk_bytes(&geometry, &data, first, count);
    let paths = stored_paths(&tree, 0, 3);
    let build = |paths: &[DataPath], first_bytes: &[u8], last_bytes: &[u8]| {
        segment_range_proof_from_chunk_proofs(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            first,
            count,
            paths,
            first_bytes,
            last_bytes,
        )
    };
    build(&paths, first_bytes, last_bytes).unwrap();

    for chunk in [first_bytes, last_bytes] {
        let mut changed = chunk.to_vec();
        changed[0] ^= 1;
        let (first_bytes, last_bytes) = if chunk == first_bytes {
            (changed.as_slice(), last_bytes)
        } else {
            (first_bytes, changed.as_slice())
        };
        assert_eq!(
            build(&paths, first_bytes, last_bytes),
            Err(VerifyError::ChunkRootMismatch)
        );
    }

    // The index and the root of every path reach the result.
    for path_index in 0..paths.len() {
        for byte_index in [0, size_of::<u32>()] {
            let mut changed = paths.clone();
            let mut bytes = changed[path_index].clone().into_bytes();
            bytes[byte_index] ^= 1;
            changed[path_index] = DataPath::from_untrusted_bytes(bytes);
            assert!(
                build(&changed, first_bytes, last_bytes).is_err(),
                "path {path_index} byte {byte_index}"
            );
        }
    }
    let mut short = paths.clone();
    short[1] = DataPath::from_untrusted_bytes(paths[1][..CHUNK_ROOT_ITEM_SIZE].to_vec());
    assert!(matches!(
        build(&short, first_bytes, last_bytes),
        Err(VerifyError::InvalidProofLength { .. })
    ));

    // Exactly one path per covered chunk, in order.
    for wrong_count in [&paths[..2], &stored_paths(&tree, 0, 4)] {
        assert_eq!(
            build(wrong_count, first_bytes, last_bytes),
            Err(VerifyError::ChunkPathCountMismatch {
                expected: 3,
                actual: wrong_count.len()
            })
        );
    }
    let swapped = [paths[1].clone(), paths[0].clone(), paths[2].clone()];
    assert!(build(&swapped, first_bytes, last_bytes).is_err());
}

#[test]
fn chunk_range_part_makes_the_same_segment_range_proof() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    // One chunk, a range that crosses a chunk boundary, and the partial last segment.
    for (first, count) in [(1, 2), (3, 3), (12, 3)] {
        let (first_bytes, last_bytes) = range_chunk_bytes(&geometry, &data, first, count);
        let per_chunk = u64::from(geometry.segments_per_chunk());
        let first_chunk = u32::try_from(first / per_chunk).unwrap();
        let last_chunk = u32::try_from((first + count - 1) / per_chunk).unwrap();
        let part = tree
            .chunk_root_range_proof(first_chunk, last_chunk - first_chunk + 1)
            .unwrap();
        let from_part = segment_range_proof_from_chunk_range_part(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            first,
            count,
            &part,
            first_bytes,
            last_bytes,
        )
        .unwrap();
        let from_tree = tree
            .segment_range_proof(first, count, first_bytes, last_bytes)
            .unwrap();
        assert_eq!(from_part, from_tree, "first={first} count={count}");
        let bytes = range_bytes(&geometry, &data, first, count);
        assert!(
            verify_segment_range(
                &geometry,
                &tree.data_commitment(),
                tree.data_size(),
                first,
                bytes,
                &from_part,
            )
            .is_ok()
        );
    }
}

#[test]
fn chunk_range_part_segment_proof_rejects_a_wrong_end_chunk_and_a_changed_part() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let (first, count) = (3_u64, 3_u64);
    let (first_bytes, last_bytes) = range_chunk_bytes(&geometry, &data, first, count);
    let part = tree.chunk_root_range_proof(0, 2).unwrap();
    let mut wrong_last = last_bytes.to_vec();
    wrong_last[0] ^= 1;
    assert_eq!(
        segment_range_proof_from_chunk_range_part(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            first,
            count,
            &part,
            first_bytes,
            &wrong_last,
        ),
        Err(VerifyError::ChunkRootMismatch)
    );
    let part = part.into_bytes();
    let items = 2 * CHUNK_ROOT_ITEM_SIZE;
    assert!(part.len() > items);
    assert_eq!((part.len() - items) % HASH_SIZE, 0);
    let mut changed = part.clone();
    changed[part.len() - HASH_SIZE] ^= 1;
    assert_eq!(
        segment_range_proof_from_chunk_range_part(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            first,
            count,
            &changed,
            first_bytes,
            last_bytes,
        ),
        Err(VerifyError::CommitmentMismatch)
    );
    let mut wider = part.clone();
    wider.push(0);
    assert_eq!(
        segment_range_proof_from_chunk_range_part(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            first,
            count,
            &wider,
            first_bytes,
            last_bytes,
        ),
        Err(VerifyError::InvalidProofLength {
            expected: part.len(),
            actual: wider.len(),
        })
    );
}

/// A successful build hashes one chunk once and two distinct endpoints twice.
/// Both entry points do this. Equal but wrong slices of one chunk still fail.
#[test]
fn chunk_range_part_rejects_equal_wrong_slices_of_one_chunk() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let data_size = tree.data_size();
    let one_paths = stored_paths(&tree, 0, 1);
    let one_part = tree.chunk_root_range_proof(0, 1).unwrap();
    let (one_first, one_last) = range_chunk_bytes(&geometry, &data, 0, 4);
    assert_eq!(one_first, one_last);
    let two_paths = stored_paths(&tree, 0, 2);
    let two_part = tree.chunk_root_range_proof(0, 2).unwrap();
    let (two_first, two_last) = range_chunk_bytes(&geometry, &data, 0, 8);
    assert_ne!(two_first, two_last);

    let hashes = |build: &dyn Fn()| {
        let _ = crate::chunk::take_chunk_root_calls();
        build();
        crate::chunk::take_chunk_root_calls()
    };
    assert_eq!(
        hashes(&|| {
            segment_range_proof_from_chunk_proofs(
                &geometry,
                &commitment,
                data_size,
                0,
                4,
                &one_paths,
                one_first,
                one_last,
            )
            .expect("one chunk from paths");
        }),
        1,
        "one chunk from paths is hashed once"
    );
    assert_eq!(
        hashes(&|| {
            segment_range_proof_from_chunk_range_part(
                &geometry,
                &commitment,
                data_size,
                0,
                4,
                &one_part,
                one_first,
                one_last,
            )
            .expect("one chunk from a part");
        }),
        1,
        "one chunk from a part is hashed once"
    );
    assert_eq!(
        hashes(&|| {
            segment_range_proof_from_chunk_proofs(
                &geometry,
                &commitment,
                data_size,
                0,
                8,
                &two_paths,
                two_first,
                two_last,
            )
            .expect("two chunks from paths");
        }),
        2,
        "distinct endpoints from paths are hashed twice"
    );
    assert_eq!(
        hashes(&|| {
            segment_range_proof_from_chunk_range_part(
                &geometry,
                &commitment,
                data_size,
                0,
                8,
                &two_part,
                two_first,
                two_last,
            )
            .expect("two chunks from a part");
        }),
        2,
        "distinct endpoints from a part are hashed twice"
    );

    let mut wrong = one_first.to_vec();
    wrong[0] ^= 1;
    assert_eq!(
        segment_range_proof_from_chunk_range_part(
            &geometry,
            &commitment,
            data_size,
            0,
            4,
            &one_part,
            &wrong,
            &wrong,
        ),
        Err(VerifyError::ChunkRootMismatch)
    );
}

/// A one-chunk range takes that chunk's bytes twice. Equal length is not enough.
#[test]
fn chunk_range_part_rejects_unequal_end_slices_of_one_chunk() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let (first, count) = (0_u64, 4_u64);
    let (first_bytes, last_bytes) = range_chunk_bytes(&geometry, &data, first, count);
    assert_eq!(first_bytes, last_bytes);
    let part = tree.chunk_root_range_proof(0, 1).unwrap();
    segment_range_proof_from_chunk_range_part(
        &geometry,
        &tree.data_commitment(),
        tree.data_size(),
        first,
        count,
        &part,
        first_bytes,
        last_bytes,
    )
    .expect("equal end slices");
    let mut other = last_bytes.to_vec();
    other[0] ^= 1;
    assert_eq!(other.len(), last_bytes.len());
    assert_eq!(
        segment_range_proof_from_chunk_range_part(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            first,
            count,
            &part,
            first_bytes,
            &other,
        ),
        Err(VerifyError::ChunkRootMismatch)
    );
}

#[test]
fn chunk_range_part_opens_every_root_without_bytes() {
    let geometry = Geometry::TESTING;
    for tree_chunks in 1_u32..=9 {
        let data_size = u64::from(tree_chunks) * geometry.chunk_size() - 5;
        let data = super::pattern(usize::try_from(data_size).unwrap());
        let tree = DataTree::from_bytes(geometry, &data).unwrap();
        let commitment = tree.data_commitment();
        for start in 0..tree_chunks {
            for end in start + 1..=tree_chunks {
                let count = end - start;
                let part = tree.chunk_root_range_proof(start, count).unwrap();
                let from_paths = chunk_root_range_proof(
                    &geometry,
                    &commitment,
                    data_size,
                    start,
                    &stored_paths(&tree, start, end),
                )
                .unwrap();
                assert_eq!(from_paths, part, "C={tree_chunks} [{start}, {end})");
                if count == 1 {
                    assert_eq!(part, tree.chunk_proof(start).unwrap());
                }
                let roots: Vec<NodeHash> = (start..end)
                    .map(|chunk_index| tree.chunk_root(chunk_index).unwrap())
                    .collect();
                assert_eq!(
                    verify_chunk_root_range(&geometry, &commitment, data_size, start, count, &part),
                    Ok(roots),
                    "C={tree_chunks} [{start}, {end})"
                );
                // The part does not verify for a moved or resized range.
                for (other_start, other_count) in [
                    (start + 1, count),
                    (start.wrapping_sub(1), count),
                    (start, count + 1),
                    (start, count - 1),
                ] {
                    assert!(
                        verify_chunk_root_range(
                            &geometry,
                            &commitment,
                            data_size,
                            other_start,
                            other_count,
                            &part
                        )
                        .is_err(),
                        "C={tree_chunks} [{start}, {end}) as {other_start} + {other_count}"
                    );
                }
            }
        }
    }
}

/// Returns `first` on the first call and `second` on every later call.
struct AlternatingBytes<'a> {
    first: &'a [u8],
    second: &'a [u8],
    calls: std::cell::Cell<usize>,
}

impl AsRef<[u8]> for AlternatingBytes<'_> {
    fn as_ref(&self) -> &[u8] {
        let call = self.calls.get();
        self.calls.set(call + 1);
        if call == 0 { self.first } else { self.second }
    }
}

#[test]
fn one_read_of_a_path_fixes_the_chunk_range_part() {
    let geometry = Geometry::TESTING;
    let data = super::pattern(64);
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    // The last hash is chunk 1's left sibling. A second `as_ref` flips its last byte.
    // The check uses the first read only.
    let honest = tree.chunk_proof(1).unwrap().into_bytes();
    let mut flipped = honest.clone();
    *flipped.last_mut().unwrap() ^= 1;
    let paths = [AlternatingBytes {
        first: &honest,
        second: &flipped,
        calls: std::cell::Cell::new(0),
    }];
    chunk_root_range_proof(
        &geometry,
        &tree.data_commitment(),
        tree.data_size(),
        1,
        &paths,
    )
    .expect("the first read is the path used for every check");
    assert_eq!(paths[0].calls.get(), 1);
}

#[test]
fn one_read_of_a_path_fixes_the_segment_range() {
    let geometry = Geometry::TESTING;
    let data = super::pattern(64);
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let honest = tree.chunk_proof(0).unwrap().into_bytes();
    let mut flipped = honest.clone();
    flipped[size_of::<u32>()] ^= 1;
    let paths = [AlternatingBytes {
        first: &honest,
        second: &flipped,
        calls: std::cell::Cell::new(0),
    }];
    let chunk = &data[..usize::try_from(geometry.chunk_size()).unwrap()];
    segment_range_proof_from_chunk_proofs(
        &geometry,
        &tree.data_commitment(),
        tree.data_size(),
        0,
        u64::from(geometry.segments_per_chunk()),
        &paths,
        chunk,
        chunk,
    )
    .expect("the first read is the path used for every check");
    assert_eq!(paths[0].calls.get(), 1);
}

#[test]
fn three_chunk_slice_reads_each_input_once_and_a_rejection_reads_none() {
    let geometry = Geometry::TESTING;
    let data = super::pattern(96);
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let honest: Vec<Vec<u8>> = (0..3)
        .map(|index| tree.chunk_proof(index).unwrap().into_bytes())
        .collect();
    let flipped: Vec<Vec<u8>> = honest
        .iter()
        .map(|path| {
            let mut path = path.clone();
            *path.last_mut().unwrap() ^= 1;
            path
        })
        .collect();
    let adapters: Vec<AlternatingBytes<'_>> = honest
        .iter()
        .zip(&flipped)
        .map(|(first, second)| AlternatingBytes {
            first,
            second,
            calls: std::cell::Cell::new(0),
        })
        .collect();
    let reset = |adapters: &[AlternatingBytes<'_>]| {
        for adapter in adapters {
            adapter.calls.set(0);
        }
    };

    chunk_root_range_proof(
        &geometry,
        &tree.data_commitment(),
        tree.data_size(),
        0,
        &adapters,
    )
    .expect("three honest paths");
    assert!(
        adapters.iter().all(|adapter| adapter.calls.get() == 1),
        "one read of each chunk path"
    );

    reset(&adapters);
    let too_wide = [&adapters[0], &adapters[1], &adapters[2], &adapters[0]];
    assert!(
        chunk_root_range_proof(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            0,
            &too_wide,
        )
        .is_err(),
        "four paths pass the end of a three-chunk upload"
    );
    assert!(
        adapters.iter().all(|adapter| adapter.calls.get() == 0),
        "a range past the upload reads no path"
    );

    let (first_chunk, last_chunk) = range_chunk_bytes(&geometry, &data, 0, 12);
    reset(&adapters);
    segment_range_proof_from_chunk_proofs(
        &geometry,
        &tree.data_commitment(),
        tree.data_size(),
        0,
        12,
        &adapters,
        first_chunk,
        last_chunk,
    )
    .expect("a three-chunk segment range");
    assert!(
        adapters.iter().all(|adapter| adapter.calls.get() == 1),
        "one read of each path in the segment range"
    );

    reset(&adapters);
    assert!(matches!(
        segment_range_proof_from_chunk_proofs(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            0,
            12,
            &adapters[..2],
            first_chunk,
            last_chunk,
        ),
        Err(VerifyError::ChunkPathCountMismatch { .. })
    ));
    assert!(
        adapters.iter().all(|adapter| adapter.calls.get() == 0),
        "a short path list reads no path"
    );

    reset(&adapters);
    assert!(matches!(
        segment_range_proof_from_chunk_proofs(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            0,
            0,
            &adapters,
            first_chunk,
            last_chunk,
        ),
        Err(VerifyError::Size(SizeError::SegmentRangeOutOfRange { .. }))
    ));
    assert!(
        adapters.iter().all(|adapter| adapter.calls.get() == 0),
        "an empty segment range reads no path"
    );
}

#[test]
fn one_chunk_segment_range_proof_hashes_the_chunk_once() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..64).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let first = chunk_bytes(&geometry, &data, 0);
    let last = chunk_bytes(&geometry, &data, 1);
    let per_chunk = u64::from(geometry.segments_per_chunk());

    let _ = crate::chunk::take_chunk_root_calls();
    tree.segment_range_proof(0, per_chunk * 2, first, last)
        .unwrap();
    assert_eq!(
        crate::chunk::take_chunk_root_calls(),
        2,
        "each end chunk is hashed"
    );

    let _ = crate::chunk::take_chunk_root_calls();
    tree.segment_range_proof(0, 1, first, first).unwrap();
    assert_eq!(
        crate::chunk::take_chunk_root_calls(),
        1,
        "a one-chunk range hashes that chunk once"
    );
}

#[test]
fn chunk_range_part_rejects_bad_indexes_roots_and_lengths() {
    let geometry = Geometry::TESTING;
    let data = super::pattern(6 * 32);
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let check =
        |part: &[u8]| verify_chunk_root_range(&geometry, &commitment, tree.data_size(), 1, 3, part);
    let part = tree.chunk_root_range_proof(1, 3).unwrap().into_bytes();
    check(&part).unwrap();

    let mut wrong_middle_index = part.clone();
    wrong_middle_index[CHUNK_ROOT_ITEM_SIZE + 3] = 9;
    assert_eq!(
        check(&wrong_middle_index),
        Err(VerifyError::ChunkIndexMismatch {
            expected: 2,
            actual: 9
        })
    );
    let mut wrong_middle_root = part.clone();
    wrong_middle_root[CHUNK_ROOT_ITEM_SIZE + size_of::<u32>()] ^= 1;
    assert_eq!(
        check(&wrong_middle_root),
        Err(VerifyError::CommitmentMismatch)
    );
    let boundary = 3 * CHUNK_ROOT_ITEM_SIZE;
    assert_eq!(part.len(), boundary + 2 * HASH_SIZE, "left and right");
    let mut swapped_boundary = part.clone();
    swapped_boundary[boundary..].rotate_left(HASH_SIZE);
    assert_ne!(swapped_boundary, part);
    assert_eq!(
        check(&swapped_boundary),
        Err(VerifyError::CommitmentMismatch)
    );
    for length in [
        0,
        part.len() - HASH_SIZE,
        part.len() - 1,
        part.len() + HASH_SIZE,
    ] {
        let mut resized = part.clone();
        resized.resize(length, 0);
        assert_eq!(
            check(&resized),
            Err(VerifyError::InvalidProofLength {
                expected: part.len(),
                actual: length
            })
        );
    }
}

#[test]
fn range_proof_rejects_swapped_boundaries_and_a_wrong_middle_root() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..117).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    // Segments 3..=8: the last of chunk 0, all of chunk 1, the first of chunk 2.
    let (first, count) = (3, 6);
    let bytes = range_bytes(&geometry, &data, first, count);
    let (first_chunk, last_chunk) = range_chunk_bytes(&geometry, &data, first, count);
    let proof = tree
        .segment_range_proof(first, count, first_chunk, last_chunk)
        .unwrap()
        .into_bytes();
    let check = |bytes: &[u8], proof: &[u8]| {
        verify_segment_range(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            first,
            bytes,
            proof,
        )
    };
    check(bytes, &proof).unwrap();

    // `b(first)` and `b(last)` are two hashes each.
    let in_chunk = 4 * HASH_SIZE;
    assert_eq!(
        proof[in_chunk..in_chunk + size_of::<u32>()],
        0_u32.to_be_bytes()
    );
    let mut swapped = proof.clone();
    swapped[..in_chunk].rotate_left(2 * HASH_SIZE);
    assert_ne!(swapped, proof);
    assert_eq!(check(bytes, &swapped), Err(VerifyError::ChunkRootMismatch));

    let middle_root = in_chunk + CHUNK_ROOT_ITEM_SIZE + size_of::<u32>();
    let mut wrong_middle = proof.clone();
    wrong_middle[middle_root] ^= 1;
    assert_eq!(
        check(bytes, &wrong_middle),
        Err(VerifyError::CommitmentMismatch)
    );

    // Wrong bytes and a wrong part together: the part is checked first.
    let mut wrong_bytes = bytes.to_vec();
    wrong_bytes[0] ^= 1;
    assert_eq!(
        check(&wrong_bytes, &proof),
        Err(VerifyError::ChunkRootMismatch)
    );
    assert_eq!(
        check(&wrong_bytes, &wrong_middle),
        Err(VerifyError::CommitmentMismatch)
    );

    // The part and the in-chunk hashes in the other order.
    let mut reordered = proof;
    reordered.rotate_left(in_chunk);
    assert!(check(bytes, &reordered).is_err());
}

#[test]
fn segments_of_one_chunk_verify_under_one_opened_root() {
    let geometry = Geometry::TESTING;
    let data = super::pattern(117);
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    for (chunk, chunk_index) in data.chunks(32).zip(0_u32..) {
        let path = tree.chunk_proof(chunk_index).unwrap();
        let root = crate::verify_chunk_root(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            chunk_index,
            &path,
        )
        .unwrap();
        for segment_index in 0..geometry.segments_per_chunk() {
            let siblings = crate::segment_in_chunk_siblings(
                &geometry,
                tree.data_size(),
                chunk_index,
                segment_index,
                chunk,
            )
            .unwrap();
            let embedded = u16::try_from(segment_index).unwrap().to_be_bytes();
            let mut segment_proof = embedded.to_vec();
            segment_proof.extend(siblings.clone().into_bytes());
            segment_proof.extend_from_slice(&path);
            assert_eq!(
                segment_proof,
                tree.segment_proof(chunk_index, segment_index, chunk)
                    .unwrap()
                    .into_bytes()
            );
            let start = (usize::try_from(segment_index).unwrap() * 8).min(chunk.len());
            let segment = &chunk[start..(start + 8).min(chunk.len())];
            let check = |root: &NodeHash, segment: &[u8], siblings: &[u8]| {
                crate::verify_segment_in_chunk(
                    &geometry,
                    root,
                    tree.data_size(),
                    chunk_index,
                    segment_index,
                    segment,
                    siblings,
                )
            };
            check(&root, segment, &siblings).unwrap();
            assert_eq!(
                check(&NodeHash::from([7; HASH_SIZE]), segment, &siblings),
                Err(VerifyError::ChunkRootMismatch)
            );
            assert_eq!(
                check(&root, segment, &siblings[..HASH_SIZE]),
                Err(VerifyError::InvalidProofLength {
                    expected: 2 * HASH_SIZE,
                    actual: HASH_SIZE
                })
            );
        }
    }
}

/// 20 bytes in testing geometry: one chunk, three data segments, one empty leaf.
fn partial_last_chunk() -> (Geometry, DataTree, Vec<u8>) {
    let geometry = Geometry::TESTING;
    let data = super::pattern(20);
    let tree = DataTree::from_bytes(geometry, &data).expect("20 bytes build one chunk");
    assert_eq!(tree.data_size(), 20);
    assert_eq!(geometry.chunk_count(tree.data_size()).unwrap(), 1);
    (geometry, tree, data)
}

#[test]
fn segment_in_chunk_siblings_rejects_a_chunk_index_past_the_tree() {
    let (geometry, tree, _) = partial_last_chunk();
    let full_chunk = vec![0x11; usize::try_from(geometry.chunk_size()).unwrap()];
    assert_eq!(
        crate::segment_in_chunk_siblings(&geometry, tree.data_size(), 1, 0, &full_chunk),
        Err(ProofError::Size(SizeError::ChunkIndexOutOfRange {
            chunk_index: 1,
            chunk_count: 1,
        }))
    );
}

#[test]
fn segment_in_chunk_siblings_rejects_a_segment_index_past_the_chunk() {
    let (geometry, tree, data) = partial_last_chunk();
    let segment_index = geometry.segments_per_chunk();
    assert_eq!(
        crate::segment_in_chunk_siblings(&geometry, tree.data_size(), 0, segment_index, &data),
        Err(ProofError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index,
            segments_per_chunk: geometry.segments_per_chunk(),
        }))
    );
}

#[test]
fn segment_in_chunk_siblings_rejects_short_and_long_chunk_bytes() {
    let (geometry, tree, data) = partial_last_chunk();
    let short = &data[..data.len() - 1];
    let mut long = data.clone();
    long.push(0);
    assert_eq!(
        crate::segment_in_chunk_siblings(&geometry, tree.data_size(), 0, 0, short),
        Err(ProofError::InvalidChunkLength {
            expected: 20,
            actual: 19,
        })
    );
    assert_eq!(
        crate::segment_in_chunk_siblings(&geometry, tree.data_size(), 0, 0, &long),
        Err(ProofError::InvalidChunkLength {
            expected: 20,
            actual: 21,
        })
    );
}

#[test]
fn verify_segment_in_chunk_rejects_a_chunk_index_past_the_tree() {
    let (geometry, tree, _) = partial_last_chunk();
    let root = NodeHash::from([0x5a; HASH_SIZE]);
    assert_eq!(
        crate::verify_segment_in_chunk(
            &geometry,
            &root,
            tree.data_size(),
            1,
            0,
            &[1, 2, 3, 4],
            &[],
        ),
        Err(VerifyError::Size(SizeError::ChunkIndexOutOfRange {
            chunk_index: 1,
            chunk_count: 1,
        }))
    );
}

#[test]
fn verify_segment_in_chunk_rejects_a_segment_index_past_the_chunk() {
    let (geometry, tree, _) = partial_last_chunk();
    let root = NodeHash::from([0x5a; HASH_SIZE]);
    let segment_index = geometry.segments_per_chunk();
    assert_eq!(
        crate::verify_segment_in_chunk(
            &geometry,
            &root,
            tree.data_size(),
            0,
            segment_index,
            &[1, 2, 3, 4],
            &[],
        ),
        Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index,
            segments_per_chunk: geometry.segments_per_chunk(),
        }))
    );
}

#[test]
fn verify_segment_in_chunk_rejects_short_and_long_segment_bytes() {
    let (geometry, tree, data) = partial_last_chunk();
    let root = NodeHash::from([0x5a; HASH_SIZE]);
    let short = &data[..7];
    let long = &data[..9];
    assert_eq!(
        crate::verify_segment_in_chunk(&geometry, &root, tree.data_size(), 0, 0, short, &[]),
        Err(VerifyError::InvalidSegmentLength {
            expected: 8,
            actual: 7,
        })
    );
    assert_eq!(
        crate::verify_segment_in_chunk(&geometry, &root, tree.data_size(), 0, 0, long, &[]),
        Err(VerifyError::InvalidSegmentLength {
            expected: 8,
            actual: 9,
        })
    );
}

#[test]
fn verify_segment_in_chunk_rejects_a_filled_sibling_where_empty_is_required() {
    let (geometry, tree, data) = partial_last_chunk();
    let path = tree.chunk_proof(0).unwrap();
    let root = crate::verify_chunk_root(
        &geometry,
        &tree.data_commitment(),
        tree.data_size(),
        0,
        &path,
    )
    .unwrap();
    // Segment 2 is the last data segment. Its level-0 sibling is leaf 3, past the data.
    let segment_index = 2;
    let level = 0_u32;
    let data_segments = 3_u32;
    let sibling_start = (segment_index ^ 1) << level;
    assert!(
        sibling_start >= data_segments,
        "the level-0 sibling must be empty(0)"
    );
    let siblings =
        crate::segment_in_chunk_siblings(&geometry, tree.data_size(), 0, segment_index, &data)
            .unwrap();
    let segment = &data[16..20];
    crate::verify_segment_in_chunk(
        &geometry,
        &root,
        tree.data_size(),
        0,
        segment_index,
        segment,
        &siblings,
    )
    .unwrap();
    let mut filled = siblings.into_bytes();
    let offset = usize::try_from(level).unwrap() * HASH_SIZE;
    filled[offset] ^= 0xff;
    assert_eq!(
        crate::verify_segment_in_chunk(
            &geometry,
            &root,
            tree.data_size(),
            0,
            segment_index,
            segment,
            &filled,
        ),
        Err(VerifyError::CommitmentMismatch)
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
fn one_chunk_paths_reject_unequal_endpoint_bytes() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..64).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let chunk = chunk_bytes(&geometry, &data, 0);
    let mut different = chunk.to_vec();
    different[0] ^= 1;
    let path = tree.chunk_proof(0).unwrap();
    assert_eq!(
        segment_range_proof_from_chunk_proofs(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            1,
            2,
            &[path],
            chunk,
            &different,
        ),
        Err(VerifyError::ChunkRootMismatch)
    );
}

#[test]
fn unequal_endpoint_bytes_fail_before_a_truncated_path() {
    let geometry = Geometry::TESTING;
    let data: Vec<u8> = (0..64).map(|value| value as u8).collect();
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let chunk = chunk_bytes(&geometry, &data, 0);
    let mut different = chunk.to_vec();
    different[0] ^= 1;
    assert_eq!(different.len(), chunk.len());
    assert_ne!(different.as_slice(), chunk);
    let mut truncated = tree.chunk_proof(0).unwrap().into_bytes();
    truncated.pop();
    assert_eq!(
        segment_range_proof_from_chunk_proofs(
            &geometry,
            &tree.data_commitment(),
            tree.data_size(),
            1,
            2,
            &[DataPath::from_untrusted_bytes(truncated)],
            chunk,
            &different,
        ),
        Err(VerifyError::ChunkRootMismatch)
    );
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
    let path_start = 2 * HASH_SIZE;
    let siblings_start = path_start + CHUNK_ROOT_ITEM_SIZE;
    proof[path_start..siblings_start].copy_from_slice(&chunk_root_item(3, &root));
    let climbed = climb(
        chunk_leaf(3, &root),
        3,
        tree.chunk_count(),
        &proof[siblings_start..],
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

    proof.extend(chunk_root_item(chunk_index, &nodes[0]));
    let chunk_leaf = chunk_leaf(chunk_index, &nodes[0]);
    let chunk_sibling_count = depth(chunk_index, chunk_count).unwrap();
    let mut chunk_siblings = Vec::new();
    for sibling_index in 0..chunk_sibling_count {
        let sibling = NodeHash::from([u8::try_from(sibling_index + 97).unwrap(); HASH_SIZE]);
        proof.extend_from_slice(sibling.as_bytes());
        chunk_siblings.extend_from_slice(sibling.as_bytes());
    }
    let root = climb(chunk_leaf, chunk_index, chunk_count, &chunk_siblings).unwrap();
    let root = DataRoot::from_hash(root);
    let commitment = data_commitment(geometry, &root, data_size);
    (first_segment, bytes, proof, commitment)
}

/// Stored paths of chunks `[start, end)`.
fn stored_paths(tree: &DataTree, start: u32, end: u32) -> Vec<DataPath> {
    (start..end)
        .map(|chunk_index| tree.chunk_proof(chunk_index).unwrap())
        .collect()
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
    // A one-segment range proof is the single-segment proof without `be16(s)`.
    let mut segment_proof = u16::try_from(segment_index).unwrap().to_be_bytes().to_vec();
    segment_proof.extend_from_slice(proof);
    let segment = verify_segment(
        geometry,
        commitment,
        data_size,
        chunk_index,
        segment_index,
        bytes,
        &segment_proof,
    );
    assert_eq!(
        range.is_ok(),
        segment.is_ok(),
        "global segment {global}: range={range:?}, segment={segment:?}"
    );
}
