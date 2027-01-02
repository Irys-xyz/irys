# Block header commitment

This document defines the block hash and the block signature of a version 2
block header. A block hash is a small tree of tagged hashes. A reader that
trusts a block hash can check one part of the header with only the hashes of
the other parts.

The parent branch selects the header version. Genesis is always version 1. The
block that activates Fission is version 1 also. Each later block on that branch
is version 2. Version 1 does not change: its miner signs `keccak` of the RLP
signing preimage, and its block hash is `keccak(signature)`.

## Encoding

- `||` joins bytes. Integers are big-endian: `be32`, `be64`, `be256`.
- `tagged(tag, message)` is the BIP-340 tagged SHA-256 from the data-tree spec.
- `opt(x)` is `0x00 || zeros` for an absent value and `0x01 || x` for a present
  value. The zeros have the width of `x`. Thus, an absent value and a present
  zero have different bytes.
- `bytes(x) = tagged("irys/l1/header/v2/bytes", x)`.
- A list of hashes is the items one after the other, with no count. Each item
  has 32 bytes, so the length gives the count.
- A price is its inner amount as `be256`. A time is in milliseconds.
- Lists keep the order that they have in the header.

## Block hash

```text
block_hash = tagged("irys/l1/header/v2",
  chain || detail || system_ledgers || data_ledgers)

chain = tagged("irys/l1/header/v2/chain",
  be64(chain_id)
  || be64(height)
  || previous_block_hash[32]
  || be64(timestamp)
  || be256(cumulative_diff)
  || evm_block_hash[32]
  || miner_address[20])

detail = tagged("irys/l1/header/v2/detail", state || mining)

state = tagged("irys/l1/header/v2/state",
  be256(diff)
  || be256(previous_cumulative_diff)
  || be64(last_diff_timestamp)
  || last_epoch_hash[32]
  || reward_address[20]
  || be256(reward_amount)
  || be256(oracle_irys_price)
  || be256(ema_irys_price)
  || be256(treasury))

mining = tagged("irys/l1/header/v2/mining",
  solution_hash[32]
  || previous_solution_hash[32]
  || chunk_hash[32]
  || be32(poa.partition_chunk_offset)
  || poa.partition_hash[32]
  || opt(be32(poa.ledger_id))
  || opt(bytes(poa.tx_path))
  || opt(bytes(poa.data_path))
  || vdf.output[32]
  || be64(vdf.global_step_number)
  || vdf.seed[32]
  || vdf.next_seed[32]
  || vdf.prev_output[32]
  || bytes(vdf.last_step_checkpoints)
  || bytes(vdf.steps)
  || opt(be64(vdf.vdf_difficulty))
  || opt(be64(vdf.next_vdf_difficulty)))
```

`chain_id` comes from the consensus config of the reader. The header has no
such field, so a header of another chain has another hash.

### System ledgers

```text
system_ledger_i = tagged("irys/l1/header/v2/system-ledger",
  be32(ledger_id) || bytes(tx_ids))
system_ledgers = tagged("irys/l1/header/v2/system-ledgers",
  system_ledger_0 || system_ledger_1 || ...)
```

The hash reads the system ledgers in header order. Version 2 validation
requires `system_ledgers` in strictly ascending `ledger_id` order (no
duplicates).

### Data ledgers

```text
ledger_detail_i = tagged("irys/l1/header/v2/data-ledger-detail",
  opt(be64(expires))
  || opt(u8(required_proof_count))
  || bytes(tx_ids)
  || opt(proofs_hash))
data_ledger_i = tagged("irys/l1/header/v2/data-ledger",
  be32(ledger_id)
  || tx_root[32]
  || be64(total_chunks)
  || ledger_detail_i)
data_ledgers = tagged("irys/l1/header/v2/data-ledgers",
  data_ledger_0 || data_ledger_1 || ...)
```

### Ingress proofs

`proofs` has one group for each Publish transaction. The validator requires an
equal count.

```text
proof = u8(version)
  || signature[65]
  || be32(chunk_start)
  || be32(chunk_end)
  || ingress_root[32]
  || anchor[32]
group_hash = tagged("irys/l1/header/v2/ingress-proof-group",
  proof_0 || proof_1 || ...)
proofs_hash = tagged("irys/l1/header/v2/ingress-proofs",
  group_hash_0 || group_hash_1 || ...)
```

The version byte selects the length of one proof. Version 2 is 138 bytes.
A group is those proofs in order and has no length before each proof. A later
version must select its length from the version byte.

A signature is `be256(r) || be256(s) || u8(v)`. The hash stores `v` as 27 or
28. JSON carries the 65 bytes as base58; decoding canonicalizes parity to 27
or 28 (mapping `0`/`27` to 27, `1`/`28` to 28, EIP-155 values `v >= 35` via
`27 + ((v - 35) % 2)`, and rejecting invalid parity bytes such as 2). Local
storage encodes the same parity as 0 or 1 and rejects any other parity byte.

An external verifier must apply that same rule before it hashes. A block proof
omits the transaction ID, the data root, the data size and the chain ID.
`tx_ids`, `tx_root` and `chain` commit to these values.

### Fields that the hash does not cover

- `block_hash`: A hash cannot cover itself.
- `signature`: The miner signs the hash.
- `poa.chunk`: `chunk_hash` is the SHA-256 of the chunk, and `solution_hash`
  also commits to the chunk. A node can delete an old chunk and the header
  stays verifiable. A node must check a chunk against `chunk_hash` before it
  uses the chunk.

## Signature

```text
signature = sign_prehash(tagged("irys/l1/header/v2/signature", block_hash))
```

The signature is secp256k1 over that prehash. `r` and `s` are integers. `n`
is the secp256k1 group order. A valid signature has `1 <= r < n` and
`1 <= s <= floor(n/2)`.

A reader does these steps:

1. Calculate `block_hash` again from the header fields and the configured chain
   ID. Require it to equal the `block_hash` field.
2. Reject the signature when `r` or `s` is outside the range above. Leave a
   high `s` unchanged. Do not replace it with `n - s` and do not flip the
   parity bit. A recovery function that normalizes `s` before recovery accepts
   a signature this rule rejects.
3. Recover the signer from the prehash. Reject the header when recovery fails,
   or when the recovered address differs from `miner_address`.

The recovery byte of a version 2 header, and of each ingress proof in that
header, is 27 or 28. It leaves `r` and `s` unchanged.

## Canonical form

Validation rejects a version 2 header that has one of these values:

- A `poa.data_path` that is present and empty, or one PoA path without the
  other. (A 1-transaction block has a 0-byte Merkle sum tree `poa.tx_path`, so
  `Some(vec![])` is canonical for `poa.tx_path` whenever `poa.data_path` is
  present and non-empty.)
- `poa.ledger_id` without PoA paths. A capacity PoA names no ledger, also when
  its partition is in a data ledger.
- A `poa.chunk` on a capacity PoA. A capacity PoA has no ledger id, no paths,
  and no chunk. Validation rebuilds the entropy chunk and checks `chunk_hash`
  and `solution_hash` against those bytes.
  A data PoA carries both paths, the ledger id, and the packed chunk.
- PoA paths without `poa.ledger_id`.
- A system ledger entry with no transaction IDs. The header omits the entry.
- System ledgers that are not in strictly ascending `ledger_id` order (including
  duplicate ledger IDs).
- A value in `vdf_difficulty` or `next_vdf_difficulty`. No rule reads these
  fields yet; when a later fork activates dynamic VDF difficulty, both fields
  measure SHA-256 iterations per VDF step (matching `sha_1s_difficulty`). They
  keep their place in the hash, so that fork can permit values with no format
  change.
- A `timestamp` or `last_diff_timestamp` above `u64::MAX` milliseconds. Version
  2 commits to both as `be64`.

`Some(0)` is a usual value for `poa.ledger_id`, because the Publish ledger has
ID 0.

The Publish ledger carries `required_proof_count = Some(N)`, including when
the ledger has no transactions. `N` is the configured ingress-proof total at
the block timestamp, capped by `max(1, active stakes in the parent epoch)`.
Configuration requires that total to be greater than 0, and the cap keeps `N`
at least 1. A valid block does not use `Some(0)`. The encoding of `Some(0)`
still differs from the encoding of `None`. An empty Publish ledger has
`proofs = None`. A Publish ledger with transactions has one non-empty proof
group for each transaction ID. Every other ledger omits `required_proof_count`
and `proofs`.

Every version rejects a block with no VDF steps and a ledger total that
overflows `u64`.

A valid block uses one data-ledger list, in this order:

- Before the cascade hardfork: Publish (0), then Submit (1).
- After the cascade hardfork: Publish (0), Submit (1), OneYear (10), then
  ThirtyDay (20).

The parent epoch selects the list. The Publish ledger has `expires` unset.
System ledgers appear in strictly ascending `ledger_id` order, so each system
ledger id appears at most once.

Two version 2 headers with the same `block_hash` are the same block. A reader
uses the signature only to check the signer.

## Block header proof

`BlockHeaderProof` has the parts of the header that bind one data ledger to
the block hash:

- `ledger_position`: The position in the data ledger list, not the ledger ID.
- `total_chunks`, `tx_root` and `ledger_detail_hash` of that ledger.
- `other_data_ledger_hashes`: The hashes of the other data ledgers, in list order.
- `chain`, `detail` and `system_ledgers`.

[Ledger transaction root](04-transaction-root.md) gives the steps of the
receipt verifier, and `crates/data-tree/docs/spec.md` §15 records the
single-source-of-truth design decisions and constraints across the data tree,
`tx_root`, and receipt structures. A version 1 block hash is the hash of a
signature, so a version 1 header has no block header proof.

The proof binds the ledger to a block hash that consensus already trusts.
It does not bind the ledger to a standalone signature. A miner signature does
not prove the PoA, the VDF, or membership in the canonical chain.

## Shared vectors

`crates/types/vectors/header-commitment.json` contains headers with each inner
hash, the block hash and the signature digest.
`crates/types/tests/python/header_commitment_ref.py` is the independent
generator. Its `main` builds the headers and writes the JSON. It does not read
that file back. The Rust test reads the JSON. `--check` compares the generator
to the file and writes nothing.
