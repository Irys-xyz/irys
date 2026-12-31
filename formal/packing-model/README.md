# Packing assignment consistency

Run `formal/packing-model/verify.sh` with Lake 4.35.0. The target is
`formal/lean-spec/Packing.lean`.

| Model | Production code |
| --- | --- |
| `assign_module` | `crates/domain/src/models/storage_module.rs:991–1000,5001–5031` |
| `queue_pack_job`, `run_pack_job` | `crates/actors/src/packing_service/types.rs:24–57`, `crates/actors/src/packing_service/mod.rs:374–399` |
| `write_entropy_chunk` | `crates/domain/src/models/storage_module.rs:9045–9091` |
| `begin_read`, `copy_body`, `serve_chunk` | `crates/domain/src/models/storage_module.rs:3645–3674,10551–10587,10722–10730`, `crates/actors/src/partition_mining_service.rs:453–456,540–552,852–859` |

`write_matches` and `serve_matches` hold inductively for arbitrary schedules
of one offset, job and reader. Identity includes the partition hash, miner
and packing. A job may finish late. Enqueue checks the complete identity
under the assignment guard, while a reader revalidates its snapshot after
all body reads, including any reload. The model treats the validated read
as the point of service. A later reassignment can occur before delivery.

Assumptions include correctly packed input bytes, invalidation of old
bodies on an identity change, and fewer than 2^64 generation bumps during
one read. Width or slot changes can invalidate readers while preserving
identity. The model omits checks that only refuse a write, physical disk
operations and unrelated offsets.

`old_write_mismatch` accepts the old iteration count under a hash-only
check. `round_trip` shows how a value-only reader check would label bytes
from B as A after A → B → A. Both traces are rejected by the current rules.
