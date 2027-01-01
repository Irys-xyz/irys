# Fission Consensus Architecture

## Status

Accepted

## Context

Fission (`#1772`) is a coordinated consensus, data-structure, and storage hardfork addressing four architectural constraints in the V1 protocol:

1. **Unbroken light-client receipt verification:** V1 could not prove a small byte slice from a single 32-byte trusted block hash without shipping full block headers, parent lookups, or entire 256 KiB chunks. Fission establishes a 4-layer trust chain from one trusted block hash (plus static network geometry) down to any 4 KiB segment, with zero extra proof paths stored on disk.
2. **Commodity hardware partition sizing:** V1's 75.5M-chunk (~19.8 TB) partitions outgrew commodity 4 TB drives, limiting node operator participation. Fission introduces branch-local epoch partition resizing and per-partition packing iteration stamps.
3. **Large-upload ingress proofs (up to 5 TiB):** V1 ingress proofs required a single miner to hold an entire transaction. Uploads up to 5 TiB span multiple partition slots across different miners, requiring range-scoped ingress proofs and deterministic multi-miner coverage and payout rules.
4. **Storage & database consolidation:** MDBX write amplification in storage submodules and unstructured compact database rows created operational fragility. Fission consolidates submodule indexes onto RocksDB and introduces DB V5 with a compact tagged row codec and atomic cache migration.

```text
Trusted Inputs:  trusted block hash (32 B, canonical on caller's chain) + network geometry (256 KiB chunks, 64 segs)
                       │
1. V2 Header Tree      ▼  Block Header Proof (6 hashes pre-Cascade / 8 post-Cascade; no signature, no full header)
                          Opens (ledger ID, tx root, total chunks) from the block hash
                       │
2. Tx Root Tree        ▼  Tx Inclusion Path (40 × depth bytes; 0 B for a 1-tx ledger; no leaf step)
                          Zero-based Merkle sum tree → proves tx inclusion + (block chunk range, block width)
                       │  Derives previous total = total chunks − block width; ledger offset = previous + start
3. Data Tree (Chunks)  ▼  Derived data commitment (from data root, size, geometry); chunk path / chunk-range proof
                          Opens chunk root(s) WITHOUT reading or hashing 256 KiB chunk bytes
                       │
4. Segment Subtrees    ▼  Unpadded binary tree over only the chunk's real 4 KiB segments
                          Single-segment or segment-range proof → verified plaintext bytes
```

*(Exact domain tags, hash preimages, constants, PR/issue matrix, and code pointers live in the **Appendix**.)*

## Decision

### 1. Hardfork Activation, Partition Resize, Packing & Rewards

- **Branch-local epoch activation:** The activation block itself is mined under legacy V1 rules, and its children switch to V2 headers and resized geometry. Aligning the switch to epoch boundaries keeps activation deterministic across competing forks.
- **Pending-Fission empty-ledger freeze:** While Fission is scheduled and pending, blocks must keep data ledgers empty so reserved offsets above the resized partition ceiling are never orphaned and no V1 block admits new data transactions during the freeze.
- **Proposed partition resize (`75.5M → 14.5M` chunks, ~3.8 TB; recall window `400 → 80`):** Fits partitions onto commodity 4 TB drives (`188,836 → 181,250` recall ranges per partition), truncating physical disk tails only after finality. *(Mainnet currently has Fission unscheduled; these are the proposed activation values.)*
- **5× difficulty scaling & adjusted cumulative-difficulty fork weight:** Widens the winning set 5× for post-activation blocks to offset the 5× smaller recall window, keeping block times steady and preventing an activated branch from gaining or losing artificial fork-choice weight against an unactivated branch.
- **Per-partition packing stamped at assignment (proposed `66M` iterations vs `1M` legacy):** Raises packing work for newly assigned partitions without forcing existing miners to wipe and repack legacy partitions. The iteration stamp travels with a partition across capacity ↔ data transitions and is validated on peer-served packed chunks.
- **Pure-Rust CPU packing with fixed-width 64-bit offsets (`#2000`):** Replaces C/OpenSSL CPU packing to eliminate build fragility while preserving identical entropy. The packing seed preimage fixes the chunk offset to a 64-bit unsigned integer (68-byte seed preimage across Rust CPU and C/CUDA paths) instead of platform-dependent C `unsigned long`.
- **Configuration safety bounds:** Config validation rejects difficulty-scaling parameters that could underflow (`U256::MAX - diff >= 2 * factor`) and caps partition size at the signed 32-bit ceiling (`num_chunks_in_partition <= i32::MAX`) so partition offsets never overflow.
- **Reward rolling-hash deduplication & big-endian XOR:** Deduplicates transaction IDs before rolling-hash updates so a reward address receiving multiple shares of one transaction cannot self-cancel (`x XOR x = 0`), and standardizes expiry byte order to big-endian (Fission-gated for term-fee expiry; unconditional for ingress rewards assuming zero pre-Fission Publish blocks).

### 2. Data Transaction Header & Derived Data Commitment

- **Remove `prefix_hash` from data transactions:** Previously acted as a shortcut to verify prefix/metadata before compact receipts existed, but nodes never verified it against data bytes (so it could silently contradict the data root). Segment and range receipts now prove `data[0..prefix_size]` directly under the data tree while the transaction root binds prefix size and metadata format, making `prefix_hash` redundant and unsafe.
- **Derive the data commitment from `(data root, data size, geometry)` — never sign it:** Eliminates V1's multi-size aliasing bug (where two transactions with the same data root and different sizes collided in storage), guarantees chunk keys never disagree with signed data size, and avoids adding a redundant 32-byte field to the transaction header.
- **Unified versioned transaction signing & stricter admission:** Disambiguates absent vs zero permanent fee, rejects duplicate JSON keys and empty fee strings, and enforces positive data size and bounded prefix size uniformly.

### 3. Data Tree, Unpadded Segment Subtrees & Ingress Proof V2

- **Two-level Data Tree with 4 KiB segment subtrees and single-call hashing:** V1's smallest provable unit was a 256 KiB chunk using 4-call double-hashing with redundant offset notes. 4 KiB segment subtrees let gateways and light clients verify small slices without fetching 256 KiB (while keeping L1's 256 KiB packing unit) at ~4× faster hashing.
- **Unpadded segment subtrees for partial last chunks:** Partial last chunks build their binary tree over only their real segments, with no empty-leaf padding. Padding with empty leaves failed because with 4 segments where only 0–2 are real, sibling `H(seg2, GARBAGE)` is a mixed node that segment 0/1's proofs cannot open — so segments 0 and 1 verified even when the chunk had no valid preimage; building the tree over only real segments eliminates empty leaves and that gap completely. *(L1 PoA checks zero-padding on 256 KiB slot tails separately.)*
- **Embedded index prefixes & explicit segment count:** Keeping chunk/segment index prefixes inside proof bytes lets chunk paths and chunk-range proofs open chunk roots with zero chunk bytes (rejecting bad paths before hashing or unpacking 256 KiB, ensuring chunk proofs are never 0 bytes, and rejecting wrong-segment replay before climbing). Indexes are validated against caller inputs and never drive the climb. Segment-range verification requires an explicit expected segment count so a malicious server cannot answer a 10-segment request with a valid 2-segment prefix.
- **WASM-clean data-tree crate & streaming root builder:** Enables gateway JS/WASM SDKs, rejects oversize payloads before hashing, and reduces 5 TiB root-only memory from ~1.34 GB to ~1 KiB (`O(log C)`).
- **Range-scoped Ingress Tree with per-segment miner binding:** Large transactions span multiple partition slots that no single miner holds, so miners prove only the chunk slice they store. Hashing the miner address into every 4 KiB segment leaf prevents copying public data-tree chunk roots.
- **Unified half-open `[chunk_start, chunk_end)` across Ingress Proof V2:** Every Ingress Proof V2 interface now uses start-inclusive, end-exclusive `[chunk_start, chunk_end)` bounds — `ingress-root/v1` hashes `be32(chunk_start) ‖ be32(chunk_end)`, matching `ingress-proof/v2/signature`, the 138-byte in-block record, chunk-range proofs, and HTTP `/receipt` query parameters. Mixing `(start, count)` in the root tag with `(start, end)` everywhere else was rejected to eliminate off-by-one conversion bugs.
- **Compact tagged ingress signing (144 B) & compact in-block proofs (138 B):** Retires RLP ingress signing, cleanly binds chain ID, data commitment, range, and anchor, and strips transaction-redundant fields from block headers.
- **Deterministic ingress coverage, assignee quota & stake-clamped proof count:** Eliminates consensus divergence on overlapping or partial proofs by filling any configured assignee quota first (0 on mainnet), then ranking by width, deterministic tie-breaker, and index; rejects idle proofs; pins the required proof count even on empty Publish ledgers; credits actual bytes and assigns any rounding remainder to the first credited proof.

### 4. Tx Root Tree (Zero-Based Merkle Sum Tree)

- **Zero-based Merkle sum tree with no leaf step in wire proofs:** Climbing a single transaction's proof yields both its block-local chunk range and the block's total added chunks using checked addition alone. Light clients derive the previous ledger total and absolute ledger chunk offset directly from the trusted block hash with zero extra header fields, stateless transaction roots, and 0-byte proofs for single-transaction ledgers.
  - *Rejected alternatives:*
    - *Storing per-block chunk count on the ledger header (`#1997`):* Duplicated the same width three ways and required runtime presence checks across five validation sites.
    - *Cumulative-end notes + total width in the count root:* Added 48 B per proof and three pivot-ordering rules.
    - *Absolute/ledger-relative offsets:* Coupled the transaction root to parent block state (forcing reorgs to rehash identical transaction lists), broke the leaf-0 invariant, and still required cumulative total chunks for empty ledgers.
- **Keep the all-zero empty root & normalize pre-release domain tags to `v1`:** Empty ledgers hash to `[0; 32]` directly (skipping the count tag) because empty is semantically identical to uninitialized and preserves V1 genesis and the pinned mainnet genesis digest without a fork switch. All 6 pre-release data-tree tags with no shipped v1 wire predecessor (`data-commitment/v1`, `ingress-root/v1`, `tx-root/v1/{tx-entry,leaf,node,count}`) are normalized to `/v1`, while protocol-object aligned tags (`ingress-proof/v2/signature`, `header/v2/*`) stay `/v2`.

### 5. V2 Header Commitment & Block Header Proof

- **2-level element-group hash tree:** Replaces V1's signature-hashed block ID so each data ledger's `(ledger ID, tx root, total chunks)` is isolated from the rest of the header. A compact proof (6 hashes pre-Cascade / 8 post-Cascade) binds a ledger's transaction root and total chunks to the block hash without sending PoA, VDF, EVM, or transaction ID lists.
- **Retained fields & symmetric proof groups (explicitly kept):**
  - *`vdf_difficulty` and `next_vdf_difficulty`:* Reserved in the V2 mining group (forced `None` until dynamic VDF activates) so dynamic VDF difficulty can be activated in a future hardfork without bumping the header version; both measure **SHA-256 iterations per VDF step** (matching `VdfConsensusConfig::sha_1s_difficulty` and `vdf/src/state.rs`).
  - *`poa.ledger_id` and `poa.tx_path`:* Kept in the V2 mining group to enable header-only light PoA verification against a historical `tx_root` without storing full past block bodies or indexes.
  - *4 symmetric top-level header groups in the block header proof (`chain`, `detail`, `system_ledgers`, `data_ledgers`):* Kept as-is rather than collapsing non-data groups to save 64 B, allowing future symmetric header proofs for any other group (e.g., EVM or system ledgers) using the same proof structure.
- **Exclude PoA chunk bytes & allow 0-byte single-tx PoA paths:** Excludes raw PoA chunk bytes from the V2 header hash and from capacity PoAs (verified via entropy link instead) so pruned V2 headers remain signature-verifiable, and permits 0-byte transaction paths on single-transaction data PoAs to match the sum tree.
- **Replay, malleability & DoS hardening:** Injects chain ID from config (preventing cross-chain replay), enforces canonical low-`s` signatures (preventing signature malleability), requires strictly ascending `ledger_id` order for `system_ledgers` on V2 (eliminating order malleability and duplicates), and caps gossip field sizes before hashing.

### 6. Compact Receipts, Storage Consolidation & Validation

- **Split immutable inclusion proof from mutable receipt status and range transport:** Gateways can archive a strict (`deny_unknown_fields`, raw `u32` ledger ID) inclusion proof for Receipt v3 without mixing in mutable node status or transient chunk-range payloads.
- **Zero extra stored proof paths & bounded HTTP serving:** Transaction paths are rebuilt on demand from the block's ordered transaction headers (verified against the header's transaction root) and chunk-range proofs from already-stored chunk paths — never reading packed chunk files. Concurrency semaphores (4 chunk-path / 8 receipt permits) and per-request caps (256 chunks, 64 placement rows, 16 cache fallbacks) bound serving cost.
- **RocksDB-only submodule indexes & DB V5 row codec:** Eliminates MDBX write amplification in storage modules (refusing unmigrated legacy MDBX submodule indexes rather than auto-migrating) and gives consensus/cache databases a hand-coded tagged codec with O(1) schema-version checks and an atomic V4→V5 cache clear.
- **Fail-fast prevalidation & concurrent validation:** Cheap structural, VDF, difficulty, signature, and post-Echo partition-ownership checks reject invalid blocks up front; heavy PoA, shadow/EVM, and data-transaction validation run concurrently afterward.

## Consequences

### Positive Outcomes

- Light clients and gateways verify any 4 KiB segment from a single 32-byte trusted block hash with zero extra on-disk proof storage and zero chunk-byte reads when serving receipt proofs.
- Partition resizing brings storage requirements down to commodity 4 TB drives while per-partition packing stamps let the network raise packing work without forcing a full repack of legacy partitions.
- Range-scoped Ingress Proof V2 with unified `[chunk_start, chunk_end)` bounds supports multi-miner coverage of uploads up to 5 TiB with deterministic consensus payout rules.
- Unpadded partial-chunk subtrees, derived data commitments, low-`s` enforcement, and strictly ascending `system_ledgers` close entire classes of verification, aliasing, and malleability bugs.

### Operational & Storage Tradeoffs

- **VDF cache floor for proposed resize:** Configured resizes require the VDF cache to hold at least `ceil(partition_chunks / recall_chunks)` (`181,250` steps for the proposal). Mainnet (`190,000`, ~2.4 h headroom) and built-in testnet (`190,735`) clear this floor, but `testnet_config.toml` (`64,840`) and Docker templates (`60k–120k`) must be bumped before activating the proposed resize.
- **Legacy vs Fission packing asymmetry:** Legacy partitions remain at `1M` iterations while newly assigned partitions use `66M`, temporarily favoring incumbent hardware until legacy partitions rotate out.
- **No MDBX auto-migration:** Operators upgrading storage modules from legacy MDBX submodule indexes must migrate or resync rather than relying on automatic startup conversion.
- **Trusted-sync PoA skip:** Prevalidation still enforces post-Echo partition ownership, difficulty, and cumulative difficulty, but trusted sync skips V2 capacity entropy links and data-PoA unpacking/tail checks.
- **Light-client trust boundary:** The light receipt verifier takes no chain ID (chain identity is inherited from the caller's trusted block hash, which already commits to chain ID in its chain group) and proves inclusion only — never canonicality or finality. Strict `deny_unknown_fields` on the inner inclusion proof favors safety over forward-compatibility for unknown fields.
- **Serving & 5 TiB client memory:** Chunk-range clients hit `/receipt` per 256-chunk window (rebuilding the transaction root and header commitment per window until `#1937` lands), buffer roots and output in memory, and fetch chunks serially.

### Known Open Limitations & Post-Fission Follow-Ups

- **Staked-key ingress attestation model (`enable_full_ingress_proof_validation = false`):** Full ingress byte verification is off by default across all presets (and mainnet `required_assignees = 0`). Default blocks therefore prove that staked keys attested to ingress roots rather than that validators re-verified chunk bytes or that assignees hold custody.
- **Actix blocking on chunk serving (`#1693`):** `get_chunk.rs` still performs blocking work on Actix workers; tracked for async/offload cleanup.
- **V1/V2 typed header split (`#1998`):** V1 and V2 still share a single header/ledger struct; splitting them into distinct typed variants is deferred to `#1998` (alongside wire-format follow-ups `#1980`, `#1938`, `#1918`).
- **All-ledger receipts (`#1987`):** Receipt serving currently targets Publish/Submit flows; full term-ledger receipt support is tracked under `#1987`.

## Source

- Issue #1772 — Fission hardfork tracking
- PR #1999 — refactor!: Merkle sum tree tx_root, unpadded last-chunk subtrees, TxInclusionProof split, and streaming DataRoot
- PR #2000 — fix(packing,types): use fixed-width u64 for packing seed and tighten config validation
- PR #1996 — feat(api-client): verify byte ranges against chunk-range receipts

---

## Appendix

### A.1 Normative Revisions & PR / Issue Matrix

- **`origin/master` @ `e73f6b361d` (`#1997`, superseded by `#1999`):** Interim `master` baseline (`block_chunks` in `DataTransactionLedger` / V2 `data_ledger_hash` / `BlockHeaderProof`).
- **`#1999` (`feat/noted-root-total-width` @ `d9a571112e`, merged into `master`) — NORMATIVE SOURCE:** Zero-based Merkle sum `TxRootTree`, drops `block_chunks` & leaf step, unpadded last-chunk subtrees, `TxInclusionProof` split, `DataRootBuilder`, explicit `segment_count`, unified `[chunk_start, chunk_end)` in `ingress-root/v1` (normalized from pre-release `/v2` tags). All unprefixed pointers below target `d9a571112e`.
- **`#2000` (merged into `master`):** Pure-Rust CPU packing fixed-width `u64` / `uint64_t` 68-byte seed preimage & P1-4 config bounds (`U256::MAX - diff >= 2 * factor`, `num_chunks_in_partition <= i32::MAX`).
- **`#1996` (`feat/chunk-range-client` @ `b1be6ebb96`, active stacked PR, tagged `[#1996]`):** Pending rebase onto `master` (`#1999`); adds `fetch_verified_chunk_range`, `TrustedConsensus`, `ApiError::Coded`, and chunk store selection (`prefer-packed` default).
- **Checkout note:** Local `crates/data-tree/docs/spec.md` on `feat/tree-v2` (`b3a859072d`) is the retired padded spec; open all referenced docs from `#1999` (`d9a571112e`).

| Scope | PRs / Issues |
| --- | --- |
| **Merged Fission base** | `#1655`/`#1853` (resize), `#1797`/`#1907` (ingress coverage/hardening), `#1822` (re-anchor), `#1823` (rolling hash), `#1825` (foreign `chain_id`), `#1833`/`#1849`/`#1943` (RocksDB-only/drive verdict/V1 gossip GETs), `#1856` (Rust `sha2` packing), `#1857` (per-partition packing), `#1887`/`#1893`/`#1901`/`#1944` (VDF/PoA/EVM hardening), `#1904`/`#1920`/`#1931` (DataTree v2 + partial ingress), `#1906`/`#1909`/`#1927` (genesis Fission), `#1924` (compact block proofs), `#1947` (bytes-free chunk paths), `#1948` (V2 header + DB V8), `#1949` (144 B ingress digest), `#1950`/`#1975`/`#1995` (receipts + `headerProof`, closing `#1994`), `#1972` (tx header input), `#1997` (interim `block_chunks`), `#1999` (Merkle sum `TxRootTree`, unpadded last-chunk subtrees, `TxInclusionProof` split, streaming `DataRootBuilder`), `#2000` (`u64`/`uint64_t` packing seed + config bounds) |
| **Active / Stacked PRs** | `#1996` (chunk-range client, needs rebase onto `master`), `#1937` (serve receipts from saved `tx_root` leaves), `#1925`/`#1926`/`#1936` (sweep/ingress) |
| **Open Issues** | `#1772` (Fission tracker: packing/VDF tweaks + post-reset Delta Publish pricing gate), `#1693` (Actix blocking on `get_chunk.rs`), `#1998` (split V1/V2 `DataTransactionLedger`/header body), `#1989` (corrupt `Cf::DataRoots`/offset repair), `#1980` (binary wire/slim v2 header), `#1938` (ingress proofs header→body), `#1918` (4 KiB segment PoA), `#1987` (all-ledger / term receipts), `#1959` (`u32::MAX` `i32` overflow), `#1912` (genesis Fission follow-ups) |

### A.2 Exact Tags, Preimages, Signatures, Formulas & Constants

Conventions: `tagged(t, m) = SHA-256(SHA-256(t) ‖ SHA-256(t) ‖ m)`; `opt(x) = 0x00‖0^len(x)` or `0x01‖x`; `bytes(x) = tagged("irys/l1/header/v2/bytes", x)`; `n = data_size`; `w = ceil(n / chunk_size)`; `N = ledger leaf count`; list hashes concatenate ordered raw 32 B items.

| Tag | Preimage Layout & Size (raw hash input, before transport framing) |
| --- | --- |
| `irys/l1/data-root/v1/segment-leaf` | `segment_bytes` (`1..=segment_size` B exact) |
| `irys/l1/data-root/v1/node` | `left[32] ‖ right[32]` (64 B) |
| `irys/l1/data-root/v1/chunk-leaf` | `be32(c) ‖ R_c[32]` (36 B) |
| `irys/l1/data-commitment/v1` | `data_root[32] ‖ be64(n) ‖ be64(chunk_size) ‖ be16(SPC)` (50 B) |
| `irys/l1/chunk-key/v1` | `data_commitment[32] ‖ be32(c)` (36 B) |
| `irys/l1/ingress-root/v1/segment-leaf` | `signer[20] ‖ segment_bytes` |
| `irys/l1/ingress-root/v1/chunk-leaf` / `node` | `be32(c) ‖ R_c^(S)[32]` (36 B) / `left[32] ‖ right[32]` (64 B) |
| `irys/l1/ingress-root/v1` | `range_root[32] ‖ D[32] ‖ signer[20] ‖ be32(chunk_start) ‖ be32(chunk_end)` (92 B; half-open `[chunk_start, chunk_end)`) |
| `irys/l1/ingress-proof/v2/signature` | `be64(chain_id) ‖ tx_id[32] ‖ D[32] ‖ be32(chunk_start) ‖ be32(chunk_end) ‖ ingress_root[32] ‖ anchor[32]` (144 B message → 32 B digest; proof ID = `keccak256(digest[32] ‖ sig[65])`, 97 B) |
| `irys/l1/tx-root/v1/tx-entry` | `be32(ledger_id) ‖ tx_id[32] ‖ data_root[32] ‖ be64(n) ‖ be64(prefix_size) ‖ u8(metadata_format)` (85 B → 32 B `tx_entry_hash`) |
| `irys/l1/tx-root/v1/leaf` / `node` / `count` | `tx_entry_hash[32] ‖ be64(w)` (40 B) / `L_h ‖ be64(L_w) ‖ R_h ‖ be64(R_w)` (80 B) / `inner[32] ‖ be32(N)` (36 B; `[0;32]` directly when `N == 0`, skipping count tag) |
| `irys/l1/header/v2` & `.../signature` | `chain[32] ‖ detail[32] ‖ system_ledgers[32] ‖ data_ledgers[32]` (128 B); `irys/l1/header/v2/signature` hashes `block_hash[32]` |
| `irys/l1/header/v2/{chain,detail,state,mining}` | `chain`: `be64(chain_id)‖be64(h)‖prev[32]‖be64(ts_ms)‖be256(cum_diff)‖evm[32]‖miner[20]`; `detail`: `state[32]‖mining[32]`; `state`: `be256(diff)‖be256(prev_cum)‖be64(last_diff_ts_ms)‖last_epoch[32]‖reward_addr[20]‖be256(reward_amt)‖be256(oracle)‖be256(ema)‖be256(treasury)`; `mining`: `sol[32]‖prev_sol[32]‖chunk_hash[32]‖be32(offset)‖part_hash[32]‖opt(be32(lid))‖opt(bytes(tx_path))‖opt(bytes(data_path))‖vdf.{output[32],be64(step),seed[32],next_seed[32],prev_output[32],bytes(checkpoints),bytes(steps),opt(be64(diff)),opt(be64(next_diff))}` |
| `irys/l1/header/v2/{system-ledger,system-ledgers}` | `be32(lid) ‖ bytes(tx_ids)` / concat of ordered system ledger hashes (strictly ascending `ledger_id` on V2) |
| `irys/l1/header/v2/{data-ledger-detail,data-ledger,data-ledgers}` | detail: `opt(be64(expires))‖opt(u8(req_cnt))‖bytes(tx_ids)‖opt(proofs_hash)`; ledger: `be32(lid)‖tx_root[32]‖be64(total_chunks)‖detail[32]`; ledgers: concat of ordered data ledger hashes |
| `irys/l1/header/v2/{ingress-proof-group,ingress-proofs}` | concat of 138 B records (`u8(2)‖sig[65]‖be32(start)‖be32(end)‖ingress_root[32]‖anchor[32]`) / concat of ordered group hashes |

- **Signatures:** Pre-recovery check requires `1 <= s <= floor(N_secp256k1 / 2)` where `N_secp256k1` is the secp256k1 curve order (rejects **high-`s`**); canonical 65 B output uses `v in {27, 28}`; raw/JSON decode maps `0/1` and EIP-155 `v >= 35` to `27/28`; RLP uses boolean parity; local storage uses `0/1`.
- **Fork-choice scaling (`factor > 1`):** `target = max(1, floor((U256::MAX - diff) / factor))`; `child_cum_diff = parent.cum_diff.saturating_add(floor(U256::MAX / target))` (`factor == 1` uses legacy routine). Config bound (`#2000`): `U256::MAX - diff >= 2 * factor` and `num_chunks_in_partition <= i32::MAX`.
- **PoA / Packing:** Post-Delta `solution_hash = SHA-256(vdf_output ‖ le32(offset) ‖ chunk)`; CPU/CUDA packing seed (`#2000`) = `miner[20] ‖ partition_hash[32] ‖ le64(chain_id) ‖ le64(offset)` (fixed-width 68 B, `u64` / `uint64_t`, distinct from `le32` solution offset & `be32` header offset).
- **Live mainnet vs proposed Fission values:** Live `ConsensusConfig::mainnet()` has `fission: None`, `partition_chunks = 75_534_400`, `recall_chunks = 400`, `entropy_packing_iterations = 1_000_000`, `max_allowed_vdf_fork_steps = 190_000` (built-in testnet: `190_735`; `testnet_config.toml`: `64_840`). Proposed Fission values: `partition_chunks = 14_500_000`, `recall_chunks = 80` (`181,250` ranges/partition), `reserve_chunks = 6_591_797`, `entropy_packing_iterations = 66_000_000`. Common defaults: `chunk_size = 262_144`, `SPC = 64`, `max_publish_txs = 110`, `100` term txs, `80` proofs/tx, `8` proofs/signer/tx, `2_200` proofs/block, `N = 10`, `required_assignees = 0`, `enable_full_ingress_proof_validation = false`.
- **Implementation rules to cross-check:**
  - *Allocation & capacity:* `max(0, ceil((reserved + reserve_chunks) / partition_chunks) - allocated)` slots; `preserved_id_floor` (e.g. 1,000 → 5,210 IDs); genesis backfills Publish first; `Fission::validate` checks `echo.is_some()` & VDF cache ≥ `ceil(partition_chunks / recall_chunks)`.
  - *Ingress coverage & payout:* per touched Submit slot, take `min(required_assignees, distinct_assignees, N)` full-slice assignees, then fill to `N` by descending width → ascending `SHA-256(signer[20] ‖ tx_id[32])` → proof index; reject idle proofs; `floor(pool * credited / (N * data_size))` with remainder to first credited proof; Delta Publish pricing (`#1771`) separate from promotion clamp.
  - *Validation & storage:* `block_discovery.rs` prevalidates (including post-Echo ownership, difficulty, cumulative diff); `block_validation_task.rs` joins 6 tasks concurrently (PoA, shadow/EVM `#1944`, data txs, etc.); PoA `total_width != trusted_block_total` returns `BlockBoundsLookupError` (node fault, not consensus reject); cache `IngressProofs` is tx-scoped (`tx_id + (signer, chunk_start)`), `CachedIngressChunkRoots` is `(D, signer)`, `CachedChunks` is `chunk_key`; `[#1996]` adds `ApiError::Coded` (`"cache_chunk_limit"` / `"placement_search_stopped"`) whereas `#1999` returns plain `{ "error" }`.

### A.3 Authoritative Code & Spec Pointers (`#1999` `d9a571112e`)

- **Specs:** `crates/data-tree/docs/spec.md` (§1–§15), `docs/20-datachain/{04-transaction-root,05-header-commitment}.md`, `docs/90-services/06-rpc-api.md`, `docs/partition-resize-operations.md`, `docs/adr/0002-per-partition-packing.md`, `docs/60-indexes/06-storage-module-indexes.md`.
- **DataTree / IngressTree / TxRootTree:** `crates/data-tree/src/{hash.rs:49-64,199-223,264-465; tx_root.rs:211-216,308-405; verify.rs:43-518; builder.rs:180-440; range.rs:131-403; ingress.rs:85-125; shape.rs:20-82}`, `crates/data-tree/Cargo.toml:12-18`, `crates/c/src/capacity_single.rs:47-59`.
- **Headers / Receipts / Tx / Ingress / Resize / Packing:** `crates/types/src/{header_commitment.rs:23-113,150-299,344-418,675-718; receipt.rs:40-75,152-165,339-580,646-678; block.rs:341-552,1299-1319; transaction.rs:288-405; rlp.rs:59-84; ingress.rs:86-112,222-246,320-325,390-417; signature.rs:40-58,133-175; partition_resize.rs:55-273; consensus_context.rs:85-185; partition_packing.rs:1-106; config/consensus.rs:105-140,908-989,1040-1041,1161-1375}`, `crates/chain/src/{genesis_builder.rs:307-361, chain.rs:2005}`, `crates/config/templates/testnet_config.toml:220`.
- **Validation / Coverage / Rewards:** `crates/actors/src/{block_discovery.rs:816-824,958-965; block_validation.rs:1224-1420,1611-1914,2301-2498,3021-3135,3505-3966,4541-4609,5630-6530; validation_service/block_validation_task.rs:785-814,993-1004,1121-1194; data_tx_validation.rs:47-315; ingress_proof_coverage.rs:25-115,779-1090; shadow_tx_generator.rs:693-748,843-852; block_producer/ledger_expiry.rs:1817-1938}`.
- **Storage / DB V5 / Serving / Client:** `crates/database/src/{compact_row/, migration.rs:38-39,1296-1569, tables.rs:267-278,400-432, submodule/}`, `crates/domain/src/models/{partition_resize.rs:15-306, drive_verdict.rs:398-469, storage_module.rs:2450-2534,3214-3257, chunk_provider.rs:218-235,916-1195}`, `crates/api-server/src/{routes/tx.rs:39-44,85,287-434,447-624, error.rs:63-76}`, `crates/api-client/src/receipt.rs:45-58,491-545`, `[#1996] crates/api-server/src/{error.rs:7-8, routes/tx.rs:421-435, routes/get_chunk.rs:69-89}`, `[#1996] crates/api-client/src/receipt.rs:28-59,509-829`.
