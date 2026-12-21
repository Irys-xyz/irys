//! Rejected proofs (spec §5, §6, §10). Length checks run before any hash.

use super::pattern;
use super::{verify_chunk, verify_chunk_root, verify_segment};
use crate::DataTree;
use crate::chunk::chunk_root;
use crate::error::{SizeError, VerifyError};
use crate::geometry::Geometry;
use crate::hash::{self, chunk_leaf, leaf, node};
use crate::shape::{climb, depth};
use crate::types::{CHUNK_ROOT_ITEM_SIZE, HASH_SIZE, NodeHash, SEGMENT_INDEX_LEN};
use crate::verify::verify_size;

#[test]
fn range_checks_fail_before_hashing() {
    let geometry = Geometry::TESTING;
    let data_size = geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let max_data_size = geometry.max_data_size();

    assert_eq!(
        verify_chunk(&geometry, &commitment, 0, 0, &data, &[]).unwrap_err(),
        VerifyError::Size(SizeError::DataSizeOutOfRange {
            data_size: 0,
            max_data_size
        })
    );
    assert_eq!(
        verify_segment(&geometry, &commitment, 0, 0, 0, &[], &[]).unwrap_err(),
        VerifyError::Size(SizeError::DataSizeOutOfRange {
            data_size: 0,
            max_data_size
        })
    );
    assert_eq!(
        verify_chunk(&geometry, &commitment, max_data_size + 1, 0, &data, &[]).unwrap_err(),
        VerifyError::Size(SizeError::DataSizeOutOfRange {
            data_size: max_data_size + 1,
            max_data_size
        })
    );
    // `C = 1`, so index 1 is past the tree. The proof is not hashed.
    assert_eq!(
        verify_chunk(&geometry, &commitment, data_size, 1, &data, &[]).unwrap_err(),
        VerifyError::Size(SizeError::ChunkIndexOutOfRange {
            chunk_index: 1,
            chunk_count: 1
        })
    );
    assert_eq!(
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            0,
            geometry.segments_per_chunk(),
            &[],
            &[]
        )
        .unwrap_err(),
        VerifyError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index: geometry.segments_per_chunk(),
            segments_per_chunk: geometry.segments_per_chunk()
        })
    );
}

#[test]
fn proof_length_is_checked_before_hashing() {
    let geometry = Geometry::TESTING;
    let chunk_bytes = testing_chunk_bytes();
    // Three full chunks: `depth(0, 3) = 2` (spec §5).
    let data_size = 3 * geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let chunk = data[..chunk_bytes].to_vec();
    let proof = tree.chunk_proof(0).unwrap();
    assert_eq!(depth(0, 3), Some(2));
    // The index, the chunk root, and two siblings (spec §5).
    let expected = CHUNK_ROOT_ITEM_SIZE + 2 * HASH_SIZE;
    assert_eq!(proof.len(), expected);
    verify_chunk(&geometry, &commitment, data_size, 0, &chunk, &proof).unwrap();

    let mut too_long = proof.clone().into_bytes();
    too_long.extend_from_slice(&[0_u8; HASH_SIZE]);
    assert_eq!(
        verify_chunk(&geometry, &commitment, data_size, 0, &chunk, &too_long).unwrap_err(),
        VerifyError::InvalidProofLength {
            expected,
            actual: expected + HASH_SIZE
        }
    );
    // One sibling too short.
    assert_eq!(
        verify_chunk(
            &geometry,
            &commitment,
            data_size,
            0,
            &chunk,
            &proof[..proof.len() - HASH_SIZE]
        )
        .unwrap_err(),
        VerifyError::InvalidProofLength {
            expected,
            actual: expected - HASH_SIZE
        }
    );
    // A multiple of 32 is the length of an obsolete path: siblings and one more hash.
    // It is never `4 mod 32`, so no length of that form is accepted.
    for actual in [expected + 1, 3 * HASH_SIZE, 4 * HASH_SIZE] {
        let mut not_aligned = proof.clone().into_bytes();
        not_aligned.resize(actual, 0);
        assert_ne!(actual % HASH_SIZE, 4);
        assert_eq!(
            verify_chunk(&geometry, &commitment, data_size, 0, &chunk, &not_aligned).unwrap_err(),
            VerifyError::InvalidProofLength { expected, actual }
        );
        assert_eq!(
            verify_chunk_root(&geometry, &commitment, data_size, 0, &not_aligned).unwrap_err(),
            VerifyError::InvalidProofLength { expected, actual }
        );
    }

    // `C = 2`: the path has the index, the chunk root, and one sibling.
    let data_size = 2 * geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let chunk = data[..chunk_bytes].to_vec();
    assert_eq!(depth(0, 2), Some(1));
    assert_eq!(
        verify_chunk(
            &geometry,
            &tree.data_commitment(),
            data_size,
            0,
            &chunk,
            &[]
        )
        .unwrap_err(),
        VerifyError::InvalidProofLength {
            expected: CHUNK_ROOT_ITEM_SIZE + HASH_SIZE,
            actual: 0
        }
    );
}

#[test]
fn an_empty_proof_is_rejected_for_one_chunk() {
    // `C = 1`: the chunk path is `be32(0) ‖ R_0`, with no sibling (spec §5).
    let geometry = Geometry::TESTING;
    let data_size = geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let proof = tree.chunk_proof(0).unwrap();
    assert_eq!(proof.len(), CHUNK_ROOT_ITEM_SIZE);
    assert_eq!(depth(0, 1), Some(0));
    verify_chunk(
        &geometry,
        &tree.data_commitment(),
        data_size,
        0,
        &data,
        &proof,
    )
    .unwrap();
    assert_eq!(
        verify_chunk(&geometry, &tree.data_commitment(), data_size, 0, &data, &[]).unwrap_err(),
        VerifyError::InvalidProofLength {
            expected: CHUNK_ROOT_ITEM_SIZE,
            actual: 0
        }
    );
    let segment = &data[..testing_segment_bytes()];
    let segment_proof = tree.segment_proof(0, 0, &data).unwrap();
    assert_eq!(
        segment_proof.len(),
        SEGMENT_INDEX_LEN
            + usize::try_from(geometry.height()).unwrap() * HASH_SIZE
            + CHUNK_ROOT_ITEM_SIZE
    );
    assert_eq!(
        verify_segment(
            &geometry,
            &tree.data_commitment(),
            data_size,
            0,
            0,
            segment,
            &[]
        )
        .unwrap_err(),
        VerifyError::InvalidProofLength {
            expected: segment_proof.len(),
            actual: 0
        }
    );
}

#[test]
fn a_single_segment_proof_starts_with_be16_segment_index() {
    let geometry = Geometry::TESTING;
    let data = pattern(testing_chunk_bytes());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let segment_index = 1_u32;
    let proof = tree.segment_proof(0, segment_index, &data).unwrap();
    let embedded = u16::try_from(segment_index).unwrap().to_be_bytes();
    assert_eq!(&proof[..size_of::<u16>()], &embedded);
    let height = usize::try_from(geometry.height()).unwrap();
    let chunk_proof = tree.chunk_proof(0).unwrap();
    assert_eq!(
        proof.len(),
        size_of::<u16>() + height * HASH_SIZE + chunk_proof.len()
    );
    assert_eq!(
        &proof[size_of::<u16>() + height * HASH_SIZE..],
        chunk_proof.as_bytes()
    );
}

#[test]
fn a_flipped_segment_index_and_a_wrong_proof_length_are_rejected() {
    let geometry = Geometry::TESTING;
    let data = pattern(testing_chunk_bytes());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let data_size = geometry.chunk_size();
    let segment = &data[..testing_segment_bytes()];
    let proof = tree.segment_proof(0, 0, &data).unwrap().into_bytes();

    // A short segment fails before the proof is read.
    assert_eq!(
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            0,
            0,
            &segment[..segment.len() - 1],
            &proof
        )
        .unwrap_err(),
        VerifyError::InvalidSegmentLength {
            expected: u64::try_from(segment.len()).unwrap(),
            actual: u64::try_from(segment.len() - 1).unwrap(),
        }
    );

    // Low byte, bit 0: embedded 0 becomes 1, still below `segments_per_chunk`.
    let mut in_range = proof.clone();
    in_range[1] ^= 1;
    assert_eq!(
        verify_segment(&geometry, &commitment, data_size, 0, 0, segment, &in_range).unwrap_err(),
        VerifyError::SegmentIndexMismatch {
            expected: 0,
            actual: 1
        }
    );

    // High byte, bit 0: embedded 0 becomes 256, at or above `segments_per_chunk`.
    let mut out_of_range = proof.clone();
    out_of_range[0] ^= 1;
    assert_eq!(
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            0,
            0,
            segment,
            &out_of_range
        )
        .unwrap_err(),
        VerifyError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index: 256,
            segments_per_chunk: geometry.segments_per_chunk(),
        })
    );

    assert_eq!(
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            0,
            0,
            segment,
            &proof[..proof.len() - 1]
        )
        .unwrap_err(),
        VerifyError::InvalidProofLength {
            expected: proof.len(),
            actual: proof.len() - 1,
        }
    );
    let mut extra = proof;
    extra.push(0);
    assert_eq!(
        verify_segment(&geometry, &commitment, data_size, 0, 0, segment, &extra).unwrap_err(),
        VerifyError::InvalidProofLength {
            expected: extra.len() - 1,
            actual: extra.len(),
        }
    );
}

#[test]
fn identical_adjacent_zero_segments_verify_only_at_the_embedded_index() {
    let geometry = Geometry::TESTING;
    let data = vec![0_u8; testing_chunk_bytes()];
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let data_size = geometry.chunk_size();
    let zeros = &data[..testing_segment_bytes()];
    let proof_0 = tree.segment_proof(0, 0, &data).unwrap();
    let proof_1 = tree.segment_proof(0, 1, &data).unwrap();

    verify_segment(&geometry, &commitment, data_size, 0, 0, zeros, &proof_0).unwrap();
    verify_segment(&geometry, &commitment, data_size, 0, 1, zeros, &proof_1).unwrap();
    assert_eq!(
        verify_segment(&geometry, &commitment, data_size, 0, 1, zeros, &proof_0).unwrap_err(),
        VerifyError::SegmentIndexMismatch {
            expected: 1,
            actual: 0
        }
    );
    assert_eq!(
        verify_segment(&geometry, &commitment, data_size, 0, 0, zeros, &proof_1).unwrap_err(),
        VerifyError::SegmentIndexMismatch {
            expected: 0,
            actual: 1
        }
    );
}

#[test]
fn bytes_free_path_proves_the_count_and_not_the_size() {
    // spec §5, §9: the commitment is re-derived for a claimed size. A path with no
    // bytes opens for each size with the same chunk count. The bytes of the last
    // chunk reject every size but the true one.
    let geometry = Geometry::TESTING;
    let chunk_bytes = testing_chunk_bytes();
    let data_size = 2 * geometry.chunk_size() + 5;
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let last_index = tree.chunk_count() - 1;
    let last_chunk = &data[2 * chunk_bytes..];
    let path = tree.chunk_proof(last_index).unwrap();
    let last_root = chunk_root(&geometry, last_chunk).unwrap();

    for claimed in 1..=5 * geometry.chunk_size() {
        let rederived = hash::data_commitment(&geometry, &tree.data_root(), claimed);
        let same_count = geometry.chunk_count(claimed).unwrap() == tree.chunk_count();
        let opened = verify_chunk_root(&geometry, &rederived, claimed, last_index, &path);
        if same_count {
            assert_eq!(opened, Ok(last_root), "n' = {claimed}");
        } else {
            assert!(opened.is_err(), "n' = {claimed}");
        }
        let with_bytes = verify_chunk(
            &geometry, &rederived, claimed, last_index, last_chunk, &path,
        );
        assert_eq!(with_bytes.is_ok(), claimed == data_size, "n' = {claimed}");
        // The anchored commitment binds the exact size with no bytes.
        assert_eq!(
            verify_chunk_root(
                &geometry,
                &tree.data_commitment(),
                claimed,
                last_index,
                &path
            )
            .is_ok(),
            claimed == data_size,
            "n' = {claimed}"
        );
    }
}

/// A path of a chunk that is not the last does not prove the count `c + 1`.
/// `C = 3`: chunk 0 is 100 bytes and `C' = 1` expects 36; chunk 1 is 100 bytes
/// and `C' = 2` expects 68.
#[test]
fn a_path_of_a_chunk_that_is_not_the_last_fails_when_the_claimed_count_is_one_higher() {
    let geometry = Geometry::TESTING;
    let data_size = 3 * geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let path0 = tree.chunk_proof(0).unwrap();
    let path1 = tree.chunk_proof(1).unwrap();
    assert_eq!(path0.as_bytes().len(), CHUNK_ROOT_ITEM_SIZE + 2 * HASH_SIZE);
    assert_eq!(path1.as_bytes().len(), CHUNK_ROOT_ITEM_SIZE + 2 * HASH_SIZE);

    let one_chunk = geometry.chunk_size();
    let rederived = hash::data_commitment(&geometry, &tree.data_root(), one_chunk);
    assert!(
        verify_chunk_root(&geometry, &rederived, one_chunk, 0, &path0).is_err(),
        "chunk 0 claimed as the only chunk"
    );

    let two_chunks = 2 * geometry.chunk_size();
    let rederived = hash::data_commitment(&geometry, &tree.data_root(), two_chunks);
    assert!(
        verify_chunk_root(&geometry, &rederived, two_chunks, 1, &path1).is_err(),
        "chunk 1 claimed as the last of two"
    );
}

#[test]
fn chunk_path_opens_the_root_without_bytes() {
    let geometry = Geometry::TESTING;
    let chunk_bytes = testing_chunk_bytes();
    for chunk_count in 1_u64..=9 {
        let data_size = chunk_count * geometry.chunk_size() - 3;
        let data = pattern(usize::try_from(data_size).unwrap());
        let tree = DataTree::from_bytes(geometry, &data).unwrap();
        for (chunk, chunk_index) in data.chunks(chunk_bytes).zip(0_u32..) {
            let path = tree.chunk_proof(chunk_index).unwrap();
            let root = chunk_root(&geometry, chunk).unwrap();
            assert_eq!(
                verify_chunk_root(
                    &geometry,
                    &tree.data_commitment(),
                    data_size,
                    chunk_index,
                    &path
                ),
                Ok(root),
                "C = {chunk_count} c = {chunk_index}"
            );
            assert_eq!(tree.chunk_root(chunk_index).unwrap(), root);
        }
    }
}

#[test]
fn verify_chunk_rejects_a_bad_path_before_it_hashes_the_bytes() {
    // Wrong bytes and a wrong path together. The error names the path, so the
    // path check ran first (spec §5). Wrong bytes alone give `ChunkRootMismatch`.
    let geometry = Geometry::TESTING;
    let data_size = 3 * geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let wrong_bytes = vec![0xEE; testing_chunk_bytes()];
    let path = tree.chunk_proof(1).unwrap().into_bytes();
    let check = |path: &[u8]| {
        verify_chunk(&geometry, &commitment, data_size, 1, &wrong_bytes, path).unwrap_err()
    };
    assert_eq!(check(&path), VerifyError::ChunkRootMismatch);
    let mut wrong_sibling = path.clone();
    *wrong_sibling.last_mut().unwrap() ^= 1;
    assert_eq!(check(&wrong_sibling), VerifyError::CommitmentMismatch);
    let mut wrong_index = path;
    wrong_index[..size_of::<u32>()].copy_from_slice(&2_u32.to_be_bytes());
    assert_eq!(
        check(&wrong_index),
        VerifyError::ChunkIndexMismatch {
            expected: 1,
            actual: 2
        }
    );

    // The same order for a segment.
    let segment_proof = tree.segment_proof(1, 0, chunk_of(&data, 1)).unwrap();
    let wrong_segment = vec![0xEE; testing_segment_bytes()];
    let check = |proof: &[u8]| {
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            1,
            0,
            &wrong_segment,
            proof,
        )
        .unwrap_err()
    };
    assert_eq!(check(&segment_proof), VerifyError::ChunkRootMismatch);
    let mut wrong_sibling = segment_proof.into_bytes();
    *wrong_sibling.last_mut().unwrap() ^= 1;
    assert_eq!(check(&wrong_sibling), VerifyError::CommitmentMismatch);
}

#[test]
fn a_wrong_chunk_root_or_geometry_is_rejected() {
    let geometry = Geometry::TESTING;
    let data_size = 3 * geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let path = tree.chunk_proof(0).unwrap();

    // The root of another chunk, with the bytes that hash to it.
    let mut swapped = path.clone().into_bytes();
    swapped[size_of::<u32>()..CHUNK_ROOT_ITEM_SIZE]
        .copy_from_slice(tree.chunk_root(1).unwrap().as_bytes());
    assert_eq!(
        verify_chunk(
            &geometry,
            &commitment,
            data_size,
            0,
            chunk_of(&data, 1),
            &swapped
        ),
        Err(VerifyError::CommitmentMismatch)
    );

    // The same chunk count under another geometry. The anchored commitment rejects it.
    let same_count = Geometry::new(32, 2).unwrap();
    assert_eq!(
        verify_chunk_root(&same_count, &commitment, data_size, 0, &path),
        Err(VerifyError::CommitmentMismatch)
    );
    // A commitment that the caller derives from that geometry accepts the path:
    // only the bytes reject it (spec §9).
    let derived = hash::data_commitment(&same_count, &tree.data_root(), data_size);
    verify_chunk_root(&same_count, &derived, data_size, 0, &path).unwrap();
    assert_eq!(
        verify_chunk(
            &same_count,
            &derived,
            data_size,
            0,
            chunk_of(&data, 0),
            &path
        ),
        Err(VerifyError::ChunkRootMismatch)
    );
    // Another chunk count changes the path length.
    let other_count = Geometry::new(64, 4).unwrap();
    let derived = hash::data_commitment(&other_count, &tree.data_root(), data_size);
    assert_eq!(
        verify_chunk_root(&other_count, &derived, data_size, 0, &path),
        Err(VerifyError::InvalidProofLength {
            expected: CHUNK_ROOT_ITEM_SIZE + HASH_SIZE,
            actual: CHUNK_ROOT_ITEM_SIZE + 2 * HASH_SIZE,
        })
    );
}

#[test]
fn byte_length_is_checked_before_hashing() {
    let geometry = Geometry::TESTING;
    let data_size = geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let proof = tree.chunk_proof(0).unwrap();
    let short_chunk = usize::try_from(data_size - 1).unwrap();
    assert_eq!(
        verify_chunk(
            &geometry,
            &commitment,
            data_size,
            0,
            &data[..short_chunk],
            &proof
        )
        .unwrap_err(),
        VerifyError::InvalidChunkLength {
            expected: data_size,
            actual: data_size - 1
        }
    );
    let mut extra = data.clone();
    extra.push(0);
    assert_eq!(
        verify_chunk(&geometry, &commitment, data_size, 0, &extra, &proof).unwrap_err(),
        VerifyError::InvalidChunkLength {
            expected: data_size,
            actual: data_size + 1
        }
    );

    let segment_bytes = testing_segment_bytes();
    let segment_proof = tree.segment_proof(0, 0, &data).unwrap();
    let segment = &data[..segment_bytes];
    assert_eq!(
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            0,
            0,
            &segment[..segment_bytes - 1],
            &segment_proof
        )
        .unwrap_err(),
        VerifyError::InvalidSegmentLength {
            expected: geometry.segment_size(),
            actual: geometry.segment_size() - 1
        }
    );
    assert_eq!(
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            0,
            0,
            &data[..segment_bytes + 1],
            &segment_proof
        )
        .unwrap_err(),
        VerifyError::InvalidSegmentLength {
            expected: geometry.segment_size(),
            actual: geometry.segment_size() + 1
        }
    );
}

#[test]
fn zero_padding_is_rejected_and_hashes_differ() {
    // `n = chunk_size + 1`: the last chunk is one byte. Padding must not reach the hasher.
    let geometry = Geometry::TESTING;
    let chunk_bytes = testing_chunk_bytes();
    let data_size = geometry.chunk_size() + 1;
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let short = data[chunk_bytes..].to_vec();
    assert_eq!(short.len(), 1);
    let proof = tree.chunk_proof(1).unwrap();
    let mut padded_chunk = short.clone();
    padded_chunk.resize(chunk_bytes, 0);
    assert_ne!(
        chunk_root(&geometry, &short).unwrap(),
        chunk_root(&geometry, &padded_chunk).unwrap()
    );
    assert_eq!(
        verify_chunk(&geometry, &commitment, data_size, 1, &padded_chunk, &proof).unwrap_err(),
        VerifyError::InvalidChunkLength {
            expected: 1,
            actual: geometry.chunk_size()
        }
    );

    let segment_proof = tree.segment_proof(1, 0, &short).unwrap();
    let mut padded_segment = short.clone();
    padded_segment.resize(usize::try_from(geometry.segment_size()).unwrap(), 0);
    assert_ne!(leaf(&short), leaf(&padded_segment));
    assert_eq!(
        verify_segment(
            &geometry,
            &commitment,
            data_size,
            1,
            0,
            &padded_segment,
            &segment_proof
        )
        .unwrap_err(),
        VerifyError::InvalidSegmentLength {
            expected: 1,
            actual: geometry.segment_size()
        }
    );
}

#[test]
fn wrong_index_fails() {
    let geometry = Geometry::TESTING;
    let data_size = 3 * geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();
    let proof_0 = tree.chunk_proof(0).unwrap();
    let chunk_0 = chunk_of(&data, 0);
    let chunk_1 = chunk_of(&data, 1);
    verify_chunk(
        &geometry,
        &commitment,
        data_size,
        1,
        chunk_1,
        &tree.chunk_proof(1).unwrap(),
    )
    .unwrap();
    // Same proof length (`depth` is 2 for both). The path names chunk 0.
    for bytes in [chunk_0, chunk_1] {
        assert_eq!(
            verify_chunk(&geometry, &commitment, data_size, 1, bytes, &proof_0).unwrap_err(),
            VerifyError::ChunkIndexMismatch {
                expected: 1,
                actual: 0
            }
        );
    }
    // The path of chunk 0 that names chunk 1: the leaf and the directions differ.
    let mut renamed = proof_0.into_bytes();
    renamed[..size_of::<u32>()].copy_from_slice(&1_u32.to_be_bytes());
    for bytes in [chunk_0, chunk_1] {
        assert_eq!(
            verify_chunk(&geometry, &commitment, data_size, 1, bytes, &renamed).unwrap_err(),
            VerifyError::CommitmentMismatch
        );
    }
}

#[test]
fn a_wrong_data_size_with_the_same_chunk_count_is_rejected() {
    // Three full chunks and two and a half chunks are both `C = 3`. Chunk 0 is full.
    // The path length, the index and the climb match. The commitment hashes the
    // real size, so the last step rejects the claim (spec §5, §11 Q10).
    let geometry = Geometry::TESTING;
    let data_size = 3 * geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let chunk = &data[..testing_chunk_bytes()];
    let proof = tree.chunk_proof(0).unwrap();
    let wrong_data_size = 2 * geometry.chunk_size() + geometry.chunk_size() / 2;
    assert_eq!(
        geometry.chunk_count(data_size).unwrap(),
        geometry.chunk_count(wrong_data_size).unwrap()
    );
    assert_eq!(
        geometry.chunk_len(wrong_data_size, 0).unwrap(),
        geometry.chunk_size()
    );
    assert_eq!(
        verify_chunk(
            &geometry,
            &tree.data_commitment(),
            wrong_data_size,
            0,
            chunk,
            &proof
        )
        .unwrap_err(),
        VerifyError::CommitmentMismatch
    );
}

#[test]
fn wrong_size_with_another_chunk_count_rejects_the_proof_length() {
    // Right-hand chunk: `depth(2, 3) = 1`, `depth(2, 4) = 2` (spec §5).
    let geometry = Geometry::TESTING;
    let chunk_bytes = testing_chunk_bytes();
    let data_size = 3 * geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let chunk = &data[2 * chunk_bytes..3 * chunk_bytes];
    let proof = tree.chunk_proof(2).unwrap();
    assert_eq!(proof.len(), CHUNK_ROOT_ITEM_SIZE + HASH_SIZE);
    assert_eq!(depth(2, 3), Some(1));
    assert_eq!(depth(2, 4), Some(2));
    let wrong_data_size = 4 * geometry.chunk_size();
    assert_eq!(
        verify_chunk(
            &geometry,
            &tree.data_commitment(),
            wrong_data_size,
            2,
            chunk,
            &proof
        )
        .unwrap_err(),
        VerifyError::InvalidProofLength {
            expected: CHUNK_ROOT_ITEM_SIZE + 2 * HASH_SIZE,
            actual: CHUNK_ROOT_ITEM_SIZE + HASH_SIZE
        }
    );
}

#[test]
fn every_flipped_proof_bit_is_rejected() {
    let geometry = Geometry::TESTING;
    let chunk_bytes = testing_chunk_bytes();
    let segment_bytes = testing_segment_bytes();
    // Three full chunks and a half chunk, so the last chunk still has two segments.
    let data_size = 3 * geometry.chunk_size() + geometry.chunk_size() / 2;
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let commitment = tree.data_commitment();

    let chunk = &data[2 * chunk_bytes..3 * chunk_bytes];
    let chunk_proof = tree.chunk_proof(2).unwrap();
    verify_chunk(&geometry, &commitment, data_size, 2, chunk, &chunk_proof).unwrap();
    assert_every_bit_flip_mismatches(&chunk_proof, 0, 0, 0, |flipped_proof| {
        verify_chunk(&geometry, &commitment, data_size, 2, chunk, flipped_proof)
    });

    let chunk3 = &data[3 * chunk_bytes..3 * chunk_bytes + chunk_bytes / 2];
    let segment = &chunk3[segment_bytes..2 * segment_bytes];
    let segment_proof = tree.segment_proof(3, 1, chunk3).unwrap();
    verify_segment(
        &geometry,
        &commitment,
        data_size,
        3,
        1,
        segment,
        &segment_proof,
    )
    .unwrap();
    // `s = 2`: the sibling of segment 1 at level 0 holds data, and the sibling at
    // level 1 is past the data.
    let in_chunk_bytes = 2 * HASH_SIZE;
    assert_eq!(geometry.height(), 2);
    assert_every_bit_flip_mismatches(
        &segment_proof,
        SEGMENT_INDEX_LEN,
        in_chunk_bytes,
        geometry.segments_per_chunk(),
        |flipped_proof| {
            verify_segment(
                &geometry,
                &commitment,
                data_size,
                3,
                1,
                segment,
                flipped_proof,
            )
        },
    );
}

/// `segment_index_len` is 0 for a chunk path and [`SEGMENT_INDEX_LEN`] for a
/// single-segment proof. `in_chunk_bytes` is 0 for a chunk path. For this
/// segment proof it is two siblings: the first holds data and the second is
/// past the data. Direction bits come from the checked `(c, s)`.
fn assert_every_bit_flip_mismatches(
    proof: &[u8],
    segment_index_len: usize,
    in_chunk_bytes: usize,
    segments_per_chunk: u32,
    check: impl Fn(&[u8]) -> Result<(), VerifyError>,
) {
    let index_bytes =
        segment_index_len + in_chunk_bytes..segment_index_len + in_chunk_bytes + size_of::<u32>();
    let first_sibling = segment_index_len..segment_index_len + in_chunk_bytes.min(HASH_SIZE);
    for byte_index in 0..proof.len() {
        for bit in 0..u8::BITS {
            let mut flipped_proof = proof.to_vec();
            flipped_proof[byte_index] ^= 1 << bit;
            let error = check(&flipped_proof).unwrap_err();
            let label = format!("byte {byte_index} bit {bit}: {error}");
            if byte_index < segment_index_len {
                let embedded = u32::from(u16::from_be_bytes(
                    flipped_proof[..SEGMENT_INDEX_LEN]
                        .try_into()
                        .expect("be16(s)"),
                ));
                if embedded >= segments_per_chunk {
                    assert!(
                        matches!(
                            error,
                            VerifyError::Size(SizeError::SegmentIndexOutOfRange {
                                segment_index,
                                ..
                            }) if segment_index == embedded
                        ),
                        "{label}"
                    );
                } else {
                    assert!(
                        matches!(error, VerifyError::SegmentIndexMismatch { actual, .. } if actual == embedded),
                        "{label}"
                    );
                }
            } else if index_bytes.contains(&byte_index) {
                assert!(
                    matches!(error, VerifyError::ChunkIndexMismatch { .. }),
                    "{label}"
                );
            } else if first_sibling.contains(&byte_index) {
                // A data sibling changes the rebuilt chunk root.
                assert_eq!(error, VerifyError::ChunkRootMismatch, "{label}");
            } else {
                // The chunk root, a chunk sibling, or a pinned empty sibling.
                assert_eq!(error, VerifyError::CommitmentMismatch, "{label}");
            }
        }
    }
}

#[test]
fn a_64_byte_segment_equal_to_two_hashes_is_a_leaf() {
    // spec §3: a segment of `l ‖ r` is `leaf`, never `node(l, r)`.
    let left = NodeHash::from([1_u8; HASH_SIZE]);
    let right = NodeHash::from([2_u8; HASH_SIZE]);
    // A segment equal to `l ‖ r`: two digests (spec §9).
    let mut bytes = [0_u8; HASH_SIZE * 2];
    bytes[..HASH_SIZE].copy_from_slice(left.as_bytes());
    bytes[HASH_SIZE..].copy_from_slice(right.as_bytes());
    assert_ne!(leaf(&bytes), node(&left, &right));
    let geometry = Geometry::new(u64::try_from(HASH_SIZE * 2).unwrap(), 1).unwrap();
    assert_eq!(geometry.height(), 0);
    assert_eq!(chunk_root(&geometry, &bytes).unwrap(), leaf(&bytes));
}

#[test]
fn verify_size_rejects_a_different_size_with_no_range_check() {
    // spec §5: `verify_size` takes `(G, data_commitment, data_root, data_size)`
    // and no proof bytes. Any `u64` `data_size` is taken as input, including 0.
    // There is no range check. The comparison fails unless `data_size` and the
    // geometry are the committed ones.
    let geometry = Geometry::TESTING;
    let data_size = geometry.chunk_size();
    let tree =
        DataTree::from_bytes(geometry, &pattern(usize::try_from(data_size).unwrap())).unwrap();
    let commitment = tree.data_commitment();
    let root = tree.data_root();
    verify_size(&geometry, &commitment, &root, data_size).unwrap();
    assert_eq!(
        verify_size(&geometry, &commitment, &root, 0).unwrap_err(),
        VerifyError::CommitmentMismatch
    );
    assert_eq!(
        verify_size(&geometry, &commitment, &root, data_size - 1).unwrap_err(),
        VerifyError::CommitmentMismatch
    );
}

#[test]
fn an_unanchored_commitment_passes_only_when_the_path_shape_matches() {
    // spec §6: a commitment derived from an unauthenticated
    // `(data_root, data_size)` under a chosen geometry repeats the
    // verifier's last step. This case is one chunk proof, same geometry:
    // chunk 0, whose step sequence is the same under a larger `C`, and
    // `chunk_len` matches. The pass is against the re-derived commitment.
    // The anchored commitment rejects it. A smaller `C` and a moved index
    // are the next tests.
    //
    // Test geometry, three full chunks (`C = 3`), `c = 0`, `depth = 2`.
    // One byte more is `C = 4`, and `depth(0, 4) = 2` as well. The honest path
    // climbs to the original root under `C = 4`.
    let geometry = Geometry::TESTING;
    let chunk_bytes = testing_chunk_bytes();
    let data_size = 3 * geometry.chunk_size();
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let anchored = tree.data_commitment();
    let root = tree.data_root();
    let chunk = &data[..chunk_bytes];
    let proof = tree.chunk_proof(0).unwrap();
    assert_eq!(depth(0, 3), Some(2));
    assert_eq!(depth(0, 4), Some(2));
    verify_chunk(&geometry, &anchored, data_size, 0, chunk, &proof).unwrap();

    let wrong_data_size = data_size + 1;
    let rederived = hash::data_commitment(&geometry, &root, wrong_data_size);
    verify_chunk(&geometry, &rederived, wrong_data_size, 0, chunk, &proof).unwrap();
    assert_eq!(
        verify_chunk(&geometry, &anchored, wrong_data_size, 0, chunk, &proof).unwrap_err(),
        VerifyError::CommitmentMismatch
    );

    // Under this claimed size the count is 4. Chunk 2's path has one sibling and
    // `depth(2, 4)` is 2, so the length check rejects it. As chunk 1 of `C' = 2`
    // the steps match, and the index rejects it
    // (`a_chunk_proof_at_a_moved_index_is_rejected`).
    assert_eq!(depth(2, 4), Some(2));
    let right = &data[2 * chunk_bytes..3 * chunk_bytes];
    let right_proof = tree.chunk_proof(2).unwrap();
    assert_eq!(depth(2, 3), Some(1));
    assert_eq!(
        verify_chunk(
            &geometry,
            &rederived,
            wrong_data_size,
            2,
            right,
            &right_proof
        )
        .unwrap_err(),
        VerifyError::InvalidProofLength {
            expected: CHUNK_ROOT_ITEM_SIZE + 2 * HASH_SIZE,
            actual: CHUNK_ROOT_ITEM_SIZE + HASH_SIZE
        }
    );
}

#[test]
fn an_unanchored_commitment_passes_for_a_smaller_count_at_the_same_index() {
    // spec §6: for a chunk proof, same geometry, the index, the left/right
    // steps and `chunk_len(n', c) == chunk_len(n, c)` are the condition. The
    // claimed size may be smaller. The bytes are the honest chunk at its honest
    // index. The pass is against the re-derived commitment. The anchored
    // commitment rejects it. This aliasing stays: chunk 0 is not the rightmost
    // chunk, so this proof is not a size proof (spec §9).
    let geometry = Geometry::TESTING;
    let chunk_bytes = testing_chunk_bytes();

    // `n = 128` (`C = 4`), chunk 0, as chunk 0 of `n' = 96` (`C' = 3`). Both
    // step sequences have length 2. `chunk_len` is one full chunk on each side.
    let data_size = 4 * geometry.chunk_size();
    let claimed_data_size = 3 * geometry.chunk_size();
    assert_eq!(geometry.chunk_count(data_size).unwrap(), 4);
    assert_eq!(geometry.chunk_count(claimed_data_size).unwrap(), 3);
    assert_eq!(depth(0, 4), depth(0, 3));
    assert_eq!(
        geometry.chunk_len(data_size, 0).unwrap(),
        geometry.chunk_len(claimed_data_size, 0).unwrap()
    );
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let chunk = &data[..chunk_bytes];
    let honest = tree.chunk_proof(0).unwrap();
    verify_chunk(
        &geometry,
        &tree.data_commitment(),
        data_size,
        0,
        chunk,
        &honest,
    )
    .unwrap();
    let rederived = hash::data_commitment(&geometry, &tree.data_root(), claimed_data_size);
    verify_chunk(&geometry, &rederived, claimed_data_size, 0, chunk, &honest).unwrap();
    assert_eq!(
        verify_chunk(
            &geometry,
            &tree.data_commitment(),
            claimed_data_size,
            0,
            chunk,
            &honest,
        )
        .unwrap_err(),
        VerifyError::CommitmentMismatch
    );
}

#[test]
fn a_chunk_proof_at_a_moved_index_is_rejected() {
    // spec §6: `n = 96` (`C = 3`), chunk 2, as chunk 1 of `n' = 64` (`C' = 2`).
    // Both step sequences are one left step and `chunk_len` matches, so the
    // honest siblings climb `chunk_leaf(2, R_2)` to the honest root under the
    // claimed `(1, 2)`. The honest path names chunk 2, so the index check rejects
    // it. With the index rewritten to 1 the verifier starts from
    // `chunk_leaf(1, R_2)` and fails. Without the index in the leaf this claim
    // passed.
    let geometry = Geometry::TESTING;
    let chunk_bytes = testing_chunk_bytes();
    let data_size = 3 * geometry.chunk_size();
    let claimed_data_size = 2 * geometry.chunk_size();
    let (honest_index, claimed_index) = (2, 1);
    assert_eq!((data_size, claimed_data_size), (96, 64), "spec §6");
    assert_eq!(geometry.chunk_count(data_size).unwrap(), 3);
    assert_eq!(geometry.chunk_count(claimed_data_size).unwrap(), 2);
    assert_eq!(depth(honest_index, 3), depth(claimed_index, 2));
    assert_eq!(
        geometry.chunk_len(data_size, honest_index).unwrap(),
        geometry
            .chunk_len(claimed_data_size, claimed_index)
            .unwrap()
    );
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let chunk = &data[2 * chunk_bytes..3 * chunk_bytes];
    let honest = tree.chunk_proof(honest_index).unwrap();
    verify_chunk(
        &geometry,
        &tree.data_commitment(),
        data_size,
        honest_index,
        chunk,
        &honest,
    )
    .unwrap();
    let siblings = &honest[CHUNK_ROOT_ITEM_SIZE..];
    let mut renamed = honest.clone().into_bytes();
    renamed[..size_of::<u32>()].copy_from_slice(&claimed_index.to_be_bytes());

    // The steps match: only the index in the leaf differs.
    let honest_leaf = chunk_leaf(honest_index, &chunk_root(&geometry, chunk).unwrap());
    assert_eq!(tree.chunk_leaf(honest_index).unwrap(), honest_leaf);
    assert_eq!(
        climb(honest_leaf, claimed_index, 2, siblings),
        Some(NodeHash::from(*tree.data_root().as_bytes())),
    );

    let rederived = hash::data_commitment(&geometry, &tree.data_root(), claimed_data_size);
    for commitment in [rederived, tree.data_commitment()] {
        for (path, expected) in [
            (
                honest.as_bytes(),
                VerifyError::ChunkIndexMismatch {
                    expected: claimed_index,
                    actual: honest_index,
                },
            ),
            (renamed.as_slice(), VerifyError::CommitmentMismatch),
        ] {
            assert_eq!(
                verify_chunk(
                    &geometry,
                    &commitment,
                    claimed_data_size,
                    claimed_index,
                    chunk,
                    path
                )
                .unwrap_err(),
                expected
            );
        }
    }
}

#[test]
fn an_unanchored_rightmost_segment_proof_passes_only_where_it_is_not_rightmost() {
    // spec §6 segment row: test geometry, `n = 56`, chunk 1, segment 2, the
    // rightmost data segment (`s = 3`). Shown as segment 2 of chunk 1 under a
    // claimed `n'` in `33..=64` (`C' = 2`), the honest siblings pass against the
    // re-derived commitment for `n' = 56` and for `n'` in `57..=64`, where
    // segment 2 is a full segment and not the rightmost data segment (`s' = 4`).
    // As a size proof, with the indexes computed from `n'`, only `n' = 56`
    // passes (spec §9): the `size_proof` sweep checks that.
    let geometry = Geometry::TESTING;
    let chunk_size = geometry.chunk_size();
    let segment_size = geometry.segment_size();
    let (chunk_index, segment_index) = (1, 2);
    let data_size = 56;
    let honest_chunk_len = data_size - chunk_size;
    assert_eq!(honest_chunk_len, 3 * segment_size, "spec §6: s = 3");
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let chunk_start = usize::try_from(chunk_size).unwrap();
    let chunk = &data[chunk_start..];
    let segment_start = usize::try_from(u64::from(segment_index) * segment_size).unwrap();
    let segment = &chunk[segment_start..];
    assert_eq!(u64::try_from(segment.len()).unwrap(), segment_size);
    let honest = tree
        .segment_proof(chunk_index, segment_index, chunk)
        .unwrap();
    let root = tree.data_root();

    let smallest_two_chunk_data_size = chunk_size + 1;
    let two_full_chunks = 2 * chunk_size;
    let mut passes = Vec::new();
    for claimed in smallest_two_chunk_data_size..=two_full_chunks {
        let rederived = hash::data_commitment(&geometry, &root, claimed);
        if verify_segment(
            &geometry,
            &rederived,
            claimed,
            chunk_index,
            segment_index,
            segment,
            &honest,
        )
        .is_ok()
        {
            passes.push(claimed);
        }
    }
    let expected: Vec<u64> = (data_size..=two_full_chunks).collect();
    assert_eq!(passes, expected, "spec §6: n' = 56 and 57..=64");
    for claimed in data_size + 1..=two_full_chunks {
        let claimed_chunk_len = geometry.chunk_len(claimed, chunk_index).unwrap();
        let claimed_data_segments = claimed_chunk_len.div_ceil(segment_size);
        assert_eq!(
            claimed_data_segments, 4,
            "n' = {claimed}: segment 2 is not the rightmost data segment"
        );
    }
    // spec §6: `n'` ≤ 32 has no chunk 1.
    for claimed in 1..smallest_two_chunk_data_size {
        let rederived = hash::data_commitment(&geometry, &root, claimed);
        assert_eq!(
            verify_segment(
                &geometry,
                &rederived,
                claimed,
                chunk_index,
                segment_index,
                segment,
                &honest,
            ),
            Err(VerifyError::Size(SizeError::ChunkIndexOutOfRange {
                chunk_index,
                chunk_count: 1,
            })),
            "n' = {claimed}"
        );
    }
    // spec §6: `n'` in `65..=96` gives `C' = 3`, so chunk 1 needs one more
    // chunk-level sibling than the honest proof carries.
    let three_full_chunks = 3 * chunk_size;
    for claimed in two_full_chunks + 1..=three_full_chunks {
        let rederived = hash::data_commitment(&geometry, &root, claimed);
        assert_eq!(
            verify_segment(
                &geometry,
                &rederived,
                claimed,
                chunk_index,
                segment_index,
                segment,
                &honest,
            ),
            Err(VerifyError::InvalidProofLength {
                expected: SEGMENT_INDEX_LEN + CHUNK_ROOT_ITEM_SIZE + 4 * HASH_SIZE,
                actual: SEGMENT_INDEX_LEN + CHUNK_ROOT_ITEM_SIZE + 3 * HASH_SIZE,
            }),
            "n' = {claimed}"
        );
    }
}

#[test]
fn an_unanchored_segment_proof_passes_for_the_spec_region() {
    // spec §6: test geometry, same geometry. Honest `n = 56`, chunk 1, segment 0.
    // `chunk_len` is 24 and `s` is 3. The honest segment proof passes as that
    // segment for every claimed size in `49..=64` (`chunk_len` 17 to 32). Sizes
    // in `33..=48` do not. `chunk_len` need not match. The anchored commitment
    // rejects every claim whose size is not 56. A chunk proof of those bytes
    // still requires `chunk_len`.
    let geometry = Geometry::TESTING;
    let chunk_size = geometry.chunk_size();
    let segment_size = geometry.segment_size();
    let chunk_index = 1;
    let segment_index = 0;
    // One empty segment at the end of the chunk, so `s = 3`.
    let data_segments = geometry.segments_per_chunk() - 1;
    let honest_chunk_len = segment_size * u64::from(data_segments);
    let data_size = chunk_size + honest_chunk_len;
    // `C' = 2` starts one byte into the second chunk and ends at two full chunks.
    let smallest_two_chunks = chunk_size + 1;
    let two_full_chunks = chunk_size * 2;
    // Segment 0's in-chunk siblings start at 1 and 2. `s' >= 3` pins neither.
    let first_accepted = chunk_size + u64::from(data_segments - 1) * segment_size + 1;
    let first_full_segment = chunk_size + segment_size;
    assert_eq!(data_size, 56, "spec §6");
    assert_eq!(honest_chunk_len, 24, "spec §6");
    assert_eq!(smallest_two_chunks, 33, "spec §6");
    assert_eq!(first_accepted, 49, "spec §6");
    assert_eq!(two_full_chunks, 64, "spec §6");
    assert_eq!(geometry.chunk_count(data_size).unwrap(), 2);
    assert_eq!(
        geometry.chunk_len(data_size, chunk_index).unwrap(),
        honest_chunk_len
    );
    assert_eq!(geometry.chunk_len(first_accepted, chunk_index).unwrap(), 17);
    assert_eq!(
        geometry.chunk_len(two_full_chunks, chunk_index).unwrap(),
        32
    );
    assert_eq!(
        geometry
            .segment_len(data_size, chunk_index, segment_index)
            .unwrap(),
        segment_size
    );

    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(geometry, &data).unwrap();
    let chunk_start = usize::try_from(chunk_size).unwrap();
    let chunk_end = chunk_start + usize::try_from(honest_chunk_len).unwrap();
    let chunk = &data[chunk_start..chunk_end];
    let segment_end = usize::try_from(segment_size).unwrap();
    let segment = &chunk[..segment_end];
    let honest = tree
        .segment_proof(chunk_index, segment_index, chunk)
        .unwrap();
    let anchored = tree.data_commitment();
    let root = tree.data_root();

    let claimed_full = two_full_chunks;
    let rederived_full = hash::data_commitment(&geometry, &root, claimed_full);

    for claimed in smallest_two_chunks..=two_full_chunks {
        let rederived = hash::data_commitment(&geometry, &root, claimed);
        let result = verify_segment(
            &geometry,
            &rederived,
            claimed,
            chunk_index,
            segment_index,
            segment,
            &honest,
        );
        if claimed >= first_accepted {
            result.unwrap_or_else(|err| panic!("n' = {claimed} should pass: {err}"));
            assert_eq!(
                geometry
                    .segment_len(claimed, chunk_index, segment_index)
                    .unwrap(),
                segment_size,
                "n' = {claimed}"
            );
            let anchored_result = verify_segment(
                &geometry,
                &anchored,
                claimed,
                chunk_index,
                segment_index,
                segment,
                &honest,
            );
            if claimed == data_size {
                anchored_result.unwrap_or_else(|err| panic!("honest size: {err}"));
            } else {
                assert_eq!(
                    anchored_result.unwrap_err(),
                    VerifyError::CommitmentMismatch,
                    "n' = {claimed}"
                );
                assert_ne!(
                    geometry.chunk_len(claimed, chunk_index).unwrap(),
                    honest_chunk_len,
                    "n' = {claimed} should not have chunk_len {honest_chunk_len}"
                );
            }
        } else {
            let err = result.unwrap_err();
            if claimed < first_full_segment {
                assert_eq!(
                    err,
                    VerifyError::InvalidSegmentLength {
                        expected: claimed - chunk_size,
                        actual: segment_size,
                    },
                    "n' = {claimed}"
                );
            } else {
                assert_eq!(err, VerifyError::CommitmentMismatch, "n' = {claimed}");
            }
        }
    }

    // The same bytes are not a chunk of `n' = 64`. `chunk_len` is 32.
    let chunk_proof = tree.chunk_proof(chunk_index).unwrap();
    assert_eq!(
        verify_chunk(
            &geometry,
            &rederived_full,
            claimed_full,
            chunk_index,
            chunk,
            &chunk_proof,
        )
        .unwrap_err(),
        VerifyError::InvalidChunkLength {
            expected: chunk_size,
            actual: honest_chunk_len,
        }
    );
}

/// Chunk `chunk_index` of an upload in the test geometry.
fn chunk_of(data: &[u8], chunk_index: usize) -> &[u8] {
    data.chunks(testing_chunk_bytes())
        .nth(chunk_index)
        .expect("the upload has this chunk")
}

fn testing_chunk_bytes() -> usize {
    usize::try_from(Geometry::TESTING.chunk_size()).unwrap()
}

fn testing_segment_bytes() -> usize {
    usize::try_from(Geometry::TESTING.segment_size()).unwrap()
}
