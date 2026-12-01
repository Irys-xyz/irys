use std::ops::BitXor as _;

pub use irys_c::{capacity, capacity_single};

use irys_types::{
    Base64, ChunkBytes, IrysAddress, PackedChunk, UnpackedChunk, partition::PartitionHash,
    partition_packing::PartitionPacking,
};

pub use crate::cuda_config::CUDAConfig;
pub mod cuda_config;
#[cfg(feature = "nvidia")]
pub mod cuda_packer;
#[cfg(feature = "nvidia")]
pub use crate::cuda_packer::{CudaPacker, CudaPackerPool};
#[cfg(feature = "nvidia")]
pub use irys_c::capacity_cuda;

use serde::{Deserialize, Serialize};

/// Unpacks a PackedChunk into an UnpackedChunk by recomputing the entropy
/// named by `packed_chunk.packing`, unpacking and trimming the data, and
/// passing through metadata (size, tx_offset, etc).
///
/// Fails when the packed body is longer than the entropy buffer. The XOR indexes
/// that buffer by the body length, so a longer body must not be read.
pub fn unpack(
    packed_chunk: &PackedChunk,
    chunk_size: usize,
    irys_chain_id: u64,
) -> eyre::Result<UnpackedChunk> {
    let mut entropy: Vec<u8> = Vec::with_capacity(chunk_size);
    compute_entropy(
        packed_chunk.packing,
        packed_chunk.packing_address,
        u64::from(*packed_chunk.partition_offset),
        packed_chunk.partition_hash,
        chunk_size,
        &mut entropy,
        irys_chain_id,
    );

    let unpacked_data = unpack_with_entropy(packed_chunk, entropy, chunk_size)?;

    Ok(UnpackedChunk {
        data_root: packed_chunk.data_root,
        data_size: packed_chunk.data_size,
        data_path: packed_chunk.data_path.clone(),
        bytes: Base64(unpacked_data),
        tx_offset: packed_chunk.tx_offset,
    })
}

/// Writes the entropy for `packing` into `out_entropy_chunk`.
/// The format selects the algorithm.
pub fn compute_entropy(
    packing: PartitionPacking,
    mining_address: IrysAddress,
    partition_offset: u64,
    partition_hash: PartitionHash,
    chunk_size: usize,
    out_entropy_chunk: &mut Vec<u8>,
    chain_id: u64,
) {
    // The format selects the algorithm. A new format must add its own arm.
    match packing {
        PartitionPacking::Sha256Matrix { iterations } => {
            capacity_single::compute_entropy_chunk(
                mining_address,
                partition_offset,
                partition_hash.0,
                iterations,
                chunk_size,
                out_entropy_chunk,
                chain_id,
            );
        }
    }
}

/// Unpacks a PackedChunk using the supplied entropy, returning *just the unpacked data*.
///
/// Fails when the packed body is longer than `entropy`.
#[inline]
pub fn unpack_with_entropy(
    packed_chunk: &PackedChunk,
    entropy: Vec<u8>,
    chunk_size: usize,
) -> eyre::Result<Vec<u8>> {
    debug_assert_eq!(
        entropy.len(),
        chunk_size,
        "entropy needs to be exactly chunk_size"
    );
    let chunk_size_u64: u64 = chunk_size.try_into().unwrap();
    let mut unpacked_data = packing_xor_vec_u8(entropy, &(packed_chunk.bytes.0))?;

    let data_size = packed_chunk.data_size;
    let num_chunks_in_tx = data_size.div_ceil(chunk_size_u64);
    if num_chunks_in_tx == 0 {
        // nothing to trim and avoid underflow when data_size == 0
        return Ok(unpacked_data);
    }
    // trim if this is the last chunk & if data_size isn't aligned to chunk_size
    if u64::from(*packed_chunk.tx_offset) == num_chunks_in_tx - 1 {
        let trailing_bytes = data_size % chunk_size_u64;
        // 0 means this last chunk is a full chunk
        if trailing_bytes != 0 {
            unpacked_data.truncate(trailing_bytes.try_into().unwrap());
        }
    };
    Ok(unpacked_data)
}

/// Performs the entropy packing for the specified chunk offset, partition, and mining address
/// returns the computed entropy chunk by overwriting the out_entropy_chunk parameter.
/// Precondition: `out_entropy_chunk` should have at least DATA_CONFIG.chunk_size = 256KB (defined in capacity.h file) capacity (asserted)
/// Panics if the C implementation reports an error
/// Uses C 2D Packing implementation
pub fn capacity_pack_range_c(
    mining_address: IrysAddress,
    chunk_offset: std::ffi::c_ulong,
    partition_hash: PartitionHash,
    out_entropy_chunk: &mut Vec<u8>,
    entropy_packing_iterations: u32,
    irys_chain_id: u64,
) {
    let mining_addr_len = mining_address.len(); // note: might not line up with capacity? that should be fine...
    let partition_hash_len = partition_hash.0.len();
    let mining_addr = mining_address.as_ptr() as *const std::os::raw::c_uchar;
    let partition_hash = partition_hash.as_ptr() as *const std::os::raw::c_uchar;
    let entropy_chunk_ptr = out_entropy_chunk.as_mut_ptr();

    let iterations: u32 = entropy_packing_iterations;

    let chunk_size = irys_types::ConsensusConfig::CHUNK_SIZE as usize;
    assert!(
        out_entropy_chunk.capacity() >= chunk_size,
        "entropy buffer capacity must be at least CHUNK_SIZE ({}), got {}",
        chunk_size,
        out_entropy_chunk.capacity()
    );

    unsafe {
        let result = capacity::compute_entropy_chunk(
            mining_addr,
            mining_addr_len,
            chunk_offset,
            irys_chain_id,
            partition_hash,
            partition_hash_len,
            entropy_chunk_ptr,
            iterations,
        );
        assert_eq!(
            result,
            capacity::entropy_chunk_errors_NO_ERROR,
            "C entropy chunk computation failed"
        );
        // we need to move the `len` ptr so rust picks up on the data the C fn wrote to the vec
        out_entropy_chunk.set_len(chunk_size);
    }
}

#[cfg(feature = "nvidia")]
/// 2D Packing CUDA C implementation
pub fn capacity_pack_range_cuda_c(
    num_chunks: u32,
    mining_address: IrysAddress,
    chunk_offset: std::ffi::c_ulong,
    partition_hash: PartitionHash,
    entropy_packing_iterations: u32,
    irys_chain_id: u64,
    config: CUDAConfig,
    entropy: &mut Vec<u8>,
) -> eyre::Result<()> {
    let chunk_size = irys_types::ConsensusConfig::CHUNK_SIZE as usize;
    // Sanity check: the whole batch is returned in `entropy`
    let expected_entropy_capacity = (num_chunks as usize) * chunk_size;
    assert!(
        entropy.capacity() == expected_entropy_capacity,
        "CUDA entropy buffer capacity must equal num_chunks * CHUNK_SIZE ({}), got {}",
        expected_entropy_capacity,
        entropy.capacity()
    );
    entropy.clear();

    // One-off packer: long-running callers keep a `CudaPacker` instead and consume slabs as they
    // arrive, rather than allocating per batch and holding the whole batch in host memory.
    let mut packer = cuda_packer::CudaPacker::new(0, num_chunks.max(1), &config)?;
    packer.pack(
        num_chunks,
        mining_address,
        chunk_offset,
        partition_hash,
        entropy_packing_iterations,
        irys_chain_id,
        |_first, slab| {
            entropy.extend_from_slice(slab);
            Ok(())
        },
    )
}

#[cfg(feature = "nvidia")]
/// 2D Packing CUDA C implementation
pub fn capacity_pack_range_with_data_cuda_c(
    data: &mut [u8],
    mining_address: IrysAddress,
    chunk_offset: std::ffi::c_ulong,
    partition_hash: PartitionHash,
    entropy_packing_iterations: u32,
    irys_chain_id: u64,
) -> eyre::Result<()> {
    use irys_types::ConsensusConfig;

    let num_chunks: u32 = data.len() as u32 / ConsensusConfig::CHUNK_SIZE as u32; // do not change it for CONFIG.chunk_size this is hardcoded in C implementation
    let mut entropy: Vec<u8> = Vec::with_capacity(data.len());
    capacity_pack_range_cuda_c(
        num_chunks,
        mining_address,
        chunk_offset,
        partition_hash,
        entropy_packing_iterations,
        irys_chain_id,
        CUDAConfig::from_device_default()?,
        &mut entropy,
    )?;

    // TODO: check if it is worth to move this to GPU ? implies big data transfer from host to device that now is not needed
    xor_vec_u8_arrays_in_place(data, &entropy);
    Ok(())
}

#[derive(Debug, Copy, Clone, PartialEq, Serialize, Deserialize)]
pub enum PackingType {
    CPU,
    CUDA,
    AMD,
}

#[cfg(not(feature = "nvidia"))]
pub const PACKING_TYPE: PackingType = PackingType::CPU;

#[cfg(feature = "nvidia")]
pub const PACKING_TYPE: PackingType = PackingType::CUDA;

/// 2D Packing Rust implementation
pub fn capacity_pack_range_with_data(
    data: &mut [ChunkBytes],
    mining_address: IrysAddress,
    chunk_offset: std::ffi::c_ulong,
    partition_hash: PartitionHash,
    chunk_size: usize,
    entropy_packing_iterations: u32,
    irys_chain_id: u64,
) {
    let iterations = entropy_packing_iterations;

    let mut entropy_chunk = Vec::<u8>::with_capacity(chunk_size);
    data.iter_mut().enumerate().for_each(|(pos, chunk)| {
        let pos = u64::try_from(pos).expect("chunk position exceeds u64");
        let offset = chunk_offset
            .checked_add(pos)
            .expect("chunk offset overflow");
        capacity_single::compute_entropy_chunk(
            mining_address,
            offset,
            partition_hash.0,
            iterations,
            chunk_size,
            &mut entropy_chunk,
            irys_chain_id,
        );
        xor_vec_u8_arrays_in_place(chunk, &entropy_chunk);
    })
}

/// 2D Packing C implementation
pub fn capacity_pack_range_with_data_c(
    data: &mut [ChunkBytes],
    mining_address: IrysAddress,
    chunk_offset: std::ffi::c_ulong,
    partition_hash: PartitionHash,
    entropy_packing_iterations: u32,
    irys_chain_id: u64,
    chunk_size: usize,
) {
    let mut entropy_chunk = Vec::<u8>::with_capacity(chunk_size);
    data.iter_mut().enumerate().for_each(|(pos, chunk)| {
        let pos = u64::try_from(pos).expect("chunk position exceeds u64");
        let offset = chunk_offset
            .checked_add(pos)
            .expect("chunk offset overflow");
        capacity_pack_range_c(
            mining_address,
            offset,
            partition_hash,
            &mut entropy_chunk,
            entropy_packing_iterations,
            irys_chain_id,
        );
        xor_vec_u8_arrays_in_place(chunk, &entropy_chunk);
    })
}

#[inline]
pub fn xor_vec_u8_arrays_in_place(a: &mut [u8], b: &[u8]) {
    for i in 0..a.len() {
        a[i] = a[i].bitxor(b[i]);
    }
}

/// Specialized variant, used when we pass in the entropy as argument a (which will always be chunk_size), and unpacked data in b (which can be smaller than chunk_size)
/// as xor is commutative, this allows us to avoid a clone of the chunk's data when writing, as oftentimes we have mutable access to the required entropy, but only a ref to the unpacked data.
/// note: this will always produce full chunk_size vecs, as expected by the storage module.
///
/// Fails when `data` is longer than `entropy`. The loop writes `entropy[i]` for every data byte.
#[inline]
pub fn packing_xor_vec_u8(mut entropy: Vec<u8>, data: &[u8]) -> eyre::Result<Vec<u8>> {
    if data.len() > entropy.len() {
        eyre::bail!(
            "data length {} exceeds entropy length {}",
            data.len(),
            entropy.len()
        );
    }
    for i in 0..data.len() {
        entropy[i] = entropy[i].bitxor(data[i]);
    }
    Ok(entropy)
}

/// Runs entropy packing, starting with the testnet config's step count, calibrating the iterations between runs to get to ~3.5s/chunk - returning the value once `runs` runs are complete
/// Note: please set `runs` to a decently high value, so calibration can occur on the maximum sustained performance, instead of the short lived peak performance
/// This function may not accurately provide an iteration count for tests, or when many threads are run at the same time
/// to calibrate that, run multiple instances of this function at the same time and take the lowest value
/// (this is particularly notable on Heterogenous CPUs, with some higher and some lower performance cores)
pub fn calibrate_packing(runs: u64) -> u32 {
    let target_secs = std::time::Duration::from_millis(3_500).as_secs_f64();

    let chunk_size = 256 * 1024;
    let mining_address = IrysAddress::random();
    let partition_hash = irys_types::H256::random();
    let mut iterations = 10_000_000;
    let mut entropy_chunk = Vec::<u8>::with_capacity(chunk_size);
    let chain_id = 1270;

    // we don't early return once we have a precise value - this is to allow the calibration to accurately reflect the sustained performance
    for attempt in 0..runs {
        let start = std::time::Instant::now();

        capacity_single::compute_entropy_chunk(
            mining_address,
            0,
            partition_hash.0,
            iterations,
            chunk_size,
            &mut entropy_chunk,
            chain_id,
        );

        let elapsed = start.elapsed();
        let elapsed_secs = elapsed.as_secs_f64();

        let ratio = target_secs / elapsed_secs;

        println!(
            "attempt {}: {} iterations took {:.6}s (target: {:.6}s, ratio: {:.4})",
            attempt + 1,
            iterations,
            elapsed_secs,
            target_secs,
            ratio
        );

        // f64-to-u32: no TryFrom<f64> for u32 in std; clamp ceiling avoids
        // f64 precision rounding u32::MAX up to 4294967296.0 which wraps to 0
        iterations = (f64::from(iterations) * ratio)
            .round()
            .clamp(1.0, (u32::MAX - 1) as f64) as u32;
    }

    println!(
        "maximum attempts reached - best approximation: {}",
        iterations
    );

    iterations
}

#[cfg(test)]
mod tests {
    use crate::capacity_single::SHA_HASH_SIZE;
    use crate::*;
    use irys_c::capacity::DATA_CHUNK_SIZE;
    use irys_types::partition_packing::PartitionPacking;
    use irys_types::{ConsensusConfig, H256, PartitionChunkOffset, TxChunkOffset};
    use rand::{Rng as _, RngCore as _};
    use std::time::*;

    /// Packing at 10 iterations unpacks only when the chunk names 10.
    #[test]
    fn unpack_uses_the_chunks_packing() {
        let chunk_size = 32_usize;
        let mining_address = IrysAddress::random();
        let partition_hash = H256::repeat_byte(0x44);
        let chunk_offset = 3_u64;
        let chain_id = 1_u64;
        let original = vec![0xA5_u8; chunk_size];
        let mut packed_bytes = vec![original.clone()];
        capacity_pack_range_with_data(
            &mut packed_bytes,
            mining_address,
            chunk_offset,
            partition_hash,
            chunk_size,
            10,
            chain_id,
        );

        let mut chunk = PackedChunk {
            data_size: chunk_size as u64,
            bytes: Base64(packed_bytes.remove(0)),
            packing_address: mining_address,
            partition_offset: PartitionChunkOffset::from(u32::try_from(chunk_offset).unwrap()),
            partition_hash,
            tx_offset: TxChunkOffset(0),
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 10 })
        };
        let unpacked = unpack(&chunk, chunk_size, chain_id).expect("10 iterations unpack");
        assert_eq!(unpacked.bytes.0, original);

        chunk.packing = PartitionPacking::Sha256Matrix { iterations: 11 };
        let unpacked = unpack(&chunk, chunk_size, chain_id).expect("11 iterations still unpacks");
        assert_ne!(unpacked.bytes.0, original);
    }

    // Ensures zero-size input doesn't underflow and returns untrimmed data
    #[test]
    fn unpack_zero_size_no_underflow() {
        let chunk_size = 8_usize;
        let entropy = vec![0_u8; chunk_size];
        let bytes = vec![1_u8; chunk_size];

        let pc = PackedChunk {
            data_size: 0,
            bytes: irys_types::Base64(bytes.clone()),
            tx_offset: TxChunkOffset(0),
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
        };

        let out =
            unpack_with_entropy(&pc, entropy, chunk_size).expect("data fits the entropy buffer");
        assert_eq!(out, bytes);
    }

    // Last chunk should be trimmed to the exact number of trailing bytes
    #[test]
    fn unpack_last_chunk_trims_to_trailing_bytes() {
        let chunk_size = 8_usize;
        let data_size = 10_u64; // 2 bytes in last chunk
        let entropy = vec![0_u8; chunk_size];
        let bytes = vec![42_u8; chunk_size];

        let pc = PackedChunk {
            data_size,
            bytes: irys_types::Base64(bytes),
            tx_offset: TxChunkOffset(1), // last chunk for 2 chunks
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
        };

        let out =
            unpack_with_entropy(&pc, entropy, chunk_size).expect("data fits the entropy buffer");
        assert_eq!(out.len(), (data_size % chunk_size as u64) as usize);
    }

    // Exact multiple of chunk_size should keep full last chunk (no trimming)
    #[test]
    fn unpack_last_chunk_full_size_when_exact_multiple() {
        let chunk_size = 8_usize;
        let data_size = 16_u64; // exact multiple
        let entropy = vec![0_u8; chunk_size];
        let bytes = vec![7_u8; chunk_size];

        let pc = PackedChunk {
            data_size,
            bytes: irys_types::Base64(bytes),
            tx_offset: TxChunkOffset(1), // last chunk for 2 chunks
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
        };

        let out =
            unpack_with_entropy(&pc, entropy, chunk_size).expect("data fits the entropy buffer");
        assert_eq!(out.len(), chunk_size);
    }

    /// A body one byte past the entropy buffer is an error. A body of the
    /// entropy length, and a shorter body, keep the XOR bytes.
    #[test]
    fn xor_and_unpack_reject_data_longer_than_entropy() {
        let entropy = vec![1_u8, 2, 3, 4];
        assert_eq!(
            packing_xor_vec_u8(entropy.clone(), &[255, 0, 15, 16])
                .expect("exact data fits entropy"),
            vec![254, 2, 12, 20]
        );
        assert_eq!(
            packing_xor_vec_u8(entropy.clone(), &[255, 0]).expect("short data fits entropy"),
            vec![254, 2, 3, 4]
        );
        assert!(
            packing_xor_vec_u8(entropy, &[0x5A; 5]).is_err(),
            "data one byte past entropy is an error"
        );

        let exact = PackedChunk {
            data_size: 4,
            bytes: irys_types::Base64(vec![255, 0, 15, 16]),
            tx_offset: TxChunkOffset(0),
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
        };
        assert_eq!(
            unpack_with_entropy(&exact, vec![0; 4], 4).expect("exact body fits entropy"),
            vec![255, 0, 15, 16]
        );
        let short = PackedChunk {
            data_size: 2,
            bytes: irys_types::Base64(vec![255, 0]),
            tx_offset: TxChunkOffset(0),
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
        };
        assert_eq!(
            unpack_with_entropy(&short, vec![0; 4], 4).expect("short body fits entropy"),
            vec![255, 0]
        );
        let long = PackedChunk {
            data_size: 4,
            bytes: irys_types::Base64(vec![1_u8; 5]),
            tx_offset: TxChunkOffset(0),
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
        };
        assert!(
            unpack_with_entropy(&long, vec![0; 4], 4).is_err(),
            "packed body longer than entropy is an error"
        );

        let chunk_size = 32_usize;
        let packed = PackedChunk {
            data_size: chunk_size as u64,
            bytes: irys_types::Base64(vec![1_u8; chunk_size + 1]),
            tx_offset: TxChunkOffset(0),
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
        };
        assert!(
            unpack(&packed, chunk_size, 1).is_err(),
            "unpack rejects a body one byte past chunk_size"
        );
        let fitting = PackedChunk {
            data_size: chunk_size as u64,
            bytes: irys_types::Base64(vec![0_u8; chunk_size]),
            tx_offset: TxChunkOffset(0),
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
        };
        let unpacked = unpack(&fitting, chunk_size, 1).expect("chunk_size body unpacks");
        assert_eq!(unpacked.bytes.0.len(), chunk_size);
        let short_body = PackedChunk {
            data_size: 10,
            bytes: irys_types::Base64(vec![7_u8; 10]),
            tx_offset: TxChunkOffset(0),
            ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
        };
        let unpacked = unpack(&short_body, chunk_size, 1).expect("short body unpacks");
        assert_eq!(unpacked.bytes.0.len(), 10);
    }

    #[test]
    #[should_panic(expected = "entropy buffer capacity must be at least CHUNK_SIZE")]
    fn capacity_pack_range_c_rejects_undersized_buffer() {
        let mut undersized = Vec::<u8>::with_capacity(1024);
        capacity_pack_range_c(
            IrysAddress::random(),
            0,
            PartitionHash::zero(),
            &mut undersized,
            1,
            1,
        );
    }

    // Enable with CUDA hardware
    #[cfg(feature = "nvidia")]
    #[test]
    fn test_compute_entropy_chunk() {
        use irys_types::NodeConfig;

        let mut rng = rand::thread_rng();
        let mut testing_config = ConsensusConfig::testing();
        testing_config.chunk_size = 256 * 1024;
        testing_config.entropy_packing_iterations = 10_000;
        let node_config = NodeConfig::testnet();
        let mining_address = node_config.miner_address();
        let chunk_offset = rng.gen_range(1..=1000);
        let mut partition_hash = [0_u8; SHA_HASH_SIZE];
        rng.fill(&mut partition_hash[..]);

        let mut chunk: Vec<u8> = Vec::<u8>::with_capacity(testing_config.chunk_size as usize);
        let mut chunk2: Vec<u8> = Vec::<u8>::with_capacity(testing_config.chunk_size as usize);

        let now = Instant::now();

        capacity_single::compute_entropy_chunk(
            mining_address,
            chunk_offset,
            partition_hash,
            testing_config.entropy_packing_iterations,
            testing_config.chunk_size as usize,
            &mut chunk,
            testing_config.chain_id,
        );

        capacity_single::compute_entropy_chunk(
            mining_address,
            chunk_offset + 1,
            partition_hash,
            testing_config.entropy_packing_iterations,
            testing_config.chunk_size as usize,
            &mut chunk2,
            testing_config.chain_id,
        );

        let elapsed = now.elapsed();
        println!("Rust implementation: {:.2?}", elapsed);

        let mut c_chunk = Vec::<u8>::with_capacity(testing_config.chunk_size as usize);
        let mut c_chunk2 = Vec::<u8>::with_capacity(testing_config.chunk_size as usize);
        let now = Instant::now();

        capacity_pack_range_c(
            mining_address,
            chunk_offset,
            partition_hash.into(),
            &mut c_chunk,
            testing_config.entropy_packing_iterations,
            testing_config.chain_id,
        );

        capacity_pack_range_c(
            mining_address,
            chunk_offset + 1,
            partition_hash.into(),
            &mut c_chunk2,
            testing_config.entropy_packing_iterations,
            testing_config.chain_id,
        );

        let elapsed = now.elapsed();
        println!("C implementation: {:.2?}", elapsed);

        assert_eq!(chunk, c_chunk, "C chunks should be equal");
        assert_eq!(chunk2, c_chunk2, "Second C chunks should be equal");

        let mut c_chunk_cuda = Vec::<u8>::with_capacity(2 * testing_config.chunk_size as usize);
        let now = Instant::now();

        capacity_pack_range_cuda_c(
            2,
            mining_address,
            chunk_offset,
            partition_hash.into(),
            testing_config.entropy_packing_iterations,
            testing_config.chain_id,
            CUDAConfig::from_device_default().unwrap(),
            &mut c_chunk_cuda,
        )
        .unwrap();

        let elapsed = now.elapsed();
        println!("C CUDA implementation: {:.2?}", elapsed);

        assert_eq!(
            chunk,
            c_chunk_cuda[0..testing_config.chunk_size as usize].to_vec(),
            "CUDA chunk should be equal"
        );
        assert_eq!(
            chunk2,
            c_chunk_cuda
                [testing_config.chunk_size as usize..(2 * testing_config.chunk_size) as usize]
                .to_vec(),
            "Second CUDA chunk should be equal"
        );
    }

    #[test]
    fn test_bench_chunks_packing() {
        let mut testing_config = ConsensusConfig::testing();
        testing_config.chunk_size = DATA_CHUNK_SIZE as u64;
        testing_config.entropy_packing_iterations = 1_000;
        let mut rng: rand::prelude::ThreadRng = rand::thread_rng();
        let mining_address = IrysAddress::random();
        let chunk_offset = rng.gen_range(1..=1000);
        let mut partition_hash: [u8; SHA_HASH_SIZE] = [0; SHA_HASH_SIZE];
        rng.fill(&mut partition_hash);

        let num_chunks: usize = 4;
        let mut chunks: Vec<ChunkBytes> = Vec::with_capacity(num_chunks);
        let mut chunks_rust: Vec<ChunkBytes> = Vec::with_capacity(num_chunks);

        for _i in 0..num_chunks {
            let mut chunk = [0_u8; ConsensusConfig::CHUNK_SIZE as usize]; // do not change it for CONFIG.chunk_size this is hardcoded in C implementation
            rng.fill_bytes(&mut chunk);
            chunks.push(chunk.to_vec());
            chunks_rust.push(chunk.to_vec());
        }

        assert_eq!(chunks, chunks_rust, "Rust and C packing should start equal");

        // pick random chunk to verify later
        let rnd_chunk_pos = rng.gen_range(0..num_chunks);
        let mut rnd_chunk = chunks[rnd_chunk_pos].clone();

        let now = Instant::now();

        capacity_pack_range_with_data_c(
            &mut chunks,
            mining_address,
            chunk_offset,
            partition_hash.into(),
            testing_config.entropy_packing_iterations,
            testing_config.chain_id,
            testing_config.chunk_size as usize,
        );

        let elapsed = now.elapsed();
        println!("C implementation: {:.2?}", elapsed);

        let now = Instant::now();

        capacity_pack_range_with_data(
            &mut chunks_rust,
            mining_address,
            chunk_offset,
            partition_hash.into(),
            testing_config.chunk_size as usize,
            testing_config.entropy_packing_iterations,
            testing_config.chain_id,
        );

        let elapsed = now.elapsed();
        println!("Rust implementation: {:.2?}", elapsed);

        assert_eq!(chunks, chunks_rust, "Rust and C packing should be equal");

        // calculate entropy for chosen random chunk
        let mut entropy_chunk =
            Vec::<u8>::with_capacity(testing_config.chunk_size.try_into().unwrap());
        capacity_pack_range_c(
            mining_address,
            chunk_offset + rnd_chunk_pos as u64,
            partition_hash.into(),
            &mut entropy_chunk,
            testing_config.entropy_packing_iterations,
            testing_config.chain_id,
        );

        // sign picked random chunk with entropy
        xor_vec_u8_arrays_in_place(&mut rnd_chunk, &entropy_chunk);

        assert_eq!(chunks[rnd_chunk_pos], rnd_chunk, "Wrong packed chunk")
    }

    #[cfg(feature = "nvidia")]
    #[test]
    fn test_bench_chunks_packing_cuda() {
        let mut testing_config = ConsensusConfig::testing();
        testing_config.chunk_size = ConsensusConfig::CHUNK_SIZE;
        testing_config.entropy_packing_iterations = 100_000;
        let mut rng = rand::thread_rng();
        let mining_address = IrysAddress::random();
        let chunk_offset = rng.gen_range(1..=1000);
        let mut partition_hash: [u8; SHA_HASH_SIZE] = [0; SHA_HASH_SIZE];
        rng.fill(&mut partition_hash);

        let num_chunks: usize = 8000;
        let chunk_size = ConsensusConfig::CHUNK_SIZE as usize; // do not change it for CONFIG.chunk_size this is hardcoded in C implementation
        // The setup and the Rust packer below are single-threaded, so each CPU thread works
        // on one contiguous range of chunks.
        let threads = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        let chunks_per_thread = num_chunks.div_ceil(threads);

        let mut chunks: Vec<u8> = vec![0; num_chunks * chunk_size];
        std::thread::scope(|scope| {
            for range in chunks.chunks_mut(chunks_per_thread * chunk_size) {
                scope.spawn(move || rand::thread_rng().fill_bytes(range));
            }
        });
        let mut chunks_rust: Vec<ChunkBytes> =
            chunks.chunks(chunk_size).map(<[u8]>::to_vec).collect();

        let now = Instant::now();

        capacity_pack_range_with_data_cuda_c(
            &mut chunks,
            mining_address,
            chunk_offset,
            partition_hash.into(),
            testing_config.entropy_packing_iterations,
            testing_config.chain_id,
        )
        .unwrap();

        let elapsed = now.elapsed();
        println!("C CUDA implementation: {:.2?}", elapsed);

        let now = Instant::now();
        std::thread::scope(|scope| {
            for (range_idx, range) in chunks_rust.chunks_mut(chunks_per_thread).enumerate() {
                let range_offset =
                    chunk_offset + (range_idx * chunks_per_thread) as std::ffi::c_ulong;
                let testing_config = &testing_config;
                scope.spawn(move || {
                    capacity_pack_range_with_data(
                        range,
                        mining_address,
                        range_offset,
                        partition_hash.into(),
                        chunk_size,
                        testing_config.entropy_packing_iterations,
                        testing_config.chain_id,
                    );
                });
            }
        });

        let elapsed = now.elapsed();
        println!("Rust implementation: {:.2?}", elapsed);

        for (i, (rust_chunk, cuda_chunk)) in chunks_rust
            .iter()
            .zip(chunks.chunks(chunk_size))
            .enumerate()
        {
            assert!(
                rust_chunk.as_slice() == cuda_chunk,
                "CUDA and Rust packing differ for chunk {i}"
            );
        }
    }

    /// Below 8192 iterations only Phase 1 runs (testnet and devnet use 1000): the GPU's first
    /// launch must stop after Phase 1 and still match the CPU for every chunk.
    #[cfg(feature = "nvidia")]
    #[rstest::rstest]
    #[case::testnet(1_000)]
    #[case::phase1_only(8_192)]
    #[case::one_phase2_step(8_193)]
    fn cuda_entropy_matches_cpu_at_low_iterations(#[case] iterations: u32) {
        let mining_address = IrysAddress::random();
        let partition_hash = H256::random();
        let chunk_offset: std::ffi::c_ulong = 77;
        let num_chunks: u32 = 300;
        let chunk_size = ConsensusConfig::CHUNK_SIZE as usize;
        let chain_id = ConsensusConfig::testing().chain_id;

        let mut gpu = Vec::with_capacity(num_chunks as usize * chunk_size);
        capacity_pack_range_cuda_c(
            num_chunks,
            mining_address,
            chunk_offset,
            partition_hash,
            iterations,
            chain_id,
            CUDAConfig::from_device_default().unwrap(),
            &mut gpu,
        )
        .unwrap();

        let mut cpu = Vec::with_capacity(chunk_size);
        for (i, gpu_chunk) in gpu.chunks(chunk_size).enumerate() {
            capacity_single::compute_entropy_chunk(
                mining_address,
                chunk_offset + i as std::ffi::c_ulong,
                partition_hash.0,
                iterations,
                chunk_size,
                &mut cpu,
                chain_id,
            );
            assert!(
                cpu == gpu_chunk,
                "chunk {i} differs at {iterations} iterations"
            );
        }
    }

    #[test]
    fn test_chunk_packing_unpacking() {
        let mut rng = rand::thread_rng();

        let testing_config = ConsensusConfig::testing();
        let mining_address = IrysAddress::random();
        let chunk_offset = rng.gen_range(1..=1000);
        let mut partition_hash = [0_u8; SHA_HASH_SIZE];
        rng.fill(&mut partition_hash[..]);

        let chunk_size = 32;
        let iterations = 2 * chunk_size as u32;

        let mut entropy_chunk: Vec<u8> = Vec::<u8>::with_capacity(chunk_size);

        capacity_single::compute_entropy_chunk(
            mining_address,
            chunk_offset,
            partition_hash,
            iterations,
            chunk_size,
            &mut entropy_chunk,
            testing_config.chain_id,
        );

        // simulate a smaller end chunk
        let data_size = chunk_size - rng.gen_range(0..chunk_size);
        let mut data_bytes = vec![0_u8; data_size];
        rand::thread_rng().fill(&mut data_bytes[..]);

        // pack the data
        let packed_data = packing_xor_vec_u8(entropy_chunk.clone(), &data_bytes)
            .expect("data fits the entropy buffer");

        let packed_chunk = PackedChunk {
            data_root: H256::zero(),
            data_size: data_size as u64,
            data_path: Base64(vec![]),
            bytes: Base64(packed_data),
            tx_offset: TxChunkOffset::from(0),
            packing_address: mining_address,
            partition_offset: PartitionChunkOffset::from(chunk_offset as u32),
            partition_hash: H256::from(partition_hash),
            packing: PartitionPacking::Sha256Matrix { iterations },
        };

        let unpacked_chunk = unpack(&packed_chunk, chunk_size, testing_config.chain_id)
            .expect("packed chunk fits the entropy buffer");

        assert_eq!(unpacked_chunk.bytes.0, data_bytes);
    }

    mod property_tests {
        use super::*;
        use proptest::prelude::*;

        fn arb_chunk_and_key(max_len: usize) -> impl Strategy<Value = (Vec<u8>, Vec<u8>)> {
            (1..=max_len).prop_flat_map(|len| {
                (
                    proptest::collection::vec(any::<u8>(), len),
                    proptest::collection::vec(any::<u8>(), len),
                )
            })
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(64))]

            #[test]
            fn xor_in_place_is_involution(
                (mut data, key) in arb_chunk_and_key(512)
            ) {
                let original = data.clone(); // clone: need original for comparison
                xor_vec_u8_arrays_in_place(&mut data, &key);
                xor_vec_u8_arrays_in_place(&mut data, &key);
                prop_assert_eq!(data, original);
            }

            #[test]
            fn packing_xor_is_involution(
                (data, entropy) in arb_chunk_and_key(512)
            ) {
                let packed = packing_xor_vec_u8(entropy.clone(), &data) // clone: need entropy for second xor
                    .expect("data fits the entropy buffer");
                let mut unpacked = packed;
                xor_vec_u8_arrays_in_place(&mut unpacked, &entropy);
                prop_assert_eq!(&unpacked[..data.len()], &data[..]);
            }

            #[test]
            fn xor_with_zero_is_identity(
                data in proptest::collection::vec(any::<u8>(), 1..512_usize)
            ) {
                let zeros = vec![0_u8; data.len()];
                let mut result = data.clone(); // clone: need original for comparison
                xor_vec_u8_arrays_in_place(&mut result, &zeros);
                prop_assert_eq!(result, data);
            }

            #[test]
            fn xor_with_self_is_zero(
                data in proptest::collection::vec(any::<u8>(), 1..512_usize)
            ) {
                let mut result = data.clone(); // clone: xor with self requires copy
                xor_vec_u8_arrays_in_place(&mut result, &data);
                prop_assert!(result.iter().all(|&b| b == 0));
            }

            #[test]
            fn xor_is_commutative(
                (a, b) in arb_chunk_and_key(512)
            ) {
                let mut r1 = a.clone(); // clone: need for second order comparison
                xor_vec_u8_arrays_in_place(&mut r1, &b);
                let r2 = packing_xor_vec_u8(b, &a).expect("data fits the entropy buffer");
                prop_assert_eq!(&r1[..], &r2[..a.len()]);
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(8))]

            #[test]
            fn roundtrip_full_chunk(
                chunk_data in proptest::collection::vec(any::<u8>(), 32..=32),
                mining_address_bytes in proptest::array::uniform20(any::<u8>()),
            ) {
                let mining_address = IrysAddress::from(mining_address_bytes);
                let partition_hash: [u8; SHA_HASH_SIZE] = [0xAB; SHA_HASH_SIZE];
                let chunk_offset: u64 = 42;
                let iterations = 64_u32;
                let chunk_size = chunk_data.len();
                let chain_id = ConsensusConfig::testing().chain_id;

                let mut entropy = Vec::<u8>::with_capacity(chunk_size);
                capacity_single::compute_entropy_chunk(
                    mining_address,
                    chunk_offset,
                    partition_hash,
                    iterations,
                    chunk_size,
                    &mut entropy,
                    chain_id,
                );

                let packed = packing_xor_vec_u8(entropy.clone(), &chunk_data) // clone: need entropy for unpack
                    .expect("data fits the entropy buffer");
                let packed_chunk = PackedChunk {
                    data_root: H256::zero(),
                    data_size: u64::try_from(chunk_size).unwrap(),
                    data_path: Base64(vec![]),
                    bytes: Base64(packed),
                    tx_offset: TxChunkOffset::from(0),
                    packing_address: mining_address,
                    partition_offset: PartitionChunkOffset::from(u32::try_from(chunk_offset).unwrap()),
                    partition_hash: H256::from(partition_hash),
                    packing: PartitionPacking::Sha256Matrix { iterations },
                };

                let unpacked = unpack(&packed_chunk, chunk_size, chain_id)
                    .expect("packed chunk fits the entropy buffer");
                prop_assert_eq!(unpacked.bytes.0, chunk_data);
            }

            #[test]
            fn roundtrip_partial_last_chunk(
                data_len in 1..32_usize,
                mining_address_bytes in proptest::array::uniform20(any::<u8>()),
            ) {
                let mining_address = IrysAddress::from(mining_address_bytes);
                let partition_hash: [u8; SHA_HASH_SIZE] = [0xCD; SHA_HASH_SIZE];
                let chunk_offset: u64 = 7;
                let iterations = 64_u32;
                let chunk_size = 32_usize;
                let chain_id = ConsensusConfig::testing().chain_id;

                let chunk_data: Vec<u8> = (0..u8::try_from(data_len % 256).unwrap_or(0))
                    .collect::<Vec<u8>>()
                    .into_iter()
                    .cycle()
                    .take(data_len)
                    .collect();

                let mut entropy = Vec::<u8>::with_capacity(chunk_size);
                capacity_single::compute_entropy_chunk(
                    mining_address,
                    chunk_offset,
                    partition_hash,
                    iterations,
                    chunk_size,
                    &mut entropy,
                    chain_id,
                );

                let packed = packing_xor_vec_u8(entropy.clone(), &chunk_data) // clone: need entropy for unpack
                    .expect("data fits the entropy buffer");
                let packed_chunk = PackedChunk {
                    data_root: H256::zero(),
                    data_size: u64::try_from(data_len).unwrap(),
                    data_path: Base64(vec![]),
                    bytes: Base64(packed),
                    tx_offset: TxChunkOffset::from(0),
                    packing_address: mining_address,
                    partition_offset: PartitionChunkOffset::from(u32::try_from(chunk_offset).unwrap()),
                    partition_hash: H256::from(partition_hash),
                    packing: PartitionPacking::Sha256Matrix { iterations },
                };

                let unpacked = unpack(&packed_chunk, chunk_size, chain_id)
                    .expect("packed chunk fits the entropy buffer");
                prop_assert_eq!(unpacked.bytes.0, chunk_data);
            }
        }

        proptest! {
            #![proptest_config(ProptestConfig::with_cases(32))]

            #[test]
            fn zero_data_size_returns_full_chunk(
                entropy in proptest::collection::vec(any::<u8>(), 32..=32),
                packed_bytes in proptest::collection::vec(any::<u8>(), 32..=32),
            ) {
                let pc = PackedChunk {
                    data_size: 0,
                    bytes: irys_types::Base64(packed_bytes),
                    tx_offset: TxChunkOffset(0),
                    ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
                };
                let out = unpack_with_entropy(&pc, entropy, 32)
                    .expect("data fits the entropy buffer");
                prop_assert_eq!(out.len(), 32);
            }

            #[test]
            fn non_last_chunk_returns_full_size(
                entropy in proptest::collection::vec(any::<u8>(), 32..=32),
                packed_bytes in proptest::collection::vec(any::<u8>(), 32..=32),
                tx_offset in 0..10_u32,
            ) {
                let num_chunks = u64::from(tx_offset) + 2;
                let data_size = num_chunks * 32;
                let pc = PackedChunk {
                    data_size,
                    bytes: irys_types::Base64(packed_bytes),
                    tx_offset: TxChunkOffset(tx_offset),
                    ..PackedChunk::for_test(PartitionPacking::Sha256Matrix { iterations: 0 })
                };
                let out = unpack_with_entropy(&pc, entropy, 32)
                    .expect("data fits the entropy buffer");
                prop_assert_eq!(out.len(), 32);
            }
        }

        #[rstest::rstest]
        #[case::cpu(PackingType::CPU)]
        #[case::cuda(PackingType::CUDA)]
        #[case::amd(PackingType::AMD)]
        fn packing_type_json_roundtrip(#[case] pt: PackingType) {
            let json = serde_json::to_string(&pt).unwrap();
            let decoded: PackingType = serde_json::from_str(&json).unwrap();
            assert_eq!(pt, decoded);
        }
    }
}
