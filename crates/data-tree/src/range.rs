//! Checked arithmetic for consecutive segment ranges (spec §2, §5).

use crate::error::SizeError;
use crate::geometry::Geometry;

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
    let mut count = 1_usize; // size witness
    for chunk_index in range.first_chunk(geometry)..=range.last_chunk(geometry) {
        let (start, end) = range.in_chunk(geometry, chunk_index);
        count = count.checked_add(boundary_hash_count(
            start,
            end,
            geometry.segments_per_chunk(),
        ))?;
    }
    let first_chunk = range.first_chunk(geometry);
    let chunk_end = range.last_chunk(geometry).checked_add(1)?;
    count.checked_add(boundary_hash_count(first_chunk, chunk_end, chunk_count))
}
