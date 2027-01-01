use crate::VdfStep;
use irys_types::H256;
use irys_types::Traced;
use irys_types::block_production::Seed;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::sync::Notify;
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::sync::watch;
use tokio::time::{Duration, timeout};

/// Bound for the inbound VDF fast-forward channel. Owned by `irys-vdf` so the
/// VDF crate, not the actor hub, defines the contract. `run_vdf` fully drains
/// this channel between each ~1s SHA step, so a healthy consumer never fills it.
pub const VDF_FAST_FORWARD_CHANNEL_CAPACITY: usize = 4_096;

/// Shared re-anchor generation + buffer-suspect flag (FF senders, `run_vdf`,
/// block-tree gate, validation watchdog). Generation bumps on applied heal;
/// suspect is set while a heal is pending/running; `recompute_in_progress` is
/// set while `run_vdf` rewrites its tail in place. Also records whether
/// `run_vdf` stopped because the node is shutting down.
#[derive(Debug, Clone)]
pub struct ReanchorSignals {
    generation: Arc<AtomicU64>,
    buffer_suspect: Arc<AtomicBool>,
    recompute_in_progress: Arc<AtomicBool>,
    stopped_for_shutdown: Arc<AtomicBool>,
    suspect_notify: Arc<Notify>,
}

impl ReanchorSignals {
    pub(crate) fn new() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            buffer_suspect: Arc::new(AtomicBool::new(false)),
            recompute_in_progress: Arc::new(AtomicBool::new(false)),
            stopped_for_shutdown: Arc::new(AtomicBool::new(false)),
            suspect_notify: Arc::new(Notify::new()),
        }
    }

    /// `run_vdf` only, just before it exits on the shutdown token and drops the
    /// fast-forward receiver. Release.
    pub(crate) fn record_shutdown_stop(&self) {
        self.stopped_for_shutdown.store(true, Ordering::Release);
        self.clear_buffer_suspect();
    }

    /// True once `run_vdf` has exited on the shutdown token. A poisoned-lock exit
    /// never sets it, so a closed channel without it still means a dead VDF thread.
    pub fn is_stopped_for_shutdown(&self) -> bool {
        self.stopped_for_shutdown.load(Ordering::Acquire)
    }

    /// Current re-anchor generation (`0` until first applied heal). Acquire.
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Clear the suspect flag without bumping `generation` (`run_vdf` only, on
    /// skipped/aborted heal or exit so non-applied heals cannot leave free-run
    /// paused or metrics stuck). Release.
    pub(crate) fn clear_buffer_suspect(&self) {
        self.buffer_suspect.store(false, Ordering::Release);
        crate::metrics::record_buffer_suspect(false);
    }

    /// After `reanchor_seeds_to`: bump generation and clear suspect (`run_vdf` only).
    pub(crate) fn record_heal_applied(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        self.clear_buffer_suspect();
        self.suspect_notify.notify_waiters();
        crate::metrics::record_reanchor_healed();
    }

    /// Mark buffer untrusted (gate before queue; `run_vdf` on consume or mismatch). Release.
    pub fn mark_buffer_suspect(&self) {
        self.buffer_suspect.store(true, Ordering::Release);
        self.suspect_notify.notify_waiters();
        crate::metrics::record_buffer_suspect(true);
    }

    /// True while a re-anchor is pending/running — do not trust the seed buffer.
    pub fn is_buffer_suspect(&self) -> bool {
        self.buffer_suspect.load(Ordering::Acquire)
    }

    /// Mark whether `run_vdf` is actively rewriting/recomputing its tail.
    pub(crate) fn set_recompute_in_progress(&self, in_progress: bool) {
        self.recompute_in_progress
            .store(in_progress, Ordering::Release);
        if !in_progress {
            self.suspect_notify.notify_waiters();
        }
    }

    /// True while `run_vdf` is recomputing its tail (treated as active progress, not a stall).
    pub fn is_recompute_in_progress(&self) -> bool {
        self.recompute_in_progress.load(Ordering::Acquire)
    }

    /// Waits until suspect (and not already recomputing) under a generation != `handled_generation`.
    pub async fn wait_for_suspect(&self, handled_generation: Option<u64>) -> u64 {
        loop {
            let notified = self.suspect_notify.notified();
            tokio::pin!(notified);
            // Register BEFORE checking atomics so `notify_waiters()` cannot be lost.
            notified.as_mut().enable();
            let generation = self.generation();
            if self.is_buffer_suspect()
                && !self.is_recompute_in_progress()
                && handled_generation != Some(generation)
            {
                return generation;
            }
            notified.await;
        }
    }
}

#[cfg(any(test, feature = "test-utils"))]
impl ReanchorSignals {
    pub fn test_record_heal_applied(&self) {
        self.record_heal_applied();
    }

    pub fn test_set_recompute_in_progress(&self, in_progress: bool) {
        self.set_recompute_in_progress(in_progress);
    }
}

/// Generation changed mid-validation; batch must revalidate (not invalid).
#[derive(Debug, thiserror::Error)]
#[error(
    "VDF re-anchor generation changed during validation (captured {captured}, current {current}); batch dropped for revalidation"
)]
pub struct VdfReanchorGenerationChanged {
    pub captured: u64,
    pub current: u64,
}

/// `run_vdf` stopped for shutdown before this batch was fast-forwarded; the batch
/// must requeue (not invalid, and not a node fault).
#[derive(Debug, thiserror::Error)]
#[error("VDF thread stopped for shutdown before step {step} was fast-forwarded")]
pub struct VdfFastForwardStopped {
    pub step: u64,
}

/// Fast-forward send half: only validated (or sync-trusted) steps.
#[derive(Debug, Clone)]
pub struct VdfFastForwardSender {
    sender: Sender<Traced<VdfStep>>,
    signals: ReanchorSignals,
}

impl VdfFastForwardSender {
    /// Capture before validation; pass into [`Self::send_batch`].
    pub fn current_generation(&self) -> u64 {
        self.signals.generation()
    }

    /// Replay a contiguous step batch into `run_vdf`, stamped with `captured_generation`,
    /// `prev_step` (raw predecessor of `start_step_number`), optional boundary `(seed, rf)`,
    /// and `verified` (`false` for trusted-sync imports so full validation recomputes them).
    /// Fails with [`VdfReanchorGenerationChanged`] if a heal applied since capture.
    #[expect(clippy::too_many_arguments, reason = "fast-forward batch inputs")]
    #[tracing::instrument(level = "trace", skip_all, err)]
    pub async fn send_batch(
        &self,
        start_step_number: u64,
        prev_step: H256,
        steps: &[H256],
        boundary_reset: Option<(H256, u64)>,
        verified: bool,
        send_timeout: Duration,
        captured_generation: u64,
    ) -> eyre::Result<()> {
        let current = self.signals.generation();
        if current != captured_generation {
            return Err(VdfReanchorGenerationChanged {
                captured: captured_generation,
                current,
            }
            .into());
        }
        for (i, hash) in steps.iter().enumerate() {
            let expected_prev = if i == 0 { prev_step } else { steps[i - 1] };
            let step_num = start_step_number + i as u64;
            let reset_seed = boundary_reset.and_then(|(seed, rf)| {
                (rf > 0 && step_num > 1 && (step_num - 1).is_multiple_of(rf)).then_some(seed)
            });
            match timeout(
                send_timeout,
                self.sender.send(Traced::new(VdfStep {
                    step: *hash,
                    global_step_number: step_num,
                    prev_step: expected_prev,
                    reset_seed,
                    verified,
                    generation: captured_generation,
                })),
            )
            .await
            {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    // Graceful shutdown exits `run_vdf` before validation drains: requeue.
                    // Otherwise `run_vdf` died (poisoned lock): panic so supervisor restarts
                    // rather than mislabeling blocks (see vdf-validation-stall-detection.md).
                    if self.signals.is_stopped_for_shutdown() {
                        return Err(VdfFastForwardStopped { step: step_num }.into());
                    }
                    panic!(
                        "VDF fast-forward channel closed (receiver dropped) while sending step {step_num}; \
                         run_vdf has exited"
                    );
                }
                Err(_) => {
                    // Full bounded channel for `send_timeout` means `run_vdf` is dead or deadlocked;
                    // panic to preserve never-mislabel (see vdf-validation-stall-detection.md).
                    panic!(
                        "VDF fast-forward channel remained full for {send_timeout:?} while sending step {step_num}"
                    );
                }
            }
        }
        Ok(())
    }
}

/// Bounded VDF fast-forward channel + shared [`ReanchorSignals`].
pub fn fast_forward_channel() -> (
    VdfFastForwardSender,
    Receiver<Traced<VdfStep>>,
    ReanchorSignals,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(VDF_FAST_FORWARD_CHANNEL_CAPACITY);
    let signals = ReanchorSignals::new();
    (
        VdfFastForwardSender {
            sender: tx,
            signals: signals.clone(),
        },
        rx,
        signals,
    )
}

/// Heal the seed buffer to canonical while preserving step-counter monotonicity
/// (retaining a live tail when `live_step > c_step`, or advancing to `c_step`
/// when `c_step > live_step`).
#[derive(Debug, Clone)]
pub struct ReanchorRequest {
    /// Canonical seeds for `[c_step - len + 1, c_step]`, oldest first.
    pub canonical_seeds: VecDeque<Seed>,
    /// Canonical tip step; free-running tail is recomputed to `live_step`.
    pub c_step: u64,
    /// Tip `seed` (fold value when `c_step` is on a reset boundary).
    pub seed: H256,
    /// `next_seed` for the first boundary strictly after `c_step`.
    pub next_seed: H256,
}

/// Reset seed a child of tip `(c_step, tip_seed, tip_next_seed)` folds at
/// `boundary >= c_step` when reaching `live_step` (mirrors `VDFLimiterInfo::calculate_seeds`).
#[must_use]
pub fn tip_child_reset_seed(
    c_step: u64,
    tip_seed: H256,
    tip_next_seed: H256,
    boundary: u64,
    live_step: u64,
    reset_frequency: u64,
) -> H256 {
    if boundary > c_step || live_step >= c_step.saturating_add(reset_frequency) {
        tip_next_seed
    } else {
        tip_seed
    }
}

/// First reset boundary where forks splitting at `lca_step` can fold different seeds.
/// `reset_frequency` must be non-zero.
#[must_use]
pub fn first_divergent_boundary(lca_step: u64, reset_frequency: u64) -> u64 {
    (lca_step / reset_frequency)
        .saturating_add(2)
        .saturating_mul(reset_frequency)
}

/// True if progress to `crossing_step` past `lca_step` may have poisoned the buffer.
#[must_use]
pub fn reorg_crossed_divergent_boundary(
    lca_step: u64,
    crossing_step: u64,
    reset_frequency: u64,
) -> bool {
    crossing_step >= first_divergent_boundary(lca_step, reset_frequency)
}

/// Latest-value re-anchor channel (coalesces to newest request).
pub type ReanchorReceiver = watch::Receiver<Option<ReanchorRequest>>;

#[derive(Debug, Clone)]
pub struct VdfReanchorSender(watch::Sender<Option<ReanchorRequest>>);

impl VdfReanchorSender {
    /// Non-blocking publish; replaces any unconsumed request. `false` if VDF is down.
    #[must_use]
    pub fn try_send(&self, request: ReanchorRequest) -> bool {
        self.0.send(Some(request)).is_ok()
    }
}

pub fn reanchor_channel() -> (VdfReanchorSender, ReanchorReceiver) {
    let (tx, rx) = watch::channel(None);
    (VdfReanchorSender(tx), rx)
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::H256;
    use std::time::Duration;

    #[tokio::test]
    async fn vdf_utils_boundary_signals_and_channel_scenarios() {
        // 1. first_divergent_boundary off-by-one invariants across boundary/non-boundary LCAs.
        for (lca, rf, expected) in [(0, 5, 10), (6, 5, 15), (9, 5, 15), (10, 5, 20), (7, 1, 9)] {
            let b = first_divergent_boundary(lca, rf);
            assert_eq!(b, expected);
            assert!(b - rf > lca && b - 2 * rf <= lca);
        }

        // 2. tip_child_reset_seed mirrors VDFLimiterInfo::calculate_seeds.
        let (tip_seed, tip_next) = (H256::repeat_byte(0x11), H256::repeat_byte(0x22));
        assert_eq!(
            tip_child_reset_seed(8, tip_seed, tip_next, 10, 12, 5),
            tip_next
        );
        assert_eq!(
            tip_child_reset_seed(10, tip_seed, tip_next, 10, 14, 5),
            tip_seed
        );
        assert_eq!(
            tip_child_reset_seed(10, tip_seed, tip_next, 10, 15, 5),
            tip_next
        );

        // 3. ReanchorSignals suspect flag, recompute suppression, and per-generation wakeups.
        let sig = ReanchorSignals::new();
        assert!(!sig.is_buffer_suspect());
        sig.mark_buffer_suspect();
        assert!(sig.is_buffer_suspect());
        sig.record_heal_applied();
        assert!(!sig.is_buffer_suspect());
        assert_eq!(sig.generation(), 1);

        let sig = ReanchorSignals::new();
        sig.set_recompute_in_progress(true);
        sig.mark_buffer_suspect();
        let w0 = tokio::spawn({
            let s = sig.clone();
            async move { s.wait_for_suspect(None).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!w0.is_finished());
        sig.set_recompute_in_progress(false);
        let gen0 = tokio::time::timeout(Duration::from_secs(1), w0)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(gen0, 0);

        let w1 = tokio::spawn({
            let s = sig.clone();
            async move { s.wait_for_suspect(Some(gen0)).await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!w1.is_finished());
        sig.record_heal_applied();
        sig.mark_buffer_suspect();
        let gen1 = tokio::time::timeout(Duration::from_secs(1), w1)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(gen1, 1);

        // 4. Latest-value re-anchor watch channel coalesces to newest & detects dropped rx.
        let (tx, mut rx) = reanchor_channel();
        let req = |c_step: u64| ReanchorRequest {
            canonical_seeds: VecDeque::from(vec![Seed(H256::from_low_u64_be(c_step))]),
            c_step,
            seed: H256::zero(),
            next_seed: H256::zero(),
        };
        assert!(tx.try_send(req(10)));
        assert!(tx.try_send(req(20)));
        assert_eq!(rx.borrow_and_update().clone().unwrap().c_step, 20);
        assert!(!rx.has_changed().unwrap());
        drop(rx);
        assert!(!tx.try_send(req(30)));

        // 5. Fast-forward channel: stamps generation & post-boundary reset_seed.
        let (sender, mut rx, signals) = fast_forward_channel();
        signals.record_heal_applied();
        signals.record_heal_applied();
        let captured = sender.current_generation();
        assert_eq!(captured, 2);
        let batch_prev = H256::from_low_u64_be(9);
        let steps = [H256::from_low_u64_be(1), H256::from_low_u64_be(2)];
        let block_seed = H256::repeat_byte(0xAA);
        sender
            .send_batch(
                10,
                batch_prev,
                &steps,
                Some((block_seed, 10)),
                true,
                Duration::from_secs(1),
                captured,
            )
            .await
            .unwrap();
        let first = rx.recv().await.unwrap().into_parts().0;
        assert_eq!(
            (
                first.global_step_number,
                first.step,
                first.prev_step,
                first.reset_seed,
                first.verified,
                first.generation
            ),
            (10, steps[0], batch_prev, None, true, captured)
        );
        let second = rx.recv().await.unwrap().into_parts().0;
        assert_eq!(
            (
                second.global_step_number,
                second.step,
                second.prev_step,
                second.reset_seed,
                second.verified,
                second.generation
            ),
            (11, steps[1], steps[0], Some(block_seed), true, captured)
        );

        // 6. Stale generation aborts with VdfReanchorGenerationChanged and delivers nothing.
        signals.record_heal_applied();
        let err = sender
            .send_batch(
                1,
                H256::zero(),
                &[H256::zero()],
                None,
                true,
                Duration::from_secs(1),
                captured,
            )
            .await
            .unwrap_err();
        let changed = err.downcast_ref::<VdfReanchorGenerationChanged>().unwrap();
        assert_eq!(
            (changed.captured, changed.current),
            (captured, captured + 1)
        );
        assert!(rx.try_recv().is_err());

        // 7. Dropped receiver after shutdown surfaces typed VdfFastForwardStopped (no panic).
        let (sender, rx, signals) = fast_forward_channel();
        signals.record_shutdown_stop();
        drop(rx);
        let captured = sender.current_generation();
        let err = sender
            .send_batch(
                7,
                H256::zero(),
                &[H256::zero()],
                None,
                true,
                Duration::from_millis(50),
                captured,
            )
            .await
            .unwrap_err();
        assert_eq!(err.downcast_ref::<VdfFastForwardStopped>().unwrap().step, 7);
    }

    // Fail-stop: dead receiver or full-channel timeout must panic, never mislabel a block.
    #[tokio::test]
    #[should_panic(expected = "channel closed")]
    async fn send_panics_when_receiver_dropped() {
        let (sender, rx, _) = fast_forward_channel();
        drop(rx);
        let g = sender.current_generation();
        let _ = sender
            .send_batch(
                1,
                H256::zero(),
                &[H256::zero()],
                None,
                true,
                Duration::from_millis(50),
                g,
            )
            .await;
    }

    #[tokio::test]
    #[should_panic(expected = "remained full")]
    async fn send_panics_on_timeout_when_channel_full() {
        let (sender, _rx, _) = fast_forward_channel();
        let steps = vec![H256::zero(); VDF_FAST_FORWARD_CHANNEL_CAPACITY + 1];
        let g = sender.current_generation();
        let _ = sender
            .send_batch(
                1,
                H256::zero(),
                &steps,
                None,
                true,
                Duration::from_millis(50),
                g,
            )
            .await;
    }
}
