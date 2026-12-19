//! Checked arithmetic for consecutive segment ranges (spec §2, §5).

use crate::chunk::chunk_boundary_hash;
use crate::error::{SizeError, VerifyError};
use crate::geometry::Geometry;
use crate::types::{DataCommitment, DataPath, HASH_SIZE};
use crate::verify::verify_chunk;

/// A validated non-empty range of global segment indexes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SegmentRange {
    pub(crate) first: u64,
    pub(crate) end: u64,
}

impl SegmentRange {
    pub(crate) fn first_chunk(self, geometry: &Geometry) -> u32 {
        let chunk = self.first / u64::from(geometry.segments_per_chunk());
        u32::try_from(chunk).expect("a legal global segment index has a u32 chunk index")
    }

    pub(crate) fn last_chunk(self, geometry: &Geometry) -> u32 {
        let chunk = (self.end - 1) / u64::from(geometry.segments_per_chunk());
        u32::try_from(chunk).expect("a legal global segment index has a u32 chunk index")
    }

    /// Local half-open segment interval for one covered chunk.
    pub(crate) fn in_chunk(self, geometry: &Geometry, chunk_index: u32) -> (u32, u32) {
        let per_chunk = u64::from(geometry.segments_per_chunk());
        let chunk_start = u64::from(chunk_index)
            .checked_mul(per_chunk)
            .expect("a legal chunk index times segments_per_chunk fits u64");
        let start = self.first.max(chunk_start) - chunk_start;
        let chunk_end = chunk_start
            .checked_add(per_chunk)
            .expect("a legal chunk segment end fits u64");
        let end = self.end.min(chunk_end) - chunk_start;
        (
            u32::try_from(start).expect("local segment index fits u32"),
            u32::try_from(end).expect("local segment index fits u32"),
        )
    }
}

pub(crate) fn validate_segment_range(
    geometry: &Geometry,
    data_size: u64,
    first_segment: u64,
    segment_count: u64,
) -> Result<SegmentRange, SizeError> {
    // This validates `data_size` before any later arithmetic.
    geometry.chunk_count(data_size)?;
    let data_segment_count = data_size.div_ceil(geometry.segment_size());
    let end = first_segment.checked_add(segment_count);
    if segment_count == 0
        || first_segment >= data_segment_count
        || end.is_none_or(|end| end > data_segment_count)
    {
        return Err(SizeError::SegmentRangeOutOfRange {
            first_segment,
            segment_count,
            data_segment_count,
        });
    }
    Ok(SegmentRange {
        first: first_segment,
        end: end.expect("the checked range end exists"),
    })
}

/// Exact byte length of a validated range.
pub(crate) fn segment_range_byte_len(
    geometry: &Geometry,
    data_size: u64,
    range: SegmentRange,
) -> u64 {
    let segment_size = geometry.segment_size();
    let start = range
        .first
        .checked_mul(segment_size)
        .expect("a legal segment start is at most max_data_size");
    let untrimmed_end = range.end.saturating_mul(segment_size);
    data_size
        .min(untrimmed_end)
        .checked_sub(start)
        .expect("a legal range starts before data_size")
}

/// Boundary siblings for `[start, end)` in a pair-and-carry tree of `width`
/// leaves. The count is in level order, left boundary before right boundary.
pub(crate) fn boundary_hash_count(mut start: u32, mut end: u32, mut width: u32) -> usize {
    debug_assert!(start < end && end <= width);
    let mut count = 0_usize;
    while width > 1 {
        if start & 1 == 1 {
            count += 1;
        }
        if end & 1 == 1 && end < width {
            count += 1;
        }
        start >>= 1;
        end = end.div_ceil(2);
        width = width.div_ceil(2);
    }
    count
}

pub(crate) fn range_proof_hash_count(
    geometry: &Geometry,
    chunk_count: u32,
    range: SegmentRange,
) -> Option<usize> {
    // A full interior chunk is `[0, segments_per_chunk)` and contributes no
    // boundary sibling. Only the two endpoints do, plus the chunk-tree boundary.
    let mut count = 1_usize; // size witness
    let first_chunk = range.first_chunk(geometry);
    let last_chunk = range.last_chunk(geometry);
    let width = geometry.segments_per_chunk();
    let (first_start, first_end) = range.in_chunk(geometry, first_chunk);
    count = count.checked_add(boundary_hash_count(first_start, first_end, width))?;
    if last_chunk != first_chunk {
        let (last_start, last_end) = range.in_chunk(geometry, last_chunk);
        count = count.checked_add(boundary_hash_count(last_start, last_end, width))?;
    }
    let chunk_end = last_chunk.checked_add(1)?;
    count.checked_add(boundary_hash_count(first_chunk, chunk_end, chunk_count))
}

/// Build a segment range proof from the chunk proofs at the two range edges.
///
/// The caller supplies the complete bytes and the chunk proof for the first and
/// last covered chunks. The function checks both chunk proofs against
/// `commitment` before it uses a sibling. It does not need the complete data
/// tree. The output has the same bytes as
/// [`crate::DataTree::segment_range_proof`].
#[expect(
    clippy::too_many_arguments,
    reason = "the helper needs both endpoint bytes and endpoint proofs"
)]
pub fn segment_range_proof_from_chunk_proofs(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    first_segment: u64,
    segment_count: u64,
    first_chunk_bytes: &[u8],
    first_chunk_proof: &DataPath,
    last_chunk_bytes: &[u8],
    last_chunk_proof: &DataPath,
) -> Result<DataPath, VerifyError> {
    let range = validate_segment_range(geometry, data_size, first_segment, segment_count)?;
    let first_chunk = range.first_chunk(geometry);
    let last_chunk = range.last_chunk(geometry);

    verify_chunk(
        geometry,
        commitment,
        data_size,
        first_chunk,
        first_chunk_bytes,
        first_chunk_proof,
    )?;
    verify_chunk(
        geometry,
        commitment,
        data_size,
        last_chunk,
        last_chunk_bytes,
        last_chunk_proof,
    )?;

    let chunk_count = geometry.chunk_count(data_size)?;
    let hash_count = range_proof_hash_count(geometry, chunk_count, range)
        .ok_or(VerifyError::CommitmentMismatch)?;
    let capacity = hash_count
        .checked_mul(HASH_SIZE)
        .ok_or(VerifyError::CommitmentMismatch)?;
    let mut proof = Vec::with_capacity(capacity);

    let (first_start, first_end) = range.in_chunk(geometry, first_chunk);
    append_in_chunk_boundaries(
        geometry,
        first_chunk_bytes,
        first_start,
        first_end,
        &mut proof,
    );
    if last_chunk != first_chunk {
        let (last_start, last_end) = range.in_chunk(geometry, last_chunk);
        append_in_chunk_boundaries(geometry, last_chunk_bytes, last_start, last_end, &mut proof);
    }

    append_chunk_boundaries_from_paths(
        first_chunk,
        last_chunk,
        chunk_count,
        first_chunk_proof,
        last_chunk_proof,
        &mut proof,
    )?;
    // Both verified paths have the required witness. Use one copy as the last
    // hash, as §5 requires.
    proof.extend_from_slice(&first_chunk_proof[first_chunk_proof.len() - HASH_SIZE..]);
    debug_assert_eq!(proof.len(), capacity);
    Ok(DataPath::from_generated(proof))
}

pub(crate) fn append_in_chunk_boundaries(
    geometry: &Geometry,
    chunk_bytes: &[u8],
    mut start: u32,
    mut end: u32,
    proof: &mut Vec<u8>,
) {
    let mut width = geometry.segments_per_chunk();
    let mut level = 0_u32;
    while width > 1 {
        if start & 1 == 1 {
            proof.extend_from_slice(
                chunk_boundary_hash(geometry, chunk_bytes, level, start - 1).as_bytes(),
            );
        }
        if end & 1 == 1 && end < width {
            proof.extend_from_slice(
                chunk_boundary_hash(geometry, chunk_bytes, level, end).as_bytes(),
            );
        }
        start >>= 1;
        end = end.div_ceil(2);
        width /= 2;
        level += 1;
    }
}

fn append_chunk_boundaries_from_paths(
    first_chunk: u32,
    last_chunk: u32,
    chunk_count: u32,
    first_proof: &[u8],
    last_proof: &[u8],
    output: &mut Vec<u8>,
) -> Result<(), VerifyError> {
    let first_by_level = proof_siblings_by_level(first_chunk, chunk_count, first_proof)?;
    let last_by_level = proof_siblings_by_level(last_chunk, chunk_count, last_proof)?;
    let mut start = first_chunk;
    let mut end = last_chunk
        .checked_add(1)
        .ok_or(VerifyError::CommitmentMismatch)?;
    let mut width = chunk_count;
    let mut level = 0_usize;
    while width > 1 {
        if start & 1 == 1 {
            output.extend_from_slice(
                first_by_level
                    .get(level)
                    .and_then(|hash| *hash)
                    .ok_or(VerifyError::CommitmentMismatch)?,
            );
        }
        if end & 1 == 1 && end < width {
            output.extend_from_slice(
                last_by_level
                    .get(level)
                    .and_then(|hash| *hash)
                    .ok_or(VerifyError::CommitmentMismatch)?,
            );
        }
        start >>= 1;
        end = end.div_ceil(2);
        width = width.div_ceil(2);
        level += 1;
    }
    Ok(())
}

fn proof_siblings_by_level(
    chunk_index: u32,
    chunk_count: u32,
    proof: &[u8],
) -> Result<Vec<Option<&[u8]>>, VerifyError> {
    let sibling_bytes = proof
        .get(..proof.len().saturating_sub(HASH_SIZE))
        .ok_or(VerifyError::CommitmentMismatch)?;
    let mut siblings = sibling_bytes.chunks_exact(HASH_SIZE);
    if !siblings.remainder().is_empty() {
        return Err(VerifyError::CommitmentMismatch);
    }

    let mut by_level = Vec::new();
    let mut node = chunk_index;
    let mut width = chunk_count;
    while width > 1 {
        let sibling = if (node ^ 1) < width {
            Some(siblings.next().ok_or(VerifyError::CommitmentMismatch)?)
        } else {
            None
        };
        by_level.push(sibling);
        node >>= 1;
        width = width.div_ceil(2);
    }
    if siblings.next().is_some() {
        return Err(VerifyError::CommitmentMismatch);
    }
    Ok(by_level)
}
