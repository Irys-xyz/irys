//! Consecutive segment range proofs (spec §5, §9).

use std::cell::Cell;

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

fn to_usize(n: u64) -> usize {
    usize::try_from(n).unwrap()
}

struct Fixture {
    g: Geometry,
    data: Vec<u8>,
    tree: DataTree,
    com: DataCommitment,
}

impl Fixture {
    fn new(g: Geometry, data: Vec<u8>) -> Self {
        let tree = DataTree::from_bytes(g, &data).unwrap();
        let com = tree.data_commitment();
        Self { g, data, tree, com }
    }

    fn seq(len: usize) -> Self {
        Self::new(Geometry::TESTING, (0..len).map(|v| v as u8).collect())
    }

    fn pattern(len: usize) -> Self {
        Self::new(Geometry::TESTING, super::pattern(len))
    }

    fn size(&self) -> u64 {
        self.tree.data_size()
    }

    fn seg_count(&self) -> u64 {
        u64::try_from(self.data.len())
            .expect("upload fits u64")
            .div_ceil(self.g.segment_size())
    }

    fn spc(&self) -> u64 {
        u64::from(self.g.segments_per_chunk())
    }

    fn chunk(&self, idx: u32) -> &[u8] {
        let cs = to_usize(self.g.chunk_size());
        let start = usize::try_from(idx).unwrap() * cs;
        &self.data[start..start.saturating_add(cs).min(self.data.len())]
    }

    fn segment(&self, global: u64) -> &[u8] {
        let (c, s) = (
            u32::try_from(global / self.spc()).unwrap(),
            u32::try_from(global % self.spc()).unwrap(),
        );
        let start = to_usize(global * self.g.segment_size());
        let len = to_usize(self.g.segment_len(self.size(), c, s).unwrap());
        &self.data[start..start + len]
    }

    fn range_bytes(&self, first: u64, count: u64) -> &[u8] {
        let start = to_usize(first * self.g.segment_size());
        let end = usize::try_from((first + count) * self.g.segment_size())
            .unwrap_or(usize::MAX)
            .min(self.data.len());
        &self.data[start..end]
    }

    fn range_chunks(&self, first: u64, count: u64) -> (&[u8], &[u8]) {
        let c0 = u32::try_from(first / self.spc()).unwrap();
        let c1 = u32::try_from((first + count - 1) / self.spc()).unwrap();
        (self.chunk(c0), self.chunk(c1))
    }

    fn range_proof(&self, first: u64, count: u64) -> DataPath {
        let (a, b) = self.range_chunks(first, count);
        self.tree.segment_range_proof(first, count, a, b).unwrap()
    }

    fn verify_range(&self, first: u64, bytes: &[u8], proof: &[u8]) -> Result<(), VerifyError> {
        verify_segment_range(&self.g, &self.com, self.size(), first, bytes, proof)
    }

    fn verify_chunk_range(
        &self,
        start: u32,
        count: u32,
        part: &[u8],
    ) -> Result<Vec<NodeHash>, VerifyError> {
        verify_chunk_root_range(&self.g, &self.com, self.size(), start, count, part)
    }

    /// Stored paths of chunks `[start, end)`.
    fn stored_paths(&self, start: u32, end: u32) -> Vec<DataPath> {
        (start..end)
            .map(|c| self.tree.chunk_proof(c).unwrap())
            .collect()
    }

    fn range_from_paths<P: AsRef<[u8]>>(
        &self,
        first: u64,
        count: u64,
        paths: &[P],
        a: &[u8],
        b: &[u8],
    ) -> Result<DataPath, VerifyError> {
        segment_range_proof_from_chunk_proofs(
            &self.g,
            &self.com,
            self.size(),
            first,
            count,
            paths,
            a,
            b,
        )
    }

    fn chunk_range_from_paths<P: AsRef<[u8]>>(
        &self,
        start: u32,
        paths: &[P],
    ) -> Result<DataPath, VerifyError> {
        chunk_root_range_proof(&self.g, &self.com, self.size(), start, paths)
    }

    fn assert_same_acceptance(&self, global: u64, c: u32, s: u32, bytes: &[u8], proof: &[u8]) {
        let range = self.verify_range(global, bytes, proof);
        // A one-segment range proof is the single-segment proof without `be16(s)`.
        let mut seg_proof = u16::try_from(s).unwrap().to_be_bytes().to_vec();
        seg_proof.extend_from_slice(proof);
        let seg = verify_segment(&self.g, &self.com, self.size(), c, s, bytes, &seg_proof);
        assert_eq!(
            range.is_ok(),
            seg.is_ok(),
            "seg {global}: {range:?} vs {seg:?}"
        );
    }
}

#[test]
fn chunk_range_part_makes_the_same_segment_range_proof() {
    let f = Fixture::seq(117);
    // One chunk, a range that crosses a chunk boundary, and the partial last segment.
    for (first, count) in [(1, 2), (3, 3), (12, 3)] {
        let (first_bytes, last_bytes) = f.range_chunks(first, count);
        let first_chunk = u32::try_from(first / f.spc()).unwrap();
        let last_chunk = u32::try_from((first + count - 1) / f.spc()).unwrap();
        let part = f
            .tree
            .chunk_root_range_proof(first_chunk, last_chunk - first_chunk + 1)
            .unwrap();
        let from_part = segment_range_proof_from_chunk_range_part(
            &f.g,
            &f.com,
            f.size(),
            first,
            count,
            &part,
            first_bytes,
            last_bytes,
        )
        .unwrap();
        let from_tree = f
            .tree
            .segment_range_proof(first, count, first_bytes, last_bytes)
            .unwrap();
        assert_eq!(from_part, from_tree, "first={first} count={count}");
        let bytes = f.range_bytes(first, count);
        assert!(f.verify_range(first, bytes, &from_part).is_ok());
    }
}

#[test]
fn chunk_range_part_segment_proof_rejects_a_wrong_end_chunk_and_a_changed_part() {
    let f = Fixture::seq(117);
    let (first, count) = (3_u64, 3_u64);
    let (first_bytes, last_bytes) = f.range_chunks(first, count);
    let part = f.tree.chunk_root_range_proof(0, 2).unwrap();
    let build = |part: &[u8], last: &[u8]| {
        segment_range_proof_from_chunk_range_part(
            &f.g,
            &f.com,
            f.size(),
            first,
            count,
            part,
            first_bytes,
            last,
        )
    };
    let mut wrong_last = last_bytes.to_vec();
    wrong_last[0] ^= 1;
    assert_eq!(
        build(&part, &wrong_last),
        Err(VerifyError::ChunkRootMismatch)
    );
    let part = part.into_bytes();
    let items = 2 * CHUNK_ROOT_ITEM_SIZE;
    assert!(part.len() > items);
    assert_eq!((part.len() - items) % HASH_SIZE, 0);
    let mut changed = part.clone();
    changed[part.len() - HASH_SIZE] ^= 1;
    assert_eq!(
        build(&changed, last_bytes),
        Err(VerifyError::CommitmentMismatch)
    );
    let mut wider = part.clone();
    wider.push(0);
    assert_eq!(
        build(&wider, last_bytes),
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
    let f = Fixture::seq(117);
    let one_paths = f.stored_paths(0, 1);
    let one_part = f.tree.chunk_root_range_proof(0, 1).unwrap();
    let (one_first, one_last) = f.range_chunks(0, 4);
    assert_eq!(one_first, one_last);
    let two_paths = f.stored_paths(0, 2);
    let two_part = f.tree.chunk_root_range_proof(0, 2).unwrap();
    let (two_first, two_last) = f.range_chunks(0, 8);
    assert_ne!(two_first, two_last);

    let from_paths =
        |count, paths: &[DataPath], first, last| f.range_from_paths(0, count, paths, first, last);
    let from_part = |count, part: &[u8], first, last| {
        segment_range_proof_from_chunk_range_part(
            &f.g,
            &f.com,
            f.size(),
            0,
            count,
            part,
            first,
            last,
        )
    };
    let hashes = |build: &dyn Fn()| {
        let _ = crate::chunk::take_chunk_root_calls();
        build();
        crate::chunk::take_chunk_root_calls()
    };
    assert_eq!(
        hashes(&|| {
            from_paths(4, &one_paths, one_first, one_last).expect("one chunk from paths");
        }),
        1,
        "one chunk from paths is hashed once"
    );
    assert_eq!(
        hashes(&|| {
            from_part(4, &one_part, one_first, one_last).expect("one chunk from a part");
        }),
        1,
        "one chunk from a part is hashed once"
    );
    assert_eq!(
        hashes(&|| {
            from_paths(8, &two_paths, two_first, two_last).expect("two chunks from paths");
        }),
        2,
        "distinct endpoints from paths are hashed twice"
    );
    assert_eq!(
        hashes(&|| {
            from_part(8, &two_part, two_first, two_last).expect("two chunks from a part");
        }),
        2,
        "distinct endpoints from a part are hashed twice"
    );

    let mut wrong = one_first.to_vec();
    wrong[0] ^= 1;
    assert_eq!(
        from_part(4, &one_part, &wrong, &wrong),
        Err(VerifyError::ChunkRootMismatch)
    );

    let short = &one_first[..one_first.len() - 1];
    assert_eq!(
        from_part(4, &one_part, short, short),
        Err(VerifyError::InvalidChunkLength {
            expected: u64::try_from(one_first.len()).unwrap(),
            actual: u64::try_from(short.len()).unwrap(),
        })
    );
}

/// Returns `first` on the first call and `second` on every later call.
struct AlternatingBytes<'a> {
    first: &'a [u8],
    second: &'a [u8],
    calls: Cell<usize>,
}

impl<'a> AlternatingBytes<'a> {
    fn new(first: &'a [u8], second: &'a [u8]) -> Self {
        Self {
            first,
            second,
            calls: Cell::new(0),
        }
    }
}

impl AsRef<[u8]> for AlternatingBytes<'_> {
    fn as_ref(&self) -> &[u8] {
        let call = self.calls.get();
        self.calls.set(call + 1);
        if call == 0 { self.first } else { self.second }
    }
}

proptest! {
    #![proptest_config(strategies::case_config(RANGE_CASES))]

    #[test]
    fn range_proofs_round_trip_match_individual_proofs_and_cover_prefixes(
        upload in strategies::honest_upload()
    ) {
        let f = Fixture::new(upload.geometry, upload.bytes);
        let segs = f.seg_count();
        let first = upload.probe % segs;
        let count = upload.probe.rotate_left(23) % (segs - first) + 1;

        // Round-trip & differential against individual segment proofs.
        let rp = f.range_proof(first, count);
        f.verify_range(first, f.range_bytes(first, count), &rp).unwrap();
        for global in first..first + count {
            let (c, s) = (
                u32::try_from(global / f.spc()).unwrap(),
                u32::try_from(global % f.spc()).unwrap(),
            );
            let proof = f.tree.segment_proof(c, s, f.chunk(c)).unwrap();
            verify_segment(&f.g, &f.com, f.size(), c, s, f.segment(global), &proof).unwrap();
        }

        // Prefix from segment 0 covers an arbitrary byte prefix.
        let prefix_size = to_usize(upload.probe % u64::try_from(f.data.len()).unwrap() + 1);
        let prefix_segs = u64::try_from(prefix_size).unwrap().div_ceil(f.g.segment_size());
        let prefix_bytes = f.range_bytes(0, prefix_segs);
        let prefix_proof = f.range_proof(0, prefix_segs);
        f.verify_range(0, prefix_bytes, &prefix_proof).unwrap();
        assert!(prefix_bytes.starts_with(&f.data[..prefix_size]));
    }
}

#[test]
fn one_segment_range_proof_matches_segment_proof_and_verifier_acceptance() {
    let f = Fixture::seq(117);
    for global in 0..f.seg_count() {
        let (c, s) = (
            u32::try_from(global / f.spc()).unwrap(),
            u32::try_from(global % f.spc()).unwrap(),
        );
        let (chunk, bytes) = (f.chunk(c), f.segment(global));
        let rp = f.tree.segment_range_proof(global, 1, chunk, chunk).unwrap();
        let sp = f.tree.segment_proof(c, s, chunk).unwrap();
        let embedded = u16::try_from(s).unwrap().to_be_bytes();
        assert_eq!(&sp[..size_of::<u16>()], &embedded, "seg {global}");
        assert_eq!(&sp[size_of::<u16>()..], rp.as_bytes(), "seg {global}");

        f.assert_same_acceptance(global, c, s, bytes, &rp);
        let mut flipped_b = bytes.to_vec();
        flipped_b[0] ^= 1;
        f.assert_same_acceptance(global, c, s, &flipped_b, &rp);
        for i in 0..rp.len() {
            let mut flipped_p = rp.clone().into_bytes();
            flipped_p[i] ^= 1;
            f.assert_same_acceptance(global, c, s, bytes, &flipped_p);
        }
    }
}

#[test]
fn ranges_cover_boundaries_prehashed_builder_and_padding_empty_subtree() {
    let f = Fixture::seq(117);
    for (first, count) in [
        (0, 1),  // first segment
        (2, 2),  // inside one chunk
        (3, 2),  // across a chunk boundary
        (4, 4),  // one whole chunk
        (0, 8),  // whole chunks
        (14, 1), // partial last segment
        (0, 15), // whole data
    ] {
        f.verify_range(
            first,
            f.range_bytes(first, count),
            &f.range_proof(first, count),
        )
        .unwrap();
    }

    // A prehashed builder produces the same range proof.
    let mut builder = crate::DataTreeBuilder::new(f.g);
    for c in 0..f.tree.chunk_count() {
        let chunk = f.chunk(c);
        let root = crate::chunk_root(&f.g, chunk).unwrap();
        builder
            .push_chunk_root(root, u64::try_from(chunk.len()).unwrap())
            .unwrap();
    }
    let (a, b) = f.range_chunks(3, 7);
    assert_eq!(
        builder
            .finish()
            .unwrap()
            .segment_range_proof(3, 7, a, b)
            .unwrap(),
        f.range_proof(3, 7)
    );

    // Chunk count 5 (141 bytes). The range crosses from chunk 3 into the two data
    // segments of the short last chunk. Its last segment has five bytes, and the
    // other half of the chunk is the required empty(1) boundary subtree.
    let pad = Fixture::seq(141);
    let (bytes, proof) = (pad.range_bytes(15, 3), pad.range_proof(15, 3));
    assert_eq!(bytes.len(), 2 * to_usize(pad.g.segment_size()) + 5);
    assert_eq!(
        &proof[2 * HASH_SIZE..3 * HASH_SIZE],
        empty(SubtreeHeight::new(1).unwrap()).as_bytes()
    );
    pad.verify_range(15, bytes, &proof).unwrap();
}

#[test]
fn mainnet_max_tail_ranges_overflow_guards_and_endpoint_boundary_counts() {
    let g = Geometry::MAINNET;
    let max_n = g.max_data_size();
    assert_eq!(max_n, u64::from(MAX_CHUNK_COUNT) * g.chunk_size());

    // Maximum upload tail ranges verify without large allocations.
    for n in [max_n - 1, max_n] {
        for count in [1_u32, 2] {
            let (first, bytes, proof, com) = synthetic_tail_range(&g, n, count);
            verify_segment_range(&g, &com, n, first, &bytes, &proof)
                .unwrap_or_else(|e| panic!("max tail n={n} first={first} count={count}: {e}"));
        }
    }

    // Overflowing segment end inputs are rejected before multiplication.
    let com = data_commitment(
        &g,
        &DataRoot::from_hash(NodeHash::from([0_u8; HASH_SIZE])),
        max_n,
    );
    let seg_len = to_usize(g.segment_size());
    let bytes = vec![0_u8; 2 * seg_len];
    let overflow_first = u64::MAX / g.segment_size();
    assert!((overflow_first + 2).checked_mul(g.segment_size()).is_none());
    for (first, slice, expected_count) in [
        (overflow_first, bytes.as_slice(), 2_u64),
        (u64::MAX, &bytes[..seg_len], 1_u64),
    ] {
        assert!(matches!(
            verify_segment_range(&g, &com, max_n, first, slice, &[]),
            Err(VerifyError::Size(SizeError::SegmentRangeOutOfRange {
                first_segment, segment_count, ..
            })) if first_segment == first && segment_count == expected_count
        ));
    }

    // Full interior chunks add no boundary sibling; 5 TiB walks endpoints only.
    assert_eq!(boundary_hash_count(0, 64, 64), 0);
    assert_eq!(boundary_hash_count(0, 4, 4), 0);
    // 5 TiB at mainnet chunk size: walking 20,971,520 interiors would add nothing.
    // The v2 part lists one chunk-root item per chunk, while boundary hashing stays at the ends.
    let cc: u32 = 20_971_520;
    let n = u64::from(cc) * g.chunk_size();
    let range = validate_segment_range(&g, n, 1, n / g.segment_size() - 2).unwrap();
    let w = g.segments_per_chunk();
    let (c0, c1) = (range.first_chunk(&g), range.last_chunk(&g));
    let ((s0, e0), (s1, e1)) = (range.in_chunk(&g, c0), range.in_chunk(&g, c1));
    let in_chunk = boundary_hash_count(s0, e0, w) + boundary_hash_count(s1, e1, w);
    assert_eq!(in_chunk_boundary_len(&g, range), in_chunk * HASH_SIZE);
    let chunk_b = boundary_hash_count(c0, c1 + 1, cc);
    let chunks = range.chunks(&g);
    let items = usize::try_from(chunks.end - chunks.start).unwrap() * CHUNK_ROOT_ITEM_SIZE;
    assert_eq!(
        chunk_range_part_len(cc, chunks).unwrap(),
        items + chunk_b * HASH_SIZE
    );
    assert!(c1 - c0 > 1_000_000 && in_chunk + chunk_b < 128);
}

#[test]
fn invalid_ranges_mutations_swapped_boundaries_and_fake_empty_are_rejected() {
    let f = Fixture::seq(117);
    let (first, count) = (3_u64, 7_u64);
    let (bytes, proof) = (f.range_bytes(first, count), f.range_proof(first, count));
    let (a, b) = f.range_chunks(first, count);

    for (s, c, ca, cb) in [(0, 0, a, a), (14, 2, b, b)] {
        assert!(matches!(
            f.tree.segment_range_proof(s, c, ca, cb),
            Err(ProofError::Size(SizeError::SegmentRangeOutOfRange { .. }))
        ));
    }
    assert!(matches!(
        f.verify_range(0, &[], &proof),
        Err(VerifyError::Size(SizeError::SegmentRangeOutOfRange { .. }))
    ));
    for shifted in [first + 1, first + f.spc()] {
        assert!(f.verify_range(shifted, bytes, &proof).is_err());
    }

    let mut flipped_b = bytes.to_vec();
    flipped_b[0] ^= 1;
    assert_eq!(
        f.verify_range(first, &flipped_b, &proof),
        Err(VerifyError::ChunkRootMismatch)
    );
    for i in 0..proof.len() {
        let mut flipped = proof.clone().into_bytes();
        flipped[i] ^= 1;
        assert!(f.verify_range(first, bytes, &flipped).is_err());
    }
    let mut long_p = proof.clone().into_bytes();
    long_p.extend([0; HASH_SIZE]);
    for bad in [&proof[..proof.len() - HASH_SIZE], long_p.as_slice()] {
        assert!(matches!(
            f.verify_range(first, bytes, bad),
            Err(VerifyError::InvalidProofLength { .. })
        ));
    }
    assert!(matches!(
        f.verify_range(first, &bytes[..bytes.len() - 1], &proof),
        Err(VerifyError::InvalidSegmentRangeLength { .. })
    ));
    let mut long_b = bytes.to_vec();
    long_b.push(0);
    assert!(f.verify_range(first, &long_b, &proof).is_err());
    assert!(verify_segment_range(&f.g, &f.com, f.size() - 1, first, bytes, &proof).is_err());
    let wrong_g = Geometry::new(32, 2).unwrap();
    assert!(verify_segment_range(&wrong_g, &f.com, f.size(), first, bytes, &proof).is_err());

    // Segments 3..=8: last of chunk 0, all of chunk 1, first of chunk 2.
    let (b6, p6) = (f.range_bytes(3, 6), f.range_proof(3, 6).into_bytes());
    f.verify_range(3, b6, &p6).unwrap();
    // `b(first)` and `b(last)` are two hashes each.
    let in_chunk = 4 * HASH_SIZE;
    assert_eq!(
        p6[in_chunk..in_chunk + size_of::<u32>()],
        0_u32.to_be_bytes()
    );
    let mut swapped = p6.clone();
    swapped[..in_chunk].rotate_left(2 * HASH_SIZE);
    assert_ne!(swapped, p6);
    assert_eq!(
        f.verify_range(3, b6, &swapped),
        Err(VerifyError::ChunkRootMismatch)
    );
    let mut wrong_mid = p6.clone();
    wrong_mid[in_chunk + CHUNK_ROOT_ITEM_SIZE + size_of::<u32>()] ^= 1;
    assert_eq!(
        f.verify_range(3, b6, &wrong_mid),
        Err(VerifyError::CommitmentMismatch)
    );
    // Wrong bytes and a wrong part together: the part is checked first.
    let mut wrong_b = b6.to_vec();
    wrong_b[0] ^= 1;
    assert_eq!(
        f.verify_range(3, &wrong_b, &p6),
        Err(VerifyError::ChunkRootMismatch)
    );
    assert_eq!(
        f.verify_range(3, &wrong_b, &wrong_mid),
        Err(VerifyError::CommitmentMismatch)
    );
    let mut reordered = p6;
    reordered.rotate_left(in_chunk);
    assert!(f.verify_range(3, b6, &reordered).is_err());

    // A non-empty hash cannot replace a required empty(0) boundary even under a
    // forged commitment rebuilt from that stand-in hash.
    let seg14 = f.range_bytes(14, 1);
    let mut forged = f.range_proof(14, 1).into_bytes();
    let stand_in = NodeHash::from([0xAB; HASH_SIZE]);
    forged[..HASH_SIZE].copy_from_slice(stand_in.as_bytes());
    let lvl1 =
        NodeHash::from(<[u8; HASH_SIZE]>::try_from(&forged[HASH_SIZE..2 * HASH_SIZE]).unwrap());
    let root = node(&lvl1, &node(&leaf(seg14), &stand_in));
    let (ps, ss) = (2 * HASH_SIZE, 2 * HASH_SIZE + CHUNK_ROOT_ITEM_SIZE);
    forged[ps..ss].copy_from_slice(&chunk_root_item(3, &root));
    let climbed = climb(chunk_leaf(3, &root), 3, f.tree.chunk_count(), &forged[ss..]).unwrap();
    let mal_com = data_commitment(&f.g, &DataRoot::from_hash(climbed), f.size());
    assert_eq!(
        verify_segment_range(&f.g, &mal_com, f.size(), 14, seg14, &forged),
        Err(VerifyError::CommitmentMismatch)
    );
}

#[test]
fn stored_chunk_paths_make_the_full_tree_proof_for_every_range() {
    // Sizes cover partial/complete last chunks in 1..=5 chunk trees (odd widths hit pair-and-carry).
    for n in [1, 31, 32, 33, 63, 64, 65, 95, 96, 97, 117, 129] {
        let f = Fixture::seq(n);
        let segs = f.seg_count();
        for first in 0..segs {
            for count in 1..=segs - first {
                let c0 = u32::try_from(first / f.spc()).unwrap();
                let c1 = u32::try_from((first + count - 1) / f.spc()).unwrap();
                let (a, b) = f.range_chunks(first, count);
                let paths = f.stored_paths(c0, c1 + 1);
                let from_paths = f.range_from_paths(first, count, &paths, a, b).unwrap();
                assert_eq!(
                    from_paths,
                    f.range_proof(first, count),
                    "n={n} {first}+{count}"
                );
            }
        }
    }
}

#[test]
fn chunk_path_builder_and_boundary_chunk_inputs_reject_tampering() {
    let f = Fixture::seq(117);
    let (first, count) = (3, 7);
    let (a, b) = f.range_chunks(first, count);
    let other = f.chunk(1);
    let paths = f.stored_paths(0, 3);
    let build = |p: &[DataPath], fa: &[u8], fb: &[u8]| f.range_from_paths(first, count, p, fa, fb);
    build(&paths, a, b).unwrap();

    // Boundary chunk lengths and contents are checked before proof generation.
    for (fa, fb) in [(&a[..a.len() - 1], b), (a, &b[..b.len() - 1])] {
        assert!(matches!(
            f.tree.segment_range_proof(first, count, fa, fb),
            Err(ProofError::InvalidChunkLength { .. })
        ));
    }
    let (mut bad_a, mut bad_b) = (a.to_vec(), b.to_vec());
    bad_a[0] ^= 1;
    bad_b[0] ^= 1;
    for (fa, fb) in [(bad_a.as_slice(), b), (a, bad_b.as_slice())] {
        assert_eq!(build(&paths, fa, fb), Err(VerifyError::ChunkRootMismatch));
    }
    for (fa, fb) in [
        (bad_a.as_slice(), b),
        (a, bad_b.as_slice()),
        (other, b),
        (a, other),
    ] {
        assert_eq!(
            f.tree.segment_range_proof(first, count, fa, fb),
            Err(ProofError::ChunkRootMismatch)
        );
    }

    // The index and root of every path reach the result.
    for pi in 0..paths.len() {
        for bi in [0, size_of::<u32>()] {
            let mut changed = paths.clone();
            let mut raw = changed[pi].clone().into_bytes();
            raw[bi] ^= 1;
            changed[pi] = DataPath::from_untrusted_bytes(raw);
            assert!(build(&changed, a, b).is_err(), "path {pi} byte {bi}");
        }
    }
    let mut short = paths.clone();
    short[1] = DataPath::from_untrusted_bytes(paths[1][..CHUNK_ROOT_ITEM_SIZE].to_vec());
    assert!(matches!(
        build(&short, a, b),
        Err(VerifyError::InvalidProofLength { .. })
    ));

    // Exactly one path per covered chunk, in order.
    for wrong in [&paths[..2], &f.stored_paths(0, 4)] {
        assert_eq!(
            build(wrong, a, b),
            Err(VerifyError::ChunkPathCountMismatch {
                expected: 3,
                actual: wrong.len()
            })
        );
    }
    assert!(
        build(
            &[paths[1].clone(), paths[0].clone(), paths[2].clone()],
            a,
            b
        )
        .is_err()
    );

    // One-chunk range: unequal endpoint slices fail on all three builders, before a truncated path.
    let f64 = Fixture::seq(64);
    let chunk = f64.chunk(0);
    let mut diff = chunk.to_vec();
    diff[0] ^= 1;
    assert_eq!(
        f64.tree.segment_range_proof(1, 2, chunk, &diff),
        Err(ProofError::ChunkRootMismatch)
    );
    let path = f64.tree.chunk_proof(0).unwrap();
    let mut trunc = path.clone().into_bytes();
    trunc.pop();
    for p in [path, DataPath::from_untrusted_bytes(trunc)] {
        assert_eq!(
            f64.range_from_paths(1, 2, &[p], chunk, &diff),
            Err(VerifyError::ChunkRootMismatch)
        );
    }
    let part = f64.tree.chunk_root_range_proof(0, 1).unwrap();
    segment_range_proof_from_chunk_range_part(
        &f64.g,
        &f64.com,
        f64.size(),
        1,
        2,
        &part,
        chunk,
        chunk,
    )
    .expect("equal end slices");
    assert_eq!(
        segment_range_proof_from_chunk_range_part(
            &f64.g,
            &f64.com,
            f64.size(),
            1,
            2,
            &part,
            chunk,
            &diff,
        ),
        Err(VerifyError::ChunkRootMismatch)
    );
}

#[test]
fn chunk_range_part_opens_every_root_and_rejects_bad_indexes_roots_and_lengths() {
    for cc in 1_u32..=9 {
        let f = Fixture::pattern(to_usize(u64::from(cc) * Geometry::TESTING.chunk_size() - 5));
        for start in 0..cc {
            for end in start + 1..=cc {
                let count = end - start;
                let part = f.tree.chunk_root_range_proof(start, count).unwrap();
                assert_eq!(
                    f.chunk_range_from_paths(start, &f.stored_paths(start, end))
                        .unwrap(),
                    part
                );
                if count == 1 {
                    assert_eq!(part, f.tree.chunk_proof(start).unwrap());
                }
                let roots: Vec<NodeHash> = (start..end)
                    .map(|c| f.tree.chunk_root(c).unwrap())
                    .collect();
                assert_eq!(f.verify_chunk_range(start, count, &part), Ok(roots));
                // The part does not verify for a moved or resized range.
                for (os, oc) in [
                    (start + 1, count),
                    (start.wrapping_sub(1), count),
                    (start, count + 1),
                    (start, count - 1),
                ] {
                    assert!(f.verify_chunk_range(os, oc, &part).is_err());
                }
            }
        }
    }

    // Negative checks on a 6-chunk tree, range [1, 4).
    let f = Fixture::pattern(6 * 32);
    let part = f.tree.chunk_root_range_proof(1, 3).unwrap().into_bytes();
    f.verify_chunk_range(1, 3, &part).unwrap();

    let mut wrong_idx = part.clone();
    wrong_idx[CHUNK_ROOT_ITEM_SIZE + 3] = 9;
    assert_eq!(
        f.verify_chunk_range(1, 3, &wrong_idx),
        Err(VerifyError::ChunkIndexMismatch {
            expected: 2,
            actual: 9
        })
    );
    let mut wrong_root = part.clone();
    wrong_root[CHUNK_ROOT_ITEM_SIZE + size_of::<u32>()] ^= 1;
    assert_eq!(
        f.verify_chunk_range(1, 3, &wrong_root),
        Err(VerifyError::CommitmentMismatch)
    );
    let boundary = 3 * CHUNK_ROOT_ITEM_SIZE;
    assert_eq!(part.len(), boundary + 2 * HASH_SIZE, "left and right");
    let mut swapped = part.clone();
    swapped[boundary..].rotate_left(HASH_SIZE);
    assert_ne!(swapped, part);
    assert_eq!(
        f.verify_chunk_range(1, 3, &swapped),
        Err(VerifyError::CommitmentMismatch)
    );
    for len in [
        0,
        part.len() - HASH_SIZE,
        part.len() - 1,
        part.len() + HASH_SIZE,
    ] {
        let mut resized = part.clone();
        resized.resize(len, 0);
        assert_eq!(
            f.verify_chunk_range(1, 3, &resized),
            Err(VerifyError::InvalidProofLength {
                expected: part.len(),
                actual: len
            })
        );
    }
}

#[test]
fn path_inputs_are_read_once_and_one_chunk_range_hashes_chunk_once() {
    let flip = |mut v: Vec<u8>, idx: usize| {
        v[idx] ^= 1;
        v
    };
    let f64 = Fixture::pattern(64);
    let h1 = f64.tree.chunk_proof(1).unwrap().into_bytes();
    let f1 = flip(h1.clone(), h1.len() - 1);
    let p1 = [AlternatingBytes::new(&h1, &f1)];
    f64.chunk_range_from_paths(1, &p1).expect("first read only");
    assert_eq!(p1[0].calls.get(), 1);

    let h0 = f64.tree.chunk_proof(0).unwrap().into_bytes();
    let f0 = flip(h0.clone(), size_of::<u32>());
    let p0 = [AlternatingBytes::new(&h0, &f0)];
    let c0 = f64.chunk(0);
    f64.range_from_paths(0, f64.spc(), &p0, c0, c0)
        .expect("first read only");
    assert_eq!(p0[0].calls.get(), 1);

    // Three-chunk slice reads each input once; pre-validation rejections read none.
    let f96 = Fixture::pattern(96);
    let honest: Vec<Vec<u8>> = (0..3)
        .map(|i| f96.tree.chunk_proof(i).unwrap().into_bytes())
        .collect();
    let flipped: Vec<Vec<u8>> = honest
        .iter()
        .map(|p| flip(p.clone(), p.len() - 1))
        .collect();
    let adapters: Vec<_> = honest
        .iter()
        .zip(&flipped)
        .map(|(a, b)| AlternatingBytes::new(a, b))
        .collect();
    let reset = || adapters.iter().for_each(|a| a.calls.set(0));
    let expect_calls = |n: usize| assert!(adapters.iter().all(|a| a.calls.get() == n));

    f96.chunk_range_from_paths(0, &adapters).unwrap();
    expect_calls(1);
    reset();
    assert!(
        f96.chunk_range_from_paths(0, &[&adapters[0], &adapters[1], &adapters[2], &adapters[0]])
            .is_err()
    );
    expect_calls(0);

    let (a, b) = f96.range_chunks(0, 12);
    reset();
    f96.range_from_paths(0, 12, &adapters, a, b).unwrap();
    expect_calls(1);
    reset();
    assert!(matches!(
        f96.range_from_paths(0, 12, &adapters[..2], a, b),
        Err(VerifyError::ChunkPathCountMismatch { .. })
    ));
    expect_calls(0);
    reset();
    assert!(matches!(
        f96.range_from_paths(0, 0, &adapters, a, b),
        Err(VerifyError::Size(SizeError::SegmentRangeOutOfRange { .. }))
    ));
    expect_calls(0);

    // One-chunk segment range proof hashes the chunk once; two-chunk hashes both ends.
    let fseq = Fixture::seq(64);
    let (ch0, ch1) = (fseq.chunk(0), fseq.chunk(1));
    let _ = crate::chunk::take_chunk_root_calls();
    fseq.tree
        .segment_range_proof(0, fseq.spc() * 2, ch0, ch1)
        .unwrap();
    assert_eq!(crate::chunk::take_chunk_root_calls(), 2);
    let _ = crate::chunk::take_chunk_root_calls();
    fseq.tree.segment_range_proof(0, 1, ch0, ch0).unwrap();
    assert_eq!(crate::chunk::take_chunk_root_calls(), 1);
}

#[test]
fn segment_in_chunk_openings_and_rejections() {
    let f = Fixture::pattern(117);
    for (chunk, c) in f.data.chunks(32).zip(0_u32..) {
        let path = f.tree.chunk_proof(c).unwrap();
        let root = crate::verify_chunk_root(&f.g, &f.com, f.size(), c, &path).unwrap();
        for s in 0..f.g.segments_per_chunk() {
            let sibs = crate::segment_in_chunk_siblings(&f.g, f.size(), c, s, chunk).unwrap();
            let mut sp = u16::try_from(s).unwrap().to_be_bytes().to_vec();
            sp.extend(sibs.clone().into_bytes());
            sp.extend_from_slice(&path);
            assert_eq!(sp, f.tree.segment_proof(c, s, chunk).unwrap().into_bytes());
            let start = (usize::try_from(s).unwrap() * 8).min(chunk.len());
            let seg = &chunk[start..(start + 8).min(chunk.len())];
            let check = |r: &NodeHash, sb: &[u8]| {
                crate::verify_segment_in_chunk(&f.g, r, f.size(), c, s, seg, sb)
            };
            check(&root, &sibs).unwrap();
            assert_eq!(
                check(&NodeHash::from([7; HASH_SIZE]), &sibs),
                Err(VerifyError::ChunkRootMismatch)
            );
            assert_eq!(
                check(&root, &sibs[..HASH_SIZE]),
                Err(VerifyError::InvalidProofLength {
                    expected: 2 * HASH_SIZE,
                    actual: HASH_SIZE
                })
            );
        }
    }

    // 20 bytes in testing geometry: one chunk, three data segments, one empty leaf.
    let p = Fixture::pattern(20);
    assert_eq!((p.size(), p.g.chunk_count(p.size()).unwrap()), (20, 1));
    let spc = p.g.segments_per_chunk();
    let sibs = |c, s, bytes: &[u8]| crate::segment_in_chunk_siblings(&p.g, 20, c, s, bytes);
    let vseg = |r: &NodeHash, c, s, bytes: &[u8], sb: &[u8]| {
        crate::verify_segment_in_chunk(&p.g, r, 20, c, s, bytes, sb)
    };
    let full_chunk = vec![0x11; to_usize(p.g.chunk_size())];
    let mut long_chunk = p.data.clone();
    long_chunk.push(0);

    assert_eq!(
        sibs(1, 0, &full_chunk),
        Err(ProofError::Size(SizeError::ChunkIndexOutOfRange {
            chunk_index: 1,
            chunk_count: 1
        }))
    );
    assert_eq!(
        sibs(0, spc, &p.data),
        Err(ProofError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index: spc,
            segments_per_chunk: spc
        }))
    );
    for (bytes, actual) in [(&p.data[..19], 19_u64), (long_chunk.as_slice(), 21_u64)] {
        assert_eq!(
            sibs(0, 0, bytes),
            Err(ProofError::InvalidChunkLength {
                expected: 20,
                actual
            })
        );
    }

    let dummy = NodeHash::from([0x5a; HASH_SIZE]);
    assert_eq!(
        vseg(&dummy, 1, 0, &[1, 2, 3, 4], &[]),
        Err(VerifyError::Size(SizeError::ChunkIndexOutOfRange {
            chunk_index: 1,
            chunk_count: 1
        }))
    );
    assert_eq!(
        vseg(&dummy, 0, spc, &[1, 2, 3, 4], &[]),
        Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index: spc,
            segments_per_chunk: spc
        }))
    );
    for (bytes, actual) in [(&p.data[..7], 7_u64), (&p.data[..9], 9_u64)] {
        assert_eq!(
            vseg(&dummy, 0, 0, bytes, &[]),
            Err(VerifyError::InvalidSegmentLength {
                expected: 8,
                actual
            })
        );
    }

    // Segment 2 is the last data segment. Its level-0 sibling is leaf 3, past the
    // data, so replacing the required empty(0) with a non-empty hash must fail.
    let root =
        crate::verify_chunk_root(&p.g, &p.com, 20, 0, &p.tree.chunk_proof(0).unwrap()).unwrap();
    let (s, level, data_segs) = (2_u32, 0_u32, 3_u32);
    assert!(((s ^ 1) << level) >= data_segs);
    let honest = sibs(0, s, &p.data).unwrap();
    vseg(&root, 0, s, &p.data[16..20], &honest).unwrap();
    let mut filled = honest.into_bytes();
    filled[usize::try_from(level).unwrap() * HASH_SIZE] ^= 0xff;
    assert_eq!(
        vseg(&root, 0, s, &p.data[16..20], &filled),
        Err(VerifyError::CommitmentMismatch)
    );
}

fn synthetic_tail_range(
    g: &Geometry,
    data_size: u64,
    seg_count: u32,
) -> (u64, Vec<u8>, Vec<u8>, DataCommitment) {
    assert!((1..=2).contains(&seg_count));
    let cc = g.chunk_count(data_size).unwrap();
    let c = cc - 1;
    let local_start = g.segments_per_chunk() - seg_count;
    let first = u64::from(c) * u64::from(g.segments_per_chunk()) + u64::from(local_start);

    let (mut bytes, mut nodes) = (Vec::new(), Vec::new());
    for s in local_start..g.segments_per_chunk() {
        let len = to_usize(g.segment_len(data_size, c, s).unwrap());
        let seg = vec![u8::try_from(s).unwrap(); len];
        nodes.push(leaf(&seg));
        bytes.extend_from_slice(&seg);
    }

    let mut proof = Vec::new();
    let (mut start, mut end, mut width, mut level) = (
        local_start,
        g.segments_per_chunk(),
        g.segments_per_chunk(),
        0_u32,
    );
    while width > 1 {
        if start & 1 == 1 {
            let sib = NodeHash::from([u8::try_from(level + 1).unwrap(); HASH_SIZE]);
            proof.extend_from_slice(sib.as_bytes());
            nodes.insert(0, sib);
            start -= 1;
        }
        if end & 1 == 1 && end < width {
            let sib = NodeHash::from([u8::try_from(level + 65).unwrap(); HASH_SIZE]);
            proof.extend_from_slice(sib.as_bytes());
            nodes.push(sib);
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

    proof.extend(chunk_root_item(c, &nodes[0]));
    let mut chunk_sibs = Vec::new();
    for i in 0..depth(c, cc).unwrap() {
        let sib = NodeHash::from([u8::try_from(i + 97).unwrap(); HASH_SIZE]);
        proof.extend_from_slice(sib.as_bytes());
        chunk_sibs.extend_from_slice(sib.as_bytes());
    }
    let root = DataRoot::from_hash(climb(chunk_leaf(c, &nodes[0]), c, cc, &chunk_sibs).unwrap());
    (first, bytes, proof, data_commitment(g, &root, data_size))
}
