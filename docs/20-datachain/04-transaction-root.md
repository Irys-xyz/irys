# Ledger transaction root

Each data-ledger entry has a `tx_root`. The root commits to the ordered
transactions in that ledger entry. An empty ledger has `tx_root = 0x00...00`.

This format starts with a chain reset. The node does not migrate an old root.
The node does not accept an old root after the reset.

## Leaf value

The node uses `TX_ROOT_LEAF_TAG = 0x0D`. The shared tag table is in
`crates/data-tree/docs/spec.md` section 3.

For transaction `tx` in ledger `ledger_id`, the leaf value is:

```text
SHA-256(
  0x0D
  || be32(ledger_id)
  || tx.id[32]
  || data_tree_root[32]
  || be64(data_size)
  || prefix_hash[32]
  || be64(prefix_size)
  || u8(metadata_format)
)
```

The preimage is 118 bytes. The node hashes the preimage one time.
`ledger_id` is the ledger entry that holds the leaf. Thus, the Submit leaf and
the Publish leaf for one transaction are different. `prefix_hash` can leave
the protocol in a later change. It stays in this preimage until that change.

The leaf identifies the transaction, the inclusion ledger, the data tree, the
raw data size, and the prefix format. A receipt verifier can use block-header
data only. The verifier does not need a transaction-header lookup. The
verifier does not need a transaction-signature check. The gateway copies these
leaf bytes without a change.

## Tree and path

The node makes a noted tree as specified in
`crates/data-tree/docs/spec.md` section 12. The leaves have ledger transaction
order. Each leaf size is the raw `data_size`. The note is the cumulative raw
size. The note does not use chunk padding.

The noted tree does not accept a zero-size leaf. Structural transaction
validation rejects `data_size == 0` before the mempool or a block producer can
use the transaction.

A `tx_path` is `NotedTree::proof(leaf_index)`. A verifier gets `leaf_index`
and `leaf_count` from trusted block data. The verifier must not get either
value from the proof.

The verifier does these checks:

1. Call `validate_noted_path(tx_root, leaf_index, leaf_count, tx_path)`.
2. Require the returned value to equal `tx_root_leaf(ledger_id, owning_tx)`.
3. Require the returned `[start, end)` range to equal the transaction raw byte
   range in the ledger entry.
4. Require `end - start == data_size`.

PoA still selects the owning transaction from the chunk layout. It then maps
that transaction to its raw byte range. This rule keeps the existing mapping
from padded chunks to raw transaction bytes.

## Stored path binding

The V5 submodule record stores the data-tree root, the data commitment, the
claimed ledger root, the leaf value, `data_size`, `leaf_index`, and
`leaf_count`. It stores the 32-byte leaf value instead of the 118-byte leaf
input. This is the smaller form. It still lets the serve path check the root,
the position, the leaf value, and the range width. Every stored path is checked
against its claimed ledger root before the node serves its data-tree root.

## Shared vectors

The gateway vectors are in
`crates/types/vectors/tx_root_noted.json`. A unit test generates the same JSON
values and compares them with the file.
