# Data Tree v2 Specification — ratified, implemented by this crate

This is the only binding document for the data tree and this crate. Everything here is implemented by this crate.

Code in this crate cites a section of this file as "spec §N".

Data tree v2 replaces the v1 `data_root` tree for uploaded data. It drops offset notes, adds 4 KiB segment leaves inside each 256 KiB chunk, and binds size and geometry directly in the commitment. The signer-bound ingress tree in §12 commits one signer to the exact bytes of a chunk range and supports paired openings against both roots. The generic noted tree in §13 indexes leaves that have no fixed position. The node ledger `tx_root` uses that noted tree. §10 names the source of the printed values and of the shared vector files. §11 logs the data-tree decisions. §14 lists what each consumer of the v1 tree can do with this one.

Change this file in the same commit as the code that implements the change.

## 1. Summary

Chunks stay 256 KiB for storage and transfer. Segments of 4 KiB exist only inside the tree, for proofs. One tree gives chunk proofs, segment proofs and the size.

```
Example: 917,504 bytes = 3.5 chunks, so C = 4.

Commitment   data_commitment = tagged_hash("irys/l1/data-commitment/v1",
(binds data,                     data_root ‖ be64(size) ‖ be64(chunk_size) ‖ be64(segment_size))
 size and          |
 geometry)     data_root
                   /            \
Chunk tree node(L_0, L_1)  node(L_2, L_3)          same shape as v1; leaves are
             /      \         /      \             chunk leaves L_c = chunk_leaf(c, R_c)
           L_0     L_1      L_2     L_3
            |       |        |       |             L_c = tagged_hash("irys/l1/data-root/v1/chunk-leaf", be32(c) ‖ R_c)
            R0      R1       R2      R3            chunk roots
            /\      /\       /\      /\
Segment   64 leaves each (4 KiB)    32 real leaves (unpadded RFC 9162)
subtrees  [########][########][########][####]         # segment with data
Data      chunk 0   chunk 1   chunk 2   chunk 3
          256 KiB   256 KiB   256 KiB   128 KiB

A segment proof climbs both levels: be16(s), then depth(s, s_c) siblings in its
segment subtree, then its chunk path (the chunk index, the chunk root, and the
chunk-tree siblings). The climb does not read be16(s).
```

Read it from the bottom up: each chunk's 64 segments hash into a chunk root; each chunk root is hashed with its chunk index into a chunk leaf; the chunk leaves form the chunk tree, whose root is `data_root`; `data_commitment` joins that root with the size and the geometry. Every change, against v1 as it exists today:

| Area | v1 (today) | v2 |
| --- | --- | --- |
| Hash function `H` | SHA-256. Each leaf and node first hashes its parts, then hashes their concatenation (4 SHA-256 calls per node) | SHA-256, one call per leaf or node |
| Leaf | one chunk: `H(H(chunk) ‖ H(note))` | one 4 KiB segment: `tagged_hash("irys/l1/data-root/v1/segment-leaf", bytes)` |
| Node | `H(H(left) ‖ H(right) ‖ H(note))`, with a 32-byte offset note | `tagged_hash("irys/l1/data-root/v1/node", left ‖ right)`, no note |
| Domain separation | none: a leaf and a node differ only in how many parts they hash | BIP-340 tagged-hash names from the L1 registry (§3, §12, §13) |
| Tree shape | `build_layer`: pair nodes left to right, carry an unpaired node up a level | the same RFC 9162 shape at both levels: at the chunk level, and inside each chunk over its real segment leaves (up to 64 leaves, unpadded) |
| Position in a proof | read from the byte-offset notes | computed from the chunk index `c`, the chunk count `C`, and, inside a chunk, the segment index `s`; `c` is also hashed into the chunk leaf (§3). A single-segment proof repeats `s` as `be16(s)`. The verifier checks that value and does not climb from it |
| Proof contents | at each level, both children and a note (96 B), plus the leaf (64 B) | the chunk index and the chunk root (36 B), then at each chunk level only the sibling (32 B). A path therefore opens the chunk root with no chunk bytes |
| Proof order | root to leaf | leaf to root: each step is one hash, so the check starts at the leaf and climbs. |
| Chunk proof | 2,464 B at 5 TiB; 64 B for a one-chunk upload | 836 B at 5 TiB; 36 B for a one-chunk upload |
| Segment proof | none | 230 B (one chunk) to 1,030 B (5 TiB) |
| Size | implicit: the note of the rightmost leaf | a field of the commitment message, with the geometry. The size check takes `(G, data_commitment, data_root, data_size)` and no proof bytes. The bytes of the rightmost chunk, or of the rightmost data segment, with a verified proof also pin the size without a trusted size field (§9, size proof). A path with no bytes does not |
| Root | v1 `data_root` | `data_root` (over the data) and the data-commitment tagged hash |
| Sizes per root | many: txs can name one v1 `data_root` with different sizes | one: a `data_commitment` fixes its size and its geometry |
| Chunk identity key | `H(data_path)` | `chunk_key = tagged_hash("irys/l1/chunk-key/v1", data_commitment ‖ be32(c))` |
| Malleable proof bytes | 24 per node (unchecked note padding) | none |
| Builder memory at 5 TiB | every proof built up front: about 51 GB | chunk roots and internal nodes: about 1.3 GB |
| Hashing cost | baseline | +11% to hash a chunk, +3% to check a chunk with its proof (§8) |

**Why.**

| Goal | Change that gives it | Effect |
| --- | --- | --- |
| Smaller segment answers | segment leaves and segment proofs | an answer shrinks from a whole chunk plus its path (about 258 KiB) to segments plus paths (about 5 to 18 KB): less block space and gossip bandwidth |
| One size per commitment | the commitment covers data, size and geometry | removes parking that exists only to resolve a provisional size. The node can still park a chunk that arrives before its header. Two transactions can name one tree root with different sizes, but they have different commitments |
| Canonical proofs | proofs of the chunk index, the chunk root and sibling hashes, no notes | removes 24 malleable bytes per node; independent verifiers accept exactly the same proofs; proofs compare byte for byte |
| Correct chunk identity | `chunk_key` by position | identical chunks at different offsets no longer collide, as keys made from proof hashes would |
| Shorter chunk proofs | 32 B per level instead of 96 B | a chunk proof at 5 TiB drops from 2,464 B to 836 B |
| Domain separation | BIP-340 tagged-hash names | a leaf can never be read as a node or a commitment |
| Chunk root with no bytes | the chunk index and the chunk root inside the path | a holder of the path can prove `(c, R_c)` without the chunk bytes, and a bad path fails before any chunk is hashed |
| Size from one proof | the chunk index inside the chunk leaf | the bytes of the rightmost chunk or segment, with their proof, fix `n` against a bare `data_root`; a chunk proof of an inner chunk can no longer be shown at another index (§6, §9) |
| A standard to test against | the RFC 6962 and RFC 9162 tree, proof and check (§4) | SDKs and third parties implement a published algorithm; the shape equals today's `build_layer` |
| Lower builder memory | chunk roots and a node cache instead of every proof | about 51 GB down to about 1.3 GB at 5 TiB |

The price: about 11% more hashing per chunk and 3% per chunk check (§8).

## 2. Definitions

`H` is single SHA-256. `‖` is byte concatenation. `be64`, `be32` and `be16` are big-endian integers. Sizes are in bytes.

| Parameter | Mainnet and testnet | `testing()` | Rule |
| --- | --- | --- | --- |
| `chunk_size` | 262,144 | 32 | unchanged consensus field; `chunk_size ≥ 1`, and `chunk_size × MAX_CHUNK_COUNT < 2^64` (no `u64` overflow), checked at config load |
| `segment_size` | 4,096 | 8 | NEW consensus config field (in bytes): `segment_size ≥ 1`, `chunk_size % segment_size == 0`, and derived `SPC = chunk_size / segment_size` is a power of two in `1 ≤ SPC ≤ 256` (consumers may impose tighter rules), checked at config load |
| `segments_per_chunk` (SPC) | 64 | 4 | derived `chunk_size / segment_size` |
| `h` | 6 | 2 | `log2(SPC)`, the height of a full chunk subtree |

`G = (chunk_size, segment_size)`.

The tree is a general primitive. `MAX_CHUNK_COUNT = 2^32 − 1` is the largest
chunk count it encodes because `chunk_key` and `chunk_leaf` encode `c` as
`be32`. The maximum transaction size is a consumer admission rule, not part of
`G`; any bound tighter than `MAX_CHUNK_COUNT` belongs to the consumer.

| Name | Value |
| --- | --- |
| `data_root` | the root over the data only (`T` below). It has the name of the v1 root but not its value: v1 text says "v1 `data_root`" |
| `data_commitment` | tagged hash of `data_root ‖ be64(data_size) ‖ be64(chunk_size) ‖ be64(segment_size)`: the identity of a v2 upload. It binds the size and the geometry |

Each value has its own newtype in code, so a function signature rejects the wrong one; a deliberate conversion through raw bytes is a decode, not a proof.

A range `a .. b` is half-open `[a, b)`, a range `a ..= b` includes both ends, and a range `a ..` runs from `a` through the last element.

```
n = data_size, with 1 ≤ n ≤ MAX_CHUNK_COUNT × chunk_size
C                    = ceil(n / chunk_size)                  // chunk count, C ≥ 1
chunk_len(n, c)      = min(chunk_size, n − c × chunk_size)   // for c < C: 1 ..= chunk_size
seg_start(c, j)      = c × chunk_size + j × segment_size
segment_len(n, c, j) = 0                                 if seg_start(c, j) ≥ n
                     = min(segment_size, n − seg_start)  otherwise
```

- `c` is the chunk index in the upload (`TxChunkOffset`, `u32`), never a byte offset. `c < C ≤ MAX_CHUNK_COUNT` fits `u32`.
- `j` is the segment index in the chunk, `0 ≤ j < SPC`.
- Use checked arithmetic. `segment_len` must never subtract past zero: an unsigned `n − seg_start` wraps when the segment starts past the data.

## 3. Hashing

The tagged-hash construction is BIP-340:

```
tagged_hash(name, msg) = SHA-256(SHA-256(name) ‖ SHA-256(name) ‖ msg)
```

Each `SHA-256(name)` hashes only the ASCII bytes of `name`, with no terminator, length, or other prefix. `name` is lowercase ASCII with `/`-separated segments that each match `[a-z0-9-]+`. Segment 1 is `irys`. Segment 2 is the owner prefix: `l1` for the node or `bundle` for the Bundle V2 codec. The product follows the owner. The next segment is `v` plus decimal digits. One optional part name can follow the version. Thus, the form is `irys/<owner>/<product>/v<N>[/<part>]`. The node owns `irys/l1/`. The Bundle V2 codec owns `irys/bundle/`. A name is never reused once shipped on mainnet. A tag's version changes only when the bytes hashed under it change. Unchanged products keep their versions.

This table is the L1 data-tree name registry. The block header tags are in `docs/20-datachain/05-header-commitment.md`. `msg` excludes the 64-byte tagged-hash prefix.

| Name | `msg` layout and length | Use |
| --- | --- | --- |
| `irys/l1/data-root/v1/segment-leaf` | segment bytes, 0 to `segment_size` bytes | segment leaf at the exact byte length |
| `irys/l1/data-root/v1/node` | `left ‖ right` (64 B) | every internal node |
| `irys/l1/data-root/v1/chunk-leaf` | `be32(c) ‖ R_c` (36 B) | chunk-level leaf |
| `irys/l1/data-commitment/v1` | `data_root ‖ be64(data_size) ‖ be64(chunk_size) ‖ be64(segment_size)` (56 B) | identity of a v2 upload; not an internal tree node |
| `irys/l1/chunk-key/v1` | `data_commitment ‖ be32(c)` (36 B) | chunk identity key; not part of the tree |
| `irys/l1/ingress-root/v1/segment-leaf` | `signer[20] ‖ segment_bytes` (20 to `20 + segment_size` B) | signer-bound segment leaf |
| `irys/l1/ingress-root/v1/chunk-leaf` | `be32(c) ‖ R_c^(S)` (36 B) | absolute chunk index and signer-bound chunk root |
| `irys/l1/ingress-root/v1/node` | `left ‖ right` (64 B) | every internal ingress-tree node |
| `irys/l1/ingress-root/v1` | `range_root ‖ D ‖ signer[20] ‖ be32(chunk_start) ‖ be32(chunk_end)` (92 B) | final ingress root: range tree, commitment, signer and half-open range `[chunk_start, chunk_end)` (start inclusive, end exclusive) |
| `irys/l1/ingress-proof/v2/signature` | `be64(chain_id) ‖ tx_id[32] ‖ D[32] ‖ be32(chunk_start) ‖ be32(chunk_end) ‖ ingress_root[32] ‖ anchor[32]` (144 B) | signing digest of one ingress proof (§12.9). Not a tree node |
| `irys/l1/tx-root/v1/tx-entry` | `be32(ledger_id) ‖ tx.id[32] ‖ D[32] ‖ be64(data_size) ‖ be64(prefix_size) ‖ u8(metadata_format)` (85 B) | node ledger transaction entry |
| `irys/l1/tx-root/v1/leaf` | `value ‖ be64(width)` (40 B) | node `tx_root` Merkle sum leaf (§13) |
| `irys/l1/tx-root/v1/node` | `left_hash ‖ be64(left_width) ‖ right_hash ‖ be64(right_width)` (80 B) | node `tx_root` Merkle sum node (§13) |
| `irys/l1/tx-root/v1/count` | `inner_root ‖ be32(N)` (36 B when `N > 0`) | node `tx_root` count root (§13) |

```
leaf(bytes) = tagged_hash("irys/l1/data-root/v1/segment-leaf", bytes)
node(l, r) = tagged_hash("irys/l1/data-root/v1/node", l ‖ r)
chunk_key(D, c) = tagged_hash("irys/l1/chunk-key/v1", D ‖ be32(c))
chunk_leaf(c, R) = tagged_hash("irys/l1/data-root/v1/chunk-leaf", be32(c) ‖ R)
ingress_segment_leaf(S, bytes) = tagged_hash("irys/l1/ingress-root/v1/segment-leaf", S ‖ bytes)
ingress_chunk_leaf(c, R) = tagged_hash("irys/l1/ingress-root/v1/chunk-leaf", be32(c) ‖ R)
ingress_node(l, r) = tagged_hash("irys/l1/ingress-root/v1/node", l ‖ r)
data_commitment(G, T, n) = tagged_hash("irys/l1/data-commitment/v1",
    T ‖ be64(n) ‖ be64(chunk_size) ‖ be64(segment_size))
ingress_root(range_root, D, S, chunk_start, chunk_end) = tagged_hash("irys/l1/ingress-root/v1",
    range_root ‖ D ‖ S ‖ be32(chunk_start) ‖ be32(chunk_end))
ingress_proof_signing_digest(G, chain_id, tx_id, data_root, data_size,
    chunk_start, chunk_end, ingress_root, anchor) = tagged_hash(
    "irys/l1/ingress-proof/v2/signature",
    be64(chain_id) ‖ tx_id ‖ D ‖ be32(chunk_start) ‖ be32(chunk_end) ‖ ingress_root ‖ anchor)
    where D = data_commitment(G, data_root, data_size)
tx_entry(...) = tagged_hash("irys/l1/tx-root/v1/tx-entry",
    be32(ledger_id) ‖ tx.id ‖ D ‖ be64(data_size)
      ‖ be64(prefix_size) ‖ u8(metadata_format))
    where D = data_commitment(G, data_root, data_size)
```

Every message has fixed-width fields followed by at most one variable-length field, so it has one reading. The data-commitment message is 56 bytes. `Geometry::new` requires `chunk_size` and `segment_size` to be positive `u64` values with `chunk_size % segment_size == 0` and derived `SPC = chunk_size / segment_size` a power of two in `1..=256`, so no field truncates. The commitment binds its geometry. It does not authenticate geometry chosen by a consumer; the consumer gets geometry from a trusted source such as consensus configuration (§6).

A segment hashes at its exact length. No padding is hashed. A segment leaf does not include its index; the fixed shape gives the position (§9). A chunk leaf includes its index, so a chunk root shown at another index fails (§6, §9).

Tagged hashes are not domain-separated from untagged hashes over raw data, such as packed-chunk hashes, v1 Merkle hashes, VDF steps, block ids, and transaction ids. The untagged block ids in that list are version 1 headers. Never compare a tagged hash with an untagged raw-data hash. Every verifier rebuilds a leaf value from its complete named message. It never accepts an untyped 32-byte value as a leaf.

Implementation note: an implementation can hash `name` once, initialize a SHA-256 state with the repeated 64-byte tag hash, and clone that state for each message. This midstate cache is an optimization, not a protocol rule.

## 4. Tree

**Chunk subtree.** Every chunk builds an RFC 9162 pair-and-carry binary tree over only its `s = ceil(chunk_len / segment_size)` real segments (`1 ≤ s ≤ SPC`). Leaf `j` (`0 ≤ j < s`) is `leaf(segment j)` at its exact length, with no empty-leaf padding. For full chunks (`s == SPC`, a power of two), this is identical to a perfect binary tree of height `h`. For a partial last chunk with `s < SPC` real segments (including `s = 1`, where `R_c = leaf(segment 0)`), no empty leaves exist and no empty-sibling pin is needed. The chunk root `R_c` depends only on the chunk bytes. The same unpadded RFC 9162 shape is used in `IngressTree` (§12).

**Chunk level.** Each chunk root is wrapped with its index: `L_c = chunk_leaf(c, R_c)`. The `C` chunk leaves combine into one root with the same shape as today's v1 builder (`build_layer`): pair nodes left to right, and carry an unpaired last node up one level unchanged. Only the node hash changes, to `node()`. The chunk leaves are already hashes, so this level does not hash them again. Written recursively, the shape is:

```
L_c = chunk_leaf(c, R_c)                                  // c in 0 .. C
T(L[0..C]):
    if C == 1: return L[0]
    k = largest power of two < C
    return node(T(L[0..k]), T(L[k..C]))

data_root  = T(L_0 ..= L_{C−1})
data_commitment = tagged_hash("irys/l1/data-commitment/v1",
    data_root ‖ be64(data_size) ‖ be64(chunk_size) ‖ be64(segment_size))
```

**Why the commitment has its own name.** A commitment must not have the same hash form as an internal tree node. For an honest upload of `2^k` chunks, a party can name the commitment as a tree root without hash work and can open the chunks under that name. A store or an API that keeps tree roots and commitments together can then use one type as the other type. Separate tagged-hash names make the commitment and internal-node constructions different.

**Why this spec cites RFC 6962 and RFC 9162.** These two IETF documents specify the Merkle trees of Certificate Transparency, the public logs of TLS certificates. RFC 6962 (2013) is the original; RFC 9162 (2021) replaces it. Their tree has exactly the shape of v1's `build_layer` and of `T` above (checked for every `C` from 1 to 5,000). They also define the two algorithms this spec reuses at the chunk level:

- the **audit path**: how to build the proof for one leaf (RFC 6962 §2.1.1; `path()` below);
- the **inclusion check**: how to verify that proof from only the leaf's index and the leaf count (RFC 9162 §2.1.3.2; `climb()` in §5).

Reusing them gives SDKs and third parties a public, widely implemented reference to test against. This spec uses the same tree shape and supplies its own tagged leaf and node hashes.

One difference matters for anyone who takes code from an RFC library: use `chunk_leaf(c, R_c) = tagged_hash("irys/l1/data-root/v1/chunk-leaf", be32(c) ‖ R_c)` instead of the RFC leaf hash. The index is the leaf's position in the chunk level, counted from 0.

```
data_commitment for 3.5 chunks (917,504 bytes)

                 data_commitment = tagged_hash(data_root ‖ size ‖ geometry)
                           |
                       data_root
                      /         \
     node(L_0, L_1)   node(L_2, L_3)
        /      \         /      \
     L_0      L_1     L_2      L_3 = chunk_leaf(3, R3)
                                      |
                     R3: unpadded RFC 9162 tree over segments 0..=31
                         (s = 32 real segments; no empty leaves)
```

**Example: 3.5 chunks.** `data_size = 917,504`, so `C = 4`. Chunks 0 to 2 are full (`s = 64`). Chunk 3 holds `s = 32` real segments (`0..=31`), so `R_3` is the unpadded RFC 9162 tree over those 32 segments (height 5, no empty leaves). `L_c = chunk_leaf(c, R_c)` for `c` in `0 ..= 3`, and `T = node(node(L_0, L_1), node(L_2, L_3))`. Then `data_commitment = tagged_hash("irys/l1/data-commitment/v1", T ‖ be64(917504) ‖ be64(262144) ‖ be16(64))`.

**Non-power-of-two.** With `C = 5`, `T = node(node(node(L_0, L_1), node(L_2, L_3)), L_4)`. The chunk path for `c = 4` has one sibling. The chunk path for `c = 0` has three siblings.

**Building.** A streaming builder keeps a stack of at most `log2(C) + 1` subtree roots, plus the chunk roots. To serve proofs it caches every layer. Layer 0 stores the `C` chunk roots `R_c`, because a chunk path carries `R_c`. A chunk leaf is computed from its index and root each time the tree needs it: when a pair is joined, when an unpaired last leaf is carried up, when `C = 1` and the leaf is the root, and when a leaf is a sibling or a boundary hash. Layer `l > 0` stores nodes. Layer `l` stores `ceil(C / 2^l)` hashes, from the chunk roots (`l = 0`) through the single root. The stored count is `Σ_l ceil(C / 2^l)`, at most about `2C + log2(C)` hashes: 64 B per chunk in all (256 KiB per GiB). At 5 TiB that sum is 41,943,041 hashes, 1,342,177,312 bytes, about 1.3 GB. A carried node is copied into each layer it passes through, so a proof lookup is a plain index in that layer. `path()` below is the sibling list. An implementation reads the siblings from the node cache and does not recompute subtrees:

```
path(c, L[0..C]):                         // siblings of chunk c, leaf to root (RFC 6962 audit path)
    if C == 1: return []
    k = largest power of two < C
    if c < k: return path(c, L[0..k]) ++ [T(L[k..C])]
    else:     return path(c − k, L[k..C]) ++ [T(L[0..k])]
```

A caller that hashes chunk roots in parallel pushes `R_c`. The push index is the chunk index `c`.

- The chunk path is `be32(c) ‖ R_c ‖ path(c)`.
- A segment proof is `be16(j)`, then the `depth(j, s_c)` in-chunk siblings built from the chunk bytes over its `s_c` real segments, then the chunk path. The climb does not read `be16(j)`.
- A segment range proof rebuilds in-chunk boundary siblings over the real segment counts of the first and last covered chunks from the chunk bytes that the caller supplies. The tree does not store segment leaves.
- For `C = 1` the root is `L_0 = chunk_leaf(0, R_0)`, not `R_0`.
- `path` is empty when `C = 1`. The chunk path is not: it is `be32(0) ‖ R_0`. The sibling count is `depth(c, C)` (§5). Do not read the proof length from the streaming builder's stack: after the final merges, a stack height is not the height of the subtree it holds.

## 5. Proofs and verification

```
chunk path       = be32(c) ‖ R_c ‖ chunk siblings                            36 + 32 × depth(c, C)
segment proof    = be16(j) ‖ in-chunk siblings (d) ‖ chunk path              2 + 32 × depth(j, s_c) + 36 + 32 × depth(c, C)
chunk-range part = be32(a) ‖ R_a ‖ ... ‖ be32(z) ‖ R_z ‖ chunk-level boundary hashes of [a, z + 1)
range proof      = b(a) ‖ b(z) ‖ chunk-range part
```

`a` and `z` are the first and last covered chunks. `b(k)` is the list of in-chunk boundary hashes of chunk `k`. `b(z)` is absent when `a == z`. There are no other headers and no notes. Siblings and boundary hashes are leaf to root. Leaf to root is the default order for every proof in the protocol. Why the order changes from v1: a v1 proof holds both children of every node plus an offset note, so a verifier can check it from the root down. A v2 proof holds only the sibling at each level, so the check must start at the leaf and climb, because a parent's hash cannot be computed before the child's.

The verifier computes the exact length from `(data_size, c[, j])` and rejects any other length. It takes `c` and `j` from the caller. The index in a chunk path must equal the caller's `c`. The `be16(s)` in a single-segment proof must equal the caller's `j`, and it must be strictly below `s_c = ceil(chunk_len(data_size, c) / segment_size)`. A consumer that requests chunk `c` and segment `j` passes those indexes, never the ones it reads from the proof. Chunk-level direction bits come from `(c, C)`. In-chunk direction bits come from the checked `(c, j)`. Neither climb reads a direction from the proof.

```
depth(c, C):                              // chunk-level siblings in the proof of chunk c
    d = 0
    while C > 1:
        k = largest power of two < C
        if c < k: return d + 1 + log2(k)
        c = c − k; C = C − k; d = d + 1
    return d
```

`depth` is defined for `c < C`, and an implementation rejects any other input.

| `C` | `depth(c, C)` |
| --- | --- |
| 1 | 0 (the chunk path is `be32(0) ‖ R_0`) |
| 3 | `c` = 0, 1: 2; `c` = 2: 1 |
| 5 | `c` = 0 to 3: 3; `c` = 4: 1 |
| 4,096 (1 GiB) | 12 |
| 20,971,520 (5 TiB) | `c < 2^24`: 25; `c ≥ 2^24`: 23 |

```
rightmost_chunk(n)   = C − 1
rightmost_segment(n) = (C − 1, s_last − 1),  s_last = ceil(chunk_len(n, C − 1) / segment_size)
```

A size proof is the bytes of `rightmost_chunk(n)` with their chunk path, or the bytes of `rightmost_segment(n)` with their segment proof, where `n` is the size the verifier is checking. The verifier computes those indexes from `n`. It does not take them from the prover. A proof of any other chunk or segment is not a size proof (§9).

A path with no bytes is never a size proof. `verify_chunk_root` of the rightmost chunk fixes the chunk count `C`, and not the exact `n`: every `n` with the same `C` gives the same path. Only the byte length of the last chunk or segment separates those sizes. Example in mainnet geometry: the data is 300,000 bytes and the claimed size is 400,000. Both give `C = 2`, so the path of chunk 1 passes under the commitment derived from the false size. `verify_chunk` with the real bytes fails, because chunk 1 must then hold 137,856 bytes. v1 had the same limit: the rightmost v1 path carries the uploader's end-offset note, so it shows the claimed size, but only the bytes of the last chunk prove it. v2 takes `n` from the header instead of from the path.

| Proof | Content | Bytes |
| --- | --- | --- |
| Chunk path (`data_path`) | `be32(c) ‖ R_c`, then the chunk-level siblings | `36 + 32 × depth(c, C)` |
| Segment | `be16(j)`, then `d = depth(j, s_c)` in-chunk siblings (level 0 first, where `s_c = ceil(chunk_len(n, c) / segment_size)`), then the chunk path. The embedded index must equal the caller's `j`. The climb does not read it | `2 + 32 × depth(j, s_c) + 36 + 32 × depth(c, C)` |
| Chunk-range part | `be32(k) ‖ R_k` for each covered chunk in increasing index, then the chunk-level boundary hashes, level 0 first, left boundary before right boundary | `36 × (z − a + 1) + 32 × boundary(a, z + 1, C)` |
| Segment range | the in-chunk boundary hashes of the first covered chunk (over `s_a` real segments), those of the last covered chunk if it is another chunk (over `s_z` real segments), then the chunk-range part. A chunk between them is fully covered and has none | `32 × (boundary(a_c, b_c, s_c) for each end chunk)` + the chunk-range part |
| Multi-segment (`m` segments of one chunk) | `m` sets of `depth(j_i, s_c)` in-chunk siblings that share one chunk path. Those siblings have no `be16(j)` prefix. The verifier opens `R_c` once with the chunk path, then checks each segment against `R_c` (`verify_segment_in_chunk`). The full single-segment proof is `be16(j)`, those siblings, and the chunk path. How a multi-segment answer is framed (segment order, index rules, where the shared chunk path goes) belongs to the consumer that sends it | `32 × Σ_i depth(j_i, s_c) + 36 + 32 × depth(c, C)` |
| Size check | `(G, data_commitment, data_root, data_size)`; no proof bytes | none |

```
max = MAX_CHUNK_COUNT × chunk_size

verify_chunk_root(G, D, n, c, path) -> R_c:     // no chunk bytes; D: an anchored data_commitment (§6)
    require 1 ≤ n ≤ max; C = ceil(n / chunk_size); require c < C
    require len(path) == 36 + 32 × depth(c, C)
    require path[0 .. 4] == be32(c)
    R_c = path[4 .. 36]
    r = climb(chunk_leaf(c, R_c), c, C, path[36 ..])
    require data_commitment(G, r, n) == D
    return R_c

verify_chunk(G, D, n, c, bytes, path):
    require 1 ≤ n ≤ max; C = ceil(n / chunk_size); require c < C
    require len(bytes) == chunk_len(n, c)
    R_c = verify_chunk_root(G, D, n, c, path)    // before the chunk bytes are hashed
    require chunk_root(bytes) == R_c

verify_segment(G, D, n, c, j, bytes, proof):
    require 1 ≤ n ≤ max; C = ceil(n / chunk_size); require c < C
    s = ceil(chunk_len(n, c) / segment_size)
    require j < s                              // else the segment index is out of range
    require len(bytes) == segment_len(n, c, j)
    d = depth(j, s)
    require len(proof) == 2 + 32 × d + 36 + 32 × depth(c, C)
    embedded = integer(proof[0 .. 2])          // big-endian; be16(j)
    require embedded < s                       // else the segment index is out of range
    require embedded == j                      // else the proof is for another segment
    R_c = verify_chunk_root(G, D, n, c, proof[2 + 32 × d ..])
    verify_segment_in_chunk(G, R_c, n, c, j, bytes, proof[2 .. 2 + 32 × d])

verify_segment_in_chunk(G, R_c, n, c, j, bytes, siblings):    // R_c: a trusted chunk root of chunk c
    require 1 ≤ n ≤ max; require c < C
    s = ceil(chunk_len(n, c) / segment_size)
    require j < s
    require len(bytes) == segment_len(n, c, j)
    require len(siblings) == 32 × depth(j, s)
    r = climb(leaf(bytes), j, s, siblings)
    require r == R_c

climb(r, c, C, hashes):                   // RFC 9162 §2.1.3.2 inclusion walk, node() as the hash
    fn = c; sn = C − 1
    for p in hashes:
        require sn != 0                   // proof too long
        if fn is odd or fn == sn:
            r = node(p, r)
            while fn is even and fn != 0: fn = fn >> 1; sn = sn >> 1
        else:
            r = node(r, p)
        fn = fn >> 1; sn = sn >> 1
    require sn == 0                       // proof too short
    return r
```

`climb` is the RFC 9162 inclusion check (§4). From the index `c` and the count `C` alone it knows, at each level, whether the sibling is on the left or the right, and where an unpaired node was carried up a level. That is why a v2 proof needs no offset notes. v1 stores byte offsets in every node to find the way; v2 computes the way from `(c, C)`.

**What a chunk root proves.** `verify_chunk_root` proves that `R_c` is the value committed at index `c`. It does not prove that anyone holds the bytes, or that bytes of length `chunk_len(n, c)` with this root exist. A holder of the bytes who trusts `R_c` must check the exact `chunk_len(n, c)` before it compares `chunk_root(bytes)` with `R_c`: a shorter or longer body can match a committed root that no honest upload of size `n` has.

**Chunk range.** The chunk-range part proves the chunk roots of `a ..= z` with no chunk bytes. A node can serve it without unpacking a chunk.

```
verify_chunk_root_range(G, D, n, a, count, part) -> [R_a ..= R_z]:
    require 1 ≤ n ≤ max; C = ceil(n / chunk_size)
    require count ≥ 1; end = a + count (checked); require end ≤ C; z = end − 1
    require len(part) == 36 × count + 32 × boundary(a, end, C)      // checked arithmetic
    for i in 0 .. count: require part[36 × i .. 36 × i + 4] == be32(a + i)
    r = boundary climb of [chunk_leaf(a, R_a), ..., chunk_leaf(z, R_z)] with the remaining hashes
    require data_commitment(G, r, n) == D
    return the roots
```

For one chunk the part has the same bytes as the chunk path.

**Segment range proof.** `first_segment` is a `u64` global segment index:
`c * SPC + j`. A legal index fits because `c` is `u32` and `SPC <= 256`.
The proof covers `m >= 1` consecutive segments. Every covered segment must
hold at least one data byte. A range proof is never empty.

To generate the proof, the caller supplies the complete bytes of the first and
last covered chunks. Each slice must have exactly `chunk_len(n, c)` bytes, and
`chunk_root(bytes)` must equal the stored chunk root. These checks finish before
the generator builds a boundary hash. If the range is in one chunk, the caller
supplies that chunk twice and the two slices must be equal. A tree built from
prehashed chunk roots can generate the proof when the caller supplies these bytes.

The verifier takes `segment_count` (`m`) explicitly as an argument:
`verify_segment_range(G, D, n, first_segment, segment_count, bytes, proof)`.
Let `S = ceil(n / segment_size)`. The verifier requires `m >= 1` and
`first_segment + m <= S`, with checked addition, and requires:

```
len(bytes) = min(n, (first_segment + m) * segment_size)
             - first_segment * segment_size
```

The products use checked arithmetic. This equality requires `bytes` to have the
exact length of the requested `[first_segment, first_segment + m)` range. The
last segment can be short only when it is the last data segment.

Verification binds `bytes` to `first_segment`, `segment_count`, `G`, `n`, and
`D`. The caller must use an anchored `D` (§6).

For a half-open node interval `[a, b)` in a pair-and-carry tree with `N`
nodes at level 0, `boundary(a, b, N)` is the number of missing boundary
hashes. It is also the order in which the proof stores them:

```
boundary(a, b, N):
    count = 0
    while N > 1:
        if a is odd: append node a - 1; count += 1       // left boundary
        if b is odd and b < N: append node b; count += 1 // right boundary
        a = floor(a / 2)
        b = ceil(b / 2)
        N = ceil(N / 2)
    return count
```

Inside each covered chunk `c`, `[a_c, b_c)` is the local part of the global
range, and the chunk subtree uses its real segment count `N = s_c = ceil(chunk_len(n, c) / segment_size)`.
Only the first and the last covered chunk can be partly covered, so only they
have in-chunk boundary hashes. Those of the first chunk come first, then those
of the last chunk.

The verifier does these steps in order:

1. Check the range (`first_segment`, `segment_count`), the exact byte length, and the exact proof length, with checked arithmetic.
2. Run `verify_chunk_root_range` on the chunk-range part. A range with a bad part fails here, before any data byte is hashed.
3. For each covered chunk, hash the exact segment bytes, add the supplied boundary hashes in the specified order, rebuild the chunk root using RFC 9162 pair-and-carry over `s_c` real segments, and require it to equal `R_k` from the part.

At the chunk level, an unpaired last node is carried without a hash, as in the
RFC 9162 shape.

For `m = 1`, each in-chunk level has exactly the sibling of that segment. The
chunk-level walk has exactly the RFC audit path of that chunk. For one segment
that contains data, the range proof bytes are the single-segment proof without
the leading `be16(s)`. The segment verifier accepts `be16(j) ‖` those bytes at
the same location. Both verifiers reject a segment index at or after the
chunk's real segment count `s_c`, and the range verifier rejects empty bytes.

**Range proofs from stored chunk paths.** A range proof costs 36 bytes for each covered chunk and needs the path of each covered chunk, because the part proves each chunk root with no bytes. Two helpers build these proofs without a materialized data tree. `chunk_root_range_proof` takes the stored path of every covered chunk, and no bytes. `segment_range_proof_from_chunk_proofs` also takes the complete bytes of the first and last covered chunks. Because storage nodes index chunk-level paths rather than per-segment subtrees, building a sub-chunk (segment-level) proof can require fetching and unpacking the 1–2 partial boundary chunks to compute their missing in-chunk segment sibling hashes; chunk-aligned range proofs (`chunk_root_range_proof`) require no chunk bytes. Both require exactly one path per covered chunk, in increasing index, each with the exact length for its index. The caller has these paths, because each of them carries its `R_k`.

The helper copies `be32(k) ‖ R_k` from each path. It maps the siblings of the first and last paths to their chunk-tree levels, takes the left outside siblings from the first path and the right outside siblings from the last path, and writes them in the boundary order above. It then runs `verify_chunk_root_range` once on the result. The segment helper also requires the bytes of both end chunks to hash to their opened roots, and puts `b(a) ‖ b(z)` in front. The result is byte-for-byte equal to the proof from `DataTree` for the same range.

`segment_range_proof_from_chunk_range_part` takes that chunk-range part instead of one path per chunk. It runs `verify_chunk_root_range` on the part, requires the bytes of the first and last covered chunks to hash to the opened end roots, and prepends `b(a) ‖ b(z)` with the same writer. A one-chunk range passes the same chunk bytes as both ends. The caller does not need the path of any middle chunk. The bytes equal `DataTree::segment_range_proof`.

The leaf that `climb` starts from is `chunk_leaf(c, R_c)`. The index is hashed into that leaf and also drives the left/right steps. A path that climbs from the right chunk root under the wrong index fails at the index check, and would fail at the leaf without it.

- **Size check.** The inputs are `(G, data_commitment, data_root, data_size)`. There are no proof bytes. `verify_size` takes any `u64` `data_size` as input and does not range-check it. The check recomputes the data-commitment tagged hash. It fails unless `data_size` and the geometry are the committed ones.
- **Packed bytes:** unpack, then trim to `chunk_len` or `segment_len` before hashing.
- **Real segments only.** A chunk subtree has `s = ceil(chunk_len(n, c) / segment_size)` real segments; there are no empty padding leaves and no empty-sibling pin. Any segment index `j >= s` is rejected with `SegmentIndexOutOfRange`.
- **No chunk or segment proof is empty.** Each contains a chunk path, which is at least 36 bytes. For `C = 1` the chunk path is `be32(0) ‖ R_0`. A missing proof and a present proof differ in length, so a container does not have to tell an empty value from an absent one (§11 Q10).
- **Path lengths are never a multiple of 32.** A chunk path is 4 modulo 32. A single-segment proof is 6 modulo 32 (`be16(s)` plus a chunk path). A consumer can use that to refuse paths of the format that ended with a size witness, whose length was always a multiple of 32.

| Upload | `C` | Max depth | v1 chunk path | Chunk path | Segment proof | 4 segments of one chunk (option B) |
| --- | --- | --- | --- | --- | --- | --- |
| ≤ 1 chunk | 1 | 0 | 64 | **36** | 230 | 804 |
| 1 GiB | 4,096 | 12 | 1,216 | **420** | 614 | 1,188 |
| 5 TiB (max) | 20,971,520 | 25 | 2,464 | **836** (772 for `c ≥ 2^24`) | **1,030** (966 for `c ≥ 2^24`) | 1,604 |

All sizes are in bytes and exclude the segment and chunk bytes. The last column is option B (`4 × h` in-chunk siblings plus one chunk path).

## 6. Trust anchor rule

Verify chunks and segments only against an **anchored** `data_commitment`. A `data_commitment` is anchored when it is taken from a source the verifier already trusts, for example a signature-checked header, and never when a verifier re-derives it from an unauthenticated `(data_root, data_size)`. A commitment derived that way, under a chosen geometry, binds nothing. The attacker chooses the claimed size and the claimed chunk index. The claimed size may be smaller or larger than the size the tree was built for. The claimed index may differ from the honest index.

A signed header binds `data_root` and `data_size`. It does not bind the geometry. A consumer must get the geometry from a trusted source. For the node, this source is the consensus configuration. If the consumer chooses the geometry, a commitment derived from the signed root and size does not authenticate that geometry. A commitment that the verifier derives from its own wrong `G` rejects a path only when the wrong `G` changes the chunk count so that the length or the steps of the path change. When they stay equal, a path with no bytes passes under the wrong `G`. The bytes fail if their required length or their chunk root changes. Those two values do not always change. For the bytes `xyz`, geometries `(32, 4)` and `(64, 4)` give the same data root and the same path, and each accepts those bytes under the commitment derived from that root, that size, and its own geometry. An independently anchored commitment always binds the geometry: the same bytes fail against the commitment anchored under the other geometry (§3).

**Derive the commitment; do not sign it.** A consumer signs `data_root` and `data_size`, and derives `data_commitment` from them. It does not sign `data_commitment` next to a separate size field. A signed commitment has its size inside its message, but a separate size field is not checked against it: a verifier cannot read `n` out of a commitment without the root. A record can then name one commitment and a different size. Every proof of that record fails, because the verifier computes another commitment for the record's size. But the record shares its key (§7) with every honest record of the same data. Anything bound only to the commitment, for example a signature over the commitment, then also covers the divergent record, and the divergent size reaches state that is sized by the record (fees, ledger space). A derived commitment is consistent with the signed size by construction, so two records with different sizes always have different keys.

The bytes that pass are always honest bytes of that tree. They are never bytes from outside it. They are also at their honest chunk index. A single-segment proof starts with `be16(s)`, and that value must equal the requested segment index `j`. The original proof always fails at another requested segment index before the climb. Because the segment leaf has no index, equal segment bytes can still verify with the destination position's own proof; replacing only the `be16(s)` prefix suffices only when the sibling list also works for that destination position.

Under the same geometry, a chunk with its path for `(c, C)` passes `verify_chunk` as `(c', C')` against the re-derived commitment when, and only when, three checks hold. `c' = c`. The left/right step sequence of `(c, C')` equals that of `(c, C)` at every level. `chunk_len(n', c)` equals `chunk_len(n, c)`. The first check comes from the index in the chunk leaf: the leaf hash differs for another index. For the rightmost chunk, `c = C − 1`, the steps are all left and there are `popcount(C − 1)` of them; the same holds for `(c, C')` only when `C' = c + 1 = C`. Then `chunk_len(n', C − 1) = chunk_len(n, C − 1)` forces `n' = n`. A rightmost chunk with its path passes for no other size (§9). `verify_chunk_root` has no bytes and so only the first two checks: the rightmost path then fixes `C' = C`, and passes for every `n'` with that chunk count. A step is the side `path` and `climb` give the sibling at that level, left or right (§4, §5).

Under the same geometry, a segment proof passes as `(c', j)` against the re-derived commitment when four checks hold, and only after its `be16(j)` equals `j`. After the range and length checks pass, when a size claim moves `j`, the honest proof of the old index fails at that prefix check first. `c' = c`. The chunk-level left/right steps of `(c, C')` equal those of `(c, C)`. The in-chunk left/right steps of `(j, s')` equal those of `(j, s)`, where `s' = ceil(chunk_len(n', c) / segment_size)`. `segment_len(n', c, j)` equals `segment_len(n, c, j)`. When the claim is a size proof, `c = C' − 1` and `j = s' − 1` computed from `n'`, the in-chunk climb is all left steps of length `popcount(s' − 1)`, which fixes `s' = s`, and `segment_len(n', c, s − 1) = segment_len(n, c, s − 1)` forces `n' = n` (§9).

The data-commitment tagged hash for the claimed size equals the re-derived commitment, so the proof passes against it and fails against the anchored commitment.

Across geometries the commitment differs. Its message binds `chunk_size` and `segment_size` (§3), so the data-commitment tagged hash under `G'` is not the commitment under `G`. Equal steps and an equal `chunk_len` are not the accept rule under `G'`.

| Honest chunk with its path | Passes against the re-derived commitment as |
| --- | --- |
| `n = 128` (`C = 4`), chunk 0 | chunk 0 of `C' = 3` |
| `n = 96` (`C = 3`), chunk 2 | nothing else. As chunk 1 of `n' = 64` the index in its path is 2, not 1. With a 1 written there, `chunk_leaf(1, R_2) ≠ chunk_leaf(2, R_2)` |

Test geometry, full chunks, same geometry. Both proofs fail against the anchored commitment.

| Honest segment proof | Passes against the re-derived commitment as |
| --- | --- |
| `n = 56` (`C = 2`), chunk 1, segment 0, `chunk_len = 24` | segment 0 of chunk 1 for every `n'` in `49..=64` (`C' = 2`). `chunk_len(n', 1)` is 17 to 32. `n'` in `33..=48` does not pass |
| `n = 56` (`C = 2`), chunk 1, segment 2 (the rightmost data segment) | nothing else passes. `n'` in `57..=64` has `s' = 4`, so `depth(2, 4) = 2 ≠ depth(2, 3) = 1` and fails `InvalidProofLength`; `n'` in `49..=55` keeps `s' = 3` and `j = 2` but gives `segment_len` 1 to 7, not 8; `n'` in `33..=48` has `s' ≤ 2`, rejecting `j = 2` as out of range (and moving the rightmost segment to `j ≤ 1`, which fails the `be16(2)` prefix check). Every `n'` ≤ 32 or ≥ 65 fails because chunk 1 does not exist (`n'` ≤ 32), or the byte length, proof length, or chunk leaf differs (`n'` ≥ 65) |

Test geometry, same geometry. The last chunk holds three segments (`s = 3`). The anchored commitment rejects each of those claims whose size is not 56.

## 7. Chunk identity and keys

**Chunk identity.** A validated chunk is identified by `chunk_key(data_commitment, c)`, not by `H(data_path)`. Identical chunks at different indices of one upload (all-zero data is common) have one chunk root and different chunk leaves. A proof is not a name: identity is `chunk_key`, which also covers the commitment. The chunk leaf covers `(c, R_c)` only, so two uploads share a chunk leaf when they share a chunk at one index.

`chunk_key` is the chunk-key tagged hash of `data_commitment ‖ be32(c)`. The chunk leaf does not cover the commitment, so two uploads with the same chunk bytes at the same index have the same chunk leaf. Identity needs the commitment, which carries the size and the geometry. `chunk_key` keeps both.

**Keys.** Everything keyed by data uses `data_commitment`, never `data_root`. Two txs with the same `data_root` and different sizes then never share a key, so the multi-size state that v2 deletes cannot come back. `data_commitment` and `chunk_key` bind the geometry. Two geometries that split the same bytes do not share a key. A change of `chunk_size` or `segment_size` does not alias those keys, so that change needs no reset and no re-key.

## 8. Cost

v2 adds about 11% to hashing a chunk (tx creation) and about 3% to verifying a chunk with its path. About 11% is this table's +10.6%. About 3% is this table's +2.70%. Both formats spend almost all their time hashing the chunk bytes once. v2 hashes them as 64 segments of 4 KiB instead of one 256 KiB input.

The timing model uses rates measured with `openssl speed -evp sha256 -bytes N` on one core of an Intel i9-13900HK with SHA-NI: 1.82 GB/s on 256 KiB inputs, 1.75 GB/s on 4,097-byte inputs, and about 0.15 µs per 65-byte input. The tagged implementation clones a cached 64-byte prefix state, then hashes a 4,096-byte segment message, a 64-byte node message, or a 50-byte data-commitment message. These messages need at most the same number of SHA-256 compression blocks as the measured one-byte-prefix inputs, so the table keeps those rates as a model. It is not a measurement of the tagged implementation. 1 GB is 10^9 bytes. v1 applies the small-hash rate to each 32-byte hash and each 96-byte hash: a v1 node is four hashes, three of 32 bytes and one of 96 bytes (§9).

Each time and each change has three significant figures. A change is the ratio or the difference of the unrounded sums. The verify rows include the commitment hash (§5).

| Operation | v1 | v2 | Change |
| --- | --- | --- | --- |
| Hash one chunk (build or verify) | 0.144 ms: one 262,144-byte hash | 0.159 ms: 64 tagged hashes of 4,096-byte messages + 63 nodes | +10.6% |
| Verify one chunk with its path at 5 TiB (depth 25) | 0.159 ms: chunk hash + 25 × 4 small hashes | 0.163 ms: chunk hashes + the chunk leaf + 25 nodes + the commitment | +2.70% |
| Build the tree of a 1 GiB upload, one core | 0.590 s: 4,096 × the unrounded chunk time | 0.652 s: 4,096 × the unrounded chunk time | +0.0625 s |
| Verify one segment proof at 5 TiB | — | 7.29 µs: one tagged hash of a 4,096-byte message + 33 small hashes | new |
| Builder memory, 1 GiB | every proof up front: 4.98 MB | chunk roots and nodes: 256 KiB | lower |
| Builder memory, 5 TiB | every proof up front: 50.9 GB | chunk roots and nodes: 1.34 GB, proofs on demand | lower |

The 33 small hashes are 6 in-chunk nodes, the chunk leaf, 25 climb nodes, and the commitment hash. `verify_chunk_root` is the last 27 of them, about 4.05 µs, and hashes no data. `verify_chunk` runs it before it hashes the chunk, so a bad path costs about 2.5% of a full check.

The build row counts the chunk hashing only. The chunk leaf adds one small hash per chunk while the tree is built: 4,096 × 0.15 µs = 0.614 ms per GiB, about 0.1% of that row. At 5 TiB that is 20,971,520 hashes, about 3.15 s of one core.

Memory uses the same three significant figures. 1 MB is 10^6 bytes and 1 GB is 10^9 bytes. v1 stores every proof at 64 + 96 × depth bytes. 1 GiB is 4,096 × 1,216 = 4,980,736 bytes, 4.98 MB. 5 TiB is 2^24 × 2,464 + 2^22 × 2,272 = 50,868,518,912 bytes, 50.9 GB. v2 stores the chunk roots and the nodes at 32 bytes each, and builds proofs on demand. 1 GiB uses the §4 bound of 64 bytes per chunk: 4,096 × 64 = 262,144 bytes, 256 KiB. 5 TiB is the §4 sum, 41,943,041 × 32 = 1,342,177,312 bytes, 1.34 GB.

Range proof generation does not add persistent tree memory. The caller supplies
the first and last covered chunk bytes. The generator hashes each supplied
chunk to check it against the stored chunk root, then rebuilds the required
in-chunk boundary subtrees. Verification hashes each covered segment once and
hashes the nodes that join the covered range and its boundary siblings.

- Chunk roots and chunk leaves are independent, so tree building parallelizes per chunk, as v1's leaf hashes do.
- A partial last chunk hashes only its `s` real segments (`1 ≤ s < SPC`), with no empty-segment padding.
- Other tx-creation steps (signing, upload) do not change.

## 9. Security properties

| Property | How it holds |
| --- | --- |
| Positional binding | The shape is a function of `(data_size, chunk_size, SPC)`. The verifier derives every direction bit from `(c, j)` and requires the exact proof length. Known attacks on RFC 6962-style proofs (an inner node shown as a leaf, or a proof checked against another leaf count) need a verifier that does not know the leaf count; here `C` is fixed before any hashing. A proof for position `i` shown as position `k` fails when the bytes differ. A chunk shown at another chunk index always fails: the chunk leaf hashes the index, so it fails at the leaf even when the bytes match. A single-segment proof starts with `be16(s)`, and that value must equal the requested `j`. The original proof always fails at another requested segment index before the climb. Because the segment leaf has no index, equal segment bytes can still verify with the destination position's own proof; replacing only the `be16(s)` prefix suffices only when the sibling list also works for that destination position. Identity is still `chunk_key` (§7) |
| Range offset and length binding | `first_segment` fixes the first leaf, every in-chunk direction, and every chunk index. The exact byte-length check fixes the derived segment count before hashing. The index in each `be32(k) ‖ R_k` item must equal the verifier's own index. Each shared boundary hash has one level, side, and subtree position from the deterministic boundary walk. Moving the range changes a direction, a `chunk_leaf` index, or the required boundary list. Extending or shortening the range changes the exact byte length, the boundary list, or both. A shared sibling cannot move with the range because its side and level are not encoded by the proof; the verifier derives them from the anchored start and count |
| Size and geometry binding | The verifier computes the data commitment from the climbed root, its own `data_size` and its own geometry, and compares it with an anchored commitment (§5, §6). A wrong size or geometry fails. The message is 56 bytes and every field is fixed width (`be64` across all three byte-size fields). `Geometry::new` validates `chunk_size` and `segment_size` as `u64`, so no field truncates |
| Domain separation | Distinct BIP-340 names and fixed-width messages (§3). A 64-byte segment equal to `l ‖ r` hashes under the segment-leaf name, never the node name. A data commitment does not have the internal-node hash form. A tagged value and an untagged raw-data hash are not separated and must never be compared. Key by the commitment, never the bare root (§7) |
| One hash per node | v1 hashes each part of a node first, then the concatenation (4 SHA-256 calls per node). v2 applies one tagged hash to `l ‖ r`. With the cached 64-byte name prefix, this uses the same SHA-256 block count as the former one-byte construction. The inner hashes add no security: `l` and `r` are already 32-byte hashes, and forging any proof still needs a SHA-256 collision at the first node where the honest and forged inputs differ (about 2^128 work). Fixed widths make `l ‖ r` readable only one way. Length extension does not apply: the tree has no secrets and every node message is fixed-width |
| No malleability | A chunk path is the chunk index, the chunk root, and the sibling hashes. A single-segment proof adds `be16(s)` in front of the in-chunk siblings and that path. Each index must equal the verifier's own index. The chunk root and the siblings are inputs of the climb. `be16(s)` is not. For a fixed `(data_commitment, G, data_size, c[, j])` the valid proof is unique up to SHA-256 collisions |
| Padding | Segments hash at their true length. `n` bytes and `n` bytes plus zeros differ in a leaf and in the size field of the commitment. Packed storage pads with entropy; verifiers trim before hashing |
| Identical data | Identity is `chunk_key`, never proof bytes (§7) |
| Denial of service | Length checks run before any hashing. The chunk path is checked before the chunk bytes are hashed. A range verifier computes the exact byte length and proof length, and checks the chunk-range part, before it hashes a segment. Work per proof is bounded by the covered segment count and the boundary hash count. |
| Determinism | Integers and bytes only, checked arithmetic, no map iteration order |
| Size proof | Let `T` be a `data_root` and `G` a geometry. Let `D(G, T, n)` be `data_commitment(G, T, n)`. A verifier that computes `C = ceil(n / chunk_size)` and `c = C − 1` from the `n` it checks, and accepts `verify_chunk(G, D(G, T, n), n, c, bytes, proof)`, has a size proof for `n`. So has one that computes `j = ceil(chunk_len(n, c) / segment_size) − 1` and accepts `verify_segment(G, D(G, T, n), n, c, j, bytes, proof)`. Two size proofs against one `T` for sizes `n'` and `n''` give `n' = n''` or a SHA-256 collision (binding). If `T` is the root the builder returns for bytes of size `n`, the honest proof of the rightmost chunk is a size proof for `n`, so every size proof against `T` is for `n` (correctness). The proof holds for `C = 1` (the climb is empty and `T` is the chunk leaf), a full last chunk, a last chunk that ends on a segment boundary, and one that ends mid-segment. A chunk with its path pins the tail: the byte-length check fixes `chunk_len(n, c)`, and `R_c` is the unpadded RFC 9162 root of its `s` exact-length real segment leaves. A segment proof pins it with three checks, after the range and length checks pass and `be16(j)` equals the claimed `j`: the chunk-level all-left climb fixes `C = c + 1`; the in-chunk all-left climb over `s` real segments fixes `s = j + 1` (since `j = s − 1` has `popcount(s − 1)` left siblings and no right siblings); and the exact-length leaf of the rightmost data segment fixes `segment_len(n, c, s − 1)` and therefore `n` (§6). A proof of any other chunk or segment is not a size proof: §6 lists what it still aliases. A path with no bytes is not a size proof: `verify_chunk_root` of the rightmost chunk fixes `C` only (§5) |
| Availability | Not proven by any root or by any path. A verified chunk root says what was committed, not that a party holds the bytes. A dishonest builder can commit to a tree with no preimage for some chunks or segments, though there are no unused empty-padding slots in a partial last chunk. |

## 10. Test vectors

The generator `examples/gen_vectors.rs` printed the values below. `tests/integration/spec_reference/` holds a Rust reference written from this spec only. It implements the plain BIP-340 formula without importing this crate and re-derives every printed value and generated shared vector. `tests/integration/spec_reference.rs` checks the crate against it. A third implementation, `tests/python/ingress_ref.py`, writes `ingress-independent.json` and checks the data commitments, chunk paths and range proofs of the generated files. `tests/python/ingress_proof_signature_ref.py` writes `ingress-proof-signature.json`. Proof order is leaf to root (§5).

- the streaming builder against the recursive definition for every `C` from 1 to 299;
- that every chunk proof and segment proof verifies, for every `data_size` from 1 to 199 in test geometry;
- these negative cases: wrong size with the same and with another `C`, `c ≥ C`, a proof one hash too long and too short, a flipped sibling bit, a zero-padded segment, a 64 B segment equal to `l ‖ r`, and an unanchored commitment;
- the depths 25 and 23 at the maximum size.

With the chunk leaf, the crate tests check those four items again, and also:

- for every `data_size` `n` from 1 to 199 in test geometry, no rightmost chunk proof and no rightmost data-segment proof for an `n' ≠ n` in `1 ..= 224` passes against the re-derived data commitment for `n'`. The candidates are every honest chunk proof and segment proof of `n`, at the indexes computed from `n'`, and the honest rightmost proofs of the `n'`-byte upload. This includes `C = 1` against `C' = 2` and `C = 2` against `C' = 1`, which fail at the leaf;
- for the §6 chunk rows, the `n = 96` chunk 2 proof fails as chunk 1 of `n' = 64`;
- the same checks over other geometries, `segments_per_chunk = 1` included.

Data is `b[i] = i mod 251`. Siblings are leaf to root.

```
leaf("")              8eb04a374f552f39db73c204512fe4846907d94d0390be3cfcd68e332983adf1
```

Test geometry (`chunk_size` 32, `segment_size` 8, SPC 4):

```
n    C  data_root                                                    data_commitment
1    1  dacd92381d3059c5e1bac21c5c590d40814fc6b500951721d132d2b23d9beda5  b3dc7000f18bfcbdb4015fc98d007afd0485fb45ab5fcd3a7b9c4a60240c3938
8    1  7168d45c5b4cfa6508c7b2daaddef6f7177595d814c3e287b0a0f120a3eb7e49  4b35c67f053ea1462f864e2520650db8ad2e30fe654fe41a388313903d043177
9    1  d764abb7a95898e804454fdcb65ff1024786055b3586c77e345baec0932543c3  a753f9297fb44782a28898579c774489c6964a6a4433b0cd80c9d0f83c89f68b
32   1  4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d  3d5e79e69e7b82acc71113713677abb731b36f885f163212b46b6ee967d13ccf
33   2  7a30db5bcdad151f8fb0d45628ad38e5cac50045d6ae4ced02756d9a934e6755  c31d361f742dfab9a699442ebadc8ea625d1b4f32299a0d210d4ab8578b6bbd3
112  4  a6f282feab927c626bb97531beaaff8fa33eaaf7ca42a0a0d2b33f5f96d3ae82  d99d15bae1ac66dfd7202f0030b47c67af1570d083107cf3d84ade67ddfcac2c
157  5  5dde742c538c840a0ed31633c454aa9a0a007b8d58d3109eb0cf099ba583a903  2409c70d2e4816f7eed822010e7fe45cad3a1b745e0170f85e373034a6a01589

For C = 1 the data_root is the chunk leaf chunk_leaf(0, R_0) (§4):
n = 1, chunk_leaf(0, R_0):
  dacd92381d3059c5e1bac21c5c590d40814fc6b500951721d132d2b23d9beda5
n = 32, chunk_leaf(0, R_0):
  4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d
n = 112, R_3 and chunk_leaf(3, R_3):
  3a80ace0b6eed49ab81fee246ab255f779fe50b84a86690febbd54734e7f6c7c
  0171795a70e762f8faf1d79ca15438c7846419c3f5611e240182b1c1279c953a

n = 112, chunk path c = 2 (be32(2), R_2, siblings):
  00000002
  7405ba8c3e47f4e6801ebe82f359b2ef77c686214b57faac553e185f5042edab
  0171795a70e762f8faf1d79ca15438c7846419c3f5611e240182b1c1279c953a
  8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934
n = 112, segment proof (c = 3, j = 1) (be16(1), 1 in-chunk sibling for s = 2, be32(3), R_3, chunk siblings):
  0001
  c1dceced98e1e13638fe98c89922d577e2f5ad926f608b2af90dbed4d6d5eb31
  00000003
  3a80ace0b6eed49ab81fee246ab255f779fe50b84a86690febbd54734e7f6c7c
  9f8c81ac3e91b44a65b87932edbc26a21bc24deb532401f53e58e4aaa7cd3972
  8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934
n = 112, chunk_key(c = 3):
  f7ed0873826db978b90a88f979612f1e9ef716daab6ed44e20ad653d2580fc4a
```

Mainnet geometry (`chunk_size` 262,144, `segment_size` 4,096, SPC 64):

```
n        C  data_root                                                    data_commitment
1        1  dacd92381d3059c5e1bac21c5c590d40814fc6b500951721d132d2b23d9beda5  ae300596b0587ad89d07caa496f952d7fce02c6c51b56bafcef07e2b427c78ad
4095     1  d2ca8e20e74b080cfec5dab1d520269af4bcbd85b777de33359aed64254b27dc  77e95b5084c5ca8cd038ad53a4b67f8f4949d23f4cd7cef4b7a2b750c288c1bf
4096     1  f55095c26b395c04fe3f93bf3ff648564770b0f3b787dc66f89d22f9eca1c2e3  4fcf1e2aeb67d7fa1cda95212349c46f3b9173464b0025e6eca3c7cdf2b48922
4097     1  a4d17438d154b815ff1f526f73ff67b5a03fc7670e1bedc8d23d2974b6869f16  b3225adc1c321b5cc67aece4d206ab80322b03cce29e0f7d81d114cfe8397a02
262143   1  c843ec0da8fa1c48315f51fdc55dae90e48a9663cbd879448bcc0648ba7f3d22  e520bb5496132f95e754e25137775387361c358bc9f1aeac6c12fd503a902e14
262144   1  d775a5ca8d6b94197bfa1217233194c3edbba1984c8571383947228a6fd0c3ef  54d3a260efd37b0d0bb2cebbc94c8e25d782a701967e0ac70dfe3b041ce08202
262145   2  2b44582c7a324f0af64da58a0745107bfa00e442bd984ff21e321180f15e6cf2  97923faf24873c2c01f8471f786081a08ccf141eccb6f62df402c3172376cba6
917504   4  4f8056329fd6acfddfe3b0d676dfacecac76ce3b6fca403e91f31993e932baa7  2f97c8bfd1d8b44ee5678f74c0bc0a6c4fb34985b697f9077820d12ae00bbdba
1310720  5  ce139d506bd3d9486a2bad5f5a3dd44465d6aa00a0ceabbef60e1deb4552b71c  cc50addb041222efae333fa097995f5a03d01275027f12b344c937e355c923b2
```

**Signer-bound ingress vectors.** These use signer `0x31` repeated 20 times, data `b[i] = i mod 251`, `n = chunk_size + 1`, and range `[0, 2)`. The final chunk is one byte and uses an unpadded single-segment subtree (`s = 1`, `R_1^(S) = ingress_segment_leaf(S, bytes)`). The naive RFC-shaped tree and `IngressTreeBuilder` both produce these values. `src/tests/ingress.rs` pins them.

| Geometry | final signer chunk root | range root | ingress root |
| --- | --- | --- | --- |
| testing (`chunk_size = 32`, `segment_size = 8`) | `6d7ccf1188a43614033654c5d85dc14a3cb51e02a53f802af151e9172584d180` | `d8af931f38902d949814b59cceb62bebfb7062e8e13ee60e851d2fd968ed468c` | `dccce71f8e10abac571363c36aa4e3cb3e820fb4fc8d14cd54c58dece80adb01` |
| mainnet (`chunk_size = 262144`, `segment_size = 4096`) | `53aaa06273b7a0539093d365fb76bf017b0544c3c215bf62d50b692385a83c89` | `4d388d8db80ce43984dccfc6a4f91e8135cfd06ed99a0bf87ec1d9489addae8b` | `4ce9516e2adbc5f3b644f94d71ae76ea4e1cae3f468007aabb4328d7b56be749` |

For both geometries:

```
ingress_segment_leaf(S, "segment") = d4a5d9c963c1b6512666f349874648ad2ddf99021caf54c4bb904e67f59c3002
```

**Full shared set.** The shared vector files under `crates/data-tree/vectors/` are generated by `examples/gen_vectors.rs` (`cargo run -p irys-data-tree --example gen_vectors -- <out_dir>`). `tests/integration/vectors.rs` checks them. These generated files are `chunk_proofs.json`, `ingress.json`, `multi_segment.json`, `negative.json`, `noted_tree.json`, `primitives.json`, `roots_mainnet.json`, `roots_testing.json`, `segment_proofs.json`, `segment_range_negative.json`, and `segment_range_proofs.json`. `ingress-independent.json` is a separate implementation's signer-bound set. `tests/python/ingress_ref.py` writes all its output fields. That script uses the Python standard library only and is written from this spec only (§2–§5, §12). With `--check-data` it also checks `chunk_proofs.json`, `segment_proofs.json` and `segment_range_proofs.json` against its own data tree. It reads no crate source. CI does not run it. Run it again after a change to those hashes. `tests/integration/ingress_independent.rs` checks all 39 cases and both paired verifiers against the file. Do not regenerate the file with the crate. `ingress-proof-signature.json` is a separate implementation's signing-digest set. `tests/python/ingress_proof_signature_ref.py` writes the three cases from §3 and §12.9. That script uses the Python standard library only and reads no crate source. CI does not run it. `tests/integration/ingress_proof_signature.rs` checks the commitment and the digest. Do not regenerate the file with the crate.

| Group | Cases |
| --- | --- |
| Primitives | `leaf` of 0, 1, 4,095 and 4,096 B; `node`; `data_commitment` of one fixed root at sizes 1, 4,096, 262,144, 917,504, `2^40` and 5 TiB; `chunk_key` at `c` = 0, 1, `2^24`, and the printed `c` = 3; `chunk_leaf` at `(c, R)` = `(0, leaf(""))`, `(1, leaf([0]))`, `(2^24, leaf([0]))`, `(20,971,519, leaf([0]))`, and the printed `(3, R_3)` of `n = 112` |
| Roots, mainnet geometry | `data_size` 1; 4,095; 4,096; 4,097; 262,143; 262,144; 262,145; 524,288; 786,432; 917,504; 1,310,720; `C` = 8, 9, 16, 17; 1 GiB; 1 GiB + 1. Each with `i mod 251` bytes and with all-zero bytes. Output: chunk roots, chunk leaves, `data_root`, `data_commitment` |
| Roots, test geometry | `chunk_size` 32, SPC 4: `data_size` 1, 8, 9, 32, 33, 112, 157. Same output |
| Chunk proofs | every chunk for `C ≤ 17`; chunks 0, 2,047 and 4,095 of 1 GiB; `C = 5`, `c = 4` (one sibling); every chunk of the printed testing upload `n` = 112. `size_proof` is true for `rightmost_chunk(n)` (§5); every upload has that case |
| Signer-bound ingress | testing and mainnet geometry; `n = chunk_size + 1`; signer `0x31` repeated 20 times; range `[0, 2)`; output: data commitment, signer chunk roots, range root, and ingress root |
| Segment proofs | every real segment for `C ≤ 2`; for 917,504: `(3, 5)` and `(3, 31)` (last real segment); the partial segment `(0, 1)` of 4,097 B; the printed testing proof `(n = 112, c = 3, j = 1)`. `size_proof` is true for `rightmost_segment(n)` (§5); every upload under an honest commitment has that case |
| Segment range proofs | testing geometry, `n = 117`: one segment; a range inside one chunk; a range across a chunk boundary; one whole chunk; multiple chunks; the first segment; the last partial segment; and the whole data. The one-segment range proof is the single-segment proof without `be16(j)` |
| Multi-segment | option B. In one chunk, `m` = 1, 2, 4 and 64: each case is `m` segment proofs (the `depth(j_i, s_c)` in-chunk siblings each) and one shared chunk path. The full segment proof is `be16(j)`, those siblings, and the chunk path, including when `C = 1`. The stored siblings have no `be16(j)`. An adjacent pair in one chunk. A pair in two chunks, which is two chunk proofs |
| Negative | wrong `data_size` with the same `C` and with another `C`; `c ≥ C`; `j ≥ s_c`; proof one hash too long and too short; empty proof for `C > 1`; chunk length ±1; one flipped bit per sibling; a zero-padded segment; `data_size = 0`; a valid proof shown at another index with different bytes; a 64 B segment equal to `l ‖ r`; a commitment re-derived from an unauthenticated pair (§6); a chunk path and a segment proof with another chunk index, another chunk root, or with the chunk index removed (a chunk proof is then a multiple of 32; a segment proof is then 2 more than a multiple of 32); `n = 96` chunk 2 shown as chunk 1 of `n' = 64` against the re-derived commitment (§6); `size_proof_wrong_size`: for `n` in {1, 8, 9, 32, 33, 112, 157}, test geometry, the honest rightmost chunk proof and rightmost segment proof of the `n'`-byte upload against the re-derived commitment for `n'`, for `n' = n − 1`, `n + 1`, the nearest size with another `C`, and the nearest segment boundary with the same `C`; `chunk_root_as_leaf`: a one-chunk proof against a commitment built from `R_0` instead of `chunk_leaf(0, R_0)` |
| Noted tree | node `tx_root` domains `irys/l1/tx-root/v1/{leaf,node,count}`. Positive trees with 0, 1, 2, 3, 5, and 8 leaves; first, middle, and last proofs for each applicable non-empty shape (0-byte proof for `N = 1`). The empty tree root is 32 zero bytes and has no proof. Negative cases use a wrong leaf index, a wrong leaf count that changes the path length, a wrong count with the same path shape (`N = 3` against `N = 4`), zero sibling width, width overflow, one extra step, one missing step, `leaf_index >= leaf_count`, a non-zero root when the leaf count is 0, and a leaf count of `2^32` |

## 11. Decision log

The log is append-only. Each table keeps the order in which its rows were added. A new row goes at the end of that table. Dates are not re-sorted. A row is not reworded, except that terms removed from the protocol may be redacted. A superseded row gets a final `superseded YYYY-MM-DD: <one line>` annotation. This table binds the data tree.

**Decided — the data tree (binding).**

| Date | Decision |
| --- | --- |
| 2026-12-10 | Data tree geometry is only `(chunk_size, segments_per_chunk)`. The tree accepts up to `MAX_CHUNK_COUNT = 2^32 − 1`, the be32 chunk-index limit. Maximum transaction size remains a consumer admission rule, because lowering an admission cap must never make stored transactions unverifiable or unminable. |
| 2026-10-21 | Q1. Proof order is leaf to root, and leaf to root is the default order for every proof in the protocol. Compression is not a reason to pick an order: the measured gap comes from where the constant row bytes sit, not from the order (Appendix A.1) |
| 2026-10-21 | Q2. A multi-segment answer is independent segment proofs that share one chunk proof. superseded 2026-12-08: one boundary proof now covers a consecutive segment range. |
| 2026-10-21 | Q5. The size witness covers `data_size` only. Geometry is already on the consensus surface a client needs before it can verify, so the commitment does not repeat it. superseded 2026-10-22: the size witness now binds the geometry. |
| 2026-10-21 | Q10. Every proof ends with `size_witness(n)`, leaf to root, so the witness is the last hash. A chunk proof is the chunk-level siblings then the witness: `32 × (depth(c, C) + 1)` bytes, and for `C = 1` it is `[size_witness(n)]`. A segment proof is the `h` in-chunk siblings then that chunk proof. Plain concatenation is the full segment proof in every case, including one chunk. The verifier checks the length, requires the last hash to equal `size_witness` computed from the `data_size` it is checking, and does not climb until that matches. It then climbs the siblings and requires `node(root, size_witness(n))` to equal the commitment. A sibling-only proof of a one-leaf tree is empty, and containers that store or sign proofs confuse empty with missing: a header binding with empty lists becomes absent, nested inner proofs are skipped when empty, and `ChunkWithProof.proof` defaults to empty. Witness-last costs 32 B per proof on the wire. In a storage-module row the witness is the same for every chunk of an upload, so LZ4 shares it. Rejected: leaf-first for every proof, which adds 32 B per proof and per storage row, and the leaf differs per row so LZ4 cannot share it; and a leaf only when the proof would otherwise be empty, which is a special-case branch. superseded 2026-12-08: the commitment has its own domain and the witness binds geometry. superseded 2026-12-17: the commitment binds the size and the geometry directly and no proof carries a witness. |
| 2026-10-19 | Initial one-byte domain registry and `segments_per_chunk ≤ 256`. superseded 2026-12-14: tagged hash names replace the one-byte registry. |
| 2026-10-18 | Chunk identity is `chunk_key(data_commitment, c)` |
| 2026-10-18 | `segments_per_chunk` is a validated consensus config field (64 on mainnet and testnet, 4 in `testing()`) |
| 2026-10-18 | Names: `data_tree_root`, `size_witness`, `data_commitment`; `data_root` means v1 only; a newtype per value. superseded 2026-12-17: `size_witness` is retired. |
| 2026-10-18 | Witness layout: `data_commitment = node(data_root, size_witness)`, the size witness as the root's right child. superseded 2026-12-08: the commitment uses its own domain. |
| 2026-10-22 | A segment proof pins each in-chunk sibling whose subtree lies entirely past the data to `empty(ℓ)` (§5). The subtree starts at `start = ((j >> ℓ) ^ 1) << ℓ`. It is pinned when `start ≥ ceil(chunk_len(n, c) / segment_size)`. Those indexes follow from `(n, c, j)` before the climb. Honest proofs already carry `empty(ℓ)` there. Without the pin, a last chunk can put another hash in that position: every data segment of the chunk verifies, and no bytes pass `verify_chunk`. Segment proofs would then miss a chunk with no preimage. superseded 2026-12-22: partial last chunks use an unpadded RFC 9162 tree over real segments only; empty leaves and the empty-sibling pin are removed. |
| 2026-10-22 | The size witness binds size and geometry. The name stays `size_witness`. Its message is `be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk)` (18 B). Every field is fixed width, so distinct `(data_size, chunk_size, segments_per_chunk)` give distinct messages. A commitment and a `chunk_key` are specific to one geometry. Two geometries that split the same bytes do not share a key. A change of `chunk_size` or `segments_per_chunk` does not alias those keys, so that change needs no reset and no re-key. Geometry stays on the consensus surface a client already has. The witness repeats it, so a commitment describes its own geometry. Supersedes Q5. superseded 2026-12-08: the commitment no longer uses the internal-node formula. superseded 2026-12-17: the commitment binds the size and the geometry directly and no proof carries a witness. |
| 2026-10-22 | The empty-sibling pin does not fail every data segment of a malformed last chunk. It applies only to a sibling whose subtree lies entirely past the data (§5). A bad hash in an empty leaf of a mixed sibling is not opened. Other data segments of that chunk still verify. Test geometry, `n = 20`, SPC 4: segments 0 and 1 verify, and segments 2 and 3 fail. The rightmost data segment's path meets every empty leaf, for every power-of-two `segments_per_chunk` in `1..=256` and every data-segment count, so that proof fails. `verify_chunk` fails for every byte string of length `chunk_len`. Rejecting the mixed sibling would reject an honest proof. The 2026-10-22 empty-sibling row's "every data segment verifies" is the tree with the pin removed. It is not the result of this check. superseded 2026-12-22: partial last chunks use an unpadded RFC 9162 tree over real segments only; empty leaves and the empty-sibling pin are removed. |
| 2026-10-22 | Size-witness formula. The witness in Q10 is `size_witness(G, n)`. See the row that supersedes Q5. The verifier computes it from `G` and `n`. It checks the derived data commitment. Q10's witness-last rule stays. superseded 2026-12-08: the derived commitment uses its own domain. superseded 2026-12-17: the commitment binds the size and the geometry directly and no proof carries a witness. |
| 2026-10-28 | The chunk-level leaf is the chunk-leaf tagged hash of `be32(c) ‖ R_c`. The chunk root `R_c` keeps its meaning and the chunk level keeps its shape. A proof has the same length and layout. Its chunk-level sibling hashes change; its in-chunk siblings and size witness do not. The verifier hashes the chunk root with its index before the chunk-level climb. A chunk root shown at another index fails at the leaf. A verified proof of the rightmost chunk, or of the rightmost data segment, is a size proof: no other `n` passes against that root (§9). `chunk_key` stays over the commitment and the index: the chunk leaf does not cover the commitment. Considered and rejected: the index in every segment leaf, which costs SPC hashes of index bytes per chunk and pins nothing the chunk leaf does not; the chunk count in the chunk leaf, which the index and the all-left rightmost path already fix. superseded 2026-12-08: the commitment no longer uses the internal-node formula. superseded 2026-12-17: the commitment binds the size and the geometry directly and no proof carries a witness. |
| 2026-10-28 | A consumer signs `data_root` and `data_size` and derives `data_commitment` (§6). It does not sign the commitment beside a separate size. A separate size can disagree with the size inside the commitment, and a verifier cannot check it without the root. The divergent record shares the honest record's key, so state bound only to the commitment (a signature over it, a key-scoped row) also covers the divergent record, and the divergent size reaches size-scoped state. A derived commitment cannot disagree with the signed size. Considered and rejected: signing the commitment directly to bind the geometry in the signature. Neither form authenticates a geometry that the consumer chooses. The node gets the geometry from trusted consensus configuration. superseded 2026-12-17: the ingress proof signature signs D derived from the signed data_root, data_size and trusted G; D is never read from the wire |
| 2026-12-08 | A segment range proof stores only boundary siblings. It lists in-chunk boundaries for each covered chunk, then chunk-level boundaries, then the size witness. Within one level, the left boundary is first. This order lets the verifier consume hashes while it rebuilds the range from leaves to root. For one segment that contains data, each level has the same one sibling as the segment proof, so the proof bytes are identical. The segment verifier also accepts an empty segment in a valid chunk. The range verifier rejects an empty range and a first segment at or after the data-segment count. Considered and rejected: a recursive subtree order, which does not make the one-segment equality direct; and independent segment proofs, which repeat shared siblings. superseded 2026-12-17: the in-chunk hashes of both end chunks come first, then one chunk-range part with every covered chunk root. |
| 2026-12-08 | A noted tree is an index for leaves that have no fixed position. Each leaf has a positive size. Its note is its cumulative exclusive end. A proof opens the leaf value and proves the byte range of that leaf. The node ledger `tx_root` is the last v1 tree in the proof chain. It has no domain tags, it uses double hashing, and its proof walk ignores note bytes. The ledger `tx_root` will use the noted tree. The external gateway uses the same noted tree for its bundle root, so both repositories use the same format and vectors. superseded 2026-12-14: node and gateway trees use separate tagged domains and units. superseded 2026-12-15: the node `tx_root` does not use the noted tree. |
| 2026-12-08 | A noted proof gets every direction from `(leaf_index, leaf_count)` with the RFC 9162 walk. Pivots do not select directions. This rule matches the chunk-level climb, binds the leaf index and the tree shape, and permits one verifier design in the node and the gateway. |
| 2026-12-08 | `leaf_index` and `leaf_count` are verifier inputs, as they are for chunk proofs. A stored transaction path is kept for each chunk. If the path stored both values, each storage row would use 8 more bytes. A receipt carries both values beside the proof. The verifier checks them against the block transaction list. |
| 2026-12-08 | Noted-tree note checks are consistency checks. They do not select the path. The tree has no root wrapper and does not commit a separate total. The raw total is not in the block header. A receipt needs the proven range of its leaf. It does not need a total from the root. superseded 2026-12-11: the non-empty root binds the leaf count. |
| 2026-12-08 | The data commitment uses its own domain. It does not use the internal-node domain. A commitment that uses the node form can also be named as a tree root for an honest upload of `2^k` chunks. No hash work is necessary to name it, and its chunks open under that name. A store or an API that keeps tree roots and commitments together can then use one type as the other type. The distinct domain makes the two constructions different. Proof bytes do not change. Commitments, chunk keys, and values derived from them change. This rule supersedes the commitment formulas in the 2026-10-18 witness-layout row, Q10, the 2026-10-22 size-witness rows, and the 2026-10-28 chunk-leaf row. superseded 2026-12-14: tagged names replace the domain registry. superseded 2026-12-17: the commitment binds the size and the geometry directly and no proof carries a witness. |
| 2026-12-11 | A shared one-byte registry assigned the ledger, noted-tree, ingress-tree, and data-commitment domains. This row superseded the 2026-12-08 commitment-domain row. superseded 2026-12-14: tagged hash names replace the shared registry. |
| 2026-12-11 | The non-empty noted root applies the noted count-root domain to `inner_root ‖ be32(leaf_count)`. The verifier already has the leaf count, so this costs one hash and no proof bytes. It closes the shape ambiguity and lets the root alone fix the tree shape and count. Receipts remain valid if headers later drop the transaction id list. The root has no total-size witness. The last leaf's note proves the total, the raw total is not in the header, and a second total could disagree with the notes. This row supersedes the 2026-12-08 noted-tree note-checks row where that row says the tree has no root wrapper. superseded 2026-12-14: transaction receipts also anchor the prior signed ledger total. |
| 2026-12-11 | An empty noted tree has leaf count 0 and a root of 32 zero bytes. The count wrapper is not applied. An empty ledger uses this root, so the wrapper must not change it. A proof has no leaf to open, so every leaf index fails. |
| 2026-12-11 | The node and gateway codec use separate one-byte domain spaces. This row superseded the shared registry row. superseded 2026-12-14: product-owned tagged names replace both spaces. |
| 2026-12-14 | Noted-tree sizes are unit-agnostic. A node ledger `tx_root` leaf has size `ceil(data_size / chunk_size)`, so its notes are cumulative chunk counts within the block ledger entry. The gateway bundle root continues to use byte sizes. A node proof now gives the transaction's block chunk range directly. Adding the previous block's ledger `total_chunks` to the proved start gives the absolute ledger chunk offset. This row supersedes the 2026-12-08 noted-tree row where it makes the node `tx_root` notes raw byte sizes. superseded 2026-12-15 for the node `tx_root`. |
| 2026-12-14 | The node replaces every one-byte domain registry with BIP-340 tagged hashes. Names are self-describing, need no numeric allocation, avoid cross-team registry collisions through the `irys/l1/` and `irys/bundle/` ownership prefixes, and carry message-layout versions. The construction is widely known. A cached 64-byte name prefix keeps the same SHA-256 block count as the former byte prefix. This row supersedes every one-byte registry row. |
| 2026-12-14 | A hash name states the exact value it produces. Per-root tree names separate the node `tx_root` and Bundle V2 roots at the tree level. The product version follows the product name. All parts of one product share that version and change together. A change bumps only that product. This keeps one product's parts in step and does not re-key unchanged products. This matters for long-lived identities such as data commitments and chunk keys. superseded 2026-12-18: a tag's version changes only when the bytes hashed under it change. |
| 2026-12-14 | The ingress tree uses `irys/l1/ingress-root/v1/node` for every internal node, every empty subtree, and the final range-root/witness node. Offset-annotated roots and proofs carry their tree domain in their Rust types, and each domain derives its entry value and width. Transaction entry is the name for the 85-byte value; leaf names refer only to tree leaves. superseded 2026-12-17: the final ingress root has its own name. superseded 2026-12-18: the inner ingress tags stay v1; the final ingress root and the data commitment stay v2. |
| 2026-12-14 | A transaction receipt carries `leaf_index` and `leaf_count`. Header verification requires both hints to equal the signed transaction-list position and count. A verifier that trusts its block index may instead use the receipt hints with the indexed `tx_root`, current ledger total, and previous ledger total. The count root binds `leaf_count`. Another `leaf_index` cannot authenticate this transaction because the transaction entry binds `tx_id`, and consensus rejects a repeated transaction ID in one ledger. This row supersedes the 2026-12-08 receipt-hint row where that row requires the block transaction list for every verification. |
| 2026-12-15 | The node ledger `tx_root` uses a plain RFC 9162 tree (§13.5), not the noted tree. Pivots let a verifier check that ranges do not overlap under a root that nobody validated. A node rebuilds `tx_root` and `total_chunks` from the transaction list, so pivots add nothing for a root from a validated block. A leaf binds the entry, `start` and `end`. The `end` value makes a wrong geometry fail when it changes the chunk count. The count root binds `N` and the block total, so each proof gives the total. Given up: non-overlap of two accepted proofs under a root from an unvalidated block, and a walk to a leaf by offset. The gateway bundle root keeps the noted tree. superseded 2026-12-20: the node `tx_root` uses the noted tree. |
| 2026-12-15 | Name: the v2 root is `data_root`, not `data_tree_root`. It is the common name, and the node builds no v1 data trees. `data_commitment` and the newtype per value stay |
| 2026-12-17 | The data commitment is `tagged_hash("irys/l1/data-commitment/v2", T ‖ be64(n) ‖ be64(chunk_size) ‖ be16(SPC))`. The size witness and its name are retired. The verifier always computed the witness from its own inputs, so the 32 bytes in each proof proved nothing. superseded 2026-12-23: normalized to /v1 before freeze. |
| 2026-12-17 | A chunk path is `be32(c) ‖ R_c ‖ siblings`. It opens the chunk root with no chunk bytes, as a v1 path opened the leaf hash, and it lets a verifier reject a bad path before it hashes 256 KiB. The index in the path must equal the caller's index and is never a source for it. Given up: the exact size from a path with no bytes. A chunk length inside the chunk leaf would restore it, but it changes every data root, and the bytes of the rightmost segment already give the size |
| 2026-12-17 | A range proof is `b(a) ‖ b(z) ‖ chunk-range part`. The part is one block of bytes that a node can serve without unpacking. A holder of the two end chunks puts the in-chunk hashes in front. A verifier checks the part before it hashes data. One segment still gives the segment proof bytes, and one chunk gives the chunk path bytes. superseded 2026-12-20 for the one-segment equality only: a single-segment proof starts with `be16(s)`, and a one-segment range proof does not. |
| 2026-12-17 | The ingress root is one tagged hash over `range_root ‖ D ‖ S ‖ be32(chunk_start) ‖ be32(chunk_count)`. The range witness and its name are retired. `D` already binds `n` and the geometry, and the range byte size follows from them. An ingress path carries `be32(c) ‖ R_c^(S)`, so it opens the signer chunk root with no bytes. superseded 2026-12-22 for the trailing range field: `be32(chunk_end)` replaces `be32(chunk_count)` (see 2026-12-22 row). |
| 2026-12-17 | An ingress proof is signed over `tagged_hash("irys/l1/ingress-proof/v2/signature", be64(chain_id) ‖ tx_id ‖ D ‖ be32(chunk_start) ‖ be32(chunk_end) ‖ ingress_root ‖ anchor)`. The message is 144 bytes. `D` is `data_commitment(G, data_root, data_size)` under trusted geometry. The message carries `D` in place of `data_root`, `data_size` and geometry. The proof on the wire carries no `D` and no geometry. The node proof id is `keccak256(digest ‖ signature[65])`. The RLP signing preimage is not used |
| 2026-12-18 | A tag's version changes only when the bytes hashed under it change. The ingress segment leaf, chunk leaf and node keep `irys/l1/ingress-root/v1/segment-leaf`, `irys/l1/ingress-root/v1/chunk-leaf` and `irys/l1/ingress-root/v1/node`. Their messages stay `signer ‖ bytes`, `be32(c) ‖ R` and `left ‖ right`. The final ingress root stays `irys/l1/ingress-root/v2` and the data commitment stays `irys/l1/data-commitment/v2`, because those messages changed. This row supersedes the 2026-12-14 name row where that row requires every part of one product to take a new version together. superseded 2026-12-23: normalized to /v1 before freeze. |
| 2026-12-20 | A single-segment proof is `be16(s) ‖` the `h` in-chunk siblings `‖` the chunk path. `s` is the segment index. The verifier requires that index to equal the caller's `j` and to be strictly below `segments_per_chunk`. An embedded index at or above that bound is out of range. Climb direction bits come from the checked `(c, j)`, never from the proof. The segment leaf hash does not include `s`. A one-segment range proof is that proof without `be16(s)`. An ingress segment path has no `be16(s)`. The paired data path is the single-segment proof. This row replaces only the one-segment equality in the 2026-12-17 range-proof row. The range layout in that row stays. superseded 2026-12-22 for in-chunk sibling count and upper bound: `depth(j, s)` siblings and `j < s` (see 2026-12-22 row). |
| 2026-12-20 | The node ledger `tx_root` uses `NotedTree<TxRootDomain>` (§13). The leaf, node, and count names stay `irys/l1/tx-root/v2/{leaf,node,count}`. Their messages are the noted layouts: `value ‖ be64(end)` (40 B), `left ‖ right ‖ be64(pivot)` (72 B), and `inner_root ‖ be32(N)` (36 B). Those plain v2 layouts never appeared in a block. No block has a data transaction, and an empty ledger root is 32 zero bytes in both formats. The tx-entry name and its 85-byte message do not change. The gateway bundle root stays on `irys/bundle/root/v1/*`. A receipt or a PoA check rejects an opened end above the trusted block total, `total_chunks - previous_total_chunks`. The last leaf must end on that total. The at-offset check rejects a start that is not the trusted offset. This row supersedes the 2026-12-15 plain-tree row. superseded 2026-12-22: `tx_root` uses the Merkle sum tree with subtree widths (see 2026-12-22 row). superseded 2026-12-23: normalized to /v1 before freeze. |
| 2026-12-22 | Partial last chunks in both `DataTree` (§4) and `IngressTree` (§12) use an unpadded RFC 9162 pair-and-carry tree over only their `s = ceil(chunk_len / segment_size)` real segments (`1 ≤ s ≤ SPC`). `empty(level)`, `ingress_empty(S, k)`, and the empty-sibling pin are removed. Single-segment proofs have `depth(j, s)` in-chunk siblings and segment-range boundaries use `boundary(a_c, b_c, s_c)`. This row supersedes the 2026-10-22 empty-sibling pin rows. |
| 2026-12-22 | The node ledger `tx_root` uses a zero-based Merkle sum `TxRootTree<TxRootDomain>` (§13) keeping tags `irys/l1/tx-root/v2/{leaf,node,count}`: leaf `value ‖ be64(width)` (40 B), node `left_hash ‖ be64(left_width) ‖ right_hash ‖ be64(right_width)` (80 B), and count root `inner_root ‖ be32(N)` (36 B when `N > 0`; 32 zero bytes when `N == 0`). Wire proofs carry only the `depth(leaf_index, N)` 40-byte sibling steps (0 bytes for a 1-tx block; no 40 B leaf step). Verification yields `(block_chunk_range, total_width)` directly: PoA checks `total_width` against the owning block's span, while receipt verifiers derive `previous_total_chunks = total_chunks - total_width` directly from `total_width` with no trusted previous total. This row supersedes the 2026-12-20 `tx_root` row. superseded 2026-12-23: normalized to /v1 before freeze. |
| 2026-12-22 | Unify `irys/l1/ingress-root/v2` range encoding to half-open `[chunk_start, chunk_end)` (start inclusive, end exclusive): `range_root ‖ D ‖ S ‖ be32(chunk_start) ‖ be32(chunk_end)` (92 B). This matches `irys/l1/ingress-proof/v2/signature` (§12.9) and the 138 B in-block record. The tag name stays `irys/l1/ingress-root/v2` because no mainnet/v2 block has used the prior preimage. This row supersedes the trailing `be32(chunk_count)` field of the 2026-12-17 ingress-root row. superseded 2026-12-23: normalized to /v1 before freeze. |
| 2026-12-23 | Normalize all 6 pre-release data-tree domain tags that had no shipped v1 wire predecessor (`irys/l1/data-commitment/v1`, `irys/l1/ingress-root/v1`, `irys/l1/tx-root/v1/{tx-entry,leaf,node,count}`) to `/v1`. Protocol-object aligned tags (`irys/l1/ingress-proof/v2/signature` and `irys/l1/header/v2/*`) remain `/v2`. This row supersedes the `/v2` tag names in the 2026-12-17 data-commitment row, the 2026-12-18 tag-version row, the 2026-12-20 `tx_root` row, and the 2026-12-22 `tx_root` and ingress-root rows. |
| 2027-01-01 | Parameterize `Geometry`, `ConsensusConfig`, and `irys/l1/data-commitment/v1` by `segment_size: u64` (bytes: 4,096 mainnet/testnet, 8 testing) instead of `segments_per_chunk` (count). `data_commitment` preimage becomes `data_root ‖ be64(data_size) ‖ be64(chunk_size) ‖ be64(segment_size)` (56 B), using uniform `be64` across all three byte-size fields. `segments_per_chunk = chunk_size / segment_size` remains derived and validated as a power of two in `1..=256`. This row supersedes the `segments_per_chunk` field in the 2026-10-18, 2026-12-10, and 2026-12-17 rows. |

Status: binding. Every chunk (including a partial last chunk) uses an unpadded RFC 9162 pair-and-carry tree over its real segments, and the chunk level keeps today's RFC 9162 shape over chunk leaves.

## 12. Signer-bound ingress tree

This section is normative. An ingress root commits one signer to the exact segment bytes in one non-empty, half-open chunk range. It reuses the geometry, unpadded RFC 9162 in-chunk shape, and RFC 9162 chunk-level shape defined above, with the ingress node name from §3. It does not reuse the data-tree node name or the v1 offset-note ingress tree.

### 12.1 Inputs and range

Let:

- `D` be an anchored `data_commitment` under geometry `G`;
- `n` be the upload byte size;
- `S` be the 20-byte signer address;
- `C = G.chunk_count(n)`;
- `[chunk_start, chunk_end)` be absolute, transaction-relative chunk indexes.

The range must satisfy `chunk_start < chunk_end <= C`. Validate this before computing the subtraction below. All subtraction is checked.

```
chunk_count = chunk_end - chunk_start      // at least 1
```

The final root (§12.3) binds `D`, the signer, and the half-open range `[chunk_start, chunk_end)` (start inclusive, end exclusive). `n`, `G` and the byte size of the range are bound through `D`. Pairing an anchored commitment with inconsistent metadata cannot produce an accepted paired opening.

`tx_id` and the proof anchor are not tree inputs. A root is reusable only for the same `(D, S, chunk_start, chunk_end)` under the same geometry and size.

### 12.2 Signer-bound chunk roots

Present segment bytes have length `segment_len(n, c, j)` from §2, hash at that exact length, and are never zero-padded:

```
S_(c,j) = ingress_segment_leaf(S, exact_segment_bytes)
        = tagged_hash("irys/l1/ingress-root/v1/segment-leaf", S ‖ exact_segment_bytes)
```

Let `s = ceil(chunk_len(n, c) / segment_size)` be the chunk's real segment count (`1 ≤ s ≤ SPC`). Fold only the `s` real segment leaves `S_(c,0) ..= S_(c,s-1)` with the same unpadded RFC 9162 pair-and-carry shape used by a data chunk (§4), using `ingress_node` as the internal node hash. No empty-leaf padding is added for a partial final chunk (when `s == 1`, `R_c^(S) = S_(c,0)`). For a full chunk (`s == SPC`, a power of two), this is a perfect binary tree of height `h = geometry.height()`. The result is the signer-bound chunk root `R_c^(S)`. Wrap it with the absolute chunk index:

```
L_c = ingress_chunk_leaf(c, R_c^(S))
    = tagged_hash("irys/l1/ingress-root/v1/chunk-leaf", be32(c) ‖ R_c^(S))
```

No rule uses the literal values 64 or 6. It uses `SPC` and `h = geometry.height()`.

### 12.3 Range tree and incremental builder

Combine `L_chunk_start ..= L_(chunk_end-1)` with the RFC 9162 shape from §4, with `ingress_node`: pair left to right and carry an unpaired rightmost node unchanged. Let that result be `range_root`. The ingress root is one hash over it and the fixed range fields:

```
ingress_root = tagged_hash("irys/l1/ingress-root/v1",
    range_root ‖ D ‖ S ‖ be32(chunk_start) ‖ be32(chunk_end))
```

A one-chunk range has this final hash too. Its `range_root` is its `ingress_chunk_leaf`.

`IngressTreeBuilder::new(G, D, n, S, chunk_start, chunk_end)` validates the fixed range before hashing. Each push corresponds to the next absolute chunk index `c`; this is the transaction-relative `TxChunkOffset` used in the `ingress_chunk_leaf` preimage. `push_chunk(bytes)` requires exactly `Geometry::chunk_len(n, c)` bytes and hashes only the exact signer-bound real segment leaves into the unpadded RFC 9162 subtree. `push_signer_chunk_root(root, chunk_len)` requires the same exact length and wraps the supplied signer-bound chunk root with `c`. The latter is the compact-cache path. The builder cannot validate a supplied root: the caller must compute it from chunk bytes that the caller verified against `D`, using the same signer and geometry. A root supplied from any other bytes is invalid input even if `chunk_len` matches.

The builder requires exactly `chunk_end - chunk_start` successful pushes. It keeps a binary-counter frontier of at most one peak per level: a push starts at level 0 and carries `ingress_node(old_peak, new_hash)` through occupied levels. Memory is `O(log chunk_count)`. `finish` visits occupied peaks from lowest to highest, which is rightmost to leftmost, and sets `acc = ingress_node(left_peak, acc)`. This is the RFC shape for odd and non-power-of-two counts. It applies the final ingress-root hash only after that fold.

### 12.4 Ingress paths

Let `r = c - chunk_start` be the relative index of chunk `c` in the range.

```
ingress chunk path   = be32(c) ‖ R_c^(S) ‖ range siblings of r        36 + 32 × depth(r, chunk_count)
ingress segment path = signer-bound in-chunk siblings (d) ‖ ingress chunk path
```

where `d = depth(j, s)` for the chunk's real segment count `s = ceil(chunk_len(n, c) / segment_size)`. An ingress segment path has no `be16(j)`. The paired `data_path` is the §5 single-segment proof, which starts with `be16(j)`. `be32(c)` is the absolute chunk index. The range siblings are the RFC siblings for `(r, chunk_count)`, leaf to root. The path is never empty.

`ingress_path_from_chunk_roots` builds the ingress chunk path from `chunk_start`, `c` and the signer chunk roots of the whole range. It needs no chunk bytes.

### 12.5 Opening a signer chunk root with no bytes

`verify_ingress_chunk_root` proves which chunk root the signer committed for chunk `c`. It takes the trusted `G`, the signed fields of the ingress proof `(T, n, chunk_start, chunk_end, ingress_root)`, the signer `S`, the expected `c`, and the path. It derives `D = data_commitment(G, T, n)`. The caller never supplies `D`.

```
require 1 ≤ n ≤ max; C = ceil(n / chunk_size); require c < C
require chunk_start < chunk_end ≤ C and chunk_start ≤ c < chunk_end
require len(path) == 36 + 32 × depth(r, chunk_count)
require path[0 .. 4] == be32(c)
range_root = climb with ingress_node from ingress_chunk_leaf(c, R_c^(S)), index r, count chunk_count
require ingress_root(range_root, D, S, chunk_start, chunk_end) == ingress_root
return R_c^(S)
```

A consumer of a signed ingress proof recovers `S` from the signature over the signing digest (§12.9), checks the chain id of the proof, and gets `S` back with the root. It proves what the signer committed for chunk `c`. It does not prove that the signer holds the data, or that the root belongs to data under `D`. The consumer must check the signer and the transaction id itself: anyone can sign for any root with a new key.

### 12.6 Paired chunk opening

`verify_ingress_chunk` accepts the opened chunk bytes, the chunk path from §5 as `data_path`, and an ingress chunk path. The same bytes must verify against the anchored data commitment and against the ingress root. The verifier checks `n`, then `c < C`, then the range and `chunk_start <= c < chunk_end`, the exact chunk byte length, the exact data-path length, and the exact ingress-path length before hashing. Thus `c >= C` returns `ChunkIndexOutOfRange` before the selected-range check. A valid upload index outside the selected range fails the paired binding. It then:

1. requires `data_path[0 .. 4] == be32(c)`;
2. opens `R_c^(S)` from the ingress path as in §12.5, with the anchored `D`;
3. calls `verify_chunk(G, D, n, c, bytes, data_path)`;
4. hashes the exact bytes into a signer-bound chunk root and requires it to equal the opened `R_c^(S)`.

### 12.7 Paired segment opening

`verify_ingress_segment` accepts one exact segment, its segment proof from §5 as `data_path`, and an ingress segment path. It verifies the segment against both roots. `data_path` starts with `be16(j)`. The ingress path does not. Let `real_segment_count = ceil(Geometry::chunk_len(n, c) / geometry.segment_size())` and `d = depth(j, real_segment_count)`. The exact lengths are:

```
data_path     = 2 + 32 × d + 36 + 32 × depth(c, C)
ingress path  =     32 × d + 36 + 32 × depth(r, chunk_count)
```

Before hashing, the verifier performs every size, range, index, byte-length, and path-length check. In particular, the sampled segment index must be below the chunk's real segment count:

```
j < real_segment_count
```

Checking only `j < geometry.segments_per_chunk()` is invalid for a short final chunk.

The verifier opens `R_c^(S)` from the ingress chunk path and calls `verify_segment(G, D, n, c, j, bytes, data_path)`. It then starts at `ingress_segment_leaf(S, bytes)` and climbs the `d` in-chunk siblings using RFC 9162 directions for `(j, real_segment_count)` with `ingress_node`, requiring the result to equal the opened `R_c^(S)`. A bad data path, signer, chunk index, or ingress climb fails the paired opening. These are raw verifier inputs; any container encoding for a larger proof format is outside this crate.

### 12.8 Standalone check of a signed ingress proof

A holder of all bytes of the range can check a signed ingress proof with no other trusted input than `G` and the chain id. The check recovers the signer from the signature over the signing digest (§12.9), checks the chain id, recomputes `ingress_root` from the exact range bytes, and proves that the same bytes are data under `D = data_commitment(G, T, n)`:

- For the whole upload, rebuild `T` from the chunk roots of the bytes.
- For a partial range, the range bytes alone cannot give `D`. The check also needs the chunk-range part of `[chunk_start, chunk_end)` from §5. It opens the chunk roots with `verify_chunk_root_range` and requires each chunk to hash to its opened root.

The check returns the signer. It does not say that the transaction id in the proof belongs to this data. The consumer compares the transaction id, the root and the size with a transaction header it trusts.

### 12.9 Signing digest

The signature of an ingress proof is a recoverable signature of this digest. The digest is not a tree node. `G` is trusted geometry. The signer does not choose it, and the message does not carry it.

```
D = data_commitment(G, data_root, data_size)
signing digest = tagged_hash("irys/l1/ingress-proof/v2/signature",
    be64(chain_id) ‖ tx_id ‖ D ‖ be32(chunk_start) ‖ be32(chunk_end) ‖ ingress_root ‖ anchor)
```

The message is 144 bytes. Each field has one width:

| Field | Width |
| --- | --- |
| `be64(chain_id)` | 8 |
| `tx_id` | 32 |
| `D` | 32 |
| `be32(chunk_start)` | 4 |
| `be32(chunk_end)` | 4 |
| `ingress_root` | 32 |
| `anchor` | 32 |

`data_root` is 32 bytes and `data_size` is the upload byte size. They are not fields of this message. They are bound only through `D`. A verifier derives `D` from `G` and the proof's `data_root` and `data_size`. It never reads `D` from the wire. `data_commitment` accepts any `u64` size. The consumer that trusts the recovered signer still range-checks that size.

The node proof id is `keccak256(digest ‖ signature[65])`. The 65 bytes are `be256(r) ‖ be256(s) ‖ u8(27 + y_parity)`. A verifier rejects a signature with `s` above half the secp256k1 order. That id is not a tagged hash, and this crate does not compute it. A change of any message field, of `G`, or of the signature changes the id.

## 13. `TxRootTree` (Merkle sum tree)

`TxRootTree` is a zero-based Merkle sum tree. It is for an index whose leaves have no fixed position. Each leaf is a 32-byte value and a positive width. A proof of a leaf also proves its half-open range and the tree's total width. The tree does not define the unit of that range.

The tree is generic over three caller-supplied tagged-hash names: leaf, node, and count root (`TxRootTreeDomain`). One domain container supplies all three. A built tree and its verifier use the same container, so the domain is fixed by type.

The gateway's Bundle V2 codec maintains its own separate bundle-index tree outside this crate and does not share the L1 `tx_root` tags.

The node ledger `tx_root` uses `TxRootTree<TxRootDomain>`. A leaf value is the tx-entry hash. A leaf width is `ceil(data_size / chunk_size)`, so subtree widths are zero-based chunk counts inside the block ledger. The names are `irys/l1/tx-root/v1/leaf`, `irys/l1/tx-root/v1/node`, and `irys/l1/tx-root/v1/count`. The builder rejects a chunk size of 0 and a data size of 0 before it builds a leaf. Geometry comes from trusted consensus configuration. The gateway bundle root does not use these names.

### 13.1 Hashes and shape

```
tx_root_leaf(domain, value, width) = tagged_hash(domain.leaf, value ‖ be64(width))
tx_root_node(domain, left_hash, left_width, right_hash, right_width) = tagged_hash(
    domain.node,
    left_hash ‖ be64(left_width) ‖ right_hash ‖ be64(right_width))
tx_root_count_root(domain, inner_root, leaf_count) = tagged_hash(
    domain.count,
    inner_root ‖ be32(leaf_count))   when leaf_count > 0
                                     = 32 zero bytes when leaf_count = 0
```

When `leaf_count` is 0, the root is 32 zero bytes (`H256::zero()`) and ignores `inner_root`; the count wrapper is not applied. The leaf message is 40 bytes. The node message is 80 bytes. The count-root message is 36 bytes when `leaf_count > 0`. Each node carries its positive subtree width (`width` for a leaf, `left_width + right_width` for a branch, checked `u64` addition). All widths are big-endian `u64` values. The leaf count must fit in `u32`.

The shape is the RFC 9162 shape. For `n` leaves, `k` is the largest power of two that is strictly below `n`.

```
T(domain, L):
    if |L| == 1: return (tx_root_leaf(domain, L[0].value, L[0].width), L[0].width)
    k = largest power of two below |L|
    (lh, lw) = T(domain, L[0..k])
    (rh, rw) = T(domain, L[k..])
    return (tx_root_node(domain, lh, lw, rh, rw), lw + rw)

root(domain, L) = 32 zero bytes                                      if |L| = 0
                = tx_root_count_root(domain, T(domain, L).hash, |L|) if |L| > 0
```

A one-leaf inner tree is its leaf hash (which already binds `width == total_width`). The count root wraps every non-empty inner tree, including a one-leaf tree. An empty leaf list has a root of 32 zero bytes and `total_width` 0. The builder rejects a leaf count above `u32::MAX`, a width of 0 at every position, and a total width above `u64::MAX`.

### 13.2 Proof format

A proof is leaf to root and contains only the sibling steps (no leaf step):

```
sibling_hash[32] ‖ be64(sibling_width)
```

Each step is 40 bytes. `leaf_index` and `leaf_count` are verifier inputs. They are not proof bytes. Let `depth(leaf_index, leaf_count)` be the RFC 9162 path length. The exact proof length is:

```
40 × depth(leaf_index, leaf_count)
```

For `leaf_count == 1`, `depth == 0` and the proof is 0 bytes. The verifier rejects any other length before it hashes. It rejects a count above `u32::MAX` and `leaf_index >= leaf_count`. For `leaf_count == 0`, the root must be 32 zero bytes and there is no valid leaf index. The verifier does not hash a proof for an empty tree.

### 13.3 Verification

The verifier takes `(root, leaf_index, leaf_count, proof_bytes, entry_hash, leaf_width)` (in Rust, `verify_tx_root_path` derives `entry_hash` and `leaf_width` from the typed domain `entry`) and does these steps in order:

1. If `leaf_count` is 0, require the supplied root to be 32 zero bytes, then reject with `LeafIndexOutOfRange`. Otherwise check that `leaf_count` fits in `u32`, `leaf_index < leaf_count`, and `leaf_width > 0`.
2. Compute `depth = depth(leaf_index, leaf_count)` and require `len(proof_bytes) == 40 × depth`.
3. Initialize `running_hash = tx_root_leaf(domain, entry_hash, leaf_width)`, `total_width = leaf_width`, and `start = 0`.
4. Get all directions from `(leaf_index, leaf_count)` with the RFC 9162 inclusion walk.
5. For each `(sibling_hash, sibling_width)` step and direction:
   - Require `sibling_width > 0` (`ZeroSiblingWidth` otherwise).
   - If sibling is on the left: `start = checked_add(start, sibling_width)`, `running_hash = tx_root_node(domain, sibling_hash, sibling_width, running_hash, total_width)`.
   - If sibling is on the right: `running_hash = tx_root_node(domain, running_hash, total_width, sibling_hash, sibling_width)`.
   - Update `total_width = checked_add(total_width, sibling_width)`.
6. Compute `end = checked_add(start, leaf_width)`.
7. Require `tx_root_count_root(domain, running_hash, leaf_count) == root`.

The result is `(start..end, total_width)`.

### 13.4 Cost

For zero leaves the builder hashes nothing and returns 32 zero bytes. For `n > 0` leaves, the builder hashes `n` leaves, `n - 1` nodes, and one count root. It uses `O(n)` memory. A proof has `depth` steps and uses `40 × depth` bytes (0 bytes for `n == 1`). Verification hashes one leaf, one node for each path step, and one count root. It uses `O(depth)` proof bytes and constant working memory. An empty path check hashes nothing.

## 14. Capabilities against the v1 tree

Each thing that a holder of a v1 path or root could do is listed here. "Provided" names the function and a test that shows it. "Given up" gives the reason.

| v1 ability | Now |
| --- | --- |
| Check a chunk with its path | Provided by `verify_chunk`; `every_chunk_verifies` |
| Open the hash of a chunk from its path, with no chunk bytes | Provided by `verify_chunk_root`; `chunk_path_opens_the_root_without_bytes` |
| Reject a bad path before the chunk is hashed or unpacked | Provided by `verify_chunk_root`, which `verify_chunk` runs first; `verify_chunk_rejects_a_bad_path_before_it_hashes_the_bytes`. The same check runs before unpack and before the entropy work; `a_rewritten_chunk_index_fails_before_the_bytes_are_hashed`, `packed_body_for_another_placement_is_rejected_before_the_unpack_permit`, `a_path_that_does_not_open_under_the_placement_is_rejected_before_the_permit`, `data_poa_checks_the_path_before_the_entropy_work`, `packed_peer_chunk_must_open_under_the_transaction` |
| Read the position of a chunk from its path | No function reads the index. The path bytes start with `be32(c)`, and those bytes give the chunk index, not a byte range. A verifier takes the expected `c` and rejects a different index; `wrong_index_fails` |
| Read the chunk count from the rightmost path, with no bytes | Provided by `verify_chunk_root` of chunk `C − 1` under the derived commitment. A path of a chunk that is not the last fails when the claimed count is `c + 1`; `bytes_free_path_proves_the_count_and_not_the_size`, `a_path_of_a_chunk_that_is_not_the_last_fails_when_the_claimed_count_is_one_higher` |
| Read the exact data size from the rightmost path, with no bytes | Given up, because no leaf holds a length. A length in the chunk leaf would change every data root. Even in v1, a bytes-free rightmost path only proved the builder's claimed `note` and still needed the rightmost chunk bytes to authenticate the actual byte length; in v2, the bytes of the rightmost chunk or rightmost 4 KiB segment with their proof authenticate the exact size (§9), and on-chain `data_size` is bound directly by `data_commitment` and `tx_root`; `bytes_free_path_proves_the_count_and_not_the_size` |
| Find the chunk that holds a byte offset by a walk from the root | Given up, because nodes carry no offsets. The chunk index is `offset / chunk_size` and needs no walk |
| Use one `data_root` with several sizes | Given up on purpose: the commitment binds one size (§6, §7) |
| Open the signer-bound leaf hash of an ingress proof with no bytes | Provided by `verify_ingress_chunk_root`; `ingress_path_opens_the_signer_root_without_bytes` |
| Check an ingress proof from the bytes of its range | Provided by `verify_ingress_proof` in `irys-types` (§12.8), which also proves that the bytes are the named data; `standalone_check_accepts_full_and_partial_ranges` |
| Build every path up front | Provided by `DataTree::chunk_proof`, on demand; `every_chunk_verifies` |
| Read the leaf hash from a stored transaction path | Rebuilt directly by the verifier from the complete transaction entry and trusted geometry (`tx_root_leaf = tagged_hash("irys/l1/tx-root/v1/leaf", entry_hash ‖ be64(leaf_width))`, §13); the wire path carries only the `depth` 40-byte sibling steps (no redundant leaf step) |
| Non-overlapping ranges in `tx_root` | Provided structurally by `TxRootTree<TxRootDomain>` (§13), even without rebuilding the block |
| Build an ingress segment path | No public function builds one. One can be added with no format change |

New abilities: one chunk-range part for consecutive chunks with no bytes (`verify_chunk_root_range`, `chunk_root_range_proof`). A range proof costs 36 bytes for each covered chunk and needs the path of each covered chunk, because the part proves each chunk root with no bytes. Also 4 KiB segment proofs (`verify_segment`, `verify_segment_range`), many segments of one chunk under one chunk path (`verify_segment_in_chunk`, `segment_in_chunk_siblings`), and `O(log C)` root-only streaming (`DataRootBuilder`).

## 15. Design Decisions & Constraints

This section is the single source of truth for architectural choices across `irys-data-tree`, `tx_root`, and `TxReceipt`:

| Decision | Choice | Rationale & Constraints |
| --- | --- | --- |
| Embedded proof indexes (`be32(c) ‖ R_c`, `be32(k) ‖ R_k`, `be16(s)`) | Intentionally kept in wire proofs | Lets storage/verification paths open chunk roots without chunk bytes, gives self-describing index checks before hashing, and keeps chunk/segment proof lengths non-multiples of 32 (4 mod 32 and 6 mod 32) so legacy v1 proofs are rejected immediately. Direction bits always come from the caller's checked `(c, C)` / `(j, s)`, never from the embedded bytes. |
| `ChunkRangeProof` opens chunk roots | Server builds from stored chunk paths without reading `chunks.dat` | Keeps the receipt route free of disk/unpack I/O; clients authenticate every chunk root in `[chunk_start, chunk_end)` up front before fetching chunk bytes from untrusted peers. |
| Empty `TxRootTree` root | `H256::zero()` (`[0; 32]`) for `leaf_count == 0` | Preserves V1 genesis `tx_root: H256::zero()` and the pinned mainnet genesis digest with no fork switch; block validation still recomputes `total_chunks = parent.total_chunks + tree.total_width()`. |
| `TxRootTree` representation | Zero-based Merkle sum tree (subtree widths, no leaf step) | Every node commits to `(left_hash, left_width, right_hash, right_width)` and every proof is `depth × 40` bytes (0 bytes for 1-tx blocks). Eliminates the redundant 40 B leaf step, eliminates pivot-monotonicity edge cases, and yields `(block_chunk_range, total_width)` directly so `TxReceipt` needs no `blockChunks` field. |
| Partial last-chunk segment subtree | Unpadded RFC 9162 pair-and-carry over `s` real segments only | Eliminates `empty(level)`, `ingress_empty(S, k)`, the empty-sibling pin, and the mixed-sibling gap; full chunks (`s == SPC`, power of 2) are unchanged; L1 PoA enforces zero-padding of packed chunks separately. |
| `TxReceipt` / `TxInclusionProof` split | Immutable `TxInclusionProof` (`deny_unknown_fields`, raw `u32` `ledger_id`) wrapped by `TxReceipt { proof, chunk_range, status }` | Separates immutable L1 inclusion proof bytes (storable and verifiable directly by gateways and Receipt v3 consumers) from mutable serving-node finality `status` and optional query-scoped `chunkRange`. |
| `ingress-root/v1` range encoding | Half-open `[chunk_start, chunk_end)` (`be32(chunk_start) ‖ be32(chunk_end)`, start inclusive, end exclusive) | Matches `ingress-proof/v2/signature` and the 138 B in-block record so every ingress commitment hashes the same range representation. |
## Appendix A. Measurements

### A.1 Proof order and RocksDB compression

This measures the stored size of leaf-to-root and root-to-leaf chunk proofs under LZ4, and the effect of the row trailer.

**Rows.** 65,536 proofs, mainnet geometry (`chunk_size` 262,144, SPC 64). The one-upload case is one 16 GiB upload. Every proof has depth 16. The measured sibling list, without the chunk index and chunk root, is 512 bytes. A raw row is that proof plus a 6-byte trailer: 518 bytes. Value-only LZ4 stores that row at about 80 bytes.

These measurements used sibling lists only. They predate the 36-byte prefix `be32(c) ‖ R_c` of a chunk path (§5), which differs in each row, and the chunk leaf (§3), which changes only the hash values. The tables were not re-run.

**Production settings, as of this writing.** `ChunkMetaByOffset` uses
`RocksTuning::baseline` through `column_options` in
`crates/database/src/submodule/rocks.rs`. `column_options` selects LZ4
compression and uses the 64 KiB `BLOCK_BYTES` block size.
`records::encode_offset_meta` writes a non-empty proof, then the optional
CRC32C in little-endian order, then the flags byte, then the format byte.
`HAS_PROOF | CRC_PRESENT` is `0x03`, and the current format byte is `1`. An
empty proof returns an error.

**Value-only LZ4.** Consecutive row values, no keys, packed on row boundaries into groups of at most 64 KiB. Each group is one LZ4 default block with no size prefix. 65,536 rows of the one upload:

| Row trailer layout | leaf to root | root to leaf |
| --- | --- | --- |
| today: `[proof][CRC 4 B][flags 0x03][format 0x01]` | 80.04 B/row | 77.90 B/row |
| `[proof][flags][format][CRC]` | 77.65 B/row | 79.81 B/row |
| 6 random trailer bytes | 80.02 B/row | 79.82 B/row |

**RocksDB SST.** The same proof bytes, today's trailer only, and the production `ChunkMetaByOffset` options above (LZ4, 64 KiB blocks). The size is the live SST after one batch, a flush, and a full compaction with bottommost compaction forced.

| Upload mix | leaf to root | root to leaf |
| --- | --- | --- |
| one 16 GiB upload | 5,616,187 B | 5,422,387 B (-3.45%) |
| mixed uploads | 5,459,663 B | 5,264,187 B (-3.58%) |
| one-chunk uploads | 651,429 B | 651,429 B |

**Why.** LZ4 copies the run of upper siblings that neighbouring proofs share, in either order. Leaf to root puts that run at the end of the proof. Root to leaf puts it at the start. A match extends only over bytes that are equal in both copies, and a match needs 4 bytes to start. The two constant trailer bytes (`0x03`, `0x01`) therefore help only the order in which they touch the shared run. A per-row CRC between the run and those bytes blocks the extension. With six trailer bytes that vary per row, the orders tie: 80.02 B/row and 79.82 B/row, a 0.25% gap. Proof order itself does not change compressibility.

**Conclusion.** There is no storage reason to prefer an order. The production
encoder order is proof, CRC32C in little-endian order, flags, then format.
Leaf to root remains the protocol default (§5).

**Rebuilding the measurement.** The bench code is not in this repo. Two programs produced the tables. Both use `Geometry::MAINNET` and the streaming builder: `push_chunk_root(leaf(preimage), chunk_size)`, then `finish`, then the sibling list of each chunk. The preimage is 12 bytes: a `u64` upload id in little-endian, then the chunk index as a `u32` in little-endian. Leaf to root is the order the builder returns. Root to leaf lists those 32-byte hashes from the last hash back to the first.

The per-row CRC is `splitmix32` of the offset, as a wrapping `u32`. Start from `offset + 0x9E3779B9`. Then `x = (x xor (x >> 16)) * 0x85EBCA6B`, `x = (x xor (x >> 13)) * 0xC2B2AE35`, and the result is `x xor (x >> 16)`. This is not a checksum of a chunk. It makes four trailer bytes differ per row. The same CRC is used for both orders.

Value-only table. One upload, id 1, 65,536 chunks. Three trailers, each 6 bytes:

- today: CRC little-endian, then `0x03`, then `0x01`
- constants first: `0x03`, `0x01`, then the CRC little-endian
- 6 random bytes: CRC little-endian, then the low 2 bytes of `splitmix32(offset xor 0xFFFF)`. Every one of those six bytes can differ per row. None is constant

Pack the rows in order into groups of at most 64 KiB. Split only between rows. Compress each group with `LZ4_compress_default`. The `lz4` 1.28.1 crate calls this `lz4::block::compress` with `CompressionMode::DEFAULT` and the size prefix off. Sum the compressed lengths and divide by 65,536.

SST table. Today's trailer only. A non-empty value is the byte string
`records::encode_offset_meta` writes for a proof and a CRC. One-chunk rows in
this measurement are the 6-byte trailer and no proof bytes: the measured proof
is the sibling list, and that list is empty for one chunk.
`records::encode_offset_meta` returns an error for an empty proof, so the
measurement writes those six bytes directly.

- One 16 GiB upload: upload id 1, every proof 512 bytes.
- Mixed uploads: each upload is its own tree. Lengths are log-uniform on 1..=4,096 chunks, seed `0xA11CE`, and the last upload is clipped to the chunks left in the 65,536 span. Upload ids start at 1. Draw with xorshift64 (`x ^= x << 13`, `x ^= x >> 7`, `x ^= x << 17`). Bucket `draw % 13` selects the size class: bucket 0 is 1 chunk, and bucket `k` (1..=12) is `2^(k-1)+1 ..= 2^k`. The size inside the class is uniform in the draw. This draw yields 96 uploads.
- One-chunk uploads: 65,536 trees of one chunk. The measured one-chunk proof is empty, so the order does not change a byte.
- Key: the offset as 4 big-endian bytes. Offsets are `0..=65535`.
- Open `ChunkMetaByOffset` with the baseline options cited above. Write one batch, flush the family, then compact the whole key range with bottommost compaction forced. The SST size is the sum of live file sizes for that family.

The one-chunk SST matches to the byte in either order. The blobs preset sends a
value to a blob file at or above `BLOB_MIN_BYTES`, which is 2,048 bytes. Every
row here is 6 to 518 bytes, so that preset writes the same SST and no blob file.
Block-cache size does not change these SST bytes.
