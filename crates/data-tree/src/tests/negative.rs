//! Rejected proofs (spec §5, §6, §10). Length checks run before any hash.

use super::pattern;
use super::{verify_chunk, verify_chunk_root, verify_segment};
use crate::DataTree;
use crate::chunk::chunk_root;
use crate::error::{SizeError, VerifyError};
use crate::geometry::Geometry;
use crate::hash::{self, chunk_leaf};
use crate::shape::{climb, depth};
use crate::types::{CHUNK_ROOT_ITEM_SIZE, HASH_SIZE, NodeHash, SEGMENT_INDEX_LEN};
use crate::verify::verify_size;

fn testing_tree(data_size: u64) -> (Vec<u8>, DataTree) {
    let data = pattern(usize::try_from(data_size).unwrap());
    let tree = DataTree::from_bytes(Geometry::TESTING, &data).unwrap();
    (data, tree)
}

#[test]
fn range_checks_fail_before_hashing() {
    let geometry = Geometry::TESTING;
    let data_size = geometry.chunk_size();
    let (data, tree) = testing_tree(data_size);
    let commitment = tree.data_commitment();
    let max_data_size = geometry.max_data_size();

    // `verify_segment` checks the size before it reads a proof. The chunk check
    // of size 0 is in the negative vector file.
    assert_eq!(
        verify_segment(&geometry, &commitment, 0, 0, 0, &[], &[]),
        Err(VerifyError::Size(SizeError::DataSizeOutOfRange {
            data_size: 0,
            max_data_size
        }))
    );
    assert_eq!(
        verify_chunk(&geometry, &commitment, max_data_size + 1, 0, &data, &[]),
        Err(VerifyError::Size(SizeError::DataSizeOutOfRange {
            data_size: max_data_size + 1,
            max_data_size
        }))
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
        ),
        Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index: geometry.segments_per_chunk(),
            segments_per_chunk: geometry.segments_per_chunk()
        }))
    );
}

#[test]
fn proof_length_is_checked_before_hashing() {
    let geometry = Geometry::TESTING;
    // Three full chunks: `depth(0, 3) = 2` (spec §5).
    let data_size = 3 * geometry.chunk_size();
    let (data, tree) = testing_tree(data_size);
    let commitment = tree.data_commitment();
    let chunk = chunk_of(&data, 0);
    let proof = tree.chunk_proof(0).unwrap();
    assert_eq!(depth(0, 3), Some(2));
    // The index, the chunk root, and two siblings (spec §5).
    let expected = CHUNK_ROOT_ITEM_SIZE + 2 * HASH_SIZE;
    assert_eq!(proof.len(), expected);
    verify_chunk(&geometry, &commitment, data_size, 0, chunk, &proof).unwrap();

    // A multiple of 32 is the length of an obsolete path: siblings and one more hash.
    // It is never `4 mod 32`, so no length of that form is accepted.
    for actual in [expected + 1, 3 * HASH_SIZE, 4 * HASH_SIZE] {
        let mut not_aligned = proof.clone().into_bytes();
        not_aligned.resize(actual, 0);
        assert_ne!(actual % HASH_SIZE, 4);
        assert_eq!(
            verify_chunk(&geometry, &commitment, data_size, 0, chunk, &not_aligned),
            Err(VerifyError::InvalidProofLength { expected, actual })
        );
        assert_eq!(
            verify_chunk_root(&geometry, &commitment, data_size, 0, &not_aligned),
            Err(VerifyError::InvalidProofLength { expected, actual })
        );
    }
}

#[test]
fn a_flipped_segment_index_and_a_wrong_proof_length_are_rejected() {
    let geometry = Geometry::TESTING;
    let data_size = geometry.chunk_size();
    let (data, tree) = testing_tree(data_size);
    let commitment = tree.data_commitment();
    let segment = &data[..testing_segment_bytes()];
    let proof = tree.segment_proof(0, 0, &data).unwrap().into_bytes();
    let check = |seg: &[u8], bytes: &[u8]| {
        verify_segment(&geometry, &commitment, data_size, 0, 0, seg, bytes)
    };

    // A short segment fails before the proof is read.
    assert_eq!(
        check(&segment[..segment.len() - 1], &proof),
        Err(VerifyError::InvalidSegmentLength {
            expected: u64::try_from(segment.len()).unwrap(),
            actual: u64::try_from(segment.len() - 1).unwrap(),
        })
    );
    // Low byte, bit 0: embedded 0 becomes 1, still below `segments_per_chunk`.
    let mut in_range = proof.clone();
    in_range[1] ^= 1;
    assert_eq!(
        check(segment, &in_range),
        Err(VerifyError::SegmentIndexMismatch {
            expected: 0,
            actual: 1
        })
    );
    // High byte, bit 0: embedded 0 becomes 256, at or above `segments_per_chunk`.
    let mut out_of_range = proof.clone();
    out_of_range[0] ^= 1;
    assert_eq!(
        check(segment, &out_of_range),
        Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index: 256,
            segments_per_chunk: geometry.segments_per_chunk(),
        }))
    );
    assert_eq!(
        check(segment, &proof[..proof.len() - 1]),
        Err(VerifyError::InvalidProofLength {
            expected: proof.len(),
            actual: proof.len() - 1
        })
    );
    let mut extra = proof;
    extra.push(0);
    assert_eq!(
        check(segment, &extra),
        Err(VerifyError::InvalidProofLength {
            expected: extra.len() - 1,
            actual: extra.len()
        })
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
    let same_count = Geometry::new(32, 16).unwrap();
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
    let other_count = Geometry::new(64, 16).unwrap();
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
fn wrong_index_fails() {
    let geometry = Geometry::TESTING;
    let data_size = 3 * geometry.chunk_size();
    let (data, tree) = testing_tree(data_size);
    let commitment = tree.data_commitment();
    verify_chunk(
        &geometry,
        &commitment,
        data_size,
        1,
        chunk_of(&data, 1),
        &tree.chunk_proof(1).unwrap(),
    )
    .unwrap();
    // The path of chunk 0 that names chunk 1: the leaf and the directions differ.
    // A proof that still embeds chunk 0 is `ChunkIndexMismatch` in the vector file.
    let mut renamed = tree.chunk_proof(0).unwrap().into_bytes();
    renamed[..size_of::<u32>()].copy_from_slice(&1_u32.to_be_bytes());
    for chunk_index in [0, 1] {
        assert_eq!(
            verify_chunk(
                &geometry,
                &commitment,
                data_size,
                1,
                chunk_of(&data, chunk_index),
                &renamed
            ),
            Err(VerifyError::CommitmentMismatch)
        );
    }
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
    // `n = 112` has chunk 3 with 16 bytes (`s = 2` real segments), so `depth(1, 2) = 1`.
    let data_segments = geometry.chunk_segment_count(data_size, 3).unwrap();
    let in_chunk_bytes =
        usize::try_from(crate::depth(1, data_segments).unwrap()).unwrap() * HASH_SIZE;
    assert_every_bit_flip_mismatches(
        &segment_proof,
        SEGMENT_INDEX_LEN,
        in_chunk_bytes,
        data_segments,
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
fn unanchored_chunk_aliasing_matches_spec_shape_rules() {
    // spec §6: an unanchored commitment re-derived from `(data_root, n')` accepts a
    // chunk proof iff the index, left/right path steps, and `chunk_len` match.
    // The anchored commitment rejects every `n' != n`.
    let geometry = Geometry::TESTING;

    // 1) Larger count (`C = 3` -> `C' = 4`), same index `c = 0`: depth 2 on both sides.
    let n3 = 3 * geometry.chunk_size();
    let (data3, tree3) = testing_tree(n3);
    let proof0 = tree3.chunk_proof(0).unwrap();
    assert_eq!((depth(0, 3), depth(0, 4)), (Some(2), Some(2)));
    verify_chunk(
        &geometry,
        &tree3.data_commitment(),
        n3,
        0,
        chunk_of(&data3, 0),
        &proof0,
    )
    .unwrap();
    let rederived4 = hash::data_commitment(&geometry, &tree3.data_root(), n3 + 1);
    verify_chunk(
        &geometry,
        &rederived4,
        n3 + 1,
        0,
        chunk_of(&data3, 0),
        &proof0,
    )
    .unwrap();
    assert_eq!(
        verify_chunk(
            &geometry,
            &tree3.data_commitment(),
            n3 + 1,
            0,
            chunk_of(&data3, 0),
            &proof0
        ),
        Err(VerifyError::CommitmentMismatch)
    );
    // Chunk 2 has depth 1 in `C = 3` vs depth 2 in `C' = 4`, so length rejects it.
    let proof2 = tree3.chunk_proof(2).unwrap();
    assert_eq!((depth(2, 3), depth(2, 4)), (Some(1), Some(2)));
    assert_eq!(
        verify_chunk(
            &geometry,
            &rederived4,
            n3 + 1,
            2,
            chunk_of(&data3, 2),
            &proof2
        ),
        Err(VerifyError::InvalidProofLength {
            expected: CHUNK_ROOT_ITEM_SIZE + 2 * HASH_SIZE,
            actual: CHUNK_ROOT_ITEM_SIZE + HASH_SIZE,
        })
    );

    // 2) Smaller count (`C = 4` -> `C' = 3`), same index `c = 0`: aliasing stays since chunk 0 is not rightmost (spec §9).
    let n4 = 4 * geometry.chunk_size();
    let (data4, tree4) = testing_tree(n4);
    let proof4_0 = tree4.chunk_proof(0).unwrap();
    let rederived3 = hash::data_commitment(&geometry, &tree4.data_root(), n3);
    verify_chunk(
        &geometry,
        &rederived3,
        n3,
        0,
        chunk_of(&data4, 0),
        &proof4_0,
    )
    .unwrap();
    assert_eq!(
        verify_chunk(
            &geometry,
            &tree4.data_commitment(),
            n3,
            0,
            chunk_of(&data4, 0),
            &proof4_0
        ),
        Err(VerifyError::CommitmentMismatch)
    );

    // 3) Moved index (`C = 3`, chunk 2 as chunk 1 of `C' = 2`): siblings climb to `data_root`,
    //    but the embedded index / `chunk_leaf` index rejects both the honest and renamed paths.
    let n2 = 2 * geometry.chunk_size();
    let chunk2 = chunk_of(&data3, 2);
    let honest_leaf = chunk_leaf(2, &chunk_root(&geometry, chunk2).unwrap());
    assert_eq!(tree3.chunk_leaf(2).unwrap(), honest_leaf);
    assert_eq!(
        climb(honest_leaf, 1, 2, &proof2[CHUNK_ROOT_ITEM_SIZE..]),
        Some(NodeHash::from(*tree3.data_root().as_bytes())),
    );
    let mut renamed = proof2.clone().into_bytes();
    renamed[..size_of::<u32>()].copy_from_slice(&1_u32.to_be_bytes());
    let rederived2 = hash::data_commitment(&geometry, &tree3.data_root(), n2);
    for commitment in [rederived2, tree3.data_commitment()] {
        assert_eq!(
            verify_chunk(&geometry, &commitment, n2, 1, chunk2, &proof2),
            Err(VerifyError::ChunkIndexMismatch {
                expected: 1,
                actual: 2
            })
        );
        assert_eq!(
            verify_chunk(&geometry, &commitment, n2, 1, chunk2, &renamed),
            Err(VerifyError::CommitmentMismatch)
        );
    }
}

fn unanchored_n56_segment_sweep(segment_index: u32, first_accepted: u64) {
    // spec §6 segment row: test geometry, `n = 56` (chunk 1 has `chunk_len = 24`, `s = 3`).
    let geometry = Geometry::TESTING;
    let chunk_size = geometry.chunk_size();
    let segment_size = geometry.segment_size();
    let chunk_index = 1;
    let data_size = 56;
    let (data, tree) = testing_tree(data_size);
    let chunk = &data[usize::try_from(chunk_size).unwrap()..];
    let seg_start = usize::try_from(u64::from(segment_index) * segment_size).unwrap();
    let segment = &chunk[seg_start..seg_start + usize::try_from(segment_size).unwrap()];
    let honest = tree
        .segment_proof(chunk_index, segment_index, chunk)
        .unwrap();
    let anchored = tree.data_commitment();
    let root = tree.data_root();

    let first_full_segment = chunk_size + u64::from(segment_index + 1) * segment_size;
    let honest_segments = geometry
        .chunk_segment_count(data_size, chunk_index)
        .unwrap();
    let honest_depth = crate::depth(segment_index, honest_segments).unwrap();
    for claimed in chunk_size + 1..=2 * chunk_size {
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
        let claimed_segments = geometry.chunk_segment_count(claimed, chunk_index).unwrap();
        if segment_index >= claimed_segments {
            assert_eq!(
                result,
                Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange {
                    segment_index,
                    segments_per_chunk: claimed_segments,
                })),
                "s={segment_index} n'={claimed}"
            );
        } else if claimed < first_full_segment {
            assert_eq!(
                result,
                Err(VerifyError::InvalidSegmentLength {
                    expected: geometry
                        .segment_len(claimed, chunk_index, segment_index)
                        .unwrap(),
                    actual: segment_size,
                }),
                "s={segment_index} n'={claimed}"
            );
        } else if crate::depth(segment_index, claimed_segments).unwrap() != honest_depth {
            assert!(
                matches!(result, Err(VerifyError::InvalidProofLength { .. })),
                "s={segment_index} n'={claimed}: {result:?}"
            );
        } else if claimed >= first_accepted {
            result
                .unwrap_or_else(|err| panic!("s={segment_index} n'={claimed} should pass: {err}"));
            let anchored_res = verify_segment(
                &geometry,
                &anchored,
                claimed,
                chunk_index,
                segment_index,
                segment,
                &honest,
            );
            if claimed == data_size {
                anchored_res.unwrap();
            } else {
                assert_eq!(
                    anchored_res,
                    Err(VerifyError::CommitmentMismatch),
                    "n'={claimed}"
                );
            }
        } else {
            assert_eq!(
                result,
                Err(VerifyError::CommitmentMismatch),
                "s={segment_index} n'={claimed}"
            );
        }
    }

    // `n'` <= 32 has no chunk 1; `n'` in `65..=96` has `C' = 3` and needs one more chunk sibling.
    for claimed in 1..=chunk_size {
        let rederived = hash::data_commitment(&geometry, &root, claimed);
        assert_eq!(
            verify_segment(
                &geometry,
                &rederived,
                claimed,
                chunk_index,
                segment_index,
                segment,
                &honest
            ),
            Err(VerifyError::Size(SizeError::ChunkIndexOutOfRange {
                chunk_index,
                chunk_count: 1
            })),
            "n'={claimed}"
        );
    }
    for claimed in 2 * chunk_size + 1..=3 * chunk_size {
        let rederived = hash::data_commitment(&geometry, &root, claimed);
        assert_eq!(
            verify_segment(
                &geometry,
                &rederived,
                claimed,
                chunk_index,
                segment_index,
                segment,
                &honest
            ),
            Err(VerifyError::InvalidProofLength {
                expected: SEGMENT_INDEX_LEN + CHUNK_ROOT_ITEM_SIZE + 4 * HASH_SIZE,
                actual: honest.len(),
            }),
            "n'={claimed}"
        );
    }

    // Contrast: a chunk proof of those 24 bytes fails at `n' = 64` (`chunk_len = 32`).
    let rederived_full = hash::data_commitment(&geometry, &root, 2 * chunk_size);
    assert_eq!(
        verify_chunk(
            &geometry,
            &rederived_full,
            2 * chunk_size,
            chunk_index,
            chunk,
            &tree.chunk_proof(chunk_index).unwrap()
        ),
        Err(VerifyError::InvalidChunkLength {
            expected: chunk_size,
            actual: data_size - chunk_size
        })
    );
}

#[test]
fn unanchored_segment_proofs_match_spec_region() {
    // Segment 2 (rightmost data segment, `s = 3`): passes for `56..=64` (not rightmost for `57..=64`).
    unanchored_n56_segment_sweep(2, 56);
    // Segment 0: siblings start at 1 and 2 (`s' >= 3` pins neither), so passes for `49..=64`.
    unanchored_n56_segment_sweep(0, 49);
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
