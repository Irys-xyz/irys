# Data-tree geometry and depth proofs

Target: `Geometry::chunk_count`, `chunk_len`, and `segment_len` in
`crates/data-tree/src/geometry.rs`. Spec §2 defines

```text
C                    = ceil(n / chunk_size)
chunk_len(n, c)      = min(chunk_size, n − c × chunk_size)    for c < C
segment_len(n, c, j) = 0                                      if seg_start ≥ n
                     = min(segment_size, n − seg_start)       otherwise
```

and says an unsigned `n − seg_start` wraps when the segment starts past the
data. The production code uses `checked_*` and `expect` for that. Its tests
sample the inputs and stop a full chunk walk at 64 chunks. Mainnet allows
`u32::MAX` (4,294,967,295) chunks.

The emission curve (`crates/reward-curve`) moves tokens, but it is `U256`
arithmetic inside `irys-types` (reth, alloy). Kani cannot load that crate.
This arithmetic is plain integers, and a wrong length is a wrong data
commitment.

## What Kani proves

The proofs call the production methods. For `Geometry::TESTING` and
`Geometry::MAINNET`, every `data_size` and every index either matches the
spec or returns `Err`. No panic. Segment lengths inside one chunk sum to
`chunk_len` (4 segments in testing, 64 on mainnet).

`depth` (spec §5) is the number of chunk-level siblings in a proof. For every
`u32` index and count it is `None` outside `c < C`, `log2(C)` when `C` is a
power of two, and otherwise the spec's split on the greatest power of two
strictly below `C`.

## Run

Install once (about 10 minutes):

```sh
cargo install --locked kani-verifier && cargo kani setup
```

Then, about 20 minutes when the build cache is warm (`gcc` must be on `PATH`
for CBMC's `goto-cc` preprocessor):

```sh
formal/data-tree-geometry/verify.sh
```

To run all suites, put `bitwuzla` and `lake` (Lean 4.35.0) on `PATH`
and run `formal/verify.sh`. Allow about 90 minutes with a warm cache.

The scripts do not install Kani. Run them from anywhere; each finds its own
directory. `formal/` is excluded from the Irys workspace, and this crate is
its own workspace, so do not run `cargo kani` from the repository root.

Checked: 9 harnesses, 0 failures, in 20 minutes 10 seconds (warm cache,
Kani 0.68.0 / CBMC 6.11.0, 2026-12-18). Eight cover `Geometry::TESTING` and
`Geometry::MAINNET`. The ninth is `depth`.
