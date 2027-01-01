# VDF Reset-Seed Fork Handling

## Status

Accepted. Replaces the reset-seed confirmation gate (`vdf-reset-seed-confirmation-gate.md`).

## Context

At each reset boundary `B` (a positive multiple of `reset_frequency`), `run_vdf` folds a reset seed derived from the canonical chain into the running VDF hash before computing step `B + 1`. Because the canonical chain can change after `run_vdf` has crossed `B` (a shallow or deep reorg replacing the rotation block, a late block arriving after free-run guessed past the tip, or a boundary-ending tip whose child reaches the next boundary), the previously folded seed can become stale.

The earlier `#1447` confirmation gate parked free-running VDF at `B` until the block `block_migration_depth` deep had reached `B - reset_frequency`. That tied VDF liveness to block arrival: if block production slowed enough that the confirmation lag exceeded `reset_frequency` steps (more than `reset_frequency / block_migration_depth` VDF steps per block on average, e.g., after a large hashrate drop on mainnet), free-run parked, miners received no new steps, no new blocks could confirm, and the chain halted permanently.

## Decision

1. **Never gate free-run on block confirmation.** `run_vdf` always crosses reset boundaries without parking, folding `tip_child_reset_seed` at/above the canonical tip (mirroring `VDFLimiterInfo::calculate_seeds`).
2. **Validation never relies on buffer correctness across forks or reset boundaries (#1807 / #1808).**
   - `vdf_step_batch_is_valid` only takes the buffer fast path when `batch_start_step_number >= 2`, `!contains_reset`, `batch_start_step_number > unverified_until_step`, `buffer[start - 1] == previous_seed`, and `buffer[start..=end] == batch_steps`. Otherwise it recomputes from the block's own `prev_output` and `seed`.
   - `recall_recall_range_is_valid` (and cached `recall_recall_range_is_valid_with_cache` used by `BlockValidationTask`) validates strictly against the candidate's own block ancestry (offloaded to `spawn_blocking` using a single MDBX read transaction and, on the cached path, a bounded cryptographic hash-keyed `RecallWindowCache`).
   - `store_step_chained` enforces `expected_prev` atomically under the write lock (`VdfStep.prev_step: H256`), preventing competing branches from splicing onto the buffer tail. Competing-branch blocks skip fast-forward and `WaitFinalCatchUp` without stalling child Stage A or wedging re-anchor (`c_step > live_step` heals monotonically).
3. **Unified self-healing in `run_vdf` + `block_tree_service`.**
   - **Canonical tip divergence check**: when `c_step <= live_step`, `run_vdf` checks `buffer[c_step] == canonical_tip.output` (treating an out-of-window `Err(_)` as unverified unless `last_verified_canonical_anchor` matches); when `c_step > live_step`, it checks `matches_local_overlap` (and unbridgeable gaps) so even non-mining nodes mark the buffer suspect and advance monotonically to `c_step` via `heal_tail`.
   - **Shallow and deep reorg re-anchor**: `block_tree_service::maybe_reanchor_vdf_after_reorg` publishes a `ReanchorRequest` for any reorg (shallow or deep) that crosses a divergent reset boundary (including a boundary-ending LCA whose sibling spans `B + reset_frequency`). `run_vdf` marks `recompute_in_progress` before releasing the watch borrow, and `heal_tail` recomputes any free-run tail across arbitrarily many boundaries using `tip_child_reset_seed`, drains and discards pre-heal `fast_forward_receiver` entries between recomputed steps, and commits to `VdfState::reanchor_seeds_to` (raising `unverified_until_step` for reloaded canonical headers and capping the installed seed window at `2 * capacity`, with `BlockProducer::capture_post_parent_steps` reconstructing evicted post-parent prefixes on demand).
   - **In-place free-run fold repair**: `run_vdf` tracks its own free-run boundary folds at `b >= c_step` locally (plus boundary reset seeds stamped on fast-forward steps). When `buffer[c_step]` matches canonical but a fold disagrees with `tip_child_reset_seed` for the prospective next step `live_step + 1`, `run_vdf` either re-folds `hash` in place in O(1) (when `b == live_step`) or calls `heal_tail` to recompute only `(b + 1)..=live_step`.
   - **Watchdog safety**: `VdfScheduler::abort_stalled_current` (for `VdfTaskStage::FastForwardBatch`) and the signal-aware `wait_for_step_inner` variants (`wait_for_step_or_suspect` / `wait_for_step_or_reanchor_on_branch`) treat active `is_recompute_in_progress()` (not bare `is_buffer_suspect()`) as active heal progress so a leftover suspect flag cannot suppress stall detection indefinitely.

## Consequences

- VDF progress never depends on block arrival; the slow-chain confirmation-gate deadlock cannot occur.
- No per-boundary seed map is required in `VdfState`, `VdfBootstrap`, `DbVdfSeedSource`, `BlockProvider`, or `ReanchorRequest`.
- A stale free-run reset seed costs at most recomputing the affected tail at ~1 step/sec while keeping validation sound and unblocked.
