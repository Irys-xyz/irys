use crate::metrics;
use crate::state::AtomicVdfState;
use crate::vdf_utils::{ReanchorReceiver, ReanchorRequest, ReanchorSignals, tip_child_reset_seed};
use crate::{MiningBroadcaster, VdfStep, apply_reset_seed, step_number_to_salt_number, vdf_sha};
use irys_domain::chain_sync_state::ChainSyncState;
use irys_types::block_provider::{BlockProvider, CanonicalVdfSnapshot};
use irys_types::{H256, H256List, IrysBlockHeader, Traced, U256, block_production::Seed};
use nodit::interval::ii;
use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};
use tokio::sync::mpsc::Receiver;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

const PAUSED_VDF_LOOP_SLEEP: Duration = Duration::from_millis(200);
const PAUSED_SYNC_FAST_FORWARD_SLEEP: Duration = Duration::from_millis(10);
/// Minimum gap between repeated "VDF paused" lines. The parked loop wakes every
/// 10-200ms, so an unthrottled line is 5-100 per second — and a non-mining node
/// whose free-run the startup benchmark disabled stays parked for its whole
/// lifetime. Not reset when the loop resumes: a node flipping in and out of the
/// pause branch must not restore the spam. A genuinely new pause episode still
/// logs at once, because by then the interval has elapsed.
const PAUSED_LOG_INTERVAL: Duration = Duration::from_secs(30);
/// Wall-clock floor for one locally computed step. The hash count stays the
/// consensus difficulty. A core that finishes early waits out the rest of this
/// interval, so local steps are at most one per second. Fast-forward steps do
/// not use this floor.
const MIN_LOCAL_STEP_DURATION: Duration = Duration::from_secs(1);
/// Floor used when `throttle` is set. Those configs run a tiny hash count and
/// still need more than one step per second.
const THROTTLED_STEP_DURATION: Duration = Duration::from_millis(25);

pub fn run_vdf_for_genesis_block(
    genesis_block: &mut IrysBlockHeader,
    config: &irys_types::VdfConfig,
) {
    let reset_seed = genesis_block.vdf_limiter_info.seed;
    let reset_frequency = config.reset_frequency as u64;

    let last_epoch_block_hash = genesis_block.last_epoch_hash;
    genesis_block.vdf_limiter_info.prev_output = last_epoch_block_hash;

    let mut hash: H256 = genesis_block.vdf_limiter_info.seed;
    let mut checkpoints: Vec<H256> = vec![H256::default(); config.num_checkpoints_in_vdf_step];

    for global_step_number in 0..=1 {
        let salt = U256::from(step_number_to_salt_number(config, global_step_number));

        vdf_sha(
            salt,
            &mut hash,
            config.num_checkpoints_in_vdf_step,
            config.num_iterations_per_checkpoint(),
            &mut checkpoints,
        );

        if global_step_number == 0 {
            genesis_block.vdf_limiter_info.prev_output = hash;
        } else {
            genesis_block.vdf_limiter_info.global_step_number = 1;
            genesis_block.vdf_limiter_info.output = hash;
            genesis_block.vdf_limiter_info.last_step_checkpoints.0 = checkpoints.clone(); // clone: checkpoints reused across loop iterations
            genesis_block.vdf_limiter_info.steps.0 = vec![hash];
        }

        hash = process_reset(global_step_number, hash, reset_frequency, reset_seed);
    }
}

pub fn run_vdf<B: BlockProvider>(
    config: &irys_types::VdfConfig,
    global_step_number: u64,
    current_vdf_hash: H256,
    initial_reset_seed: H256,
    mut fast_forward_receiver: Receiver<Traced<VdfStep>>,
    mut reanchor_receiver: ReanchorReceiver,
    reanchor_signals: ReanchorSignals,
    broadcast_mining_service: impl MiningBroadcaster,
    vdf_state: AtomicVdfState,
    block_provider: B,
    chain_sync_state: ChainSyncState,
    shutdown_token: CancellationToken,
) {
    let _span = tracing::info_span!("vdf_loop").entered();
    let mut next_reset_seed = initial_reset_seed;
    // Extract both the canonical step and the shared mining-enable flag under
    // a single read guard. The flag is the SSOT `Arc<AtomicBool>` owned by
    // `VdfState`; cloning the `Arc` once here lets the loop gate on it
    // lock-free thereafter.
    let (mut canonical_global_step_number, is_mining_enabled) = match vdf_state.read() {
        Ok(guard) => (guard.canonical_step(), guard.mining_flag()),
        Err(_) => {
            // A prior panic in another caller poisoned the lock. Bail rather
            // than re-panic; the lifecycle's vdf_done channel surfaces this
            // as a controlled exit.
            error!("VDF state read lock poisoned at startup; exiting VDF thread");
            return;
        }
    };

    let mut hash: H256 = current_vdf_hash;
    let mut checkpoints: Vec<H256> = vec![H256::default(); config.num_checkpoints_in_vdf_step];
    let mut global_step_number = global_step_number;
    // FIXME: The reset seed is the same as the seed... which I suspect is incorrect!
    info!(
        "VDF thread started at global_step_number: {}",
        global_step_number
    );
    let vdf_reset_frequency = config.reset_frequency as u64;
    let mut last_paused_log: Option<Instant> = None;
    // Fast-forward steps deferred while draining the bounded channel during a
    // tail recompute/re-anchor (so validation never hits a send-timeout panic).
    let mut pending_fast_forward: VecDeque<Traced<VdfStep>> = VecDeque::new();
    // Reset seeds folded by this loop at boundaries >= canonical tip. Kept
    // local to `run_vdf` so a late block or shallow reorg that changes a
    // free-run boundary fold is detected and healed in place without extra
    // cross-crate state.
    let mut free_run_folds: BTreeMap<u64, H256> = BTreeMap::new();
    if vdf_reset_frequency > 0
        && global_step_number > 0
        && global_step_number.is_multiple_of(vdf_reset_frequency)
    {
        free_run_folds.insert(global_step_number, initial_reset_seed);
    }

    loop {
        if shutdown_token.is_cancelled() {
            tracing::info!("VDF loop: shutdown token cancelled, exiting");
            // Before the fast-forward receiver drops, so validation still
            // draining can tell this exit from a dead VDF thread.
            reanchor_signals.record_shutdown_stop();
            break;
        }

        // Latest-value re-anchor: clone the request out before running the
        // repair so the watch receiver's read lock is released immediately and
        // cannot block `block_tree_service` sends during a long tail recompute.
        let pending_reanchor = if reanchor_receiver.has_changed().unwrap_or(false) {
            reanchor_receiver.borrow_and_update().clone()
        } else {
            None
        };
        if let Some(request) = pending_reanchor {
            // Mark recompute in progress BEFORE re-marking suspect so
            // `wait_for_suspect` does not re-trigger the block tree for the
            // heal we are already applying.
            reanchor_signals.set_recompute_in_progress(true);
            reanchor_signals.mark_buffer_suspect();
            let outcome = apply_reanchor(
                request,
                config,
                &vdf_state,
                global_step_number,
                &mut checkpoints,
                &shutdown_token,
                &mut fast_forward_receiver,
                &mut pending_fast_forward,
                &reanchor_signals,
            );
            match outcome {
                ReanchorOutcome::Healed {
                    new_step,
                    new_hash,
                    new_next_seed,
                    new_free_run_folds,
                } => {
                    // Bump generation + clear suspect; stale-stamped FF steps drop.
                    global_step_number = new_step;
                    hash = new_hash;
                    next_reset_seed = new_next_seed;
                    free_run_folds = new_free_run_folds;
                    chain_sync_state.record_vdf_step(global_step_number);
                    metrics::record_vdf_global_step(global_step_number);
                    reanchor_signals.record_heal_applied();
                    reanchor_signals.set_recompute_in_progress(false);
                    info!(
                        vdf.global_step_number = global_step_number,
                        "VDF buffer re-anchored to canonical after reorg"
                    );
                    // Notify miners: step numbers or seeds were healed.
                    broadcast_mining_service.broadcast_reanchored();
                }
                // Buffer untouched; the suspect flag stays set, so the
                // block-tree gate/watchdog retries with fresher inputs.
                ReanchorOutcome::Skipped => {
                    reanchor_signals.set_recompute_in_progress(false);
                    metrics::record_reanchor_skipped();
                    warn!(
                        vdf.global_step_number = global_step_number,
                        "VDF re-anchor skipped; buffer remains suspect until a fresher tip heals"
                    );
                }
                ReanchorOutcome::PoisonedLock => {
                    reanchor_signals.set_recompute_in_progress(false);
                    return;
                }
            }
            continue;
        }

        // check for VDF fast forward step
        while let Some(traced_ff_step) = pending_fast_forward
            .pop_front()
            .or_else(|| fast_forward_receiver.try_recv().ok())
        {
            let (proposed_ff_step, _entered) = traced_ff_step.into_inner();
            // Drop steps validated against a pre-heal buffer.
            if proposed_ff_step.generation < reanchor_signals.generation() {
                debug!(
                    vdf.ff_step = proposed_ff_step.global_step_number,
                    vdf.step_generation = proposed_ff_step.generation,
                    "Dropping stale fast-forward step from before a re-anchor"
                );
                continue;
            }
            // if the step number is ahead of local nodes vdf steps
            if global_step_number < proposed_ff_step.global_step_number {
                debug!(
                    "Fastforward Step {:?} with Seed {:?}",
                    proposed_ff_step.global_step_number, proposed_ff_step.step
                );

                // FF replays validated steps only. Per-step reset seed, not tip next_seed.
                let mut ff_snapshot = None;
                if let Some(snapshot) = block_provider
                    .canonical_vdf_snapshot(proposed_ff_step.global_step_number.saturating_sub(1))
                {
                    next_reset_seed = snapshot.reset_seed_for_step;
                    canonical_global_step_number = snapshot.vdf_info.global_step_number;
                    ff_snapshot = Some(snapshot);
                }

                // Production startup (`create_state`) enforces a one-based
                // genesis contract (`global_step_number >= 1`), so for every
                // production fast-forward step `store_step_chained` verifies
                // `proposed_ff_step.prev_step` atomically against the raw
                // (unfolded) tail in `vdf_state.seeds`. Only empty-state test
                // harnesses start at `global_step_number == 0`, where step 1
                // has no buffer tail to compare against.
                let prev_step = global_step_number;
                let Some(returned) = store_step(
                    proposed_ff_step.step,
                    Some(proposed_ff_step.prev_step),
                    proposed_ff_step.verified,
                    &vdf_state,
                    proposed_ff_step.global_step_number,
                    canonical_global_step_number,
                ) else {
                    error!(
                        vdf.proposed_step = proposed_ff_step.global_step_number,
                        "VDF thread exiting: store_step failed during fast-forward (lock poisoned)"
                    );
                    return;
                };
                if returned == prev_step {
                    // Gap or cross-branch predecessor mismatch rejected — leave
                    // hash and global_step_number untouched so the VDF state
                    // stays consistent. Normal stepping will close any gap.
                    warn!(
                        prev = prev_step,
                        proposed = proposed_ff_step.global_step_number,
                        "Fast-forward step rejected (gap or predecessor mismatch); leaving VDF state unchanged"
                    );
                    continue;
                }
                global_step_number = returned;
                hash = proposed_ff_step.step;
                chain_sync_state.record_vdf_step(global_step_number);
                metrics::record_vdf_global_step(global_step_number);
                let ff_fold_seed = if vdf_reset_frequency > 0
                    && global_step_number > 0
                    && global_step_number.is_multiple_of(vdf_reset_frequency)
                {
                    let seed = ff_snapshot
                        .as_ref()
                        .filter(|s| {
                            s.vdf_info.global_step_number > 0
                                && global_step_number >= s.vdf_info.global_step_number
                        })
                        .map_or(next_reset_seed, |s| {
                            tip_child_reset_seed(
                                s.vdf_info.global_step_number,
                                s.vdf_info.seed,
                                s.vdf_info.next_seed,
                                global_step_number,
                                global_step_number.saturating_add(1),
                                vdf_reset_frequency,
                            )
                        });
                    free_run_folds.insert(global_step_number, seed);
                    seed
                } else {
                    next_reset_seed
                };
                hash = process_reset(global_step_number, hash, vdf_reset_frequency, ff_fold_seed);
            } else {
                debug!(
                    "Fastforward Step {} is not ahead of {}",
                    proposed_ff_step.global_step_number, global_step_number
                );
            }
        }

        let canonical_snapshot = block_provider.canonical_vdf_snapshot(global_step_number);
        if let Some(CanonicalVdfSnapshot {
            ref vdf_info,
            confirmed_global_step_number,
            reset_seed_for_step,
        }) = canonical_snapshot
        {
            next_reset_seed = reset_seed_for_step;
            canonical_global_step_number = vdf_info.global_step_number;
            free_run_folds.retain(|&b, _| b >= canonical_global_step_number);
            debug!(
                "Canonical global step number: {}, next reset seed: {:?}, prev output: {:?}, confirmed step: {}, global_step: {:?}",
                canonical_global_step_number,
                next_reset_seed,
                vdf_info.prev_output,
                confirmed_global_step_number,
                global_step_number
            );

            // Unified self-healing (replaces the #1447 confirmation gate so
            // slow chains can never deadlock at a reset boundary):
            //
            // 1. Canonical tip output check: if our buffer already covers
            //    `c_step` and disagrees with `vdf_info.output` (shallow reorg,
            //    deep reorg, or a late block that folded a different seed than
            //    free-run guessed), mark the buffer suspect so `block_tree_service`
            //    wakes immediately via `wait_for_suspect` and sends a `ReanchorRequest`.
            let c_step = vdf_info.global_step_number;
            let c_output = vdf_info.output;
            if !reanchor_signals.is_buffer_suspect()
                && c_step > 0
                && c_output != H256::zero()
                && c_step <= global_step_number
            {
                let tip_matches = match vdf_state.read() {
                    Ok(guard) => match guard.get_steps(ii(c_step, c_step)) {
                        Ok(stored) => stored.0[0] == c_output,
                        Err(_) => true,
                    },
                    Err(_) => {
                        error!(
                            "VDF state read lock poisoned during canonical tip check; exiting VDF thread"
                        );
                        return;
                    }
                };
                if !tip_matches {
                    warn!(
                        vdf.c_step = c_step,
                        vdf.global_step_number = global_step_number,
                        "Local VDF buffer disagrees with canonical tip output; marking buffer suspect for re-anchor"
                    );
                    reanchor_signals.mark_buffer_suspect();
                }
            }

            // 2. Free-run boundary fold check (above canonical tip): when
            //    mining is enabled and `buffer[c_step]` still matches canonical,
            //    verify every recorded boundary fold `b >= c_step` against the
            //    seed a child of the canonical tip would fold. On a mismatch
            //    (e.g. a shallow reorg before `b`, a late block that updated
            //    `tip.next_seed`, or a boundary tip whose free-run reached
            //    `c_step + reset_frequency`), recompute ONLY `(b..=live_step]`
            //    in place without touching MDBX or blocking on `block_tree_service`.
            if !reanchor_signals.is_buffer_suspect()
                && is_mining_enabled.load(std::sync::atomic::Ordering::Relaxed)
                && c_step > 0
                && global_step_number > c_step
                && vdf_reset_frequency > 0
            {
                let first_stale_boundary = free_run_folds
                    .iter()
                    .find(|&(&boundary, &folded)| {
                        boundary >= c_step
                            && boundary < global_step_number
                            && folded
                                != tip_child_reset_seed(
                                    c_step,
                                    vdf_info.seed,
                                    vdf_info.next_seed,
                                    boundary,
                                    global_step_number,
                                    vdf_reset_frequency,
                                )
                    })
                    .map(|(&boundary, _)| boundary);

                if let Some(stale_boundary) = first_stale_boundary {
                    warn!(
                        vdf.stale_boundary = stale_boundary,
                        vdf.c_step = c_step,
                        vdf.global_step_number = global_step_number,
                        "Free-run VDF boundary fold disagrees with canonical tip; recomputing tail in place"
                    );
                    reanchor_signals.set_recompute_in_progress(true);
                    let outcome = recompute_free_run_tail_in_place(
                        stale_boundary,
                        c_step,
                        vdf_info.seed,
                        vdf_info.next_seed,
                        config,
                        &vdf_state,
                        global_step_number,
                        &free_run_folds,
                        &mut checkpoints,
                        &shutdown_token,
                        &mut fast_forward_receiver,
                        &mut pending_fast_forward,
                        &reanchor_signals,
                    );
                    match outcome {
                        ReanchorOutcome::Healed {
                            new_step,
                            new_hash,
                            new_next_seed,
                            new_free_run_folds,
                        } => {
                            global_step_number = new_step;
                            hash = new_hash;
                            next_reset_seed = new_next_seed;
                            free_run_folds = new_free_run_folds;
                            reanchor_signals.record_heal_applied();
                            reanchor_signals.set_recompute_in_progress(false);
                            info!(
                                vdf.stale_boundary = stale_boundary,
                                vdf.global_step_number = global_step_number,
                                "Recomputed stale free-run VDF tail in place"
                            );
                            broadcast_mining_service.broadcast_reanchored();
                        }
                        ReanchorOutcome::Skipped => {
                            reanchor_signals.set_recompute_in_progress(false);
                            reanchor_signals.mark_buffer_suspect();
                        }
                        ReanchorOutcome::PoisonedLock => {
                            reanchor_signals.set_recompute_in_progress(false);
                            return;
                        }
                    }
                    continue;
                }
            }
        }

        // Pause free-run while suspect; FF of validated steps still runs above.
        // Free-run is NEVER gated on block confirmation (see
        // `design/docs/vdf-reset-seed-fork-handling.md`).
        let buffer_suspect = reanchor_signals.is_buffer_suspect();

        if !is_mining_enabled.load(std::sync::atomic::Ordering::Relaxed) || buffer_suspect {
            if buffer_suspect {
                debug!(
                    vdf.global_step_number = global_step_number,
                    "VDF free-run paused: seed buffer suspect pending re-anchor heal"
                );
            }
            // During sync we pause local VDF mining, but trusted-peer catch-up
            // still depends on this loop consuming fast-forward steps promptly.
            // A 200ms sleep here limits that path to ~5 wakeups/sec.
            let pause_duration = if !buffer_suspect
                && !is_mining_enabled.load(std::sync::atomic::Ordering::Relaxed)
                && chain_sync_state.is_syncing()
            {
                PAUSED_SYNC_FAST_FORWARD_SLEEP
            } else {
                PAUSED_VDF_LOOP_SLEEP
            };
            let pause_now = Instant::now();
            if last_paused_log
                .is_none_or(|last| pause_now.duration_since(last) >= PAUSED_LOG_INTERVAL)
            {
                debug!(
                    vdf.global_step_number = global_step_number,
                    vdf.canonical_global_step_number = canonical_global_step_number,
                    "VDF free-run paused; draining fast-forward steps every {pause_duration:?}"
                );
                last_paused_log = Some(pause_now);
            }
            std::thread::sleep(pause_duration);
            continue;
        }

        let now = Instant::now();

        let salt = U256::from(step_number_to_salt_number(config, global_step_number));

        vdf_sha(
            salt,
            &mut hash,
            config.num_checkpoints_in_vdf_step,
            config.num_iterations_per_checkpoint(),
            &mut checkpoints,
        );

        let elapsed = now.elapsed();
        debug!("Vdf step duration: {:.2?}", elapsed);

        // Pad a fast core out to the floor. The hash count is unchanged.
        let min_step = if config.throttle {
            THROTTLED_STEP_DURATION
        } else {
            MIN_LOCAL_STEP_DURATION
        };
        if let Some(rest) = min_step.checked_sub(elapsed) {
            std::thread::sleep(rest);
        }

        let Some(returned) = store_step(
            hash,
            None,
            true,
            &vdf_state,
            global_step_number + 1,
            canonical_global_step_number,
        ) else {
            error!(
                vdf.global_step_number = global_step_number,
                "VDF thread exiting: store_step failed during local stepping (lock poisoned)"
            );
            return;
        };
        global_step_number = returned;
        chain_sync_state.record_vdf_step(global_step_number);
        metrics::record_vdf_global_step(global_step_number);
        info!("Seed created {} step number {}", hash, global_step_number);

        broadcast_mining_service.broadcast(
            Seed(hash),
            H256List(checkpoints.clone()), // clone: checkpoints reused across loop iterations
            global_step_number,
        );

        let local_fold_seed = if vdf_reset_frequency > 0
            && global_step_number > 0
            && global_step_number.is_multiple_of(vdf_reset_frequency)
        {
            let seed = canonical_snapshot
                .as_ref()
                .filter(|s| {
                    s.vdf_info.global_step_number > 0
                        && global_step_number >= s.vdf_info.global_step_number
                })
                .map_or(next_reset_seed, |s| {
                    tip_child_reset_seed(
                        s.vdf_info.global_step_number,
                        s.vdf_info.seed,
                        s.vdf_info.next_seed,
                        global_step_number,
                        global_step_number.saturating_add(1),
                        vdf_reset_frequency,
                    )
                });
            free_run_folds.insert(global_step_number, seed);
            seed
        } else {
            next_reset_seed
        };
        hash = process_reset(
            global_step_number,
            hash,
            vdf_reset_frequency,
            local_fold_seed,
        );
    }
    debug!(vdf.global_step_number = ?global_step_number, "VDF thread stopped");
}

#[must_use]
pub fn process_reset(
    global_step_number: u64,
    hash: H256,
    reset_frequency: u64,
    reset_seed: H256,
) -> H256 {
    if global_step_number.is_multiple_of(reset_frequency) {
        info!(
            "Reset seed {:?} applied to step {}",
            reset_seed, global_step_number
        );
        apply_reset_seed(hash, reset_seed)
    } else {
        hash
    }
}

/// Fold the reset-boundary entropy into a VDF ANCHOR hash before it seeds [`run_vdf`].
///
/// The step buffer stores RAW step outputs — `process_reset` applies the reset fold to the carried
/// hash only AFTER a step is stored (the loop tail), and fast-forward stores values verbatim. So a
/// hash read back from the buffer via `get_last_step_and_seed` at (re-)anchor time is unfolded. When
/// the anchor `step` is itself a reset boundary, the first `vdf_sha` for `step + 1` must run on the
/// hash WITH boundary `step`'s reset folded in, or that first step diverges from the canonical
/// lineage. This is rare (only when the anchor lands exactly on a boundary) and non-safety
/// (validation recomputes from each block's own seed), but it mis-steps local mining until it heals.
///
/// `seed` is boundary `step`'s reset seed: the anchoring block's OWN `vdf_limiter_info.seed`. When a
/// block's step range contains a reset boundary, `IrysBlockHeader::set_seeds` pins that boundary's
/// entropy in `seed` (while `next_seed` targets the NEXT boundary above the block — what the loop
/// applies going forward). A no-op when `step` is not a boundary.
#[must_use]
pub fn reset_applied_anchor_hash(reset_frequency: u64, step: u64, hash: H256, seed: H256) -> H256 {
    process_reset(step, hash, reset_frequency, seed)
}

/// Drain bounded fast-forward input between recomputed tail steps so validation
/// never hits a send-timeout panic while a long rewrite/re-anchor is running.
/// Steps already covered by `target_step` (or from an older generation) are
/// dropped; strictly future steps are deferred to `pending_fast_forward`.
fn drain_fast_forward_during_rewrite(
    fast_forward_receiver: &mut Receiver<Traced<VdfStep>>,
    pending_fast_forward: &mut VecDeque<Traced<VdfStep>>,
    reanchor_signals: &ReanchorSignals,
    target_step: u64,
) {
    let min_generation = reanchor_signals.generation();
    while let Ok(traced_step) = fast_forward_receiver.try_recv() {
        let step = &traced_step.inner;
        if step.generation < min_generation || step.global_step_number <= target_step {
            continue;
        }
        pending_fast_forward.push_back(traced_step);
    }
}

/// Outcome of an [`apply_reanchor`] or [`recompute_free_run_tail_in_place`] attempt.
enum ReanchorOutcome {
    /// The buffer was rewritten to canonical. Carries the loop's resulting
    /// `new_step` (`live_step.max(c_step)`), running `hash` (the seed feeding
    /// `new_step + 1`), `next_reset_seed`, and updated free-run boundary folds.
    Healed {
        new_step: u64,
        new_hash: H256,
        new_next_seed: H256,
        new_free_run_folds: BTreeMap<u64, H256>,
    },
    /// The request was not applied and the buffer is untouched (unusable window
    /// or shutdown mid-recompute).
    Skipped,
    /// The state write lock was poisoned; the caller must exit the VDF thread.
    PoisonedLock,
}

/// Apply a re-anchor: write canonical `[floor, c_step]` and recompute any
/// free-run tail `(c_step, live_step]` using `tip_child_reset_seed` across as
/// many boundaries as the tail spans (never skipping on a second boundary).
/// When `c_step > live_step` (e.g. adopting a competing branch whose validation
/// skipped fast-forward), advances the step counter monotonically to `c_step`
/// with no tail recompute. Drains `fast_forward_receiver` between recomputed
/// steps so the bounded channel never stalls validation.
#[expect(
    clippy::too_many_arguments,
    reason = "re-anchor needs channel/signal handles to drain fast-forward input during long tail recomputes"
)]
#[must_use]
fn apply_reanchor(
    request: ReanchorRequest,
    config: &irys_types::VdfConfig,
    vdf_state: &AtomicVdfState,
    live_step: u64,
    checkpoints: &mut [H256],
    shutdown_token: &CancellationToken,
    fast_forward_receiver: &mut Receiver<Traced<VdfStep>>,
    pending_fast_forward: &mut VecDeque<Traced<VdfStep>>,
    reanchor_signals: &ReanchorSignals,
) -> ReanchorOutcome {
    let ReanchorRequest {
        mut canonical_seeds,
        c_step,
        seed,
        next_seed,
    } = request;
    let reset_frequency = config.reset_frequency as u64;

    let Some(tip_seed) = canonical_seeds.back().map(|s| s.0) else {
        warn!(
            c_step,
            live_step, "VDF re-anchor request had no seeds; skipping"
        );
        return ReanchorOutcome::Skipped;
    };
    let target_step = live_step.max(c_step);
    let mut new_free_run_folds = BTreeMap::new();

    // Free-run tail: same salt → vdf_sha → `tip_child_reset_seed` boundary fold
    // as the main loop. Empty when `c_step >= live_step`.
    let mut running = if reset_frequency > 0 && c_step > 0 && c_step.is_multiple_of(reset_frequency)
    {
        let fold_seed = tip_child_reset_seed(
            c_step,
            seed,
            next_seed,
            c_step,
            target_step,
            reset_frequency,
        );
        new_free_run_folds.insert(c_step, fold_seed);
        process_reset(c_step, tip_seed, reset_frequency, fold_seed)
    } else {
        tip_seed
    };

    for step in (c_step + 1)..=target_step {
        if shutdown_token.is_cancelled() {
            warn!(
                c_step,
                live_step, step, "VDF re-anchor aborted by shutdown; buffer left untouched"
            );
            return ReanchorOutcome::Skipped;
        }
        drain_fast_forward_during_rewrite(
            fast_forward_receiver,
            pending_fast_forward,
            reanchor_signals,
            target_step,
        );
        let salt = U256::from(step_number_to_salt_number(config, step - 1));
        let mut step_seed = running;
        vdf_sha(
            salt,
            &mut step_seed,
            config.num_checkpoints_in_vdf_step,
            config.num_iterations_per_checkpoint(),
            checkpoints,
        );
        canonical_seeds.push_back(Seed(step_seed));
        running = if reset_frequency > 0 && step.is_multiple_of(reset_frequency) {
            let fold_seed =
                tip_child_reset_seed(c_step, seed, next_seed, step, target_step, reset_frequency);
            new_free_run_folds.insert(step, fold_seed);
            process_reset(step, step_seed, reset_frequency, fold_seed)
        } else {
            step_seed
        };
    }

    match vdf_state.write() {
        Ok(mut guard) => guard.reanchor_seeds_to(canonical_seeds, target_step, c_step),
        Err(_) => {
            error!("VDF state write lock poisoned during re-anchor; exiting VDF thread");
            return ReanchorOutcome::PoisonedLock;
        }
    }

    ReanchorOutcome::Healed {
        new_step: target_step,
        new_hash: running,
        new_next_seed: next_seed,
        new_free_run_folds,
    }
}

/// In-place repair when `buffer[c_step]` already matches canonical, but a
/// free-run boundary fold at `stale_boundary >= c_step` disagrees with
/// `tip_child_reset_seed`. Reuses `[stored_first..=stale_boundary]` directly
/// from `vdf_state` and recomputes only `(stale_boundary + 1)..=live_step`.
#[expect(
    clippy::too_many_arguments,
    reason = "shares the exact tail-recompute and FF-drain inputs with apply_reanchor"
)]
#[must_use]
fn recompute_free_run_tail_in_place(
    stale_boundary: u64,
    c_step: u64,
    tip_seed: H256,
    tip_next_seed: H256,
    config: &irys_types::VdfConfig,
    vdf_state: &AtomicVdfState,
    live_step: u64,
    existing_folds: &BTreeMap<u64, H256>,
    checkpoints: &mut [H256],
    shutdown_token: &CancellationToken,
    fast_forward_receiver: &mut Receiver<Traced<VdfStep>>,
    pending_fast_forward: &mut VecDeque<Traced<VdfStep>>,
    reanchor_signals: &ReanchorSignals,
) -> ReanchorOutcome {
    let reset_frequency = config.reset_frequency as u64;
    let mut prefix: VecDeque<Seed> = match vdf_state.read() {
        Ok(guard) => {
            let stored_len = guard.seeds.len() as u64;
            let stored_last = guard.current_step();
            if stored_len == 0 || stored_last != live_step {
                return ReanchorOutcome::Skipped;
            }
            let stored_first = stored_last.saturating_sub(stored_len) + 1;
            if stale_boundary < stored_first || stale_boundary > stored_last {
                return ReanchorOutcome::Skipped;
            }
            let prefix_len = usize::try_from(stale_boundary - stored_first + 1).unwrap_or(0);
            guard.seeds.iter().take(prefix_len).cloned().collect()
        }
        Err(_) => {
            error!("VDF state read lock poisoned during free-run tail recompute; exiting");
            return ReanchorOutcome::PoisonedLock;
        }
    };
    let Some(anchor_seed) = prefix.back().map(|s| s.0) else {
        return ReanchorOutcome::Skipped;
    };

    let mut new_free_run_folds: BTreeMap<u64, H256> = existing_folds
        .iter()
        .filter(|&(&b, _)| b >= c_step && b < stale_boundary)
        .map(|(&b, &s)| (b, s))
        .collect();

    let fold_seed = tip_child_reset_seed(
        c_step,
        tip_seed,
        tip_next_seed,
        stale_boundary,
        live_step,
        reset_frequency,
    );
    new_free_run_folds.insert(stale_boundary, fold_seed);
    let mut running = process_reset(stale_boundary, anchor_seed, reset_frequency, fold_seed);

    for step in (stale_boundary + 1)..=live_step {
        if shutdown_token.is_cancelled() {
            return ReanchorOutcome::Skipped;
        }
        drain_fast_forward_during_rewrite(
            fast_forward_receiver,
            pending_fast_forward,
            reanchor_signals,
            live_step,
        );
        let salt = U256::from(step_number_to_salt_number(config, step - 1));
        let mut step_seed = running;
        vdf_sha(
            salt,
            &mut step_seed,
            config.num_checkpoints_in_vdf_step,
            config.num_iterations_per_checkpoint(),
            checkpoints,
        );
        prefix.push_back(Seed(step_seed));
        running = if reset_frequency > 0 && step.is_multiple_of(reset_frequency) {
            let next_fold = tip_child_reset_seed(
                c_step,
                tip_seed,
                tip_next_seed,
                step,
                live_step,
                reset_frequency,
            );
            new_free_run_folds.insert(step, next_fold);
            process_reset(step, step_seed, reset_frequency, next_fold)
        } else {
            step_seed
        };
    }

    match vdf_state.write() {
        Ok(mut guard) => guard.reanchor_seeds_to(prefix, live_step, c_step),
        Err(_) => {
            error!("VDF state write lock poisoned during free-run tail recompute; exiting");
            return ReanchorOutcome::PoisonedLock;
        }
    }

    ReanchorOutcome::Healed {
        new_step: live_step,
        new_hash: running,
        new_next_seed: tip_next_seed,
        new_free_run_folds,
    }
}

/// Returns `None` if the VDF state write lock is poisoned, so the VDF loop can
/// exit gracefully rather than re-panic on `expect`/`unwrap`. On `Some(step)`,
/// `step` is the new global step (which may equal `new_global_step_number - 1`
/// if a gap was detected and ignored — see `VdfState::store_step`).
#[must_use]
fn store_step(
    hash: H256,
    expected_prev_seed: Option<H256>,
    verified: bool,
    vdf_state: &AtomicVdfState,
    new_global_step_number: u64,
    canonical_global_step_number: u64,
) -> Option<u64> {
    let mut vdf_guard = match vdf_state.write() {
        Ok(guard) => guard,
        Err(_) => {
            error!("VDF state write lock poisoned; exiting VDF thread");
            return None;
        }
    };

    vdf_guard.set_canonical_step(canonical_global_step_number);
    // VdfState owns the single step counter; store_step_chained publishes it
    // under this write guard only if contiguous and matching expected_prev_seed.
    let global_step_number = vdf_guard.store_step_chained(
        Seed(hash),
        expected_prev_seed,
        verified,
        new_global_step_number,
    );
    Some(global_step_number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::test_helpers::mocked_vdf_service;
    use crate::state::{CancelEnum, VdfController, VdfStateReadonly, vdf_steps_are_valid};
    use crate::vdf_sha_verification;
    use irys_types::*;
    use nodit::interval::ii;
    use std::sync::atomic::AtomicU8;
    use std::{sync::Arc, time::Duration};
    use tokio::sync::mpsc;
    use tokio_util::sync::CancellationToken;
    use tracing::{debug, level_filters::LevelFilter};
    use tracing_subscriber::{fmt::SubscriberBuilder, util::SubscriberInitExt as _};

    /// Enable mining on a mocked VDF state. `run_vdf` reads the mining flag from
    /// the state (the SSOT `Arc<AtomicBool>`), so tests toggle it there rather
    /// than passing a separate flag argument.
    fn enable_mining(vdf_state: &AtomicVdfState) {
        VdfController::new(&vdf_state.read().unwrap().mining_flag()).start();
    }

    struct MockMining;

    impl MiningBroadcaster for MockMining {
        fn broadcast(&self, _seed: Seed, _checkpoints: H256List, _global_step: u64) {}
        fn broadcast_reanchored(&self) {}
    }

    struct MockBlockProvider(pub IrysBlockHeader);

    impl MockBlockProvider {
        fn new() -> Self {
            Self(IrysBlockHeader::new_mock_header())
        }
    }

    impl BlockProvider for MockBlockProvider {
        fn canonical_vdf_snapshot(&self, _step_number: u64) -> Option<CanonicalVdfSnapshot> {
            Some(CanonicalVdfSnapshot {
                vdf_info: self.0.vdf_limiter_info.clone(),
                // The mock holds a single block, so the tip is also the confirmed tip.
                confirmed_global_step_number: self.0.vdf_limiter_info.global_step_number,
                reset_seed_for_step: self.0.vdf_limiter_info.next_seed,
            })
        }
    }

    fn init_tracing() {
        let _ = SubscriberBuilder::default()
            .with_max_level(LevelFilter::DEBUG)
            .finish()
            .try_init();
    }

    #[tokio::test]
    async fn test_vdf_step() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut checkpoints: Vec<H256> =
            vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
        let mut hash: H256 = H256::random();
        let original_hash = hash;
        let salt: U256 = U256::from(10);

        init_tracing();

        debug!("VDF difficulty: {}", config.vdf.sha_1s_difficulty);
        let now = Instant::now();
        vdf_sha(
            salt,
            &mut hash,
            config.vdf.num_checkpoints_in_vdf_step,
            config.vdf.num_iterations_per_checkpoint(),
            &mut checkpoints,
        );
        let elapsed = now.elapsed();
        debug!("vdf step: {:.2?}", elapsed);

        let now = Instant::now();
        let checkpoints2 = vdf_sha_verification(
            salt,
            original_hash,
            config.vdf.num_checkpoints_in_vdf_step,
            config.vdf.num_iterations_per_checkpoint(),
        );
        let elapsed = now.elapsed();
        debug!("vdf original code verification: {:.2?}", elapsed);

        assert_eq!(checkpoints, checkpoints2, "Should be equal");
    }

    #[tokio::test]
    async fn test_vdf_service() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 2;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
        let config = Config::new_with_random_peer_id(node_config);

        let seed = H256::random();
        let reset_seed = H256::random();

        init_tracing();

        let broadcast_mining_service = MockMining;
        let (_, ff_step_receiver) = mpsc::channel::<Traced<VdfStep>>(16);

        let vdf_state = mocked_vdf_service(&config);
        let vdf_steps_guard = VdfStateReadonly::new(vdf_state.clone());
        enable_mining(&vdf_state);

        let mut mock_header = IrysBlockHeader::new_mock_header();
        // Set global step number to 2 to simulate a scenario where canonical chain progresses
        mock_header.vdf_limiter_info.global_step_number = 2;
        mock_header.vdf_limiter_info.next_seed = reset_seed;

        let chain_sync_state = ChainSyncState::new(false, false);
        let shutdown_token = CancellationToken::new();
        let vdf_thread_handler = std::thread::spawn({
            let config = config.clone();
            let shutdown_token = shutdown_token.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    0,
                    seed,
                    reset_seed,
                    ff_step_receiver,
                    crate::reanchor_channel().1,
                    crate::vdf_utils::ReanchorSignals::new(),
                    broadcast_mining_service,
                    vdf_state.clone(),
                    MockBlockProvider(mock_header),
                    chain_sync_state,
                    shutdown_token,
                )
            }
        });

        // wait for some vdf steps
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        vdf_steps_guard
            .wait_for_step(5, cancel, Duration::from_secs(5))
            .await
            .expect("VDF should reach step 5");

        let step_num = vdf_steps_guard.read().current_step();

        assert!(
            step_num > 4,
            "Should have more than 4 seeds, only have {}",
            step_num
        );

        // get last 4 steps
        let steps = vdf_steps_guard
            .read()
            .get_steps(ii(step_num - 3, step_num))
            .unwrap();

        // calculate last step checkpoints
        let salt = U256::from(step_number_to_salt_number(&config.vdf, step_num - 1_u64));
        let mut seed = steps[2];

        let mut checkpoints: Vec<H256> =
            vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
        if step_num > 0 && (step_num - 1).is_multiple_of(config.vdf.reset_frequency as u64) {
            seed = apply_reset_seed(seed, reset_seed);
        }
        vdf_sha(
            salt,
            &mut seed,
            config.vdf.num_checkpoints_in_vdf_step,
            config.vdf.num_iterations_per_checkpoint(),
            &mut checkpoints,
        );

        let vdf_info = VDFLimiterInfo {
            global_step_number: step_num,
            output: steps[3],
            prev_output: steps[0],
            steps: H256List(steps.0[1..=3].into()),
            last_step_checkpoints: H256List(checkpoints),
            seed: reset_seed,
            ..VDFLimiterInfo::default()
        };

        let pool = crate::build_verification_pool(&config.vdf);

        assert!(
            vdf_steps_are_valid(
                &pool,
                &vdf_info,
                &config.vdf,
                &vdf_steps_guard,
                Arc::new(AtomicU8::new(CancelEnum::Continue as u8))
            )
            .is_ok(),
            "Invalid VDF"
        );

        // Send shutdown signal
        shutdown_token.cancel();

        // Wait for vdf thread to finish
        vdf_thread_handler.join().unwrap();
    }

    #[tokio::test]
    async fn free_run_steps_validate_against_the_buffer() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 2;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
        let config = Config::new_with_random_peer_id(node_config);

        let seed = H256::random();
        let reset_seed = H256::random();

        init_tracing();

        let broadcast_mining_service = MockMining;
        let (_, ff_step_receiver) = mpsc::channel::<Traced<VdfStep>>(16);

        let vdf_state = mocked_vdf_service(&config);
        let vdf_steps_guard = VdfStateReadonly::new(vdf_state.clone());
        enable_mining(&vdf_state);

        let mut mock_header = IrysBlockHeader::new_mock_header();
        mock_header.vdf_limiter_info.next_seed = reset_seed;

        let chain_sync_state = ChainSyncState::new(false, false);
        let shutdown_token = CancellationToken::new();
        let vdf_thread_handler = std::thread::spawn({
            let config = config.clone();
            let shutdown_token = shutdown_token.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    0,
                    seed,
                    reset_seed,
                    ff_step_receiver,
                    crate::reanchor_channel().1,
                    crate::vdf_utils::ReanchorSignals::new(),
                    broadcast_mining_service,
                    vdf_state.clone(),
                    MockBlockProvider(mock_header),
                    chain_sync_state,
                    shutdown_token,
                )
            }
        });

        // Free-run crosses reset boundaries without waiting for blocks to confirm.
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        vdf_steps_guard
            .wait_for_step(9, Arc::clone(&cancel), Duration::from_secs(5))
            .await
            .expect("VDF should free-run across multiple reset boundaries");

        // Send shutdown signal before reading a deterministic window.
        shutdown_token.cancel();
        vdf_thread_handler.join().unwrap();

        let step_num = vdf_steps_guard.read().current_step();
        assert!(step_num >= 9, "expected at least step 9, got {step_num}");

        // get last 3 steps (steps step_num-2..=step_num)
        let steps = vdf_steps_guard
            .read()
            .get_steps(ii(step_num - 2, step_num))
            .unwrap();

        // calculate last step checkpoints (step_num starts from step_num-1 = steps[1])
        let salt = U256::from(step_number_to_salt_number(&config.vdf, step_num - 1_u64));
        let mut seed = steps[1];

        let mut checkpoints: Vec<H256> =
            vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
        if step_num > 0 && (step_num - 1).is_multiple_of(config.vdf.reset_frequency as u64) {
            seed = apply_reset_seed(seed, reset_seed);
        }
        vdf_sha(
            salt,
            &mut seed,
            config.vdf.num_checkpoints_in_vdf_step,
            config.vdf.num_iterations_per_checkpoint(),
            &mut checkpoints,
        );

        let vdf_info = VDFLimiterInfo {
            global_step_number: step_num,
            output: steps[2],
            prev_output: steps[0],
            steps: H256List(steps.0[1..=2].into()),
            last_step_checkpoints: H256List(checkpoints),
            seed: reset_seed,
            ..VDFLimiterInfo::default()
        };

        let pool = crate::build_verification_pool(&config.vdf);

        assert!(
            vdf_steps_are_valid(
                &pool,
                &vdf_info,
                &config.vdf,
                &vdf_steps_guard,
                Arc::new(AtomicU8::new(CancelEnum::Continue as u8))
            )
            .is_ok(),
            "Invalid VDF"
        );
    }

    #[tokio::test]
    async fn fast_forward_remains_responsive_while_syncing_with_mining_paused() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 2;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
        let config = Config::new_with_random_peer_id(node_config);

        let current_seed = H256::random();
        let reset_seed = H256::random();
        let (ff_step_sender, ff_step_receiver) = mpsc::channel::<Traced<VdfStep>>(16);
        // Mining stays disabled (mocked_vdf_service defaults the flag to false):
        // this test exercises the fast-forward path while mining is paused.
        let vdf_state = mocked_vdf_service(&config);
        let vdf_steps_guard = VdfStateReadonly::new(vdf_state.clone());
        let chain_sync_state = ChainSyncState::new(true, false);
        let shutdown_token = CancellationToken::new();

        let vdf_thread_handler = std::thread::spawn({
            let config = config.clone();
            let vdf_state = vdf_state.clone();
            let chain_sync_state = chain_sync_state.clone();
            let shutdown_token = shutdown_token.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    0,
                    current_seed,
                    reset_seed,
                    ff_step_receiver,
                    crate::reanchor_channel().1,
                    crate::vdf_utils::ReanchorSignals::new(),
                    MockMining,
                    vdf_state,
                    MockBlockProvider::new(),
                    chain_sync_state,
                    shutdown_token,
                )
            }
        });

        // Let the VDF loop enter its paused path before queuing a fast-forward step.
        tokio::time::sleep(Duration::from_millis(20)).await;

        ff_step_sender
            .send(Traced::new(VdfStep {
                step: H256::random(),
                global_step_number: 1,
                prev_step: H256::zero(),
                verified: true,
                generation: 0,
            }))
            .await
            .unwrap();

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        tokio::time::timeout(
            Duration::from_millis(100),
            vdf_steps_guard.wait_for_step(1, cancel, Duration::from_secs(30)),
        )
        .await
        .expect("fast-forward step should be applied promptly while syncing")
        .expect("wait_for_step should not error");

        shutdown_token.cancel();
        vdf_thread_handler.join().unwrap();
    }

    /// Poisons the `vdf_state` RwLock, then drives `run_vdf`. Before F3 the
    /// thread re-panicked at `vdf_state.read().unwrap()` (line 68). After F3
    /// the entry-time read returns a graceful `return`, so `run_vdf` exits
    /// without panicking and the thread join is `Ok(())`.
    #[test]
    fn run_vdf_returns_gracefully_on_poisoned_state_lock() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let vdf_state = mocked_vdf_service(&config);

        // Poison the lock by panicking inside a write guard from another thread.
        let poisoner_state = vdf_state.clone(); // clone: Arc handle for poisoner thread
        let _ = std::thread::spawn(move || {
            let _guard = poisoner_state.write().unwrap();
            panic!("deliberate poison");
        })
        .join();
        assert!(
            vdf_state.is_poisoned(),
            "lock must be poisoned to exercise the path"
        );

        let (_ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        // Lock is already poisoned; run_vdf bails at the entry-time read before
        // it ever reads the mining flag, so no need to enable mining here.
        let chain_sync_state = ChainSyncState::new(false, false);
        let shutdown_token = CancellationToken::new();
        let signals = crate::vdf_utils::ReanchorSignals::new();
        let thread_signals = signals.clone(); // clone: shared flags for the VDF thread

        let join_result = std::thread::spawn(move || {
            run_vdf(
                &config.vdf,
                0,
                H256::zero(),
                H256::zero(),
                ff_rx,
                crate::reanchor_channel().1,
                thread_signals,
                MockMining,
                vdf_state,
                MockBlockProvider::new(),
                chain_sync_state,
                shutdown_token,
            )
        })
        .join();

        assert!(
            join_result.is_ok(),
            "run_vdf must not panic on poisoned state lock; got: {:?}",
            join_result.err()
        );
        assert!(
            !signals.is_stopped_for_shutdown(),
            "a poisoned-lock exit is a dead VDF thread, not a shutdown stop"
        );
    }

    /// The token exit is the only one that records a shutdown stop, and it does
    /// so while `run_vdf` still owns the fast-forward receiver.
    #[test]
    fn run_vdf_records_shutdown_stop_on_token_exit() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let vdf_state = mocked_vdf_service(&config);
        let (ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        let shutdown_token = CancellationToken::new();
        shutdown_token.cancel();
        let signals = crate::vdf_utils::ReanchorSignals::new();
        let thread_signals = signals.clone(); // clone: shared flags for the VDF thread

        std::thread::spawn(move || {
            run_vdf(
                &config.vdf,
                0,
                H256::zero(),
                H256::zero(),
                ff_rx,
                crate::reanchor_channel().1,
                thread_signals,
                MockMining,
                vdf_state,
                MockBlockProvider::new(),
                ChainSyncState::new(false, false),
                shutdown_token,
            );
        })
        .join()
        .expect("run_vdf must exit cleanly on a cancelled token");

        assert!(signals.is_stopped_for_shutdown());
        assert!(
            ff_tx.is_closed(),
            "run_vdf must have dropped the fast-forward receiver"
        );
    }

    /// The re-anchor generation barrier: a fast-forward step stamped with an
    /// OLDER generation than the buffer's current one is dropped, so it cannot
    /// replay onto a since-healed buffer. Proven positively: a stale step and a
    /// fresh step for the SAME slot (step 1) are queued in order; the buffer must
    /// end up holding the FRESH seed. If the stale step were applied instead of
    /// dropped, the fresh step would be a no-op (the counter already advanced) and
    /// the buffer would hold the stale seed.
    #[tokio::test]
    async fn drops_fast_forward_step_from_an_older_reanchor_generation() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let vdf_state = mocked_vdf_service(&config);
        let vdf_steps_guard = VdfStateReadonly::new(vdf_state.clone());

        // Current generation 1: one re-anchor has already been applied.
        let reanchor_signals = crate::vdf_utils::ReanchorSignals::new();
        reanchor_signals.record_heal_applied();
        let (ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);

        let stale_seed = H256::repeat_byte(0xAA);
        let fresh_seed = H256::repeat_byte(0xBB);
        // Queue the stale step (generation 0) BEFORE the fresh step (generation 1).
        ff_tx
            .send(Traced::new(VdfStep {
                step: stale_seed,
                global_step_number: 1,
                prev_step: H256::zero(),
                verified: true,
                generation: 0,
            }))
            .await
            .unwrap();
        ff_tx
            .send(Traced::new(VdfStep {
                step: fresh_seed,
                global_step_number: 1,
                prev_step: H256::zero(),
                verified: true,
                generation: 1,
            }))
            .await
            .unwrap();

        // Mining paused + syncing, so the loop only advances via fast-forward.
        let chain_sync_state = ChainSyncState::new(true, false);
        let shutdown_token = CancellationToken::new();
        let handle = std::thread::spawn({
            let config = config.clone();
            let vdf_state = vdf_state.clone();
            let reanchor_signals = reanchor_signals.clone();
            let chain_sync_state = chain_sync_state.clone();
            let shutdown_token = shutdown_token.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    0,
                    H256::zero(),
                    H256::zero(),
                    ff_rx,
                    crate::reanchor_channel().1,
                    reanchor_signals,
                    MockMining,
                    vdf_state,
                    MockBlockProvider::new(),
                    chain_sync_state,
                    shutdown_token,
                )
            }
        });

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        vdf_steps_guard
            .wait_for_step(1, cancel, Duration::from_secs(10))
            .await
            .expect("the fresh (current-generation) step must be applied");

        let steps = vdf_steps_guard
            .read()
            .get_steps(ii(1, 1))
            .expect("step 1 present");
        assert_eq!(
            steps.0,
            vec![fresh_seed],
            "the stale-generation step must be dropped, so the fresh seed wins"
        );

        shutdown_token.cancel();
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn consuming_a_reanchor_request_re_marks_the_buffer_suspect() {
        // Bounded poll over a flag the VDF thread flips from another OS thread;
        // bails rather than hangs so a regression surfaces as a test failure.
        async fn poll_until(mut cond: impl FnMut() -> bool, msg: &str) {
            for _ in 0..200 {
                if cond() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            panic!("timed out after 5s waiting for: {msg}");
        }

        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 5;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
        let config = Config::new_with_random_peer_id(node_config);

        // Poisoned buffer parked at live_step 8, values a distinct sentinel.
        let live_step = 8_u64;
        let mut state = crate::state::VdfState::new(
            1_000,
            live_step,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        );
        state.seeds = vec![Seed(H256::repeat_byte(0xEE)); live_step as usize].into();
        let vdf_state: crate::state::AtomicVdfState = Arc::new(std::sync::RwLock::new(state));

        let signals = crate::vdf_utils::ReanchorSignals::new();
        let (reanchor_tx, reanchor_rx) = crate::reanchor_channel();
        let (_ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);

        // Mining stays DISABLED: the parked loop still polls the re-anchor
        // channel each ~200ms, which is all this test drives.
        let chain_sync_state = ChainSyncState::new(false, false);
        let shutdown_token = CancellationToken::new();
        let handle = std::thread::spawn({
            let config = config.clone();
            let vdf_state = vdf_state.clone();
            let reanchor_signals = signals.clone();
            let chain_sync_state = chain_sync_state.clone();
            let shutdown_token = shutdown_token.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    live_step,
                    H256::zero(),
                    H256::zero(),
                    ff_rx,
                    reanchor_rx,
                    reanchor_signals,
                    MockMining,
                    vdf_state,
                    MockBlockProvider::new(),
                    chain_sync_state,
                    shutdown_token,
                )
            }
        });

        // (1) Mirror the gate: mark suspect, then queue a request whose tip
        // sits exactly at the live step — an empty tail, so it heals at once.
        signals.mark_buffer_suspect();
        let heal_request = crate::vdf_utils::ReanchorRequest {
            canonical_seeds: (1..=live_step)
                .map(|i| Seed(H256::from_low_u64_be(i)))
                .collect(),
            c_step: live_step,
            seed: H256::repeat_byte(0x33),
            next_seed: H256::repeat_byte(0x22),
        };
        assert!(
            reanchor_tx.try_send(heal_request),
            "VDF receiver must be live"
        );
        poll_until(|| signals.generation() == 1, "the healing request to apply").await;
        assert!(
            !signals.is_buffer_suspect(),
            "an applied heal must clear the suspect flag"
        );

        // (2) Queue a request the thread must SKIP: an empty canonical window
        // is a deterministic skip that leaves the buffer untouched. Consumed
        // only after (1) cleared suspect, so the flag can return solely via
        // the consume-time re-mark under test.
        let skip_request = crate::vdf_utils::ReanchorRequest {
            canonical_seeds: std::collections::VecDeque::new(),
            c_step: live_step,
            seed: H256::repeat_byte(0x33),
            next_seed: H256::repeat_byte(0x22),
        };
        assert!(
            reanchor_tx.try_send(skip_request),
            "VDF receiver must be live"
        );
        poll_until(
            || signals.is_buffer_suspect(),
            "consuming a re-anchor request to re-mark the buffer suspect",
        )
        .await;
        assert_eq!(
            signals.generation(),
            1,
            "a skipped re-anchor must not apply a heal"
        );

        shutdown_token.cancel();
        handle.join().unwrap();
    }

    /// Regression: a fast-forward step with a gap must not corrupt the
    /// running `hash`. Pre-fix, `hash = proposed_ff_step.step` ran before
    /// `store_step`, so a gap-rejected FF still left `hash` pointing at the
    /// future seed; the next sequential `vdf_sha` then derived a step from
    /// the wrong seed and broadcast it to peers as a fast-forward.
    /// Asserts that step 1 is the SHA-derivative of the original initial
    /// seed, not of the rejected FF's seed.
    #[tokio::test]
    async fn rejected_gap_ff_does_not_corrupt_subsequent_hash() {
        let mut node_config = NodeConfig::testing();
        // No reset within the test window so process_reset is a no-op and
        // step 1 derives directly from the initial seed.
        node_config.consensus.get_mut().vdf.reset_frequency = 1_000;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
        let config = Config::new_with_random_peer_id(node_config);

        init_tracing();

        let initial_seed = H256::random();
        let reset_seed = H256::random();
        let bad_ff_seed = H256::repeat_byte(0xAA);
        let gap_target_step: u64 = 100;

        let (ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        ff_tx
            .send(Traced::new(VdfStep {
                step: bad_ff_seed,
                global_step_number: gap_target_step,
                prev_step: H256::zero(),
                verified: true,
                generation: 0,
            }))
            .await
            .unwrap();

        let vdf_state = mocked_vdf_service(&config);
        let vdf_steps_guard = VdfStateReadonly::new(vdf_state.clone());
        enable_mining(&vdf_state);

        // Canonical far ahead so the "too far ahead" guard never pauses.
        let mut mock_header = IrysBlockHeader::new_mock_header();
        mock_header.vdf_limiter_info.global_step_number = 10_000;

        let chain_sync_state = ChainSyncState::new(false, false);
        let shutdown_token = CancellationToken::new();
        let vdf_thread = std::thread::spawn({
            let config = config.clone();
            let shutdown_token = shutdown_token.clone();
            let vdf_state = vdf_state.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    0,
                    initial_seed,
                    reset_seed,
                    ff_rx,
                    crate::reanchor_channel().1,
                    crate::vdf_utils::ReanchorSignals::new(),
                    MockMining,
                    vdf_state,
                    MockBlockProvider(mock_header),
                    chain_sync_state,
                    shutdown_token,
                )
            }
        });

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        vdf_steps_guard
            .wait_for_step(1, cancel, Duration::from_secs(5))
            .await
            .expect("VDF should produce at least step 1");
        shutdown_token.cancel();
        vdf_thread.join().unwrap();

        let step_num = vdf_steps_guard.read().current_step();
        assert!(step_num > 0, "VDF should produce sequential steps");
        assert!(
            step_num < gap_target_step,
            "gap FF must not advance the local step to its proposed value; got {step_num}"
        );

        // Step 1 must equal vdf_sha(salt(0), initial_seed). Pre-fix, the
        // bad FF seed (post-reset) would have been used instead.
        let mut expected_hash = initial_seed;
        let mut checkpoints = vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
        let salt = U256::from(step_number_to_salt_number(&config.vdf, 0));
        vdf_sha(
            salt,
            &mut expected_hash,
            config.vdf.num_checkpoints_in_vdf_step,
            config.vdf.num_iterations_per_checkpoint(),
            &mut checkpoints,
        );

        let stored_step_1 = vdf_steps_guard.read().get_steps(ii(1, 1)).unwrap()[0];
        assert_eq!(
            stored_step_1, expected_hash,
            "step 1 must derive from initial_seed, not from the rejected FF's bad seed"
        );
    }

    /// Regression: a fast-forward batch from a competing fork whose predecessor
    /// does not match the current buffer tail must be refused, preventing
    /// `[A1, B2]` splicing that would otherwise satisfy the `#1807` predecessor
    /// fast-path check for a forged block claiming `prev_output = A1, steps = [B2]`.
    #[tokio::test]
    async fn rejected_cross_branch_ff_does_not_splice_onto_buffer_tail() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 1_000;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
        let config = Config::new_with_random_peer_id(node_config);

        let branch_a_step_1 = H256::repeat_byte(0xA1);
        let branch_b_step_1 = H256::repeat_byte(0xB1);
        let branch_b_step_2 = H256::repeat_byte(0xB2);
        let branch_a_step_2 = H256::repeat_byte(0xA2);

        let vdf_state = mocked_vdf_service(&config);
        let vdf_steps_guard = VdfStateReadonly::new(vdf_state.clone());

        let (ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        // Step 1 establishes branch A at the tail.
        ff_tx
            .send(Traced::new(VdfStep {
                step: branch_a_step_1,
                global_step_number: 1,
                prev_step: H256::zero(),
                verified: true,
                generation: 0,
            }))
            .await
            .unwrap();
        // Competing fork B attempts to fast-forward step 2 chaining from B1 != A1.
        ff_tx
            .send(Traced::new(VdfStep {
                step: branch_b_step_2,
                global_step_number: 2,
                prev_step: branch_b_step_1,
                verified: true,
                generation: 0,
            }))
            .await
            .unwrap();
        // Branch A's genuine step 2 chaining from A1 must still be accepted afterwards.
        ff_tx
            .send(Traced::new(VdfStep {
                step: branch_a_step_2,
                global_step_number: 2,
                prev_step: branch_a_step_1,
                verified: true,
                generation: 0,
            }))
            .await
            .unwrap();

        let chain_sync_state = ChainSyncState::new(true, false);
        let shutdown_token = CancellationToken::new();
        let vdf_thread = std::thread::spawn({
            let config = config.clone();
            let shutdown_token = shutdown_token.clone();
            let vdf_state = vdf_state.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    0,
                    H256::repeat_byte(0x01),
                    H256::repeat_byte(0x02),
                    ff_rx,
                    crate::reanchor_channel().1,
                    crate::vdf_utils::ReanchorSignals::new(),
                    MockMining,
                    vdf_state,
                    MockBlockProvider::new(),
                    chain_sync_state,
                    shutdown_token,
                )
            }
        });

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        vdf_steps_guard
            .wait_for_step(2, cancel, Duration::from_secs(5))
            .await
            .expect("branch A step 2 should be applied after refusing branch B splice");
        shutdown_token.cancel();
        vdf_thread.join().unwrap();

        let stored = vdf_steps_guard.get_steps(ii(1, 2)).unwrap();
        assert_eq!(stored.0[0], branch_a_step_1);
        assert_eq!(
            stored.0[1], branch_a_step_2,
            "cross-branch step B2 must be rejected so A2 (not B2) occupies step 2"
        );
    }

    /// Regression for empty-state (`global_step_number == 0`) test harnesses:
    /// production `create_state` enforces one-based startup (`global_step >= 1`),
    /// but test harnesses starting `run_vdf` at step 0 with a folded anchor hash
    /// must still accept step 1 fast-forward (carrying the raw genesis hash in
    /// `prev_step`) and then enforce `prev_step` matching on step 2+.
    #[tokio::test]
    async fn empty_state_harness_accepts_step_1_ff_and_chains_step_2() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 4;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
        let config = Config::new_with_random_peer_id(node_config);

        let raw_genesis = H256::repeat_byte(0x10);
        let genesis_reset_seed = H256::repeat_byte(0x20);
        let folded_genesis = reset_applied_anchor_hash(
            config.vdf.reset_frequency as u64,
            0,
            raw_genesis,
            genesis_reset_seed,
        );
        assert_ne!(
            folded_genesis, raw_genesis,
            "step 0 anchor fold must differ from raw genesis hash"
        );

        let step_1 = H256::repeat_byte(0x31);
        let step_2 = H256::repeat_byte(0x32);

        let vdf_state = mocked_vdf_service(&config);
        let vdf_steps_guard = VdfStateReadonly::new(vdf_state.clone());

        let (ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        ff_tx
            .send(Traced::new(VdfStep {
                step: step_1,
                global_step_number: 1,
                prev_step: raw_genesis,
                verified: true,
                generation: 0,
            }))
            .await
            .unwrap();
        ff_tx
            .send(Traced::new(VdfStep {
                step: step_2,
                global_step_number: 2,
                prev_step: step_1,
                verified: true,
                generation: 0,
            }))
            .await
            .unwrap();

        let chain_sync_state = ChainSyncState::new(true, false);
        let shutdown_token = CancellationToken::new();
        let vdf_thread = std::thread::spawn({
            let config = config.clone();
            let shutdown_token = shutdown_token.clone();
            let vdf_state = vdf_state.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    0,
                    folded_genesis,
                    genesis_reset_seed,
                    ff_rx,
                    crate::reanchor_channel().1,
                    crate::vdf_utils::ReanchorSignals::new(),
                    MockMining,
                    vdf_state,
                    MockBlockProvider::new(),
                    chain_sync_state,
                    shutdown_token,
                )
            }
        });

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        vdf_steps_guard
            .wait_for_step(2, cancel, Duration::from_secs(5))
            .await
            .expect(
                "genesis-start sync must accept step 1 (with raw genesis prev_step) and step 2",
            );
        shutdown_token.cancel();
        vdf_thread.join().unwrap();

        let stored = vdf_steps_guard.get_steps(ii(1, 2)).unwrap();
        assert_eq!(stored.0, vec![step_1, step_2]);
    }

    #[derive(Clone)]
    struct ControllableBlockProvider(std::sync::Arc<std::sync::Mutex<(VDFLimiterInfo, u64)>>);
    impl ControllableBlockProvider {
        fn new(confirmed_global_step_number: u64) -> Self {
            let mut info = IrysBlockHeader::new_mock_header().vdf_limiter_info.clone();
            info.global_step_number = 0;
            info.next_seed = H256::repeat_byte(0xAB);
            Self(std::sync::Arc::new(std::sync::Mutex::new((
                info,
                confirmed_global_step_number,
            ))))
        }
        fn set_snapshot(
            &self,
            seed: H256,
            next_seed: H256,
            canonical_tip_step: u64,
            output: H256,
            confirmed_global_step_number: u64,
        ) {
            let mut g = self.0.lock().unwrap();
            g.0.seed = seed;
            g.0.next_seed = next_seed;
            g.0.global_step_number = canonical_tip_step;
            g.0.output = output;
            g.1 = confirmed_global_step_number;
        }
    }
    impl BlockProvider for ControllableBlockProvider {
        fn canonical_vdf_snapshot(&self, _step_number: u64) -> Option<CanonicalVdfSnapshot> {
            let g = self.0.lock().unwrap();
            Some(CanonicalVdfSnapshot {
                vdf_info: g.0.clone(),
                confirmed_global_step_number: g.1,
                reset_seed_for_step: g.0.next_seed,
            })
        }
    }

    /// Free-run must NEVER park waiting for block confirmation at a reset
    /// boundary: even when the canonical and confirmed steps stay stalled at 0,
    /// the loop crosses multiple reset boundaries without halting (eliminates
    /// the slow-chain confirmation-gate deadlock).
    #[tokio::test]
    async fn free_run_keeps_stepping_while_tip_is_stalled() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 4;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 4;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 4;
        let config = Config::new_with_random_peer_id(node_config);

        let initial_seed = H256::repeat_byte(0xAA);
        let provider = ControllableBlockProvider::new(0);
        let (_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        let vdf_state = mocked_vdf_service(&config);
        let vdf_steps_guard = VdfStateReadonly::new(vdf_state.clone());
        enable_mining(&vdf_state);
        let chain_sync_state = ChainSyncState::new(false, false);
        let shutdown_token = CancellationToken::new();

        let handle = std::thread::spawn({
            let config = config.clone();
            let provider = provider.clone();
            let shutdown_token = shutdown_token.clone();
            let vdf_state = vdf_state.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    0,
                    initial_seed,
                    initial_seed,
                    ff_rx,
                    crate::reanchor_channel().1,
                    crate::vdf_utils::ReanchorSignals::new(),
                    MockMining,
                    vdf_state,
                    provider,
                    chain_sync_state,
                    shutdown_token,
                )
            }
        });

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        // Crosses boundaries 4, 8, and 12 with tip/confirmed stalled at 0.
        vdf_steps_guard
            .wait_for_step(13, cancel, Duration::from_secs(5))
            .await
            .expect("free-run must cross multiple reset boundaries even while tip is stalled");

        shutdown_token.cancel();
        handle.join().unwrap();
    }

    /// Fork-aware reset-seed self-healing + #1807 validation:
    /// 1. `run_vdf` crosses boundary 8 using `loser_seed` (with tip at step 6).
    /// 2. A shallow reorg replaces the tip at step 6, changing `next_seed` to
    ///    `winner_seed` while `buffer[6]` still matches `tip.output`.
    /// 3. `run_vdf` detects the stale free-run fold at boundary 8 and recomputes
    ///    the tail `(8..=live_step]` in place, bumping re-anchor generation.
    /// 4. The healed buffer matches a clean `winner_seed` run, and `vdf_steps_are_valid`
    ///    accepts the canonical winner block on both the healed buffer and a diverged
    ///    `loser_seed` buffer while rejecting a forged block claiming `loser_seed`.
    #[tokio::test]
    async fn stale_free_run_boundary_fold_recomputes_tail_in_place_and_validates_both_buffers() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 8;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 25;
        let config = Config::new_with_random_peer_id(node_config);

        let initial_seed = H256::repeat_byte(0xAA);
        let loser_seed = H256::repeat_byte(0x10);
        let winner_seed = H256::repeat_byte(0x20);

        // Compute deterministic steps 1..=6 (pre-boundary) and 7..=10 under both seeds.
        let run_for_seed = |seed_at_8: H256| -> (Vec<H256>, H256List) {
            let mut running = process_reset(0, initial_seed, 8, initial_seed);
            let mut steps = Vec::new();
            let mut last_cps = Vec::new();
            for step in 1..=10_u64 {
                let salt = U256::from(step_number_to_salt_number(&config.vdf, step - 1));
                let mut cps = vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
                vdf_sha(
                    salt,
                    &mut running,
                    config.vdf.num_checkpoints_in_vdf_step,
                    config.vdf.num_iterations_per_checkpoint(),
                    &mut cps,
                );
                steps.push(running);
                last_cps = cps;
                if step == 8 {
                    running = apply_reset_seed(running, seed_at_8);
                }
            }
            (steps, H256List(last_cps))
        };
        let (loser_steps, _) = run_for_seed(loser_seed);
        let (winner_steps, winner_last_cps) = run_for_seed(winner_seed);
        assert_eq!(loser_steps[..8], winner_steps[..8]);
        assert_ne!(loser_steps[8..], winner_steps[8..]);

        // Start a real `run_vdf` loop at step 0 with tip at step 6 (`output = winner_steps[5]`)
        // initially pinning `loser_seed` for boundary 8.
        let provider = ControllableBlockProvider::new(6);
        provider.set_snapshot(initial_seed, loser_seed, 6, winner_steps[5], 6);

        let (_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        let vdf_state = mocked_vdf_service(&config);
        let guard = VdfStateReadonly::new(vdf_state.clone());
        let signals = crate::vdf_utils::ReanchorSignals::new();
        enable_mining(&vdf_state);
        let chain_sync_state = ChainSyncState::new(false, false);
        let shutdown_token = CancellationToken::new();

        let handle = std::thread::spawn({
            let config = config.clone();
            let provider = provider.clone();
            let signals = signals.clone();
            let shutdown_token = shutdown_token.clone();
            let vdf_state = vdf_state.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    0,
                    process_reset(0, initial_seed, 8, initial_seed),
                    initial_seed,
                    ff_rx,
                    crate::reanchor_channel().1,
                    signals,
                    MockMining,
                    vdf_state,
                    provider,
                    chain_sync_state,
                    shutdown_token,
                )
            }
        });

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        guard
            .wait_for_step(10, Arc::clone(&cancel), Duration::from_secs(5))
            .await
            .expect("loop crosses boundary 8 on loser_seed");
        assert_eq!(
            guard.get_steps(ii(9, 10)).unwrap().0,
            loser_steps[8..10],
            "before fork resolution, buffer holds loser_seed steps 9..=10"
        );

        // Snapshot a poisoned guard holding the loser_seed buffer for the validation check below.
        let poisoned_state = {
            let mut st = crate::state::VdfState::new(
                64,
                0,
                Arc::new(std::sync::atomic::AtomicBool::new(false)),
            );
            for (idx, s) in loser_steps.iter().enumerate() {
                st.store_step(Seed(*s), (idx + 1) as u64);
            }
            VdfStateReadonly::new(Arc::new(std::sync::RwLock::new(st)))
        };

        // Shallow reorg switches `next_seed` at step 6 from `loser_seed` to `winner_seed`.
        provider.set_snapshot(initial_seed, winner_seed, 6, winner_steps[5], 6);
        for _ in 0..200 {
            if signals.generation() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            signals.generation() >= 1,
            "run_vdf must detect the stale free-run fold and heal in place"
        );
        assert!(
            !signals.is_buffer_suspect(),
            "in-place heal must clear buffer_suspect"
        );
        assert_eq!(
            guard.get_steps(ii(9, 10)).unwrap().0,
            winner_steps[8..10],
            "healed buffer must now hold winner_seed steps 9..=10"
        );

        shutdown_token.cancel();
        handle.join().unwrap();

        // Validation accepts the canonical winner block on BOTH the healed buffer
        // and the poisoned buffer, and rejects a forged block claiming loser_seed.
        let canonical_block = VDFLimiterInfo {
            global_step_number: 10,
            output: winner_steps[9],
            prev_output: winner_steps[7],
            seed: winner_seed,
            steps: H256List(winner_steps[8..10].to_vec()),
            last_step_checkpoints: winner_last_cps,
            ..VDFLimiterInfo::default()
        };
        let pool = crate::build_verification_pool(&config.vdf);
        vdf_steps_are_valid(
            &pool,
            &canonical_block,
            &config.vdf,
            &guard,
            Arc::new(AtomicU8::new(CancelEnum::Continue as u8)),
        )
        .expect("healed buffer must accept canonical winner block");
        vdf_steps_are_valid(
            &pool,
            &canonical_block,
            &config.vdf,
            &poisoned_state,
            Arc::new(AtomicU8::new(CancelEnum::Continue as u8)),
        )
        .expect("poisoned buffer must also accept canonical winner block via recomputation");

        let wrong_seed_block = VDFLimiterInfo {
            seed: loser_seed,
            ..canonical_block
        };
        let rejected = vdf_steps_are_valid(
            &pool,
            &wrong_seed_block,
            &config.vdf,
            &guard,
            Arc::new(AtomicU8::new(CancelEnum::Continue as u8)),
        );
        assert!(
            rejected.is_err(),
            "block claiming loser reset seed with winner steps must be rejected"
        );
    }

    /// When `buffer[c_step]` disagrees with `canonical_tip.output`, `run_vdf`
    /// must immediately mark the buffer suspect and wake `wait_for_suspect`.
    #[tokio::test]
    async fn canonical_tip_output_mismatch_marks_buffer_suspect_and_wakes_listener() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 8;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 4;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 4;
        let config = Config::new_with_random_peer_id(node_config);

        let vdf_state = mocked_vdf_service(&config);
        {
            let mut g = vdf_state.write().unwrap();
            for s in 1..=5_u64 {
                g.store_step(Seed(H256::from_low_u64_be(s)), s);
            }
        }
        let provider = ControllableBlockProvider::new(5);
        // Canonical tip at step 5 carries a DIFFERENT output than buffer[5].
        provider.set_snapshot(
            H256::repeat_byte(0x11),
            H256::repeat_byte(0x22),
            5,
            H256::repeat_byte(0xFF),
            5,
        );

        let (_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        let signals = crate::vdf_utils::ReanchorSignals::new();
        let shutdown_token = CancellationToken::new();
        let handle = std::thread::spawn({
            let config = config.clone();
            let provider = provider.clone();
            let signals = signals.clone();
            let shutdown_token = shutdown_token.clone();
            let vdf_state = vdf_state.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    5,
                    H256::from_low_u64_be(5),
                    H256::repeat_byte(0x11),
                    ff_rx,
                    crate::reanchor_channel().1,
                    signals,
                    MockMining,
                    vdf_state,
                    provider,
                    ChainSyncState::new(false, false),
                    shutdown_token,
                )
            }
        });

        let generation =
            tokio::time::timeout(Duration::from_secs(3), signals.wait_for_suspect(None))
                .await
                .expect("canonical tip mismatch must wake wait_for_suspect immediately");
        assert_eq!(generation, 0);
        assert!(signals.is_buffer_suspect());

        shutdown_token.cancel();
        handle.join().unwrap();
    }

    mod apply_reanchor_tests {
        use super::super::{ReanchorOutcome, apply_reanchor, process_reset};
        use crate::state::{AtomicVdfState, VdfState};
        use crate::vdf_utils::ReanchorRequest;
        use crate::{apply_reset_seed, step_number_to_salt_number, vdf_sha};
        use irys_types::{Config, H256, NodeConfig, U256, VdfConfig, block_production::Seed};
        use nodit::interval::ii;
        use std::collections::VecDeque;
        use std::sync::Arc;
        use std::sync::RwLock;
        use std::sync::atomic::AtomicBool;
        use tokio_util::sync::CancellationToken;

        /// Canonical seed values for steps `[1, live]`, derived exactly as
        /// `run_vdf`: `salt(step-1)` -> `vdf_sha` -> keep the pre-reset value ->
        /// `process_reset(step, .., next_seed)` seeds the next step. Index `i` is
        /// step `i + 1`.
        fn canonical_step_values(
            config: &VdfConfig,
            initial_seed: H256,
            next_seed: H256,
            live: u64,
        ) -> Vec<H256> {
            let reset_frequency = config.reset_frequency as u64;
            let mut checkpoints = vec![H256::default(); config.num_checkpoints_in_vdf_step];
            let mut running = initial_seed;
            let mut values = Vec::with_capacity(live as usize);
            for step in 1..=live {
                let salt = U256::from(step_number_to_salt_number(config, step - 1));
                let mut step_seed = running;
                vdf_sha(
                    salt,
                    &mut step_seed,
                    config.num_checkpoints_in_vdf_step,
                    config.num_iterations_per_checkpoint(),
                    &mut checkpoints,
                );
                values.push(step_seed);
                running = process_reset(step, step_seed, reset_frequency, next_seed);
            }
            values
        }

        /// `apply_reanchor` must overwrite the poisoned buffer with canonical
        /// seeds over `[1, live]` — the request's `[1, c_step]` window plus the
        /// locally recomputed free-running tail `(c_step, live]` — while leaving
        /// the step counter forward at `live`. Cases span a tail that crosses a
        /// reset boundary (the seed-fold path that would silently re-poison on the
        /// wrong seed), a tail landing on a boundary, and no tail at all.
        #[rstest::rstest]
        #[case::tail_crosses_boundary(8, 12)]
        #[case::tail_lands_on_boundary(8, 10)]
        #[case::no_tail(8, 8)]
        fn heals_buffer_and_keeps_counter(#[case] c_step: u64, #[case] live_step: u64) {
            let mut node_config = NodeConfig::testing();
            node_config.consensus.get_mut().vdf.reset_frequency = 5;
            node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
            let config = Config::new_with_random_peer_id(node_config);
            let vdf = &config.vdf;

            let initial_seed = H256::repeat_byte(0x11);
            let next_seed = H256::repeat_byte(0x22);
            let canonical = canonical_step_values(vdf, initial_seed, next_seed, live_step);

            // Poisoned buffer: counter parked at live_step, values a distinct
            // sentinel so a failure to overwrite would be caught.
            let capacity = 1_000_usize;
            let mut state = VdfState::new(capacity, live_step, Arc::new(AtomicBool::new(false)));
            state.seeds = vec![Seed(H256::repeat_byte(0xEE)); live_step as usize].into();
            let vdf_state: AtomicVdfState = Arc::new(RwLock::new(state));

            // The request carries only the canonical window [1, c_step]; the VDF
            // thread recomputes the tail itself.
            let canonical_seeds: VecDeque<Seed> = canonical[..c_step as usize]
                .iter()
                .map(|h| Seed(*h))
                .collect();
            let request = ReanchorRequest {
                canonical_seeds,
                c_step,
                // c_step = 8 is off-boundary (rf = 5), so the tip `seed` must be
                // ignored: a distinct sentinel proves no fold consumes it.
                seed: H256::repeat_byte(0x33),
                next_seed,
            };

            let mut checkpoints = vec![H256::default(); vdf.num_checkpoints_in_vdf_step];
            let (_ff_tx, mut ff_rx) = tokio::sync::mpsc::channel(16);
            let mut pending = VecDeque::new();
            let signals = crate::vdf_utils::ReanchorSignals::new();
            let ReanchorOutcome::Healed {
                new_step,
                new_hash,
                new_next_seed,
                ..
            } = apply_reanchor(
                request,
                vdf,
                &vdf_state,
                live_step,
                &mut checkpoints,
                &CancellationToken::new(),
                &mut ff_rx,
                &mut pending,
                &signals,
            )
            else {
                panic!("a boundary-free re-anchor must heal, not skip");
            };
            assert_eq!(new_step, live_step);

            let guard = vdf_state.read().unwrap();
            assert_eq!(
                guard.current_step(),
                live_step,
                "the step counter must stay forward at live_step"
            );
            let stored = guard
                .get_steps(ii(1, live_step))
                .expect("buffer must cover [1, live]");
            assert_eq!(
                stored.0, canonical,
                "the healed buffer must equal canonical over [1, live]"
            );

            // The returned locals must seed step live+1 exactly as the loop would.
            assert_eq!(
                new_next_seed, next_seed,
                "must adopt the canonical reset seed"
            );
            let expected_running = process_reset(
                live_step,
                canonical[(live_step - 1) as usize],
                vdf.reset_frequency as u64,
                next_seed,
            );
            assert_eq!(
                new_hash, expected_running,
                "the running hash must be the post-reset seed feeding step live+1"
            );
        }

        /// When the canonical tip `c_step` sits exactly on a reset boundary, the
        /// fold at `c_step` (feeding `c_step + 1`) must use the request's `seed`
        /// — the tip's own `seed`, which the first post-tip block carries per
        /// `calculate_seeds` — NOT the `next_seed`. Distinct sentinel values for
        /// the two seeds pin the schedule: folding the wrong one would produce a
        /// different tail and fail the buffer equality below.
        #[test]
        fn heals_when_tip_sits_on_reset_boundary_folding_tip_seed() {
            let mut node_config = NodeConfig::testing();
            node_config.consensus.get_mut().vdf.reset_frequency = 5;
            node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
            let config = Config::new_with_random_peer_id(node_config);
            let vdf = &config.vdf;

            // c_step = 10 is a multiple of reset_frequency 5; live = 12 keeps the
            // tail short of the second post-tip boundary (20), so it must heal.
            let c_step = 10_u64;
            let live_step = 12_u64;
            let seed = H256::repeat_byte(0x44);
            let next_seed = H256::repeat_byte(0x22);

            let capacity = 1_000_usize;
            let mut state = VdfState::new(capacity, live_step, Arc::new(AtomicBool::new(false)));
            state.seeds = vec![Seed(H256::repeat_byte(0xEE)); live_step as usize].into();
            let vdf_state: AtomicVdfState = Arc::new(RwLock::new(state));

            let window: Vec<H256> = (1..=c_step).map(H256::from_low_u64_be).collect();
            let tip_seed = *window.last().expect("non-empty window");
            let request = ReanchorRequest {
                canonical_seeds: window.iter().copied().map(Seed).collect(),
                c_step,
                seed,
                next_seed,
            };

            let mut checkpoints = vec![H256::default(); vdf.num_checkpoints_in_vdf_step];
            let (_ff_tx, mut ff_rx) = tokio::sync::mpsc::channel(16);
            let mut pending = VecDeque::new();
            let signals = crate::vdf_utils::ReanchorSignals::new();
            let ReanchorOutcome::Healed {
                new_step,
                new_hash,
                new_next_seed,
                ..
            } = apply_reanchor(
                request,
                vdf,
                &vdf_state,
                live_step,
                &mut checkpoints,
                &CancellationToken::new(),
                &mut ff_rx,
                &mut pending,
                &signals,
            )
            else {
                panic!("a boundary tip with a one-boundary tail must heal, not skip");
            };
            assert_eq!(new_step, live_step);

            // Expected tail, folding the tip `seed` at the boundary c_step and
            // nothing thereafter (11 and 12 are off-boundary).
            let mut expected = window;
            let mut running = apply_reset_seed(tip_seed, seed);
            for step in (c_step + 1)..=live_step {
                let salt = U256::from(step_number_to_salt_number(vdf, step - 1));
                let mut step_seed = running;
                vdf_sha(
                    salt,
                    &mut step_seed,
                    vdf.num_checkpoints_in_vdf_step,
                    vdf.num_iterations_per_checkpoint(),
                    &mut checkpoints,
                );
                expected.push(step_seed);
                running = process_reset(step, step_seed, vdf.reset_frequency as u64, next_seed);
            }

            let guard = vdf_state.read().unwrap();
            assert_eq!(guard.current_step(), live_step, "counter stays forward");
            let stored = guard
                .get_steps(ii(1, live_step))
                .expect("buffer must cover [1, live]");
            assert_eq!(
                stored.0, expected,
                "the healed tail must fold the tip `seed` at the boundary c_step"
            );
            assert_eq!(new_hash, running, "running hash must seed step live+1");
            assert_eq!(new_next_seed, next_seed);
        }

        /// Without the confirmation gate, `apply_reanchor` must heal even when
        /// the free-run tail spans multiple reset boundaries (never skipping on
        /// a second boundary), draining queued fast-forward steps between steps.
        #[rstest::rstest]
        #[case::off_boundary_tip(8, 17)]
        #[case::on_boundary_tip(10, 22)]
        fn heals_when_tail_crosses_several_boundaries(#[case] c_step: u64, #[case] live_step: u64) {
            let mut node_config = NodeConfig::testing();
            node_config.consensus.get_mut().vdf.reset_frequency = 5;
            node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
            node_config
                .consensus
                .get_mut()
                .vdf
                .num_checkpoints_in_vdf_step = 25;
            let config = Config::new_with_random_peer_id(node_config);
            let vdf = &config.vdf;

            let capacity = 1_000_usize;
            let poison = Seed(H256::repeat_byte(0xEE));
            let mut state = VdfState::new(capacity, live_step, Arc::new(AtomicBool::new(false)));
            state.seeds = vec![poison.clone(); live_step as usize].into();
            let vdf_state: AtomicVdfState = Arc::new(RwLock::new(state));

            let seed = H256::repeat_byte(0x44);
            let next_seed = H256::repeat_byte(0x22);
            let request = ReanchorRequest {
                canonical_seeds: (1..=c_step)
                    .map(|i| Seed(H256::from_low_u64_be(i)))
                    .collect(),
                c_step,
                seed,
                next_seed,
            };

            // Queue one already-covered step (dropped) and one future step (deferred).
            let (ff_tx, mut ff_rx) = tokio::sync::mpsc::channel(16);
            ff_tx
                .try_send(irys_types::Traced::new(crate::VdfStep {
                    step: H256::repeat_byte(0x01),
                    global_step_number: live_step,
                    prev_step: H256::zero(),
                    verified: true,
                    generation: 0,
                }))
                .unwrap();
            ff_tx
                .try_send(irys_types::Traced::new(crate::VdfStep {
                    step: H256::repeat_byte(0x02),
                    global_step_number: live_step + 1,
                    prev_step: H256::zero(),
                    verified: true,
                    generation: 0,
                }))
                .unwrap();
            let mut pending = VecDeque::new();
            let signals = crate::vdf_utils::ReanchorSignals::new();

            let mut checkpoints = vec![H256::default(); vdf.num_checkpoints_in_vdf_step];
            let ReanchorOutcome::Healed {
                new_step,
                new_next_seed,
                ..
            } = apply_reanchor(
                request,
                vdf,
                &vdf_state,
                live_step,
                &mut checkpoints,
                &CancellationToken::new(),
                &mut ff_rx,
                &mut pending,
                &signals,
            )
            else {
                panic!("a multi-boundary tail must heal, not skip");
            };
            assert_eq!(new_step, live_step);
            assert_eq!(new_next_seed, next_seed);
            assert_eq!(
                pending.len(),
                1,
                "already-buffered FF step dropped; future step deferred"
            );
            assert_eq!(pending[0].inner.global_step_number, live_step + 1);

            let guard = vdf_state.read().unwrap();
            assert_ne!(
                guard.get_steps(ii(live_step, live_step)).unwrap().0[0],
                poison.0
            );
        }

        /// Re-anchoring must retain steps back to `canonical_step - capacity`,
        /// matching ordinary stepping so a long free-run tail beyond `capacity`
        /// does not drop canonical steps immediately after `c_step`.
        #[test]
        fn heals_and_preserves_long_free_run_tail_beyond_capacity() {
            let mut node_config = NodeConfig::testing();
            node_config.consensus.get_mut().vdf.reset_frequency = 5;
            node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
            node_config
                .consensus
                .get_mut()
                .vdf
                .num_checkpoints_in_vdf_step = 25;
            let config = Config::new_with_random_peer_id(node_config);
            let vdf = &config.vdf;

            let capacity = 4_usize;
            let c_step = 4_u64;
            let live_step = 12_u64; // live_step - c_step (8) > capacity (4)
            let mut state = VdfState::new(capacity, live_step, Arc::new(AtomicBool::new(false)));
            state.seeds = vec![Seed(H256::repeat_byte(0xEE)); live_step as usize].into();
            let vdf_state: AtomicVdfState = Arc::new(RwLock::new(state));

            let request = ReanchorRequest {
                canonical_seeds: (1..=c_step)
                    .map(|i| Seed(H256::from_low_u64_be(i)))
                    .collect(),
                c_step,
                seed: H256::repeat_byte(0x44),
                next_seed: H256::repeat_byte(0x22),
            };
            let (_ff_tx, mut ff_rx) = tokio::sync::mpsc::channel(16);
            let mut pending = VecDeque::new();
            let signals = crate::vdf_utils::ReanchorSignals::new();
            let mut checkpoints = vec![H256::default(); vdf.num_checkpoints_in_vdf_step];

            assert!(matches!(
                apply_reanchor(
                    request,
                    vdf,
                    &vdf_state,
                    live_step,
                    &mut checkpoints,
                    &CancellationToken::new(),
                    &mut ff_rx,
                    &mut pending,
                    &signals,
                ),
                ReanchorOutcome::Healed { .. }
            ));

            let guard = vdf_state.read().unwrap();
            assert_eq!(guard.seeds.len(), live_step as usize);
            assert!(
                guard.get_steps(ii(1, live_step)).is_ok(),
                "must retain full window from c_step.saturating_sub(capacity) through live_step"
            );
        }

        /// The sequential tail recompute (~1 s/step in production) honours the
        /// shutdown token: a cancellation aborts to `Skipped` BEFORE the buffer
        /// write, so shutdown stays prompt and the state is untouched — the
        /// suspect flag remains set for the gate's retry if the node survives.
        #[test]
        fn shutdown_mid_recompute_skips_and_leaves_buffer_untouched() {
            let mut node_config = NodeConfig::testing();
            node_config.consensus.get_mut().vdf.reset_frequency = 5;
            node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
            let config = Config::new_with_random_peer_id(node_config);
            let vdf = &config.vdf;

            let (c_step, live_step) = (8_u64, 9_u64); // one tail step to recompute
            let capacity = 1_000_usize;
            let poison = Seed(H256::repeat_byte(0xEE));
            let mut state = VdfState::new(capacity, live_step, Arc::new(AtomicBool::new(false)));
            state.seeds = vec![poison.clone(); live_step as usize].into();
            let vdf_state: AtomicVdfState = Arc::new(RwLock::new(state));

            let request = ReanchorRequest {
                canonical_seeds: (1..=c_step)
                    .map(|i| Seed(H256::from_low_u64_be(i)))
                    .collect(),
                c_step,
                seed: H256::repeat_byte(0x44),
                next_seed: H256::repeat_byte(0x22),
            };

            let cancelled = CancellationToken::new();
            cancelled.cancel();
            let mut checkpoints = vec![H256::default(); vdf.num_checkpoints_in_vdf_step];
            let (_ff_tx, mut ff_rx) = tokio::sync::mpsc::channel(16);
            let mut pending = VecDeque::new();
            let signals = crate::vdf_utils::ReanchorSignals::new();
            let outcome = apply_reanchor(
                request,
                vdf,
                &vdf_state,
                live_step,
                &mut checkpoints,
                &cancelled,
                &mut ff_rx,
                &mut pending,
                &signals,
            );
            assert!(
                matches!(outcome, ReanchorOutcome::Skipped),
                "a shutdown mid-recompute must skip the re-anchor"
            );

            let guard = vdf_state.read().unwrap();
            assert_eq!(
                guard.current_step(),
                live_step,
                "the step counter must be untouched on a shutdown abort"
            );
            assert!(
                guard.seeds.iter().all(|s| *s == poison),
                "the buffer must be untouched on a shutdown abort"
            );
        }

        /// When a deep reorg adopts a competing branch whose validation skipped
        /// fast-forward, `c_step` can be ahead of `live_step`. `apply_reanchor`
        /// must heal the buffer and advance `global_step` monotonically to
        /// `c_step` instead of skipping and leaving `buffer_suspect` wedged.
        #[test]
        fn heals_and_advances_counter_when_canonical_tip_ahead_of_live_step() {
            let mut node_config = NodeConfig::testing();
            node_config.consensus.get_mut().vdf.reset_frequency = 5;
            node_config.consensus.get_mut().vdf.sha_1s_difficulty = 1;
            let config = Config::new_with_random_peer_id(node_config);
            let vdf = &config.vdf;

            let live_step = 8_u64;
            let c_step = 12_u64;
            let seed = H256::repeat_byte(0x44);
            let next_seed = H256::repeat_byte(0x22);

            let capacity = 1_000_usize;
            let mut state = VdfState::new(capacity, live_step, Arc::new(AtomicBool::new(false)));
            state.seeds = vec![Seed(H256::repeat_byte(0xEE)); live_step as usize].into();
            let vdf_state: AtomicVdfState = Arc::new(RwLock::new(state));

            let window: Vec<H256> = (1..=c_step).map(H256::from_low_u64_be).collect();
            let request = ReanchorRequest {
                canonical_seeds: window.iter().copied().map(Seed).collect(),
                c_step,
                seed,
                next_seed,
            };

            let mut checkpoints = vec![H256::default(); vdf.num_checkpoints_in_vdf_step];
            let (_ff_tx, mut ff_rx) = tokio::sync::mpsc::channel(16);
            let mut pending = VecDeque::new();
            let signals = crate::vdf_utils::ReanchorSignals::new();
            let ReanchorOutcome::Healed {
                new_step,
                new_hash,
                new_next_seed,
                ..
            } = apply_reanchor(
                request,
                vdf,
                &vdf_state,
                live_step,
                &mut checkpoints,
                &CancellationToken::new(),
                &mut ff_rx,
                &mut pending,
                &signals,
            )
            else {
                panic!("c_step > live_step must heal and advance counter, not skip");
            };

            assert_eq!(new_step, c_step);
            assert_eq!(new_next_seed, next_seed);
            assert_eq!(
                new_hash,
                process_reset(
                    c_step,
                    *window.last().unwrap(),
                    vdf.reset_frequency as u64,
                    seed
                )
            );
            let guard = vdf_state.read().unwrap();
            assert_eq!(guard.current_step(), c_step);
            assert_eq!(guard.get_steps(ii(1, c_step)).unwrap().0, window);
        }
    }

    /// Regression for finding #5: a VDF anchor hash read back from the (raw) step buffer must have
    /// its OWN reset boundary folded in before it seeds the loop. The buffer stores raw step values
    /// (the reset fold is applied to the carried hash only AFTER a step is stored), so an anchor
    /// hash from `get_last_step_and_seed` is unfolded. When the anchor step is a reset boundary,
    /// `reset_applied_anchor_hash` folds boundary K's seed (the anchoring block's own `seed`); the
    /// first forward step (K+1) then matches the canonical lineage. Skipping the fold (the #5 bug)
    /// mis-steps the first range.
    #[test]
    fn anchor_hash_folds_its_own_reset_boundary_before_seeding_the_loop() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 4;
        let config = Config::new_with_random_peer_id(node_config);
        let reset_frequency = config.vdf.reset_frequency as u64;

        let raw_anchor = H256::repeat_byte(0xA1); // buffer's raw step-8 value
        let boundary_seed = H256::repeat_byte(0xB2); // boundary 8's seed (the anchoring block's `seed`)

        // Anchor exactly on boundary 8: the raw hash must be folded with the boundary seed.
        let folded = reset_applied_anchor_hash(reset_frequency, 8, raw_anchor, boundary_seed);
        assert_eq!(
            folded,
            apply_reset_seed(raw_anchor, boundary_seed),
            "anchoring on a reset boundary must fold the boundary seed into the hash"
        );
        assert_ne!(
            folded, raw_anchor,
            "the fold must change the hash on a boundary"
        );

        // Anchor off a boundary (step 9): the hash is used as-is.
        assert_eq!(
            reset_applied_anchor_hash(reset_frequency, 9, raw_anchor, boundary_seed),
            raw_anchor,
            "anchoring off a boundary must leave the hash untouched"
        );

        // The fold is load-bearing: the next VDF step computed from the folded vs raw anchor differs,
        // so skipping it diverges step K+1 from the canonical lineage.
        let salt = U256::from(step_number_to_salt_number(&config.vdf, 8));
        let mut checkpoints = vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
        let mut next_from_folded = folded;
        vdf_sha(
            salt,
            &mut next_from_folded,
            config.vdf.num_checkpoints_in_vdf_step,
            config.vdf.num_iterations_per_checkpoint(),
            &mut checkpoints,
        );
        let mut next_from_raw = raw_anchor;
        vdf_sha(
            salt,
            &mut next_from_raw,
            config.vdf.num_checkpoints_in_vdf_step,
            config.vdf.num_iterations_per_checkpoint(),
            &mut checkpoints,
        );
        assert_ne!(
            next_from_folded, next_from_raw,
            "folding boundary K's seed changes step K+1 — skipping it (finding #5) mis-steps the loop"
        );
    }

    mod process_reset_props {
        use super::super::process_reset;
        use crate::apply_reset_seed;
        use irys_types::H256;
        use proptest::prelude::*;

        proptest! {
            #[test]
            fn at_boundary_applies_seed(
                k in 0_u64..50,
                reset_frequency in 1_u64..100,
                hash_bytes in any::<[u8; 32]>(),
                seed_bytes in any::<[u8; 32]>(),
            ) {
                let global_step = k * reset_frequency;
                let hash = H256::from(hash_bytes);
                let reset_seed = H256::from(seed_bytes);
                let result = process_reset(global_step, hash, reset_frequency, reset_seed);
                prop_assert_eq!(result, apply_reset_seed(hash, reset_seed));
            }

            #[test]
            fn not_at_boundary_returns_hash(
                k in 0_u64..50,
                reset_frequency in 2_u64..100,
                hash_bytes in any::<[u8; 32]>(),
                seed_bytes in any::<[u8; 32]>(),
            ) {
                let global_step = k * reset_frequency + 1;
                let hash = H256::from(hash_bytes);
                let reset_seed = H256::from(seed_bytes);
                let result = process_reset(global_step, hash, reset_frequency, reset_seed);
                prop_assert_eq!(result, hash);
            }
        }
    }
}
