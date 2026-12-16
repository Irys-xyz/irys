# ADR 0002: Each partition assignment keeps the packing it was created with

**Status:** Accepted

## Context

Fission raises the entropy packing difficulty for partitions assigned from activation on. Partitions that are already packed must stay valid at the old difficulty. The network therefore holds more than one packing at the same time. Packing is the format and the difficulty. It is a property of each partition assignment, not one network constant.

The format is recorded now, with one value. A later fork can add a packing algorithm without a second change to the assignment, the packed-chunk wire format, or `irys_packing::compute_entropy`.

The epoch snapshot is not a block field. Every node builds it by replay from genesis (`EpochSnapshot::replay_epoch_data`). The stamp must be a pure function of that replay. Fission activation is branch-local: it is the first epoch block whose timestamp meets the activation timestamp, and genesis when genesis meets it. `EpochSnapshot::activate_partition_resize` records it and runs before partition assignment, including the genesis assignments, so a chain whose genesis activates Fission has no legacy-packed partition.

The spec is `docs/superpowers/specs/2026-11-30-partition-packing-config-design.md`.

These options were considered:

1. Stamp the packing into `PartitionAssignment` when the assignment is created. The active packing comes from the branch's Fission state. Mining, validation, packing, and chunk exchange read the assignment they already look up.
2. Rejected: choose the active packing from the block timestamp. Fission activates at a branch-specific epoch block. A timestamp rule disagrees with the geometry switch at that block and across reorgs.
3. Rejected: keep a separate `partition_hash` to packing map in the snapshot. The map copies the assignment and can drift from it.
4. Rejected: put the packing in the block header, or let the miner choose it. The stamp is derived by replay, and the miner does not select it.

## Decision

We take (1).

`PartitionPacking` (`crates/types/src/partition_packing.rs`) is the packing. The enum variant is the format. The variant's field is the difficulty in that format's unit. The only variant is `Sha256Matrix { iterations: u32 }`.

`PartitionAssignment.packing` (`crates/types/src/partition.rs`) stores it. `EpochSnapshot::assign_partition_hashes_to_pledges` (`crates/domain/src/snapshots/epoch_snapshot/epoch_snapshot.rs`) is the production site that creates an assignment. It stamps `EpochSnapshot::active_partition_packing()` once. `assign_partition_to_slot` and `return_expired_partition_to_capacity` keep that stamp and change only the ledger and the slot. An unpledge drops the assignment. The next assignment of that hash takes the packing that is active then.

Before Fission, `active_partition_packing` returns `PartitionPacking::legacy`: `Sha256Matrix` with `ConsensusConfig.entropy_packing_iterations`. After Fission it returns `Sha256Matrix` with `Fission.entropy_packing_iterations` (`crates/types/src/partition_resize.rs`). `Fission::validate` rejects 0 and rejects a count below the legacy count. `Fission::proposed` sets 66_000_000. Existing assignments keep their stamp. Fission does not repack them.

`poa_is_valid` (`crates/actors/src/block_validation.rs`) computes entropy with the assignment's packing on the data arm and on the capacity arm. It does not read the active count. Before Echo, a capacity proof with no assignment uses `PartitionPacking::legacy`. After Echo the proof must name an assigned partition: a missing assignment returns `PartitionAssignmentMissing`. Mining recall (`PartitionMiningService::data_path_binds_chunk` in `crates/actors/src/partition_mining_service.rs`) uses the storage module's assignment packing. `PackingRequest` (`crates/actors/src/packing_service/types.rs`) captures that assignment when the request is built.

`PartitionAssignment::entropy_identity` is the partition hash, the miner address, and the packing. `irys_packing::compute_entropy` also takes the chunk offset and the chain id. The ledger and the slot are not part of the identity. A move between capacity and a ledger keeps the packed bytes. A new hash, miner, or packing is a different identity, and the drive wipes those bytes (`DriveAction::Reset`).

A packed chunk carries the format tag and the difficulty as the flat JSON fields `packingFormat` and `packingIterations` (`PackedChunk` in `crates/types/src/chunk.rs`). A missing `packingFormat` reads as `sha256Matrix`. A missing or zero `packingIterations` is rejected. `check_peer_chunk_packing` (`crates/domain/src/models/peer_chunk_packing.rs`) accepts the body only when the snapshot assigns that partition hash to that miner with that packing. Data sync (`unpack_off_loop` in `crates/actors/src/data_sync_service.rs`) and ingress validation (`data_txs_are_valid` in `crates/actors/src/block_validation.rs`) run this check and then unpack. The check bounds the unpack cost to a packing the chain assigned. While the node is still syncing, a mismatch is retried (`DeliveryError::UnconfirmedPacking`) because the canonical snapshot can lag. Ingress validation uses the parent epoch snapshot. `irys_packing::unpack` reads the packing on the chunk, so a holder with no snapshot can unpack. The receiver still checks the data path.

`RemotePackingRequest` (`crates/types/src/remote_packing.rs`) keeps `entropy_packing_iterations` and adds `packing_format`. The tag is omitted when it is `sha256Matrix`, so an old worker that rejects unknown fields still accepts the request.

A storage module records the packing it was packed with. `packing_params.toml` stores `entropy_packing_iterations`. RocksDB stores `PackingRecord` (`crates/database/src/submodule/packing.rs`): version, packing address, iterations, chunk size, and chain id. Neither record stores a format tag. `StorageModule::open` (`crates/domain/src/models/storage_module.rs`) reads every submodule `packing_params.toml` before it creates a directory, resizes a chunk file, or opens an index. `StorageModule::refuse_disagreeing_files` refuses files that do not record the same partition, ledger, slot, and iterations. `validate_existing_packing_params` and `PackingParams::records` refuse a file that does not match the assignment. Both refusals happen before any submodule change. A missing iteration count is the legacy count for that comparison (`PackingParams::backfill_recorded_packing` fills `consensus.entropy_packing_iterations`). A missing count does not match an assignment, so the module stays parked and open does not write the fill onto that assignment. Open with no assignment writes the legacy count back. Open does not change an existing file to match a different assignment. The storage-module service writes the ledger, the slot, and the assignment's iteration count when it installs an assignment.

## Consequences

- Do not change `consensus.entropy_packing_iterations` on a live chain. Replay, historical capacity proofs, and the missing-count fill all read it.
- A later difficulty for the same format is a fork field that stores its own count, as `Fission.entropy_packing_iterations` does. `active_partition_packing` stamps that count as `Sha256Matrix`. A new format is a new `PartitionPacking` variant with its own difficulty unit. The stamp function cannot name that variant from a bare count, so the fork field must carry a full `PartitionPacking`, and `compute_entropy` needs a new match arm.
- `packing_params.toml` and `PackingRecord` do not store a format tag. `PackingParams::recorded_packing` always rebuilds `Sha256Matrix`. A second format cannot be recorded on disk until those bytes gain a tag.
- Assignments created before Fission keep mining and validating at the legacy cost. There is no forced repack. A partition that is unpledged and assigned again takes the packing active at the new assignment, and the drive wipes the old bytes.
- Open refuses a drive whose submodule files disagree, or whose recorded partition, ledger, slot, or iterations disagree with the assignment. Restore files that agree, or clear the whole module and repack it.
