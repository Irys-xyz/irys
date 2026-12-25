# Drive verdicts

Run `formal/drive-verdict/verify.sh` with cargo-kani and gcc on PATH.
The harnesses use the production core in `crates/drive-verdict/src/lib.rs`.
They keep full-width heights and use byte labels for equality of hashes and
miner addresses. The domain adapter maps a hash to one canonical index,
compares the recorded packing and slot, and supplies assignments in
placement order (`crates/domain/src/models/drive_verdict.rs:85–199`).
The file-open check uses the same identity rule in
`crates/domain/src/models/storage_module.rs:1373–1407`.

1. `refuse_any_foreign_drive` checks the first incompatible entry in four
   optional records, including newer formats and mismatched chain, genesis
   and miner. Missing legacy identity fields are permitted.
2. `destructive_moves_require_authority` checks all single-record changes,
   including unassigned records. Newer assignments and untrusted heights
   while behind cannot trigger destructive actions. An incomplete chain
   identity cannot establish release of an unassigned partition.
3. `unique_active_assignments` checks four drive slots against four distinct
   canonical assignments. It includes empty drives, releases and competing
   holders. At most one holder escapes the duplicate verdict per partition,
   and no assigned or unplaced index appears twice.
4. `unique_holders_ignore_order` checks all 24 orders of four unique holders and
   compares the entire resulting decisions by identity. The proof includes
   arbitrary packing and slot changes, trusted heights and sync state.

The proofs begin after file parsing and normalization. Domain tests cover
disk errors, path identity, duplicate epoch hashes, ledger priority and
configuration-order tie breaking. Free placement and duplicate tie breaking
intentionally depend on configuration order.
