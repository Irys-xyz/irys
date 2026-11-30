//! Packs several 256 KiB entropy chunks per call, with the SHA-256 path that is fastest on this
//! CPU.
//!
//! Every chunk is one serial hash chain (`capacity_single::compute_entropy_chunk`), so a single
//! chain is bound by the latency of one SHA-256 compression. These implementations run several
//! independent chunks together on one thread:
//!
//! - `sha-ni-xN`: x86 SHA extensions, N chains interleaved so their rounds overlap in the core;
//! - `avx512-x16` / `avx512-x32`: software SHA-256 with one chunk per u32 lane of a 512-bit
//!   vector (one or two groups of 16), for CPUs whose vector units out-run their SHA unit;
//! - `avx2-x8` / `avx2-x16`: the same on 256-bit vectors, for CPUs without SHA-NI or AVX-512;
//! - `portable`: one chunk at a time through `sha2` (which itself uses SHA-NI or the ARMv8 SHA
//!   instructions when present). Always available.
//!
//! Which one wins depends on the machine, not only on the instructions it has, so
//! [`tune::select`] times the available ones on the packing threads and picks the fastest.
//!
//! Every implementation produces output byte-identical to `compute_entropy_chunk`; the tests
//! check each one against the known-answer vectors and against `compute_entropy_chunk`.

use crate::capacity_single;
use irys_types::{CpuPackingImplConfig, IrysAddress};

mod avx2;
mod avx512;
mod sha_ni;
pub mod tune;

/// Bytes per segment (one SHA-256 digest).
pub const SEGMENT_SIZE: usize = 32;
/// Segments per chunk, which is also the Phase 1 hash count.
pub const SEGMENTS: usize = 8192;
/// The chunk size these implementations pack. Other chunk sizes (test configs) use
/// `capacity_single::compute_entropy_chunk`.
pub const CHUNK_SIZE: usize = SEGMENTS * SEGMENT_SIZE;

/// Inputs identifying one entropy chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChunkId {
    pub mining_address: [u8; 20],
    pub partition_hash: [u8; 32],
    pub chain_id: u64,
    pub partition_offset: u64,
}

impl ChunkId {
    pub fn new(
        mining_address: IrysAddress,
        partition_hash: [u8; 32],
        chain_id: u64,
        partition_offset: u64,
    ) -> Self {
        Self {
            mining_address: mining_address.0.into(),
            partition_hash,
            chain_id,
            partition_offset,
        }
    }

    /// The 68-byte seed message `address || partition_hash || chain_id LE || offset LE`, padded
    /// to two SHA-256 blocks.
    fn padded_seed_message(&self) -> [u8; 128] {
        let mut bytes = [0_u8; 128];
        bytes[..20].copy_from_slice(&self.mining_address);
        bytes[20..52].copy_from_slice(&self.partition_hash);
        bytes[52..60].copy_from_slice(&self.chain_id.to_le_bytes());
        bytes[60..68].copy_from_slice(&self.partition_offset.to_le_bytes());
        bytes[68] = 0x80;
        bytes[120..128].copy_from_slice(&(68_u64 * 8).to_be_bytes());
        bytes
    }
}

/// A CPU entropy packing implementation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CpuPackingImpl {
    Portable,
    ShaNiX1,
    ShaNiX2,
    ShaNiX4,
    ShaNiX8,
    Avx512X16,
    Avx512X32,
    Avx2X8,
    Avx2X16,
}

impl CpuPackingImpl {
    pub const ALL: [Self; 9] = [
        Self::Portable,
        Self::ShaNiX1,
        Self::ShaNiX2,
        Self::ShaNiX4,
        Self::ShaNiX8,
        Self::Avx512X16,
        Self::Avx512X32,
        Self::Avx2X8,
        Self::Avx2X16,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Portable => "portable",
            Self::ShaNiX1 => "sha-ni-x1",
            Self::ShaNiX2 => "sha-ni-x2",
            Self::ShaNiX4 => "sha-ni-x4",
            Self::ShaNiX8 => "sha-ni-x8",
            Self::Avx512X16 => "avx512-x16",
            Self::Avx512X32 => "avx512-x32",
            Self::Avx2X8 => "avx2-x8",
            Self::Avx2X16 => "avx2-x16",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.name() == name)
    }

    /// The implementation the config pins, or `None` for `auto`.
    pub fn from_config(config: CpuPackingImplConfig) -> Option<Self> {
        Some(match config {
            CpuPackingImplConfig::Auto => return None,
            CpuPackingImplConfig::Portable => Self::Portable,
            CpuPackingImplConfig::ShaNiX1 => Self::ShaNiX1,
            CpuPackingImplConfig::ShaNiX2 => Self::ShaNiX2,
            CpuPackingImplConfig::ShaNiX4 => Self::ShaNiX4,
            CpuPackingImplConfig::ShaNiX8 => Self::ShaNiX8,
            CpuPackingImplConfig::Avx512X16 => Self::Avx512X16,
            CpuPackingImplConfig::Avx512X32 => Self::Avx512X32,
            CpuPackingImplConfig::Avx2X8 => Self::Avx2X8,
            CpuPackingImplConfig::Avx2X16 => Self::Avx2X16,
        })
    }

    /// Chunks per call.
    pub fn batch(self) -> usize {
        match self {
            Self::Portable | Self::ShaNiX1 => 1,
            Self::ShaNiX2 => 2,
            Self::ShaNiX4 => 4,
            Self::ShaNiX8 => 8,
            Self::Avx512X16 => avx512::LANES,
            Self::Avx512X32 => 2 * avx512::LANES,
            Self::Avx2X8 => avx2::LANES,
            Self::Avx2X16 => 2 * avx2::LANES,
        }
    }

    /// Whether this CPU can run the implementation (runtime detection).
    pub fn available(self) -> bool {
        match self {
            Self::Portable => true,
            Self::ShaNiX1 | Self::ShaNiX2 | Self::ShaNiX4 | Self::ShaNiX8 => sha_ni::available(),
            Self::Avx512X16 | Self::Avx512X32 => avx512::available(),
            Self::Avx2X8 | Self::Avx2X16 => avx2::available(),
        }
    }

    /// The fastest single-chunk implementation on this CPU, for batches that do not fill a
    /// multi-chunk implementation.
    pub fn single() -> Self {
        if Self::ShaNiX1.available() {
            Self::ShaNiX1
        } else {
            Self::Portable
        }
    }

    /// Computes the entropy chunk `out[k]` for `ids[k]`. Both must hold exactly `self.batch()`
    /// entries; each `out[k]` is resized to [`CHUNK_SIZE`]. Runs the portable implementation
    /// when this CPU lacks the instructions.
    pub fn compute(
        self,
        ids: &[ChunkId],
        iterations: u32,
        out: &mut [Vec<u8>],
        scratch: &mut Scratch,
    ) {
        assert_eq!(
            ids.len(),
            self.batch(),
            "{} packs {} chunks",
            self.name(),
            self.batch()
        );
        assert_eq!(out.len(), ids.len(), "one output buffer per chunk");
        for buf in out.iter_mut() {
            buf.resize(CHUNK_SIZE, 0);
        }
        if !self.available() {
            return Self::Portable.compute_each(ids, iterations, out);
        }
        match self {
            Self::Portable => Self::Portable.compute_each(ids, iterations, out),
            Self::ShaNiX1 => sha_ni::entropy_multi::<1>(ids, iterations, out),
            Self::ShaNiX2 => sha_ni::entropy_multi::<2>(ids, iterations, out),
            Self::ShaNiX4 => sha_ni::entropy_multi::<4>(ids, iterations, out),
            Self::ShaNiX8 => sha_ni::entropy_multi::<8>(ids, iterations, out),
            Self::Avx512X16 => {
                avx512::entropy_lanes::<1>(ids, iterations, out, &mut scratch.avx512)
            }
            Self::Avx512X32 => {
                avx512::entropy_lanes::<2>(ids, iterations, out, &mut scratch.avx512)
            }
            Self::Avx2X8 => avx2::entropy_lanes::<1>(ids, iterations, out, &mut scratch.avx2),
            Self::Avx2X16 => avx2::entropy_lanes::<2>(ids, iterations, out, &mut scratch.avx2),
        }
    }

    /// Computes any number of chunks: whole batches with `self`, the rest with [`Self::single`].
    pub fn compute_any(
        self,
        ids: &[ChunkId],
        iterations: u32,
        out: &mut [Vec<u8>],
        scratch: &mut Scratch,
    ) {
        assert_eq!(out.len(), ids.len(), "one output buffer per chunk");
        let n = self.batch();
        let whole = ids.len() / n * n;
        for (ids, out) in ids[..whole].chunks(n).zip(out[..whole].chunks_mut(n)) {
            self.compute(ids, iterations, out, scratch);
        }
        let single = Self::single();
        for (id, out) in ids[whole..].iter().zip(out[whole..].chunks_mut(1)) {
            single.compute(core::slice::from_ref(id), iterations, out, scratch);
        }
    }

    /// [`Self::compute_any`] with scratch memory kept per thread, for long-lived worker threads.
    pub fn pack(self, ids: &[ChunkId], iterations: u32, out: &mut [Vec<u8>]) {
        thread_local! {
            static SCRATCH: std::cell::RefCell<Scratch> = std::cell::RefCell::new(Scratch::default());
        }
        SCRATCH.with_borrow_mut(|scratch| self.compute_any(ids, iterations, out, scratch));
    }

    /// The implementation to use without timing: the first this CPU supports of AVX-512 x16,
    /// SHA-NI x4, AVX2 x8 and portable, the usual ranking at high iteration counts.
    pub fn untuned_default() -> Self {
        [Self::Avx512X16, Self::ShaNiX4, Self::Avx2X8]
            .into_iter()
            .find(|k| k.available())
            .unwrap_or(Self::Portable)
    }

    fn compute_each(self, ids: &[ChunkId], iterations: u32, out: &mut [Vec<u8>]) {
        for (id, buf) in ids.iter().zip(out.iter_mut()) {
            capacity_single::compute_entropy_chunk_portable(
                IrysAddress::from(id.mining_address),
                id.partition_offset as std::ffi::c_ulong,
                id.partition_hash,
                iterations,
                CHUNK_SIZE,
                buf,
                id.chain_id,
            );
        }
    }
}

impl std::fmt::Display for CpuPackingImpl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// Per-thread working memory, reused across calls: 4 MiB per group of 16 chunks for AVX-512 and
/// 2 MiB per group of 8 for AVX2, allocated on first use.
#[derive(Default)]
pub struct Scratch {
    avx512: avx512::Scratch,
    avx2: avx2::Scratch,
}

/// SHA-256 round constants.
#[cfg(target_arch = "x86_64")]
pub(crate) const K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 initial hash value.
#[cfg(target_arch = "x86_64")]
pub(crate) const IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

#[cfg(target_arch = "x86_64")]
#[repr(align(16))]
pub(crate) struct Aligned64(pub(crate) [u32; 64]);

/// The second block of a 64-byte message is pure padding (0x80, zeros, bit length 512), so its
/// whole message schedule plus K is a compile-time constant and costs no schedule work.
#[cfg(target_arch = "x86_64")]
pub(crate) static PAD64_WK: Aligned64 = Aligned64(padding_block_wk(512));

#[cfg(target_arch = "x86_64")]
const fn padding_block_wk(len_bits: u32) -> [u32; 64] {
    let mut w = [0_u32; 64];
    w[0] = 0x8000_0000;
    w[15] = len_bits;
    let mut t = 16;
    while t < 64 {
        let s0 = w[t - 15].rotate_right(7) ^ w[t - 15].rotate_right(18) ^ (w[t - 15] >> 3);
        let s1 = w[t - 2].rotate_right(17) ^ w[t - 2].rotate_right(19) ^ (w[t - 2] >> 10);
        w[t] = w[t - 16]
            .wrapping_add(s0)
            .wrapping_add(w[t - 7])
            .wrapping_add(s1);
        t += 1;
    }
    let mut t = 0;
    while t < 64 {
        w[t] = w[t].wrapping_add(K[t]);
        t += 1;
    }
    w
}

#[cfg(test)]
mod tests;
