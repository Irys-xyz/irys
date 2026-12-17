# Fission: partition resize

The resize is the Fission hardfork (`fission` in the consensus configuration), optional and scheduled independently of Delta. Mainnet activation remains **unscheduled**. Keep the original top-level partition and recall parameters: they are needed for genesis, historical validation, and the physical layout of existing storage modules.

For the eventual coordinated network schedule, add this table to the consensus configuration with the agreed activation timestamp:

```toml
[hardforks.fission]
activation_timestamp = "<RFC 3339, e.g. 2027-01-01T00:00:00+00:00>"  # rollout value, not yet agreed
partition_chunks = 14500000
recall_chunks = 80
target_ingress_bytes_per_second = 20000000
minimum_partition_ids = 0
entropy_packing_iterations = 66000000
```

The table path above is relative to the consensus configuration. `minimum_partition_ids = 0` means no additional configured floor; the protocol still preserves the entire pre-activation ID pool's nominal byte capacity automatically. Omitting `fission` leaves the fork disabled; Delta's slot seeding is unaffected either way. Do not choose a new timestamp independently of the network. Fission requires Echo to be configured and to activate before Fission; Echo's height must be reached before Fission's timestamp. Fission `entropy_packing_iterations` must be at least the pre-Fission count, the top-level `entropy_packing_iterations`.

One optional key replaces a value that activation otherwise computes. Leave it out to use the computed value. It applies only when genesis is E. A node refuses to start when it is set and E is a later block.

| Key | Fixed value | Derived value when unset |
|---|---|---|
| `activation_difficulty` | Genesis difficulty (decimal string). | The initial difficulty computed for the new recall range. |

`minimum_partition_ids` stays a floor, and the byte-preserving floor is always derived. Fork choice keeps crediting each block after E with `old recall / new recall`; that ratio has no fixed value.

## Activation

Like Cascade, E is the first epoch block whose timestamp meets or exceeds Fission's `activation_timestamp`; genesis is E when its timestamp meets it. Crossing the timestamp within an epoch does not change that epoch's geometry. All data ledgers must have zero reserved chunks at E. While Fission is scheduled but not yet active on a branch, every block must carry empty data ledgers: validators reject blocks whose ledgers hold chunks, and the producer leaves data transactions and promotions out of its blocks, so E can always be built. Transactions anchored within `tx_anchor_expiry_depth` blocks of E are included from E + 1; older ones expire and must be re-posted. A node refuses to start when Fission is scheduled and its chain already holds ledger data, since activation could never succeed there.

When E is after genesis, E's proof uses the old 75,534,400-chunk partitions and 400-chunk recall ranges. Its difficulty applies the normal old-regime adjustment if due, then a fivefold increase in winning hashes, capped at the full hash space. E resets the difficulty timestamp and starts a new adjustment window; a partial old window is not treated as a full new window. For a genesis E, see [Activation at genesis](#activation-at-genesis).

For either kind of E, adjustments occur at E + interval, E + 2 × interval, and so on. Cumulative difficulty is credited per partition-step: E's descendants, and E itself when it is mined, add `old recall / new recall` times the hash-count increment, so a branch that keeps mining under the old recall range gains no fork-choice advantage over the activated branch at equal capacity. E's children use 14,500,000-chunk partitions and 80-chunk recall ranges, with a new sampling pass starting at E's VDF step plus one. Epoch length, chunk size, retention settings, and entropy inputs stay unchanged. Partitions assigned before activation keep their packing iterations; assignments that activation and later epochs create use `entropy_packing_iterations` from the Fission table.

### Activation at genesis

A new chain starts as if Fission was always active when its genesis timestamp meets `activation_timestamp`. Genesis is not mined, so no block uses the old geometry. The genesis difficulty is `activation_difficulty` when set. Otherwise, the builder computes it for the new recall range. It does not scale this difficulty again.

The genesis builders and node startup check the difficulty. A fixed difficulty must not equal the legacy difficulty for the same config. Without a fixed value, the check compares difficulties only: a fractional `initial_packed_partitions` that rounds to the same hash rate under both recall ranges passes it. The startup checks recompute the genesis difficulty from the config. Therefore, do not change `initial_packed_partitions`, `num_chunks_in_recall_range`, or the `[hardforks.fission]` values after genesis.

Genesis activates Fission before it creates the partition pool. There is no pre-activation pool, so activation preserves no IDs. Each ledger gets its slots from the target-ingress rule. The pool holds the data partitions those slots need plus the resized capacity reserve, and at least `minimum_partition_ids` and `epoch.num_capacity_partitions` when set. Every genesis assignment uses `entropy_packing_iterations` from the Fission table. The pool is not sized from the pledge count: when it holds fewer free IDs than the genesis pledges, the assignment selects which pledges are served, and the others get no partition at genesis.

The slots are backfilled in ledger order, with Publish first. Backfill uses the partitions assigned to genesis pledges. It runs before `allocate_resize_capacity`, so partitions added by that capacity step do not fill genesis slots. If the slots need more partitions than the pledged set contains, later ledgers have no partition at genesis.

A drive packed before startup keeps its prefix only when its recorded genesis hash matches the new genesis and its recorded packing count matches its new assignment. A drive packed at another count is reset and packed again at the Fission count. Startup refuses a drive recorded for another genesis, even when its partition hash matches. There is no carry-over procedure for such drives. At startup, each drive without a resize journal gets one and is truncated to the new size.

Each active ledger receives enough cumulative slots for its reservations plus one epoch of target ingress. Expired slot indexes remain part of cumulative addressing. Reservations can exceed the target. Eligible pledged replicas are assigned through the existing rules. The ingress target is not a throughput limit.

#### Choosing the ingress target for a genesis activation

At genesis E, each data ledger gets this number of slots:

`ceil(target × num_blocks_in_epoch × block_time / chunk_size / partition_chunks)`

Genesis partitions fill the slots in ledger order, with Publish first. If the slot count needs more partitions than genesis provides, later ledgers get none.

To give each ledger one slot, choose a target that meets this rule:

`target × num_blocks_in_epoch × block_time ≤ partition_chunks × chunk_size`

`Fission::proposed` meets this rule with `ConsensusConfig::mainnet()`. Its target is 20,000,000 bytes/s. One 7,200-block epoch at 12 seconds per block is 1,728,000,000,000 bytes. This is 6,591,797 chunks after division by the 262,144-byte chunk size and rounding up. One resized partition has 14,500,000 chunks, so each ledger gets one slot.

The activation snapshot records its original ID inventory and sampling origin. Replay reconstructs them; later epochs do not expand the same inventory again. Forks carry their own activation snapshots, so mining and validation follow the selected branch's geometry.

## Storage and restart

Deploy the fork-aware binary and agreed consensus schedule before E. Keep existing module directories and `packing_params.toml` files. Existing partition IDs, miner addresses, pledge bindings, and prefix packing remain usable. Normal assignment and expiry rules continue to apply.

Logical bounds change when the canonical branch activates. Physical tails remain until E reaches the existing finalized frontier, computed from the confirmed block index and the block-tree/migration depths. The storage service captures the finalized activation and runs disk work on a blocking worker, outside the storage-module registry lock. The versioned `partition_resize.json` records the chain, activation height/hash, and old/new chunk counts. The worker serializes against chunk flushes, drops pending suffix writes, clips persisted intervals, and truncates the suffix of each submodule file. Prefix bytes and packing status are retained. Packing workers stop scheduling suffix work; late writes cannot recreate the tail.

If interrupted, reopening the module validates the journal against the configured chain and sizes and completes the shrink before accepting writes. Keep the journal with the module. Do not reset or delete interval files to migrate. Before finality a reorg can restore the old logical bounds; after finality the removed tail cannot be restored by rolling back the binary or schedule. Historical entropy PoA validation still regenerates old high-offset chunks independently of partition files; stored block PoA chunks are retained.

## Additional partitions

The ID pool preserves nominal capacity, not already-packed capacity. For example, 1,000 old IDs become at least 5,210 total IDs. Original IDs stay in place; the additional IDs are appended through the existing deterministic sequence.

After disk space is released, append fresh directory paths (absolute, or relative to `base_directory`) to `.irys_submodules.toml` and restart through the existing storage provisioning workflow. Preserve existing path ordering and directories. Obtain the required additional pledges through the usual process; the resize does not create free pledges. Newly assigned IDs receive fresh packing. Six fully packed new partitions occupy 22.806528 decimal TB before filesystem and database overhead.

## Capacity reporting

`GET /v1/storage/capacity` reports the active `geometry` (partition chunks, recall chunks, sampling origin), chunk bytes, target ingress, derived epoch reserve, and total partition-ID supply. Network allocation is captured with the canonical tip and epoch snapshot.

Per-slot totals use `GET /v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/counts`. Detailed local runs use `GET /v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/intervals/{chunkType}`, where `chunkType` is `DATA` or `ENTROPY`; partition-hash lookups use the corresponding `/v1/storage/partitions/{partitionHash}/intervals/{chunkType}` path. Interval answers are cursor pages, so operational tools must follow `nextCursor` until it is absent. `scannedEnd` is the last offset the page is complete through: a page can be short or empty and still have more after it. A chunk in the pending-write buffer shows after its flush. The earlier singular storage interval paths are not served by this release.

Each ledger reports reservations, cumulative allocated slots and headroom, required/assigned replicas for nonexpired slots, and fully assigned slots. The nested `local` counts and top-level `local` total describe only this node: packed chunks include observed entropy and data, while packed writable chunks count entropy on ledger-assigned modules accepting data writes. Packed capacity-pool entropy is not reported as writable ledger capacity. Local counters are observational, include pending writes, and may advance during a request; they are not a network-wide durability or throughput guarantee. Assignments that disagree with the captured epoch are excluded. Targets and epoch reserves are `null` before activation.

## Scope

Transactions spanning partition/slot boundaries are not supported by this change. Partial ingress proofs, multi-slot proof aggregation, and related reward changes remain future work. Resize tests use synthetic reservation counters or transactions contained within individual Submit and Publish slots. SSD and scattered sampling support are outside this fork.
