//! Proof checks (spec §5, §12).
//!
//! The order is fixed: range, byte length, proof length, the indexes in the
//! path, the climb to the commitment, and only then the hash of the opened
//! bytes. A bad path therefore fails before any chunk or segment is hashed
//! (spec §9). The climb starts at the chunk leaf `chunk_leaf(c, R_c)`. The
//! caller supplies `c` and, for a segment, `j`. The indexes inside a path are
//! compared with those values and are never a source for the climb. Direction
//! bits come from the checked `(c, s)`. An in-chunk sibling subtree that lies
//! entirely past the data must be `empty(ℓ)` (spec §5, §9).

use crate::chunk::chunk_root;
use crate::error::{SizeError, VerifyError};
use crate::geometry::{Geometry, SubtreeHeight};
use crate::hash::{
    self, chunk_leaf, empty, ingress_chunk_leaf, ingress_node, ingress_segment_leaf, leaf, node,
};
use crate::ingress::{signer_chunk_root, signer_empty_table};
use crate::range::{
    ChunkRange, chunk_range_part_len, in_chunk_boundary_len, segment_range_byte_len,
    validate_segment_range,
};
use crate::shape::{SiblingSide, climb, depth, path_steps};
use crate::types::{
    CHUNK_ROOT_ITEM_SIZE, DataCommitment, DataPath, DataRoot, HASH_SIZE, IngressPath, IngressRoot,
    NodeHash, SEGMENT_INDEX_LEN,
};

/// Open the chunk root of one chunk with no chunk bytes (spec §5).
///
/// Returns the `R_c` committed at `chunk_index` under an anchored commitment
/// (spec §6). It does not prove that anyone holds the bytes. A path with no
/// bytes is not a size proof (spec §9). For a fixed honest root and geometry,
/// checking the claimed last chunk guarantees the chunk count, and not the
/// exact size: every size with that count has the same path. Another path may
/// leave the count ambiguous: chunk 0 with one right sibling fixes the count
/// at two, and the same chunk with two right siblings fits both three and
/// four. Checking the claimed last data segment is sufficient to prove the
/// size (spec §6).
///
/// `c` is `chunk_index`: the index the caller asks for, never one read from the
/// path.
pub fn verify_chunk_root(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    chunk_index: u32,
    path: &DataPath,
) -> Result<NodeHash, VerifyError> {
    open_chunk_root(geometry, commitment, data_size, chunk_index, path)
}

fn open_chunk_root(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    chunk_index: u32,
    path: &[u8],
) -> Result<NodeHash, VerifyError> {
    let chunk_count = geometry.chunk_count(data_size)?;
    let siblings_depth = depth(chunk_index, chunk_count).ok_or(VerifyError::Size(
        SizeError::ChunkIndexOutOfRange {
            chunk_index,
            chunk_count,
        },
    ))?;
    require_proof_length(path, chunk_path_len(siblings_depth))?;
    let (root, siblings) = split_chunk_path(path, chunk_index)?;
    let climbed = climb(
        chunk_leaf(chunk_index, &root),
        chunk_index,
        chunk_count,
        siblings,
    )
    .ok_or(VerifyError::CommitmentMismatch)?;
    commitment_matches(geometry, commitment, climbed, data_size)?;
    Ok(root)
}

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
    let proven_root = verify_chunk_root(geometry, commitment, data_size, chunk_index, proof)?;
    // The length check enforces `1..=chunk_size`, which is `chunk_root`'s precondition.
    let root = chunk_root(geometry, bytes).expect("chunk length is in 1..=chunk_size");
    if root == proven_root {
        Ok(())
    } else {
        Err(VerifyError::ChunkRootMismatch)
    }
}

/// Check one segment against an anchored commitment (spec §5, §6).
///
/// The proof is `be16(s)`, then the `h` in-chunk siblings, then the chunk path.
/// `embedded_s` must equal `segment_index`. The Merkle climb does not read
/// `be16(s)`: its direction bits come from the checked `(c, s)`. Several
/// segments of one chunk do not need the path again: open `R_c` once with
/// [`verify_chunk_root`], then call [`verify_segment_in_chunk`] for each.
/// That helper takes the raw siblings, with no `be16(s)` prefix.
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
    let siblings_depth =
        depth(chunk_index, chunk_count).expect("segment_len requires chunk_index < chunk_count");
    let in_chunk_bytes = in_chunk_path_len(geometry);
    require_proof_length(
        proof,
        SEGMENT_INDEX_LEN + in_chunk_bytes + chunk_path_len(siblings_depth),
    )?;
    let (in_chunk, chunk_path) = split_segment_proof(
        proof,
        segment_index,
        geometry.segments_per_chunk(),
        in_chunk_bytes,
    )?;
    let chunk_root = open_chunk_root(geometry, commitment, data_size, chunk_index, chunk_path)?;
    verify_segment_in_chunk(
        geometry,
        &chunk_root,
        data_size,
        chunk_index,
        segment_index,
        bytes,
        in_chunk,
    )
}

/// Check one segment against a chunk root that the caller already trusts (spec §5).
///
/// `chunk_root` must be `R_c` of `chunk_index`, for example the result of
/// [`verify_chunk_root`]. `siblings` is the `h` in-chunk siblings, level 0
/// first, with no `be16(s)` prefix. Direction bits come from the checked
/// `(chunk_index, segment_index)`, not from those bytes. [`verify_segment`]
/// checks that the proof's `be16(s)` equals `segment_index` before this climb.
///
/// An in-chunk sibling whose subtree lies entirely past the data must be
/// `empty(ℓ)`. The first segment of that subtree follows from `(n, c, j)`
/// before the climb (spec §5, §9). The pin does not open a sibling that is
/// only partly past the data. A bad empty leaf inside it does not fail every
/// data segment.
///
/// `c` is `chunk_index`. `j` is `segment_index`.
pub fn verify_segment_in_chunk(
    geometry: &Geometry,
    chunk_root: &NodeHash,
    data_size: u64,
    chunk_index: u32,
    segment_index: u32,
    bytes: &[u8],
    siblings: &[u8],
) -> Result<(), VerifyError> {
    // `segment_len` checks `1 <= n <= max`, `c < C`, and `j < SPC` (spec §5).
    let segment_length = geometry.segment_len(data_size, chunk_index, segment_index)?;
    if let Err(actual) = exact_byte_length(bytes, segment_length) {
        return Err(VerifyError::InvalidSegmentLength {
            expected: segment_length,
            actual,
        });
    }
    require_proof_length(siblings, in_chunk_path_len(geometry))?;
    let data_segments = data_segment_count(geometry, data_size, chunk_index)?;
    let mut root = leaf(bytes);
    // `node_index` starts as `j` and is `j >> ℓ` at level `ℓ` (spec §5).
    let mut node_index = segment_index;
    for (level, sibling) in siblings.chunks_exact(HASH_SIZE).enumerate() {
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
    if root == *chunk_root {
        Ok(())
    } else {
        Err(VerifyError::ChunkRootMismatch)
    }
}

/// Open the signer chunk root of one chunk with no chunk bytes (spec §12).
///
/// `geometry` comes from a trusted source such as consensus configuration.
/// Every other argument except `chunk_index` and `ingress_path` is a field of
/// one signed ingress proof, or its recovered signer. The commitment is derived
/// here from `geometry`, `data_root`, and `data_size`, so a caller cannot
/// supply another one.
///
/// The result is what `signer` committed for the chunk. It does not prove that
/// the signer holds the data. The caller checks the signature, the signer, and
/// the transaction.
#[expect(
    clippy::too_many_arguments,
    reason = "the verifier takes every bound field"
)]
pub fn verify_ingress_chunk_root(
    geometry: &Geometry,
    data_root: &DataRoot,
    data_size: u64,
    ingress_root: &IngressRoot,
    signer: &[u8; 20],
    chunk_start: u32,
    chunk_end: u32,
    chunk_index: u32,
    ingress_path: &IngressPath,
) -> Result<NodeHash, VerifyError> {
    let range = IngressRange::new(geometry, data_size, chunk_start, chunk_end, chunk_index)?;
    require_proof_length(ingress_path, range.path_len())?;
    range.open_chunk_root(
        &hash::data_commitment(geometry, data_root, data_size),
        ingress_root,
        signer,
        ingress_path,
    )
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
    let range = IngressRange::new(geometry, data_size, chunk_start, chunk_end, chunk_index)?;
    let chunk_length = geometry.chunk_len(data_size, chunk_index)?;
    if let Err(actual) = exact_byte_length(bytes, chunk_length) {
        return Err(VerifyError::InvalidChunkLength {
            expected: chunk_length,
            actual,
        });
    }
    require_proof_length(data_path, range.data_path_len())?;
    require_proof_length(ingress_path, range.path_len())?;

    let _ = split_chunk_path(data_path, chunk_index)?;
    let proven_root = range.open_chunk_root(commitment, ingress_root, signer, ingress_path)?;
    verify_chunk(
        geometry,
        commitment,
        data_size,
        chunk_index,
        bytes,
        data_path,
    )?;
    let signer_root = signer_chunk_root(geometry, signer, bytes).map_err(|error| {
        let actual = match error {
            crate::error::ChunkLengthError::Empty => 0,
            crate::error::ChunkLengthError::TooLong { chunk_length, .. } => chunk_length,
        };
        VerifyError::InvalidChunkLength {
            expected: chunk_length,
            actual,
        }
    })?;
    if signer_root == proven_root {
        Ok(())
    } else {
        Err(VerifyError::ChunkRootMismatch)
    }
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
    let range = IngressRange::new(geometry, data_size, chunk_start, chunk_end, chunk_index)?;
    let data_segments = data_segment_count(geometry, data_size, chunk_index)?;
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
    let in_chunk_bytes = in_chunk_path_len(geometry);
    // `data_path` is the §5 single-segment proof, so it starts with `be16(s)`.
    // `ingress_path` is signer-bound in-chunk siblings and then the ingress
    // chunk path. It has no segment-index prefix.
    require_proof_length(
        data_path,
        SEGMENT_INDEX_LEN + in_chunk_bytes + range.data_path_len(),
    )?;
    require_proof_length(ingress_path, in_chunk_bytes + range.path_len())?;

    let (data_in_chunk, data_chunk_path) = split_segment_proof(
        data_path,
        segment_index,
        geometry.segments_per_chunk(),
        in_chunk_bytes,
    )?;
    let _ = split_chunk_path(data_chunk_path, chunk_index)?;

    let (in_chunk, ingress_chunk_path) = ingress_path
        .split_at_checked(in_chunk_bytes)
        .expect("the ingress path length includes all in-chunk siblings");
    let proven_root =
        range.open_chunk_root(commitment, ingress_root, signer, ingress_chunk_path)?;
    let data_chunk_root = open_chunk_root(
        geometry,
        commitment,
        data_size,
        chunk_index,
        data_chunk_path,
    )?;
    verify_segment_in_chunk(
        geometry,
        &data_chunk_root,
        data_size,
        chunk_index,
        segment_index,
        bytes,
        data_in_chunk,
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
    if signer_chunk_root == proven_root {
        Ok(())
    } else {
        Err(VerifyError::ChunkRootMismatch)
    }
}

/// Open the chunk roots of `chunk_count` consecutive chunks with no bytes (spec §5).
///
/// `part` is a chunk-range part: `be32(k) ‖ R_k` for each covered chunk, then
/// the chunk-tree boundary hashes. For one chunk it has the same bytes as the
/// chunk path. The roots are in chunk order from `first_chunk`.
pub fn verify_chunk_root_range(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    first_chunk: u32,
    chunk_count: u32,
    part: impl AsRef<[u8]>,
) -> Result<Vec<NodeHash>, VerifyError> {
    let range = ChunkRange::new(geometry, data_size, first_chunk, chunk_count)?;
    // Length is checked on the borrowed bytes before any root allocation.
    open_chunk_root_range(geometry, commitment, data_size, range, part.as_ref())
}

pub(crate) fn open_chunk_root_range(
    geometry: &Geometry,
    commitment: &DataCommitment,
    data_size: u64,
    range: ChunkRange,
    part: &[u8],
) -> Result<Vec<NodeHash>, VerifyError> {
    let tree_chunk_count = geometry.chunk_count(data_size)?;
    // A length above `usize::MAX` cannot be the length of a slice.
    let expected = chunk_range_part_len(tree_chunk_count, range).unwrap_or(usize::MAX);
    require_proof_length(part, expected)?;
    let items_len = usize::try_from(range.end - range.start).expect("chunk count fits usize")
        * CHUNK_ROOT_ITEM_SIZE;
    let (items, boundary) = part
        .split_at_checked(items_len)
        .expect("the part length includes every chunk root item");
    let mut roots = Vec::with_capacity(items.len() / CHUNK_ROOT_ITEM_SIZE);
    let mut leaves = Vec::with_capacity(items.len() / CHUNK_ROOT_ITEM_SIZE);
    for (item, chunk_index) in items
        .chunks_exact(CHUNK_ROOT_ITEM_SIZE)
        .zip(range.start..range.end)
    {
        let (root, _) = split_chunk_path(item, chunk_index)?;
        leaves.push(chunk_leaf(chunk_index, &root));
        roots.push(root);
    }
    let mut cursor = ProofCursor::new(boundary);
    let climbed = climb_interval(
        leaves,
        range.start,
        range.end,
        tree_chunk_count,
        None,
        &mut cursor,
    )?;
    if !cursor.is_empty() {
        return Err(VerifyError::CommitmentMismatch);
    }
    commitment_matches(geometry, commitment, climbed, data_size)?;
    Ok(roots)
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
/// The proof is the in-chunk boundary hashes of the first covered chunk, those
/// of the last covered chunk if it is another chunk, and then the chunk-range
/// part of [`verify_chunk_root_range`]. At each level the left boundary comes
/// before the right boundary. For one data segment the bytes equal
/// `single_proof[SEGMENT_INDEX_LEN..]`, where `single_proof` is the proof for
/// [`verify_segment`] (which prepends the requested local segment index as
/// `be16(s)`). The part is checked before any segment is hashed.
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
    let chunk_range = range.chunks(geometry);
    let in_chunk_bytes = in_chunk_boundary_len(geometry, range);
    let expected_proof = chunk_range_part_len(geometry.chunk_count(data_size)?, chunk_range)
        .and_then(|part_length| part_length.checked_add(in_chunk_bytes))
        .unwrap_or(usize::MAX);
    require_proof_length(proof, expected_proof)?;
    let (in_chunk, part) = proof
        .split_at_checked(in_chunk_bytes)
        .expect("the proof length includes the in-chunk boundary hashes");
    let proven_roots = open_chunk_root_range(geometry, commitment, data_size, chunk_range, part)?;
    let mut cursor = ProofCursor::new(in_chunk);
    let mut byte_offset = 0_usize;

    for (chunk_index, proven_root) in (chunk_range.start..chunk_range.end).zip(&proven_roots) {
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
        let data_segments = data_segment_count(geometry, data_size, chunk_index)?;
        let root = climb_interval(
            nodes,
            local_start,
            local_end,
            geometry.segments_per_chunk(),
            Some(data_segments),
            &mut cursor,
        )?;
        if root != *proven_root {
            return Err(VerifyError::ChunkRootMismatch);
        }
    }
    debug_assert_eq!(byte_offset, bytes.len());

    if cursor.is_empty() {
        Ok(())
    } else {
        Err(VerifyError::CommitmentMismatch)
    }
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

/// Split `be16(s) ‖ in-chunk siblings ‖ chunk path`.
///
/// The caller checked the exact proof length. `embedded_s` must equal
/// `segment_index`. An embedded index at or above `segments_per_chunk` is
/// [`SizeError::SegmentIndexOutOfRange`]. The climb does not read `be16(s)`.
fn split_segment_proof(
    proof: &[u8],
    segment_index: u32,
    segments_per_chunk: u32,
    in_chunk_bytes: usize,
) -> Result<(&[u8], &[u8]), VerifyError> {
    let (index, rest) = proof
        .split_first_chunk::<SEGMENT_INDEX_LEN>()
        .expect("the proof length includes the segment index");
    let embedded = u32::from(u16::from_be_bytes(*index));
    if embedded >= segments_per_chunk {
        return Err(VerifyError::Size(SizeError::SegmentIndexOutOfRange {
            segment_index: embedded,
            segments_per_chunk,
        }));
    }
    if embedded != segment_index {
        return Err(VerifyError::SegmentIndexMismatch {
            expected: segment_index,
            actual: embedded,
        });
    }
    let (in_chunk, chunk_path) = rest
        .split_at_checked(in_chunk_bytes)
        .expect("the proof length includes the in-chunk siblings");
    Ok((in_chunk, chunk_path))
}

/// Split `be32(c) ‖ R_c ‖ rest` and require the index the caller expects (spec §5).
///
/// The caller checked that the slice holds at least one item.
fn split_chunk_path(path: &[u8], expected_index: u32) -> Result<(NodeHash, &[u8]), VerifyError> {
    let (index, rest) = path
        .split_first_chunk::<{ size_of::<u32>() }>()
        .expect("the path length includes the chunk index");
    let (root, siblings) = rest
        .split_first_chunk::<HASH_SIZE>()
        .expect("the path length includes the chunk root");
    let actual = u32::from_be_bytes(*index);
    if actual != expected_index {
        return Err(VerifyError::ChunkIndexMismatch {
            expected: expected_index,
            actual,
        });
    }
    Ok((NodeHash::from(*root), siblings))
}

/// `36 + 32 × depth` (spec §5, §12).
fn chunk_path_len(siblings_depth: u32) -> usize {
    CHUNK_ROOT_ITEM_SIZE + usize::try_from(siblings_depth).expect("depth fits usize") * HASH_SIZE
}

/// `32 × h` (spec §5, §12).
fn in_chunk_path_len(geometry: &Geometry) -> usize {
    usize::try_from(geometry.height()).expect("height fits usize") * HASH_SIZE
}

/// `s = ceil(chunk_len(n, c) / segment_size)`. A segment at or past `s` is empty (spec §5).
fn data_segment_count(
    geometry: &Geometry,
    data_size: u64,
    chunk_index: u32,
) -> Result<u32, SizeError> {
    let chunk_length = geometry.chunk_len(data_size, chunk_index)?;
    Ok(
        u32::try_from(chunk_length.div_ceil(geometry.segment_size()))
            .expect("ceil(chunk_len / segment_size) is at most segments_per_chunk"),
    )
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

/// One chunk inside a validated ingress range (spec §12).
struct IngressRange {
    chunk_start: u32,
    range_chunk_count: u32,
    chunk_index: u32,
    tree_chunk_count: u32,
}

impl IngressRange {
    fn new(
        geometry: &Geometry,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
        chunk_index: u32,
    ) -> Result<Self, VerifyError> {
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
        Ok(Self {
            chunk_start,
            range_chunk_count,
            chunk_index,
            tree_chunk_count: chunk_count,
        })
    }

    fn relative_index(&self) -> u32 {
        self.chunk_index
            .checked_sub(self.chunk_start)
            .expect("the chunk index is at or after the range start")
    }

    fn data_path_len(&self) -> usize {
        chunk_path_len(
            depth(self.chunk_index, self.tree_chunk_count)
                .expect("the index was checked against the upload chunk count"),
        )
    }

    fn path_len(&self) -> usize {
        chunk_path_len(
            depth(self.relative_index(), self.range_chunk_count)
                .expect("the relative index was checked against the range chunk count"),
        )
    }

    /// The caller checked that `path` has [`Self::path_len`] bytes.
    fn open_chunk_root(
        &self,
        commitment: &DataCommitment,
        expected_root: &IngressRoot,
        signer: &[u8; 20],
        path: &[u8],
    ) -> Result<NodeHash, VerifyError> {
        let (signer_chunk_root, siblings) = split_chunk_path(path, self.chunk_index)?;
        let range_root = ingress_climb(
            ingress_chunk_leaf(self.chunk_index, &signer_chunk_root),
            self.relative_index(),
            self.range_chunk_count,
            siblings,
        )
        .ok_or(VerifyError::CommitmentMismatch)?;
        let root = hash::ingress_root(
            &range_root,
            commitment,
            signer,
            self.chunk_start,
            self.range_chunk_count,
        );
        if root == *expected_root {
            Ok(signer_chunk_root)
        } else {
            Err(VerifyError::CommitmentMismatch)
        }
    }
}

fn require_proof_length(proof: &[u8], expected: usize) -> Result<(), VerifyError> {
    if proof.len() == expected {
        Ok(())
    } else {
        Err(VerifyError::InvalidProofLength {
            expected,
            actual: proof.len(),
        })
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
