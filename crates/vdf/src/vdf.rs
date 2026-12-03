use crate::metrics;
use crate::state::AtomicVdfState;
use crate::vdf_utils::{ReanchorReceiver, ReanchorSignals, tip_child_reset_seed};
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
    // Reset seeds folded at boundaries within the retained seed window.
    let mut free_run_folds: BTreeMap<u64, H256> = BTreeMap::new();
    // Boundary fold stamped by a fast-forwarded child spanning `c_step + rf`,
    // preserved across multi-batch fast-forward until `c_step` advances or heals.
    let mut ff_next_seed_fold: Option<(u64, H256)> = None;
    // Last `(c_step, output)` verified on this lineage so a stalled tip aging
    // past the `2 * capacity` rolling window does not trigger an infinite heal loop.
    let mut last_verified_canonical_anchor: Option<(u64, H256)> = None;
    if is_reset_boundary(global_step_number, vdf_reset_frequency) {
        // `init_vdf_thread` folds the tip's own `seed` when restarting on a boundary.
        let startup_fold_seed = block_provider
            .canonical_vdf_snapshot(global_step_number)
            .filter(|s| s.vdf_info.global_step_number == global_step_number)
            .map_or(initial_reset_seed, |s| s.vdf_info.seed);
        free_run_folds.insert(global_step_number, startup_fold_seed);
    }

    loop {
        if shutdown_token.is_cancelled() {
            tracing::info!("VDF loop: shutdown token cancelled, exiting");
            // Before the fast-forward receiver drops, so validation still
            // draining can tell this exit from a dead VDF thread.
            reanchor_signals.record_shutdown_stop();
            break;
        }

        // Latest-value re-anchor: mark recompute BEFORE `borrow_and_update()` so
        // a concurrent watchdog/suspect publish cannot re-dirty the watch channel.
        let pending_reanchor = if reanchor_receiver.has_changed().unwrap_or(false) {
            reanchor_signals.set_recompute_in_progress(true);
            let req = reanchor_receiver.borrow_and_update().clone();
            if req.is_none() {
                reanchor_signals.set_recompute_in_progress(false);
            }
            req
        } else {
            None
        };
        if let Some(req) = pending_reanchor {
            reanchor_signals.mark_buffer_suspect();
            let request_anchor = req.canonical_seeds.back().map(|s| (req.c_step, s.0));
            let target_step = global_step_number.max(req.c_step);
            let new_next_seed = req.next_seed;
            let outcome = heal_tail(
                TailHeal {
                    seeds: req.canonical_seeds,
                    anchor_step: req.c_step,
                    target_step,
                    fold_target_step: target_step.saturating_add(1),
                    c_step: req.c_step,
                    tip_seed: req.seed,
                    tip_next_seed: req.next_seed,
                    folds: BTreeMap::new(),
                    mark_canonical_unverified: true,
                },
                config,
                &vdf_state,
                &mut checkpoints,
                &shutdown_token,
                &mut fast_forward_receiver,
            );
            match outcome {
                HealResult::Healed(new_step, new_hash, new_folds) => {
                    global_step_number = new_step;
                    hash = new_hash;
                    next_reset_seed = new_next_seed;
                    free_run_folds = new_folds;
                    ff_next_seed_fold = None;
                    last_verified_canonical_anchor = request_anchor;
                    chain_sync_state.record_vdf_step(global_step_number);
                    metrics::record_vdf_global_step(global_step_number);
                    reanchor_signals.record_heal_applied();
                    reanchor_signals.set_recompute_in_progress(false);
                    info!(
                        vdf.global_step_number = global_step_number,
                        "VDF buffer re-anchored"
                    );
                    broadcast_mining_service.broadcast_reanchored();
                }
                HealResult::Skipped => {
                    reanchor_signals.set_recompute_in_progress(false);
                    metrics::record_reanchor_skipped();
                    warn!(
                        vdf.global_step_number = global_step_number,
                        "VDF re-anchor skipped"
                    );
                }
                HealResult::PoisonedLock => {
                    reanchor_signals.set_recompute_in_progress(false);
                    return;
                }
            }
            continue;
        }

        // check for VDF fast forward step
        while let Ok(traced_ff_step) = fast_forward_receiver.try_recv() {
            let (proposed_ff_step, _entered) = traced_ff_step.into_inner();
            // Drop steps validated against a pre-heal buffer.
            if proposed_ff_step.generation < reanchor_signals.generation() {
                continue;
            }
            if global_step_number < proposed_ff_step.global_step_number {
                let ff_snapshot = block_provider
                    .canonical_vdf_snapshot(proposed_ff_step.global_step_number.saturating_sub(1));
                if let Some(ref snapshot) = ff_snapshot {
                    next_reset_seed = snapshot.reset_seed_for_step;
                    canonical_global_step_number = snapshot.vdf_info.global_step_number;
                }
                let prev_step = global_step_number;
                let Some(returned) = store_step(
                    proposed_ff_step.step,
                    Some(proposed_ff_step.prev_step),
                    proposed_ff_step.verified,
                    &vdf_state,
                    proposed_ff_step.global_step_number,
                    canonical_global_step_number,
                ) else {
                    error!("VDF thread exiting: store_step lock poisoned during fast-forward");
                    return;
                };
                if returned == prev_step {
                    warn!(
                        prev = prev_step,
                        proposed = proposed_ff_step.global_step_number,
                        "FF step rejected"
                    );
                    continue;
                }
                if is_reset_boundary(prev_step, vdf_reset_frequency)
                    && let Some(applied_reset_seed) = proposed_ff_step.reset_seed
                {
                    free_run_folds.insert(prev_step, applied_reset_seed);
                    ff_next_seed_fold = Some((prev_step, applied_reset_seed));
                }
                global_step_number = returned;
                hash = proposed_ff_step.step;
                chain_sync_state.record_vdf_step(global_step_number);
                metrics::record_vdf_global_step(global_step_number);
                hash = fold_step_boundary(
                    global_step_number,
                    hash,
                    vdf_reset_frequency,
                    ff_snapshot.as_ref(),
                    next_reset_seed,
                    &mut free_run_folds,
                );
            }
        }

        let mining_enabled = is_mining_enabled.load(std::sync::atomic::Ordering::Relaxed);
        let mut suppress_mining_broadcast = false;
        let canonical_snapshot = block_provider.canonical_vdf_snapshot(global_step_number);
        if let Some(CanonicalVdfSnapshot {
            ref vdf_info,
            reset_seed_for_step,
        }) = canonical_snapshot
        {
            next_reset_seed = reset_seed_for_step;
            canonical_global_step_number = vdf_info.global_step_number;

            // Unified self-healing (replaces the #1447 confirmation gate so slow
            // chains never deadlock at a reset boundary).
            // 1. Canonical tip divergence / unbridgeable-lag check.
            let c_step = vdf_info.global_step_number;
            if ff_next_seed_fold.is_some_and(|(b, _)| b != c_step) {
                ff_next_seed_fold = None;
            }
            let stored_first = match vdf_state.read() {
                Ok(guard) => {
                    let first = guard.stored_window_bounds().map(|(s, _)| s);
                    if !reanchor_signals.is_buffer_suspect()
                        && c_step > 0
                        && vdf_info.output != H256::zero()
                    {
                        let (tip_matches, anchor_hit) = canonical_tip_matches(
                            &guard,
                            vdf_info,
                            global_step_number,
                            mining_enabled,
                            fast_forward_receiver.is_empty(),
                            last_verified_canonical_anchor,
                        );
                        if anchor_hit {
                            last_verified_canonical_anchor = Some((c_step, vdf_info.output));
                        }
                        if !tip_matches {
                            last_verified_canonical_anchor = None;
                            warn!(
                                c_step,
                                global_step_number,
                                "VDF buffer disagrees with canonical tip; marking suspect"
                            );
                            reanchor_signals.mark_buffer_suspect();
                        }
                    }
                    first
                }
                Err(_) => {
                    error!("VDF state read lock poisoned during canonical tip check; exiting");
                    return;
                }
            };

            if let Some(min_step) = stored_first {
                free_run_folds.retain(|&b, _| b >= min_step || b == c_step);
            }

            // 2. Free-run boundary fold check against `tip_child_reset_seed` for `global_step + 1`.
            if !reanchor_signals.is_buffer_suspect()
                && mining_enabled
                && c_step > 0
                && global_step_number >= c_step
                && vdf_reset_frequency > 0
            {
                let prospective_step = global_step_number.saturating_add(1);
                // Keep checking a stalled boundary tip even after it ages below
                // `stored_first` (e.g. `2 * capacity <= reset_frequency`) so
                // free-run pauses and re-anchors instead of hashing the switch
                // step on the stale `seed` lineage.
                let scan_floor = if is_reset_boundary(c_step, vdf_reset_frequency)
                    && vdf_info.seed != vdf_info.next_seed
                    && prospective_step >= c_step.saturating_add(vdf_reset_frequency)
                    && free_run_folds.get(&c_step) != Some(&vdf_info.next_seed)
                {
                    c_step
                } else {
                    c_step.max(stored_first.unwrap_or(1))
                };
                let first_boundary = scan_floor
                    .div_ceil(vdf_reset_frequency)
                    .max(1)
                    .saturating_mul(vdf_reset_frequency);
                let first_stale = (first_boundary..=global_step_number)
                    .step_by(config.reset_frequency)
                    .find_map(|b| {
                        let expected = tip_child_reset_seed(
                            c_step,
                            vdf_info.seed,
                            vdf_info.next_seed,
                            b,
                            prospective_step,
                            vdf_reset_frequency,
                        );
                        // Preserve a fast-forwarded canonical child's `next_seed`
                        // fold at `c_step` while its remaining batches validate,
                        // and suppress mining broadcasts until `c_step + rf` so
                        // miners cannot build an invalid shorter child on `tip.next_seed`.
                        if b == c_step
                            && expected == vdf_info.seed
                            && ff_next_seed_fold == Some((c_step, vdf_info.next_seed))
                            && free_run_folds.get(&b) == Some(&vdf_info.next_seed)
                        {
                            suppress_mining_broadcast = true;
                            return None;
                        }
                        (free_run_folds.get(&b) != Some(&expected)).then_some((b, expected))
                    });

                if let Some((stale_boundary, expected_seed)) = first_stale {
                    if stale_boundary == global_step_number {
                        // No stored steps past `stale_boundary`: re-fold carried `hash` only.
                        let Ok(guard) = vdf_state.read() else {
                            error!("VDF state read lock poisoned during boundary re-fold; exiting");
                            return;
                        };
                        match guard.get_steps(ii(global_step_number, global_step_number)) {
                            Ok(raw) => {
                                hash = process_reset(
                                    global_step_number,
                                    raw.0[0],
                                    vdf_reset_frequency,
                                    expected_seed,
                                );
                                free_run_folds.insert(global_step_number, expected_seed);
                            }
                            Err(_) => {
                                reanchor_signals.mark_buffer_suspect();
                                continue;
                            }
                        }
                    } else {
                        warn!(
                            stale_boundary,
                            c_step,
                            global_step_number,
                            "Free-run VDF boundary fold stale; recomputing tail"
                        );
                        let prefix: Option<VecDeque<Seed>> = match vdf_state.read() {
                            Ok(guard) => guard.stored_window_bounds().and_then(|(first, last)| {
                                (last == global_step_number
                                    && stale_boundary >= first
                                    && stale_boundary <= last)
                                    .then(|| {
                                        let len = usize::try_from(stale_boundary - first + 1)
                                            .unwrap_or(0);
                                        guard.seeds.iter().take(len).cloned().collect()
                                    })
                            }),
                            Err(_) => {
                                error!(
                                    "VDF state read lock poisoned during free-run repair; exiting"
                                );
                                return;
                            }
                        };
                        let Some(prefix) = prefix else {
                            reanchor_signals.mark_buffer_suspect();
                            continue;
                        };
                        let prior_folds = free_run_folds
                            .range(c_step..stale_boundary)
                            .map(|(&b, &s)| (b, s))
                            .collect();
                        reanchor_signals.set_recompute_in_progress(true);
                        let outcome = heal_tail(
                            TailHeal {
                                seeds: prefix,
                                anchor_step: stale_boundary,
                                target_step: global_step_number,
                                fold_target_step: prospective_step,
                                c_step,
                                tip_seed: vdf_info.seed,
                                tip_next_seed: vdf_info.next_seed,
                                folds: prior_folds,
                                mark_canonical_unverified: false,
                            },
                            config,
                            &vdf_state,
                            &mut checkpoints,
                            &shutdown_token,
                            &mut fast_forward_receiver,
                        );
                        match outcome {
                            HealResult::Healed(new_step, new_hash, new_folds) => {
                                global_step_number = new_step;
                                hash = new_hash;
                                next_reset_seed = vdf_info.next_seed;
                                free_run_folds = new_folds;
                                ff_next_seed_fold = None;
                                reanchor_signals.record_heal_applied();
                                reanchor_signals.set_recompute_in_progress(false);
                                broadcast_mining_service.broadcast_reanchored();
                            }
                            HealResult::Skipped => {
                                reanchor_signals.set_recompute_in_progress(false);
                                reanchor_signals.mark_buffer_suspect();
                            }
                            HealResult::PoisonedLock => {
                                reanchor_signals.set_recompute_in_progress(false);
                                return;
                            }
                        }
                        continue;
                    }
                }
            }
        }

        // Pause free-run while suspect; FF of validated steps still runs above.
        // Free-run is NEVER gated on block confirmation (see
        // `design/docs/vdf-reset-seed-fork-handling.md`).
        let buffer_suspect = reanchor_signals.is_buffer_suspect();

        if !mining_enabled || buffer_suspect {
            if buffer_suspect {
                debug!(
                    vdf.global_step_number = global_step_number,
                    "VDF free-run paused: seed buffer suspect pending re-anchor heal"
                );
            }
            // During sync we pause local VDF mining, but trusted-peer catch-up
            // still depends on this loop consuming fast-forward steps promptly.
            // A 200ms sleep here limits that path to ~5 wakeups/sec.
            let pause_duration =
                if !buffer_suspect && !mining_enabled && chain_sync_state.is_syncing() {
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

        if !suppress_mining_broadcast {
            broadcast_mining_service.broadcast(
                Seed(hash),
                H256List(checkpoints.clone()), // clone: checkpoints reused across loop iterations
                global_step_number,
            );
        }

        hash = fold_step_boundary(
            global_step_number,
            hash,
            vdf_reset_frequency,
            canonical_snapshot.as_ref(),
            next_reset_seed,
            &mut free_run_folds,
        );
    }
    debug!(vdf.global_step_number = ?global_step_number, "VDF thread stopped");
}

const fn is_reset_boundary(step: u64, reset_frequency: u64) -> bool {
    reset_frequency > 0 && step > 0 && step.is_multiple_of(reset_frequency)
}

/// Checks whether the local buffer agrees with canonical `vdf_info` (and can
/// reach it without a re-anchor). Returns `(matches, verified_anchor_hit)`.
fn canonical_tip_matches(
    guard: &crate::state::VdfState,
    vdf_info: &irys_types::VDFLimiterInfo,
    global_step: u64,
    mining_enabled: bool,
    ff_empty: bool,
    last_verified_anchor: Option<(u64, H256)>,
) -> (bool, bool) {
    let c_step = vdf_info.global_step_number;
    if c_step <= global_step {
        return match guard.get_steps(ii(c_step, c_step)) {
            Ok(stored) => {
                let ok = stored.0[0] == vdf_info.output;
                (ok, ok)
            }
            Err(_) => (
                last_verified_anchor == Some((c_step, vdf_info.output)),
                false,
            ),
        };
    }
    if vdf_info.steps.is_empty() {
        return (true, false);
    }
    if !mining_enabled && ff_empty {
        return (false, false);
    }
    let c_first = vdf_info.first_step_number();
    let ok = if c_first <= global_step {
        guard.matches_local_overlap(vdf_info.prev_output, c_first, &vdf_info.steps.0, false)
    } else if c_first == global_step.saturating_add(1) {
        global_step == 0
            || matches!(guard.get_steps(ii(global_step, global_step)), Ok(s) if s.0[0] == vdf_info.prev_output)
    } else {
        !ff_empty
    };
    (ok, false)
}

/// Fold reset entropy at a positive boundary and record it in `free_run_folds`.
#[must_use]
fn fold_step_boundary(
    step: u64,
    hash: H256,
    rf: u64,
    snapshot: Option<&CanonicalVdfSnapshot>,
    fallback_seed: H256,
    free_run_folds: &mut BTreeMap<u64, H256>,
) -> H256 {
    if !is_reset_boundary(step, rf) {
        return hash;
    }
    let seed = snapshot
        .filter(|s| s.vdf_info.global_step_number > 0 && step >= s.vdf_info.global_step_number)
        .map_or(fallback_seed, |s| {
            tip_child_reset_seed(
                s.vdf_info.global_step_number,
                s.vdf_info.seed,
                s.vdf_info.next_seed,
                step,
                step.saturating_add(1),
                rf,
            )
        });
    free_run_folds.insert(step, seed);
    process_reset(step, hash, rf, seed)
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

/// Fold boundary `step`'s reset `seed` into a raw anchor hash from the buffer
/// (the buffer stores unfolded outputs; no-op when `step` is not a boundary).
#[must_use]
pub fn reset_applied_anchor_hash(reset_frequency: u64, step: u64, hash: H256, seed: H256) -> H256 {
    process_reset(step, hash, reset_frequency, seed)
}

struct TailHeal {
    seeds: VecDeque<Seed>,
    anchor_step: u64,
    target_step: u64,
    fold_target_step: u64,
    c_step: u64,
    tip_seed: H256,
    tip_next_seed: H256,
    folds: BTreeMap<u64, H256>,
    mark_canonical_unverified: bool,
}

enum HealResult {
    Healed(u64, H256, BTreeMap<u64, H256>),
    Skipped,
    PoisonedLock,
}

/// Unified tail rewrite for both canonical re-anchors and in-place free-run
/// boundary repairs: folds `anchor_step` if on a reset boundary, replays
/// `(anchor_step + 1)..=target_step` draining `fast_forward_receiver` between
/// steps (so validation never stalls), and commits to `vdf_state`.
#[must_use]
fn heal_tail(
    mut plan: TailHeal,
    config: &irys_types::VdfConfig,
    vdf_state: &AtomicVdfState,
    checkpoints: &mut [H256],
    shutdown_token: &CancellationToken,
    fast_forward_receiver: &mut Receiver<Traced<VdfStep>>,
) -> HealResult {
    let Some(anchor_seed) = plan.seeds.back().map(|s| s.0) else {
        return HealResult::Skipped;
    };
    let rf = config.reset_frequency as u64;
    let fold_at = |step: u64, raw: H256, folds: &mut BTreeMap<u64, H256>| -> H256 {
        if !is_reset_boundary(step, rf) {
            return raw;
        }
        let seed = tip_child_reset_seed(
            plan.c_step,
            plan.tip_seed,
            plan.tip_next_seed,
            step,
            plan.fold_target_step,
            rf,
        );
        folds.insert(step, seed);
        process_reset(step, raw, rf, seed)
    };

    let mut running = fold_at(plan.anchor_step, anchor_seed, &mut plan.folds);
    for step in (plan.anchor_step + 1)..=plan.target_step {
        if shutdown_token.is_cancelled() {
            warn!(
                plan.c_step,
                plan.anchor_step, plan.target_step, step, "VDF tail heal aborted by shutdown"
            );
            return HealResult::Skipped;
        }
        // Drain stale pre-heal FF steps so bounded channel never stalls validation.
        while fast_forward_receiver.try_recv().is_ok() {}
        let salt = U256::from(step_number_to_salt_number(config, step - 1));
        let mut step_seed = running;
        vdf_sha(
            salt,
            &mut step_seed,
            config.num_checkpoints_in_vdf_step,
            config.num_iterations_per_checkpoint(),
            checkpoints,
        );
        plan.seeds.push_back(Seed(step_seed));
        running = fold_at(step, step_seed, &mut plan.folds);
    }

    match vdf_state.write() {
        Ok(mut guard) => guard.reanchor_seeds_to(
            plan.seeds,
            plan.target_step,
            plan.c_step,
            plan.mark_canonical_unverified,
        ),
        Err(_) => {
            error!("VDF state write lock poisoned during tail heal; exiting");
            return HealResult::PoisonedLock;
        }
    }
    HealResult::Healed(plan.target_step, running, plan.folds)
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
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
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
                reset_seed: None,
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
                reset_seed: None,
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
                reset_seed: None,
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
                reset_seed: None,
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

        let branch_a_step_1 = H256::repeat_byte(0xA1);
        let branch_b_step_1 = H256::repeat_byte(0xB1);
        let branch_b_step_2 = H256::repeat_byte(0xB2);
        let branch_a_step_2 = H256::repeat_byte(0xA2);

        let vdf_state = mocked_vdf_service(&config);
        let vdf_steps_guard = VdfStateReadonly::new(vdf_state.clone());

        let (ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        // Step 1 establishes branch A at the tail (raw genesis prev_step on step-0 harness).
        ff_tx
            .send(Traced::new(VdfStep {
                step: branch_a_step_1,
                global_step_number: 1,
                prev_step: raw_genesis,
                reset_seed: None,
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
                reset_seed: None,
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
                reset_seed: None,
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

    #[derive(Clone)]
    struct ControllableBlockProvider(std::sync::Arc<std::sync::Mutex<VDFLimiterInfo>>);
    impl ControllableBlockProvider {
        fn new() -> Self {
            let mut info = IrysBlockHeader::new_mock_header().vdf_limiter_info.clone();
            info.global_step_number = 0;
            info.next_seed = H256::repeat_byte(0xAB);
            Self(std::sync::Arc::new(std::sync::Mutex::new(info)))
        }
        fn set_snapshot(&self, seed: H256, next_seed: H256, canonical_tip_step: u64, output: H256) {
            let mut g = self.0.lock().unwrap();
            g.seed = seed;
            g.next_seed = next_seed;
            g.global_step_number = canonical_tip_step;
            g.output = output;
        }
        fn set_full_info(&self, info: VDFLimiterInfo) {
            *self.0.lock().unwrap() = info;
        }
    }
    impl BlockProvider for ControllableBlockProvider {
        fn canonical_vdf_snapshot(&self, _step_number: u64) -> Option<CanonicalVdfSnapshot> {
            let g = self.0.lock().unwrap();
            Some(CanonicalVdfSnapshot {
                vdf_info: g.clone(),
                reset_seed_for_step: g.next_seed,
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
        let provider = ControllableBlockProvider::new();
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
        let provider = ControllableBlockProvider::new();
        provider.set_snapshot(initial_seed, loser_seed, 6, winner_steps[5]);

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
        provider.set_snapshot(initial_seed, winner_seed, 6, winner_steps[5]);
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
        let provider = ControllableBlockProvider::new();
        // Canonical tip at step 5 carries a DIFFERENT output than buffer[5].
        provider.set_snapshot(
            H256::repeat_byte(0x11),
            H256::repeat_byte(0x22),
            5,
            H256::repeat_byte(0xFF),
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

    /// When the canonical tip advances ahead of `global_step_number`
    /// on a diverged lineage with mining disabled, `run_vdf` must detect the
    /// overlap mismatch and mark the buffer suspect instead of staying frozen.
    #[tokio::test]
    async fn tip_ahead_divergence_marks_buffer_suspect_when_mining_disabled() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 8;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
        let config = Config::new_with_random_peer_id(node_config);

        let vdf_state = mocked_vdf_service(&config);
        {
            let mut g = vdf_state.write().unwrap();
            for s in 1..=5_u64 {
                g.store_step(Seed(H256::from_low_u64_be(s)), s);
            }
        }
        // Directly verify `canonical_tip_matches` reaches `matches_local_overlap`
        // when `c_step > global_step` and either mining is enabled or FF is non-empty.
        let diverged_steps: Vec<H256> = (4..=8_u64)
            .map(|s| H256::from_low_u64_be(100 + s))
            .collect();
        let diverged_info = VDFLimiterInfo {
            global_step_number: 8,
            output: *diverged_steps.last().unwrap(),
            prev_output: H256::from_low_u64_be(3),
            seed: H256::repeat_byte(0x11),
            next_seed: H256::repeat_byte(0x22),
            steps: H256List(diverged_steps),
            ..VDFLimiterInfo::default()
        };
        let agreeing_steps: Vec<H256> = (4..=8_u64).map(H256::from_low_u64_be).collect();
        let agreeing_info = VDFLimiterInfo {
            global_step_number: 8,
            output: *agreeing_steps.last().unwrap(),
            prev_output: H256::from_low_u64_be(3),
            steps: H256List(agreeing_steps),
            ..diverged_info.clone()
        };
        {
            let g = vdf_state.read().unwrap();
            assert!(!canonical_tip_matches(&g, &diverged_info, 5, true, true, None).0);
            assert!(canonical_tip_matches(&g, &agreeing_info, 5, true, true, None).0);
            assert!(!canonical_tip_matches(&g, &diverged_info, 5, false, false, None).0);
            assert!(canonical_tip_matches(&g, &agreeing_info, 5, false, false, None).0);
        }
        // Also exercise `run_vdf` end-to-end with mining enabled so `canonical_tip_matches`
        // does not short-circuit on `!mining_enabled && ff_empty`.
        enable_mining(&vdf_state);
        let provider = ControllableBlockProvider::new();
        provider.set_full_info(diverged_info);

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

        let generation = tokio::time::timeout(
            Duration::from_secs(3),
            signals.wait_for_suspect(None),
        )
        .await
        .expect("tip-ahead overlap mismatch must wake wait_for_suspect even with mining disabled");
        assert_eq!(generation, 0);
        assert!(signals.is_buffer_suspect());

        shutdown_token.cancel();
        handle.join().unwrap();
    }

    /// When `c_step` lies below the retained buffer window (`get_steps`
    /// returns `Err`), `run_vdf` must treat the canonical anchor as unverified
    /// and mark the buffer suspect instead of assuming it matches.
    #[tokio::test]
    async fn out_of_window_canonical_anchor_marks_buffer_suspect() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 8;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 4;
        let config = Config::new_with_random_peer_id(node_config);

        // Retained window covers only steps 7..=10; canonical tip is at step 5 (< 7).
        let mut state =
            crate::state::VdfState::new(4, 10, Arc::new(std::sync::atomic::AtomicBool::new(false)));
        state.seeds = (7..=10_u64)
            .map(|s| Seed(H256::from_low_u64_be(s)))
            .collect();
        let vdf_state: crate::state::AtomicVdfState = Arc::new(std::sync::RwLock::new(state));

        let provider = ControllableBlockProvider::new();
        provider.set_snapshot(
            H256::repeat_byte(0x11),
            H256::repeat_byte(0x22),
            5,
            H256::from_low_u64_be(5),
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
                    10,
                    H256::from_low_u64_be(10),
                    H256::repeat_byte(0x22),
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

        tokio::time::timeout(Duration::from_secs(3), signals.wait_for_suspect(None))
            .await
            .expect("out-of-window canonical anchor must mark buffer suspect");
        assert!(signals.is_buffer_suspect());

        shutdown_token.cancel();
        handle.join().unwrap();
    }

    /// Starting `run_vdf` on a boundary-ending canonical tip
    /// (`c_step = 4`, `rf = 4`) with `seed != next_seed`:
    /// 1. Must record `tip.seed` (folded into `initial_hash`), so steps 5..=7
    ///    do NOT trigger a spurious generation-bumping heal.
    /// 2. Before computing and broadcasting step 8 (`c_step + rf`), must detect
    ///    that a child ending at 8 requires `tip.next_seed` folded at 4, repair
    ///    steps 5..=7 in place, and broadcast step 8 with the exact `next_seed`
    ///    output and checkpoints.
    #[tokio::test]
    async fn boundary_startup_uses_tip_seed_and_repairs_before_next_boundary_broadcast() {
        struct RecordingMining(std::sync::Arc<std::sync::Mutex<Vec<(u64, H256)>>>);
        impl MiningBroadcaster for RecordingMining {
            fn broadcast(&self, seed: Seed, _checkpoints: H256List, global_step: u64) {
                self.0.lock().unwrap().push((global_step, seed.0));
            }
            fn broadcast_reanchored(&self) {}
        }

        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 4;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 25;
        let config = Config::new_with_random_peer_id(node_config);

        let tip_seed = H256::repeat_byte(0x11);
        let tip_next_seed = H256::repeat_byte(0x22);
        let raw_step_4 = H256::repeat_byte(0x44);

        let compute_from_4 = |fold_seed: H256| -> Vec<H256> {
            let mut running = apply_reset_seed(raw_step_4, fold_seed);
            let mut cps = vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
            let mut out = Vec::new();
            for step in 5..=8_u64 {
                let salt = U256::from(step_number_to_salt_number(&config.vdf, step - 1));
                vdf_sha(
                    salt,
                    &mut running,
                    config.vdf.num_checkpoints_in_vdf_step,
                    config.vdf.num_iterations_per_checkpoint(),
                    &mut cps,
                );
                out.push(running);
            }
            out
        };
        let expected_under_seed = compute_from_4(tip_seed);
        let expected_under_next = compute_from_4(tip_next_seed);
        assert_ne!(expected_under_seed[3], expected_under_next[3]);

        // Mirror `init_vdf_thread`: buffer holds raw steps 1..=4, initial_hash folds `tip_seed`,
        // and `initial_reset_seed` arg is `tip_next_seed`.
        let vdf_state = mocked_vdf_service(&config);
        {
            let mut g = vdf_state.write().unwrap();
            for s in 1..=3_u64 {
                g.store_step(Seed(H256::from_low_u64_be(s)), s);
            }
            g.store_step(Seed(raw_step_4), 4);
        }
        enable_mining(&vdf_state);
        let guard = VdfStateReadonly::new(vdf_state.clone());

        let provider = ControllableBlockProvider::new();
        provider.set_snapshot(tip_seed, tip_next_seed, 4, raw_step_4);

        let broadcasts = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let signals = crate::vdf_utils::ReanchorSignals::new();
        let (_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        let shutdown_token = CancellationToken::new();
        let initial_hash = reset_applied_anchor_hash(4, 4, raw_step_4, tip_seed);

        let handle = std::thread::spawn({
            let config = config.clone();
            let provider = provider.clone();
            let signals = signals.clone();
            let broadcasts = std::sync::Arc::clone(&broadcasts);
            let shutdown_token = shutdown_token.clone();
            let vdf_state = vdf_state.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    4,
                    initial_hash,
                    tip_next_seed,
                    ff_rx,
                    crate::reanchor_channel().1,
                    signals,
                    RecordingMining(broadcasts),
                    vdf_state,
                    provider,
                    ChainSyncState::new(false, false),
                    shutdown_token,
                )
            }
        });

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        guard
            .wait_for_step(8, cancel, Duration::from_secs(5))
            .await
            .expect("loop must advance across step 8");

        shutdown_token.cancel();
        handle.join().unwrap();

        let recorded = broadcasts.lock().unwrap().clone();
        // Step 5 must have been broadcast under tip_seed without a spurious heal before step 8.
        assert_eq!(
            recorded.iter().find(|&&(s, _)| s == 5).map(|&(_, h)| h),
            Some(expected_under_seed[0]),
            "step 5 must use tip.seed folded at startup without spurious re-fold"
        );
        // Step 8 must be broadcast FIRST with tip_next_seed (prospective check healed 5..=7 first).
        assert_eq!(
            recorded.iter().find(|&&(s, _)| s == 8).map(|&(_, h)| h),
            Some(expected_under_next[3]),
            "step 8 broadcast must already reflect tip.next_seed folded at boundary 4"
        );
        assert_eq!(
            guard.get_steps(ii(5, 8)).unwrap().0,
            expected_under_next,
            "buffer steps 5..=8 must match tip.next_seed lineage"
        );
    }

    /// When `2 * capacity <= reset_frequency`, a stalled boundary tip (`c_step = 10`,
    /// `seed != next_seed`) ages out of the retained seed buffer before step `19`.
    /// Free-run must pause and mark suspect at step 19 instead of hashing step 20 on
    /// the stale `seed` lineage, and a canonical `ReanchorRequest` must heal it onto
    /// `next_seed` so step 20 is broadcast on the right lineage.
    #[tokio::test]
    async fn stalled_boundary_tip_evicted_before_seed_switch_marks_suspect_and_heals() {
        struct RecordingMining(std::sync::Arc<std::sync::Mutex<Vec<(u64, H256)>>>);
        impl MiningBroadcaster for RecordingMining {
            fn broadcast(&self, seed: Seed, _checkpoints: H256List, global_step: u64) {
                self.0.lock().unwrap().push((global_step, seed.0));
            }
            fn broadcast_reanchored(&self) {}
        }

        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 10;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 25;
        let config = Config::new_with_random_peer_id(node_config);

        let tip_seed = H256::repeat_byte(0x11);
        let tip_next_seed = H256::repeat_byte(0x22);
        let raw_step_10 = H256::repeat_byte(0xAA);

        let compute_from_10 = |fold_seed: H256| -> Vec<H256> {
            let mut running = apply_reset_seed(raw_step_10, fold_seed);
            let mut cps = vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
            let mut out = Vec::new();
            for step in 11..=20_u64 {
                let salt = U256::from(step_number_to_salt_number(&config.vdf, step - 1));
                vdf_sha(
                    salt,
                    &mut running,
                    config.vdf.num_checkpoints_in_vdf_step,
                    config.vdf.num_iterations_per_checkpoint(),
                    &mut cps,
                );
                out.push(running);
            }
            out
        };
        let expected_under_next = compute_from_10(tip_next_seed);

        // `capacity = 4` -> `max_retained = 8 <= reset_frequency (10)`.
        let vdf_state = Arc::new(std::sync::RwLock::new(crate::state::VdfState::new(
            4,
            0,
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )));
        let canonical_window: Vec<H256> = (1..=9)
            .map(H256::from_low_u64_be)
            .chain(std::iter::once(raw_step_10))
            .collect();
        {
            let mut g = vdf_state.write().unwrap();
            for (i, h) in canonical_window.iter().enumerate() {
                let step = (i + 1) as u64;
                g.set_canonical_step(step);
                g.store_step(Seed(*h), step);
            }
        }
        enable_mining(&vdf_state);

        let mut tip = IrysBlockHeader::new_mock_header();
        tip.vdf_limiter_info.global_step_number = 10;
        tip.vdf_limiter_info.output = raw_step_10;
        tip.vdf_limiter_info.seed = tip_seed;
        tip.vdf_limiter_info.next_seed = tip_next_seed;
        tip.vdf_limiter_info.steps = H256List(vec![raw_step_10]);

        let (_ff_tx, ff_rx, signals) = crate::vdf_utils::fast_forward_channel();
        let (reanchor_tx, reanchor_rx) = crate::vdf_utils::reanchor_channel();
        let shutdown_token = CancellationToken::new();
        let broadcasts = Arc::new(std::sync::Mutex::new(Vec::new()));

        let vdf_cfg = config.vdf.clone();
        let state_bg = Arc::clone(&vdf_state);
        let signals_bg = signals.clone();
        let shutdown_bg = shutdown_token.clone();
        let bcast_bg = Arc::clone(&broadcasts);
        let handle = std::thread::spawn(move || {
            run_vdf(
                &vdf_cfg,
                10,
                reset_applied_anchor_hash(10, 10, raw_step_10, tip_seed),
                tip_next_seed,
                ff_rx,
                reanchor_rx,
                signals_bg,
                RecordingMining(bcast_bg),
                state_bg,
                MockBlockProvider(tip),
                ChainSyncState::new(false, false),
                shutdown_bg,
            );
        });

        // Must pause & mark suspect at step 19 without broadcasting step 20 on stale `tip_seed`.
        tokio::time::timeout(Duration::from_secs(5), signals.wait_for_suspect(None))
            .await
            .expect("evicted stalled boundary tip must mark buffer suspect before step 20");
        let guard = VdfStateReadonly::new(Arc::clone(&vdf_state));
        assert_eq!(guard.current_step(), 19);
        assert!(
            broadcasts.lock().unwrap().iter().all(|&(s, _)| s < 20),
            "step 20 must never be broadcast before re-anchoring onto tip.next_seed"
        );

        // Deliver canonical re-anchor -> heals 11..=19 onto `tip_next_seed` and broadcasts step 20.
        assert!(reanchor_tx.try_send(crate::vdf_utils::ReanchorRequest {
            canonical_seeds: canonical_window.iter().copied().map(Seed).collect(),
            c_step: 10,
            seed: tip_seed,
            next_seed: tip_next_seed,
        }));
        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        guard
            .wait_for_step(20, cancel, Duration::from_secs(5))
            .await
            .expect("re-anchored loop must advance and broadcast step 20");

        shutdown_token.cancel();
        handle.join().unwrap();

        let recorded = broadcasts.lock().unwrap().clone();
        assert_eq!(
            recorded.iter().find(|&&(s, _)| s == 20).map(|&(_, h)| h),
            Some(*expected_under_next.last().unwrap()),
            "step 20 broadcast must match tip.next_seed lineage after re-anchor"
        );
    }

    /// If a competing fork's post-boundary step `B + 1` (carrying
    /// `reset_seed = Some(competing_seed)`) is fast-forwarded on equal raw
    /// boundary output `O_B` while canonical tip expects `canonical_seed`,
    /// `run_vdf` records `competing_seed` in `free_run_folds[B]` and repairs
    /// `B + 1` onto `canonical_seed`.
    #[tokio::test]
    async fn competing_ff_reset_seed_at_shared_raw_boundary_is_detected_and_repaired() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 4;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 25;
        let config = Config::new_with_random_peer_id(node_config);

        let canonical_seed = H256::repeat_byte(0xAA);
        let competing_seed = H256::repeat_byte(0xBB);
        let raw_step_4 = H256::repeat_byte(0x44);

        let compute_step_5 = |fold_seed: H256| -> H256 {
            let mut running = apply_reset_seed(raw_step_4, fold_seed);
            let mut cps = vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
            let salt = U256::from(step_number_to_salt_number(&config.vdf, 4));
            vdf_sha(
                salt,
                &mut running,
                config.vdf.num_checkpoints_in_vdf_step,
                config.vdf.num_iterations_per_checkpoint(),
                &mut cps,
            );
            running
        };
        let canonical_step_5 = compute_step_5(canonical_seed);
        let competing_step_5 = compute_step_5(competing_seed);
        assert_ne!(canonical_step_5, competing_step_5);

        let vdf_state = mocked_vdf_service(&config);
        {
            let mut g = vdf_state.write().unwrap();
            for s in 1..=3_u64 {
                g.store_step(Seed(H256::from_low_u64_be(s)), s);
            }
            g.store_step(Seed(raw_step_4), 4);
        }
        enable_mining(&vdf_state);
        let guard = VdfStateReadonly::new(vdf_state.clone());

        // Canonical tip at step 2 pins `canonical_seed` for boundary 4.
        let provider = ControllableBlockProvider::new();
        provider.set_snapshot(
            H256::repeat_byte(0x01),
            canonical_seed,
            2,
            H256::from_low_u64_be(2),
        );

        let (ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        ff_tx
            .send(Traced::new(VdfStep {
                step: competing_step_5,
                global_step_number: 5,
                prev_step: raw_step_4,
                reset_seed: Some(competing_seed),
                verified: true,
                generation: 0,
            }))
            .await
            .unwrap();

        let signals = crate::vdf_utils::ReanchorSignals::new();
        let shutdown_token = CancellationToken::new();
        let initial_hash = reset_applied_anchor_hash(4, 4, raw_step_4, canonical_seed);
        let handle = std::thread::spawn({
            let config = config.clone();
            let provider = provider.clone();
            let signals = signals.clone();
            let shutdown_token = shutdown_token.clone();
            let vdf_state = vdf_state.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    4,
                    initial_hash,
                    canonical_seed,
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

        for _ in 0..200 {
            if signals.generation() >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            signals.generation() >= 1,
            "competing reset seed on FF step 5 must trigger in-place repair"
        );
        assert_eq!(
            guard.get_steps(ii(5, 5)).unwrap().0[0],
            canonical_step_5,
            "step 5 must be repaired onto canonical_seed"
        );

        shutdown_token.cancel();
        handle.join().unwrap();
    }

    /// When the canonical tip changes `next_seed` while
    /// `global_step_number` sits right on boundary `B`, `run_vdf` re-folds the
    /// carried `hash` in place BEFORE hashing `B + 1` (zero wasted SHA step,
    /// zero generation bump).
    #[tokio::test]
    async fn stale_fold_at_current_boundary_refolds_hash_before_next_step() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 4;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 25;
        let config = Config::new_with_random_peer_id(node_config);

        let old_seed = H256::repeat_byte(0x10);
        let new_seed = H256::repeat_byte(0x20);
        let raw_step_4 = H256::repeat_byte(0x44);

        let mut expected_step_5 = apply_reset_seed(raw_step_4, new_seed);
        let mut cps = vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
        vdf_sha(
            U256::from(step_number_to_salt_number(&config.vdf, 4)),
            &mut expected_step_5,
            config.vdf.num_checkpoints_in_vdf_step,
            config.vdf.num_iterations_per_checkpoint(),
            &mut cps,
        );

        let vdf_state = mocked_vdf_service(&config);
        {
            let mut g = vdf_state.write().unwrap();
            for s in 1..=3_u64 {
                g.store_step(Seed(H256::from_low_u64_be(s)), s);
            }
            g.store_step(Seed(raw_step_4), 4);
        }
        enable_mining(&vdf_state);
        let guard = VdfStateReadonly::new(vdf_state.clone());

        // Tip at step 2 already updated `next_seed` to `new_seed`, while startup
        // carried `old_seed` folded into `initial_hash` at boundary 4.
        let provider = ControllableBlockProvider::new();
        provider.set_snapshot(
            H256::repeat_byte(0x01),
            new_seed,
            2,
            H256::from_low_u64_be(2),
        );

        let signals = crate::vdf_utils::ReanchorSignals::new();
        let (_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        let shutdown_token = CancellationToken::new();
        let stale_hash = reset_applied_anchor_hash(4, 4, raw_step_4, old_seed);

        let handle = std::thread::spawn({
            let config = config.clone();
            let provider = provider.clone();
            let signals = signals.clone();
            let shutdown_token = shutdown_token.clone();
            let vdf_state = vdf_state.clone();
            move || {
                run_vdf(
                    &config.vdf,
                    4,
                    stale_hash,
                    old_seed,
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

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        guard
            .wait_for_step(5, cancel, Duration::from_secs(5))
            .await
            .expect("must compute step 5");

        shutdown_token.cancel();
        handle.join().unwrap();

        assert_eq!(
            guard.get_steps(ii(5, 5)).unwrap().0[0],
            expected_step_5,
            "step 5 must be computed with the re-folded new_seed immediately"
        );
        assert_eq!(
            signals.generation(),
            0,
            "in-place re-fold at boundary 4 must not bump generation"
        );
    }

    /// Multi-batch fast-forward of a canonical child spanning `c_step + rf` from
    /// a boundary-ending tip (`seed != next_seed`): Batch 0 stamps `tip.next_seed`
    /// at `c_step`, and `run_vdf` must preserve that fold instead of rewriting
    /// Batch 0 back onto `tip.seed` and bumping `generation` before Batch 1 arrives.
    #[tokio::test]
    async fn multi_batch_ff_of_boundary_spanning_child_does_not_spuriously_rewrite() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 4;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 4;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 4;
        let config = Config::new_with_random_peer_id(node_config);

        let tip_seed = H256::repeat_byte(0x11);
        let tip_next_seed = H256::repeat_byte(0x22);
        let raw_step_4 = H256::repeat_byte(0x44);

        let mut running = apply_reset_seed(raw_step_4, tip_next_seed);
        let mut cps = vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
        let mut child_steps = Vec::new();
        for step in 5..=8_u64 {
            let salt = U256::from(step_number_to_salt_number(&config.vdf, step - 1));
            vdf_sha(
                salt,
                &mut running,
                config.vdf.num_checkpoints_in_vdf_step,
                config.vdf.num_iterations_per_checkpoint(),
                &mut cps,
            );
            child_steps.push(running);
        }

        let vdf_state = mocked_vdf_service(&config);
        {
            let mut w = vdf_state.write().unwrap();
            for s in 1..=3_u64 {
                w.store_step(Seed(H256::from_low_u64_be(s)), s);
            }
            w.store_step(Seed(raw_step_4), 4);
        }
        let guard = VdfStateReadonly::new(vdf_state.clone());
        enable_mining(&vdf_state);

        let provider = ControllableBlockProvider::new();
        provider.set_snapshot(tip_seed, tip_next_seed, 4, raw_step_4);

        let (ff_tx, ff_rx, signals) = crate::fast_forward_channel();
        let shutdown_token = CancellationToken::new();
        let startup_hash = reset_applied_anchor_hash(4, 4, raw_step_4, tip_seed);

        // Send Batch 0 (steps 5..=6) BEFORE starting `run_vdf` so Batch 0 drains
        // while `c_step == 4` and `prospective_step == 7 < 8`.
        let gen0 = ff_tx.current_generation();
        ff_tx
            .send_batch(
                5,
                raw_step_4,
                &child_steps[..2],
                Some((tip_next_seed, 4)),
                true,
                Duration::from_secs(1),
                gen0,
            )
            .await
            .expect("batch 0 send");

        struct PauseAfterStep6Provider {
            inner: ControllableBlockProvider,
            mining_flag: Arc<std::sync::atomic::AtomicBool>,
        }
        impl BlockProvider for PauseAfterStep6Provider {
            fn canonical_vdf_snapshot(&self, step_number: u64) -> Option<CanonicalVdfSnapshot> {
                // `mining_enabled` was already loaded as `true` for the step-6
                // iteration, so clearing the flag here lets step 6 run its fold
                // check + step-7 hash while guaranteeing step 7 pauses before step 8.
                if step_number >= 6 {
                    self.mining_flag
                        .store(false, std::sync::atomic::Ordering::Relaxed);
                }
                self.inner.canonical_vdf_snapshot(step_number)
            }
        }

        struct RecordingMining(std::sync::Arc<std::sync::Mutex<Vec<u64>>>);
        impl MiningBroadcaster for RecordingMining {
            fn broadcast(&self, _seed: Seed, _checkpoints: H256List, global_step: u64) {
                self.0.lock().unwrap().push(global_step);
            }
            fn broadcast_reanchored(&self) {}
        }

        let broadcasted = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let mining_flag = vdf_state.read().unwrap().mining_flag();
        let pause_provider = PauseAfterStep6Provider {
            inner: provider.clone(),
            mining_flag,
        };
        let handle = std::thread::spawn({
            let config = config.clone();
            let signals = signals.clone();
            let shutdown_token = shutdown_token.clone();
            let vdf_state = vdf_state.clone();
            let broadcasted = std::sync::Arc::clone(&broadcasted);
            move || {
                run_vdf(
                    &config.vdf,
                    4,
                    startup_hash,
                    tip_next_seed,
                    ff_rx,
                    crate::reanchor_channel().1,
                    signals,
                    RecordingMining(broadcasted),
                    vdf_state,
                    pause_provider,
                    ChainSyncState::new(false, false),
                    shutdown_token,
                )
            }
        });

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        // Step 7 proves the post-Batch-0 fold check ran while mining was enabled;
        // `PauseAtStep7Provider` then pauses mining synchronously before step 8 so
        // only Batch 1 can advance the buffer to step 8.
        guard
            .wait_for_step(7, Arc::clone(&cancel), Duration::from_secs(5))
            .await
            .expect("batch 0 + suppressed step 7 must advance without stalling");
        assert_eq!(
            guard.current_step(),
            7,
            "free-run must pause at step 7 before Batch 1 is sent"
        );
        assert_eq!(
            signals.generation(),
            0,
            "Batch 0 fast-forward with tip.next_seed must not trigger a spurious tail rewrite"
        );
        assert_eq!(
            guard.get_steps(ii(5, 6)).unwrap().0,
            child_steps[..2],
            "Batch 0 steps must remain intact on tip.next_seed lineage"
        );
        assert!(
            !broadcasted.lock().unwrap().contains(&7),
            "short-child step 7 on preserved tip.next_seed fold must not be broadcast to miners"
        );

        // Batch 1 (steps 7..=8) stamped with original `gen0` must still succeed
        // and advance to step 8 while mining is paused.
        ff_tx
            .send_batch(
                7,
                child_steps[1],
                &child_steps[2..],
                Some((tip_next_seed, 4)),
                true,
                Duration::from_secs(1),
                gen0,
            )
            .await
            .expect("batch 1 must not abort with VdfReanchorGenerationChanged");

        guard
            .wait_for_step(8, cancel, Duration::from_secs(5))
            .await
            .expect("batch 1 must advance to step 8");

        shutdown_token.cancel();
        handle.join().unwrap();

        assert_eq!(guard.get_steps(ii(5, 8)).unwrap().0, child_steps);
        assert_eq!(signals.generation(), 0);
    }

    /// When free-run is disabled (`is_mining_enabled == false`) and the canonical
    /// tip sits ahead of `global_step_number` with an agreeing immediate predecessor
    /// (`c_first == global_step_number + 1`) and an empty fast-forward channel,
    /// `run_vdf` must mark the buffer suspect so `heal_tail` imports the
    /// remaining canonical steps instead of freezing below `c_step`.
    #[tokio::test]
    async fn tip_ahead_agreeing_predecessor_with_empty_ff_marks_suspect_when_mining_disabled() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 10;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 4;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 4;
        let config = Config::new_with_random_peer_id(node_config);

        let vdf_state = mocked_vdf_service(&config);
        let step_5 = H256::from_low_u64_be(5);
        {
            let mut g = vdf_state.write().unwrap();
            for s in 1..=5_u64 {
                g.store_step(Seed(H256::from_low_u64_be(s)), s);
            }
        }
        // Mining remains disabled; canonical tip spans 6..=8 with prev_output == buffer[5].
        let provider = ControllableBlockProvider::new();
        let mut tip_info = IrysBlockHeader::new_mock_header().vdf_limiter_info.clone();
        tip_info.global_step_number = 8;
        tip_info.prev_output = step_5;
        tip_info.steps = H256List(vec![
            H256::from_low_u64_be(6),
            H256::from_low_u64_be(7),
            H256::from_low_u64_be(8),
        ]);
        tip_info.output = H256::from_low_u64_be(8);
        provider.set_full_info(tip_info);

        let signals = crate::vdf_utils::ReanchorSignals::new();
        let (_ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
        let (_reanchor_tx, reanchor_rx) = crate::reanchor_channel();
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
                    step_5,
                    H256::repeat_byte(0xAA),
                    ff_rx,
                    reanchor_rx,
                    signals,
                    MockMining,
                    vdf_state,
                    provider,
                    ChainSyncState::new(false, false),
                    shutdown_token,
                )
            }
        });

        let generation = tokio::time::timeout(
            Duration::from_secs(3),
            signals.wait_for_suspect(None),
        )
        .await
        .expect("non-mining node with empty FF channel behind agreeing canonical tip must wake wait_for_suspect");
        assert_eq!(generation, 0);
        shutdown_token.cancel();
        handle.join().unwrap();

        assert!(signals.is_buffer_suspect());
    }

    /// If canonical tip advances past reset boundary `B` (say step 6 with `rf = 4`)
    /// and then reorgs backwards onto a heavier fork ending at `B` (step 4) sharing
    /// the raw boundary output `O_4` with a distinct `next_seed`, `run_vdf` must
    /// retain/check boundary `B` and repair `5..=7` in place before computing step 8.
    #[tokio::test]
    async fn backward_reorg_onto_reset_boundary_repairs_tail_before_next_boundary() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 4;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 4;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 4;
        let config = Config::new_with_random_peer_id(node_config);

        let raw_step_4 = H256::repeat_byte(0x44);
        let old_seed = H256::repeat_byte(0x11);
        let new_next_seed = H256::repeat_byte(0x22);

        let compute_from_4 = |fold_seed: H256| -> Vec<H256> {
            let mut running = apply_reset_seed(raw_step_4, fold_seed);
            let mut cps = vec![H256::default(); config.vdf.num_checkpoints_in_vdf_step];
            let mut out = Vec::new();
            for step in 5..=8_u64 {
                let salt = U256::from(step_number_to_salt_number(&config.vdf, step - 1));
                vdf_sha(
                    salt,
                    &mut running,
                    config.vdf.num_checkpoints_in_vdf_step,
                    config.vdf.num_iterations_per_checkpoint(),
                    &mut cps,
                );
                out.push(running);
            }
            out
        };
        let old_chain = compute_from_4(old_seed);
        let repaired_chain = compute_from_4(new_next_seed);
        assert_ne!(old_chain[3], repaired_chain[3]);

        // Start as if the node was already at canonical tip step 6 (past boundary 4),
        // so `free_run_folds` has no entry for boundary 4 (simulating restart or prior tip > 4).
        let vdf_state = mocked_vdf_service(&config);
        {
            let mut g = vdf_state.write().unwrap();
            for s in 1..=3_u64 {
                g.store_step(Seed(H256::from_low_u64_be(s)), s);
            }
            g.store_step(Seed(raw_step_4), 4);
            g.store_step(Seed(old_chain[0]), 5);
            g.store_step(Seed(old_chain[1]), 6);
        }
        enable_mining(&vdf_state);
        let guard = VdfStateReadonly::new(vdf_state.clone());

        // Reorg moves canonical tip backwards to boundary 4 with `seed = old_seed`
        // and `next_seed = new_next_seed`.
        let provider = ControllableBlockProvider::new();
        provider.set_snapshot(old_seed, new_next_seed, 4, raw_step_4);

        let signals = crate::vdf_utils::ReanchorSignals::new();
        let (_ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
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
                    6,
                    old_chain[1],
                    old_seed,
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

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        guard
            .wait_for_step(8, cancel, Duration::from_secs(5))
            .await
            .expect("must advance through step 8");

        shutdown_token.cancel();
        handle.join().unwrap();

        assert_eq!(
            guard.get_steps(ii(5, 8)).unwrap().0,
            repaired_chain,
            "backward reorg onto boundary 4 must repair steps 5..=8 onto new_next_seed"
        );
    }

    /// With the confirmation gate removed, free-running past `2 * capacity`
    /// while the canonical tip stays stalled must keep `VdfState::seeds`
    /// strictly bounded (`<= 2 * capacity`) without tripping an infinite
    /// out-of-window re-anchor loop once the already-verified tip ages out.
    #[tokio::test]
    async fn stalled_canonical_tip_caps_retained_seeds_without_infinite_reanchor() {
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().vdf.reset_frequency = 4;
        node_config.consensus.get_mut().vdf.sha_1s_difficulty = 4;
        node_config
            .consensus
            .get_mut()
            .vdf
            .num_checkpoints_in_vdf_step = 4;
        let config = Config::new_with_random_peer_id(node_config);

        let capacity = 8_usize;
        let step_1 = H256::repeat_byte(0x11);
        let mut state = crate::state::VdfState::new(
            capacity,
            0,
            Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        state.store_step(Seed(step_1), 1);
        let vdf_state: AtomicVdfState = Arc::new(std::sync::RwLock::new(state));
        let guard = VdfStateReadonly::new(vdf_state.clone());

        let provider = ControllableBlockProvider::new();
        provider.set_snapshot(H256::repeat_byte(0xAA), H256::repeat_byte(0xBB), 1, step_1);

        let signals = crate::vdf_utils::ReanchorSignals::new();
        let (_ff_tx, ff_rx) = mpsc::channel::<Traced<VdfStep>>(16);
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
                    1,
                    step_1,
                    H256::repeat_byte(0xBB),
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

        let cancel = Arc::new(AtomicU8::new(CancelEnum::Continue as u8));
        guard
            .wait_for_step(25, cancel, Duration::from_secs(5))
            .await
            .expect("must keep stepping past 2 * capacity while canonical tip is stalled");

        shutdown_token.cancel();
        handle.join().unwrap();

        let retained_len = vdf_state.read().unwrap().seeds.len();
        assert!(
            retained_len <= capacity * 2,
            "retained seeds ({retained_len}) must stay bounded by 2 * capacity ({})",
            capacity * 2
        );
        assert!(
            !signals.is_buffer_suspect(),
            "aging out an already-verified stationary canonical anchor must not mark suspect"
        );
    }

    mod apply_reanchor_tests {
        use super::super::{HealResult, TailHeal, heal_tail, process_reset};
        use crate::state::{AtomicVdfState, VdfState};
        use crate::vdf_utils::ReanchorRequest;
        use crate::{VdfStep, apply_reset_seed, step_number_to_salt_number, vdf_sha};
        use irys_types::{
            Config, H256, NodeConfig, Traced, U256, VdfConfig, block_production::Seed,
        };
        use nodit::interval::ii;
        use std::collections::{BTreeMap, VecDeque};
        use std::sync::Arc;
        use std::sync::RwLock;
        use std::sync::atomic::AtomicBool;
        use tokio::sync::mpsc::Receiver;
        use tokio_util::sync::CancellationToken;

        enum ReanchorOutcome {
            Healed {
                new_step: u64,
                new_hash: H256,
                new_next_seed: H256,
            },
            Skipped,
            PoisonedLock,
        }

        fn apply_reanchor(
            req: ReanchorRequest,
            config: &VdfConfig,
            vdf_state: &AtomicVdfState,
            live_step: u64,
            checkpoints: &mut [H256],
            shutdown_token: &CancellationToken,
            ff_rx: &mut Receiver<Traced<VdfStep>>,
        ) -> ReanchorOutcome {
            let target_step = live_step.max(req.c_step);
            let new_next_seed = req.next_seed;
            match heal_tail(
                TailHeal {
                    seeds: req.canonical_seeds,
                    anchor_step: req.c_step,
                    target_step,
                    fold_target_step: target_step.saturating_add(1),
                    c_step: req.c_step,
                    tip_seed: req.seed,
                    tip_next_seed: req.next_seed,
                    folds: BTreeMap::new(),
                    mark_canonical_unverified: true,
                },
                config,
                vdf_state,
                checkpoints,
                shutdown_token,
                ff_rx,
            ) {
                HealResult::Healed(new_step, new_hash, _) => ReanchorOutcome::Healed {
                    new_step,
                    new_hash,
                    new_next_seed,
                },
                HealResult::Skipped => ReanchorOutcome::Skipped,
                HealResult::PoisonedLock => ReanchorOutcome::PoisonedLock,
            }
        }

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
            node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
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
            node_config.consensus.get_mut().vdf.sha_1s_difficulty = 25;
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
        #[case::on_boundary_tip_at_switch_edge(10, 14)]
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
            state.seeds = vec![poison; live_step as usize].into();
            let vdf_state: AtomicVdfState = Arc::new(RwLock::new(state));

            let seed = H256::repeat_byte(0x44);
            let next_seed = H256::repeat_byte(0x22);
            let canonical_window: Vec<H256> = (1..=c_step).map(H256::from_low_u64_be).collect();
            let request = ReanchorRequest {
                canonical_seeds: canonical_window.iter().copied().map(Seed).collect(),
                c_step,
                seed,
                next_seed,
            };

            // Queue pre-heal fast-forward steps; both must be drained and discarded.
            let (ff_tx, mut ff_rx) = tokio::sync::mpsc::channel(16);
            ff_tx
                .try_send(irys_types::Traced::new(crate::VdfStep {
                    step: H256::repeat_byte(0x01),
                    global_step_number: live_step,
                    prev_step: H256::zero(),
                    reset_seed: None,
                    verified: true,
                    generation: 0,
                }))
                .unwrap();
            ff_tx
                .try_send(irys_types::Traced::new(crate::VdfStep {
                    step: H256::repeat_byte(0x02),
                    global_step_number: live_step + 1,
                    prev_step: H256::zero(),
                    reset_seed: None,
                    verified: true,
                    generation: 0,
                }))
                .unwrap();

            let mut checkpoints = vec![H256::default(); vdf.num_checkpoints_in_vdf_step];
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
            )
            else {
                panic!("a multi-boundary tail must heal, not skip");
            };
            assert_eq!(new_step, live_step);
            assert_eq!(new_next_seed, next_seed);
            assert!(
                ff_rx.try_recv().is_err(),
                "pre-heal FF channel must be completely drained during tail recompute"
            );

            // Independently derive exact protocol step sequence across every boundary.
            let rf = vdf.reset_frequency as u64;
            let mut expected = canonical_window;
            let mut running = *expected.last().unwrap();
            let fold_target = live_step.saturating_add(1);
            if c_step.is_multiple_of(rf) {
                let fold =
                    crate::tip_child_reset_seed(c_step, seed, next_seed, c_step, fold_target, rf);
                running = apply_reset_seed(running, fold);
            }
            for step in (c_step + 1)..=live_step {
                let salt = U256::from(step_number_to_salt_number(vdf, step - 1));
                vdf_sha(
                    salt,
                    &mut running,
                    vdf.num_checkpoints_in_vdf_step,
                    vdf.num_iterations_per_checkpoint(),
                    &mut checkpoints,
                );
                expected.push(running);
                if step.is_multiple_of(rf) {
                    let fold =
                        crate::tip_child_reset_seed(c_step, seed, next_seed, step, fold_target, rf);
                    running = apply_reset_seed(running, fold);
                }
            }

            let guard = vdf_state.read().unwrap();
            assert_eq!(
                guard.get_steps(ii(1, live_step)).unwrap().0,
                expected,
                "multi-boundary healed steps must match independently computed protocol hashes"
            );
            assert_eq!(new_hash, running, "returned running hash must match");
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

            let seed = H256::repeat_byte(0x44);
            let next_seed = H256::repeat_byte(0x22);
            let canonical_window: Vec<H256> = (1..=c_step).map(H256::from_low_u64_be).collect();
            let request = ReanchorRequest {
                canonical_seeds: canonical_window.iter().copied().map(Seed).collect(),
                c_step,
                seed,
                next_seed,
            };
            let (_ff_tx, mut ff_rx) = tokio::sync::mpsc::channel(16);
            let mut checkpoints = vec![H256::default(); vdf.num_checkpoints_in_vdf_step];

            let ReanchorOutcome::Healed { new_hash, .. } = apply_reanchor(
                request,
                vdf,
                &vdf_state,
                live_step,
                &mut checkpoints,
                &CancellationToken::new(),
                &mut ff_rx,
            ) else {
                panic!("long free-run tail must heal");
            };

            let rf = vdf.reset_frequency as u64;
            let mut expected = canonical_window;
            let mut running = *expected.last().unwrap();
            for step in (c_step + 1)..=live_step {
                let salt = U256::from(step_number_to_salt_number(vdf, step - 1));
                vdf_sha(
                    salt,
                    &mut running,
                    vdf.num_checkpoints_in_vdf_step,
                    vdf.num_iterations_per_checkpoint(),
                    &mut checkpoints,
                );
                expected.push(running);
                if step.is_multiple_of(rf) {
                    running = apply_reset_seed(running, next_seed);
                }
            }

            let guard = vdf_state.read().unwrap();
            let max_retained = capacity * 2;
            assert_eq!(
                guard.seeds.len(),
                max_retained,
                "retained window must stay capped at 2 * capacity even on long free-run tails"
            );
            let retained_first = live_step - max_retained as u64 + 1;
            assert_eq!(
                guard.get_steps(ii(retained_first, live_step)).unwrap().0,
                expected[(retained_first - 1) as usize..],
                "must accurately recompute and retain the latest 2 * capacity steps through live_step"
            );
            assert_eq!(new_hash, running);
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
            let outcome = apply_reanchor(
                request,
                vdf,
                &vdf_state,
                live_step,
                &mut checkpoints,
                &cancelled,
                &mut ff_rx,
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
