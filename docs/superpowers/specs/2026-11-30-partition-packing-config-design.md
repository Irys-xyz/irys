# Per-partition packing configuration

Status: implemented. Decisions are recorded in `docs/adr/0002-per-partition-packing.md`.

## Intent

The Fission hardfork will set a much higher entropy packing difficulty on mainnet. Partitions that
are already packed must stay valid at the old difficulty, so the network must hold more than one
packing difficulty at the same time. The packing configuration (format and difficulty) therefore
becomes a property of each partition assignment, not one network constant.

The format is tracked now, with one value, so that a later fork can add a new packing algorithm
(for example parallel-lane entropy, see the custody research notes) without a second change to the
same data structures and wire formats.

A packed chunk carries its own packing configuration, so that a holder of the chunk alone can
unpack it.

## Goals

- Each `PartitionAssignment` records its packing configuration: format and iteration count.
- The configuration is set when the assignment is created. It is the configuration active at that
  epoch on that branch. Miners do not choose it.
- Mining, packing, PoA validation, data sync, chunk serving and chunk migration use the
  assignment's configuration, not `consensus.entropy_packing_iterations`.
- `PackedChunk` carries format and iterations. Receivers that know the partition check both against
  the epoch state before they unpack.
- Fission sets the post-activation iteration count.

## Non-goals

- A second packing format. Only the existing algorithm exists.
- Miner-selected configuration, or any commitment-transaction change.
- Any block header field.

## Anti-goals

- Two nodes derive a different configuration for the same assignment (consensus fork).
- A receiver does unbounded work because a peer claims a large iteration count.
- An assignment's configuration changes while the same miner holds the partition (its packed data
  would become invalid with no repack).

## Constraints

- The epoch snapshot is not persisted. Every node rebuilds it by replay from genesis. The
  configuration must be a pure function of the replayed chain.
- Fission activation is branch-local: the activation epoch block E is the first epoch block whose
  timestamp meets the activation timestamp, and genesis when genesis meets it.
  `EpochSnapshot::partition_resize` records it. `activate_partition_resize` runs before partition
  assignment in epoch processing, including the genesis assignments.
- Fission is unscheduled on mainnet and testnet, so a new Fission field changes no live fork.
- `PackedChunk.packing_iterations` (JSON `packingIterations`) is already sent by every live node
  (mainnet 5.0.1, testnet 5.0.x).
- Entropy inputs stay `(miner_address, partition_hash, partition_offset, chain_id)`; the configuration
  adds the iteration count and the format selects the algorithm.

## Approaches

1. **Chosen: stamp the configuration into `PartitionAssignment` at creation.** The active
   configuration is resolved from the branch's Fission state. Consumers read it from the assignment
   they already look up.
2. Rejected: resolve the active configuration by timestamp
   (`hardforks.fission` against the block timestamp). Fission activates at a branch-specific epoch
   block; a timestamp rule disagrees with the geometry switch at E and across reorgs.
3. Rejected: a separate `partition_hash → configuration` map in the snapshot. It duplicates the
   assignment and can drift from it.

## Design

### Types (`irys-types`)

Names marked *(new name)* are implemented.

```rust
/// A partition's packing algorithm and its difficulty. Each format names its own
/// difficulty unit, so a value cannot be read in the wrong unit.
#[serde(tag = "format", rename_all = "camelCase")]
pub enum PartitionPacking {              // (new name)
    /// Today's algorithm: a sequential SHA-256 seed chain, then 2D (matrix) hash mixing.
    Sha256Matrix { iterations: u32 },    // (new name)
}
```

- A later format adds a variant with its own unit, for example `Vde { layers: u32 }` (Option B in
  the packing-hardness research).
- `PartitionAssignment` gains `packing: PartitionPacking` *(new field name)*.
- `PartitionPacking::legacy(&ConsensusConfig)` *(new name)* returns
  `Sha256Matrix { iterations: consensus.entropy_packing_iterations }`.
- `Fission` gains `entropy_packing_iterations: u32`, required, no default. `Fission::validate`
  requires it nonzero. `Fission::proposed` sets it to 66,000,000 (the 10x faker-cost target in the
  packing-hardness research, safe end of its 46M to 87M range).
- `PackedChunk` and `PartialChunk` hold `packing: PartitionPacking` (see the wire format below).
  `PartialChunk::is_full_packed_chunk` requires it.

### Serialization

Epoch state and API (`PartitionAssignment`, ledger routes, CLI snapshot output): a nested object,
internally tagged.

```json
"packing": { "format": "sha256Matrix", "iterations": 66000000 }
```

Packed chunk (`/chunk/...` responses, data sync): flat fields beside the other chunk fields,
through a custom serde implementation. Live nodes (mainnet 5.0.1, testnet 5.0.x) already send
`packingIterations`, so the flat form needs no fallback for them.

```json
{ "...": "...", "packingFormat": "sha256Matrix", "packingIterations": 66000000 }
```

- `packingFormat` absent: reads as `sha256Matrix`, the only format any node has produced.
- `packingIterations` absent or zero: the chunk is invalid.
- A later format sends its own tag and difficulty field (for example `"packingFormat": "vde",
  "packingLayers": 264`). A node that does not know the tag rejects the chunk.
- `iterations` is a JSON number: it is `u32`; the repo writes only `u64` values as strings.

Remote packing request: the same flat form; `packingFormat` is left out when it is
`sha256Matrix` (see Node enforcement).

### Epoch state (`irys-domain`)

- `EpochSnapshot::active_partition_packing()` *(new name)*: `partition_resize` is `Some` →
  `Sha256Matrix { iterations: fission.entropy_packing_iterations }`; otherwise
  `PartitionPacking::legacy`.
- `assign_partition_hashes_to_pledges` (the one production site that creates an assignment) stamps
  `active_partition_packing()`.
- `assign_partition_to_slot`, `return_expired_partition_to_capacity` and Fission's resize keep the
  stamped value: the same miner keeps the same packed bytes.
- Unpledge drops the assignment. When the ID is assigned again, it gets the configuration active
  then; the new miner repacks it in any case.
- Backfill: replay stamps every pre-Fission assignment with the legacy value. No migration.

### Consensus enforcement (`irys-actors`)

- `poa_is_valid`: both the data branch and the capacity branch compute entropy with the
  assignment's `packing` from the parent epoch snapshot. The data branch already requires the
  assignment (`get_data_partition_assignment`).
- Capacity branch before Echo: the ownership check (`poa_partition_is_owned_by_miner`) runs only
  from Echo on (`block_validation.rs` `is_echo_active_at_height`), so a pre-Echo capacity PoA can
  name a partition with no assignment. *(Builder call.)* With no assignment, the capacity branch
  uses `PartitionPacking::legacy`. This keeps historical blocks valid; from Echo on the ownership
  check rejects such a PoA before entropy is computed, so the fallback is unreachable there.
- `compute_entropy_chunk` and the packing entry points take `PartitionPacking` and match on it, so a
  second format is a match arm, not a new parameter.

### Node enforcement

- Mining (`partition_mining_service`): entropy recomputation uses the storage module's assignment.
- Packing (`packing_service` CPU, CUDA and remote strategies, `RemotePackingRequest`): iterations
  come from the assignment being packed. `RemotePackingRequest` gains `packing_format`.
  *(Builder call.)* Workers deserialize with `deny_unknown_fields`, so an old worker would reject the
  new field. The field is `#[serde(default, skip_serializing_if = ...)]` and is left out when it is
  `Sha256Matrix`: nodes and workers of different versions keep working, and the Fission iteration
  count travels in the existing `entropy_packing_iterations` field. A second format will need
  upgraded workers, which reject an unknown format value.
- Storage module: `PackedChunk` produced by a module carries the assignment's format and
  iterations. Open reads every submodule `packing_params.toml` before it creates a submodule,
  resizes a chunk file, or opens an index. Files that disagree are refused
  (`StorageModule::refuse_disagreeing_files`). A missing iteration count does not match an
  assignment. Open does not rewrite an existing file's packing to match a new assignment.
- Chunk serving (`chunk_provider::unpack_packed`) unpacks with the assignment's configuration.

### Chunk exchange

- A receiver that holds an epoch snapshot (data sync, chunk fetcher) checks a peer's packed chunk
  before it unpacks it:
  - `partition_hash` has an assignment in the receiver's canonical epoch snapshot;
  - `packing_address == assignment.miner_address`;
  - the chunk's `packing` equals `assignment.packing`.
  On a mismatch it rejects the chunk as an invalid body and does not unpack. This bounds the
  receiver's work to configurations the chain allows.
- `irys_packing::unpack` takes the configuration from the chunk itself, so an external holder with no
  epoch state can unpack a chunk. The result is still checked against `data_path` by the receiver,
  as today.
- `GET /chunk/...` responses carry both fields through `PackedChunk`.

### Observability and API

- `PartitionAssignment` JSON (ledger routes, CLI snapshot output) shows `packing`.

### Performance at 66M iterations (out of scope, tracked separately)

Each PoA check, each peer-chunk unpack in data sync and each chunk served unpacked recomputes the
entropy: about 3 to 4 s on one core at 66M. This change adds tracking and enforcement only. Making
sync and serving usable at that difficulty is separate work (GitHub issue). The pre-unpack check in
Chunk exchange stops a peer from forcing that cost with configurations the chain does not allow.

## Tests

- Epoch snapshot: assignments before E get legacy; assignments at and after E get Fission's value;
  slot moves and expiry keep the value; unpledge + reassign after E gets Fission's value; replay
  from genesis reproduces the same values.
- PoA validation: a solution packed with the assignment's iterations passes; one packed with the
  other value fails, for both data and capacity partitions.
- Chunk JSON: `packingFormat` and `packingIterations` round-trip; absent `packingFormat` reads as
  `sha256Matrix`; absent or zero `packingIterations` is rejected; unknown format is rejected.
- `PartitionAssignment` JSON: the nested `packing` object round-trips.
- Data sync: a peer chunk with mismatched iterations, format or packing address is rejected without
  unpacking.
- One chain test: Fission activates with a different iteration count; a new pledge after E mines
  and its blocks validate on a second node; a pre-E partition keeps mining at the old value.

## Implementation decisions

- Exact function signatures for passing `PartitionPacking` through the packing crates.
- The RLP impact of the new field (`PartitionAssignment` derives `RlpEncodable` with
  `#[rlp(trailing)]`): confirm no persisted or wire RLP use, or keep the field compatible.
- How the receiver reaches the epoch snapshot in the data sync pipeline.
