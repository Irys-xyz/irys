# Entropy handoff during sync

Run `formal/disk-lane-model/verify.sh` with Lake 4.35.0. The target is
`formal/lean-spec/DiskLane.lean`.

- `occupy` models `crates/domain/src/models/disk_lane.rs:1609–1629,1683–1709`.
  It snapshots the disk label, takes the pending lock before releasing
  the interval guard, then selects an offset if either read found entropy.
- `sync` models `crates/domain/src/models/storage_module.rs:6048–6064,5866–5900`.
  Sync publishes the interval and later retires the matching pending value.
  Its earlier pending snapshot at lines 5962–6004 releases the guard before
  publication. No nested acquisition in reverse order is needed.

`deadlock_free` proves that if neither actor can step then both have
finished. `no_lost_entropy` proves that every reachable successful selection
queues the offset. These claims cover the handoff for one funded, available
offset with pending entropy, successful I/O and no competing invalidation.
They exclude scheduler fairness, unrelated locks and later pack retries.

`old_gap_loses_entropy` constructs the pre-#1932 trace. The reader sees the
old label, sync publishes and removes pending entropy, then the reader takes
the pending lock and selects nothing. The matching Rust regression is at
`crates/domain/src/models/disk_lane.rs:5730`.
