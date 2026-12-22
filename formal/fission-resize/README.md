# Fission resize proofs

Run `formal/fission-resize/verify.sh` with `cargo-kani` and `gcc` on
`PATH`. It checks two harnesses at a time. The two capacity minimality
proofs use Kani's bundled Kissat solver. The rest use Kani's default solver.
The full run at `formal/verify.sh` also needs Lake 4.35.0 and Bitwuzla for the
ingress slot proof.

All ten harnesses passed in 3 minutes 19 seconds with a warm cache on
2026-12-18 using Kani 0.68.0 and CBMC 6.11.0.

The harnesses call `crates/fission-math/src/lib.rs` directly. The
`irys-types` adapter in `partition_resize.rs` supplies consensus settings,
timestamps in seconds and little-endian U256 limbs. The actor adapters
supply path lengths, ledger presence and anchor depths. The solver checks
the arithmetic after those conversions.

## Configuration and activation

- `validation_guarantees_positive_reserve_and_safe_divisors` varies the
  partition size, both recall sizes, ingress rate, epoch length, block
  time and chunk size over 0–255. Other legacy limits and packing counts
  span their Rust types. With no fixed difficulty, successful validation
  implies positive divisors, a positive reserve and a positive recall
  reduction factor.
- `fixed_difficulty_rejects_near_maximum` varies all 256 bits of a fixed
  difficulty with the remaining settings held valid. Values within
  `2 * factor` of the maximum must be rejected so cumulative difficulty
  cannot saturate in one increment.
- `activation_requires_epoch_and_timestamp` uses epoch lengths 1–255,
  heights 0–65,535 and arbitrary u64 timestamps, including genesis.
- `scaled_difficulty_preserves_inclusive_winners` uses the 400-to-80
  recall reduction and every input with the upper 192 difficulty bits
  set. This checks one to 2^64 winners and the carry into a second limb.
  Rust tests also cover saturation. This proof does not cover the entire
  difficulty space.

## Capacity

- `mainnet_reserve_rounds_up_for_every_positive_rate` varies the full
  positive u64 ingress rate at 7,200 blocks, 12 seconds per block and
  262,144 bytes per chunk. One fewer chunk must be insufficient.
- `additional_slots_cover_reservations_minimally` checks 0–255 reserved
  chunks, allocated slots and ingress bytes in a one-second epoch with
  partition and chunk sizes 1–255. If extra slots are needed, removing
  one leaves too little space.
- `preserved_floor_covers_old_inventory_minimally` checks 0–255 IDs and
  every pair of partition sizes with 1 ≤ new ≤ old ≤ 255. The new
  capacity covers the old capacity with less than a partition to spare.

## Anchors and proof of access

- `anchor_floor_matches_inclusive_expiry` compares next-block eligibility
  with the minimum anchor height across all u64 inputs, including saturated
  heights.
- `anchor_survives_migration_and_next_block` checks any tip at least the
  migration depth, with u32 migration and u16 expiry. Expiry greater than
  migration plus one keeps the migrated anchor eligible for the next block.
  The configured bound above twice the migration depth also puts that
  anchor at or above the signing floor.
- `canonical_paths_require_ledger_and_nonempty_pair` checks all optional
  path lengths and both ledger states. Both paths may be absent. Otherwise
  a ledger is required, `tx_path` may be empty (1-tx tree), and `data_path`
  must be nonempty. Missing ledger errors take precedence over malformed
  paths.
