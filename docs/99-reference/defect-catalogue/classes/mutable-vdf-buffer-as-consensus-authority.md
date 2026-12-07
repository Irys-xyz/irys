+++
id = "mutable-vdf-buffer-as-consensus-authority"
severity = "fork"
enforcement = "scan"
scope = "consensus validation and block production that read VDF steps"
flag = "reading `VdfState` or `vdf_steps_guard` instead of block ancestry, or trusting buffered steps without checking predecessor, reset boundary, and verified provenance"
paths = [
    "crates/actors/src/block_producer.rs",
    "crates/actors/src/block_producer/**",
    "crates/actors/src/block_validation.rs",
    "crates/vdf/src/state.rs",
]
patterns = ['\.get_steps\(']
+++

## Pattern

Consensus validation or block production reads VDF steps from the node-local mutable ring buffer
(`VdfState` / `vdf_steps_guard`) and treats those steps as authoritative for a candidate block
without binding them to that block's own VDF chain, reset seeds, and verified provenance.

```rust
// Bad: matches buffered step values without verifying prev_output,
// reset boundaries, or that the buffer entries were locally verified.
if let Ok(buffered) = vdf_state.get_steps(ii(start, end)) {
    if buffered.0 == block_steps {
        return Ok(());
    }
}
```

## Why it is a defect

The local VDF buffer is a mutable view of one branch on this node. It can hold steps from a
competing fork, steps imported without local verification during trusted sync or restart, or steps
folded with a different reset seed after a reorg. Trusting buffered steps by step number alone lets
a forged fork block pass VDF or PoA recall-range checks on one node while failing on another node,
or lets a producer assemble a block whose steps disagree with its selected parent. That causes a
consensus split or invalid block production.

## Correct form

- For PoA recall-range validation and producer partition-geometry checks, reconstruct the VDF step
  window from the block's own header ancestry in `BlockTree` and MDBX (for example via
  `build_fork_local_step_window_arc` with `RecallWindowCache`), never from the mutable local buffer.
- For VDF step-batch fast-path validation, accept buffered steps only through a single atomic check
  (`VdfStateReadonly::matches_verified_batch`) that requires `prev_step > unverified_until_step`,
  no reset boundary inside the batch, matching predecessor `buffer[prev_step] == previous_seed`,
  and exact step match; otherwise recompute from the block header's `prev_output` and `seed`.
- For block production post-parent capture, verify both endpoint hashes under one read lock and
  verify each reset boundary inside the captured span against the selected parent's reset seed.

## Detection

`cargo xtask defects scan`: the pattern matches `.get_steps(` in consensus validation, block
production, and `crates/vdf/src/state.rs`. Each hit is a lead: check whether the caller uses the
buffer for a consensus decision and whether it binds the read to the candidate block's own chain
and reset seeds. The scan misses direct `state.seeds` indexing or reads in helper crates outside
`paths`. Manual check: trace every consensus input that depends on VDF steps back to either block
ancestry or verified recomputation.
