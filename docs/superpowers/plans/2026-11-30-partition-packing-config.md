# Per-Partition Packing Configuration Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Each partition assignment records its packing configuration (format + difficulty); consensus, mining, packing and chunk exchange use it; Fission sets 66M iterations for new assignments.

**Architecture:** `PartitionPacking` (a tagged enum in `irys-types`) is stamped into `PartitionAssignment` when `assign_partition_hashes_to_pledges` creates it, from the branch's Fission state. Every entropy computation matches on it. `PackedChunk` carries it as flat JSON fields, and receivers check it against the epoch snapshot before they unpack.

**Tech Stack:** Rust 2024, serde, nextest, the Irys chain-test harness (`IrysNodeTest`).

**Spec:** `docs/superpowers/specs/2026-11-30-partition-packing-config-design.md`

## Global Constraints

- New public names (approved in the spec): `PartitionPacking`, `PartitionPacking::Sha256Matrix { iterations: u32 }`, `PartitionPacking::legacy`, `PartitionAssignment.packing`, `EpochSnapshot::active_partition_packing`, `Fission.entropy_packing_iterations`.
- New public names introduced by this plan (owner reviews them with the plan): `irys_packing::compute_entropy`, `StorageModule::packing`, `PackingRequest::packing`, `irys_domain::check_peer_chunk_packing`, `PeerChunkPackingError`, `PackingFormatTag` (the flat-wire format tag shared by the packed chunk and the remote packing request). `PackedChunkWire` stays private.
- JSON, epoch state: `"packing": { "format": "sha256Matrix", "iterations": <u32 number> }` (`#[serde(tag = "format", rename_all = "camelCase")]`).
- JSON, packed chunk: flat `"packingFormat": "sha256Matrix"`, `"packingIterations": <u32>`. Absent `packingFormat` → `sha256Matrix`. Absent or zero `packingIterations` → deserialization error. Unknown format → deserialization error.
- JSON, `RemotePackingRequest`: keeps `entropy_packing_iterations`; adds `packing_format`, left out when `sha256Matrix`; absent reads as `sha256Matrix`.
- `Fission.entropy_packing_iterations`: required (no serde default), `validate` rejects 0, `Fission::proposed` sets `66_000_000`.
- Out of scope: the storage-module record check (`packing_params.toml` vs assignment, `expected_packing_record`, `backfill_recorded_packing`). It waits for the drive-verdict storage PR. Do not change it. If a test fails only because of it, stop and report.
- Out of scope: sync/serving performance at 66M. Do not open issues.
- No attribution lines, no PR/issue numbers, no branch names in code comments or commit messages. Comments state the invariant (the why).
- Run tests with `cargo nextest run -p <crate> <filter>`; chain tests with `IRYS_CUSTOM_TMP_DIR=/tmpfs`. Before each commit: `cargo fmt --all`. At the end: `cargo xtask clippy`.
- Do not set `RUSTFLAGS` or `CARGO_BUILD_JOBS`. This worktree has its own `target/`; do not set `XTASK_NO_PRUNE`.

## Review Focus

1. **Reorg across the Fission activation block E:** a branch without E must stamp legacy on assignments created at the same height. Owned by Task 2 (`stamp_follows_branch_activation`).
2. **Unpledge then reassignment after E:** the reassigned ID must take Fission's value, not keep the old one. Owned by Task 2 (`reassigned_partition_takes_active_packing`).
3. **A 5.0.1 peer's chunk JSON** (has `packingIterations`, no `packingFormat`) must parse as `sha256Matrix`. Owned by Task 3 (`packed_chunk_without_format_reads_sha256_matrix`).
4. **A pre-Echo capacity PoA naming an unassigned partition** must still validate, with legacy iterations. Owned by Task 4 (`pre_echo_unassigned_capacity_poa_uses_legacy_packing`).
5. **An old remote packing worker** (`deny_unknown_fields`) must accept a request for a `sha256Matrix` partition. Owned by Task 6 (`remote_request_omits_sha256_matrix_format`).

---

### Task 1: `PartitionPacking` type and Fission field

**Files:**
- Create: `crates/types/src/partition_packing.rs` (export from `crates/types/src/lib.rs`)
- Modify: `crates/types/src/partition_resize.rs` (`Fission` struct, `proposed`, `validate`)
- Modify: every `Fission { .. }` literal (11 sites: `cache_service.rs`, `partition_mining_service.rs`, `block_validation.rs`, `chain-tests/src/block_production/partition_resize.rs`, `domain/src/snapshots/epoch_snapshot/partition_resize.rs`, `domain/src/models/partition_resize.rs`, `types/src/consensus_context.rs`, `types/src/hardfork_config.rs`) and the TOML in `hardfork_config.rs` test `test_fission_toml_parses_without_delta`; `docs/partition-resize-operations.md` TOML example.

**Interfaces:**
- Produces:
  ```rust
  #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
  #[serde(tag = "format", rename_all = "camelCase")]
  pub enum PartitionPacking { Sha256Matrix { iterations: u32 } }
  impl PartitionPacking { pub fn legacy(config: &ConsensusConfig) -> Self; }
  // Fission gains: pub entropy_packing_iterations: u32
  // Fission::proposed(activation_timestamp) sets entropy_packing_iterations: 66_000_000
  ```
- No `Default` for `PartitionPacking`.

- [ ] **Step 1: Write failing tests** in `partition_packing.rs`:
  - `partition_packing_json_is_internally_tagged`: `serde_json::to_value(PartitionPacking::Sha256Matrix { iterations: 66_000_000 })` == `json!({"format":"sha256Matrix","iterations":66000000})`, and it round-trips.
  - `partition_packing_rejects_unknown_format`: `from_value(json!({"format":"vde","layers":264}))` is `Err`.
  - `legacy_uses_consensus_iterations`: `PartitionPacking::legacy(&ConsensusConfig::testing())` == `Sha256Matrix { iterations: ConsensusConfig::testing().entropy_packing_iterations }`.
  In `partition_resize.rs` tests:
  - `fission_proposed_packs_at_66m`: `Fission::proposed(UnixTimestamp::from_secs(0)).entropy_packing_iterations == 66_000_000` and `validate(&ConsensusConfig::mainnet())` is `Ok`.
  - `fission_rejects_zero_packing_iterations`: `proposed` with the field set to 0 → `validate` is `Err`.
  In `hardfork_config.rs`: `fission_toml_requires_packing_iterations`: the existing `[fission]` TOML without `entropy_packing_iterations` fails to parse; with it, parses.
- [ ] **Step 2:** `cargo nextest run -p irys-types partition_packing fission` → fails to compile / FAIL.
- [ ] **Step 3:** Implement the type, the field (doc comment: "Iterations for partitions assigned from activation on; earlier assignments keep theirs"), `validate` check (`ensure!(self.entropy_packing_iterations > 0, ...)`), `proposed` value. Test literals use the value of their config's `entropy_packing_iterations` unless the test is about packing.
- [ ] **Step 4:** `cargo nextest run -p irys-types` → PASS; `cargo xtask check` → builds.
- [ ] **Step 5:** Commit `feat(types): add PartitionPacking and Fission packing iterations`.

### Task 2: Stamp packing into partition assignments

**Files:**
- Modify: `crates/types/src/partition.rs` (`PartitionAssignment`)
- Modify: `crates/domain/src/snapshots/epoch_snapshot/epoch_snapshot.rs` (`assign_partition_hashes_to_pledges` ~line 1281; new `active_partition_packing`)
- Modify: all `PartitionAssignment { .. }` literals the compiler reports (tests use `PartitionPacking::legacy(&config.consensus)`); `Default for PartitionAssignment` (see Step 3).
- Test: `crates/domain/src/snapshots/epoch_snapshot/partition_resize.rs` tests module (reuse `parent()` / `activation()`; add `entropy_packing_iterations: 7` to its Fission literal, which must differ from the testing config's value).

**Interfaces:**
- Consumes: `PartitionPacking`, `Fission.entropy_packing_iterations` (Task 1).
- Produces: `PartitionAssignment { .., pub packing: PartitionPacking }`; `impl EpochSnapshot { pub fn active_partition_packing(&self) -> PartitionPacking }`.

- [ ] **Step 1: Write failing tests:**
  - `stamp_follows_branch_activation`: from `parent()` with one pending pledge, run `assign_partition_hashes_to_pledges` on (a) a clone after `activate_partition_resize(&activation())` → the new assignment's `packing == Sha256Matrix { iterations: 7 }`; (b) a clone without activation → `PartitionPacking::legacy(&config.consensus)`.
  - `active_packing_is_legacy_before_activation`: `parent().active_partition_packing() == legacy`.
  - `slot_and_expiry_keep_packing`: an assignment stamped legacy before activation keeps `legacy` after activation, after `assign_partition_to_slot`, and after `return_expired_partition_to_capacity`.
  - `reassigned_partition_takes_active_packing`: assign before activation (legacy), activate, unpledge it (`apply_unpledges`), add a new pledge, assign again → `Sha256Matrix { iterations: 7 }`.
  - `replay_reproduces_packing`: two snapshots built by the same steps from `parent()` have equal `partition_assignments`.
- [ ] **Step 2:** `cargo nextest run -p irys-domain partition_resize` → FAIL (compile).
- [ ] **Step 3:** Add the field (doc: "Packing this assignment was created with. Fixed for the assignment's lifetime: the miner's packed bytes depend on it."). `active_partition_packing`: `partition_resize` `Some(state)` → `Sha256Matrix { iterations: state.params.entropy_packing_iterations }`, else `legacy(&self.config.consensus)`. Stamp it at the one production construction site. Remove `RlpEncodable`/`RlpDecodable` and `#[rlp(trailing)]` from `PartitionAssignment` if nothing encodes it (grep found no use); if the compiler shows a use, stop and report. `PartitionAssignment`'s hand-written `Default` gets `packing: PartitionPacking::Sha256Matrix { iterations: 1 }` with a comment that it is a test placeholder, matching its other placeholder fields.
- [ ] **Step 4:** `cargo nextest run -p irys-domain` and `cargo xtask check` → PASS / builds.
- [ ] **Step 5:** Commit `feat(epoch): record each partition assignment's packing`.

### Task 3: Packed-chunk wire format and packing API

**Files:**
- Modify: `crates/types/src/chunk.rs` (`PackedChunk`, `PartialChunk`, existing test `packed_chunk_json_carries_packing_iterations_and_reads_it_as_zero_when_absent` is replaced)
- Modify: `crates/packing/src/lib.rs` (`unpack`, new `compute_entropy`)
- Modify: `crates/domain/src/models/storage_module.rs` (`PackedChunk` construction in `unpack_durable_body` ~8938 and the serve path ~9093/9174/9220; new `StorageModule::packing`)
- Modify: callers of `irys_packing::unpack` (`chunk_provider.rs:133`, `block_validation.rs:6722 unpack_packed_chunk`, `data_sync_service.rs:287`, tests)

**Interfaces:**
- Consumes: `PartitionPacking`, `PartitionAssignment.packing`.
- Produces:
  ```rust
  // PackedChunk: field `packing_iterations: u32` replaced by `packing: PartitionPacking`
  // PartialChunk: `packing_iterations: Option<u32>` replaced by `packing: Option<PartitionPacking>`
  pub fn compute_entropy(packing: PartitionPacking, mining_address: IrysAddress,
      partition_offset: u64, partition_hash: PartitionHash, chunk_size: usize,
      out_entropy_chunk: &mut Vec<u8>, chain_id: u64);            // irys_packing
  pub fn unpack(packed_chunk: &PackedChunk, chunk_size: usize, chain_id: u64)
      -> eyre::Result<UnpackedChunk>;                             // irys_packing, uses packed_chunk.packing
  impl StorageModule { pub fn packing(&self) -> Option<PartitionPacking>; } // from partition_assignment()
  ```
  `unpack_packed_chunk(packed, chunk_size, chain_id)` in `block_validation.rs` drops its iterations parameter.

- [ ] **Step 1: Write failing tests** in `chunk.rs`:
  - `packed_chunk_json_carries_packing_fields`: a chunk with `Sha256Matrix { iterations: 7 }` serializes `packingFormat == "sha256Matrix"`, `packingIterations == 7`, has no `packing` key, and round-trips through `ChunkFormat`.
  - `packed_chunk_without_format_reads_sha256_matrix`: remove `packingFormat` from the JSON → reads `Sha256Matrix { iterations: 7 }`.
  - `packed_chunk_without_iterations_is_rejected`: remove `packingIterations` → `Err`; set it to 0 → `Err`.
  - `packed_chunk_unknown_format_is_rejected`: `packingFormat = "vde"` → `Err`.
  In `packing/src/lib.rs`: `unpack_uses_the_chunks_packing`: pack bytes with `capacity_pack_range_with_data` at 10 iterations, set the chunk's `packing` to 10 → `unpack` returns the original bytes; set it to 11 → bytes differ.
- [ ] **Step 2:** `cargo nextest run -p irys-types packed_chunk` and `-p irys-packing unpack_uses` → FAIL.
- [ ] **Step 3:** Serde via `#[serde(try_from = "PackedChunkWire", into = "PackedChunkWire")]` on `PackedChunk`; private `PackedChunkWire` has today's fields plus `packing_format: Option<PackingFormatTag>` and `packing_iterations: u32`. `PackingFormatTag` is public in `partition_packing.rs`: `#[serde(rename_all = "camelCase")] pub enum PackingFormatTag { Sha256Matrix }`, with `PartitionPacking::format_tag(&self) -> PackingFormatTag` and `PartitionPacking::from_flat(tag: PackingFormatTag, difficulty: u32) -> Option<Self>` (`None` for 0) (`camelCase`, struct-level `default`). `PackedChunk` keeps `Default` through a hand-written impl that sets `packing: Sha256Matrix { iterations: 0 }` (the same all-zero placeholder the derive gave; it never deserializes). `compute_entropy` matches on `packing` and calls `capacity_single::compute_entropy_chunk`. Storage modules fill `packing` from `self.packing()` (error `"storage module has no partition"` when `None`, as for `partition_hash`). Replace every other `compute_entropy_chunk(.., config.consensus.entropy_packing_iterations, ..)` in non-test code that this task's callers touch only if the compiler requires it; Tasks 4 and 6 own the rest.
- [ ] **Step 4:** `cargo nextest run -p irys-types -p irys-packing -p irys-domain` → PASS; `cargo xtask check` → builds.
- [ ] **Step 5:** Commit `feat(chunk): carry the partition packing in a packed chunk`.

### Task 4: PoA validation uses the assignment's packing

**Files:**
- Modify: `crates/actors/src/block_validation.rs` (`poa_is_valid` ~4846, both entropy computations ~5010 and ~5050)
- Test: same file, `mod poa_bounds_snapshot_tests` (~3742) or a new sibling module

**Interfaces:**
- Consumes: `irys_packing::compute_entropy`, `PartitionAssignment.packing`, `PartitionPacking::legacy`.

- [ ] **Step 1: Write failing tests** (unit level, building an `EpochSnapshot` with one assignment whose `packing` is `Sha256Matrix { iterations: 3 }` while `config.entropy_packing_iterations` is 2):
  - `capacity_poa_uses_assignment_packing`: entropy chunk computed with 3 → `poa_is_valid` Ok; computed with 2 → `Err(PreValidationError::PoACapacityChunkMismatch { .. })`.
  - `data_poa_uses_assignment_packing`: same for a data PoA (use the existing `poa_test` helper ~10133 if it can take an epoch snapshot; otherwise build the data PoA as that helper does) → 3 Ok, 2 `PoAChunkHashMismatch`.
  - `pre_echo_unassigned_capacity_poa_uses_legacy_packing`: Echo inactive at the block height, partition not in the snapshot, entropy computed with `config.entropy_packing_iterations` → Ok.
- [ ] **Step 2:** `cargo nextest run -p irys-actors poa_uses_assignment_packing pre_echo_unassigned` → FAIL.
- [ ] **Step 3:** Data branch: use `partition_assignment.packing` (already looked up). Capacity branch: `epoch_snapshot.partition_assignments.get_assignment(poa.partition_hash).map_or_else(|| PartitionPacking::legacy(config), |a| a.packing)`, with a comment: the fallback is reachable only before Echo, where ownership was not checked; it keeps historical blocks valid. Update the `#[tracing::instrument]` field `config.entropy_packing_iterations` to log the packing used.
- [ ] **Step 4:** `cargo nextest run -p irys-actors block_validation` → PASS.
- [ ] **Step 5:** Commit `feat(validation): check PoA entropy with the partition's packing`.

### Task 5: Receivers check a peer chunk's packing before unpacking

**Files:**
- Create: `crates/domain/src/models/peer_chunk_packing.rs` (export `check_peer_chunk_packing`, `PeerChunkPackingError`)
- Modify: `crates/actors/src/data_sync_service.rs` (`DeliveryPipeline`: replace `entropy_packing_iterations` with `block_tree: BlockTreeReadGuard`; `unpack_off_loop` ~262 calls the check, then `unpack`)
- Modify: `crates/actors/src/block_validation.rs` (`data_txs_are_valid` peer fetch ~7461: check against `parent_epoch_snapshot` before `unpack_packed_chunk`; on `Err` → `continue`, like a bad body)

**Interfaces:**
- Produces:
  ```rust
  #[derive(Debug, thiserror::Error, PartialEq, Eq)]
  pub enum PeerChunkPackingError {
      UnknownPartition { partition_hash: PartitionHash },
      PackingAddressMismatch { expected: IrysAddress, got: IrysAddress },
      PackingMismatch { expected: PartitionPacking, got: PartitionPacking },
  }
  pub fn check_peer_chunk_packing(chunk: &PackedChunk, epoch_snapshot: &EpochSnapshot)
      -> Result<(), PeerChunkPackingError>;
  ```
  Data sync maps `Err` to `DeliveryError::InvalidBody(error.to_string())`.

- [ ] **Step 1: Write failing tests** in `peer_chunk_packing.rs`: snapshot with one assignment (miner A, `Sha256Matrix { iterations: 3 }`):
  - `matching_chunk_passes` → Ok.
  - `unknown_partition_is_rejected`, `wrong_packing_address_is_rejected`, `wrong_iterations_is_rejected` → the matching variant.
  In `data_sync_service.rs` tests: `peer_chunk_with_wrong_packing_is_rejected_before_unpack`: deliver a packed chunk whose `packing` is `Sha256Matrix { iterations: u32::MAX }` for a partition the snapshot assigns with 3 → `DeliveryError::InvalidBody`, and the test finishes within the existing `DELIVERY_TIMEOUT` (an unpack at `u32::MAX` would not).
- [ ] **Step 2:** `cargo nextest run -p irys-domain peer_chunk_packing` and `-p irys-actors peer_chunk_with_wrong_packing` → FAIL.
- [ ] **Step 3:** Implement. The data-sync check reads `block_tree.read().canonical_epoch_snapshot()` per chunk (one Arc clone). Doc comment on the function: unpack cost scales with the claimed iterations, so a receiver bounds its work to configurations the chain assigned.
- [ ] **Step 4:** `cargo nextest run -p irys-domain -p irys-actors data_sync peer_chunk` → PASS.
- [ ] **Step 5:** Commit `feat(sync): reject a peer chunk whose packing the chain did not assign`.

### Task 6: Packing and mining use the assignment's packing

**Files:**
- Modify: `crates/actors/src/packing_service/types.rs` (`PackingRequest` captures `packing` in `new`)
- Modify: `crates/actors/src/packing_service/strategies/cpu.rs` (drop `entropy_iterations` field; use the request's packing), `cuda.rs` (~108), `remote.rs` (~199)
- Modify: `crates/types/src/remote_packing.rs` (`RemotePackingRequest.packing_format`)
- Modify: `crates/packing-worker/src/packing.rs` (~95 and the CUDA path: match the request's format)
- Modify: `crates/actors/src/partition_mining_service.rs` (`data_path_binds_chunk` ~902: `self.storage_module.packing()`; return `false` when `None`)

**Interfaces:**
- Consumes: `StorageModule::packing`, `irys_packing::compute_entropy`.
- Produces: `impl PackingRequest { pub fn packing(&self) -> PartitionPacking }` (set in `new` from `partition_assignment().packing`, which `new` already requires). `RemotePackingRequest { .., #[serde(default, skip_serializing_if = ..)] pub packing_format: PackingFormatTag }` (Task 3's tag; `Default` = `Sha256Matrix`); the worker builds `PartitionPacking::from_flat(packing_format, entropy_packing_iterations)` and rejects `None`.

- [ ] **Step 1: Write failing tests:**
  - `remote_request_omits_sha256_matrix_format` (`remote_packing.rs`): serialized JSON of a `sha256Matrix` request has no `packing_format` key; JSON without the key deserializes; `"packing_format": "vde"` → `Err`.
  - `cpu_strategy_packs_with_assignment_packing` (`packing_service/mod.rs` tests, next to the existing CPU strategy tests ~1427): a storage module whose assignment has `Sha256Matrix { iterations: 3 }` while config says 2 → packed chunk 0 equals `compute_entropy(Sha256Matrix { iterations: 3 }, ..)`.
  - `data_path_binds_chunk_uses_assignment_packing` (`partition_mining_service.rs` tests): data packed at the assignment's iterations binds; at the config's iterations does not.
- [ ] **Step 2:** `cargo nextest run -p irys-types remote_request -p irys-actors cpu_strategy_packs data_path_binds` → FAIL.
- [ ] **Step 3:** Implement. CUDA: match `request.packing()` to get `iterations` for `CudaPacker::pack`.
- [ ] **Step 4:** `cargo nextest run -p irys-actors packing_service partition_mining -p irys-types -p irys-packing-worker` → PASS. `cargo xtask check` → builds (also `--features nvidia` build check if the toolchain is present; otherwise note it skipped).
- [ ] **Step 5:** Commit `feat(packing): pack and mine with the partition's packing`.

### Task 7: End-to-end Fission packing test

**Files:**
- Modify: `crates/chain-tests/src/block_production/partition_resize.rs` (new test next to `heavy_partition_resize_activation_and_restart`)

**Interfaces:**
- Consumes: everything above.

- [ ] **Step 1: Write the test** `heavy_partition_resize_packs_new_assignments_harder`: config as in `heavy_partition_resize_activation_and_restart`, Fission `entropy_packing_iterations` = 2 × the testing config's value. Genesis node mines past E. Assert: every assignment that existed before E keeps `legacy`; a peer node that stakes and pledges after E receives an assignment with the Fission value; the peer packs it, mines a block from that partition, and the genesis node validates that block (canonical tip advances to it). The `/v1/ledger` partition-assignment response for the peer shows `"packing": {"format":"sha256Matrix","iterations": <value>}`.
- [ ] **Step 2:** `IRYS_CUSTOM_TMP_DIR=/tmpfs cargo nextest run -p irys-chain-tests heavy_partition_resize_packs_new_assignments_harder` → PASS. If it fails only in the storage-module record check (`packing_params.toml` iterations vs assignment), stop and report: that check is out of scope.
- [ ] **Step 3:** `cargo fmt --all && cargo xtask clippy` → clean. `cargo xtask test` for `irys-types irys-domain irys-packing irys-actors` → PASS.
- [ ] **Step 4:** Commit `test(fission): new assignments pack and validate at the Fission iterations`.
