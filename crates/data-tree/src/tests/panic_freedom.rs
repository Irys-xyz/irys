//! Verifiers, lengths, and `depth` return on untrusted input (spec §5).
//! Length checks run before any hashing (spec §9).
//!
//! A panic fails the test. These functions take plain values so a later fuzzer
//! can call them. See `strategies` for the `PROPTEST_CASES` soak command.

use proptest::prelude::*;

use super::strategies;
use super::{
    chunk_root_item, verify_chunk, verify_chunk_root, verify_chunk_root_range,
    verify_ingress_chunk, verify_ingress_chunk_root, verify_ingress_segment, verify_segment,
    verify_segment_range,
};
use crate::chunk_key;
use crate::depth;
use crate::error::VerifyError;
use crate::geometry::Geometry;
use crate::hash::{ingress_chunk_leaf, ingress_segment_leaf};
use crate::tx_root::validate_tx_root_path;
use crate::types::{IngressRoot, NodeHash};
use crate::verify::verify_size;
use crate::{DataTree, IngressTreeBuilder};

use super::TestTxRootDomain;

/// Proptest's usual count. The byte cap bounds hashing, so this stays under 10 s.
const UNTRUSTED_CASES: u32 = 256;

/// Length arithmetic is cheap. The full walk stops at [`FULL_CHUNK_WALK`].
const LENGTH_CASES: u32 = 256;

/// `depth` is a loop over a `u32` chunk count. No allocation.
const DEPTH_CASES: u32 = 256;

/// Past this many chunks the length sum is checked on the first chunk, the
/// last chunk, and one probe. `chunk_count` can be `u32::MAX` (spec §2).
const FULL_CHUNK_WALK: u32 = 64;

proptest! {
    #![proptest_config(strategies::case_config(UNTRUSTED_CASES))]

    #[test]
    fn untrusted_input_never_panics_or_verifies(
        input in strategies::untrusted_verifier_input()
    ) {
        check_untrusted(&input);
    }

    #[test]
    fn valid_odd_range_opening_after_start_passes_before_ingress_path_mutation_is_rejected(
        path_probe in any::<usize>(),
        mutation in 1_u8..=u8::MAX,
    ) {
        let geometry = Geometry::new(1, 1).expect("one-byte chunks and segments are valid");
        let data = [0x10_u8, 0x20, 0x30, 0x40, 0x50];
        let signer = [0x31_u8; 20];
        let tree = DataTree::from_bytes(geometry, &data).expect("five bytes build a data tree");
        let commitment = tree.data_commitment();
        let chunk_start = 1;
        let chunk_end = 4;
        let chunk_index = 2;
        let bytes = &data[usize::try_from(chunk_index).unwrap()..][..1];
        let data_path = tree
            .segment_proof(chunk_index, 0, bytes)
            .expect("the opened data segment has a proof");

        let mut builder = IngressTreeBuilder::new(
            geometry,
            commitment,
            data.len() as u64,
            signer,
            chunk_start,
            chunk_end,
        )
        .expect("the odd three-chunk ingress range is valid");
        for chunk in &data[1..4] {
            builder
                .push_chunk(std::slice::from_ref(chunk))
                .expect("each chunk has the exact length");
        }
        let ingress_root = builder.finish().expect("the ingress tree is complete");
        let ingress_leaf = |index: u32| {
            ingress_chunk_leaf(
                index,
                &ingress_segment_leaf(&signer, &data[usize::try_from(index).unwrap()..][..1]),
            )
        };
        let mut ingress_path = chunk_root_item(chunk_index, &ingress_segment_leaf(&signer, bytes));
        ingress_path.extend_from_slice(ingress_leaf(1).as_bytes());
        ingress_path.extend_from_slice(ingress_leaf(3).as_bytes());

        verify_ingress_segment(
            &geometry,
            &commitment,
            data.len() as u64,
            &ingress_root,
            &signer,
            chunk_start,
            chunk_end,
            chunk_index,
            0,
            bytes,
            &data_path,
            &ingress_path,
        )
        .expect("the valid paired opening must verify");

        let path_index = path_probe % ingress_path.len();
        ingress_path[path_index] ^= mutation;
        let error = verify_ingress_segment(
            &geometry,
            &commitment,
            data.len() as u64,
            &ingress_root,
            &signer,
            chunk_start,
            chunk_end,
            chunk_index,
            0,
            bytes,
            &data_path,
            &ingress_path,
        )
        .expect_err("a changed ingress path must not verify");
        if path_index < size_of::<u32>() {
            let is_index_mismatch = matches!(error, VerifyError::ChunkIndexMismatch { .. });
            assert!(is_index_mismatch, "byte {path_index}: {error}");
        } else {
            assert_eq!(error, VerifyError::CommitmentMismatch);
        }
    }
}

proptest! {
    #![proptest_config(strategies::case_config(UNTRUSTED_CASES))]

    #[test]
    fn tx_root_verifier_never_panics(
        root in any::<[u8; 32]>(),
        (leaf_index, leaf_count) in strategies::tx_root_leaf_index_and_count(),
        entry_hash in any::<[u8; 32]>(),
        leaf_width in any::<u64>(),
        proof in prop::collection::vec(any::<u8>(), 0..2048),
    ) {
        let _ = validate_tx_root_path::<TestTxRootDomain>(
            &NodeHash::from(root),
            leaf_index,
            leaf_count,
            &proof,
            &entry_hash,
            leaf_width,
        );
    }
}

proptest! {
    #![proptest_config(strategies::case_config(LENGTH_CASES))]

    #[test]
    fn lengths_follow_the_size_definition(
        (geometry, data_size, probe) in length_input()
    ) {
        check_lengths(geometry, data_size, probe);
    }
}

proptest! {
    #![proptest_config(strategies::case_config(DEPTH_CASES))]

    #[test]
    fn depth_returns_below_the_chunk_count(
        (chunk_index, chunk_count) in strategies::chunk_index_below_count()
    ) {
        // Precondition: `chunk_index < chunk_count` (spec §5). `chunk_count >= 1`.
        assert!(chunk_index < chunk_count);
        let _ = depth(chunk_index, chunk_count).expect("chunk_index < chunk_count");
    }
}

fn length_input() -> impl Strategy<Value = (Geometry, u64, u32)> {
    strategies::any_geometry().prop_flat_map(|geometry| {
        (
            strategies::edge_biased_data_size(geometry),
            strategies::edge_biased_u32(),
        )
            .prop_map(move |(data_size, probe)| (geometry, data_size, probe))
    })
}

/// Calls every untrusted entry point. The commitment is not a tree root, so
/// `Ok` would be a SHA-256 preimage (spec §3, §9).
fn check_untrusted(input: &strategies::UntrustedVerifierInput) {
    let geometry = input.geometry;
    let _ = geometry.chunk_count(input.data_size);
    if let Ok(chunk_length) = geometry.chunk_len(input.data_size, input.chunk_index) {
        assert!(
            (1..=geometry.chunk_size()).contains(&chunk_length),
            "chunk_len {chunk_length} is outside 1..={}",
            geometry.chunk_size()
        );
    }
    if let Ok(segment_length) =
        geometry.segment_len(input.data_size, input.chunk_index, input.segment_index)
    {
        assert!(
            segment_length <= geometry.segment_size(),
            "segment_len {segment_length} is above segment_size {}",
            geometry.segment_size()
        );
    }
    if let Ok(chunk_count) = geometry.chunk_count(input.data_size)
        && input.chunk_index < chunk_count
    {
        // This input is in range. `depth` is `None` outside it (spec §5).
        let _ = depth(input.chunk_index, chunk_count).expect("chunk_index < chunk_count");
    }
    let _ = chunk_key(&input.commitment, input.chunk_index);
    let signer = [0x31; 20];
    let ingress_root = IngressRoot::from([0x92; 32]);
    assert!(
        verify_ingress_chunk_root(
            &geometry,
            &input.data_root,
            input.data_size,
            &ingress_root,
            &signer,
            input.chunk_index,
            input.segment_index,
            input.chunk_index,
            &input.proof,
        )
        .is_err(),
        "verify_ingress_chunk_root accepted an unrelated ingress root"
    );
    assert!(
        verify_chunk_root(
            &geometry,
            &input.commitment,
            input.data_size,
            input.chunk_index,
            &input.proof,
        )
        .is_err(),
        "verify_chunk_root accepted a commitment that was not built from this path"
    );
    assert!(
        verify_chunk_root_range(
            &geometry,
            &input.commitment,
            input.data_size,
            input.chunk_index,
            input.segment_index,
            &input.proof,
        )
        .is_err(),
        "verify_chunk_root_range accepted a commitment that was not built from this part"
    );
    let _ = IngressTreeBuilder::new(
        geometry,
        input.commitment,
        input.data_size,
        signer,
        input.chunk_index,
        input.segment_index,
    );

    let chunk = verify_chunk(
        &geometry,
        &input.commitment,
        input.data_size,
        input.chunk_index,
        &input.bytes,
        &input.proof,
    );
    assert!(
        chunk.is_err(),
        "verify_chunk accepted a commitment that was not built from these bytes (spec §6, §9)"
    );
    let segment = verify_segment(
        &geometry,
        &input.commitment,
        input.data_size,
        input.chunk_index,
        input.segment_index,
        &input.bytes,
        &input.proof,
    );
    assert!(
        segment.is_err(),
        "verify_segment accepted a commitment that was not built from these bytes (spec §6, §9)"
    );
    let unrelated_root = NodeHash::from([0x5a; crate::HASH_SIZE]);
    assert!(
        crate::verify_segment_in_chunk(
            &geometry,
            &unrelated_root,
            input.data_size,
            input.chunk_index,
            input.segment_index,
            &input.bytes,
            &input.proof,
        )
        .is_err(),
        "verify_segment_in_chunk accepted bytes under an unrelated chunk root"
    );
    let paths = [input.proof.as_slice()];
    let first_segment = u64::from(input.chunk_index)
        .checked_mul(u64::from(geometry.segments_per_chunk()))
        .and_then(|first| first.checked_add(u64::from(input.segment_index)))
        .unwrap_or(u64::MAX);
    assert!(
        crate::chunk_root_range_proof(
            &geometry,
            &input.commitment,
            input.data_size,
            input.chunk_index,
            &paths,
        )
        .is_err(),
        "chunk_root_range_proof accepted a commitment that was not built from these paths"
    );
    assert!(
        crate::segment_range_proof_from_chunk_proofs(
            &geometry,
            &input.commitment,
            input.data_size,
            first_segment,
            1,
            &paths,
            &input.bytes,
            &input.bytes,
        )
        .is_err(),
        "segment_range_proof_from_chunk_proofs accepted a commitment that was not built from these paths"
    );
    let ingress_chunk = verify_ingress_chunk(
        &geometry,
        &input.commitment,
        input.data_size,
        &ingress_root,
        &signer,
        input.chunk_index,
        input.segment_index,
        input.chunk_index,
        &input.bytes,
        &input.proof,
        &input.proof,
    );
    assert!(
        ingress_chunk.is_err(),
        "verify_ingress_chunk accepted an unrelated commitment and ingress root"
    );
    let ingress_segment = verify_ingress_segment(
        &geometry,
        &input.commitment,
        input.data_size,
        &ingress_root,
        &signer,
        input.chunk_index,
        input.segment_index,
        input.chunk_index,
        input.segment_index,
        &input.bytes,
        &input.proof,
        &input.proof,
    );
    assert!(
        ingress_segment.is_err(),
        "verify_ingress_segment accepted an unrelated commitment and ingress root"
    );
    let range = verify_segment_range(
        &geometry,
        &input.commitment,
        input.data_size,
        first_segment,
        u64::from(input.segment_index),
        &input.bytes,
        &input.proof,
    );
    assert!(
        range.is_err(),
        "verify_segment_range accepted a commitment that was not built from these bytes"
    );
    let size = verify_size(
        &geometry,
        &input.commitment,
        &input.data_root,
        input.data_size,
    );
    assert!(
        size.is_err(),
        "verify_size accepted a commitment that was not built from this root (spec §5, §9)"
    );
}

fn check_lengths(geometry: Geometry, data_size: u64, probe: u32) {
    // Out-of-range inputs must return, not panic (spec §2).
    let _ = geometry.chunk_count(data_size);
    let _ = geometry.chunk_len(data_size, probe);
    let _ = geometry.segment_len(data_size, probe, probe);

    let Ok(chunk_count) = geometry.chunk_count(data_size) else {
        return;
    };
    if chunk_count <= FULL_CHUNK_WALK {
        check_every_chunk(&geometry, data_size, chunk_count);
    } else {
        check_chunk_spots(&geometry, data_size, chunk_count, probe);
    }
    for chunk_index in spot_chunks(chunk_count, probe) {
        check_segments(&geometry, data_size, chunk_index);
    }
}

fn check_every_chunk(geometry: &Geometry, data_size: u64, chunk_count: u32) {
    let mut sum = 0_u64;
    for chunk_index in 0..chunk_count {
        let chunk_length = chunk_length_matches_spec(geometry, data_size, chunk_index);
        sum = sum
            .checked_add(chunk_length)
            .expect("sum of chunk lengths is data_size, which fits u64");
        check_segments(geometry, data_size, chunk_index);
    }
    assert_eq!(sum, data_size, "sum of chunk_len over every chunk");
}

fn check_chunk_spots(geometry: &Geometry, data_size: u64, chunk_count: u32, probe: u32) {
    let chunk_size = geometry.chunk_size();
    let last_index = chunk_count - 1;
    let last = chunk_length_matches_spec(geometry, data_size, last_index);
    if chunk_count == 1 {
        assert_eq!(last, data_size);
    } else {
        let first = chunk_length_matches_spec(geometry, data_size, 0);
        assert_eq!(
            first, chunk_size,
            "a non-final chunk is a full chunk (spec §2)"
        );
        // `(C - 1) × chunk_size + chunk_len(last) = n` (spec §2). Checked here
        // instead of a loop: `C` can be `u32::MAX`.
        let full_chunks = u64::from(chunk_count - 1)
            .checked_mul(chunk_size)
            .expect("MAX_CHUNK_COUNT * chunk_size fits u64");
        assert_eq!(
            full_chunks.checked_add(last).expect("the sum fits u64"),
            data_size
        );
    }
    let probe_index = probe % chunk_count;
    let _ = chunk_length_matches_spec(geometry, data_size, probe_index);
}

fn spot_chunks(chunk_count: u32, probe: u32) -> Vec<u32> {
    if chunk_count <= FULL_CHUNK_WALK {
        return Vec::new();
    }
    let mut chunks = vec![0, chunk_count - 1, probe % chunk_count];
    chunks.sort_unstable();
    chunks.dedup();
    chunks
}

fn chunk_length_matches_spec(geometry: &Geometry, data_size: u64, chunk_index: u32) -> u64 {
    let chunk_length = geometry
        .chunk_len(data_size, chunk_index)
        .expect("chunk_index was drawn below chunk_count");
    let expected = spec_chunk_length(geometry.chunk_size(), data_size, chunk_index);
    assert_eq!(chunk_length, expected, "chunk {chunk_index}");
    assert!(
        (1..=geometry.chunk_size()).contains(&chunk_length),
        "chunk_len {chunk_length} is outside 1..={}",
        geometry.chunk_size()
    );
    chunk_length
}

fn check_segments(geometry: &Geometry, data_size: u64, chunk_index: u32) {
    for segment_index in 0..geometry.segments_per_chunk() {
        let segment_length = geometry
            .segment_len(data_size, chunk_index, segment_index)
            .expect("indexes are in range");
        let expected = spec_segment_length(
            geometry.chunk_size(),
            geometry.segment_size(),
            data_size,
            chunk_index,
            segment_index,
        );
        assert_eq!(
            segment_length, expected,
            "segment {segment_index} of chunk {chunk_index}"
        );
        assert!(segment_length <= geometry.segment_size());
    }
}

/// `min(chunk_size, n − c × chunk_size)` for `c < C` (spec §2).
fn spec_chunk_length(chunk_size: u64, data_size: u64, chunk_index: u32) -> u64 {
    let start = u64::from(chunk_index)
        .checked_mul(chunk_size)
        .expect("c < C and MAX_CHUNK_COUNT * chunk_size fits u64");
    let remaining = data_size
        .checked_sub(start)
        .expect("c < C implies the chunk starts below data_size");
    remaining.min(chunk_size)
}

/// `segment_len` (spec §2). The subtraction runs only when the start is below `n`.
fn spec_segment_length(
    chunk_size: u64,
    segment_size: u64,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
) -> u64 {
    let chunk_start = u64::from(chunk_index)
        .checked_mul(chunk_size)
        .expect("c < C and MAX_CHUNK_COUNT * chunk_size fits u64");
    let segment_offset = u64::from(segment_index)
        .checked_mul(segment_size)
        .expect("j < segments_per_chunk, so the offset is below chunk_size");
    let start = chunk_start
        .checked_add(segment_offset)
        .expect("the segment start is at most max_data_size");
    if start >= data_size {
        return 0;
    }
    data_size
        .checked_sub(start)
        .expect("segment start is below data_size")
        .min(segment_size)
}
