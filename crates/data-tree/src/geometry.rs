//! Chunk and segment layout (spec §2).
//!
//! Lengths use checked arithmetic. `segment_len` returns 0 when the segment
//! starts at or past `data_size`, and it never subtracts past zero.

use crate::error::{GeometryError, SizeError};

/// Upper bound on `segments_per_chunk` (spec §2). A power of two, and at most this.
pub const MAX_SEGMENTS_PER_CHUNK: u32 = 256;

/// Largest chunk count the tree encodes: `c` is be32 in `chunk_key` and `chunk_leaf`.
pub const MAX_CHUNK_COUNT: u32 = u32::MAX;

/// Mainnet and testnet chunk size, 256 KiB (spec §2).
const MAINNET_CHUNK_SIZE: u64 = 262_144;

/// Mainnet and testnet segment size, 4 KiB (spec §2).
const MAINNET_SEGMENT_SIZE: u64 = 4_096;

/// `testing()` chunk size (spec §2). Not the hash width: a test chunk happens to
/// be 32 bytes as well.
const TESTING_CHUNK_SIZE: u64 = 32;

/// `testing()` segment size, 8 bytes (spec §2).
const TESTING_SEGMENT_SIZE: u64 = 8;

/// Validated `(chunk_size, segment_size)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    chunk_size: u64,
    segment_size: u64,
}

impl Geometry {
    /// Mainnet and testnet: 256 KiB chunks and 4 KiB segments (64 segments per chunk).
    pub const MAINNET: Self = Self::from_parts(MAINNET_CHUNK_SIZE, MAINNET_SEGMENT_SIZE);

    /// `testing()`: 32-byte chunks and 8-byte segments (4 segments per chunk).
    pub const TESTING: Self = Self::from_parts(TESTING_CHUNK_SIZE, TESTING_SEGMENT_SIZE);

    /// Accept a geometry or say which rule failed (spec §2).
    ///
    /// `chunk_size / segment_size` (`segments_per_chunk`) may be 1. The lower bound of 2 is a
    /// consumer rule (spec §2); this crate does not make it.
    pub const fn new(chunk_size: u64, segment_size: u64) -> Result<Self, GeometryError> {
        if chunk_size == 0 {
            return Err(GeometryError::ChunkSizeZero);
        }
        if segment_size == 0 {
            return Err(GeometryError::SegmentSizeZero);
        }
        if !chunk_size.is_multiple_of(segment_size) {
            return Err(GeometryError::ChunkSizeNotMultiple {
                chunk_size,
                segment_size,
            });
        }
        let segments_per_chunk = chunk_size / segment_size;
        if segments_per_chunk > MAX_SEGMENTS_PER_CHUNK as u64
            || !segments_per_chunk.is_power_of_two()
        {
            return Err(GeometryError::SegmentsPerChunk { segments_per_chunk });
        }
        if chunk_size.checked_mul(MAX_CHUNK_COUNT as u64).is_none() {
            return Err(GeometryError::MaxDataSizeOverflow);
        }
        Ok(Self::from_parts(chunk_size, segment_size))
    }

    const fn from_parts(chunk_size: u64, segment_size: u64) -> Self {
        Self {
            chunk_size,
            segment_size,
        }
    }

    /// Byte length of one full chunk.
    pub const fn chunk_size(&self) -> u64 {
        self.chunk_size
    }

    /// Byte length of one full segment.
    pub const fn segment_size(&self) -> u64 {
        self.segment_size
    }

    /// Leaves in one chunk subtree (`chunk_size / segment_size`). A power of two in `1..=MAX_SEGMENTS_PER_CHUNK`.
    pub const fn segments_per_chunk(&self) -> u32 {
        (self.chunk_size / self.segment_size) as u32
    }

    /// `h = log2(segments_per_chunk)`, the height of a chunk subtree (spec §2).
    pub const fn height(&self) -> u32 {
        // `segments_per_chunk` is a power of two, so `trailing_zeros` is `log2`.
        self.segments_per_chunk().trailing_zeros()
    }

    /// `MAX_CHUNK_COUNT * chunk_size`. The product fits in `u64`.
    pub const fn max_data_size(&self) -> u64 {
        self.chunk_size * (MAX_CHUNK_COUNT as u64)
    }

    /// `C = ceil(n / chunk_size)` when `1 <= n <= max_data_size`.
    ///
    /// `n` is `data_size`.
    pub const fn chunk_count(&self, data_size: u64) -> Result<u32, SizeError> {
        let max_data_size = self.max_data_size();
        if data_size == 0 || data_size > max_data_size {
            return Err(SizeError::DataSizeOutOfRange {
                data_size,
                max_data_size,
            });
        }
        let count = data_size.div_ceil(self.chunk_size);
        // `TryFrom` is not a const trait yet. The cast is safe: after the range
        // check, `C = ceil(n / chunk_size) <= MAX_CHUNK_COUNT`, which fits `u32`.
        debug_assert!(count <= MAX_CHUNK_COUNT as u64);
        Ok(count as u32)
    }

    /// Number of data bytes in chunk `c` (spec §2 `chunk_len`): `chunk_size` for
    /// every chunk but the last, `1..=chunk_size` for the last. Not a count of
    /// segments. Returns an error unless `c < chunk_count(n)`.
    ///
    /// `n` is `data_size`. `c` is `chunk_index`.
    pub fn chunk_len(&self, data_size: u64, chunk_index: u32) -> Result<u64, SizeError> {
        let chunk_count = self.chunk_count(data_size)?;
        if chunk_index >= chunk_count {
            return Err(SizeError::ChunkIndexOutOfRange {
                chunk_index,
                chunk_count,
            });
        }
        // `c < C <= MAX_CHUNK_COUNT`. `Geometry::new` proved
        // `MAX_CHUNK_COUNT * chunk_size` fits `u64`, so this product does too.
        let start = (chunk_index as u64)
            .checked_mul(self.chunk_size)
            .expect("chunk_index < chunk_count, and MAX_CHUNK_COUNT * chunk_size fits u64");
        // `c < C` and `C = ceil(n / chunk_size)` imply `start < n`.
        let remain = data_size
            .checked_sub(start)
            .expect("chunk_index < chunk_count implies the chunk start is below data_size");
        Ok(if remain < self.chunk_size {
            remain
        } else {
            self.chunk_size
        })
    }

    /// Number of real segments in chunk `c`: `ceil(chunk_len(n, c) / segment_size)`.
    ///
    /// Full chunks have `segments_per_chunk` segments; a partial last chunk has
    /// `1..=segments_per_chunk` segments.
    pub fn chunk_segment_count(&self, data_size: u64, chunk_index: u32) -> Result<u32, SizeError> {
        let chunk_length = self.chunk_len(data_size, chunk_index)?;
        Ok(u32::try_from(chunk_length.div_ceil(self.segment_size()))
            .expect("ceil(chunk_len / segment_size) is at most segments_per_chunk"))
    }

    /// Number of data bytes in segment `j` of chunk `c` (spec §2 `segment_len`).
    ///
    /// `0` if `seg_start(c, j) ≥ n`, otherwise `min(segment_size, n − seg_start)`.
    /// A short segment exists only when `n` is not a multiple of `segment_size`.
    /// This is the exact length a segment hashes at; no padding is hashed (spec §3).
    ///
    /// Returns an error unless `c < chunk_count(n)` and `j < segments_per_chunk`.
    /// Returns 0 when the segment starts at or past `n` (spec §2). The subtraction
    /// runs only when the start is strictly below `n`.
    ///
    /// `n` is `data_size`. `c` is `chunk_index`. `j` is `segment_index`.
    pub fn segment_len(
        &self,
        data_size: u64,
        chunk_index: u32,
        segment_index: u32,
    ) -> Result<u64, SizeError> {
        let chunk_count = self.chunk_count(data_size)?;
        if chunk_index >= chunk_count {
            return Err(SizeError::ChunkIndexOutOfRange {
                chunk_index,
                chunk_count,
            });
        }
        let segments_per_chunk = self.segments_per_chunk();
        if segment_index >= segments_per_chunk {
            return Err(SizeError::SegmentIndexOutOfRange {
                segment_index,
                segments_per_chunk,
            });
        }
        let segment_size = self.segment_size();
        // `c < C <= MAX_CHUNK_COUNT` and `j < segments_per_chunk`. Both
        // products, and their sum, are at most `MAX_CHUNK_COUNT * chunk_size`,
        // which `Geometry::new` proved fits `u64`.
        let chunk_start = (chunk_index as u64)
            .checked_mul(self.chunk_size)
            .expect("chunk_index < chunk_count, and MAX_CHUNK_COUNT * chunk_size fits u64");
        let segment_offset = (segment_index as u64)
            .checked_mul(segment_size)
            .expect("segment_index < segments_per_chunk, so the offset is below chunk_size");
        let start = chunk_start
            .checked_add(segment_offset)
            .expect("chunk start plus segment offset is at most MAX_CHUNK_COUNT * chunk_size");
        if start >= data_size {
            return Ok(0);
        }
        // `start < data_size`, so this stays at or above zero.
        let remain = data_size
            .checked_sub(start)
            .expect("segment start is below data_size");
        Ok(if remain < segment_size {
            remain
        } else {
            segment_size
        })
    }
}
