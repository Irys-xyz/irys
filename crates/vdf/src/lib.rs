//! This crate provides functions and utilities for VDF (Verifiable Delay Function) operations,
//! including checkpoint validation and seed application.

use eyre::Context as _;
use irys_types::block_production::Seed;
use irys_types::{H256, H256List, U256, VDFLimiterInfo, VdfConfig};
use rayon::prelude::*;
use sha2::compress256;
use sha2::digest::generic_array::GenericArray;
use sha2::digest::typenum::U64;
use sha2::{Digest as _, Sha256};

pub mod metrics;
#[cfg(target_arch = "x86_64")]
mod sha_ni;
pub mod state;
pub mod vdf;
pub mod vdf_utils;
pub mod verify;

pub use vdf_utils::{
    ReanchorReceiver, ReanchorRequest, ReanchorSignals, VdfFastForwardSender,
    VdfFastForwardStopped, VdfReanchorGenerationChanged, VdfReanchorSender, fast_forward_channel,
    first_divergent_boundary, reanchor_channel, reorg_crossed_divergent_boundary,
    tip_child_reset_seed,
};

const SHA256_IV: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const SHA256_64B_PADDING: [u8; 64] = {
    let mut block = [0_u8; 64];
    block[0] = 0x80;
    block[62] = 0x02;
    block
};

#[inline]
fn state_to_bytes(state: &[u32; 8], out: &mut [u8]) {
    for (chunk, word) in out.chunks_exact_mut(4).zip(state.iter()) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
}

#[inline]
fn increment_le_salt(salt: &mut [u8]) {
    for byte in salt.iter_mut() {
        let (new, overflow) = byte.overflowing_add(1);
        *byte = new;
        if !overflow {
            return;
        }
    }
}

/// Casts a `&[[u8; 64]]` slice to `&[GenericArray<u8, U64>]`.
///
/// # Safety
/// `GenericArray<u8, U64>` is `#[repr(transparent)]` over `[u8; 64]`,
/// so this cast is layout-compatible.
#[inline]
fn as_generic_array_slice(blocks: &[[u8; 64]]) -> &[GenericArray<u8, U64>] {
    const {
        assert!(core::mem::size_of::<GenericArray<u8, U64>>() == 64);
        assert!(core::mem::align_of::<GenericArray<u8, U64>>() == 1);
    }
    // SAFETY: GenericArray<u8, U64> is #[repr(transparent)] over [u8; 64],
    // verified by the const assertions above.
    unsafe { core::slice::from_raw_parts(blocks.as_ptr().cast(), blocks.len()) }
}

#[inline]
fn compress_n_rounds(blocks: &mut [[u8; 64]; 2], iterations: u64) {
    for _ in 0..iterations {
        let ga_blocks = as_generic_array_slice(blocks);
        let mut state = SHA256_IV;
        compress256(&mut state, ga_blocks);
        state_to_bytes(&state, &mut blocks[0][32..64]);
    }
}

// Not `#[inline]`. That copies this function into the caller, and a dev
// build of irys-chain then hashes too slowly to pass the startup check.
// Non-release profiles compile this crate at opt-level 3. The hash loop
// above still inlines into this function.
pub fn vdf_sha(
    start_salt: U256,
    seed: &mut H256,
    num_checkpoints: usize,
    num_iterations_per_checkpoint: u64,
    checkpoints: &mut [H256],
) {
    assert!(
        num_checkpoints <= checkpoints.len(),
        "num_checkpoints ({num_checkpoints}) exceeds checkpoints length ({})",
        checkpoints.len(),
    );

    #[cfg(target_arch = "x86_64")]
    if let Some(sha_ni) = sha_ni::ShaNi::detect() {
        let mut salt = [0_u8; 32];
        start_salt.to_little_endian(&mut salt);
        sha_ni.chains(
            [salt],
            [seed],
            num_iterations_per_checkpoint,
            [&mut checkpoints[..num_checkpoints]],
        );
        return;
    }

    vdf_sha_compress256(
        start_salt,
        seed,
        num_checkpoints,
        num_iterations_per_checkpoint,
        checkpoints,
    );
}

/// [`vdf_sha`] on `sha2::compress256`: the fallback for CPUs without a
/// specialised path, and the oracle the specialised paths are tested against.
fn vdf_sha_compress256(
    start_salt: U256,
    seed: &mut H256,
    num_checkpoints: usize,
    num_iterations_per_checkpoint: u64,
    checkpoints: &mut [H256],
) {
    let mut blocks = [[0_u8; 64]; 2];
    start_salt.to_little_endian(&mut blocks[0][..32]);
    blocks[1] = SHA256_64B_PADDING;
    blocks[0][32..64].copy_from_slice(seed.as_bytes());

    for (checkpoint_idx, slot) in checkpoints[..num_checkpoints].iter_mut().enumerate() {
        if checkpoint_idx > 0 {
            increment_le_salt(&mut blocks[0][..32]);
        }
        compress_n_rounds(&mut blocks, num_iterations_per_checkpoint);
        seed.as_mut().copy_from_slice(&blocks[0][32..64]);
        *slot = *seed;
    }
}

/// [`vdf_sha`] on two independent chains: chain `j` gives exactly what
/// `vdf_sha(start_salts[j], seeds[j], num_checkpoints, .., checkpoints[j])`
/// gives. With SHA-NI the two chains interleave on this thread, which nearly
/// doubles throughput but makes each chain slower than running it alone, so
/// only throughput-bound validation uses this (see [`interleave_chains`]).
pub(crate) fn vdf_sha_pair(
    start_salts: [U256; 2],
    seeds: [&mut H256; 2],
    num_checkpoints: usize,
    num_iterations_per_checkpoint: u64,
    checkpoints: [&mut [H256]; 2],
) {
    let [seed_a, seed_b] = seeds;
    let [checkpoints_a, checkpoints_b] = checkpoints;

    #[cfg(target_arch = "x86_64")]
    if let Some(sha_ni) = sha_ni::ShaNi::detect() {
        let salts = start_salts.map(|salt| {
            let mut bytes = [0_u8; 32];
            salt.to_little_endian(&mut bytes);
            bytes
        });
        sha_ni.chains(
            salts,
            [seed_a, seed_b],
            num_iterations_per_checkpoint,
            [
                &mut checkpoints_a[..num_checkpoints],
                &mut checkpoints_b[..num_checkpoints],
            ],
        );
        return;
    }

    let [salt_a, salt_b] = start_salts;
    vdf_sha(
        salt_a,
        seed_a,
        num_checkpoints,
        num_iterations_per_checkpoint,
        checkpoints_a,
    );
    vdf_sha(
        salt_b,
        seed_b,
        num_checkpoints,
        num_iterations_per_checkpoint,
        checkpoints_b,
    );
}

/// Whether validating `num_chains` equally long independent chains on `pool`
/// should hash them in [`vdf_sha_pair`]s. A pair takes ~1.2x as long as one
/// chain, so pairing only shortens the wall time once there are more chains
/// than threads (e.g. 25 checkpoints on 8 threads: 4 rounds of single chains
/// against 2 rounds of pairs). With a thread per chain it would only add
/// latency.
pub(crate) fn interleave_chains(pool: &rayon::ThreadPool, num_chains: usize) -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        num_chains > pool.current_num_threads() && sha_ni::ShaNi::detect().is_some()
    }
    #[cfg(not(target_arch = "x86_64"))]
    {
        let _ = (pool, num_chains);
        false
    }
}

pub fn vdf_sha_verification(
    salt: U256,
    seed: H256,
    num_checkpoints: usize,
    num_iterations_per_checkpoint: u64,
) -> Vec<H256> {
    let mut local_salt: U256 = salt;
    let mut local_seed: H256 = seed;
    let mut salt_bytes: H256 = H256::zero();
    let mut checkpoints: Vec<H256> = vec![H256::default(); num_checkpoints];

    for checkpoint_idx in 0..num_checkpoints {
        if checkpoint_idx != 0 {
            local_seed = checkpoints[checkpoint_idx - 1];
        }

        local_salt.to_little_endian(salt_bytes.as_mut());

        for _ in 0..num_iterations_per_checkpoint {
            let mut hasher = Sha256::new();
            hasher.update(salt_bytes.as_bytes());
            hasher.update(local_seed.as_bytes());
            local_seed = H256(hasher.finalize().into());
        }

        checkpoints[checkpoint_idx] = local_seed;
        local_salt = local_salt + 1;
    }
    checkpoints
}

pub fn warn_mismatches(a: &H256List, b: &H256List) {
    let mismatches: Vec<(usize, (&H256, &H256))> =
        a.0.iter()
            .zip(&(b.0))
            .enumerate()
            .filter(|(_i, (a, b))| a != b)
            .collect();

    for (index, (a, b)) in mismatches {
        tracing::error!(
            "Mismatched hashes at index {}: expected {:?} got {:?}",
            index,
            a,
            b
        );
    }
}

/// Takes a checkpoint seed and applies the SHA256 block hash seed to it as
/// entropy. First it SHA256 hashes the `reset_seed` then SHA256 hashes the
/// output together with the `seed` hash.
///
/// # Arguments
///
/// * `seed` - The bytes of a SHA256 checkpoint hash
/// * `reset_seed` - The bytes of a SHA256 block hash used as entropy
///
/// # Returns
///
/// A new SHA256 seed hash containing the `reset_seed` entropy to use for
/// calculating checkpoints after the reset.
pub fn apply_reset_seed(seed: H256, reset_seed: H256) -> H256 {
    // Merge the current seed with the SHA256 has of the block hash.
    let mut hasher = Sha256::new();
    hasher.update(seed.as_bytes());
    hasher.update(reset_seed.as_bytes());
    H256(hasher.finalize().into())
}

/// Build a rayon thread pool for VDF and prevalidation parallel work, sized
/// to `VdfConfig::parallel_verification_thread_limit`.
pub fn build_verification_pool(config: &VdfConfig) -> rayon::ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(config.parallel_verification_thread_limit)
        .build()
        .expect("to build verification pool")
}

/// Validates VDF `last_step_checkpoints` in parallel across available cores.
///
/// Takes a `VDFLimiterInfo` from a block header and verifies each checkpoint by:
/// 1. Getting initial seed from previous vdf step or `prev_output`
/// 2. Applying entropy if at a reset step
/// 3. Computing checkpoints in parallel using configured thread limit
/// 4. Comparing computed results against provided checkpoints
///
/// Returns Ok(()) if checkpoints are valid, Err otherwise with details of mismatches.
pub fn last_step_checkpoints_is_valid(
    pool: &rayon::ThreadPool,
    vdf_info: &VDFLimiterInfo,
    config: &VdfConfig,
) -> eyre::Result<()> {
    // Validate that global_step_number is greater than 0 to prevent arithmetic underflow
    if vdf_info.global_step_number == 0 {
        return Err(eyre::eyre!(
            "Invalid global_step_number: must be greater than 0"
        ));
    }

    let reset_seed = vdf_info.seed;
    let last_step = vdf_info
        .steps
        .0
        .last()
        .ok_or(eyre::eyre!("No steps are found in the block"))?;
    let last_step_last_checkpoint = vdf_info
        .last_step_checkpoints
        .0
        .last()
        .ok_or(eyre::eyre!("No last checkpoints are found in the block"))?;
    if *last_step != vdf_info.output {
        return Err(eyre::eyre!("The last step does not match the output"));
    }
    if last_step != last_step_last_checkpoint {
        return Err(eyre::eyre!(
            "The last step does not match the last checkpoint"
        ));
    }

    let mut seed = if vdf_info.steps.len() >= 2 {
        vdf_info.steps[vdf_info.steps.len() - 2]
    } else {
        vdf_info.prev_output
    };
    if vdf_info.last_step_checkpoints.len() != config.num_checkpoints_in_vdf_step {
        return Err(eyre::eyre!(
            "Invalid checkpoint count: expected {}, got {}",
            config.num_checkpoints_in_vdf_step,
            vdf_info.last_step_checkpoints.len()
        ));
    }

    let mut checkpoint_hashes = vdf_info.last_step_checkpoints.clone();

    let global_step_number: usize = vdf_info
        .global_step_number
        .try_into()
        .wrap_err("Should run in a 64 bits architecture!")?;

    // If the vdf reset happened on this step, apply the entropy to the seed (special case is step 0 that no reset is applied, then the > 1)
    if (global_step_number > 1) && (global_step_number - 1).is_multiple_of(config.reset_frequency) {
        tracing::info!(
            "Applying reset step: {} seed {:?}",
            global_step_number,
            seed
        );
        seed = apply_reset_seed(seed, reset_seed);
    } else {
        tracing::info!(
            "Not applying reset step: {} seed {:?}",
            global_step_number,
            seed
        );
    };

    // Insert the seed at the head of the checkpoint list
    checkpoint_hashes.0.insert(0, seed);

    // Calculate the starting salt value for checkpoint validation
    let start_salt = U256::from(step_number_to_salt_number(
        config,
        (global_step_number - 1) as u64,
    ));

    let num_iterations = config.num_iterations_per_checkpoint();
    let num_checkpoints = config.num_checkpoints_in_vdf_step;
    // Checkpoint `i` is `num_iterations` hashes of the checkpoint before it
    // (`checkpoint_hashes[i]`) under salt `start_salt + i`. Each slot starts as
    // that input seed and is hashed in place, one or two chains per task.
    let mut test: Vec<H256> = checkpoint_hashes.0[..num_checkpoints].to_vec();
    let chains_per_task = if interleave_chains(pool, num_checkpoints) {
        2
    } else {
        1
    };
    pool.install(|| {
        test.par_chunks_mut(chains_per_task)
            .enumerate()
            .for_each(|(task_idx, seeds)| {
                let salt = start_salt + task_idx * chains_per_task;
                match seeds {
                    [seed] => vdf_sha(salt, seed, 1, num_iterations, &mut [H256::zero()]),
                    [seed_a, seed_b] => vdf_sha_pair(
                        [salt, salt + 1],
                        [seed_a, seed_b],
                        1,
                        num_iterations,
                        [&mut [H256::zero()], &mut [H256::zero()]],
                    ),
                    _ => unreachable!("chunks hold one or two chains"),
                }
            });
    });

    let is_valid = test == vdf_info.last_step_checkpoints;

    if !is_valid {
        // Compare the blocks list with the calculated one, looking for mismatches
        warn_mismatches(&vdf_info.last_step_checkpoints, &H256List(test));
        Err(eyre::eyre!("Checkpoints are invalid"))
    } else {
        Ok(())
    }
}

/// Computes VDF checkpoints for a given step, applying reset-seed entropy when at a reset boundary.
///
/// Returns `(final_seed, checkpoints)`.
pub fn compute_step_checkpoints(
    config: &VdfConfig,
    step: u64,
    input_seed: H256,
    reset_seed: H256,
) -> (H256, Vec<H256>) {
    let salt = U256::from(step_number_to_salt_number(config, step.saturating_sub(1)));
    let mut seed = input_seed;
    if step > 1 && (step - 1).is_multiple_of(config.reset_frequency as u64) {
        seed = apply_reset_seed(seed, reset_seed);
    }
    let mut checkpoints = vec![H256::default(); config.num_checkpoints_in_vdf_step];
    vdf_sha(
        salt,
        &mut seed,
        config.num_checkpoints_in_vdf_step,
        config.num_iterations_per_checkpoint(),
        &mut checkpoints,
    );
    (seed, checkpoints)
}

/// Derives a salt value from the `step_number` for checkpoint hashing
///
/// # Arguments
///
/// * `step_number` - The step the checkpoint belongs to, add 1 to the salt for
/// each subsequent checkpoint calculation.
pub const fn step_number_to_salt_number(config: &VdfConfig, step_number: u64) -> u64 {
    match step_number {
        0 => 0,
        _ => (step_number - 1) * config.num_checkpoints_in_vdf_step as u64 + 1,
    }
}

#[derive(Debug, Clone)]
pub struct VdfStep {
    pub step: H256,
    pub global_step_number: u64,
    /// Raw (pre-reset) output of `global_step_number - 1` that this step was
    /// validated to chain from. `run_vdf` verifies that the local buffer's
    /// current tail matches `prev_step` before appending, preventing a
    /// competing fork's fast-forward batch from splicing onto a different
    /// branch's buffer tail.
    pub prev_step: H256,
    /// When `global_step_number - 1` is a positive VDF reset boundary, the
    /// reset seed folded into `prev_step` to produce `step` (`None` for
    /// non-boundary transitions). `run_vdf` records this seed in its
    /// boundary-fold table so a competing fork sharing the raw boundary output
    /// cannot masquerade as the canonical fold.
    pub reset_seed: Option<H256>,
    /// Whether this step's SHA-256 transition from `prev_step` was locally
    /// verified (`true`) or imported without hashing during trusted sync
    /// (`false`). Full VDF validation only reuses locally verified buffer
    /// entries on its fast path.
    pub verified: bool,
    /// The re-anchor generation this step was validated under (stamped by
    /// [`vdf_utils::VdfFastForwardSender`]). `run_vdf` drops a step whose
    /// generation is older than the buffer's current one: it predates an
    /// in-place re-anchor and must not replay onto the healed buffer. `0` for
    /// steps produced before any re-anchor.
    pub generation: u64,
}

pub trait MiningBroadcaster {
    fn broadcast(&self, seed: Seed, checkpoints: H256List, global_step: u64);

    /// Signal that the VDF seed buffer was re-anchored or repaired in place
    /// (after a shallow/deep reorg or free-run tail recompute — see
    /// [`state::VdfState::reanchor_seeds_to`]). Miners must discard any
    /// recall-range rotation derived from the pre-heal seeds and rebuild it
    /// from the healed buffer: seeds may change in place without a step gap,
    /// and when `c_step > live_step` the step counter may advance monotonically.
    fn broadcast_reanchored(&self);
}

/// Runs the VDF, starting with the testnet config's step count, calibrating the iterations between runs to get to ~1s/step - returning the value once `runs` runs are complete
/// Note: please set `runs` to a decently high value, so calibration can occur on the maximum sustained performance, instead of the short lived peak performance
/// This function may not accurately provide an iteration count for tests, or when many VDF threads are run at the same time
/// to calibrate that, run multiple instances of this function at the same time and take the lowest value
/// (this is particularly notable on Heterogenous CPUs, with some higher and some lower performance cores)
#[cfg(any(test, feature = "test-utils"))]
pub fn calibrate_vdf(runs: u64) -> u64 {
    // let precision_perc = 0.05;
    let mut config = irys_types::NodeConfig::testing().vdf();
    let target_secs = std::time::Duration::from_secs(1).as_secs_f64();

    let mut seed: H256 = H256::zero();
    let mut checkpoints: Vec<H256> = vec![H256::default(); config.num_checkpoints_in_vdf_step];

    // we don't early return once we have a precise value - this is to allow the calibration to accurately reflect the sustained performance
    for attempt in 0..runs {
        let salt = U256::from(0);

        let start = std::time::Instant::now();
        vdf_sha(
            salt,
            &mut seed,
            config.num_checkpoints_in_vdf_step,
            config.num_iterations_per_checkpoint(),
            &mut checkpoints,
        );

        let elapsed = start.elapsed();
        let elapsed_secs = elapsed.as_secs_f64();

        let ratio = target_secs / elapsed_secs;

        println!(
            "attempt {}: {} iterations took {:.6}s (target: {:.6}s, ratio: {:.4})",
            attempt + 1,
            config.sha_1s_difficulty,
            elapsed_secs,
            target_secs,
            ratio
        );

        // // early return if our ratio is <= precision
        // if (ratio - 1.0).abs() <= precision_perc {
        //     println!(
        //         "calibration complete: {} iterations in {} attempts",
        //         attempt + 1,
        //         config.sha_1s_difficulty
        //     );
        //     return config.sha_1s_difficulty;
        // }

        // adjust iterations based on the ratio of target time to actual time
        config.sha_1s_difficulty = (config.sha_1s_difficulty as f64 * ratio).round() as u64;

        if config.sha_1s_difficulty == 0 {
            config.sha_1s_difficulty = 1;
        }
    }

    println!(
        "maximum attempts reached - best approximation: {}",
        config.sha_1s_difficulty
    );

    config.sha_1s_difficulty
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    use tracing::debug;

    #[tokio::test]
    async fn test_checkpoints_for_single_step_block() {
        // step: 44398 output: 0x893d
        let testing_config = irys_types::NodeConfig::testing();

        let vdf_info = VDFLimiterInfo {
            output: to_hash("Vk8iBZReeugJi3iJNNKX6ty9soW1t3N9dxoFPMTDdye"),
            global_step_number: 44398,
            seed: to_hash("11111111111111111111111111111111"),
            next_seed: to_hash("11111111111111111111111111111111"),
            prev_output: to_hash("8oYs33LUVjtsB6rz6BRXBsVS48WbZJovgbyviKziV6ar"),
            // spellchecker:off
            last_step_checkpoints: H256List(vec![
                to_hash("FX3wyTVoueFp5vMWtfmTMdoa2KHAmdTizSXvGqPJziV2"),
                to_hash("58KM3ADijBZhVsw5362XxQxUXT7TWEM97Gbkkrgzubs8"),
                to_hash("FYrSjPuALaT2YjpNpBpK1nBXAeeoM3Wfr2m8boPM7Vq9"),
                to_hash("2ZF35vRmwGtYNW8XLZXAhvASU9mEsN1BH6QMsr9aByKC"),
                to_hash("7GY4RcZseBadHvdpvjz2FpKA2LqYUSYtqhVFwiMzZ6no"),
                to_hash("8NsG4i7HK5PM3yGrpHJgEUMFBW18C6iV325payMGvbDm"),
                to_hash("8CFw78gk22URpSEvvi2RTYnRffwJpCAcSk7Cy7VcjxXr"),
                to_hash("Bf16WhYkF4F6HFcm4xsFS6UJYNdhKxVdF3iRAwArcrov"),
                to_hash("3jmN2bcVHLt2ah6UTFLsFQZfZRUqeuYn25w29GUnAUg4"),
                to_hash("Hv4rDECtEn9yCpyLAaPSUmw9pNd1gYePXWhYPR5y1Siz"),
                to_hash("2KpsVM1h3sUnuPBbWXXJk4iqnZChd9N1xPZQvMvFGb7W"),
                to_hash("a125oyEn49QFJZCCDyrc8ZMBGV8Rho5ydBNMJ6egSpw"),
                to_hash("7yqU8MeRwzdW7bAeXk4Ji2iUJEeu4bXoiLZi9tnRUpfB"),
                to_hash("AP8TVNarCHBix62jD7ubKC3zsiZa258Lp6bsEp7c8zzh"),
                to_hash("9rZGu4UwpGxo4i5E3TpHheaQBR9acURsJpNp2bjzTBX7"),
                to_hash("27rDPGMCHCWTu9RvmWSnB9bRQ2k9H8LSixXyiWQD6oh2"),
                to_hash("FyFdr6oF5LVu8o7QxnTK2xFZMagJKKUGEaFbBXnhn6Q1"),
                to_hash("51GyYjqHZ6Kz7NNSwEByJo4Fs3HbLt1x8MLS7n3TJ52P"),
                to_hash("H54wCCVdX34q6SHyfCQWerD77Zy1QhwgWHMUtMDEDcJx"),
                to_hash("DKab4Hzn3QAbb1UoJydgendjHXBYQyL8kMpdmfZmPutS"),
                to_hash("89S4ktrFRea7r7A1bjUCtta55eFdhtVLoKvvNh7tjZK4"),
                to_hash("3x2pKSDPnp9AyyKtZYfBcbnS2CA3xJBg5NMtM3EgEzRj"),
                to_hash("7ty5bgPV5bFFBvKsAR9gxivJdg2Wu2HRZUGtq77qrSuo"),
                to_hash("2pEWae5bZ6P7nMg3HCrUYUAKWhfRXGFwnpYCEFTUyen2"),
                to_hash("Vk8iBZReeugJi3iJNNKX6ty9soW1t3N9dxoFPMTDdye"),
            ]),
            steps: H256List(vec![to_hash("Vk8iBZReeugJi3iJNNKX6ty9soW1t3N9dxoFPMTDdye")]),
            // spellchecker:on
            vdf_difficulty: None,
            next_vdf_difficulty: None,
        };

        let mut config = testing_config.vdf();
        config.sha_1s_difficulty = 100_000;

        let pool = build_verification_pool(&config);
        let x = last_step_checkpoints_is_valid(&pool, &vdf_info, &config);
        if x.is_err() {
            debug!("{:?}", x);
        }
        assert!(x.is_ok());

        if x.is_ok() {
            println!("Checkpoints are valid!");
        } else {
            println!("Checkpoints are invalid!");
        }

        println!(
            "---\nsteps: {} last_checkpoint: {}\n seed: {}",
            vdf_info.steps[0],
            vdf_info.last_step_checkpoints.0.last().unwrap(),
            vdf_info.prev_output
        );
        println!("x: {:?}", x);
    }

    fn to_hash(base_58_hash: &str) -> H256 {
        H256::from_base58(base_58_hash)
    }

    #[tokio::test]
    async fn test_checkpoints_for_single_step_block_before_reset() {
        let testing_config = irys_types::NodeConfig::testing();
        // step: 44398 output: 0x893d
        // spellchecker:off
        let vdf_info = VDFLimiterInfo {
            output: to_hash("E5acT3ETbH5C2KHrqPogt6JcVbjjYQbjQFShiHqGGgug"),
            global_step_number: 44400,
            seed: to_hash("11111111111111111111111111111111"),
            next_seed: to_hash("11111111111111111111111111111111"),
            prev_output: to_hash("EchaEZLcR6Vw2rHz2CafaHxe75tj31A2WHmTVsTTS9Sp"),
            last_step_checkpoints: H256List(vec![
                to_hash("AbGjYT2pTQLmjNp9UnBvGidgczr53Pfv7AvNxW1iCFJi"),
                to_hash("2BAnqK4FN57xTMGDnt2PVNFrN59WP6HZvP5F9rq9VBiZ"),
                to_hash("H3sa7VKLsV7zFk6i2WYgf2zyAFDWGFgqD8FvesL3TE8D"),
                to_hash("BETn26rhVxX29vW1w773SctQnzWEGUHfth6QyfxB8Een"),
                to_hash("DeeYLjVPnScS5vVJUTrjGJbmm6CRp4z4ZckEy5t4RHhS"),
                to_hash("7b2DcEHX9sX2iQPPoJH3KAgYrceTuHoe4u7BivrA5YX2"),
                to_hash("6eLA4BBEGfS4F3kpmWkmj2iXj7WBoetByyHbNMeu1ihM"),
                to_hash("DzPbaQ5rQfgsT4HKPAvK87T7JqDni1KDXZfrHbNpf2QD"),
                to_hash("9VM4txeWEtEeD5Y3cVagVySSRHVyJ8RSVv68ojgpPNge"),
                to_hash("4U6w56JrakUV3gSdY5FHE33WpxAtGCP4m6utGYeKSpTv"),
                to_hash("EmxkxKjhv7eHRofc5vcZ6UouUDQPmrBYb7bt7G4n8d7T"),
                to_hash("FnHxPS8cun2fY2WE13txBJDhvggdLGPRtdmUCpPELA1G"),
                to_hash("97BHjSMf69vX5NadDAxLoR7smaDpNFd9QzAwaizFw1Qp"),
                to_hash("54HSZkJuG1QEPXP4xqKgYSDYntocpAcHTQM8kCiQT4t6"),
                to_hash("HRtTJScmYdKRTWcyMQnmDQ3RFcJMHo4FndVGmZokb8wB"),
                to_hash("AiX8pZErGzdZPCQNWqCkucuPiZy3Y6jfJd9hZJZNadVn"),
                to_hash("CwT6kNSBTcZivunDJyfPKXxYhonV6LGgAboyx92jA1an"),
                to_hash("EsSXCJ13vJQXaNRzXUMWRu5HtFv9aZ4YWKmCGqqTmkT7"),
                to_hash("5Epgv3cn2yprjQHyYdBzRiadJuYc5nRYqafowCB43gBj"),
                to_hash("BCo54qTaBtZYNd8YJgCuFsv1rPPHtKmFEYBnsXJNBQbR"),
                to_hash("Afociuwn5ojvimD5KPJLVCPvxF3hJnVwZohYgXrUDZBf"),
                to_hash("5Z26M1BAWjVP2MVjHSuoXydXcPmiKrmbFUiBsqJaPHCg"),
                to_hash("XkuRhYUwaoramqEhpiDqYkhQNPQFQjZk9yQfmfeQoJ9"),
                to_hash("5rgebnYJLTTyVt9Bm1a7F7KkATwgYEZHCTw2cQ9xb7ow"),
                to_hash("E5acT3ETbH5C2KHrqPogt6JcVbjjYQbjQFShiHqGGgug"),
            ]),
            steps: H256List(vec![to_hash(
                "E5acT3ETbH5C2KHrqPogt6JcVbjjYQbjQFShiHqGGgug",
            )]),
            vdf_difficulty: None,
            next_vdf_difficulty: None,
        };
        // spellchecker:on

        let mut config = testing_config.vdf();
        config.sha_1s_difficulty = 100_000;

        let pool = build_verification_pool(&config);
        let x = last_step_checkpoints_is_valid(&pool, &vdf_info, &config);
        assert!(x.is_ok());

        if x.is_ok() {
            println!("Checkpoints are valid!");
        } else {
            println!("Checkpoints are invalid!");
        }

        println!(
            "---\nsteps: {} last_checkpoint: {}\n seed: {}",
            vdf_info.steps[0],
            vdf_info.last_step_checkpoints.0.last().unwrap(),
            vdf_info.prev_output
        );
        println!("x: {:?}", x);
    }

    #[tokio::test]
    async fn test_checkpoints_for_single_step_block_after_reset() {
        let mut testing_config = irys_types::NodeConfig::testing();
        testing_config.consensus.get_mut().vdf.sha_1s_difficulty = 100_000;

        // step: 44398 output: 0x893d
        let vdf_info = VDFLimiterInfo {
            output: to_hash("3Qsb2Usx5679XnfZBr6VQNcMnJG1yMtvhHNYsKgefEL1"),
            global_step_number: 44401,
            seed: to_hash("11111111111111111111111111111111"),
            next_seed: to_hash("11111111111111111111111111111111"),
            prev_output: to_hash("E5acT3ETbH5C2KHrqPogt6JcVbjjYQbjQFShiHqGGgug"),
            last_step_checkpoints: H256List(vec![
                to_hash("HKXZ8gTfzbjKX1Yj4BiPYr2szt4tXiJ8XYMyLKMkzgYK"),
                to_hash("Hqx8kaHFmN8to736An11HrX612zwVFgBatCr5jym6URT"),
                to_hash("HFa2nA8igin9FNbYo2Y9zvjF7VEj7tsGcPcaK9zykfk3"),
                to_hash("2vxhZHfSytevAjFjPDsPc4KFBhxRpBxcPZB2RC8RYErz"),
                to_hash("hoySANowfuK5MBZA9uVBkp53tVWcSGnguvrTqsUevmo"),
                to_hash("4uHW4CMNvVfMbYPu4fmzUmBmJcjUrkYv88AUhzgY6Lrr"),
                to_hash("UbCkSxgPhkTzuR7JpuPv5iVT4S8to76WQU99ncKzSvS"),
                to_hash("9u5q95KhD8t3PULQmGox87idU3skP1VwjvL8MM6D2efQ"),
                to_hash("C2PqBj1jSktvCVk4HPj3C1axY1zgXzpbEbY1Ed1QRsuq"),
                to_hash("2SJJA3GhVmtyo2LJei1QHLiDrDPFdYVEz1FEcBHqhGKy"),
                to_hash("EgvP8KFPEu7oxqSF13xnhiAqQHZKqeVCTgCAMKLphh3A"),
                to_hash("4VVjwiNebvpKbXjfdSVFWSAf5T6SJbXBc7VhNvBQ8QcB"),
                to_hash("5m5DQ8eZ92C765aY6HWz1s8ijgGiBKNZwNGrfzRNf1XT"),
                to_hash("6U2Z7WxEbTsqyhrsKNcb2n1airWc4HCQxyKJV5oDK1xj"),
                to_hash("CA2xn9QAWPgLwkCFBPUkhM67GMZTcTy8DVvZuhfYrXVv"),
                to_hash("7b5U3EMh6ju6MT2DhWjxLfyJZopyYQceB9hzPsxH3cft"),
                to_hash("Ai21SQ9W4QwmKU4zamogrnsX3nUUQjTrMGnH5G22T5Qg"),
                to_hash("3QvcxYH1BHfxLiPs8NrNmj99jgZcufdVKRkn2BQNzT3F"),
                to_hash("F3Usefji2NMkauufHgL67pqdcEmAjVbtNwHRz4rJD9Mf"),
                to_hash("GgCyhokL4jnmr4XUJadNmvzkiATkYkBnDvqGbJvMNX45"),
                to_hash("7hWVtio9um364gPoHZZqVNqdRM7kivryCygUPbwSwS2N"),
                to_hash("F3fhBBUJPWqrmybCuzCgYiW5BZd7Xy22NxcCmb4pTsPc"),
                to_hash("D7xxh4WbC6PGzZEtc7LA4amcEDwsX4kbrYGb43vkQsqP"),
                to_hash("4rxCqPkfJhqjhNK6jCU2MtrauPACJ4yP7G8GEfXsuJCz"),
                to_hash("3Qsb2Usx5679XnfZBr6VQNcMnJG1yMtvhHNYsKgefEL1"),
            ]),
            steps: H256List(vec![to_hash(
                "3Qsb2Usx5679XnfZBr6VQNcMnJG1yMtvhHNYsKgefEL1",
            )]),
            vdf_difficulty: None,
            next_vdf_difficulty: None,
        };

        debug!("{:?}", vdf_info);

        let config = testing_config.vdf();

        let pool = build_verification_pool(&config);
        let x = last_step_checkpoints_is_valid(&pool, &vdf_info, &config);
        assert!(x.is_ok());
    }

    // one special case that do not apply reset seed
    #[tokio::test]
    async fn test_checkpoints_for_single_step_one() {
        let mut testing_config = irys_types::NodeConfig::testing();
        testing_config.consensus.get_mut().vdf.sha_1s_difficulty = 100_000;

        // spellchecker:off
        let vdf_info = VDFLimiterInfo {
            output: to_hash("9RhHQbUYdcui4CpE2HGXQAvnT3ynP14RLvF6cYCLkXuG"),
            global_step_number: 1,
            seed: H256(
                hex::decode("0000000000000000000000000000000000000000000000000000000000000000")
                    .unwrap()
                    .try_into()
                    .unwrap(),
            ),
            next_seed: H256(
                hex::decode("0000000000000000000000000000000000000000000000000000000000000000")
                    .unwrap()
                    .try_into()
                    .unwrap(),
            ),
            prev_output: H256(
                hex::decode("ca4d22678f78b87ee7f1c80229133ecbf57c99533d9a708e6d86d2f51ccfcb41")
                    .unwrap()
                    .try_into()
                    .unwrap(),
            ),
            last_step_checkpoints: H256List(vec![
                to_hash("E6hG1Twshtuw3vrWybNyNGd1RDcGuDayF8j6SFNoEPek"),
                to_hash("BM3aS9t2wgRco1mt6uvzS5TWvAGUz5cUczp1rAUN2BK1"),
                to_hash("BUwMxGYGfYpEnW6QjXyVzeAr4MvsCMFhjsBFCpLhnh2L"),
                to_hash("GzjJMGybbGGewCwKzYYaZyMGXMA4pLgrssf1fLeT2RME"),
                to_hash("BokQ4zJbhtKbQmUtQqFNLGgDRZ8X2anf7FQvP5xr4wn9"),
                to_hash("HGABETU5MMqPGiyaDMtymSPNzXYuvuTMMGtxDYW7QqpG"),
                to_hash("BL3byeTWd9A8fTMVrHDTNMxbCfgiTDFfo3p3hKJ1PUcE"),
                to_hash("FBDWtGFJMHfed1ypZytZAaZ5duZ669PxE9K2aa2i2fvT"),
                to_hash("7zChTjDdr3RfViEKoSHy7bfBnzrU8bjmU1qxufMtKt9U"),
                to_hash("DCazGAztoKAdzsQodwQSK9SyeKFE35irPHcMhKfwtxbY"),
                to_hash("8ZVY1RPaFZm1EXZv9ft939B1969hmUj8My2ecNU4kpVj"),
                to_hash("J4aUqMRPrKPW3VsmQ3ZfFuUN8ekF8BxbPLdRagKS8pK1"),
                to_hash("CwdhRQ6U7yK7cjcnCSbpJ5aXf67Ei9rkckfnTigHDW4D"),
                to_hash("FbXnYikZXPS3V1g7Z4sv4GYPTUZ7PrdDNEXj54WqoTqs"),
                to_hash("5cUT6WESQtcrX36U3sAWMFejkk5UDX4AfEre4hpDYx6G"),
                to_hash("EA6zAro7R83xbV1fvjGFdsPepVjsBTcUY3ZTBYjXYsyw"),
                to_hash("BQWpwmsg718ZUTc5QZViUKDxsCMCCW2kzL4Yb6PCrFrS"),
                to_hash("8bD8azToVs69fNX1NHs1Zi4iTbfCnRmNLvQ2keg3fxPo"),
                to_hash("4r6WfULFkheaTKcyCtTrBALJ9XqoFCN8tYnmBiNb5oq8"),
                to_hash("41khgaNnxB9K71WS8b9RNendD3e3BrY9sXG56RAwNrbN"),
                to_hash("8EkaYS2FTQxrLQmkwXKApLqTJVkHGVNErSDNjy9cwmFQ"),
                to_hash("FtyNJMZJpAhwXbvTsPntMGCneG8TpgtiQvnhhTQqmEyy"),
                to_hash("D1boDbg56PZX2PyQiuRJPXwnLBqVmzafo823mUtYHAQY"),
                to_hash("62Pdx9FsHNFLafhqPiokhcdWZbXGb4T57ZswdHVmtL1z"),
                to_hash("9RhHQbUYdcui4CpE2HGXQAvnT3ynP14RLvF6cYCLkXuG"),
            ]),
            steps: H256List(vec![to_hash(
                "9RhHQbUYdcui4CpE2HGXQAvnT3ynP14RLvF6cYCLkXuG",
            )]),
            vdf_difficulty: None,
            next_vdf_difficulty: None,
        };
        // spellchecker:on

        let config = testing_config.vdf();
        let pool = build_verification_pool(&config);
        let x = last_step_checkpoints_is_valid(&pool, &vdf_info, &config);
        assert!(x.is_ok());

        if x.is_ok() {
            println!("Checkpoints are valid!");
        } else {
            println!("Checkpoints are invalid!");
        }

        println!(
            "---\nsteps: {} last_checkpoint: {}\n seed: {}",
            vdf_info.steps[0],
            vdf_info.last_step_checkpoints.0.last().unwrap(),
            vdf_info.prev_output
        );
        println!("x: {:?}", x);
    }

    proptest! {
        #[test]
        fn prop_vdf_sha_matches_verification(
            salt_u64 in any::<u64>(),
            seed_bytes in any::<[u8; 32]>(),
            num_checkpoints in 1..=4_usize,
            num_iterations in 0..=8_u64,
        ) {
            let salt = U256::from(salt_u64);
            let original_seed = H256::from(seed_bytes);
            let mut seed = original_seed;
            let mut checkpoints = vec![H256::default(); num_checkpoints];

            vdf_sha(salt, &mut seed, num_checkpoints, num_iterations, &mut checkpoints);

            let verification = vdf_sha_verification(
                salt,
                original_seed,
                num_checkpoints,
                num_iterations,
            );

            prop_assert_eq!(seed, *verification.last().unwrap());
            prop_assert_eq!(checkpoints, verification);
        }
    }

    /// Checkpoint validation hashes one or two chains per task depending on
    /// the pool size (see `interleave_chains`). Every pool size must accept
    /// the step and reject a corruption at any checkpoint index, in either
    /// slot of a pair. The step comes from the `sha2::compress256` oracle.
    mod checkpoint_validation_across_pool_sizes {
        use super::*;
        use rstest::rstest;

        #[rstest]
        #[case::one_thread(1)]
        #[case::two_threads(2)]
        #[case::three_threads(3)]
        #[case::eight_threads(8)]
        #[case::thread_per_checkpoint(25)]
        fn validates_and_rejects_every_index(#[case] threads: usize) {
            let mut config = irys_types::NodeConfig::testing().vdf();
            config.num_checkpoints_in_vdf_step = 25;
            config.sha_1s_difficulty = 25 * 7;
            config.reset_frequency = 4;
            let prev_output = H256::repeat_byte(0x42);
            let reset_seed = H256::repeat_byte(0x99);
            // Step 5 starts after reset boundary 4, so the reset seed applies.
            let global_step_number = 5_u64;

            let salt = U256::from(step_number_to_salt_number(&config, global_step_number - 1));
            let mut seed = apply_reset_seed(prev_output, reset_seed);
            let mut checkpoints = vec![H256::zero(); 25];
            vdf_sha_compress256(
                salt,
                &mut seed,
                25,
                config.num_iterations_per_checkpoint(),
                &mut checkpoints,
            );
            let vdf_info = VDFLimiterInfo {
                output: seed,
                global_step_number,
                seed: reset_seed,
                next_seed: reset_seed,
                prev_output,
                last_step_checkpoints: H256List(checkpoints),
                steps: H256List(vec![seed]),
                vdf_difficulty: None,
                next_vdf_difficulty: None,
            };
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .unwrap();

            last_step_checkpoints_is_valid(&pool, &vdf_info, &config)
                .expect("valid checkpoints must pass");

            // The last checkpoint must also equal the output and step, which
            // fail earlier checks, so corrupt only the others.
            for index in 0..24 {
                let mut corrupted = vdf_info.clone();
                corrupted.last_step_checkpoints.0[index].0[0] ^= 1;
                let err = last_step_checkpoints_is_valid(&pool, &corrupted, &config)
                    .expect_err("a corrupted checkpoint must fail");
                assert!(
                    err.to_string().contains("Checkpoints are invalid"),
                    "index {index}: {err}"
                );
            }
        }
    }

    mod checkpoint_validation_error_paths {
        use super::*;
        use rstest::rstest;

        #[rstest]
        #[case::zero_step_number(0, vec![H256::from_low_u64_be(1)], vec![H256::from_low_u64_be(2)], "must be greater than 0")]
        #[case::empty_steps(1, vec![], vec![H256::from_low_u64_be(3)], "No steps")]
        #[case::empty_checkpoints(1, vec![H256::from_low_u64_be(4)], vec![], "No last checkpoints")]
        #[tokio::test]
        async fn last_step_checkpoints_rejects_invalid_input(
            #[case] global_step_number: u64,
            #[case] steps: Vec<H256>,
            #[case] checkpoints: Vec<H256>,
            #[case] expected_error: &str,
        ) {
            let vdf_info = VDFLimiterInfo {
                global_step_number,
                output: steps.last().copied().unwrap_or_default(),
                steps: H256List(steps),
                last_step_checkpoints: H256List(checkpoints),
                ..VDFLimiterInfo::default()
            };
            let config = irys_types::NodeConfig::testing().vdf();
            let pool = build_verification_pool(&config);
            let result = last_step_checkpoints_is_valid(&pool, &vdf_info, &config);
            assert!(result.is_err());
            assert!(
                result.unwrap_err().to_string().contains(expected_error),
                "expected error containing '{expected_error}'"
            );
        }

        #[tokio::test]
        async fn last_step_output_mismatch_rejected() {
            let step_hash = H256::from_low_u64_be(1);
            let different_hash = H256::from_low_u64_be(2);
            let vdf_info = VDFLimiterInfo {
                global_step_number: 1,
                output: different_hash,
                steps: H256List(vec![step_hash]),
                last_step_checkpoints: H256List(vec![step_hash]),
                ..VDFLimiterInfo::default()
            };
            let config = irys_types::NodeConfig::testing().vdf();
            let pool = build_verification_pool(&config);
            let result = last_step_checkpoints_is_valid(&pool, &vdf_info, &config);
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("does not match the output")
            );
        }

        #[tokio::test]
        async fn last_step_checkpoint_mismatch_rejected() {
            let step_hash = H256::from_low_u64_be(3);
            let different_checkpoint = H256::from_low_u64_be(4);
            let vdf_info = VDFLimiterInfo {
                global_step_number: 1,
                output: step_hash,
                steps: H256List(vec![step_hash]),
                last_step_checkpoints: H256List(vec![different_checkpoint]),
                ..VDFLimiterInfo::default()
            };
            let config = irys_types::NodeConfig::testing().vdf();
            let pool = build_verification_pool(&config);
            let result = last_step_checkpoints_is_valid(&pool, &vdf_info, &config);
            assert!(result.is_err());
            assert!(
                result
                    .unwrap_err()
                    .to_string()
                    .contains("does not match the last checkpoint")
            );
        }
    }

    mod pure_fn_props {
        use crate::{apply_reset_seed, step_number_to_salt_number};
        use irys_types::H256;
        use proptest::prelude::*;

        #[test]
        fn step_number_to_salt_zero_is_zero() {
            let config = irys_types::NodeConfig::testing().vdf();
            assert_eq!(step_number_to_salt_number(&config, 0), 0);
        }

        proptest! {
            #[test]
            fn apply_reset_seed_deterministic(
                seed_bytes in any::<[u8; 32]>(),
                reset_seed_bytes in any::<[u8; 32]>(),
            ) {
                let seed = H256::from(seed_bytes);
                let reset_seed = H256::from(reset_seed_bytes);
                let result1 = apply_reset_seed(seed, reset_seed);
                let result2 = apply_reset_seed(seed, reset_seed);
                prop_assert_eq!(result1, result2);
            }

            #[test]
            fn step_number_to_salt_formula(step_number in 1_u64..10000) {
                let config = irys_types::NodeConfig::testing().vdf();
                let checkpoints = u64::try_from(config.num_checkpoints_in_vdf_step).unwrap();
                let expected = (step_number - 1) * checkpoints + 1;
                prop_assert_eq!(step_number_to_salt_number(&config, step_number), expected);
            }

            #[test]
            fn step_number_to_salt_monotonic(
                a in 1_u64..10000,
                b in 1_u64..10000,
            ) {
                let config = irys_types::NodeConfig::testing().vdf();
                let salt_a = step_number_to_salt_number(&config, a);
                let salt_b = step_number_to_salt_number(&config, b);
                if a < b {
                    prop_assert!(salt_a < salt_b);
                } else if a > b {
                    prop_assert!(salt_a > salt_b);
                } else {
                    prop_assert_eq!(salt_a, salt_b);
                }
            }
        }
    }
}
