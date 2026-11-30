use crate::entropy_batch::{self, ChunkId, CpuPackingImpl, Scratch};
use irys_types::IrysAddress;
use sha2::{
    Digest as _, Sha256, compress256,
    digest::generic_array::{GenericArray, typenum::U64},
};

pub const SHA_HASH_SIZE: usize = 32;

/// SHA-256 initial hash value.
const SHA256_IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

type Block = GenericArray<u8, U64>;

/// One SHA-256 block with the padding for a 32-byte message in bytes 32..64: `0x80`, zeros,
/// then the 256-bit message length. The caller writes the message into bytes 0..32.
fn block_for_32_byte_message() -> Block {
    let mut block = Block::default();
    block[32] = 0x80;
    block[62] = 0x01;
    block
}

/// The second block of a 64-byte message: `0x80`, zeros, then the 512-bit message length.
fn padding_block_for_64_byte_message() -> Block {
    let mut block = Block::default();
    block[0] = 0x80;
    block[62] = 0x02;
    block
}

/// Runs `blocks` through the compression function from the IV and writes the digest to `out`.
/// Both message shapes packing uses (32 and 64 bytes) are a fixed number of whole blocks, so
/// this skips the streaming hasher's buffering. `compress256` picks SHA-NI (x86_64) or the
/// ARMv8 SHA instructions (aarch64, `asm` feature) at runtime when the CPU has them.
#[inline(always)]
fn sha256_blocks(blocks: &[Block], out: &mut [u8]) {
    let mut state = SHA256_IV;
    compress256(&mut state, blocks);
    for (word, bytes) in state.iter().zip(out.chunks_exact_mut(4)) {
        bytes.copy_from_slice(&word.to_be_bytes());
    }
}

#[inline]
pub fn compute_seed_hash(
    address: IrysAddress,
    partition_offset: std::ffi::c_ulong,
    hash: [u8; SHA_HASH_SIZE],
    irys_chain_id: u64,
) -> [u8; SHA_HASH_SIZE] {
    let mut hasher = Sha256::new();
    let address_buffer: [u8; 20] = address.0.into();
    hasher.update(address_buffer);
    hasher.update(hash);
    hasher.update(irys_chain_id.to_le_bytes());
    hasher.update(partition_offset.to_le_bytes());
    hasher.finalize().into()
}

/// Performs the entropy packing for the specified chunk offset, partition, and mining address
/// defaults to `[CONFIG.packing_sha_1_5_S]`, returns entropy chunk in `out_entropy_chunk` parameter.
/// Precondition: `out_entropy_chunk` should have at least `chunk_size` capacity
///
/// Computes one chunk with the lowest latency this CPU allows, for callers that need a specific
/// chunk now (block validation, unpacking, data sync): the single-chain SHA-NI path for the
/// consensus chunk size when the CPU has SHA-NI, else [`compute_entropy_chunk_portable`]. Bulk
/// packing, which wants throughput, uses `entropy_batch` with a tuned multi-chunk
/// implementation instead.
#[inline]
pub fn compute_entropy_chunk(
    mining_address: IrysAddress,
    partition_chunk_offset: std::ffi::c_ulong,
    partition_hash: [u8; SHA_HASH_SIZE],
    iterations: u32,
    chunk_size: usize,
    out_entropy_chunk: &mut Vec<u8>,
    irys_chain_id: u64,
) {
    let single = CpuPackingImpl::ShaNiX1;
    if chunk_size == entropy_batch::CHUNK_SIZE && single.available() {
        #[cfg_attr(
            not(windows),
            expect(clippy::useless_conversion, reason = "c_ulong is u32 on Windows")
        )]
        let offset = u64::from(partition_chunk_offset);
        let id = ChunkId::new(mining_address, partition_hash, irys_chain_id, offset);
        single.compute(
            core::slice::from_ref(&id),
            iterations,
            core::slice::from_mut(out_entropy_chunk),
            &mut Scratch::default(),
        );
        return;
    }
    compute_entropy_chunk_portable(
        mining_address,
        partition_chunk_offset,
        partition_hash,
        iterations,
        chunk_size,
        out_entropy_chunk,
        irys_chain_id,
    );
}

/// [`compute_entropy_chunk`] through `sha2` for any chunk size and CPU. `sha2` itself uses
/// SHA-NI or the ARMv8 SHA instructions when present; the specialised paths are faster because
/// they skip its per-hash byte-order and call overhead. Also the oracle the specialised paths
/// are tested against.
pub fn compute_entropy_chunk_portable(
    mining_address: IrysAddress,
    partition_chunk_offset: std::ffi::c_ulong,
    partition_hash: [u8; SHA_HASH_SIZE],
    iterations: u32,
    chunk_size: usize,
    out_entropy_chunk: &mut Vec<u8>,
    irys_chain_id: u64,
) {
    let seed = compute_seed_hash(
        mining_address,
        partition_chunk_offset,
        partition_hash,
        irys_chain_id,
    );
    let segments = chunk_size / SHA_HASH_SIZE;
    out_entropy_chunk.clear();
    out_entropy_chunk.resize(segments * SHA_HASH_SIZE, 0);
    let out = out_entropy_chunk.as_mut_slice();

    // Phase 1: sequential hashing, segment[i] = SHA256(segment[i - 1]), segment[-1] = seed
    let mut block = block_for_32_byte_message();
    block[..SHA_HASH_SIZE].copy_from_slice(&seed);
    for segment in out.chunks_exact_mut(SHA_HASH_SIZE) {
        sha256_blocks(core::slice::from_ref(&block), segment);
        block[..SHA_HASH_SIZE].copy_from_slice(segment);
    }

    // Phase 2: 2D hash packing, segment[i] = SHA256(previous segment || segment[i]), wrapping
    // around the chunk
    let mut hash_count = segments;
    debug_assert_ne!(
        hash_count, 0,
        "0 2D packing iterations - is your chunk_size < 32?"
    );
    if !chunk_size.is_multiple_of(SHA_HASH_SIZE) {
        // The wrap-around read starts at `chunk_size - 32` and runs to the end of the shorter
        // buffer, so that hash's message is under 64 bytes. Only test configs use such chunk
        // sizes; hash them with the streaming hasher exactly as before.
        phase2_unaligned(out, chunk_size, hash_count, iterations);
        return;
    }
    let mut blocks = [Block::default(), padding_block_for_64_byte_message()];
    while hash_count < iterations as usize {
        let i = (hash_count % segments) * SHA_HASH_SIZE;
        let previous = if i == 0 {
            chunk_size - SHA_HASH_SIZE
        } else {
            i - SHA_HASH_SIZE
        };
        blocks[0][..SHA_HASH_SIZE].copy_from_slice(&out[previous..previous + SHA_HASH_SIZE]);
        blocks[0][SHA_HASH_SIZE..].copy_from_slice(&out[i..i + SHA_HASH_SIZE]);
        sha256_blocks(&blocks, &mut out[i..i + SHA_HASH_SIZE]);

        hash_count += 1
    }
}

/// Phase 2 for a `chunk_size` that is not a multiple of 32: `out` holds the whole segments
/// only, and the wrap-around hash reads `out[chunk_size - 32..]`, which is shorter than 32 bytes.
fn phase2_unaligned(out: &mut [u8], chunk_size: usize, mut hash_count: usize, iterations: u32) {
    let segments = out.len() / SHA_HASH_SIZE;
    while hash_count < iterations as usize {
        let i = (hash_count % segments) * SHA_HASH_SIZE;
        let mut hasher = Sha256::new();
        if i == 0 {
            hasher.update(&out[chunk_size - SHA_HASH_SIZE..]);
        } else {
            hasher.update(&out[i - SHA_HASH_SIZE..i]);
        }
        hasher.update(&out[i..i + SHA_HASH_SIZE]);
        out[i..i + SHA_HASH_SIZE].copy_from_slice(&hasher.finalize());
        hash_count += 1
    }
}

#[cfg(test)]
mod tests {
    use crate::capacity_single::{self, SHA_HASH_SIZE, compute_entropy_chunk};
    use irys_types::IrysAddress;
    use rstest::rstest;
    use sha2::{Digest as _, Sha256};

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn kat_address() -> IrysAddress {
        IrysAddress::from(core::array::from_fn::<u8, 20, _>(|i| i as u8 + 1))
    }

    fn kat_partition_hash() -> [u8; SHA_HASH_SIZE] {
        core::array::from_fn(|i| 0xa0_u8.wrapping_add(i as u8))
    }

    /// Generated from the former C/OpenSSL implementation (`capacity_single.c`).
    #[rstest]
    #[case(
        7,
        1270,
        "ad22aecb73ebbd54909d5c6c26ee12b07f56b275fd404baddefd1314a5bb00c7"
    )]
    #[case(
        u64::MAX - 3,
        0,
        "1cdfb21cc4e217a11c0220e6f59d6125d2e8244b9663ef0e13c7e7d1a1677074"
    )]
    fn seed_hash_known_answers(#[case] offset: u64, #[case] chain_id: u64, #[case] expected: &str) {
        let seed = capacity_single::compute_seed_hash(
            kat_address(),
            offset as std::ffi::c_ulong,
            kat_partition_hash(),
            chain_id,
        );
        assert_eq!(hex(&seed), expected);
    }

    /// SHA-256 of the 256 KiB entropy chunk, generated from the former C/OpenSSL implementation
    /// (`capacity_single.c`). The iteration counts cover Phase 1 only, the first Phase 2 hash,
    /// the end of the first Phase 2 pass, both sides of the switch from reading the Phase 1
    /// chunk to reading the Phase 2 output, and several wraps of the chunk.
    #[rstest]
    #[case(
        7,
        1270,
        0,
        "cea4923bce85a76f712d2cd7d04050d50c7add865a056b3555cc6ee6f88e4f6e"
    )]
    #[case(
        7,
        1270,
        8192,
        "cea4923bce85a76f712d2cd7d04050d50c7add865a056b3555cc6ee6f88e4f6e"
    )]
    #[case(
        7,
        1270,
        8193,
        "868dbd78eee4d3361304e88d4d7d7ae853ee5c01f86285e09c7990f5922ae247"
    )]
    #[case(
        7,
        1270,
        16384,
        "33bc053d843dc85426b1eecf57f82727aa068daf1abf104dbc72e0ec3b3080cd"
    )]
    #[case(
        7,
        1270,
        16385,
        "f4b43972376cf72cbfec50c68b996ad3c2c9ec1b016917a72f638aa93c4b0728"
    )]
    #[case(
        7,
        1270,
        24577,
        "290230042c84619dcd8c9212033e3be0d6ae48ca9a19159e0c6f9361a1dd7518"
    )]
    #[case(
        7,
        1270,
        100_000,
        "d85987446fde6858f0a264f1c4dd5302a4c681a39163d7ac772a419db3d32db4"
    )]
    #[case(u64::MAX - 3, 0, 0, "9106cd152bd77acf13f490490d20a586c8b18b0457ef6f90df9d4b2070a2f6df")]
    #[case(u64::MAX - 3, 0, 8192, "9106cd152bd77acf13f490490d20a586c8b18b0457ef6f90df9d4b2070a2f6df")]
    #[case(u64::MAX - 3, 0, 8193, "259346e195dd113609d9c7c0e4d3c6bd84fe9f3c05a9dd2dcdd3c278c9b892ce")]
    #[case(u64::MAX - 3, 0, 16384, "44cd6b1625f3cc5f2b58022cd8c1a7d21d2b060fa04cf3ef7e0d2745173f540b")]
    #[case(u64::MAX - 3, 0, 16385, "d54477a1dcf072f86a6aa874d130d13acf20f7852c2d7353d171588109eeda8a")]
    #[case(u64::MAX - 3, 0, 24577, "66a987c6a65dc09cea55a89d8dd2469b973087dd9d5948595f8a81207302e397")]
    #[case(u64::MAX - 3, 0, 100_000, "61b89cebd301ed423974f19751ef7ccf2930fe46c744632c42b161c32044dc62")]
    fn entropy_chunk_known_answers(
        #[case] offset: u64,
        #[case] chain_id: u64,
        #[case] iterations: u32,
        #[case] expected: &str,
    ) {
        let chunk_size = 256 * 1024;
        // The dispatched path (SHA-NI x1 where available) and the portable one.
        for compute in [
            compute_entropy_chunk,
            capacity_single::compute_entropy_chunk_portable,
        ] {
            let mut chunk = Vec::with_capacity(chunk_size);
            compute(
                kat_address(),
                offset as std::ffi::c_ulong,
                kat_partition_hash(),
                iterations,
                chunk_size,
                &mut chunk,
                chain_id,
            );
            assert_eq!(chunk.len(), chunk_size);
            assert_eq!(hex(&Sha256::digest(&chunk)), expected);
        }
    }

    /// Chunk sizes that are not a multiple of 32 (test configs only) keep the original output:
    /// whole segments only, and a wrap-around hash over a message shorter than 64 bytes.
    /// Generated with a Python model of the original algorithm, which also reproduces the
    /// 256 KiB known answers above.
    #[rstest]
    #[case(
        48,
        1000,
        "bdafd6cc9cf42c12d1e7f04c1e4c7856a8ad6d6bcbbe74cebcd299db5f593d9c"
    )]
    #[case(
        80,
        1001,
        "a0a4d99399520e38b50bd1dc557c056f1fd49c6094cd395db20b3bf3a3a92d2ee423529a89db08d223e4ffa213b9f1b659e342c1f6554aaf8cf2493f70ff5f99"
    )]
    fn unaligned_chunk_size_known_answers(
        #[case] chunk_size: usize,
        #[case] iterations: u32,
        #[case] expected: &str,
    ) {
        let mut chunk = Vec::new();
        compute_entropy_chunk(
            kat_address(),
            7,
            kat_partition_hash(),
            iterations,
            chunk_size,
            &mut chunk,
            1270,
        );
        assert_eq!(hex(&chunk), expected);
    }

    /// The block-level hashing matches the streaming hasher, segment by segment, for a small
    /// chunk whose Phase 2 wraps many times.
    #[test]
    fn entropy_chunk_matches_streaming_hasher() {
        let chunk_size = 4 * SHA_HASH_SIZE;
        let iterations = 1_000;
        let mut chunk = Vec::new();
        compute_entropy_chunk(
            kat_address(),
            9,
            kat_partition_hash(),
            iterations,
            chunk_size,
            &mut chunk,
            1270,
        );

        let mut expected = Vec::with_capacity(chunk_size);
        let mut previous =
            capacity_single::compute_seed_hash(kat_address(), 9, kat_partition_hash(), 1270);
        for _ in 0..chunk_size / SHA_HASH_SIZE {
            previous = Sha256::digest(previous).into();
            expected.extend_from_slice(&previous);
        }
        for hash_count in chunk_size / SHA_HASH_SIZE..iterations as usize {
            let i = (hash_count % (chunk_size / SHA_HASH_SIZE)) * SHA_HASH_SIZE;
            let p = if i == 0 {
                chunk_size - SHA_HASH_SIZE
            } else {
                i - SHA_HASH_SIZE
            };
            let mut hasher = Sha256::new();
            hasher.update(&expected[p..p + SHA_HASH_SIZE]);
            hasher.update(&expected[i..i + SHA_HASH_SIZE]);
            expected[i..i + SHA_HASH_SIZE].copy_from_slice(&hasher.finalize());
        }
        assert_eq!(chunk, expected);
    }

    mod seed_hash_props {
        use crate::capacity_single;
        use irys_types::IrysAddress;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn deterministic(
                addr_bytes in any::<[u8; 20]>(),
                partition_offset in any::<std::ffi::c_ulong>(),
                hash_bytes in any::<[u8; 32]>(),
                chain_id in any::<u64>(),
            ) {
                let addr = IrysAddress::from(addr_bytes);
                let result1 = capacity_single::compute_seed_hash(addr, partition_offset, hash_bytes, chain_id);
                let result2 = capacity_single::compute_seed_hash(addr, partition_offset, hash_bytes, chain_id);
                prop_assert_eq!(result1, result2);
            }

            #[test]
            fn differs_with_different_offset(
                addr_bytes in any::<[u8; 20]>(),
                offset_a in any::<std::ffi::c_ulong>(),
                offset_b in any::<std::ffi::c_ulong>(),
                hash_bytes in any::<[u8; 32]>(),
                chain_id in any::<u64>(),
            ) {
                prop_assume!(offset_a != offset_b);
                let addr = IrysAddress::from(addr_bytes);
                let result_a = capacity_single::compute_seed_hash(addr, offset_a, hash_bytes, chain_id);
                let result_b = capacity_single::compute_seed_hash(addr, offset_b, hash_bytes, chain_id);
                prop_assert_ne!(result_a, result_b);
            }
        }
    }
}
