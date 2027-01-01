//! Failures for geometry, building, proofs, and verification.
//!
//! Verifiers return these instead of panicking. Length checks run before any
//! hashing (spec §9).

use thiserror::Error;

/// `Geometry::new` rejected a parameter set (spec §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum GeometryError {
    /// `chunk_size` is 0.
    #[error("chunk_size must be greater than 0")]
    ChunkSizeZero,
    /// `segment_size` is 0.
    #[error("segment_size must be greater than 0")]
    SegmentSizeZero,
    /// `chunk_size` is not divisible by `segment_size`.
    #[error("chunk_size {chunk_size} is not divisible by segment_size {segment_size}")]
    ChunkSizeNotMultiple {
        /// Rejected chunk size.
        chunk_size: u64,
        /// Rejected segment size.
        segment_size: u64,
    },
    /// Derived `segments_per_chunk = chunk_size / segment_size` must be a power of two in `1..=MAX_SEGMENTS_PER_CHUNK`.
    #[error(
        "segments_per_chunk {segments_per_chunk} (chunk_size / segment_size) must be a power of two in 1..={max_segments_per_chunk}",
        max_segments_per_chunk = crate::geometry::MAX_SEGMENTS_PER_CHUNK
    )]
    SegmentsPerChunk {
        /// Rejected derived value (`chunk_size / segment_size`).
        segments_per_chunk: u64,
    },
    /// `MAX_CHUNK_COUNT * chunk_size` does not fit in `u64`.
    #[error("MAX_CHUNK_COUNT * chunk_size does not fit in u64")]
    MaxDataSizeOverflow,
}

/// A length or index is outside the geometry (spec §2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum SizeError {
    /// `n` is 0 or above `MAX_CHUNK_COUNT * chunk_size`.
    #[error("data_size {data_size} is outside 1..={max_data_size}")]
    DataSizeOutOfRange {
        /// Rejected byte length (`n`).
        data_size: u64,
        /// Maximum byte length for this geometry.
        max_data_size: u64,
    },
    /// Chunk index `c` is not strictly below the chunk count.
    #[error("chunk index {chunk_index} is outside 0..{chunk_count}")]
    ChunkIndexOutOfRange {
        /// Rejected chunk index (`c`).
        chunk_index: u32,
        /// Chunk count for the data size.
        chunk_count: u32,
    },
    /// Segment index `j` is not strictly below the chunk's real segment count.
    ///
    /// A single-segment proof whose embedded `be16(s)` is not strictly below
    /// that count uses this error as well.
    #[error("segment index {segment_index} is outside 0..{segments_per_chunk}")]
    SegmentIndexOutOfRange {
        /// Rejected segment index (`j`).
        segment_index: u32,
        /// Exclusive upper bound used by the rejecting API.
        segments_per_chunk: u32,
    },
    /// The half-open chunk range is empty, reversed, or extends past the upload (spec §12).
    #[error("chunk range [{chunk_start}, {chunk_end}) is outside a tree with {chunk_count} chunks")]
    ChunkRangeOutOfRange {
        /// First chunk in the range.
        chunk_start: u32,
        /// First chunk after the range.
        chunk_end: u32,
        /// Chunk count for the data size.
        chunk_count: u32,
    },
    /// The chunk is not in the range whose signer chunk roots the caller supplied (spec §12).
    #[error(
        "chunk index {chunk_index} is outside the {chunk_count} chunks that start at {chunk_start}"
    )]
    ChunkIndexOutsideRange {
        /// Rejected absolute chunk index (`c`).
        chunk_index: u32,
        /// First chunk in the range.
        chunk_start: u32,
        /// Number of supplied chunk roots.
        chunk_count: usize,
    },
    /// A global segment range is empty, overflows, or reaches past the last
    /// segment that holds data.
    #[error(
        "segment range ({first_segment}, {segment_count}) is outside the {data_segment_count} data segments"
    )]
    SegmentRangeOutOfRange {
        /// First global segment index.
        first_segment: u64,
        /// Number of consecutive segments.
        segment_count: u64,
        /// Number of segments that hold at least one data byte.
        data_segment_count: u64,
    },
}

/// `chunk_root` rejected the byte length (spec §4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ChunkLengthError {
    /// A chunk must contain at least one byte.
    #[error("chunk is empty")]
    Empty,
    /// The slice is longer than `chunk_size`.
    #[error("chunk length {chunk_length} exceeds chunk_size {chunk_size}")]
    TooLong {
        /// Rejected length.
        chunk_length: u64,
        /// Geometry chunk size.
        chunk_size: u64,
    },
}

/// The streaming builder rejected a push or a finish (spec §4, §12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum BuildError {
    /// The data size, an index, or an ingress range is outside the tree.
    #[error(transparent)]
    Size(#[from] SizeError),
    /// The chunk length is 0 or above `chunk_size`.
    #[error(transparent)]
    ChunkLength(#[from] ChunkLengthError),
    /// A short chunk is the last chunk. A later push is not a valid upload.
    #[error("push after a short chunk")]
    AfterShortChunk,
    /// The upload would exceed [`crate::MAX_CHUNK_COUNT`].
    #[error("chunk count exceeds MAX_CHUNK_COUNT {max_chunk_count}", max_chunk_count = crate::MAX_CHUNK_COUNT)]
    TooManyChunks,
    /// An ingress chunk does not have its exact geometry-derived length (spec §12).
    #[error("chunk length {actual} does not match {expected}")]
    InvalidChunkLength {
        /// Required length for the next absolute chunk index.
        expected: u64,
        /// Supplied byte length.
        actual: u64,
    },
    /// An ingress range received fewer or more chunks than its fixed count (spec §12).
    #[error("chunk count {actual} does not match {expected}")]
    WrongChunkCount {
        /// Number of chunks in the fixed range.
        expected: u32,
        /// Number of accepted chunks. An excess push reports this number plus one.
        /// A rejected push does not change it.
        actual: u32,
    },
    /// `finish` with no chunks. `data_size` must be at least 1.
    #[error("data tree has no chunks")]
    Empty,
}

/// Proof generation rejected the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ProofError {
    /// The data size or an index is outside the tree.
    #[error(transparent)]
    Size(#[from] SizeError),
    /// The supplied chunk bytes do not have `chunk_len` for this index.
    #[error("chunk length {actual} does not match {expected}")]
    InvalidChunkLength {
        /// Length required by `(data_size, c)`.
        expected: u64,
        /// Length of the supplied slice.
        actual: u64,
    },
    /// The bytes do not hash to the chunk root stored at `c`.
    #[error("chunk bytes do not match the stored chunk root")]
    ChunkRootMismatch,
}

/// A chunk, segment, or size proof failed (spec §5, §12).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum VerifyError {
    /// The data size or an index is outside the geometry.
    #[error(transparent)]
    Size(#[from] SizeError),
    /// `bytes` is not `chunk_len(data_size, c)`.
    #[error("chunk length {actual} does not match {expected}")]
    InvalidChunkLength {
        /// Length required by `(data_size, c)`.
        expected: u64,
        /// Length of the supplied slice.
        actual: u64,
    },
    /// `bytes` is not `segment_len(data_size, c, j)`.
    #[error("segment length {actual} does not match {expected}")]
    InvalidSegmentLength {
        /// Length required by `(data_size, c, j)`.
        expected: u64,
        /// Length of the supplied slice.
        actual: u64,
    },
    /// `bytes` does not have the exact byte length of the requested segment range.
    #[error("segment range length {actual} does not match {expected}")]
    InvalidSegmentRangeLength {
        /// Byte length required by the requested range.
        expected: u64,
        /// Length of the supplied slice.
        actual: u64,
    },
    /// The proof does not have the exact length that spec §5 and §12 give for
    /// the trusted size and index. This fails before any hashing (spec §9).
    #[error("proof length {actual} does not match {expected}")]
    InvalidProofLength {
        /// Byte length required by `(data_size, c[, j])`.
        expected: usize,
        /// Byte length of the supplied proof.
        actual: usize,
    },
    /// The chunk index in the path is not the index the caller expects (spec §5).
    #[error("proof is for chunk {actual}, expected chunk {expected}")]
    ChunkIndexMismatch {
        /// Index the caller asked for (`c`).
        expected: u32,
        /// Index at the same place in the proof.
        actual: u32,
    },
    /// The segment index in a single-segment proof is not the index the caller expects (spec §5).
    ///
    /// An embedded index at or above `segments_per_chunk` is
    /// [`SizeError::SegmentIndexOutOfRange`], not this error.
    #[error("proof is for segment {actual}, expected segment {expected}")]
    SegmentIndexMismatch {
        /// Index the caller asked for (`j`).
        expected: u32,
        /// Index in the leading `be16(s)` of the proof.
        actual: u32,
    },
    /// The bytes do not hash to the chunk root that the path opened (spec §5).
    #[error("bytes do not match the proven chunk root")]
    ChunkRootMismatch,
    /// A range builder needs exactly one stored path per covered chunk (spec §5).
    #[error("{actual} chunk paths do not match the {expected} covered chunks")]
    ChunkPathCountMismatch {
        /// Number of covered chunks.
        expected: u32,
        /// Number of supplied paths.
        actual: usize,
    },
    /// The proof does not open the anchored commitment or ingress root (spec §5, §12).
    ///
    /// A bad climb, a climbed root that does not match the commitment, and an
    /// index outside a valid ingress range all fail here.
    #[error("commitment does not match")]
    CommitmentMismatch,
}

/// A `TxRootTree` build, proof request, or proof check failed (spec §13).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum TxRootError {
    /// The chain chunk size must be positive.
    #[error("chunk_size must be greater than 0")]
    ChunkSizeZero,
    /// A transaction with no data has no positive chunk range.
    #[error("data_size must be greater than 0")]
    DataSizeZero,
    /// A chunk-count sum does not fit in `u64`.
    #[error("transaction range start {start} plus width {width} overflows u64")]
    ChunkRangeOverflow {
        /// Accumulated start.
        start: u64,
        /// Width that does not fit.
        width: u64,
    },
    /// A leaf size must be positive.
    #[error("tx_root leaf {leaf_index} has size 0")]
    ZeroSizeLeaf {
        /// Index of the rejected leaf.
        leaf_index: usize,
    },
    /// The cumulative exclusive end does not fit in `u64`.
    #[error("tx_root leaf {leaf_index} end overflows u64")]
    OffsetOverflow {
        /// Index of the leaf whose end overflowed.
        leaf_index: usize,
    },
    /// The leaf count does not fit in the count root's `u32` field.
    #[error("tx_root leaf count {leaf_count} does not fit in u32")]
    LeafCountOutOfRange {
        /// Supplied leaf count.
        leaf_count: usize,
    },
    /// The leaf index and count do not identify a leaf.
    #[error("tx_root leaf index {leaf_index} is outside 0..{leaf_count}")]
    LeafIndexOutOfRange {
        /// Rejected leaf index.
        leaf_index: usize,
        /// Supplied leaf count.
        leaf_count: usize,
    },
    /// The proof is not exactly `depth` 40-byte sibling steps.
    #[error("tx_root proof length {actual} does not match {expected}")]
    InvalidProofLength {
        /// Byte length required by `(leaf_index, leaf_count)`.
        expected: usize,
        /// Supplied byte length.
        actual: usize,
    },
    /// A sibling step in a `tx_root` proof has width 0.
    #[error("tx_root sibling width must be greater than 0")]
    ZeroSiblingWidth,
    /// Accumulated subtree width in a `tx_root` proof overflows `u64`.
    #[error("tx_root subtree width overflows u64")]
    WidthOverflow,
    /// The proof does not open the supplied root.
    #[error("tx_root does not match")]
    RootMismatch,
}

/// A typed transaction-root proof did not open the expected entry and range offset.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum TxRootVerifyError {
    /// The transaction-root tree rejected the proof structure, entry, or width.
    #[error(transparent)]
    TxRoot(#[from] TxRootError),
    /// The opened range does not start at the trusted offset.
    #[error("transaction starts at {actual}, expected trusted offset {expected}")]
    StartMismatch {
        /// Trusted block-relative offset.
        expected: u64,
        /// Opened block-relative offset.
        actual: u64,
    },
}
