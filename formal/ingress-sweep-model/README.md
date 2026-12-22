# Ingress anchor freshness and the sweep

Run `formal/ingress-sweep-model/verify.sh` with Lake 4.35.0. The target
is `formal/lean-spec/IngressSweep.lean`. The state describes one transaction,
one held range and one overlapping proof from the local signer. Heights are
natural numbers. Saturation at the u64 limit is covered separately by the
Rust harnesses in `formal/fission-resize`.

| Model | Production code |
| --- | --- |
| Tip, migrated prefix, reorg and promotion | `crates/actors/src/ingress_proof_sweep_service.rs:443–506,1123–1165` |
| Inclusive floors and configured window | `crates/fission-math/src/lib.rs:5–17`, `crates/types/src/config/mod.rs:326–340` |
| Sweep admission, build, fold and store | `crates/actors/src/ingress_proof_sweep_service.rs:554–600,745–790,1495–1504,1568–1586,1634–1707` |
| Pre-store membership, overlap and replacement margin | `crates/database/src/database.rs:2350–2450` |
| Post-store check and broadcast | `crates/actors/src/chunk_ingress_service/ingress_proofs.rs:1093–1107,1232–1246,1531–1560` |
| Pruned cache membership | `crates/actors/src/cache_service.rs:419–422,2096–2160,2322–2375` and the pruning workload in `crates/actors/src/cache_service/prune_timing.rs:433` |

## What the model checks

1. At normal lag, expiry greater than migration depth plus one suffices
   for next-block inclusion. Signing also requires the stricter migration
   floor. A positive depth makes every successful signature includable at
   the sampled tip. The node requires expiry greater than twice the depth.
2. After a tip jump beyond the signing floor, the post-store check withholds
   gossip and leaves the current row untouched, including any concurrent
   replacement or prune. The writer rejects a missing cache membership and
   preserves a live wider proof. Expired proofs can be replaced.
3. At fixed heights and normal lag, a due same-range refresh succeeds under
   the configured window. Further ticks cannot start another identical build.
   This assumes an available signer, stable canonical membership and a
   successful write. The model uses common-start ranges and excludes
   unrelated proof-count limits and database failures.
4. At the next visit to an unpromoted, cached, held range, an anchor below
   the next-block floor is eligible even inside the refresh margin. Eligibility
   is independent of transaction migration. Actual timing depends on the
   cursor, available work budget, data availability and index lag.

`old_margin_loop` reproduces a repeated request for a signature the store
rejects at tip 10, migrated height 7 and old anchor 6. `old_floor_gap`
exhibits a proof still valid at the tip but expired for the next block.
