# Ledger transaction root

Each data-ledger entry has a `tx_root`. It commits to the ordered transactions
in that block ledger. An empty ledger has a root of 32 zero bytes.

The tree uses the RFC 9162 shape. Plain 32-byte siblings keep paths small. The
block validator rebuilds the root and the ledger total from the ordered
transaction list. This validation supplies the range-order guarantee that a
plain inclusion path does not supply by itself.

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
formats change in place. The current `DatabaseVersion` is V7. A V6 database
that contains data transactions is not supported and must be wiped. A V6
database with no data transaction is stamped V7. The header bytes are not
rewritten. The cache data tables and the ingress tables are cleared in the
same transaction as the V7 cache stamp, because rows keyed by the old data
commitment are not valid under V7.

## Tree and root

Let `N` be the transaction count. For each transaction in ledger order:

```text
width = ceil(data_size / chunk_size)
start = sum of all earlier widths
end = start + width

leaf = tagged_hash("irys/l1/tx-root/v2/leaf",
  entry || be64(start) || be64(end))
node = tagged_hash("irys/l1/tx-root/v2/node", left || right)
```

The builder rejects a zero chunk size, zero data size, a count above
`u32::MAX`, and an offset overflow. It combines leaves with the RFC 9162
shape. For a non-empty tree:

```text
tx_root = tagged_hash("irys/l1/tx-root/v2/count",
  inner_root || be32(N) || be64(block_total_chunks))
```

`block_total_chunks` is the sum of all widths. For `N == 0`, `tx_root` is 32
zero bytes and the node does not hash a count message. Block validation must
still recompute `total_chunks`; the zero root does not bind an empty block
total.

## Path format

A transaction path has this exact form:

```text
be64(start) || be64(block_total_chunks) || siblings
```

Siblings are 32-byte hashes in leaf-to-root order. The exact length is:

```text
16 + 32 * depth(leaf_index, N)
```

`leaf_index` and `N` are verifier inputs. They are not path fields. The
verifier derives every direction from only `(leaf_index, N)`.

The verifier checks the count and index, then the exact path length before it
hashes. It checks trusted geometry and uses overflow-safe ceiling division. It
derives `end = start + width`, requires `end <= block_total_chunks`, requires
the first leaf to start at 0, and requires the last leaf to end at the block
total. It then rebuilds the leaf, climbs the RFC 9162 path, applies the count
hash, and compares the trusted root. The at-offset form also requires `start`
to equal the trusted block-relative offset. Both forms return `[start, end)`
and the authenticated block total.

Geometry always comes from a trusted source. A proof does not select the
chunk size.

## Range guarantee

A plain path proves only one leaf and its bound `start` and `end`. It does not
prove that all ranges in a root from an unvalidated block are ordered and do
not overlap. Internal offset boundaries are not in the path.

Consensus block validation rebuilds the root from the ordered transaction
list. `[start, end)` is block-relative. Under that validated root, a
transaction owns absolute ledger offset `X` when `X.checked_sub(previous_total)`
succeeds and the result lies in `[start, end)`. Previous total 17 and range
`[1, 4)` own ledger offsets `[18, 21)`. A middle-leaf proof from an unvalidated
malformed root can hide an overlap or a gap in another leaf.

Ranges count chunks, not raw bytes. A path does not prove the raw byte offset
of a transaction in the block or the raw byte total of the block. Those values
need the `data_size` of every earlier transaction. The ledger allocates whole
chunks, so no consensus rule uses raw byte offsets.

No fraud proof for a malformed range layout is defined. One can be added
later without a tree-format change. Each leaf already binds its `start` and
`end`, and the count root binds `N` and `block_total_chunks`.

## Stored path binding

Plain one-leaf trees with the same width can have equal path bytes because a
path does not contain its leaf. A path store therefore uses this key:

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
`16 + 32*d` for some integer `d`. This local check binds the path record to
the transaction entry. It does not verify a root, position, or count. PoA
validation gets these values from trusted block data and checks the full path.
The node derives `data_commitment` from `data_root` and `data_size` with
the active consensus geometry.

The RocksDB storage-module index does not persist transaction paths. Its
`tx_path_hash` field stores the data-tree root for its existing lookup. This
meaning does not change.

## Shared vectors

`crates/data-tree/vectors/tx_root.json` contains roots and paths for 0, 1, 2,
3, 5, 8, and 100 entries. The generator uses the crate implementation. The
spec-only integration reference rebuilds each value from this document and
does not import the implementation.

## Transaction receipt

A `TxReceipt` proves that one data transaction is in one data ledger of one
block. It has two verification paths:

- The header path uses the receipt, a signed block header, and the previous
  ledger total from a trusted chain index. The caller must trust that the block
  is on its chain. A valid signature alone does not prove chain membership.
- The anchor path uses the receipt and the current and previous ledger values
  from a block index that the caller trusts, such as its own synced node. The
  receipt must not supply any anchor value.

Neither path needs a transaction header or checks a transaction signature.

Both paths take a geometry. The caller takes it from the consensus config of a
chain that the caller trusts. The receipt has no geometry field. The node that
served the receipt is not a source for the geometry.

The block signature covers the RLP signing preimage of the header. The header
version selects this preimage. A version 1 preimage contains `PoaData.chunk`
and `chunk_hash`. A version 2 preimage does not contain `PoaData.chunk`. It
contains `chunk_hash`, which is `SHA-256(poa.chunk)`, and `solution_hash`, which
also commits to the full chunk. Block validation must check that the chunk has
the signed `chunk_hash` before it uses the chunk.

Fission activates this change on each branch. The activation block E uses
version 1. Each child of E and each later block uses version 2. Validation gets
this state from the parent block's epoch snapshot. Block production uses the
same state.

Version 2 removes 256 KiB from the signing preimage. The block hash is
`keccak(signature)`. A receipt for a version 2 header does not need the PoA
chunk. It can use a header with `poa.chunk = None`. A receipt for a version 1
header needs the signed PoA chunk.

Version 2 is also a step toward pruning historical PoA chunks. With version 1,
a node that deletes the PoA chunk of a block cannot check that block's
signature or rebuild its hash, so it cannot verify or serve that header. With
version 2, the header stays verifiable without the chunk, and a chunk that is
fetched again later is checked against the signed `chunk_hash`. Version 1
blocks still need their chunks.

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
3. Subtract the trusted previous ledger total from the current header's signed
   ledger `total_chunks` with checked subtraction. The result is the trusted
   block total.
4. Open `txPath` with the trusted root, position, and count, and with the entry
   rebuilt from the receipt fields and the trusted geometry's chunk size.
   Require the path's block total to equal the trusted block total. The block
   chunk range comes from the bound start and the width
   `ceil(dataSize / chunk_size)`. It does not come from a receipt field.
5. Add the trusted previous ledger total to the range start. The result is the
   absolute ledger chunk offset.

The anchor verifier takes the transaction id the caller requested and a
`TxRootAnchor` with `block_hash`, `ledger_id`, `tx_root`, `total_chunks`, and
`previous_total_chunks`. Every anchor field must come from the caller's trusted
block index. It first requires `txId` to equal the requested transaction id.
The anchor fixes the ledger. It then checks that the block hash and ledger ID
match the receipt. It then runs steps 3 to 5 with the anchor root and totals
and with the receipt's `leafIndex` and `leafCount`.
It requires `leafIndex < leafCount`; both values are in the `u32` range.

The receipt position and count are safe hints. The count root binds
`leafCount`, so another count cannot verify against the trusted `tx_root`.
`leafIndex` selects the opened leaf. Another index either makes the path fail
or opens another transaction entry. That entry cannot equal this receipt's
entry because the entry binds `txId`. The anchor path stays sound without a
uniqueness rule: a second leaf for the same transaction would contain the same
true entry. Consensus block admission also ensures that one transaction ID
appears at most once in one ledger. `SealedBlock::order_transactions` in
`crates/types/src/block.rs` inserts every transaction ID into `seen_in_ledger`
and rejects a repeated ID. This rule gives each transaction a unique position
and makes both verification paths return the same result.

The result contains all bound transaction-entry fields, the proved block chunk
range, and the absolute ledger chunk offset.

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

PoA validation uses the at-offset verifier. It also requires the proved
block total to equal the trusted block ledger total minus the previous total.
