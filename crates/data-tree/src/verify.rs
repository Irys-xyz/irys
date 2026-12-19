//! Proof checks (spec §5).
//!
//! The order is fixed: range, byte length, proof length, the size witness, then
//! the climb. The climb starts at the chunk leaf `chunk_leaf(c, R_c)`. A chunk
//! proof is `32 × (depth(c, C) + 1)` bytes. A segment proof is
//! `32 × (h + depth(c, C) + 1)` bytes (spec §5). A length that is not a
//! multiple of 32 fails that check. Length checks run before any hashing
//! (spec §9). The empty-sibling pin runs in `verify_segment`'s in-chunk loop,
//! before `climb`: a sibling subtree that lies entirely past the data must be
//! `empty(ℓ)` (spec §5, §9).

use crate::chunk::chunk_root;
use crate::error::{SizeError, VerifyError};
use crate::geometry::{Geometry, SubtreeHeight};
use crate::hash::{
    self, chunk_leaf, empty, ingress_chunk_leaf, ingress_node, ingress_range_witness,
    ingress_segment_leaf, leaf, node, size_witness,
};
use crate::ingress::{signer_chunk_root, signer_empty_table};
use crate::range::{range_proof_hash_count, segment_range_byte_len, validate_segment_range};
use crate::shape::{SiblingSide, climb, depth, path_steps};
use crate::types::{
    DataCommitment, DataPath, DataRoot, HASH_SIZE, IngressPath, IngressRoot, NodeHash,
};

/// Check one chunk against an anchored commitment (spec §5, §6).
///
/// `c` is `chunk_index`.
pub fn verify_chunk(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    chunk_index: u32,
    bytes: &[u8],
    proof: &DataPath,
) -> Result<(), VerifyError> {
    // `chunk_len` checks `1 <= n <= max` and `c < C`, then returns the length (spec §5).
    let chunk_length = geometry.chunk_len(data_size, chunk_index)?;
    if let Err(actual) = exact_byte_length(bytes, chunk_length) {
        return Err(VerifyError::InvalidChunkLength {
            expected: chunk_length,
            actual,
        });
    }
    let chunk_count = geometry.chunk_count(data_size)?;
    // `depth(c, C) + 1`: the chunk-level siblings and the size witness (spec §5).
    let hash_count =
        depth(chunk_index, chunk_count).expect("chunk_len requires chunk_index < chunk_count") + 1;
    let expected_proof = proof_byte_length(hash_count);
    if proof.len() != expected_proof {
        return Err(VerifyError::InvalidProofLength {
            expected: expected_proof,
            actual: proof.len(),
        });
    }
    // Check the witness before the climb. A false `data_size` must not pass on
    // the true witness (spec §5, §11 Q10).
    let siblings = require_size_witness(geometry, proof, data_size)?;
    // The length check enforces `1..=chunk_size`, which is `chunk_root`'s precondition.
    let root = chunk_root(geometry, bytes).expect("chunk length is in 1..=chunk_size");
    // The climb starts at `chunk_leaf(c, R_c)`: the index is hashed into the
    // leaf and also picks the left/right steps (spec §5).
    let leaf_of_chunk = chunk_leaf(chunk_index, &root);
    let climbed = climb(leaf_of_chunk, chunk_index, chunk_count, siblings)
        .ok_or(VerifyError::CommitmentMismatch)?;
    commitment_matches(geometry, commitment, climbed, data_size)
}

/// Check one segment against an anchored commitment (spec §5, §6).
///
/// Several segments of one chunk are checked one by one: each carries its own
/// `h` in-chunk siblings and they share one chunk proof (spec §5, §11 Q2).
/// A segment's proof is those siblings concatenated with the chunk proof. The
/// chunk proof ends with the size witness, so the concatenation is the whole
/// proof in every case, including one chunk.
///
/// An in-chunk sibling whose subtree lies entirely past the data must be
/// `empty(ℓ)`. The first segment of that subtree follows from `(n, c, j)`
/// before the climb (spec §5, §9). The pin does not open a sibling that is
/// only partly past the data. A bad empty leaf inside it does not fail every
/// data segment.
///
/// `c` is `chunk_index`. `j` is `segment_index`.
pub fn verify_segment(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
    bytes: &[u8],
    proof: &DataPath,
) -> Result<(), VerifyError> {
    // `segment_len` checks `1 <= n <= max`, `c < C`, and `j < SPC` (spec §5).
    let segment_length = geometry.segment_len(data_size, chunk_index, segment_index)?;
    if let Err(actual) = exact_byte_length(bytes, segment_length) {
        return Err(VerifyError::InvalidSegmentLength {
            expected: segment_length,
            actual,
        });
    }
    let chunk_count = geometry.chunk_count(data_size)?;
    // `h + depth(c, C) + 1` (spec §5): in-chunk siblings, chunk-level siblings,
    // and the size witness. `h` is at most `MAX_SUBTREE_HEIGHT` and `depth`
    // fits the bit width of a chunk count, so the sum fits `u32`.
    let hash_count = geometry.height()
        + depth(chunk_index, chunk_count).expect("segment_len requires chunk_index < chunk_count")
        + 1;
    let expected_proof = proof_byte_length(hash_count);
    if proof.len() != expected_proof {
        return Err(VerifyError::InvalidProofLength {
            expected: expected_proof,
            actual: proof.len(),
        });
    }
    // Check the witness before the climb (spec §5, §11 Q10).
    let siblings = require_size_witness(geometry, proof, data_size)?;
    let subtree_height = geometry.height();
    let in_chunk_bytes = usize::try_from(subtree_height).expect("height fits usize") * HASH_SIZE;
    // The length check guarantees the siblings cover the `h` in-chunk hashes.
    let (in_chunk, chunk_siblings) = siblings
        .split_at_checked(in_chunk_bytes)
        .expect("proof covers the in-chunk siblings");
    // `s = ceil(chunk_len(n, c) / segment_size)`. A segment at or past `s` is
    // empty. `(n, c)` fixes this before the climb (spec §5).
    let chunk_length = geometry
        .chunk_len(data_size, chunk_index)
        .expect("segment_len already accepted this chunk");
    let data_segments = u32::try_from(chunk_length.div_ceil(geometry.segment_size()))
        .expect("ceil(chunk_len / segment_size) is at most segments_per_chunk");
    let mut root = leaf(bytes);
    // `node_index` starts as `j` and is `j >> ℓ` at level `ℓ` (spec §5).
    let mut node_index = segment_index;
    for (level, sibling) in in_chunk.chunks_exact(HASH_SIZE).enumerate() {
        let sibling_bytes = <[u8; HASH_SIZE]>::try_from(sibling)
            .expect("chunks_exact yields HASH_SIZE-byte slices");
        let sibling = NodeHash::from(sibling_bytes);
        // `level` is `ℓ`. `node_index` is `j >> ℓ`. The sibling subtree
        // starts at `((j >> ℓ) ^ 1) << ℓ` (spec §5). `ℓ < h`, and `h` is at
        // most `MAX_SUBTREE_HEIGHT`, so the shift fits in `u32`.
        let level = u32::try_from(level).expect("height fits u32");
        debug_assert!(level < u32::BITS);
        let sibling_start = (node_index ^ 1) << level;
        // Entirely past the data: the sibling must be `empty(ℓ)`. Any other hash
        // fails. A sibling that still holds a data segment is not opened
        // (spec §5, §9).
        if sibling_start >= data_segments
            && sibling != empty(SubtreeHeight::new(level).expect("ℓ < h <= MAX_SUBTREE_HEIGHT"))
        {
            return Err(VerifyError::CommitmentMismatch);
        }
        // Bit `ℓ` of `j` picks the side (spec §5). Even: this segment is the left child.
        root = if node_index & 1 == 0 {
            node(&root, &sibling)
        } else {
            node(&sibling, &root)
        };
        node_index >>= 1;
    }
    // `root` is now the chunk root. It takes its index before the chunk level (spec §5).
    let leaf_of_chunk = chunk_leaf(chunk_index, &root);
    let climbed = climb(leaf_of_chunk, chunk_index, chunk_count, chunk_siblings)
        .ok_or(VerifyError::CommitmentMismatch)?;
    commitment_matches(geometry, commitment, climbed, data_size)
}

/// Check one whole chunk against both its data commitment and signer-bound ingress root (spec §12).
#[expect(
    clippy::too_many_arguments,
    reason = "the verifier takes every bound field"
)]
pub fn verify_ingress_chunk(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    ingress_root: &IngressRoot,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    chunk_index: u32,
    bytes: &[u8],
    data_path: &DataPath,
    ingress_path: &IngressPath,
) -> Result<(), VerifyError> {
    let (chunk_count, range_chunk_count, relative_index) =
        ingress_indexes(geometry, data_size, chunk_start, chunk_end, chunk_index)?;
    let chunk_length = geometry.chunk_len(data_size, chunk_index)?;
    if let Err(actual) = exact_byte_length(bytes, chunk_length) {
        return Err(VerifyError::InvalidChunkLength {
            expected: chunk_length,
            actual,
        });
    }
    let data_hash_count = depth(chunk_index, chunk_count)
        .expect("the index was checked against the upload chunk count")
        + 1;
    require_proof_length(data_path, data_hash_count)?;
    let ingress_hash_count = depth(relative_index, range_chunk_count)
        .expect("the relative index was checked against the range chunk count")
        + 1;
    require_proof_length(ingress_path, ingress_hash_count)?;

    verify_chunk(
        geometry,
        commitment,
        data_size,
        chunk_index,
        bytes,
        data_path,
    )?;
    let (range_siblings, witness) = require_ingress_witness(
        geometry,
        commitment,
        data_size,
        signer,
        chunk_start,
        chunk_end,
        ingress_path.as_bytes(),
    )?;
    let signer_chunk_root = signer_chunk_root(geometry, signer, bytes).map_err(|error| {
        let actual = match error {
            crate::error::ChunkLengthError::Empty => 0,
            crate::error::ChunkLengthError::TooLong { chunk_length, .. } => chunk_length,
        };
        VerifyError::InvalidChunkLength {
            expected: chunk_length,
            actual,
        }
    })?;
    let leaf = ingress_chunk_leaf(chunk_index, &signer_chunk_root);
    verify_ingress_climb(
        ingress_root,
        leaf,
        relative_index,
        range_chunk_count,
        range_siblings,
        witness,
    )
}

/// Check one data segment against both its data commitment and signer-bound ingress root (spec §12).
#[expect(
    clippy::too_many_arguments,
    reason = "the verifier takes every bound field"
)]
pub fn verify_ingress_segment(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    ingress_root: &IngressRoot,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    chunk_index: u32,
    segment_index: u32,
    bytes: &[u8],
    data_path: &DataPath,
    ingress_path: &IngressPath,
) -> Result<(), VerifyError> {
    let (chunk_count, range_chunk_count, relative_index) =
        ingress_indexes(geometry, data_size, chunk_start, chunk_end, chunk_index)?;
    let chunk_length = geometry.chunk_len(data_size, chunk_index)?;
    let data_segments = u32::try_from(chunk_length.div_ceil(geometry.segment_size()))
        .expect("a chunk has at most segments_per_chunk data segments");
    if segment_index >= data_segments {
        return Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index,
            segments_per_chunk: data_segments,
        }));
    }
    let segment_length = geometry.segment_len(data_size, chunk_index, segment_index)?;
    if let Err(actual) = exact_byte_length(bytes, segment_length) {
        return Err(VerifyError::InvalidSegmentLength {
            expected: segment_length,
            actual,
        });
    }
    let data_hash_count = geometry.height()
        + depth(chunk_index, chunk_count)
            .expect("the index was checked against the upload chunk count")
        + 1;
    require_proof_length(data_path, data_hash_count)?;
    let ingress_hash_count = geometry.height()
        + depth(relative_index, range_chunk_count)
            .expect("the relative index was checked against the range chunk count")
        + 1;
    require_proof_length(ingress_path, ingress_hash_count)?;

    verify_segment(
        geometry,
        commitment,
        data_size,
        chunk_index,
        segment_index,
        bytes,
        data_path,
    )?;

    let in_chunk_bytes = usize::try_from(geometry.height()).expect("height fits usize") * HASH_SIZE;
    let (in_chunk, range_path) = ingress_path
        .split_at_checked(in_chunk_bytes)
        .expect("the ingress path length includes all in-chunk siblings");
    let (range_siblings, witness) = require_ingress_witness(
        geometry,
        commitment,
        data_size,
        signer,
        chunk_start,
        chunk_end,
        range_path,
    )?;
    let signer_empties = signer_empty_table(geometry, signer);
    let mut signer_chunk_root = ingress_segment_leaf(signer, bytes);
    let mut node_index = segment_index;
    for (level, sibling) in in_chunk.chunks_exact(HASH_SIZE).enumerate() {
        let sibling = NodeHash::from(
            <[u8; HASH_SIZE]>::try_from(sibling)
                .expect("chunks_exact yields HASH_SIZE-byte slices"),
        );
        let level = u32::try_from(level).expect("height fits u32");
        let sibling_start = (node_index ^ 1) << level;
        if sibling_start >= data_segments
            && sibling != signer_empties[usize::try_from(level).expect("subtree height fits usize")]
        {
            return Err(VerifyError::CommitmentMismatch);
        }
        signer_chunk_root = if node_index & 1 == 0 {
            ingress_node(&signer_chunk_root, &sibling)
        } else {
            ingress_node(&sibling, &signer_chunk_root)
        };
        node_index >>= 1;
    }
    let leaf = ingress_chunk_leaf(chunk_index, &signer_chunk_root);
    verify_ingress_climb(
        ingress_root,
        leaf,
        relative_index,
        range_chunk_count,
        range_siblings,
        witness,
    )
}

/// Check a non-empty run of global segment indexes (spec §5, §6).
///
/// `bytes` is the concatenation of the covered segments at their exact lengths.
/// The verifier derives `segment_count` from `bytes.len()`: it rounds that
/// length up by `segment_size`, then requires the exact byte length of the
/// derived range. Thus, `bytes` must end exactly at that range boundary.
///
/// Verification binds `bytes` to `first_segment`, the derived `segment_count`,
/// `geometry`, `data_size`, and `commitment`. The caller must compare
/// `first_segment` with the requested first segment. The caller must compare the
/// derived `segment_count` with the requested count. The caller must use an
/// anchored `commitment` (spec §6).
///
/// Proof hashes are the in-chunk boundary siblings for each covered chunk in
/// chunk order, then the chunk-tree boundary siblings, then the size witness.
/// At each level the left boundary comes before the right boundary. For one
/// segment these are exactly the hashes in [`verify_segment`]'s proof.
pub fn verify_segment_range(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    first_segment: u64,
    bytes: &[u8],
    proof: &DataPath,
) -> Result<(), VerifyError> {
    let actual = u64::try_from(bytes.len()).expect("byte length fits u64");
    let segment_count = if actual == 0 {
        0
    } else {
        actual.div_ceil(geometry.segment_size())
    };
    let range = validate_segment_range(geometry, data_size, first_segment, segment_count)?;
    let expected_bytes = segment_range_byte_len(geometry, data_size, range);
    if actual != expected_bytes {
        return Err(VerifyError::InvalidSegmentRangeLength {
            expected: expected_bytes,
            actual,
        });
    }
    let chunk_count = geometry.chunk_count(data_size)?;
    let hash_count = range_proof_hash_count(geometry, chunk_count, range).unwrap_or(usize::MAX);
    let expected_proof = hash_count.saturating_mul(HASH_SIZE);
    if proof.len() != expected_proof {
        return Err(VerifyError::InvalidProofLength {
            expected: expected_proof,
            actual: proof.len(),
        });
    }
    let siblings = require_size_witness(geometry, proof, data_size)?;
    let mut cursor = ProofCursor::new(siblings);
    let mut byte_offset = 0_usize;
    let mut chunk_roots = Vec::new();

    for chunk_index in range.first_chunk(geometry)..=range.last_chunk(geometry) {
        let (local_start, local_end) = range.in_chunk(geometry, chunk_index);
        let segment_capacity = usize::try_from(local_end - local_start)
            .expect("covered segments in one chunk fit usize");
        let mut nodes = Vec::with_capacity(segment_capacity);
        for segment_index in local_start..local_end {
            let length = geometry.segment_len(data_size, chunk_index, segment_index)?;
            debug_assert!(length >= 1, "range validation excludes empty segments");
            let length = usize::try_from(length).expect("a segment slice length fits usize");
            let end = byte_offset
                .checked_add(length)
                .expect("validated range byte offset fits usize");
            let segment = bytes
                .get(byte_offset..end)
                .expect("validated bytes contain every derived segment");
            nodes.push(leaf(segment));
            byte_offset = end;
        }
        let chunk_length = geometry.chunk_len(data_size, chunk_index)?;
        let data_segments = u32::try_from(chunk_length.div_ceil(geometry.segment_size()))
            .expect("data segments are at most segments_per_chunk");
        let root = climb_interval(
            nodes,
            local_start,
            local_end,
            geometry.segments_per_chunk(),
            Some(data_segments),
            &mut cursor,
        )?;
        chunk_roots.push(chunk_leaf(chunk_index, &root));
    }
    debug_assert_eq!(byte_offset, bytes.len());

    let first_chunk = range.first_chunk(geometry);
    let chunk_end = range
        .last_chunk(geometry)
        .checked_add(1)
        .ok_or(VerifyError::CommitmentMismatch)?;
    let root = climb_interval(
        chunk_roots,
        first_chunk,
        chunk_end,
        chunk_count,
        None,
        &mut cursor,
    )?;
    if !cursor.is_empty() {
        return Err(VerifyError::CommitmentMismatch);
    }
    commitment_matches(geometry, commitment, root, data_size)
}

/// The data-commitment tagged hash must equal `commitment` (spec §5).
///
/// `n` is `data_size`. The geometry is the one the caller is checking under.
/// Any `u64` `data_size` is accepted: this check does not range-check it.
pub fn verify_size(
    geometry: &Geometry,
    commitment: &DataCommitment,
    root: &DataRoot,
    data_size: u64,
) -> Result<(), VerifyError> {
    if hash::data_commitment(geometry, root, data_size) == *commitment {
        Ok(())
    } else {
        Err(VerifyError::CommitmentMismatch)
    }
}

/// Last hash equals `size_witness(G, data_size)`. Returns the sibling hashes.
///
/// The witness is not a sibling. Climbing it would let a false `data_size`
/// pass when the proof carries the true witness (spec §5, §11 Q10).
fn require_size_witness<'a>(
    geometry: &Geometry,
    proof: &'a [u8],
    data_size: u64,
) -> Result<&'a [u8], VerifyError> {
    let sibling_len = proof.len() - HASH_SIZE;
    let (siblings, witness) = proof
        .split_at_checked(sibling_len)
        .expect("proof length includes the size witness");
    if witness == size_witness(geometry, data_size).as_bytes() {
        Ok(siblings)
    } else {
        Err(VerifyError::SizeWitnessMismatch)
    }
}

fn commitment_matches(
    geometry: &Geometry,
    commitment: &DataCommitment,
    root: NodeHash,
    data_size: u64,
) -> Result<(), VerifyError> {
    let root = DataRoot::from_hash(root);
    if hash::data_commitment(geometry, &root, data_size) == *commitment {
        Ok(())
    } else {
        Err(VerifyError::CommitmentMismatch)
    }
}

fn exact_byte_length(bytes: &[u8], expected: u64) -> Result<(), u64> {
    // A slice length fits `u64` on every supported target.
    let actual = u64::try_from(bytes.len()).expect("byte length fits u64");
    if actual == expected {
        Ok(())
    } else {
        Err(actual)
    }
}

fn ingress_indexes(
    geometry: &Geometry,
    data_size: u64,
    chunk_start: u32,
    chunk_end: u32,
    chunk_index: u32,
) -> Result<(u32, u32, u32), VerifyError> {
    let chunk_count = geometry.chunk_count(data_size)?;
    if chunk_index >= chunk_count {
        return Err(VerifyError::Size(SizeError::ChunkIndexOutOfRange {
            chunk_index,
            chunk_count,
        }));
    }
    if chunk_start >= chunk_end || chunk_end > chunk_count {
        return Err(VerifyError::Size(SizeError::ChunkRangeOutOfRange {
            chunk_start,
            chunk_end,
            chunk_count,
        }));
    }
    if chunk_index < chunk_start || chunk_index >= chunk_end {
        return Err(VerifyError::CommitmentMismatch);
    }
    let range_chunk_count = chunk_end
        .checked_sub(chunk_start)
        .expect("the range is non-empty and ordered");
    let relative_index = chunk_index
        .checked_sub(chunk_start)
        .expect("the chunk index is at or after the range start");
    Ok((chunk_count, range_chunk_count, relative_index))
}

fn require_proof_length(proof: &[u8], hash_count: u32) -> Result<(), VerifyError> {
    let expected = proof_byte_length(hash_count);
    if proof.len() == expected {
        Ok(())
    } else {
        Err(VerifyError::InvalidProofLength {
            expected,
            actual: proof.len(),
        })
    }
}

fn require_ingress_witness<'a>(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    proof: &'a [u8],
) -> Result<(&'a [u8], NodeHash), VerifyError> {
    let sibling_length = proof
        .len()
        .checked_sub(HASH_SIZE)
        .expect("the path length includes the range witness");
    let (siblings, supplied_witness) = proof
        .split_at_checked(sibling_length)
        .expect("the path length includes the range witness");
    let expected = ingress_range_witness(
        geometry,
        commitment,
        data_size,
        signer,
        chunk_start,
        chunk_end,
    )?;
    if supplied_witness != expected.as_bytes() {
        return Err(VerifyError::CommitmentMismatch);
    }
    Ok((siblings, NodeHash::from(*expected.as_bytes())))
}

fn verify_ingress_climb(
    expected_root: &IngressRoot,
    leaf: NodeHash,
    relative_index: u32,
    range_chunk_count: u32,
    range_siblings: &[u8],
    witness: NodeHash,
) -> Result<(), VerifyError> {
    let range_root = ingress_climb(leaf, relative_index, range_chunk_count, range_siblings)
        .ok_or(VerifyError::CommitmentMismatch)?;
    if IngressRoot::from(*ingress_node(&range_root, &witness).as_bytes()) == *expected_root {
        Ok(())
    } else {
        Err(VerifyError::CommitmentMismatch)
    }
}

fn ingress_climb(
    mut running_hash: NodeHash,
    chunk_index: u32,
    chunk_count: u32,
    proof: &[u8],
) -> Option<NodeHash> {
    if !proof.len().is_multiple_of(HASH_SIZE) {
        return None;
    }
    let mut steps = path_steps(chunk_index as usize, chunk_count as usize)?;
    for sibling in proof.chunks_exact(HASH_SIZE) {
        let sibling = NodeHash::from(<[u8; HASH_SIZE]>::try_from(sibling).ok()?);
        running_hash = match steps.next()? {
            SiblingSide::Left => ingress_node(&sibling, &running_hash),
            SiblingSide::Right => ingress_node(&running_hash, &sibling),
        };
    }
    if steps.next().is_some() {
        return None;
    }
    Some(running_hash)
}

fn proof_byte_length(hash_count: u32) -> usize {
    // `32 × (depth(c, C) + 1)` or `32 × (h + depth(c, C) + 1)` (spec §5).
    usize::try_from(hash_count).expect("hash count fits usize") * HASH_SIZE
}

struct ProofCursor<'a> {
    bytes: &'a [u8],
    offset: usize,
}

impl<'a> ProofCursor<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, offset: 0 }
    }

    fn next_hash(&mut self) -> Result<NodeHash, VerifyError> {
        let end = self
            .offset
            .checked_add(HASH_SIZE)
            .ok_or(VerifyError::CommitmentMismatch)?;
        let hash = self
            .bytes
            .get(self.offset..end)
            .ok_or(VerifyError::CommitmentMismatch)?;
        self.offset = end;
        let hash =
            <[u8; HASH_SIZE]>::try_from(hash).map_err(|_| VerifyError::CommitmentMismatch)?;
        Ok(NodeHash::from(hash))
    }

    fn is_empty(&self) -> bool {
        self.offset == self.bytes.len()
    }
}

/// Rebuild one consecutive interval in a pair-and-carry tree.
///
/// When `data_segments` is set, the tree is an in-chunk perfect tree and a
/// supplied boundary subtree that is fully past the data is pinned to
/// `empty(level)` (spec §5).
fn climb_interval(
    mut nodes: Vec<NodeHash>,
    mut start: u32,
    mut end: u32,
    mut width: u32,
    data_segments: Option<u32>,
    proof: &mut ProofCursor<'_>,
) -> Result<NodeHash, VerifyError> {
    let mut level = 0_u32;
    while width > 1 {
        if start & 1 == 1 {
            let sibling_index = start - 1;
            let sibling = checked_boundary_hash(proof, sibling_index, level, data_segments)?;
            let mut expanded = Vec::with_capacity(nodes.len() + 1);
            expanded.push(sibling);
            expanded.extend(nodes);
            nodes = expanded;
            start -= 1;
        }
        if end & 1 == 1 && end < width {
            let sibling = checked_boundary_hash(proof, end, level, data_segments)?;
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
    if nodes.len() == 1 {
        Ok(nodes[0])
    } else {
        Err(VerifyError::CommitmentMismatch)
    }
}

fn checked_boundary_hash(
    proof: &mut ProofCursor<'_>,
    node_index: u32,
    level: u32,
    data_segments: Option<u32>,
) -> Result<NodeHash, VerifyError> {
    let sibling = proof.next_hash()?;
    if let Some(data_segments) = data_segments {
        let subtree_start = node_index
            .checked_shl(level)
            .ok_or(VerifyError::CommitmentMismatch)?;
        if subtree_start >= data_segments {
            let height = SubtreeHeight::new(level).ok_or(VerifyError::CommitmentMismatch)?;
            if sibling != empty(height) {
                return Err(VerifyError::CommitmentMismatch);
            }
        }
    }
    Ok(sibling)
}
