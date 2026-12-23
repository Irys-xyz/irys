//! One chunk is an RFC 9162 pair-and-carry subtree over its real segments (spec §4).
//!
//! Each segment hashes at its exact byte length. Full chunks have
//! `segments_per_chunk` segments (a power of two, so a perfect binary tree);
//! a partial last chunk has `s = ceil(chunk_len / segment_size)` real segments
//! with no empty-leaf padding.

use crate::error::{ChunkLengthError, ProofError, SizeError};
use crate::geometry::Geometry;
use crate::hash::{leaf, node};
use crate::shape::depth;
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
    let seg_size = usize::try_from(geometry.segment_size()).unwrap_or(bytes.len());
    let mut layer: Vec<NodeHash> = bytes.chunks(seg_size).map(leaf).collect();
    while layer.len() > 1 {
        let mut write = 0;
        let mut read = 0;
        while read + 1 < layer.len() {
            layer[write] = node(&layer[read], &layer[read + 1]);
            write += 1;
            read += 2;
        }
        if read < layer.len() {
            layer[write] = layer[read];
            write += 1;
        }
        layer.truncate(write);
    }
    Ok(layer[0])
}

/// Build all RFC 9162 pair-and-carry layers for a validated non-empty chunk.
fn segment_layers(geometry: &Geometry, bytes: &[u8]) -> Vec<Vec<NodeHash>> {
    let seg_size = usize::try_from(geometry.segment_size()).unwrap_or(bytes.len());
    let first_layer: Vec<NodeHash> = bytes.chunks(seg_size).map(leaf).collect();
    let mut layers = vec![first_layer];
    while layers.last().is_some_and(|layer| layer.len() > 1) {
        let prev = layers.last().expect("layers is non-empty");
        let mut next = Vec::with_capacity(prev.len().div_ceil(2));
        let mut pairs = prev.chunks_exact(2);
        for pair in &mut pairs {
            next.push(node(&pair[0], &pair[1]));
        }
        if let Some(carried) = pairs.remainder().first() {
            next.push(*carried);
        }
        layers.push(next);
    }
    layers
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
    let layers = segment_layers(geometry, bytes);
    for layer in &layers {
        let width = u32::try_from(layer.len()).expect("segment layer width fits u32");
        if width <= 1 {
            break;
        }
        if start & 1 == 1 {
            let index = usize::try_from(start - 1).expect("segment index fits usize");
            proof.extend_from_slice(layer[index].as_bytes());
        }
        if end & 1 == 1 && end < width {
            let index = usize::try_from(end).expect("segment index fits usize");
            proof.extend_from_slice(layer[index].as_bytes());
        }
        start >>= 1;
        end = end.div_ceil(2);
    }
}

/// In-chunk siblings for segment `j`, level 0 first (spec §4, §5).
///
/// The caller guarantees `j < s` (where `s = ceil(bytes.len() / segment_size)`)
/// and that `bytes` is a legal chunk.
///
/// `j` is `segment_index`.
fn segment_siblings(geometry: &Geometry, bytes: &[u8], segment_index: u32) -> Vec<NodeHash> {
    let layers = segment_layers(geometry, bytes);
    let segment_count = u32::try_from(layers[0].len()).expect("segment count fits u32");
    debug_assert!(segment_index < segment_count);
    let expected_depth = depth(segment_index, segment_count)
        .expect("segment_index < segment_count has a valid depth");
    let mut siblings =
        Vec::with_capacity(usize::try_from(expected_depth).expect("depth fits usize"));
    for (level, layer) in layers.iter().enumerate() {
        if layer.len() <= 1 {
            break;
        }
        let node_index = usize::try_from(segment_index >> level).expect("index fits usize");
        if let Some(&sibling) = layer.get(node_index ^ 1) {
            siblings.push(sibling);
        }
    }
    debug_assert_eq!(siblings.len(), expected_depth as usize);
    siblings
}

/// The in-chunk siblings of segment `j`, level 0 first (spec §5).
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
    let segment_count = geometry.chunk_segment_count(data_size, chunk_index)?;
    if segment_index >= segment_count {
        return Err(ProofError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index,
            segments_per_chunk: segment_count,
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
