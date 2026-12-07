//! Entropy chunk layout. Mirrors `c_src/types.h`, which the CUDA kernel is compiled against.

/// SHA-256 hashes (segments) per entropy chunk, which is also the Phase 1 hash count.
pub const HASH_ITERATIONS_PER_BLOCK: u32 = 8192;
/// Bytes per segment (one SHA-256 digest).
pub const PACKING_HASH_SIZE: u32 = 32;
/// Entropy chunk size in bytes.
pub const DATA_CHUNK_SIZE: u32 = HASH_ITERATIONS_PER_BLOCK * PACKING_HASH_SIZE;
