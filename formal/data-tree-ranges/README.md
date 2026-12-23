# Data-tree segment-range and ingress-builder proofs

Target: `crates/data-tree/src/range.rs` (`validate_segment_range`,
`segment_range_byte_len`, `SegmentRange::{first_chunk, last_chunk, in_chunk}`,
`boundary_hash_count`, `range_proof_hash_count`) and
`crates/data-tree/src/ingress.rs` (`IngressTreeBuilder` range and length
checks).

## What Kani proves

The harnesses call the production functions directly. SHA-256 hashing is kept
unreachable.

- `validate_segment_range` (`TESTING`, `MAINNET`): accepts iff
  `1 <= data_size <= max_data_size`, `segment_count >= 1`, and
  `first + count <= ceil(data_size / segment_size)`, with
  `first_chunk <= last_chunk < chunk_count`.
- `segment_range_byte_len` (`TESTING`, `MAINNET`): matches exact `u128`
  `min(data_size, end * segment_size) - first * segment_size` with no panic.
- `SegmentRange::in_chunk` (`TESTING`, `MAINNET`, up to 4 chunks): returns
  non-empty contiguous subintervals whose lengths sum to `range.end - range.first`.
- `boundary_hash_count`: for every `u32` `start < end <= width`, returns at
  most `64` with no panic, returns `0` for the full tree, and for every
  single-leaf range `start..start + 1` matches spec §5 `depth` (the same
  closed-form left/right split as `data-tree-geometry`, not a second call to
  `depth()`).
- `range_proof_hash_count` (`TESTING`, `MAINNET`, `chunk_count <= 128`, up to 4
  chunks): never overflows and equals
  `1 + sum(in-chunk boundary) + chunk-tree boundary`.
- `IngressTreeBuilder` (`TESTING`, `MAINNET`): `new` accepts iff
  `chunk_start < chunk_end <= chunk_count`; `push_signer_chunk_root` with any
  wrong length fails with `InvalidChunkLength`; `finish` before pushing fails
  with `WrongChunkCount { actual: 0 }`.

## Run

Requires Kani (`cargo-kani`) and `gcc` on `PATH` (for CBMC's `goto-cc`):

```sh
formal/data-tree-ranges/verify.sh
```

To run all suites, put `bitwuzla` and `lake` (Lean 4.35.0) on `PATH`
and run `formal/verify.sh`.

Checked historically: 12 harnesses, 0 failures, in 34 minutes 19 seconds
(Kani 0.68.0 / CBMC 6.11.0, 2026-12-18). Composing `boundary_hash_count` with
`depth()` (`path_steps().count()`) did not finish after rebase; the singleton
harness now uses that geometry spec instead (13 minutes 9 seconds on
2026-12-23).
