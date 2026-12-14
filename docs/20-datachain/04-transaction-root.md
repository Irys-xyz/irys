# Ledger transaction root

Each data-ledger entry has a `tx_root`. The root commits to the ordered
transactions in that ledger entry. An empty ledger has `tx_root = 0x00...00`.

The node uses this format for every block, with no fork switch. This is safe
because no existing block has a non-empty data ledger: mainnet has only
commitment transactions. Before Fission is scheduled, the operational rule is
that no data transaction may reach a block. Once Fission is scheduled,
validation keeps data ledgers empty until activation. An empty ledger has the
same zero root in the old and the new format, so existing blocks still
validate.

## Transaction entry

The transaction-entry name is `irys/l1/tx-root/v1/tx-entry`. The node name
table is in `crates/data-tree/docs/spec.md` section 3.

For transaction `tx` in ledger `ledger_id`, the tx entry is:

```text
tagged_hash("irys/l1/tx-root/v1/tx-entry",
  be32(ledger_id)
  || tx.id[32]
  || data_tree_root[32]
  || be64(data_size)
  || be64(prefix_size)
  || u8(metadata_format)
)
```

The tagged-hash message is 85 bytes. `tagged_hash` is the BIP-340 construction
in the data-tree spec.
`ledger_id` is the ledger that holds the tx entry. Thus, the Submit tx entry
and the Publish tx entry for one transaction are different.

The tx entry identifies the transaction, the inclusion ledger, the data tree, the
raw data size, and the prefix format. A receipt verifier can use the receipt,
the signed block header, and the previous block's ledger total from a trusted
index. The verifier does not need a transaction-header lookup or a
transaction-signature check.

## Prefix commitment decision

The protocol removes `prefix_hash` from the data transaction header and from
all values that come from the header. The prefix is `data[0..prefix_size]`.
The data tree already commits to these bytes. The node did not check
`prefix_hash` against the data. Thus, this field was a second commitment from
the signer, and it could disagree with the data permanently.

The tx entry binds `data_tree_root`, `data_size`, and
`prefix_size`. A receipt can prove the prefix bytes with one segment range
proof. The proof starts at offset 0 and uses the data commitment. The verifier
only needs the receipt, the signed block header, and the previous block's
ledger total from a trusted index. It does not need a transaction header
lookup, a transaction signature check, or a second prefix commitment.

The node does not use a fork switch for this change, for the same reason as
the leaf format: no existing block includes a data transaction. The node
ignores an unknown `prefixHash` field in a JSON data transaction header. These
formats change in place. The current `DatabaseVersion` is V6. A database
written by an earlier build of this branch line that contains data transactions
is not supported and must be wiped. There is no migration.

## Tree and path

The node makes a noted tree as specified in
`crates/data-tree/docs/spec.md` section 13. The leaves have ledger transaction
order. Each leaf size is `ceil(data_size / chunk_size)`. The note is the
cumulative chunk count within the block ledger entry. Zero leaves give a root
of 32 zero bytes. The count wrapper is not applied.

The tree uses `irys/l1/tx-root/v1/leaf`, `irys/l1/tx-root/v1/node`, and
`irys/l1/tx-root/v1/count`. The Bundle V2 codec's root in the gateway uses its
own names, so its proofs do not verify as node `tx_root` proofs.

The noted tree does not accept a zero-size leaf. Structural transaction
validation rejects `data_size == 0` before the mempool or a block producer can
use the transaction.

A `tx_path` is `NotedTree::proof(leaf_index)`. A verifier gets `leaf_index`
and `leaf_count` from trusted block data. The verifier must not get either
value from the proof. The count root binds `leaf_count` into `tx_root`, so a
wrong count fails even when it gives the same proof shape.

The verifier does these checks:

1. Call `verify_tx_root_proof` with the trusted root, position, count, complete
   transaction entry, chain chunk size, and expected block chunk offset.
2. The function rebuilds `tx_entry_hash` from the complete `TxRootEntry` and
   requires the opened value to equal it.
3. The function requires
   `end - start == ceil(data_size / chunk_size)`.
4. The function requires the returned `[start, end)` range to equal the
   transaction chunk range in the block ledger entry.

PoA selects the owning transaction from the same chunk layout and requires the
opened range to equal that transaction's chunk range.

## Stored path binding

The V5 submodule record stores the inputs of one tx entry:

- `ledger_id`
- `tx_id`
- `data_tree_root`
- `data_size`
- `prefix_size`
- `metadata_format`

Their tx-entry message uses 85 bytes. The compact record also stores its flag
header. The record does not store `data_commitment`,
`tx_root`, the tx-entry value, `leaf_index`, or `leaf_count`.

When the node reads a stored `tx_path`, it first checks the path format. The
path length must be more than zero and must be a multiple of 40 bytes. The
first 40-byte step contains the 32-byte tree-leaf value and its 8-byte note.
The node builds the tx entry from all fields in the record. It requires this
value to equal the value in the first step. Thus, the check binds
`data_tree_root` and all other tx-entry inputs to the stored path.

This local check does not walk the path to a `tx_root`. It does not prove the
leaf position or the leaf count. PoA validation gets these values and the
`tx_root` from trusted block data. It checks the full path against that root.
The node derives `data_commitment` from `data_tree_root` and `data_size` with
the active consensus geometry.

## Shared vectors

The gateway vectors are in
`crates/types/vectors/tx_root_noted.json`. A unit test generates the same JSON
values and compares them with the file. The file includes one empty ledger.
Its root is 32 zero bytes and it has no proofs.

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
- `blockChunkOffset`: The transaction's first chunk in the block ledger entry,
  as a decimal JSON string.
- `previousTotalChunks`: The ledger `total_chunks` immediately before this
  block, as a decimal JSON string.
- `txPath`: The base64url, unpadded (no `=`), noted-tree proof.
- `bytes`: The optional base64url, unpadded (no `=`), bytes from data offset 0.
- `rangeProof`: The optional base64url, unpadded (no `=`), segment range proof
  for `bytes`.

`bytes` and `rangeProof` are both present or both absent. They are absent when
the requested length and `prefixSize` are both 0. The proof format proves
complete segments. Thus, the covered byte count can be larger than the
requested minimum. It is smaller than the requested minimum plus one segment.
The last data segment can be short.

The header verifier does these steps in this order:

1. Check the block-header signature. Check that `blockHash` equals the header
   block hash. The caller must also check that the header is on a chain that
   the caller trusts. Receipt verification does not check chain membership.
2. Find the header data-ledger entry with `ledgerId`. Find `txId` in its
   `txIds`. Require `leafIndex` and `leafCount` to equal the position and list
   length from the signed header.
3. Require `previousTotalChunks` to equal the previous block's ledger
   `total_chunks` from a trusted block index or another trusted chain anchor.
4. Call `verify_tx_root_proof` with the receipt fields, protocol chunk size,
   and `blockChunkOffset`. It opens the path with the trusted position and
   count, checks the transaction-entry value, checks that the width is
   `ceil(dataSize / chunk_size)`, and then checks the complete range against
   `blockChunkOffset`. Keep the proved block chunk range.
   The absolute ledger chunk offset is
   `previousTotalChunks + blockChunkOffset`, with checked addition. Require the
   proved absolute range to end at or before the current header's signed ledger
   `total_chunks`. If this is the last leaf, require the proved absolute range
   to end exactly at that signed `total_chunks` value.
5. Require `bytes` and `rangeProof` to be both present or both absent. Reject
   one without the other as `IncompleteDataProof`. If `prefixSize > 0`, reject
   absent proof bytes as `MissingPrefixBytes`. If the pair is present, compute
   `data_commitment(Geometry::MAINNET, dataRoot, dataSize)`. Mainnet and testnet
   use this protocol geometry: 256 KiB chunks and 64 segments per chunk. Call
   `verify_segment_range` with `first_segment = 0`. Require the covered byte
   count to be at least `prefixSize`.

The anchor verifier takes a `TxRootAnchor` with `block_hash`, `ledger_id`,
`tx_root`, `total_chunks`, and `previous_total_chunks`. Every field must come
from the caller's trusted block index. It checks that the block hash, ledger
ID, and previous total match the receipt. It then runs steps 3 through 5 with
the anchor root and totals and with the receipt's `leafIndex` and `leafCount`.
It requires `leafIndex < leafCount`; both values are in the `u32` range.

The receipt position and count are safe hints. The noted count root binds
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
range, the absolute ledger chunk offset, the prefix bytes, and all covered
bytes.

The node builds `txPath` again from the transaction headers in the selected
block ledger. It checks the new root against the signed block header. For the
data proof, it reads the unpacked covered chunks from storage modules or the
chunk cache. It uses each stored chunk proof. The
`segment_range_proof_from_chunk_proofs` helper selects the outside siblings
from the first and last chunk proofs. It builds the in-chunk boundary hashes
from the first and last chunk bytes. The helper output is byte-for-byte equal
to `DataTree::segment_range_proof`. The node returns `404` if a required chunk
is not stored.
