# Ledger transaction root

Each data-ledger entry has a `tx_root`. It commits to the ordered transactions
in that block ledger. An empty ledger has a root of 32 zero bytes.

The tree is the `TxRootTree` Merkle sum tree from the data-tree spec
(`crates/data-tree/docs/spec.md` §13; see §15 for the rationale behind the
Merkle sum tree, zero empty root, and `TxInclusionProof` split). Each leaf
commits to `(entry_hash, leaf_width)` and each internal node commits to
`(left_hash, left_width, right_hash, right_width)` with subtree width
`left_width + right_width`. The count root binds the transaction count. The
block validator still rebuilds the root and the ledger total from the ordered
transaction list.

The node uses this format for every block, with no fork switch. This is safe
because no existing block has a non-empty data ledger: mainnet has only
commitment transactions. Before Fission is scheduled, the operational rule is
that no data transaction may reach a block. Once Fission is scheduled,
validation keeps data ledgers empty until activation. An empty ledger has the
same zero root in the old and the new format, so existing blocks still
validate.

## Transaction entry

For transaction `tx` in `ledger_id`, define:

```text
entry = tagged_hash("irys/l1/tx-root/v2/tx-entry",
  be32(ledger_id)
  || tx.id[32]
  || data_root[32]
  || be64(data_size)
  || be64(prefix_size)
  || u8(metadata_format))
```

The message is 85 bytes. The tagged hash uses the BIP-340 construction from
the data-tree spec. The ledger ID makes Submit and Publish entries different.
The chunk size is trusted consensus geometry. It is not part of this message.

## Prefix commitment decision

The protocol removes `prefix_hash` from the data transaction header and from
all values that come from the header. The prefix is `data[0..prefix_size]`.
The data tree already commits to these bytes. The node did not check
`prefix_hash` against the data. Thus, this field was a second commitment from
the signer, and it could disagree with the data permanently.

The tx entry binds `data_root`, `data_size`, and `prefix_size`. A
transaction receipt proves this entry's inclusion. It does not prove the data
content. A reader can fetch chunks separately and check them against the data
tree with their data paths.

The node does not use a fork switch for this change, for the same reason as
the leaf format: no existing block includes a data transaction. The node
ignores an unknown `prefixHash` field in a JSON data transaction header. These
formats change in place. The current `DatabaseVersion` is V8. A V6 database
that contains data transactions is not supported and must be wiped. A V6
database with no data transaction is stamped V7, then V8. The header bytes are not rewritten. A cache below V7 clears its data, its
ingress rows, and its sweep cursor in the transaction that writes V8. Those
rows use the old key. A valid V7 cache keeps its data-cache tables, while
clearing `IngressProofs` and its sweep cursor before writing V8.
V8 reads the previous row layout and writes tagged rows.

## Tree and root

Let `N` be the transaction count. For each transaction in ledger order:

```text
width = ceil(data_size / chunk_size)

leaf = tagged_hash("irys/l1/tx-root/v2/leaf", entry || be64(width))
node = tagged_hash("irys/l1/tx-root/v2/node",
  left_hash || be64(left_width) || right_hash || be64(right_width))
```

Each internal node's subtree width is `left_width + right_width` (checked
`u64` addition). The builder rejects a zero chunk size, zero data size, a count
above `u32::MAX`, and a total width overflow. It combines leaves with the
RFC 9162 split. For a non-empty tree:

```text
tx_root = tagged_hash("irys/l1/tx-root/v2/count",
  inner_root || be32(N))
```

For `N == 0`, `tx_root` is 32 zero bytes (`H256::zero()`, `total_width == 0`)
and the node does not hash a count message, preserving the V1 genesis
`tx_root: H256::zero()` and pinned mainnet genesis digest. Block validation must
still recompute `total_chunks` as `parent.total_chunks + tree.total_width()`.
For a non-empty tree, the inner Merkle sum tree already binds `total_width`, so
opening any `tx_path` against `tx_root` directly yields both the transaction's
block-relative chunk range `[start, start + leaf_width)` and the block's
`total_width`, allowing any receipt verifier to derive
`previous_total_chunks = total_chunks - total_width` without reading the parent
block or carrying a separate `blockChunks` hint.

## Path format

A transaction path is leaf to root and contains only the sibling steps (no leaf
step):

```text
sibling_hash[32] || be64(sibling_width)
```

Each step is 40 bytes. The exact length is:

```text
40 * depth(leaf_index, N)
```

That is 40 bytes times 0 to 32 steps. A one-leaf proof (`N == 1`, `depth == 0`)
is 0 bytes. The maximum depth is 32.

`leaf_index` and `N` are verifier inputs. They are not path fields. The
verifier derives every direction from only `(leaf_index, N)`.

The verifier checks the count and index, then the exact path length before it
hashes. It computes `entry_hash` and `leaf_width = ceil(data_size / chunk_size)`
from the trusted geometry, enforces `leaf_width > 0` and `sibling_width > 0` at
every step, sums `start += sibling_width` when the sibling is on the left and
`total_width += sibling_width` at every step using checked `u64` addition,
recomputes `tx_root_count_root(inner_root, N) == tx_root`, and returns
`([start, start + leaf_width), total_width)`. The at-offset form also requires
`start` to equal the trusted block-relative offset.

Geometry always comes from a trusted source. A proof does not select the
chunk size.

## Range guarantee

A `tx_root` path proves one leaf and its half-open range. The Merkle sum tree
subtree-width rules show that the opened ranges under one root do not overlap
and leave no gap between a leaf and its siblings. `[start, end)` is
block-relative. Under a validated root, a transaction owns absolute ledger
offset `X` when `X.checked_sub(previous_total)` succeeds and the result lies in
`[start, end)`. Previous total 17 and range `[1, 4)` own ledger offsets `[18, 21)`.

Ranges count chunks, not raw bytes. A path does not prove the raw byte offset
of a transaction in the block or the raw byte total of the block. Those values
need the `data_size` of every earlier transaction. The ledger allocates whole
chunks, so no consensus rule uses raw byte offsets.

## Stored path binding

A path store uses this key:

```text
SHA-256(tx_entry_hash || wire_path)
```

The submodule tx-entry record stores the inputs of one tx entry:

- `ledger_id`
- `tx_id`
- `data_root`
- `data_size`
- `prefix_size`
- `metadata_format`

Their tx-entry message uses 85 bytes. The compact record also stores its flag
header. The record does not store `data_commitment`,
`tx_root`, the tx-entry value, `leaf_index`, or `leaf_count`.

The stored value is `wire_path`. A reader rebuilds the transaction entry from
the stored binding, recomputes this key, and requires a path length of
40 bytes times 0 to 32 `tx_root` steps. This local check binds the path record to
the transaction entry. It does not walk the path to a root. The path does not
contain trusted directions. PoA validation gets the directions and the root
from the block data and checks the full path.
The node derives `data_commitment` from `data_root` and `data_size` with
the active consensus geometry.

The RocksDB storage-module index does not persist transaction paths. Its
`tx_path_hash` field stores the data-tree root for its existing lookup. This
meaning does not change.

## Shared vectors

`crates/data-tree/vectors/noted_tree.json` contains the `TxRootTree` cases for
the node `tx_root` leaf, node, and count domains. The generator uses the crate
implementation. The spec-only integration reference rebuilds each value from
the data-tree spec and does not import the implementation.

## Transaction receipt

A `TxReceipt` proves that one data transaction is in one data ledger of one
block. It has three verification paths:

- The header path uses the receipt and a signed block header. The caller must
  trust that the block is on its chain. A valid signature alone does not prove
  chain membership.
- The anchor path uses the receipt and the block-index values (`block_hash`,
  `ledger_id`, `tx_root`, `total_chunks`) from a block index that the caller
  trusts, such as its own synced node. The receipt must not supply any anchor
  value.
- The header-proof path uses the receipt, a `BlockHeaderProof`, and a block
  hash that the caller trusts. This path is for a version 2 block. It uses no
  signature, no full header, and no parent-block lookup.

In all three paths, opening `tx_path` against `tx_root` yields both the
transaction's `block_chunk_range` and the block's `total_width` directly,
and the verifier derives `previous_total_chunks = total_chunks - total_width`
without a caller-supplied previous ledger total or a `blockChunks` field.

The header path, the anchor path, and the header-proof path require the
transaction id the caller requested. The header path and the header-proof
path also require the ledger the caller requested. The header-proof path
checks those two values before the block hash. A mismatch does not verify.
The anchor fixes the ledger, so that path takes only the requested
transaction id.

No path needs a transaction header or checks a transaction signature.

Each path takes a geometry. The caller takes it from the consensus config of a
chain that the caller trusts. The receipt has no geometry field. The node that
served the receipt is not a source for the geometry.

For header version activation, signing, and why a version 1 header requires
its signed PoA chunk while a version 2 header stays verifiable with
`poa.chunk = None`, see
[Version 2 block header commitment](05-header-commitment.md).

`TxReceipt` separates the immutable inclusion proof (`proof: TxInclusionProof`,
decoded with `deny_unknown_fields`) from mutable serving-node metadata
(`chunkRange` and `status`):

- `proof`:
  - `blockHash`: The base58 block hash.
  - `ledgerId`: The raw numeric `u32` data ledger ID.
  - `txId`: The base58 transaction ID.
  - `leafIndex`: The transaction position in the block ledger entry, as a JSON
    number in the `u32` range.
  - `leafCount`: The transaction count in the block ledger entry, as a JSON
    number in the `u32` range.
  - `dataRoot`: The base58 data-tree root.
  - `dataSize`: The raw data size as a decimal JSON string.
  - `prefixSize`: The prefix size as a decimal JSON string.
  - `metadataFormat`: The metadata format as a JSON number.
  - `txPath`: The base64url, unpadded (no `=`) path bytes described above
    (`depth * 40` bytes; empty string `""` for a 1-tx block).
  - `headerProof`: Optional version 2 block header proof. Present when the
    inclusion block is a version 2 header and omitted for version 1 blocks; see
    [Block header proof](05-header-commitment.md#block-header-proof).
- `chunkRange`: Optional chunk-range proof (omitted when not requested).
- `status`: `final` or `pending`. The verifiers accept `&TxInclusionProof`
  directly and do not read this field. It is the serving node's view, not part
  of the proof. To decide finality, check the block against a chain that you
  trust.

The header verifier does these steps in this order:

1. Require `txId` to equal the transaction id the caller requested. A mismatch
   is `TxIdMismatch`. Require `ledgerId` to equal the ledger the caller
   requested. A mismatch is `LedgerIdMismatch`. Then check the block-header
   signature. Check that `blockHash` equals the header block hash. The caller
   must also check that the header is on a chain that the caller trusts.
   Receipt verification does not check chain membership.
2. Find the header data-ledger entry with `ledgerId`. Find `txId` in its
   `txIds`. Require `leafIndex` and `leafCount` to equal the position and list
   length from the signed header.
3. Open `txPath` with the trusted root, position, and count, and with the entry
   rebuilt from the proof fields and the trusted geometry's chunk size. The
   Merkle sum tree verifier returns `(block_chunk_range, total_width)`.
4. Derive `previous_total_chunks = total_chunks - total_width` with checked
   subtraction (`BlockChunksExceedTotal` if `total_width > total_chunks`).
5. Add `previous_total_chunks` to `block_chunk_range.start` with checked
   addition. The result is the absolute ledger chunk offset.

The anchor verifier takes the transaction id the caller requested, a
`&TxInclusionProof`, and a `TxRootAnchor` with `block_hash`, `ledger_id`,
`tx_root`, and `total_chunks`. Every anchor field must come from the caller's
trusted block index. It first requires `txId` to equal the requested
transaction id. The anchor fixes the ledger. It then checks that the block hash
and ledger ID match the proof. It requires `leafIndex < leafCount`. Both values
come from the proof. Both are in the `u32` range. It opens `txPath` with the
anchor root, the proof position, count, transaction fields, and the trusted
geometry's chunk size to obtain `(block_chunk_range, total_width)`. It derives
`previous_total_chunks = total_chunks - total_width` with checked subtraction
and adds `previous_total_chunks` to `block_chunk_range.start`. The result is
the absolute ledger chunk offset.

The header-proof verifier takes the transaction id the caller requested, the
ledger the caller requested, a `&TxInclusionProof`, a `BlockHeaderProof`
(defined in [Block header proof](05-header-commitment.md#block-header-proof)),
the trusted block hash, and the configured geometry of the chain. The ledger
count (`other_data_ledger_hashes.len() + 1`) cannot exceed the protocol's
data-ledger count, and `ledger_position` must be within that count. The
verifier does these steps:

0. Require `proof.txId` to equal the requested transaction id. Require
   `proof.ledgerId` to equal the requested ledger. These two checks come before
   the block hash.
1. Require `proof.blockHash` to equal the trusted block hash.
2. Rebuild the data-ledger leaf from the proof's `ledgerId` and the header
   proof's `tx_root`, `total_chunks`, and `ledger_detail_hash`. Insert the leaf
   at `ledger_position`. Hash that data-ledger list with `chain`, `detail`, and
   `system_ledgers` to rebuild the block hash. Require it to equal the trusted
   block hash.
3. Open `txPath` against `tx_root` with the proof's `leafIndex`, `leafCount`,
   transaction fields, and the trusted geometry's chunk size to obtain
   `(block_chunk_range, total_width)`.
4. Derive `previous_total_chunks = total_chunks - total_width` with checked
   subtraction (`BlockChunksExceedTotal` if `total_width > total_chunks`). The
   absolute ledger chunk offset is `previous_total_chunks + start`, with
   checked addition.

The header-proof verifier checks no signature. It uses no keccak, no full
header, and no caller-supplied previous total. A version 1 block hash is the
hash of a signature, so a version 1 header has no block header proof.

On the anchor path and the header-proof path, `leafIndex` and `leafCount` are
safe hints. The count root binds `leafCount`, so another count cannot verify
against the trusted `tx_root`. `leafIndex` selects the opened leaf. Another
index either makes the path fail or opens another transaction entry, which
fails root verification because the entry binds `txId`. The anchor path stays
sound without a uniqueness rule: a second leaf for the same transaction would
contain the same true entry. Consensus block admission also ensures that one
transaction ID appears at most once in one ledger.
`SealedBlock::order_transactions` in `crates/types/src/block.rs` inserts every
transaction ID into `seen_in_ledger` and rejects a repeated ID. This rule gives
each transaction a unique position and makes every verification path return
the same result.

The result contains all bound transaction-entry fields, the proved block chunk
range, and the absolute ledger chunk offset `S` of the first chunk. The
transaction owns an absolute ledger offset `X` when `S <= X < S + W`. `W` is the
width of the block chunk range.

The node builds `txPath` again from the transaction headers in the selected
block ledger and encodes only the requested leaf's path. It checks the new root
against the signed block header. It does not read or unpack data chunks.

To prove that a transaction owns an absolute ledger offset `X`, verify the
receipt and require that `X.checked_sub(previous_total)` succeeds and the
result lies in the returned half-open range. Previous total 17 and range
`[1, 4)` own ledger offsets `[18, 21)`.

A receipt proves inclusion only. To prove data content, fetch the chunks in a
separate read and check each chunk against `dataRoot` with its data path.

## PoA

PoA validation uses the at-offset verifier. A start that is not the trusted
block-relative offset fails as an out-of-bounds chunk offset. It also rejects
an opened end above the trusted block total, and a last leaf whose end is not
that total. Those two comparisons are local bounds faults. The trusted block
total is the block ledger total minus the previous total.
