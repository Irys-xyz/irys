//! Checked arithmetic for consecutive chunk and segment ranges (spec §2, §5).

use crate::chunk::{append_in_chunk_boundaries, chunk_root};
use crate::error::{SizeError, VerifyError};
use crate::geometry::Geometry;
use crate::shape::depth;
use crate::types::{CHUNK_ROOT_ITEM_SIZE, DataCommitment, DataPath, HASH_SIZE};
use crate::verify::{open_chunk_root_range, verify_chunk_root_range};

/// A validated non-empty half-open range of chunk indexes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ChunkRange {
    pub(crate) start: u32,
    pub(crate) end: u32,
}

impl ChunkRange {
    pub(crate) fn new(
        geometry: &Geometry,
        data_size: u64,
        first_chunk: u32,
        chunk_count: u32,
    ) -> Result<Self, SizeError> {
        let tree_chunk_count = geometry.chunk_count(data_size)?;
        match first_chunk.checked_add(chunk_count) {
            Some(end) if chunk_count > 0 && end <= tree_chunk_count => Ok(Self {
                start: first_chunk,
                end,
            }),
            _ => Err(SizeError::ChunkRangeOutOfRange {
                chunk_start: first_chunk,
                chunk_end: first_chunk.saturating_add(chunk_count),
                chunk_count: tree_chunk_count,
            }),
        }
    }
}

/// A validated non-empty range of global segment indexes.
#[derive(Debug, Clone, Copy)]
pub struct SegmentRange {
    pub first: u64,
    pub end: u64,
}

impl SegmentRange {
    pub fn first_chunk(self, geometry: &Geometry) -> u32 {
        let chunk = self.first / u64::from(geometry.segments_per_chunk());
        u32::try_from(chunk).expect("a legal global segment index has a u32 chunk index")
    }

    pub fn last_chunk(self, geometry: &Geometry) -> u32 {
        let chunk = (self.end - 1) / u64::from(geometry.segments_per_chunk());
        u32::try_from(chunk).expect("a legal global segment index has a u32 chunk index")
    }

    pub(crate) fn chunks(self, geometry: &Geometry) -> ChunkRange {
        ChunkRange {
            start: self.first_chunk(geometry),
            end: self
                .last_chunk(geometry)
                .checked_add(1)
                .expect("a covered chunk index is below a u32 chunk count"),
        }
    }

    /// Local half-open segment interval for one covered chunk.
    pub fn in_chunk(self, geometry: &Geometry, chunk_index: u32) -> (u32, u32) {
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

pub fn validate_segment_range(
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
pub fn segment_range_byte_len(geometry: &Geometry, data_size: u64, range: SegmentRange) -> u64 {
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
pub fn boundary_hash_count(mut start: u32, mut end: u32, mut width: u32) -> usize {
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

pub fn range_proof_hash_count(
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

/// Exact byte length of a chunk-range part (spec §5). `None` above `usize::MAX`.
pub(crate) fn chunk_range_part_len(tree_chunk_count: u32, range: ChunkRange) -> Option<usize> {
    let items = usize::try_from(range.end - range.start)
        .ok()?
        .checked_mul(CHUNK_ROOT_ITEM_SIZE)?;
    let boundary =
        boundary_hash_count(range.start, range.end, tree_chunk_count).checked_mul(HASH_SIZE)?;
    items.checked_add(boundary)
}

/// Byte length of the in-chunk boundary hashes in a segment range proof.
///
/// Only the two end chunks can be partly covered (spec §5), so the work does not
/// grow with the range. Each end chunk uses its real segment count `s` (unpadded
/// RFC 9162).
pub(crate) fn in_chunk_boundary_len(
    geometry: &Geometry,
    data_size: u64,
    range: SegmentRange,
) -> usize {
    let first_chunk = range.first_chunk(geometry);
    let last_chunk = range.last_chunk(geometry);
    let count = |chunk_index| {
        let (start, end) = range.in_chunk(geometry, chunk_index);
        let segment_count = geometry
            .chunk_segment_count(data_size, chunk_index)
            .expect("a validated segment range covers only valid chunks");
        boundary_hash_count(start, end, segment_count)
    };
    let hashes = if first_chunk == last_chunk {
        count(first_chunk)
    } else {
        count(first_chunk) + count(last_chunk)
    };
    hashes * HASH_SIZE
}

/// In-chunk boundary hashes of the end chunks, then the chunk-range part (spec §5).
///
/// The caller checked that the bytes hash to the chunk roots in `part`.
pub(crate) fn assemble_segment_range_proof(
    geometry: &Geometry,
    data_size: u64,
    range: SegmentRange,
    first_chunk_bytes: &[u8],
    last_chunk_bytes: &[u8],
    part: &[u8],
) -> DataPath {
    let first_chunk = range.first_chunk(geometry);
    let last_chunk = range.last_chunk(geometry);
    let in_chunk_bytes = in_chunk_boundary_len(geometry, data_size, range);
    let mut proof = Vec::with_capacity(in_chunk_bytes.saturating_add(part.len()));
    let (start, end) = range.in_chunk(geometry, first_chunk);
    append_in_chunk_boundaries(geometry, first_chunk_bytes, start, end, &mut proof);
    if last_chunk != first_chunk {
        let (start, end) = range.in_chunk(geometry, last_chunk);
        append_in_chunk_boundaries(geometry, last_chunk_bytes, start, end, &mut proof);
    }
    debug_assert_eq!(proof.len(), in_chunk_bytes);
    proof.extend_from_slice(part);
    DataPath::from_generated(proof)
}

/// Build a chunk-range part from stored chunk paths, with no chunk bytes (spec §5).
///
/// `chunk_paths` holds exactly one path per covered chunk, in order from
/// `first_chunk`. The count and the range are checked before any path is
/// borrowed. Each path is borrowed once. The result is verified once against
/// `commitment`, so a wrong chunk root, or a wrong sibling that the part uses,
/// fails here. Each path contributes `be32(k) ‖ R_k`, and only the outer
/// boundary siblings of the first and last path are read. Siblings that the
/// part does not use are not checked. The bytes equal
/// [`crate::DataTree::chunk_root_range_proof`].
pub fn chunk_root_range_proof<P: AsRef<[u8]>>(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    first_chunk: u32,
    chunk_paths: &[P],
) -> Result<DataPath, VerifyError> {
    let path_count =
        u32::try_from(chunk_paths.len()).map_err(|_| VerifyError::ChunkPathCountMismatch {
            expected: geometry.chunk_count(data_size).unwrap_or(0),
            actual: chunk_paths.len(),
        })?;
    let range = ChunkRange::new(geometry, data_size, first_chunk, path_count)?;
    let tree_chunk_count = geometry.chunk_count(data_size)?;
    let mut part = Vec::with_capacity(chunk_range_part_len(tree_chunk_count, range).unwrap_or(0));
    // The range is non-empty, so both endpoints exist. Hold those two slices
    // and borrow every other path only inside the loop.
    let first_path = chunk_paths[0].as_ref();
    let last_path = if chunk_paths.len() == 1 {
        first_path
    } else {
        chunk_paths[chunk_paths.len() - 1].as_ref()
    };
    for (offset, chunk_index) in (range.start..range.end).enumerate() {
        let path = if offset == 0 {
            first_path
        } else if offset + 1 == chunk_paths.len() {
            last_path
        } else {
            chunk_paths[offset].as_ref()
        };
        let expected = CHUNK_ROOT_ITEM_SIZE
            + usize::try_from(
                depth(chunk_index, tree_chunk_count)
                    .expect("the range was checked against the chunk count"),
            )
            .expect("depth fits usize")
                * HASH_SIZE;
        if path.len() != expected {
            return Err(VerifyError::InvalidProofLength {
                expected,
                actual: path.len(),
            });
        }
        part.extend_from_slice(&path[..CHUNK_ROOT_ITEM_SIZE]);
    }
    append_chunk_boundaries_from_paths(
        range,
        tree_chunk_count,
        &first_path[CHUNK_ROOT_ITEM_SIZE..],
        &last_path[CHUNK_ROOT_ITEM_SIZE..],
        &mut part,
    )?;
    let part = DataPath::from_generated(part);
    verify_chunk_root_range(
        geometry,
        commitment,
        data_size,
        first_chunk,
        path_count,
        &part,
    )?;
    Ok(part)
}

/// Build a segment range proof from stored chunk paths (spec §5).
///
/// `chunk_paths` holds exactly one path per covered chunk, in order: each path
/// carries the chunk root that the proof needs. The caller also supplies the
/// complete bytes of the first and last covered chunks. Because storage nodes
/// index chunk-level paths rather than per-segment subtrees, building a
/// sub-chunk proof can require fetching and unpacking those 1–2 boundary chunks
/// to derive the missing in-chunk segment sibling hashes (chunk-aligned range
/// proofs via [`chunk_root_range_proof`] need no chunk bytes). It does not need
/// the complete data tree. The output has the same bytes as
/// [`crate::DataTree::segment_range_proof`].
#[expect(
    clippy::too_many_arguments,
    reason = "the helper needs both endpoint bytes and every covered path"
)]
pub fn segment_range_proof_from_chunk_proofs<P: AsRef<[u8]>>(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    first_segment: u64,
    segment_count: u64,
    chunk_paths: &[P],
    first_chunk_bytes: &[u8],
    last_chunk_bytes: &[u8],
) -> Result<DataPath, VerifyError> {
    let range = validate_segment_range(geometry, data_size, first_segment, segment_count)?;
    let chunks = range.chunks(geometry);
    let covered = chunks.end - chunks.start;
    if u32::try_from(chunk_paths.len()) != Ok(covered) {
        return Err(VerifyError::ChunkPathCountMismatch {
            expected: covered,
            actual: chunk_paths.len(),
        });
    }
    validate_end_chunks(
        geometry,
        data_size,
        chunks,
        first_chunk_bytes,
        last_chunk_bytes,
    )?;
    let part = chunk_root_range_proof(geometry, commitment, data_size, chunks.start, chunk_paths)?;
    // The part was verified, so each `R_k` in it is the committed root.
    // Compare the endpoint slices with that copy. Do not borrow the paths again.
    let part_bytes = part.as_bytes();
    let last_index = usize::try_from(covered - 1).expect("a covered chunk index fits usize");
    finish_segment_range_proof(
        geometry,
        data_size,
        range,
        first_chunk_bytes,
        last_chunk_bytes,
        verified_chunk_root(part_bytes, 0),
        (covered > 1).then(|| verified_chunk_root(part_bytes, last_index)),
        part_bytes,
    )
}

/// Build a segment range proof from a chunk-range part (spec §5).
///
/// `part` covers the exact chunk range of the segment range. A wider part is
/// rejected. The caller supplies the complete bytes of the first and last
/// covered chunks and does not supply the other chunk paths. A one-chunk range
/// uses the same bytes for both ends. The output has the same bytes as
/// [`crate::DataTree::segment_range_proof`].
#[expect(
    clippy::too_many_arguments,
    reason = "the helper needs both endpoint bytes and the chunk-range part"
)]
pub fn segment_range_proof_from_chunk_range_part(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    first_segment: u64,
    segment_count: u64,
    part: impl AsRef<[u8]>,
    first_chunk_bytes: &[u8],
    last_chunk_bytes: &[u8],
) -> Result<DataPath, VerifyError> {
    let range = validate_segment_range(geometry, data_size, first_segment, segment_count)?;
    let chunks = range.chunks(geometry);
    validate_end_chunks(
        geometry,
        data_size,
        chunks,
        first_chunk_bytes,
        last_chunk_bytes,
    )?;
    let part = part.as_ref();
    let roots = open_chunk_root_range(geometry, commitment, data_size, chunks, part)?;
    finish_segment_range_proof(
        geometry,
        data_size,
        range,
        first_chunk_bytes,
        last_chunk_bytes,
        roots[0].as_bytes(),
        (roots.len() > 1).then(|| roots[roots.len() - 1].as_bytes().as_slice()),
        part,
    )
}

fn validate_end_chunks(
    geometry: &Geometry,
    data_size: u64,
    chunks: ChunkRange,
    first_chunk_bytes: &[u8],
    last_chunk_bytes: &[u8],
) -> Result<(), VerifyError> {
    for (chunk_index, bytes) in [
        (chunks.start, first_chunk_bytes),
        (chunks.end - 1, last_chunk_bytes),
    ] {
        let expected = geometry.chunk_len(data_size, chunk_index)?;
        let actual = u64::try_from(bytes.len()).expect("byte length fits u64");
        if actual != expected {
            return Err(VerifyError::InvalidChunkLength { expected, actual });
        }
    }
    // One chunk is supplied twice. Check equality before any path or part is
    // read so a bad proof cannot hide unequal slices, and hash it once. Spec §5.
    if chunks.start + 1 == chunks.end && first_chunk_bytes != last_chunk_bytes {
        return Err(VerifyError::ChunkRootMismatch);
    }
    Ok(())
}

fn finish_segment_range_proof(
    geometry: &Geometry,
    data_size: u64,
    range: SegmentRange,
    first_chunk_bytes: &[u8],
    last_chunk_bytes: &[u8],
    first_root: &[u8],
    // `None` for a one-chunk range: its two slices are already equal, so the
    // chunk is hashed once.
    last_root: Option<&[u8]>,
    part: &[u8],
) -> Result<DataPath, VerifyError> {
    let last = last_root.map(|root| (last_chunk_bytes, root));
    for (bytes, root) in std::iter::once((first_chunk_bytes, first_root)).chain(last) {
        let hashed = chunk_root(geometry, bytes).expect("chunk length is in 1..=chunk_size");
        if hashed.as_bytes() != root {
            return Err(VerifyError::ChunkRootMismatch);
        }
    }
    Ok(assemble_segment_range_proof(
        geometry,
        data_size,
        range,
        first_chunk_bytes,
        last_chunk_bytes,
        part,
    ))
}

/// `R_k` of covered chunk `index` in a verified chunk-range part.
fn verified_chunk_root(part: &[u8], index: usize) -> &[u8] {
    let start = index * CHUNK_ROOT_ITEM_SIZE + size_of::<u32>();
    &part[start..start + HASH_SIZE]
}

fn append_chunk_boundaries_from_paths(
    range: ChunkRange,
    chunk_count: u32,
    first_siblings: &[u8],
    last_siblings: &[u8],
    output: &mut Vec<u8>,
) -> Result<(), VerifyError> {
    let first_by_level = siblings_by_level(range.start, chunk_count, first_siblings)?;
    let last_by_level = siblings_by_level(range.end - 1, chunk_count, last_siblings)?;
    let mut start = range.start;
    let mut end = range.end;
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

fn siblings_by_level(
    chunk_index: u32,
    chunk_count: u32,
    siblings: &[u8],
) -> Result<Vec<Option<&[u8]>>, VerifyError> {
    let mut siblings = siblings.chunks_exact(HASH_SIZE);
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
