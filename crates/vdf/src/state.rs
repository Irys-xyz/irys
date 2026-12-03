use crate::vdf_utils::{ReanchorSignals, VdfReanchorGenerationChanged};
use crate::{apply_reset_seed, step_number_to_salt_number, vdf_sha, vdf_sha_pair, warn_mismatches};
use eyre::{bail, eyre};
use irys_efficient_sampling::num_recall_ranges_in_partition;
use irys_types::{
    AtomicVdfStepNumber, Config, H256, H256List, U256, VDFLimiterInfo, VdfConfig,
    block_production::Seed,
};
use nodit::{InclusiveInterval as _, Interval, interval::ii};
use rayon::prelude::*;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::{
    collections::VecDeque,
    ops::Range,
    sync::{Arc, OnceLock, RwLock, RwLockReadGuard},
};
use tokio::time::{Duration, sleep};
use tracing::{debug, error, info, warn};

#[derive(Debug, thiserror::Error)]
pub enum WaitForStepError {
    #[error("Cancelled")]
    Cancelled,
    #[error(
        "VDF state did not advance for {progress_timeout:?} (current={current}, desired={desired})"
    )]
    Stalled {
        progress_timeout: Duration,
        current: u64,
        desired: u64,
    },
}

#[derive(Debug)]
pub struct VdfState {
    /// Last global step stored — the single source of truth for the step
    /// number. Held as an `Arc<AtomicU64>` so the mining hot path and the read
    /// handle observe it WITHOUT taking the `RwLock` (same allocation, shared
    /// by `VdfStateReadonly`). Private so the SSOT cannot be replaced after
    /// construction; mutate via `store_step`/`set_canonical_step`, read via
    /// `current_step`/`step_counter`.
    ///
    /// `Relaxed` is sufficient: every writer runs under the `RwLock` write
    /// guard (`store_step`), which serialises writers; any reader that also
    /// needs the seed deque re-takes the read lock, which provides the
    /// happens-before edge. The bare counter only ever needs a coherent
    /// scalar, not ordering against the deque.
    global_step: AtomicVdfStepNumber,
    /// maximum number of seeds to store in seeds VecDeque
    pub capacity: usize,
    /// stored seeds
    pub seeds: VecDeque<Seed>,
    /// whether the VDF thread is mining or paused. The single shared
    /// allocation (same `Arc` as the `VdfController` and the read handle);
    /// private so it cannot be swapped out after construction.
    is_vdf_mining_enabled: Arc<AtomicBool>,
    /// global step from the latest canonical block
    global_step_from_the_latest_canonical_block: u64,
    /// minimum global step to keep in the seeds VecDeque
    minimum_step_to_keep: u64,
    /// Highest global step imported without local VDF hashing (trusted sync).
    /// Full validation's buffer fast path only reuses batches whose starting
    /// step is strictly greater than this watermark.
    unverified_until_step: u64,
}

impl VdfState {
    pub fn new(capacity: usize, global_step: u64, is_vdf_mining_enabled: Arc<AtomicBool>) -> Self {
        Self {
            global_step: Arc::new(AtomicU64::new(global_step)),
            global_step_from_the_latest_canonical_block: global_step,
            minimum_step_to_keep: global_step.saturating_sub(capacity as u64),
            seeds: VecDeque::with_capacity(capacity),
            capacity,
            is_vdf_mining_enabled,
            unverified_until_step: 0,
        }
    }

    /// Lock-free read of the single source-of-truth step counter.
    pub fn current_step(&self) -> u64 {
        self.global_step.load(Ordering::Relaxed)
    }

    /// Shared handle to the owned step counter (same allocation). Lets the read
    /// handle observe the SSOT counter without taking the `RwLock`.
    pub(crate) fn step_counter(&self) -> AtomicVdfStepNumber {
        Arc::clone(&self.global_step)
    }

    /// Shared handle to the owned mining-enable flag (same allocation). Lets the
    /// read handle / controller observe and toggle mining without the `RwLock`.
    pub(crate) fn mining_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.is_vdf_mining_enabled)
    }

    pub fn set_canonical_step(&mut self, global_canonical_step: u64) {
        self.global_step_from_the_latest_canonical_block = global_canonical_step;
        self.minimum_step_to_keep = global_canonical_step.saturating_sub(self.capacity as u64);
    }

    pub fn canonical_step(&self) -> u64 {
        self.global_step_from_the_latest_canonical_block
    }

    pub fn get_last_step_and_seed(&self) -> (u64, Seed) {
        (
            self.current_step(),
            self.seeds
                .back()
                .cloned()
                .expect("To have at least the genesis step to be inserted"),
        )
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn store_step(&mut self, seed: Seed, global_step: u64) -> u64 {
        self.store_step_chained(seed, None, true, global_step)
    }

    /// Returns the inclusive `(first_step, last_step)` window currently held in
    /// `self.seeds`, or `None` when the buffer is empty.
    pub(crate) fn stored_window_bounds(&self) -> Option<(u64, u64)> {
        let stored_len = self.seeds.len() as u64;
        let stored_last = self.current_step();
        if stored_len == 0 || stored_last == 0 {
            return None;
        }
        let stored_first = stored_last.saturating_sub(stored_len) + 1;
        Some((stored_first, stored_last))
    }

    /// Upper bound on retained seeds: a full `capacity` behind the canonical tip
    /// plus up to `capacity` free-run steps ahead of it. Prevents unbounded
    /// growth when free-run advances indefinitely on a stalled canonical tip.
    fn max_retained_seeds(&self) -> usize {
        self.capacity.saturating_mul(2).max(1)
    }

    /// Appends `seed` at `global_step` when contiguous (`current + 1 == global_step`).
    ///
    /// When `expected_prev_seed` is `Some(prev)` and `current > 0`, refuses to
    /// append unless `self.seeds.back().map(|s| s.0) == Some(prev)`. This
    /// preserves the invariant that adjacent entries in the buffer chain from one
    /// another (a competing fork's fast-forward batch can never splice onto a
    /// different branch's tail and later satisfy the `#1807` predecessor check).
    ///
    /// When `verified` is `false` (trusted-sync import without local hashing),
    /// raises `unverified_until_step` so full VDF verification recomputes any
    /// batch overlapping unverified entries.
    pub fn store_step_chained(
        &mut self,
        seed: Seed,
        expected_prev_seed: Option<H256>,
        verified: bool,
        global_step: u64,
    ) -> u64 {
        let current = self.current_step();
        if current >= global_step {
            return current;
        }
        if current + 1 != global_step {
            // Gap path: previously panicked, now log and no-op so the VDF
            // loop catches up via normal stepping. Callers detect the no-op
            // by observing the returned step == self.current_step().
            //
            // pop_front MUST stay in the sequential branch below — a stale
            // pop_front here silently shrinks the seed buffer on every gap
            // until `get_last_step_and_seed` panics on an empty deque.
            error!(
                current = current,
                proposed = global_step,
                gap = global_step.saturating_sub(current + 1),
                "VDF state would have a gap; ignoring step (VDF will catch up via normal stepping)"
            );
            return current;
        }
        if let Some(expected_prev) = expected_prev_seed
            && current > 0
            && self.seeds.back().map(|s| s.0) != Some(expected_prev)
        {
            tracing::warn!(
                current = current,
                proposed = global_step,
                expected_prev = ?expected_prev,
                actual_tail = ?self.seeds.back().map(|s| s.0),
                "Refusing cross-branch VDF fast-forward step: predecessor does not match local buffer tail"
            );
            return current;
        }
        // Keep every step from `minimum_step_to_keep` through `global_step` up to
        // `max_retained_seeds()` so normal free-run preserves full canonical lookback
        // while a prolonged canonical-tip stall cannot grow `seeds` without bound.
        let vdf_depth = usize::try_from(global_step.saturating_sub(self.minimum_step_to_keep))
            .unwrap_or(usize::MAX)
            .min(self.max_retained_seeds());
        while self.seeds.len() >= vdf_depth {
            self.seeds.pop_front();
        }
        self.seeds.push_back(seed);
        if !verified {
            self.unverified_until_step = self.unverified_until_step.max(global_step);
        }
        self.global_step.store(current + 1, Ordering::Relaxed);
        global_step
    }

    /// Get steps in the given global steps numbers Interval
    pub fn get_steps(&self, i: Interval<u64>) -> eyre::Result<H256List> {
        let Some((first_global_step, last_global_step)) = self.stored_window_bounds() else {
            return Err(eyre::eyre!("No steps stored!"));
        };

        if !ii(first_global_step, last_global_step).contains_interval(&i) {
            return Err(eyre::eyre!(
                "Unavailable requested range ({}..={}). Stored steps range is ({}..={})",
                i.start(),
                i.end(),
                first_global_step,
                last_global_step
            ));
        }

        let start: usize = (i.start() - first_global_step).try_into()?;
        let end: usize = (i.end() - first_global_step).try_into()?;

        Ok(H256List(
            self.seeds
                .range(start..=end)
                .map(|seed| seed.0)
                .collect::<Vec<H256>>(),
        ))
    }

    /// Replace the seed buffer with `corrected`; leave the step counter untouched.
    /// Seeds must end at the current step (`get_steps` maps by counter).
    pub fn reanchor_seeds(&mut self, corrected: VecDeque<Seed>) {
        let current = self.current_step();
        let canonical = self.global_step_from_the_latest_canonical_block;
        self.reanchor_seeds_to(corrected, current, canonical);
    }

    /// Replace the seed buffer with `corrected`, ending at `target_step` with
    /// canonical tip at `canonical_step`.
    /// `target_step` must never move `global_step` backwards; when a reorg
    /// adopts a competing branch whose tip is ahead of `current_step()`, this
    /// advances the counter monotonically to `target_step`. Retains every step
    /// from `canonical_step - capacity` through `target_step` so long free-run
    /// tails past `canonical_step` are preserved just like `store_step_chained`.
    ///
    /// Conservatively raises `unverified_until_step` to `canonical_step` so
    /// canonical header steps reloaded from `BlockTree`/DB (which may include
    /// trusted-sync blocks) are never reused by the full-validation fast path
    /// without local hashing, while any locally recomputed tail above
    /// `canonical_step` remains eligible.
    pub fn reanchor_seeds_to(
        &mut self,
        corrected: VecDeque<Seed>,
        target_step: u64,
        canonical_step: u64,
    ) {
        self.reanchor_seeds_to_with_provenance(corrected, target_step, canonical_step, true);
    }

    /// Same as [`Self::reanchor_seeds_to`], allowing in-place free-run repairs
    /// (whose prefix comes from `self.seeds` itself and whose tail was hashed
    /// locally) to keep the existing `unverified_until_step` watermark.
    pub fn reanchor_seeds_to_with_provenance(
        &mut self,
        corrected: VecDeque<Seed>,
        target_step: u64,
        canonical_step: u64,
        mark_canonical_unverified: bool,
    ) {
        assert!(
            !corrected.is_empty(),
            "reanchor_seeds requires a non-empty canonical window"
        );
        let current = self.current_step();
        assert!(
            target_step >= current,
            "reanchor_seeds must never move global_step backwards (current={current}, target={target_step})"
        );
        let capacity = u64::try_from(self.capacity).expect("VDF capacity must fit in u64");
        let max_retained =
            u64::try_from(self.max_retained_seeds()).expect("max retained seeds must fit in u64");
        self.global_step_from_the_latest_canonical_block = canonical_step;
        self.minimum_step_to_keep = canonical_step.saturating_sub(capacity);
        let retained = target_step
            .saturating_sub(self.minimum_step_to_keep)
            .min(max_retained);
        self.seeds = corrected;
        while self.seeds.len() as u64 > retained {
            self.seeds.pop_front();
        }
        if mark_canonical_unverified {
            self.unverified_until_step = self.unverified_until_step.max(canonical_step);
        }
        if target_step > current {
            self.global_step.store(target_step, Ordering::Relaxed);
        }
    }

    pub(crate) fn matches_local_overlap_inner(
        &self,
        prev_output: H256,
        first_step_number: u64,
        steps: &[H256],
        require_contiguous: bool,
    ) -> bool {
        let Some((stored_first, stored_last)) = self.stored_window_bounds() else {
            return true;
        };

        let prev_output_step_number = first_step_number.saturating_sub(1);
        if require_contiguous && prev_output_step_number > stored_last {
            return false;
        }

        if prev_output_step_number >= stored_first && prev_output_step_number <= stored_last {
            let idx = (prev_output_step_number - stored_first) as usize;
            if self.seeds[idx].0 != prev_output {
                return false;
            }
        }

        if let Some(last_step) = steps
            .len()
            .checked_sub(1)
            .and_then(|d| first_step_number.checked_add(d as u64))
        {
            let overlap_start = first_step_number.max(stored_first);
            let overlap_end = last_step.min(stored_last);
            if overlap_start <= overlap_end {
                for step_num in overlap_start..=overlap_end {
                    let buf_idx = (step_num - stored_first) as usize;
                    let block_idx = (step_num - first_step_number) as usize;
                    if self.seeds[buf_idx].0 != steps[block_idx] {
                        return false;
                    }
                }
            }
        }

        true
    }
}

pub type AtomicVdfState = Arc<RwLock<VdfState>>;

/// Read-only handle: lock-free `current_step` / mining flag; no writable escape
/// in production (`test_set_step` is feature-gated).
///
/// ```compile_fail
/// use irys_vdf::state::{VdfState, VdfStateReadonly};
/// use std::sync::atomic::AtomicBool;
/// use std::sync::{Arc, RwLock};
///
/// let mining = Arc::new(AtomicBool::new(false));
/// let state = Arc::new(RwLock::new(VdfState::new(0, 0, mining)));
/// let handle = VdfStateReadonly::new(state);
/// let _writable = handle.into_inner_cloned();
/// ```
#[derive(Debug, Clone)]
pub struct VdfStateReadonly {
    state: AtomicVdfState,
    global_step: AtomicVdfStepNumber,
    is_vdf_mining_enabled: Arc<AtomicBool>,
}

impl VdfStateReadonly {
    pub fn new(state: AtomicVdfState) -> Self {
        let (global_step, is_vdf_mining_enabled) = {
            let guard = state
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (guard.step_counter(), guard.mining_flag())
        };
        Self {
            state,
            global_step,
            is_vdf_mining_enabled,
        }
    }

    /// Lock-free current global step (reads the owned atomic).
    pub fn current_step(&self) -> u64 {
        self.global_step.load(Ordering::Relaxed)
    }

    /// Lock-free mining-enabled read (reads the owned flag).
    pub fn is_mining_enabled(&self) -> bool {
        self.is_vdf_mining_enabled.load(Ordering::Relaxed)
    }

    /// Read the seed buffer; recovers a poisoned lock instead of panicking.
    pub fn read(&self) -> RwLockReadGuard<'_, VdfState> {
        self.state.read().unwrap_or_else(|poisoned| {
            tracing::error!(
                "VDF state RwLock poisoned by a prior writer panic; \
                 recovering inner guard for read-only access. The node \
                 should be restarted once the lifecycle observes the \
                 controlled-shutdown signal."
            );
            poisoned.into_inner()
        })
    }

    /// Get steps in the given global steps numbers Interval
    pub fn get_steps(&self, i: Interval<u64>) -> eyre::Result<H256List> {
        self.read().get_steps(i)
    }

    /// Get a specific step by step number
    pub fn get_step(&self, step_number: u64) -> eyre::Result<H256> {
        self.get_steps(ii(step_number, step_number))?
            .0
            .first()
            .copied()
            .ok_or(eyre!("Step not found"))
    }

    /// Returns `true` if every step in `[first_step_number - 1 ..= last_step]`
    /// that is currently stored in the local VDF buffer matches `(prev_output, steps)`.
    ///
    /// Use [`Self::matches_local_overlap_contiguous`] for a block's initial batch
    /// (where `first_step_number - 1` must already be present in a non-empty buffer
    /// so `store_step_chained` will not reject the batch as a gap), and this
    /// method for subsequent in-flight batches whose predecessor was already
    /// enqueued to fast-forward.
    pub fn matches_local_overlap(
        &self,
        prev_output: H256,
        first_step_number: u64,
        steps: &[H256],
    ) -> bool {
        self.matches_local_overlap_inner(prev_output, first_step_number, steps, false)
    }

    /// Like [`Self::matches_local_overlap`], and additionally requires that when
    /// the local buffer is non-empty it has already reached
    /// `first_step_number - 1` (preventing a block on a competing branch whose
    /// parent skipped fast-forward from attempting a non-contiguous gap push).
    pub fn matches_local_overlap_contiguous(
        &self,
        prev_output: H256,
        first_step_number: u64,
        steps: &[H256],
    ) -> bool {
        self.matches_local_overlap_inner(prev_output, first_step_number, steps, true)
    }

    fn matches_local_overlap_inner(
        &self,
        prev_output: H256,
        first_step_number: u64,
        steps: &[H256],
        require_contiguous: bool,
    ) -> bool {
        self.read().matches_local_overlap_inner(
            prev_output,
            first_step_number,
            steps,
            require_contiguous,
        )
    }

    /// Highest global step imported without local VDF hashing (trusted sync,
    /// disk bootstrap, or canonical header re-anchor).
    pub fn unverified_until_step(&self) -> u64 {
        self.read().unverified_until_step
    }

    /// Atomically verify that `min_verified_start` lies strictly above
    /// `unverified_until_step` and read `range` under a single read lock.
    /// Returns `None` if `min_verified_start <= unverified_until_step` so the
    /// caller falls back to full recomputation without a TOCTOU window.
    pub fn get_verified_steps(
        &self,
        range: Interval<u64>,
        min_verified_start: u64,
    ) -> Option<eyre::Result<H256List>> {
        let guard = self.read();
        if min_verified_start <= guard.unverified_until_step {
            return None;
        }
        Some(guard.get_steps(range))
    }

    /// Wait until `desired_step_number`, or cancel / progress stall.
    pub async fn wait_for_step(
        &self,
        desired_step_number: u64,
        cancel: Arc<AtomicU8>,
        progress_timeout: std::time::Duration,
    ) -> eyre::Result<()> {
        self.wait_for_step_inner(
            desired_step_number,
            cancel,
            progress_timeout,
            None,
            None,
            None,
        )
        .await
    }

    /// Like [`Self::wait_for_step`], but holds the stall timer open while the
    /// buffer is suspect (heal freezes the counter). Does not abort on generation change.
    pub async fn wait_for_step_or_suspect(
        &self,
        desired_step_number: u64,
        cancel: Arc<AtomicU8>,
        progress_timeout: std::time::Duration,
        signals: &ReanchorSignals,
    ) -> eyre::Result<()> {
        self.wait_for_step_inner(
            desired_step_number,
            cancel,
            progress_timeout,
            Some(signals),
            None,
            None,
        )
        .await
    }

    /// Like [`Self::wait_for_step`], aborting with [`VdfReanchorGenerationChanged`]
    /// when generation moves past `captured_generation` (FF catch-up requeue path),
    /// and re-checking that the local VDF buffer still agrees with
    /// `(prev_output, first_step_number, steps)` whenever the step counter advances
    /// (and before declaring a stall).
    ///
    /// Prevents a TOCTOU stall/panic in `WaitFinalCatchUp` when `run_vdf`
    /// steps onto a competing branch after fast-forward steps were enqueued and
    /// `store_step_chained` refuses to splice them onto the diverged tail.
    #[expect(
        clippy::too_many_arguments,
        reason = "wait parameters plus captured generation and branch-overlap slice"
    )]
    pub async fn wait_for_step_or_reanchor_on_branch(
        &self,
        desired_step_number: u64,
        cancel: Arc<AtomicU8>,
        progress_timeout: std::time::Duration,
        signals: &ReanchorSignals,
        captured_generation: u64,
        prev_output: H256,
        first_step_number: u64,
        steps: &[H256],
    ) -> eyre::Result<()> {
        self.wait_for_step_inner(
            desired_step_number,
            cancel,
            progress_timeout,
            Some(signals),
            Some(captured_generation),
            Some((prev_output, first_step_number, steps)),
        )
        .await
    }

    async fn wait_for_step_inner(
        &self,
        desired_step_number: u64,
        cancel: Arc<AtomicU8>,
        progress_timeout: std::time::Duration,
        signals: Option<&ReanchorSignals>,
        captured_generation: Option<u64>,
        branch_overlap: Option<(H256, u64, &[H256])>,
    ) -> eyre::Result<()> {
        use tokio::time::Instant;

        let retries_per_second = 20;
        let mut last_observed_step = self.current_step();
        let mut last_overlap_checked_step = u64::MAX;
        let mut last_progress_at = Instant::now();
        let mut attempts = 0_u32;

        loop {
            if cancel.load(Ordering::Relaxed) == CancelEnum::Cancelled as u8 {
                warn!(
                    vdf.desired_step = desired_step_number,
                    vdf.current_step = last_observed_step,
                    "VDF wait cancelled"
                );
                return Err(WaitForStepError::Cancelled.into());
            }

            // Checked before the success return: a generation change means the
            // steps this waiter depends on were validated against a pre-heal
            // buffer, so the whole task must requeue and revalidate — even if
            // the counter has meanwhile reached the desired step. Only the
            // generation-aware callers pass `captured_generation`.
            if let (Some(signals), Some(captured)) = (signals, captured_generation) {
                let current = signals.generation();
                if current != captured {
                    warn!(
                        vdf.desired_step = desired_step_number,
                        vdf.captured_generation = captured,
                        vdf.current_generation = current,
                        "VDF wait aborted: a re-anchor heal applied mid-validation"
                    );
                    return Err(VdfReanchorGenerationChanged { captured, current }.into());
                }
            }

            let current_step = self.current_step();

            if let Some((prev_output, first_step_number, steps)) = branch_overlap
                && current_step != last_overlap_checked_step
            {
                last_overlap_checked_step = current_step;
                if !self.matches_local_overlap_contiguous(prev_output, first_step_number, steps) {
                    debug!(
                        vdf.desired_step = desired_step_number,
                        vdf.current_step = current_step,
                        "Local VDF buffer diverged onto a competing branch during catch-up wait; exiting wait cleanly"
                    );
                    return Ok(());
                }
            }

            if current_step >= desired_step_number {
                debug!(vdf.desired_step = desired_step_number, "VDF step available");
                return Ok(());
            }

            // While suspect or recomputing, counter freeze is expected (heal in progress).
            let advanced = current_step > last_observed_step;
            if advanced {
                last_observed_step = current_step;
            }
            let heal_in_progress = signals.is_some_and(|signals| {
                signals.is_buffer_suspect() || signals.is_recompute_in_progress()
            });
            if advanced || heal_in_progress {
                last_progress_at = Instant::now();
            } else if last_progress_at.elapsed() >= progress_timeout {
                if let Some((prev_output, first_step_number, steps)) = branch_overlap
                    && !self.matches_local_overlap_contiguous(prev_output, first_step_number, steps)
                {
                    debug!(
                        vdf.desired_step = desired_step_number,
                        vdf.current_step = current_step,
                        "Local VDF buffer diverged onto a competing branch before stall timeout; exiting wait cleanly"
                    );
                    return Ok(());
                }
                return Err(WaitForStepError::Stalled {
                    progress_timeout,
                    current: current_step,
                    desired: desired_step_number,
                }
                .into());
            }

            if attempts.is_multiple_of(retries_per_second) {
                debug!(
                    vdf.desired_step = desired_step_number,
                    vdf.current_step = current_step,
                    "Waiting for VDF step"
                );
            }
            attempts = attempts.wrapping_add(1);
            sleep(Duration::from_millis(1000 / retries_per_second as u64)).await;
        }
    }
}

/// TEST-ONLY mutation handle. Gated behind `test` (in-crate) and the
/// `test-utils` feature (so downstream crates' tests — e.g. `irys-p2p` — can
/// enable it as a dev-dependency feature). It replaces the removed
/// `into_inner_cloned` writable escape: it can push the step counter forward
/// WITHOUT handing back the writable `Arc<RwLock<_>>`, so the read-only
/// contract holds in production builds.
#[cfg(any(test, feature = "test-utils"))]
impl VdfStateReadonly {
    /// Force the global step counter to `step` (lock-free). Mirrors the legacy
    /// `into_inner_cloned().write().global_step = step` stub.
    pub fn test_set_step(&self, step: u64) {
        self.global_step.store(step, Ordering::Relaxed);
    }
}

/// Mining enable/disable handle (shared `AtomicBool` with `VdfState`).
#[derive(Debug, Clone)]
pub struct VdfController {
    is_vdf_mining_enabled: Arc<AtomicBool>,
}

impl VdfController {
    pub fn new(flag: &Arc<AtomicBool>) -> Self {
        Self {
            is_vdf_mining_enabled: Arc::clone(flag),
        }
    }

    pub fn start(&self) {
        self.is_vdf_mining_enabled.store(true, Ordering::Relaxed);
    }

    pub fn stop(&self) {
        self.is_vdf_mining_enabled.store(false, Ordering::Relaxed);
    }

    pub fn set_enabled(&self, enabled: bool) {
        self.is_vdf_mining_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_enabled(&self) -> bool {
        self.is_vdf_mining_enabled.load(Ordering::Relaxed)
    }

    pub fn swap_enabled(&self, new: bool) -> bool {
        self.is_vdf_mining_enabled.swap(new, Ordering::Relaxed)
    }

    /// CAS for chain-sync pause/restore so concurrent enables are not clobbered.
    pub fn compare_exchange_enabled(&self, current: bool, new: bool) -> Result<bool, bool> {
        self.is_vdf_mining_enabled.compare_exchange(
            current,
            new,
            Ordering::Relaxed,
            Ordering::Relaxed,
        )
    }
}

/// Bootstrap seed window: contiguous `first_step..=global_step`, oldest→newest.
/// May hold up to `capacity + 1` seeds (legacy genesis prepend).
#[derive(Debug, Clone)]
pub struct VdfBootstrap {
    pub global_step: u64,
    pub first_step: u64,
    pub ordered_seeds: VecDeque<Seed>,
}

/// Seed history for VDF startup (implemented in `irys-chain`).
pub trait VdfSeedSource {
    fn vdf_bootstrap(&self, capacity: usize) -> VdfBootstrap;
}

pub fn create_state(
    seed_source: &dyn VdfSeedSource,
    is_vdf_mining_enabled: Arc<AtomicBool>,
    config: &Config,
) -> VdfState {
    let capacity = calc_capacity(config);
    let VdfBootstrap {
        global_step,
        first_step,
        ordered_seeds,
    } = seed_source.vdf_bootstrap(capacity);
    // Enforce the VdfBootstrap contract in release builds too: a corrupt or buggy
    // VdfSeedSource must fail fast at startup rather than silently initialize a
    // non-contiguous or empty seed window (consensus-critical).
    assert!(
        !ordered_seeds.is_empty(),
        "VdfBootstrap must contain at least one seed"
    );
    let seed_count =
        u64::try_from(ordered_seeds.len()).expect("VdfBootstrap seed count must fit in u64");
    // The legitimate maximum window is `capacity + 1` (the genesis-anchor edge
    // case in the seed-replay walk); a larger deque from a buggy source would
    // persist through `store_step`'s pop-one/push-one and corrupt consensus state.
    assert!(
        ordered_seeds.len() <= capacity.saturating_add(1),
        "VdfBootstrap seed window exceeds capacity + genesis anchor"
    );
    let capacity_u64 = u64::try_from(capacity).expect("VDF capacity must fit in u64");
    let expected_first_step = global_step
        .checked_sub(seed_count.saturating_sub(1))
        .expect("VdfBootstrap contains more seeds than global_step can anchor");
    // One-based genesis contract: a valid window anchors at step 1 or later, so a
    // step-zero bootstrap is a corrupt seed source, not a legitimate genesis.
    assert!(expected_first_step >= 1, "VdfBootstrap one-based contract");
    assert_eq!(
        first_step, expected_first_step,
        "VdfBootstrap contiguity contract"
    );

    info!(
        "Initializing vdf service from seed source at step number {}",
        global_step
    );

    VdfState {
        global_step: Arc::new(AtomicU64::new(global_step)),
        global_step_from_the_latest_canonical_block: global_step,
        minimum_step_to_keep: global_step.saturating_sub(capacity_u64),
        seeds: ordered_seeds,
        capacity,
        is_vdf_mining_enabled,
        // Restored seeds come from block headers on disk (which may include
        // trusted-sync blocks) without local hashing in this process.
        unverified_until_step: global_step,
    }
}

/// return the larger of max_allowed_vdf_fork_steps or num_recall_ranges_in_partition()
/// num_recall_ranges_in_partition() ensures the capacity of VecDeqeue is large enough for the partition.
/// max_allowed_vdf_fork_steps of 60k allows for forks. VDF capacity limits the depth at which a fork can happen. If the fork happens out of the VDF range, the node cannot validate it.
#[tracing::instrument(level = "trace", skip_all)]
pub fn calc_capacity(config: &Config) -> usize {
    let capacity_from_config: u64 = num_recall_ranges_in_partition(&config.consensus);

    let max_allowed_vdf_fork_steps = config.vdf.max_allowed_vdf_fork_steps;

    let capacity = if capacity_from_config < max_allowed_vdf_fork_steps {
        warn!(
            "capacity in config: {} set too low. Overridden with {}",
            capacity_from_config, max_allowed_vdf_fork_steps
        );
        max_allowed_vdf_fork_steps
    } else {
        capacity_from_config
    };

    capacity.try_into().expect("expected u64 to cast to u32")
}

#[repr(u8)]
#[derive(Debug, Copy, Clone)]
pub enum CancelEnum {
    Continue = 0,
    InvalidStep = 1,
    Cancelled = 2,
}

/// Returns the raw (pre-reset) predecessor seed for the batch starting at
/// `batch_start_index` inside `vdf_info.steps`. Shared by both batch
/// verification (`vdf_step_batch_is_valid`) and fast-forward stamping
/// (`ensure_vdf_is_valid`) so both paths agree on the exact predecessor.
pub fn batch_prev_seed(vdf_info: &VDFLimiterInfo, batch_start_index: usize) -> H256 {
    if batch_start_index == 0 {
        vdf_info.prev_output
    } else {
        vdf_info.steps[batch_start_index - 1]
    }
}

/// Validate the steps from the `nonce_info` to see if they are valid.
/// Verifies each step in parallel across as many cores as are available.
pub fn vdf_step_batch_is_valid(
    pool: &rayon::ThreadPool,
    vdf_info: &VDFLimiterInfo,
    config: &VdfConfig,
    vdf_steps_guard: &VdfStateReadonly,
    batch_range: Range<usize>,
    verify_last_step_checkpoints: bool,
    cancel: Arc<AtomicU8>,
) -> eyre::Result<()> {
    if batch_range.start >= batch_range.end {
        bail!("VDF batch range must be non-empty");
    }
    if batch_range.end > vdf_info.steps.len() {
        bail!(
            "VDF batch range {:?} exceeds {} available steps",
            batch_range,
            vdf_info.steps.len()
        );
    }

    let batch_steps = &vdf_info.steps.0[batch_range.clone()];
    let batch_start_step_number = vdf_info.first_step_number() + batch_range.start as u64;
    if batch_start_step_number == 0 {
        bail!("VDF batch start step number must be greater than 0");
    }
    let batch_end_step_number = batch_start_step_number + batch_steps.len() as u64 - 1;
    let previous_seed = batch_prev_seed(vdf_info, batch_range.start);

    // Fast-path: if the local buffer holds both the immediate predecessor step
    // (`previous_seed`) and the entire batch in one contiguous range, AND every
    // transition in the batch was locally verified (strictly past any trusted-sync
    // unverified watermark), AND no VDF reset boundary falls inside the batch
    // (where `vdf_info.seed` is mixed in), the buffer already proves every step
    // in `batch_steps` is the deterministic SHA256 chain from `previous_seed`.
    // Requiring `buffer[start - 1] == previous_seed` and `!contains_reset`
    // prevents a fork block from copying canonical steps without chaining from
    // its own `prev_output` / `seed`.
    let contains_reset = (batch_start_step_number - 1..batch_end_step_number)
        .any(|prev_step| prev_step > 0 && prev_step.is_multiple_of(config.reset_frequency as u64));

    if batch_start_step_number >= 2
        && !contains_reset
        && let Some(verified_steps) = vdf_steps_guard.get_verified_steps(
            ii(batch_start_step_number - 1, batch_end_step_number),
            batch_start_step_number,
        )
    {
        match verified_steps {
            Ok(steps) => {
                tracing::debug!(
                    vdf.batch_start = batch_start_step_number,
                    vdf.batch_end = batch_end_step_number,
                    "Validating VDF steps from VdfStepsReadGuard!"
                );
                if steps.0.first() == Some(&previous_seed) && &steps.0[1..] == batch_steps {
                    // Checkpoints already proven in prevalidate; do not re-hash here.
                    return Ok(());
                }

                // Mismatch (predecessor seed or batch steps): recompute from the block
                // (buffer may belong to another fork or be poisoned by a cross-boundary reorg).
                tracing::debug!(
                    vdf.batch_start = batch_start_step_number,
                    vdf.batch_end = batch_end_step_number,
                    "Local VDF buffer disagrees with the block's seed or claimed steps; recomputing from the block's own seed"
                );
            }
            Err(err) => tracing::debug!(
                vdf.batch_start = batch_start_step_number,
                vdf.batch_end = batch_end_step_number,
                "Unable to get full steps range from VdfStepsReadGuard: {:?} so calculating vdf batch for validation",
                err.to_string()
            ),
        }
    }

    if cancel.load(Ordering::Relaxed) == CancelEnum::Cancelled as u8 {
        bail!("Cancelled");
    }

    // Only the thread for the last index ever writes here, so `OnceLock`
    // captures the value without locking or an `Arc`.
    let computed_last_checkpoints: OnceLock<H256List> = OnceLock::new();
    let last_index = batch_steps.len() - 1;

    // The salt and starting seed for recomputing step `i` of the batch.
    let step_input = |i: usize| -> (U256, H256) {
        let previous_step_number = batch_start_step_number - 1 + i as u64;
        let salt = U256::from(step_number_to_salt_number(config, previous_step_number));
        let mut seed = if i == 0 {
            previous_seed
        } else {
            batch_steps[i - 1]
        };
        if previous_step_number > 0
            && previous_step_number.is_multiple_of(config.reset_frequency as u64)
        {
            info!(
                "Applying reset seed {:?} to step number {}",
                vdf_info.seed, previous_step_number
            );
            seed = apply_reset_seed(seed, vdf_info.seed);
        }
        (salt, seed)
    };

    // Checks the recomputed step `i` against the block.
    let check_step = |i: usize, seed: H256, checkpoints: Vec<H256>| -> eyre::Result<()> {
        let previous_step_number = batch_start_step_number - 1 + i as u64;
        if seed != batch_steps[i] {
            // Unconditional store: a real validation finding takes priority
            // over any concurrent `Cancelled` state. The block is invalid
            // regardless of whether shutdown/preemption also asked us to
            // stop — cancellation is a coordination signal and must never
            // be allowed to mask a deterministic protocol violation.
            cancel.store(CancelEnum::InvalidStep as u8, Ordering::Relaxed);
            return Err(eyre!(
                "VDF step {} is invalid! Expected: {:?}, got: {:?}",
                previous_step_number,
                batch_steps[i],
                seed
            ));
        }

        if verify_last_step_checkpoints && i == last_index {
            // Infallible: only one thread reaches this branch.
            let _ = computed_last_checkpoints.set(H256List(checkpoints));
        }

        Ok(())
    };

    let num_checkpoints = config.num_checkpoints_in_vdf_step;
    let num_iterations = config.num_iterations_per_checkpoint();
    // Each step is an independent chain; once there are more steps than
    // threads, two steps per task interleave on the SHA unit.
    let steps_per_task = if crate::interleave_chains(pool, batch_steps.len()) {
        2
    } else {
        1
    };
    pool.install(|| {
        (0..batch_steps.len().div_ceil(steps_per_task))
            .into_par_iter()
            .try_for_each(|task_idx| {
                let cancel_state = cancel.load(Ordering::Relaxed);
                if cancel_state == CancelEnum::InvalidStep as u8 {
                    return Err(eyre!(
                        "One of the previous threads found a mismatch, stopping further calculations"
                    ));
                }
                if cancel_state == CancelEnum::Cancelled as u8 {
                    bail!("Cancelled");
                }

                let i = task_idx * steps_per_task;
                let (salt, mut seed) = step_input(i);
                let mut checkpoints = vec![H256::default(); num_checkpoints];
                if steps_per_task == 2 && i + 1 < batch_steps.len() {
                    let (next_salt, mut next_seed) = step_input(i + 1);
                    let mut next_checkpoints = vec![H256::default(); num_checkpoints];
                    vdf_sha_pair(
                        [salt, next_salt],
                        [&mut seed, &mut next_seed],
                        num_checkpoints,
                        num_iterations,
                        [&mut checkpoints, &mut next_checkpoints],
                    );
                    check_step(i, seed, checkpoints)?;
                    check_step(i + 1, next_seed, next_checkpoints)
                } else {
                    vdf_sha(
                        salt,
                        &mut seed,
                        num_checkpoints,
                        num_iterations,
                        &mut checkpoints,
                    );
                    check_step(i, seed, checkpoints)
                }
            })
    })?;

    if verify_last_step_checkpoints {
        match computed_last_checkpoints.get() {
            Some(cks) if cks == &vdf_info.last_step_checkpoints => {}
            Some(cks) => {
                warn_mismatches(cks, &vdf_info.last_step_checkpoints);
                return Err(eyre!("VDF last step checkpoints are invalid!"));
            }
            None => return Err(eyre!("VDF last step checkpoints are invalid!")),
        }
    }

    Ok(())
}

/// Validate the steps from the `nonce_info` to see if they are valid.
/// Verifies each step in parallel across as many cores as are available.
pub fn vdf_steps_are_valid(
    pool: &rayon::ThreadPool,
    vdf_info: &VDFLimiterInfo,
    config: &VdfConfig,
    vdf_steps_guard: &VdfStateReadonly,
    cancel: Arc<AtomicU8>, // fun fact: AtomicBool is the same thing as AtomicU8 (UnsafeCell around a u8)
                           // but we use AtomicU8 to signal *why* we need to stop (cancellation vs actual error)
) -> eyre::Result<()> {
    info!(
        "Checking seed {:?} reset_seed {:?}",
        vdf_info.prev_output, vdf_info.seed
    );
    vdf_step_batch_is_valid(
        pool,
        vdf_info,
        config,
        vdf_steps_guard,
        0..vdf_info.steps.len(),
        true,
        cancel,
    )
}

pub mod test_helpers {
    use super::*;

    use std::sync::RwLock;

    pub fn mocked_vdf_service(config: &Config) -> AtomicVdfState {
        let is_vdf_mining_enabled = Arc::new(AtomicBool::new(false));
        let capacity = calc_capacity(config);

        let state = VdfState {
            global_step: Arc::new(AtomicU64::new(0)),
            global_step_from_the_latest_canonical_block: 0,
            minimum_step_to_keep: 0,
            capacity,
            seeds: VecDeque::default(),
            is_vdf_mining_enabled,
            unverified_until_step: 0,
        };
        Arc::new(RwLock::new(state))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::{Config, H256List, NodeConfig, VDFLimiterInfo};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::Duration;

    #[tokio::test]
    async fn test_mid_execution_cancellation() {
        // Create node config and extract VDF config
        let mut node_config = NodeConfig::testing();
        // Set moderately high computational cost for longer computation
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 5_000_000; // Moderately high difficulty
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 10;
        // Reset on every step, so each validation task logs "Applying reset
        // seed" from `step_input` after its cancel check and before it hashes.
        // `HoldStartedTask` uses that event to synchronise with a running task.
        node_config.consensus.get_mut().vdf.reset_frequency = 1;

        let config = Config::new_with_random_peer_id(node_config.clone());
        let vdf_config = config.vdf.clone();

        // Generate fewer steps but with much higher computational cost each
        let num_steps = 10; // Fewer steps but each takes longer
        let mut steps = Vec::new();

        // Generate initial seed
        let mut seed = H256::from_low_u64_be(42);

        println!("Generating {} VDF steps for test...", num_steps);
        for i in 0..num_steps {
            // Apply reset seed if needed
            if i > 0 && i % vdf_config.reset_frequency == 0 {
                seed = apply_reset_seed(seed, H256::from_low_u64_be(1337));
            }

            // Calculate next step
            let salt = U256::from(step_number_to_salt_number(&vdf_config, i as u64));
            let mut checkpoints = vec![H256::default(); vdf_config.num_checkpoints_in_vdf_step];

            vdf_sha(
                salt,
                &mut seed,
                vdf_config.num_checkpoints_in_vdf_step,
                vdf_config.num_iterations_per_checkpoint(),
                &mut checkpoints,
            );

            steps.push(seed);
        }

        // Create VDF state WITHOUT the steps we're going to validate
        // This forces vdf_steps_are_valid to actually compute them
        let vdf_state = Arc::new(RwLock::new(VdfState {
            global_step: Arc::new(AtomicU64::new(0)), // Start at 0, not at num_steps
            global_step_from_the_latest_canonical_block: 0,
            minimum_step_to_keep: 0,
            capacity: 1000,
            seeds: {
                let mut seeds = VecDeque::new();
                // Only store the initial seed (step 0)
                seeds.push_back(Seed(H256::from_low_u64_be(42)));
                seeds
            },
            is_vdf_mining_enabled: Arc::new(AtomicBool::new(false)),
            unverified_until_step: 0,
        }));

        // Create VDFLimiterInfo with our generated steps
        let vdf_info = VDFLimiterInfo {
            output: steps.last().copied().unwrap_or(H256::from_low_u64_be(42)), // Last step output
            global_step_number: num_steps as u64,
            seed: H256::from_low_u64_be(1337),      // Reset seed
            next_seed: H256::from_low_u64_be(1338), // Next reset seed
            prev_output: H256::from_low_u64_be(42), // Initial seed
            last_step_checkpoints: H256List(vec![
                H256::default();
                vdf_config.num_checkpoints_in_vdf_step
            ]),
            steps: H256List(steps.clone()),
            vdf_difficulty: Some(vdf_config.sha_1s_difficulty),
            next_vdf_difficulty: Some(vdf_config.sha_1s_difficulty),
        };

        // Create cancel signal
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        let cancel_clone = Arc::clone(&cancel);

        // Create thread pool with limited threads. Only its worker threads get
        // the subscriber, so only validation tasks signal.
        let (task_started_tx, mut task_started_rx) = tokio::sync::mpsc::unbounded_channel();
        let worker_subscriber = tracing::Dispatch::new(HoldStartedTask {
            task_started: task_started_tx,
            cancel: Arc::clone(&cancel),
        });
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .start_handler(move |_| {
                // The guard must live as long as the worker thread.
                std::mem::forget(tracing::dispatcher::set_default(&worker_subscriber));
            })
            .build()
            .expect("Failed to build thread pool");

        // Create VdfStateReadonly wrapper
        let vdf_state_readonly = VdfStateReadonly::new(Arc::clone(&vdf_state));

        // Spawn validation task
        let validation_handle = tokio::task::spawn_blocking(move || {
            vdf_steps_are_valid(
                &pool,
                &vdf_info,
                &vdf_config,
                &vdf_state_readonly,
                cancel_clone,
            )
        });

        // Wait until a validation task has passed its cancel check.
        let task_started =
            tokio::time::timeout(Duration::from_secs(60), task_started_rx.recv()).await;

        // Set cancellation signal. Also set it when the wait failed: a task
        // that starts later would otherwise wait in `HoldStartedTask` forever,
        // and the runtime shutdown after the panic below waits for the
        // validation, so the test would hang instead of failing.
        cancel.store(CancelEnum::Cancelled as u8, Ordering::Relaxed);
        println!("Cancellation signal set");
        task_started
            .expect("no validation task started")
            .expect("task-start channel closed");

        // Wait for validation to complete (should return quickly after cancellation)
        let start = std::time::Instant::now();
        let result = validation_handle.await;
        let elapsed = start.elapsed();

        println!("Validation completed in {:?}", elapsed);

        // `HoldStartedTask` holds every started task until cancel is set, so
        // at most two tasks (one per thread) started before it, and the other
        // tasks (10 steps make at least 5) must observe cancel in the task
        // loop. There is no wall-clock limit: the wait is for the held tasks to
        // finish hashing, and hash time depends on the build.
        match result {
            Ok(Err(e)) if e.to_string().contains("Cancelled") => {
                println!("Validation cancelled successfully: {}", e);
                // Success - validation was properly cancelled
            }
            Ok(Ok(())) => {
                panic!("Validation should have been cancelled but completed successfully");
            }
            Ok(Err(e)) => {
                panic!("Unexpected error during validation: {}", e);
            }
            Err(e) => {
                panic!("Task panicked: {}", e);
            }
        }
    }

    /// Worker-thread subscriber for `test_mid_execution_cancellation`. On each
    /// event it signals the test, then holds the task until cancel is set.
    struct HoldStartedTask {
        task_started: tokio::sync::mpsc::UnboundedSender<()>,
        cancel: Arc<AtomicU8>,
    }

    impl tracing::Subscriber for HoldStartedTask {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {
            let _ = self.task_started.send(());
            while self.cancel.load(Ordering::Relaxed) != CancelEnum::Cancelled as u8 {
                std::thread::yield_now();
            }
        }
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }

    /// Step validation hashes one or two steps per task depending on the pool
    /// size (see `crate::interleave_chains`). Every pool size must accept the
    /// steps, and reject a corrupted step in either slot of a pair, the odd
    /// last step, or the last step's checkpoints. 7 steps across reset
    /// boundaries 3 and 6; steps come from the `sha2::compress256` oracle.
    #[rstest::rstest]
    #[case::one_thread(1)]
    #[case::two_threads(2)]
    #[case::three_threads(3)]
    #[case::thread_per_step(8)]
    fn step_batch_validation_across_pool_sizes(#[case] threads: usize) {
        let mut node_config = NodeConfig::testing();
        let vdf = &mut node_config.consensus.get_mut().vdf;
        vdf.sha_1s_difficulty = 25 * 5;
        vdf.num_checkpoints_in_vdf_step = 25;
        vdf.reset_frequency = 3;
        let config = Config::new_with_random_peer_id(node_config).vdf.clone();
        let reset_seed = H256::repeat_byte(0x13);
        let prev_output = H256::repeat_byte(0x42);

        let num_steps = 7_usize;
        let mut steps = Vec::new();
        let mut last_checkpoints = Vec::new();
        let mut seed = prev_output;
        for i in 0..num_steps as u64 {
            if i > 0 && i.is_multiple_of(config.reset_frequency as u64) {
                seed = apply_reset_seed(seed, reset_seed);
            }
            let salt = U256::from(step_number_to_salt_number(&config, i));
            let mut checkpoints = vec![H256::zero(); 25];
            crate::vdf_sha_compress256(
                salt,
                &mut seed,
                25,
                config.num_iterations_per_checkpoint(),
                &mut checkpoints,
            );
            steps.push(seed);
            last_checkpoints = checkpoints;
        }
        let vdf_info = VDFLimiterInfo {
            output: seed,
            global_step_number: num_steps as u64,
            seed: reset_seed,
            next_seed: reset_seed,
            prev_output,
            last_step_checkpoints: H256List(last_checkpoints),
            steps: H256List(steps),
            vdf_difficulty: None,
            next_vdf_difficulty: None,
        };
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .build()
            .unwrap();
        // Only the initial seed is buffered, so every step is recomputed.
        let vdf_state = VdfStateReadonly::new(Arc::new(RwLock::new(VdfState {
            global_step: Arc::new(AtomicU64::new(0)),
            global_step_from_the_latest_canonical_block: 0,
            minimum_step_to_keep: 0,
            capacity: 1000,
            seeds: VecDeque::from([Seed(prev_output)]),
            is_vdf_mining_enabled: Arc::new(AtomicBool::new(false)),
            unverified_until_step: 0,
        })));
        let validate = |info: &VDFLimiterInfo| {
            vdf_steps_are_valid(
                &pool,
                info,
                &config,
                &vdf_state,
                Arc::new(AtomicU8::new(CancelEnum::Continue as u8)),
            )
        };

        validate(&vdf_info).expect("valid steps must pass");

        for index in 0..num_steps {
            let mut corrupted = vdf_info.clone();
            corrupted.steps.0[index].0[0] ^= 1;
            // Step `index` and the step hashed from it both mismatch; either
            // task may report first and stop the other.
            let err = validate(&corrupted).expect_err("a corrupted step must fail");
            let err = err.to_string();
            assert!(
                err.contains("is invalid") || err.contains("found a mismatch"),
                "step {index}: {err}"
            );
        }

        let mut corrupted = vdf_info;
        corrupted.last_step_checkpoints.0[3].0[0] ^= 1;
        let err = validate(&corrupted).expect_err("corrupted checkpoints must fail");
        assert!(
            err.to_string()
                .contains("last step checkpoints are invalid"),
            "{err}"
        );
    }

    fn vdf_state_at(current_step: u64) -> VdfState {
        let capacity: usize = 64;
        VdfState {
            global_step: Arc::new(AtomicU64::new(current_step)),
            global_step_from_the_latest_canonical_block: current_step,
            minimum_step_to_keep: current_step.saturating_sub(capacity as u64),
            seeds: VecDeque::with_capacity(capacity),
            capacity,
            is_vdf_mining_enabled: Arc::new(AtomicBool::new(false)),
            unverified_until_step: 0,
        }
    }

    proptest::proptest! {
        /// Invariants of `store_step`:
        ///   1. returned step is either `current` (no progress) or `current + 1` (advance),
        ///   2. advance happens iff `proposed == current + 1`,
        ///   3. it never panics — including for backwards/equal/large-gap proposals.
        #[test]
        fn store_step_advances_by_at_most_one_or_no_op(
            current in 0_u64..1_000_000,
            proposed in 0_u64..1_000_000,
        ) {
            let mut state = vdf_state_at(current);
            let returned = state.store_step(Seed(H256::zero()), proposed);

            proptest::prop_assert!(
                returned == current || returned == current + 1,
                "returned ({}) must be current ({}) or current+1",
                returned, current
            );
            if returned == current + 1 {
                proptest::prop_assert_eq!(
                    proposed, current + 1,
                    "advance only when proposed == current + 1"
                );
            } else {
                proptest::prop_assert_eq!(
                    returned, current,
                    "no-op must leave step unchanged"
                );
            }
        }

        /// Regression: rejected gaps must not shrink the seed buffer.
        /// Reachable when canonical has lapped local + capacity so vdf_depth
        /// saturates near 0; pre-fix each rejected gap leaked one seed until
        /// the buffer was empty and `get_last_step_and_seed` panicked.
        #[test]
        fn gap_rejection_preserves_seed_buffer(
            initial_seeds in 1_usize..32,
            gap_count in 1_usize..20,
        ) {
            let capacity = 64;
            let local_step = 100_u64;
            let canonical = 10_000_u64;
            let mut state = VdfState {
                global_step: Arc::new(AtomicU64::new(local_step)),
                global_step_from_the_latest_canonical_block: canonical,
                minimum_step_to_keep: canonical.saturating_sub(capacity as u64),
                seeds: (0..initial_seeds)
                    .map(|i| Seed(H256::from_low_u64_be(i as u64)))
                    .collect(),
                capacity,
                is_vdf_mining_enabled: Arc::new(AtomicBool::new(false)),
                unverified_until_step: 0,
            };
            let initial_len = state.seeds.len();

            for i in 0..gap_count {
                let proposed = local_step + 2 + i as u64;
                let returned = state.store_step(Seed(H256::zero()), proposed);
                proptest::prop_assert_eq!(
                    returned, local_step,
                    "gap proposal must not advance step"
                );
            }

            proptest::prop_assert_eq!(
                state.seeds.len(),
                initial_len,
                "seed buffer must not shrink on gap rejections"
            );
        }
    }

    #[rstest::rstest]
    #[case::same_step(100, 100, 100)]
    #[case::backward(100, 99, 100)]
    #[case::sequential(100, 101, 101)]
    #[case::small_gap(100, 102, 100)]
    #[case::large_gap(100, 200, 100)]
    fn store_step_gap_handling(#[case] current: u64, #[case] proposed: u64, #[case] expected: u64) {
        let mut state = vdf_state_at(current);
        let returned = state.store_step(Seed(H256::zero()), proposed);
        assert_eq!(returned, expected);
    }

    /// `reanchor_seeds` replaces the buffer with a canonical window, keeps the
    /// step counter forward (no backward store), and re-maps `get_steps` onto
    /// the corrected values.
    #[test]
    fn reanchor_seeds_replaces_buffer_and_keeps_counter() {
        // Buffer at step 10 holding "poisoned" values for steps 1..=10.
        let mut state = vdf_state_at(10);
        state.seeds = (0..10)
            .map(|i| Seed(H256::from_low_u64_be(1000 + i)))
            .collect();
        assert_eq!(state.current_step(), 10);

        // Canonical window of the same length (steps 1..=10), different values.
        let canonical: VecDeque<Seed> = (1..=10).map(|i| Seed(H256::from_low_u64_be(i))).collect();
        state.reanchor_seeds(canonical.clone());

        // Counter is unchanged (forward, never rewound).
        assert_eq!(state.current_step(), 10);
        // Buffer now holds the canonical values.
        assert_eq!(state.seeds, canonical);
        // get_steps maps [current - len + 1, current] = [1, 10] onto them.
        let steps = state.get_steps(ii(1, 10)).expect("range available");
        let expected: Vec<H256> = (1..=10).map(H256::from_low_u64_be).collect();
        assert_eq!(steps.0, expected);
        // The tip seed is the canonical last value.
        let (last_step, last_seed) = state.get_last_step_and_seed();
        assert_eq!(last_step, 10);
        assert_eq!(last_seed, Seed(H256::from_low_u64_be(10)));
    }

    /// A corrected window longer than `capacity` (canonical window + recomputed
    /// tail) is trimmed to the NEWEST `capacity` seeds — `store_step`'s
    /// one-pop-per-push would otherwise carry the excess forever.
    #[test]
    fn reanchor_seeds_trims_oldest_down_to_capacity() {
        // vdf_state_at uses capacity 64; install a 70-seed window at step 70.
        let mut state = vdf_state_at(70);
        let corrected: VecDeque<Seed> = (1..=70).map(|i| Seed(H256::from_low_u64_be(i))).collect();
        state.reanchor_seeds(corrected);

        assert_eq!(state.current_step(), 70);
        assert_eq!(state.seeds.len(), 64, "trimmed to capacity");
        // The retained seeds are the NEWEST 64: steps 7..=70.
        let steps = state.get_steps(ii(7, 70)).expect("range available");
        let expected: Vec<H256> = (7..=70).map(H256::from_low_u64_be).collect();
        assert_eq!(steps.0, expected);
    }

    /// Regression: `VdfStateReadonly::read()` previously called `.unwrap()`,
    /// so a writer panic that poisoned the lock cascaded into validation /
    /// mining hot paths. The recovery path must surface the most recent
    /// state instead of re-panicking.
    #[test]
    fn vdf_state_readonly_read_recovers_from_poisoned_lock() {
        use std::panic::{AssertUnwindSafe, catch_unwind};
        let inner = Arc::new(RwLock::new(vdf_state_at(42)));

        // Poison the lock by panicking inside a write guard.
        let poison_inner = Arc::clone(&inner);
        let _ = catch_unwind(AssertUnwindSafe(|| {
            let _guard = poison_inner.write().unwrap();
            panic!("writer panic to poison the VDF state lock");
        }));
        assert!(
            inner.read().is_err(),
            "test setup failed: lock should be poisoned after writer panic"
        );

        let readonly = VdfStateReadonly::new(inner);
        let guard = readonly.read();
        assert_eq!(
            guard.current_step(),
            42,
            "poison-recovery must surface the data the writer wrote before panicking"
        );
    }

    /// Progress check fires when `global_step` does not advance within the timeout.
    #[tokio::test(start_paused = true)]
    async fn wait_for_step_bails_when_no_progress() {
        let inner = Arc::new(RwLock::new(vdf_state_at(100)));
        let readonly = VdfStateReadonly::new(inner);
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));

        let result = readonly
            .wait_for_step(200, Arc::clone(&cancel), std::time::Duration::from_secs(30))
            .await;

        assert!(result.is_err(), "stalled state must bail");
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("did not advance") || err.contains("stalled"),
            "error must explain stall, got: {err}"
        );
    }

    /// Cancel signal causes immediate exit even if `global_step` is below desired.
    #[tokio::test(start_paused = true)]
    async fn wait_for_step_bails_on_cancel() {
        let inner = Arc::new(RwLock::new(vdf_state_at(100)));
        let readonly = VdfStateReadonly::new(inner);
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Cancelled as u8));

        let result = readonly
            .wait_for_step(200, Arc::clone(&cancel), std::time::Duration::from_secs(30))
            .await;

        assert!(result.is_err(), "cancelled wait must bail");
        assert!(
            result.unwrap_err().to_string().contains("Cancelled"),
            "error must indicate cancellation"
        );
    }

    /// Happy path: each step advance resets the progress timer; wait completes
    /// when `global_step` reaches the desired number.
    #[tokio::test(start_paused = true)]
    async fn wait_for_step_completes_when_state_advances() {
        let inner = Arc::new(RwLock::new(vdf_state_at(100)));
        let readonly = VdfStateReadonly::new(Arc::clone(&inner));
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));

        let advancer = {
            let inner = Arc::clone(&inner);
            tokio::spawn(async move {
                for step in 101_u64..=110 {
                    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                    inner
                        .write()
                        .unwrap()
                        .global_step
                        .store(step, Ordering::Relaxed);
                }
            })
        };

        let result = readonly
            .wait_for_step(110, Arc::clone(&cancel), std::time::Duration::from_secs(30))
            .await;

        advancer.await.unwrap();
        assert!(result.is_ok(), "wait should succeed when state advances");
    }

    /// The re-anchor race (heal applies after `send_validated_batch`'s check,
    /// before `run_vdf` drains — the queued steps are dropped as stale): the
    /// generation-aware wait must abort with `VdfReanchorGenerationChanged`
    /// as soon as the heal applies, instead of freezing until the `Stalled`
    /// error escalates to the never-mislabel panic.
    #[tokio::test(start_paused = true)]
    async fn wait_aborts_with_generation_change_when_heal_applies_mid_wait() {
        let inner = Arc::new(RwLock::new(vdf_state_at(100)));
        let readonly = VdfStateReadonly::new(inner);
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        let signals = crate::vdf_utils::ReanchorSignals::new();
        let captured = signals.generation();

        let healer = {
            let signals = signals.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
                signals.record_heal_applied();
            })
        };

        // Step 200 is unreachable (the state never advances) and the progress
        // timeout is far longer than the heal, so only the generation watch
        // can end this wait early.
        let result = readonly
            .wait_for_step_or_reanchor_on_branch(
                200,
                Arc::clone(&cancel),
                std::time::Duration::from_secs(3600),
                &signals,
                captured,
                H256::zero(),
                101,
                &[],
            )
            .await;

        healer.await.unwrap();
        let err = result.expect_err("a mid-wait heal must abort the wait");
        let change = err
            .downcast_ref::<crate::vdf_utils::VdfReanchorGenerationChanged>()
            .expect("the abort must carry the typed generation-change error");
        assert_eq!(change.captured, captured);
        assert_eq!(change.current, captured + 1);
    }

    /// A stale capture aborts on the first poll — even when the desired step
    /// is ALREADY reached. The steps were validated against a pre-heal buffer;
    /// requeuing for revalidation always wins over a vacuous `Ok`.
    #[tokio::test(start_paused = true)]
    async fn wait_with_stale_generation_aborts_even_when_step_is_reached() {
        let inner = Arc::new(RwLock::new(vdf_state_at(100)));
        let readonly = VdfStateReadonly::new(inner);
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        let signals = crate::vdf_utils::ReanchorSignals::new();
        let captured = signals.generation();
        signals.record_heal_applied();

        let result = readonly
            .wait_for_step_or_reanchor_on_branch(
                50, // already below the current step 100
                Arc::clone(&cancel),
                std::time::Duration::from_secs(30),
                &signals,
                captured,
                H256::zero(),
                101,
                &[],
            )
            .await;

        assert!(
            result
                .expect_err("a stale capture must abort")
                .downcast_ref::<crate::vdf_utils::VdfReanchorGenerationChanged>()
                .is_some()
        );
    }

    /// With a stable generation the watch variant is behaviourally identical
    /// to `wait_for_step`: reaching the desired step returns `Ok`.
    #[tokio::test(start_paused = true)]
    async fn wait_with_stable_generation_completes_normally() {
        let inner = Arc::new(RwLock::new(vdf_state_at(100)));
        let readonly = VdfStateReadonly::new(inner);
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        let signals = crate::vdf_utils::ReanchorSignals::new();

        let result = readonly
            .wait_for_step_or_reanchor_on_branch(
                100,
                Arc::clone(&cancel),
                std::time::Duration::from_secs(30),
                &signals,
                signals.generation(),
                H256::zero(),
                101,
                &[],
            )
            .await;

        assert!(result.is_ok());
    }

    #[tokio::test(start_paused = true)]
    async fn wait_for_step_or_suspect_rides_out_a_heal_longer_than_the_timeout() {
        let inner = Arc::new(RwLock::new(vdf_state_at(100)));
        let readonly = VdfStateReadonly::new(Arc::clone(&inner));
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        let signals = crate::vdf_utils::ReanchorSignals::new();
        // A re-anchor is queued: buffer suspect, local stepping paused.
        signals.mark_buffer_suspect();
        let progress_timeout = std::time::Duration::from_secs(15);

        // The heal takes far longer than `progress_timeout`; only when it applies
        // does the counter jump to the block's end.
        let healer = {
            let inner = Arc::clone(&inner);
            let signals = signals.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_secs(40)).await;
                inner
                    .write()
                    .unwrap()
                    .global_step
                    .store(200, Ordering::Relaxed);
                signals.record_heal_applied();
            })
        };

        let result = readonly
            .wait_for_step_or_suspect(200, Arc::clone(&cancel), progress_timeout, &signals)
            .await;

        healer.await.unwrap();
        assert!(
            result.is_ok(),
            "a suspect buffer must suppress the stall panic across a long heal, got: {result:?}"
        );
    }

    /// The suppression is scoped to the suspect window only: with a clean buffer a
    /// genuinely frozen counter must still surface `Stalled`, preserving the
    /// dead-VDF-writer guard.
    #[tokio::test(start_paused = true)]
    async fn wait_for_step_or_suspect_still_stalls_when_buffer_is_clean() {
        let inner = Arc::new(RwLock::new(vdf_state_at(100)));
        let readonly = VdfStateReadonly::new(inner);
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        let signals = crate::vdf_utils::ReanchorSignals::new();
        // Buffer NOT suspect — a frozen counter is a real stall.

        let result = readonly
            .wait_for_step_or_suspect(
                200,
                Arc::clone(&cancel),
                std::time::Duration::from_secs(30),
                &signals,
            )
            .await;

        let err = result.expect_err("a clean-buffer stall must still bail");
        assert!(
            matches!(
                err.downcast_ref::<WaitForStepError>(),
                Some(WaitForStepError::Stalled { .. })
            ),
            "must be a Stalled error, got: {err}"
        );
    }

    /// SSOT invariant: after N sequential `store_step` calls the owned atomic
    /// counter equals the locked view, and the seed window is contiguous over
    /// `[first ..= last]` with one seed per step.
    #[test]
    fn store_step_keeps_atomic_counter_and_seed_window_consistent() {
        // capacity 64, start at step 0 with the genesis seed present (anchor).
        let mut state = vdf_state_at(0);
        state.seeds.push_back(Seed(H256::zero())); // step-0 seed

        for step in 1..=50_u64 {
            let returned = state.store_step(Seed(H256::from_low_u64_be(step)), step);
            assert_eq!(returned, step, "sequential store advances by one");
            // SSOT: the owned atomic equals the just-stored step.
            assert_eq!(state.current_step(), step);
        }

        // Seed window is contiguous: first..=last maps 1:1 onto stored seeds.
        let last = state.current_step();
        let first = last - state.seeds.len() as u64 + 1;
        let steps = state.get_steps(ii(first, last)).expect("contiguous window");
        assert_eq!(steps.len(), state.seeds.len());
        assert_eq!(last, 50);
    }

    /// Lock-freedom proven through the PUBLIC handle API: `current_step()` must
    /// return while a writer holds the `RwLock` write guard. A bounded channel
    /// timeout (not an unbounded `join`) fails the test if the call blocked.
    #[test]
    fn current_step_is_readable_through_handle_while_write_guard_held() {
        let state = Arc::new(RwLock::new(vdf_state_at(5)));
        let readonly = VdfStateReadonly::new(Arc::clone(&state));

        let guard = state.write().unwrap(); // hold the writer
        let (tx, rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            let _ = tx.send(readonly.current_step());
        });

        let observed = rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("current_step() must not block on the held write guard");
        assert_eq!(observed, 5);

        drop(guard);
        reader.join().unwrap();
    }

    /// The read handle exposes the step counter lock-free and reflects the
    /// controller's mining toggles (same `Arc`, shared by handle).
    #[test]
    fn readonly_exposes_lockfree_step_and_controller_toggles_mining() {
        let mining = Arc::new(AtomicBool::new(false));
        let state = Arc::new(RwLock::new(VdfState::new(64, 9, Arc::clone(&mining))));
        let readonly = VdfStateReadonly::new(Arc::clone(&state));
        assert_eq!(readonly.current_step(), 9);

        // Controller and handle share the same mining Arc (same allocation).
        let controller = VdfController::new(&mining);
        assert!(!readonly.is_mining_enabled());
        controller.start();
        assert!(readonly.is_mining_enabled());
        controller.stop();
        assert!(!readonly.is_mining_enabled());
    }

    struct FakeSeedSource(VdfBootstrap);
    impl VdfSeedSource for FakeSeedSource {
        fn vdf_bootstrap(&self, _capacity: usize) -> VdfBootstrap {
            self.0.clone()
        }
    }

    /// `create_state` faithfully assembles a `VdfState` from a `VdfBootstrap`,
    /// honouring the one-based contiguity contract.
    #[test]
    fn create_state_assembles_vdf_state_from_bootstrap() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mining = Arc::new(AtomicBool::new(false));
        // Contiguous steps 1..=5 (one-based): first_step == 5 - 5 + 1 == 1.
        let seeds: VecDeque<Seed> = (1..=5).map(|i| Seed(H256::from_low_u64_be(i))).collect();
        let source = FakeSeedSource(VdfBootstrap {
            global_step: 5,
            first_step: 1,
            ordered_seeds: seeds.clone(),
        });

        let state = create_state(&source, Arc::clone(&mining), &config);

        assert_eq!(state.current_step(), 5);
        assert_eq!(state.canonical_step(), 5);
        assert_eq!(state.seeds, seeds);
        let (last, _) = state.get_last_step_and_seed();
        assert_eq!(last, 5);
    }

    fn compute_vdf_chain(
        config: &VdfConfig,
        initial_seed: H256,
        reset_seed: H256,
        num_steps: u64,
    ) -> (Vec<H256>, H256List) {
        let mut seed = initial_seed;
        let mut steps = Vec::with_capacity(num_steps as usize);
        let mut last_checkpoints = Vec::new();
        for step_num in 1..=num_steps {
            let (next_seed, checkpoints) =
                crate::compute_step_checkpoints(config, step_num, seed, reset_seed);
            seed = next_seed;
            steps.push(seed);
            last_checkpoints = checkpoints;
        }
        (steps, H256List(last_checkpoints))
    }

    #[test]
    fn vdf_fast_path_rejects_copied_buffer_steps_with_different_prev_output() {
        let mut config = NodeConfig::testing().vdf();
        config.reset_frequency = 100;
        let reset_seed = H256::repeat_byte(0x11);
        let (canonical_steps, last_checkpoints) =
            compute_vdf_chain(&config, H256::repeat_byte(0xAA), reset_seed, 4);

        let mut state = VdfState::new(64, 0, Arc::new(AtomicBool::new(false)));
        for (idx, step) in canonical_steps.iter().enumerate() {
            state.store_step(Seed(*step), (idx + 1) as u64);
        }
        let guard = VdfStateReadonly::new(Arc::new(RwLock::new(state)));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();

        // Forge a block copying canonical steps 2..=4 (len >= 2) while claiming a
        // different parent output (`prev_output`).
        let forged = VDFLimiterInfo {
            output: canonical_steps[3],
            global_step_number: 4,
            seed: reset_seed,
            next_seed: H256::zero(),
            prev_output: H256::repeat_byte(0xBB),
            last_step_checkpoints: last_checkpoints,
            steps: H256List(canonical_steps[1..4].to_vec()),
            vdf_difficulty: None,
            next_vdf_difficulty: None,
        };

        let err = vdf_step_batch_is_valid(
            &pool,
            &forged,
            &config,
            &guard,
            0..forged.steps.len(),
            false,
            Arc::new(AtomicU8::new(CancelEnum::Continue as u8)),
        )
        .expect_err("fast path must reject copied buffer steps whose prev_output does not chain");
        let msg = err.to_string();
        assert!(
            msg.contains("is invalid") || msg.contains("found a mismatch"),
            "{msg}"
        );

        // With the real `prev_output` (step 1), the same batch passes.
        let valid = VDFLimiterInfo {
            prev_output: canonical_steps[0],
            ..forged
        };
        vdf_step_batch_is_valid(
            &pool,
            &valid,
            &config,
            &guard,
            0..valid.steps.len(),
            false,
            Arc::new(AtomicU8::new(CancelEnum::Continue as u8)),
        )
        .expect("matching prev_output and steps without reset boundary should pass");
    }

    #[test]
    fn vdf_fast_path_rejects_copied_buffer_steps_across_reset_with_wrong_reset_seed() {
        let mut config = NodeConfig::testing().vdf();
        config.reset_frequency = 2;
        let canonical_reset_seed = H256::repeat_byte(0x22);
        let fork_reset_seed = H256::repeat_byte(0x33);
        let (canonical_steps, last_checkpoints) =
            compute_vdf_chain(&config, H256::repeat_byte(0xCC), canonical_reset_seed, 3);

        let mut state = VdfState::new(64, 0, Arc::new(AtomicBool::new(false)));
        for (idx, step) in canonical_steps.iter().enumerate() {
            state.store_step(Seed(*step), (idx + 1) as u64);
        }
        let guard = VdfStateReadonly::new(Arc::new(RwLock::new(state)));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();

        // Steps 2..=3 cross the reset boundary at prev_step = 2 (`2 % 2 == 0`).
        // Even though `prev_output` matches step 1 and steps 2..=3 match the
        // buffer, the block claims `fork_reset_seed` so step 3 is invalid.
        let forged = VDFLimiterInfo {
            output: canonical_steps[2],
            global_step_number: 3,
            seed: fork_reset_seed,
            next_seed: H256::zero(),
            prev_output: canonical_steps[0],
            last_step_checkpoints: last_checkpoints,
            steps: H256List(canonical_steps[1..3].to_vec()),
            vdf_difficulty: None,
            next_vdf_difficulty: None,
        };

        let err = vdf_step_batch_is_valid(
            &pool,
            &forged,
            &config,
            &guard,
            0..forged.steps.len(),
            false,
            Arc::new(AtomicU8::new(CancelEnum::Continue as u8)),
        )
        .expect_err("fast path must recompute across reset boundaries to check vdf_info.seed");
        let msg = err.to_string();
        assert!(
            msg.contains("is invalid") || msg.contains("found a mismatch"),
            "{msg}"
        );
    }

    #[test]
    fn vdf_fast_path_recomputes_and_accepts_valid_non_reset_batch_when_buffer_disagrees() {
        let mut config = NodeConfig::testing().vdf();
        config.reset_frequency = 100;
        let reset_seed = H256::repeat_byte(0x11);
        let (canonical_steps, _) =
            compute_vdf_chain(&config, H256::repeat_byte(0xAA), reset_seed, 4);
        let (fork_steps, fork_checkpoints) =
            compute_vdf_chain(&config, H256::repeat_byte(0xBB), reset_seed, 4);

        // Populate buffer with canonical_steps so get_steps(1..=4) returns Ok
        // with bytes that disagree with fork_steps (no reset boundary in 2..=4).
        let mut state = VdfState::new(64, 0, Arc::new(AtomicBool::new(false)));
        for (idx, step) in canonical_steps.iter().enumerate() {
            state.store_step(Seed(*step), (idx + 1) as u64);
        }
        let guard = VdfStateReadonly::new(Arc::new(RwLock::new(state)));
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();

        let valid_fork = VDFLimiterInfo {
            output: fork_steps[3],
            global_step_number: 4,
            seed: reset_seed,
            next_seed: H256::zero(),
            prev_output: fork_steps[0],
            last_step_checkpoints: fork_checkpoints,
            steps: H256List(fork_steps[1..4].to_vec()),
            vdf_difficulty: None,
            next_vdf_difficulty: None,
        };

        vdf_step_batch_is_valid(
            &pool,
            &valid_fork,
            &config,
            &guard,
            0..valid_fork.steps.len(),
            true,
            Arc::new(AtomicU8::new(CancelEnum::Continue as u8)),
        )
        .expect(
            "non-reset buffer mismatch must fall through to recompute and accept a valid chain",
        );
    }

    #[test]
    fn vdf_fast_path_recomputes_when_overlapping_trusted_unverified_steps() {
        let mut config = NodeConfig::testing().vdf();
        config.reset_frequency = 100;
        let reset_seed = H256::repeat_byte(0x11);
        let (canonical_steps, last_checkpoints) =
            compute_vdf_chain(&config, H256::repeat_byte(0xAA), reset_seed, 4);

        // Import a bogus step 2 as unverified (trusted-sync provenance),
        // followed by a forged step 3 chaining from it.
        let mut state = VdfState::new(64, 0, Arc::new(AtomicBool::new(false)));
        let bogus_step_2 = H256::repeat_byte(0xDE);
        state.store_step_chained(Seed(canonical_steps[0]), None, true, 1);
        state.store_step_chained(Seed(bogus_step_2), Some(canonical_steps[0]), false, 2);
        state.store_step_chained(Seed(canonical_steps[2]), Some(bogus_step_2), false, 3);
        let guard = VdfStateReadonly::new(Arc::new(RwLock::new(state)));
        assert_eq!(guard.unverified_until_step(), 3);

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .unwrap();
        let forged = VDFLimiterInfo {
            output: canonical_steps[2],
            global_step_number: 3,
            seed: reset_seed,
            next_seed: H256::zero(),
            prev_output: canonical_steps[0],
            last_step_checkpoints: last_checkpoints,
            steps: H256List(vec![bogus_step_2, canonical_steps[2]]),
            vdf_difficulty: None,
            next_vdf_difficulty: None,
        };

        let err = vdf_step_batch_is_valid(
            &pool,
            &forged,
            &config,
            &guard,
            0..forged.steps.len(),
            false,
            Arc::new(AtomicU8::new(CancelEnum::Continue as u8)),
        )
        .expect_err("full validation must not trust unverified trusted-sync buffer entries");
        let msg = err.to_string();
        assert!(
            msg.contains("is invalid") || msg.contains("found a mismatch"),
            "{msg}"
        );
    }

    #[test]
    fn restart_and_reanchor_raise_unverified_watermark_for_header_reloads() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let seed_source = FakeSeedSource(VdfBootstrap {
            global_step: 4,
            first_step: 1,
            ordered_seeds: (1..=4).map(|i| Seed(H256::repeat_byte(i))).collect(),
        });
        let state = create_state(&seed_source, Arc::new(AtomicBool::new(false)), &config);
        assert_eq!(
            state.unverified_until_step, 4,
            "create_state must treat disk-restored header steps as unverified"
        );

        let mut reanchored = VdfState::new(64, 4, Arc::new(AtomicBool::new(false)));
        reanchored.seeds = (1..=4).map(|i| Seed(H256::repeat_byte(i))).collect();
        // Canonical re-anchor reloads steps 1..=6 from headers and hashes tail 7..=8 locally.
        reanchored.reanchor_seeds_to((1..=8).map(|i| Seed(H256::repeat_byte(i))).collect(), 8, 6);
        assert_eq!(
            reanchored.unverified_until_step, 6,
            "canonical re-anchor must raise watermark to canonical_step while leaving hashed tail eligible"
        );

        // In-place free-run repair keeps existing watermark untouched.
        reanchored.reanchor_seeds_to_with_provenance(
            (1..=8).map(|i| Seed(H256::repeat_byte(i + 10))).collect(),
            8,
            7,
            false,
        );
        assert_eq!(reanchored.unverified_until_step, 6);
    }

    #[test]
    fn store_step_chained_refuses_when_current_positive_and_seeds_empty() {
        let mut state = VdfState::new(64, 5, Arc::new(AtomicBool::new(false)));
        assert!(state.seeds.is_empty());

        let returned = state.store_step_chained(
            Seed(H256::repeat_byte(0x66)),
            Some(H256::repeat_byte(0x55)),
            true,
            6,
        );
        assert_eq!(
            returned, 5,
            "missing tail at current > 0 must fail the expected_prev check"
        );
        assert!(state.seeds.is_empty());
    }

    #[test]
    fn matches_local_overlap_detects_post_boundary_divergence() {
        let mut state = VdfState::new(64, 0, Arc::new(AtomicBool::new(false)));
        let shared_16 = H256::repeat_byte(0x16);
        let loser_17 = H256::repeat_byte(0xAA);
        let winner_17 = H256::repeat_byte(0xBB);
        let winner_18 = H256::repeat_byte(0xCC);
        for s in 1..=15_u64 {
            state.store_step(Seed(H256::from_low_u64_be(s)), s);
        }
        state.store_step(Seed(shared_16), 16);
        state.store_step(Seed(loser_17), 17);
        let guard = VdfStateReadonly::new(Arc::new(RwLock::new(state)));

        // Shared prev_output (step 16) matches, but overlapping step 17 diverges
        // (buffer has loser_17 while block has winner_17).
        assert!(
            !guard.matches_local_overlap(shared_16, 17, &[winner_17, winner_18]),
            "disagreement in overlapping step 17 must be detected as a competing branch"
        );

        // Matching overlap (loser_17) returns true so fast-forward proceeds normally.
        assert!(
            guard.matches_local_overlap(shared_16, 17, &[loser_17, winner_18]),
            "matching prev_output and overlapping step must allow fast-forward"
        );

        // Diverging prev_output also returns false.
        assert!(
            !guard.matches_local_overlap(H256::repeat_byte(0x99), 17, &[loser_17]),
            "mismatched prev_output must be detected as a competing branch"
        );

        // A block strictly ahead of stored_last (prev_output_step > stored_last)
        // cannot fast-forward contiguously (`matches_local_overlap_contiguous` is false),
        // while `matches_local_overlap` (used for subsequent in-flight batches) allows it.
        assert!(
            !guard.matches_local_overlap_contiguous(winner_18, 19, &[H256::repeat_byte(0xDD)]),
            "non-contiguous block ahead of stored_last must not attempt initial fast-forward"
        );
        assert!(
            guard.matches_local_overlap(winner_18, 19, &[H256::repeat_byte(0xDD)]),
            "subsequent in-flight batch ahead of stored_last has no disagreeing overlap"
        );
    }

    #[test]
    fn matches_local_overlap_handles_empty_and_trimmed_buffers() {
        // Empty buffer returns true (allows initial fast-forward).
        let empty = VdfStateReadonly::new(Arc::new(RwLock::new(VdfState::new(
            4,
            0,
            Arc::new(AtomicBool::new(false)),
        ))));
        assert!(empty.matches_local_overlap(H256::zero(), 1, &[H256::repeat_byte(0x01)]));

        // Trimmed buffer: capacity 4, canonical advances so only steps 5..=8 remain
        // (stored_first == 5, stored_last == 8).
        let mut state = VdfState::new(4, 0, Arc::new(AtomicBool::new(false)));
        for s in 1..=8_u64 {
            state.set_canonical_step(s);
            state.store_step(Seed(H256::from_low_u64_be(s)), s);
        }
        assert_eq!(state.seeds.len(), 4);
        let guard = VdfStateReadonly::new(Arc::new(RwLock::new(state)));

        // prev_output at step 4 (below stored_first = 5): overlap starts at step 5.
        assert!(
            guard.matches_local_overlap(
                H256::repeat_byte(0xFF),
                5,
                &[H256::from_low_u64_be(5), H256::from_low_u64_be(6)]
            ),
            "matching trimmed-buffer overlap at stored_first must return true"
        );
        assert!(
            !guard.matches_local_overlap(
                H256::repeat_byte(0xFF),
                5,
                &[H256::repeat_byte(0xEE), H256::from_low_u64_be(6)]
            ),
            "mismatch at stored_first must be detected even when prev_output is trimmed"
        );
        // Contiguous next step (prev_output at stored_last = 8): matches vs mismatches.
        assert!(guard.matches_local_overlap(
            H256::from_low_u64_be(8),
            9,
            &[H256::from_low_u64_be(9)]
        ));
        assert!(!guard.matches_local_overlap(
            H256::repeat_byte(0xEE),
            9,
            &[H256::from_low_u64_be(9)]
        ));
    }

    #[tokio::test]
    async fn wait_for_step_or_reanchor_on_branch_exits_cleanly_on_mid_wait_divergence() {
        let mut state = VdfState::new(64, 0, Arc::new(AtomicBool::new(false)));
        let shared_16 = H256::repeat_byte(0x16);
        for s in 1..=15_u64 {
            state.store_step(Seed(H256::from_low_u64_be(s)), s);
        }
        state.store_step(Seed(shared_16), 16);
        let shared = Arc::new(RwLock::new(state));
        let guard = VdfStateReadonly::new(Arc::clone(&shared));
        let (_tx, _rx, signals) = crate::fast_forward_channel();
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));

        let branch_b_17 = H256::repeat_byte(0xBB);
        let branch_b_18 = H256::repeat_byte(0xBC);
        let branch_a_17 = H256::repeat_byte(0xAA);

        // Simulate run_vdf stepping onto competing branch A while WaitFinalCatchUp
        // is already waiting for branch B's step 18 (without bumping generation).
        let writer_state = Arc::clone(&shared);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            writer_state.write().unwrap().store_step_chained(
                Seed(branch_a_17),
                Some(shared_16),
                true,
                17,
            );
        });

        guard
            .wait_for_step_or_reanchor_on_branch(
                18,
                cancel,
                Duration::from_secs(2),
                &signals,
                0,
                shared_16,
                17,
                &[branch_b_17, branch_b_18],
            )
            .await
            .expect("mid-wait branch divergence must exit cleanly instead of stalling into panic");
        assert_eq!(guard.current_step(), 17);
    }
}
