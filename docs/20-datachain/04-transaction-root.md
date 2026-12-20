# Ledger transaction root

Each data-ledger entry has a `tx_root`. It commits to the ordered transactions
in that block ledger. An empty ledger has a root of 32 zero bytes.

The tree is the noted tree from the data-tree spec. Each leaf note is the
cumulative exclusive chunk end. Each internal node carries the left child's
end as a pivot. The count root binds the transaction count. The block
validator still rebuilds the root and the ledger total from the ordered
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
rows use the old key. A valid V7 cache keeps its rows and its sweep cursor.
V8 reads the previous row layout and writes tagged rows.

## Tree and root

Let `N` be the transaction count. For each transaction in ledger order:

```text
width = ceil(data_size / chunk_size)
end = sum of widths through this transaction

leaf = tagged_hash("irys/l1/tx-root/v2/leaf", entry || be64(end))
node = tagged_hash("irys/l1/tx-root/v2/node",
  left || right || be64(pivot))
```

`pivot` is the left child's end. The builder rejects a zero chunk size, zero
data size, a count above `u32::MAX`, and an offset overflow. It combines
leaves with the RFC 9162 split. For a non-empty tree:

```text
tx_root = tagged_hash("irys/l1/tx-root/v2/count", inner_root || be32(N))
```

For `N == 0`, `tx_root` is 32 zero bytes and the node does not hash a count
message. Block validation must still recompute `total_chunks`. The zero root
does not bind an empty block total. For a non-empty tree, the root commits to
the final leaf's exclusive end (the block chunk total) through the tree, but the
count wrapper omits a separate total field, so a non-final path cannot
independently recover the block total; verifiers obtain the ledger span from
trusted block totals.

## Path format

A transaction path is leaf to root. The first step is the leaf:

```text
value[32] || be64(end)
```

Each later step is one sibling and its pivot:

```text
sibling[32] || be64(pivot)
```

Each step is 40 bytes. The exact length is:

```text
40 + 40 * depth(leaf_index, N)
```

That is 40 bytes times 1 to 33 steps. A one-leaf proof is 40 bytes. The
maximum depth is 32.

`leaf_index` and `N` are verifier inputs. They are not path fields. The
verifier derives every direction from only `(leaf_index, N)`. A pivot does
not select a direction.

The verifier checks the count and index, then the exact path length before it
hashes. It checks trusted geometry and uses overflow-safe ceiling division.
It opens `[start, end)` from the notes. It requires `end - start` to equal
`ceil(data_size / chunk_size)`. The at-offset form also requires `start` to
equal the trusted block-relative offset. Both forms return `[start, end)`.
They do not return a separate block total.

A receipt or a PoA check that knows the trusted block total
(`total_chunks - previous_total_chunks`) rejects an opened `end` above that
total. When the leaf is the last leaf, it also requires `end` to equal that
total.

Geometry always comes from a trusted source. A proof does not select the
chunk size.

## Range guarantee

A noted path proves one leaf and its half-open range. The pivot rules show
that the opened ranges under one root do not overlap and leave no gap between
a leaf and its siblings. `[start, end)` is block-relative. Under a validated
root, a transaction owns absolute ledger offset `X` when
`X.checked_sub(previous_total)` succeeds and the result lies in `[start, end)`.
Previous total 17 and range `[1, 4)` own ledger offsets `[18, 21)`.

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
40 bytes times 1 to 33 noted steps. This local check binds the path record to
the transaction entry. It does not walk the path to a root. The path does not
contain trusted directions. PoA validation gets the directions and the root
from the block data and checks the full path.
The node derives `data_commitment` from `data_root` and `data_size` with
the active consensus geometry.

The RocksDB storage-module index does not persist transaction paths. Its
`tx_path_hash` field stores the data-tree root for its existing lookup. This
meaning does not change.

## Shared vectors

`crates/data-tree/vectors/noted_tree.json` contains the noted-tree cases for
the node `tx_root` leaf, node, and count domains. The generator uses the crate
implementation. The spec-only integration reference rebuilds each value from
the data-tree spec and does not import the implementation.

## Transaction receipt

A `TxReceipt` proves that one data transaction is in one data ledger of one
block. It has three verification paths:

- The header path uses the receipt, a signed block header, and the previous
  ledger total from a trusted chain index. The caller must trust that the block
  is on its chain. A valid signature alone does not prove chain membership.
- The anchor path uses the receipt and the current and previous ledger values
  from a block index that the caller trusts, such as its own synced node. The
  receipt must not supply any anchor value.
- The header-opening path uses the receipt, a `ReceiptHeaderOpening`, a block
  hash that the caller trusts, and the previous ledger total from the caller.
  This path is for a version 2 block. It uses no signature and no full header.
  A missing predecessor ledger entry has cumulative total 0.

The header path, the anchor path, and the header-opening path require the
transaction id the caller requested. The header path and the header-opening
path also require the ledger the caller requested. The header-opening path
checks those two values before the block hash. A mismatch does not verify.
The anchor fixes the ledger, so that path takes only the requested
transaction id.

No path needs a transaction header or checks a transaction signature.

Each path takes a geometry. The caller takes it from the consensus config of a
chain that the caller trusts. The receipt has no geometry field. The node that
served the receipt is not a source for the geometry.

A version 1 block signature covers the RLP signing preimage of the header.
That preimage contains `PoaData.chunk` and `chunk_hash`. The version 1 block
hash is `keccak(signature)`. A receipt for a version 1 header needs the signed
PoA chunk.

[Version 2 block header commitment](05-header-commitment.md) defines the
version 2 block hash and the version 2 signature. A receipt for a version 2
header can use a header with `poa.chunk = None`. `chunk_hash` is
`SHA-256(poa.chunk)`, and `solution_hash` also commits to the full chunk. A
node must check the chunk against `chunk_hash` before it uses the chunk.

Fission activates version 2 on each branch. The activation block E uses
version 1. Each child of E and each later block uses version 2. Validation gets
this state from the parent block's epoch snapshot. Block production uses the
same state.

With version 1, the block hash is the keccak hash of the signature. A node
that deletes the PoA chunk can still rebuild that hash from the signature.
The missing chunk prevents authenticating the signed fields, because the
version 1 signature covers the chunk. With version 2, the header stays
verifiable without the chunk. A chunk that is fetched again later is checked
against `chunk_hash`.

The receipt has these fields:

- `blockHash`: The base58 block hash.
- `ledgerId`: The numeric data ledger ID.
- `txId`: The base58 transaction ID.
- `leafIndex`: The transaction position in the block ledger entry, as a JSON
  number in the `u32` range.
- `leafCount`: The transaction count in the block ledger entry, as a JSON
  number in the `u32` range.
- `dataRoot`: The base58 data-tree root.
- `dataSize`: The raw data size as a decimal JSON string.
- `prefixSize`: The prefix size as a decimal JSON string.
- `metadataFormat`: The metadata format as a JSON number.
- `txPath`: The base64url, unpadded (no `=`) path bytes described above.
- `status`: `final` or `pending`. The verifiers do not read this field. It is
  the serving node's view, not part of the proof. To decide finality, check
  the block against a chain that you trust.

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
   rebuilt from the receipt fields and the trusted geometry's chunk size. The
   opened range is `[start, end)`. A malformed path is reported before the
   subtraction in the next step. The block chunk range is the opened range.
   It does not come from a receipt field.
4. Subtract the trusted previous ledger total from the current header's signed
   ledger `total_chunks` with checked subtraction. A missing predecessor ledger
   entry has cumulative total 0. The result is the trusted block total. A
   current total below the previous total is `TotalChunksUnderflow`. Reject an
   `end` above the trusted block total (`PastLedgerTotal`). When this leaf is
   the last leaf, also require `end` to equal that total
   (`LastLeafTotalMismatch`).
5. Add the trusted previous ledger total to the range start. The result is the
   absolute ledger chunk offset.

The anchor verifier takes the transaction id the caller requested and a
`TxRootAnchor` with `block_hash`, `ledger_id`, `tx_root`, `total_chunks`, and
`previous_total_chunks`. Every anchor field must come from the caller's trusted
block index. A missing predecessor ledger entry has cumulative total 0. It
first requires `txId` to equal the requested transaction id. The anchor fixes
the ledger. It then checks that the block hash and ledger ID match the receipt.
It requires `leafIndex < leafCount`. Both values come from the receipt. Both
are in the `u32` range. It opens `txPath` with the anchor root, the receipt
position and count, the receipt fields, and the trusted geometry's chunk size.
A malformed path is reported before the subtraction. It subtracts
`previous_total_chunks` from `total_chunks` with checked subtraction. The
result is the trusted block total. It rejects an opened `end` above that
total. When this leaf is the last leaf, it also requires `end` to equal that
total. It adds `previous_total_chunks` to the range start. The result is the
absolute ledger chunk offset.

The header-opening verifier takes the transaction id the caller requested, the
ledger the caller requested, the receipt, a `ReceiptHeaderOpening`, the
trusted block hash, the previous ledger total from the caller, and the
configured geometry of the chain. The opening carries:

- `ledger_position`: the index of this ledger in the header list, not the
  ledger id.
- `total_chunks`, `tx_root`, and `ledger_detail_hash` of that ledger.
- `other_data_ledger_hashes`: the hashes of the other data ledgers, in list
  order, with this ledger removed.
- `chain`, `detail`, and `system_ledgers`.

The ledger count is the number of other hashes plus one. That count cannot
exceed the number of data ledgers the protocol defines. `ledger_position` must
be inside that count. The byte layout of each hash is in
[Version 2 block header commitment](05-header-commitment.md). The verifier does
these steps:

0. Require `receipt.txId` to equal the requested transaction id. Require
   `receipt.ledgerId` to equal the requested ledger. These two checks come
   before the block hash.
1. Require `receipt.blockHash` to equal the trusted block hash.
2. Rebuild the data-ledger leaf from the receipt's `ledgerId` and the opening's
   `tx_root`, `total_chunks`, and `ledger_detail_hash`. Insert the leaf at
   `ledger_position`. Hash that data-ledger list with `chain`, `detail`, and
   `system_ledgers` to rebuild the block hash. Require it to equal the trusted
   block hash.
3. Open `txPath` against `tx_root` with the receipt fields and the trusted
   geometry's chunk size. The opened range is `[start, end)`. A malformed
   path is reported before the subtraction.
4. Subtract the caller-supplied previous total from `total_chunks` with
   checked subtraction. A missing predecessor ledger entry has cumulative
   total 0. The result is the trusted block total. Reject an `end` above that
   total. When this leaf is the last leaf, also require `end` to equal that
   total. The absolute ledger chunk offset is the previous total plus `start`,
   with checked addition.

The opening verifier checks no signature. It uses no keccak and no full
header. The caller supplies the previous total. A version 1 block hash is the
hash of a signature, so a version 1 header has no opening.

On the anchor path and the opening path, the receipt position and count are
safe hints. The count root binds `leafCount`, so another count cannot verify
against the trusted `tx_root`. `leafIndex` selects the opened leaf. Another
index either makes the path fail or opens another transaction entry. That
entry cannot equal this receipt's entry because the entry binds `txId`. The
anchor path stays sound without a uniqueness rule: a second leaf for the same
transaction would contain the same true entry. Consensus block admission also
ensures that one transaction ID appears at most once in one ledger.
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
