//! One chunk is a perfect subtree of `segments_per_chunk` leaves (spec §4).
//!
//! A segment hashes at its exact length. A segment past the bytes is `empty(0)`.
//! A fully empty right subtree is `empty(k)` from the fixed table, not a walk
//! over empty leaves (spec §8).

use crate::error::{ChunkLengthError, ProofError, SizeError};
use crate::geometry::{Geometry, MAX_SUBTREE_HEIGHT, SubtreeHeight};
use crate::hash::{empty, leaf, node};
use crate::types::{DataPath, NodeHash};

#[cfg(test)]
thread_local! {
    static CHUNK_ROOT_CALLS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Calls since the last take. A parallel test does not add to this count.
#[cfg(test)]
pub(crate) fn take_chunk_root_calls() -> u64 {
    CHUNK_ROOT_CALLS.with(|cell| cell.replace(0))
}
/// Chunk root of `bytes`. The length must be in `1..=chunk_size` (spec §4).
pub fn chunk_root(geometry: &Geometry, bytes: &[u8]) -> Result<NodeHash, ChunkLengthError> {
    #[cfg(test)]
    CHUNK_ROOT_CALLS.with(|cell| cell.set(cell.get().saturating_add(1)));
    // A slice length fits `u64` on every supported target.
    let chunk_length = u64::try_from(bytes.len()).expect("byte length fits u64");
    if chunk_length == 0 {
        return Err(ChunkLengthError::Empty);
    }
    if chunk_length > geometry.chunk_size() {
        return Err(ChunkLengthError::TooLong {
            chunk_length,
            chunk_size: geometry.chunk_size(),
        });
    }
    Ok(subtree(geometry, bytes, 0, geometry.height()))
}

/// Append the in-chunk boundary hashes of segments `[start, end)`, level 0
/// first, left boundary before right boundary (spec §5).
///
/// The caller guarantees that `bytes` is a legal chunk.
pub(crate) fn append_in_chunk_boundaries(
    geometry: &Geometry,
    bytes: &[u8],
    mut start: u32,
    mut end: u32,
    proof: &mut Vec<u8>,
) {
    let mut width = geometry.segments_per_chunk();
    let mut level = 0_u32;
    while width > 1 {
        if start & 1 == 1 {
            proof.extend_from_slice(
                chunk_boundary_hash(geometry, bytes, level, start - 1).as_bytes(),
            );
        }
        if end & 1 == 1 && end < width {
            proof.extend_from_slice(chunk_boundary_hash(geometry, bytes, level, end).as_bytes());
        }
        start >>= 1;
        end = end.div_ceil(2);
        width /= 2;
        level += 1;
    }
}

/// One aligned boundary subtree from a validated chunk.
fn chunk_boundary_hash(geometry: &Geometry, bytes: &[u8], level: u32, node_index: u32) -> NodeHash {
    let start_leaf = node_index
        .checked_shl(level)
        .expect("a chunk boundary index fits u32");
    subtree(geometry, bytes, start_leaf, level)
}

/// `h` in-chunk siblings for segment `j`, level 0 first (spec §4, §5).
///
/// The caller guarantees `j < segments_per_chunk` and that `bytes` is a legal chunk.
///
/// `j` is `segment_index`.
fn segment_siblings(geometry: &Geometry, bytes: &[u8], segment_index: u32) -> Vec<NodeHash> {
    debug_assert!(segment_index < geometry.segments_per_chunk());
    let subtree_height = geometry.height();
    // `h = log2(segments_per_chunk)` fits `usize`.
    let mut siblings =
        Vec::with_capacity(usize::try_from(subtree_height).expect("height fits usize"));
    // `node_index` starts as `j` and is `j >> ℓ` at level `ℓ` (spec §5).
    let mut node_index = segment_index;
    for level in 0..subtree_height {
        // Sibling of the current node: flip bit 0 (`i ^ 1`), then move that
        // leaf back to this level. `j < segments_per_chunk <= MAX_SEGMENTS_PER_CHUNK`
        // and `level < h <= MAX_SUBTREE_HEIGHT`, so the shift fits in `u32`.
        let start_leaf = (node_index ^ 1) << level;
        siblings.push(subtree(geometry, bytes, start_leaf, level));
        node_index >>= 1;
    }
    siblings
}

/// The `h` in-chunk siblings of segment `j`, level 0 first (spec §5).
///
/// These siblings open the segment against the chunk root with
/// [`crate::verify_segment_in_chunk`]. They have no `be16(s)` prefix. A
/// single-segment proof is `be16(s)`, then these siblings, then the chunk
/// path. `chunk_bytes` must be the exact bytes of chunk `c`. The function
/// checks the length and cannot check the content.
///
/// `n` is `data_size`. `c` is `chunk_index`. `j` is `segment_index`.
pub fn segment_in_chunk_siblings(
    geometry: &Geometry,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
    chunk_bytes: &[u8],
) -> Result<DataPath, ProofError> {
    let expected = geometry.chunk_len(data_size, chunk_index)?;
    if segment_index >= geometry.segments_per_chunk() {
        return Err(ProofError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index,
            segments_per_chunk: geometry.segments_per_chunk(),
        }));
    }
    let actual = u64::try_from(chunk_bytes.len()).expect("byte length fits u64");
    if actual != expected {
        return Err(ProofError::InvalidChunkLength { expected, actual });
    }
    let siblings = segment_siblings(geometry, chunk_bytes, segment_index);
    Ok(DataPath::from_generated(
        siblings
            .iter()
            .flat_map(|sibling| *sibling.as_bytes())
            .collect(),
    ))
}

/// Root of the aligned subtree of height `subtree_height` whose first leaf is `start_leaf`.
fn subtree(geometry: &Geometry, bytes: &[u8], start_leaf: u32, subtree_height: u32) -> NodeHash {
    // `chunk_root` already rejected an empty or over-long slice, and a slice
    // length fits `u64`. `start_leaf` stays below `segments_per_chunk`, so
    // `start_leaf * segment_size` is strictly below `chunk_size` and fits `u64`.
    let chunk_length = u64::try_from(bytes.len()).expect("byte length fits u64");
    let range_start = (u64::from(start_leaf))
        .checked_mul(geometry.segment_size())
        .expect("segment start fits u64");
    if range_start >= chunk_length {
        // Past the bytes: `empty(k)` (spec §4, §8).
        return empty(
            SubtreeHeight::new(subtree_height)
                .expect("a chunk subtree height is at most MAX_SUBTREE_HEIGHT"),
        );
    }
    if subtree_height == 0 {
        // `min(segment_size, chunk_length - range_start)` (spec §2). The sum fits:
        // it is at most `chunk_size`.
        let segment_end = range_start
            .checked_add(geometry.segment_size())
            .expect("segment end fits u64");
        let end = segment_end.min(chunk_length);
        // `range_start < chunk_length` and `chunk_length` came from `bytes.len()`.
        let start = usize::try_from(range_start).expect("range start fits usize");
        let end = usize::try_from(end).expect("range end fits usize");
        return leaf(&bytes[start..end]);
    }
    // Left half of this perfect subtree. `subtree_height` is at most
    // `MAX_SUBTREE_HEIGHT`, so the shift fits.
    debug_assert!(subtree_height <= MAX_SUBTREE_HEIGHT);
    let left_subtree_size = 1_u32 << (subtree_height - 1);
    let left = subtree(geometry, bytes, start_leaf, subtree_height - 1);
    let right_start = start_leaf
        .checked_add(left_subtree_size)
        .expect("right subtree start fits");
    let right = subtree(geometry, bytes, right_start, subtree_height - 1);
    node(&left, &right)
}
