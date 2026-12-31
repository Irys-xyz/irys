# Partial ingress-proof coverage and rewards

Run `formal/ingress-coverage/verify.sh` from the repository root. Put
`cargo-kani`, `gcc` and `bitwuzla` on `PATH`. The script uses two Kani workers.
All ten harnesses passed in 7 minutes 2 seconds with a warm cache on
2026-12-18 using Kani 0.68.0, CBMC 6.11.0 and Bitwuzla 0.10.0.

Only the mainnet slot harness requests Bitwuzla for 64-bit division.
The other harnesses use Kani's default solver. The script sets CBMC's
object ID width to 11 bits and gives the eight-byte reward comparison
its own unwind bound. Unwinding assertions remain enabled.

## Proof scope

The harnesses call `crates/ingress-coverage` directly. They use byte tags
for transaction IDs, roots, signers and ordering keys. The actor supplies
`H256`, `IrysAddress` and SHA-256 keys in production. The proofs cover the
comparisons on tags and exclude hashing and signature recovery.

### Slot placement and depth

- `touched_slot_ranges_edge` checks zero partition size, zero chunks and
  unit partitions with 0–3 chunks at any u64 offset. Slot index overflow
  must discard the entire placement.
- `touched_slot_ranges_mainnet` checks 14,500,000 chunks per partition,
  every u64 offset and 0–43,500,000 chunks. The ranges cover the transaction
  contiguously, have positive lengths bounded by the partition size and
  advance one slot at a time from the correct first slot.
- `required_coverage_clamps_bounds` checks three counts against arbitrary
  total and configured requirements.

### Grouping and credit

- `split_into_groups_partitions_input` checks successful grouping of three
  proofs and two transactions under testing geometry with limits 0–4.
  Groups exhaust the input, respect the limit, match the transaction and
  commitment, and contain only valid chunk ranges.
- `check_group_order_strict_and_disjoint` checks both acceptance and
  rejection of three nonempty ranges with signer limits 0–3 against strict
  ordering, per-signer counts and pairwise non-overlap for each signer.
- `coverage_segments_partitions_range` checks one proof and one slot with
  arbitrary u32 endpoints. The segments cover exactly the transaction and
  no endpoint falls inside a segment.
- `credit_tx_conservation_two_proofs` checks two valid ranges, 1–64 bytes,
  32-byte chunks, depth one and no slots. On success, credits sum to the
  transaction size, stay within each proof's span, and idle-proof rejection
  agrees with the presence of a zero credit.
- `credit_tx_assignee_priority` checks two full proofs from distinct signers,
  one slot, one requested assignee, depth one or two, and 1–256 bytes in
  mainnet geometry. A matching signer receives the whole span regardless
  of credit order. An absent assignee must cause rejection.

For validated geometry, `Geometry::new` in `crates/data-tree/src/geometry.rs`
checks that `u32::MAX * chunk_size` fits in u64. This bounds both u32 segment
endpoints. The actor property test `credit_tx_conserves_bytes` compares larger
multi-slot cases against a per-chunk calculation.

### Rewards

Both proofs instantiate the production generic split with `Uint<64, 1>`.
The workspace and proof lockfiles select the same `ruint` version.

- `coverage_rewards_conservation_u64` checks three arbitrary u64 credits,
  depth 0–3 and arbitrary u64 data size and pool. Successful splits conserve
  the pool and assign zero to proofs without credit.
- `coverage_rewards_first_credited_remainder` checks all three-credit lists
  with entries 0–3 and a positive sum, depth one and pools 0–255. Every
  split must succeed and match integer shares plus a remainder below three
  paid solely to the first credited proof.

The production 256-bit split has separate Rust tests for limb order, rounding
and multiplication overflow. These bounded proofs do not establish general
256-bit conservation.
