# Data Tree v2 Specification — ratified, implemented by this crate

This is the only binding document for the data tree and this crate. Everything here is implemented by this crate.

Code in this crate cites a section of this file as "spec §N".

Data tree v2 replaces the v1 `data_root` tree for uploaded data. It drops offset notes, adds 4 KiB segment leaves inside each 256 KiB chunk, and binds size and geometry into the commitment through `size_witness(G, n)`. The signer-bound ingress tree in §12 commits one signer to the exact bytes of a chunk range and supports paired openings against both roots. The generic noted tree in §13 indexes leaves that have no fixed position. The node ledger `tx_root` uses the plain RFC 9162 tree in §13.5. §10 names the source of the printed values and of the shared vector files. §11 logs the data-tree decisions.

Change this file in the same commit as the code that implements the change.

## 1. Summary

Chunks stay 256 KiB for storage and transfer. Segments of 4 KiB exist only inside the tree, for proofs. One tree gives chunk proofs, segment proofs and the size.

```
Example: 917,504 bytes = 3.5 chunks, so C = 4.

Commitment           data_commitment = tagged_hash("irys/l1/data-commitment/v1", data_root ‖ size_witness)
(binds data, size,          /                                  \
 and geometry)     data_root                   size_witness(G, size) (§3)
                   /            \
Chunk tree node(L_0, L_1)  node(L_2, L_3)          same shape as v1; leaves are
             /      \         /      \             chunk leaves L_c = chunk_leaf(c, R_c)
           L_0     L_1      L_2     L_3
            |       |        |       |             L_c = tagged_hash("irys/l1/data-root/v1/chunk-leaf", be32(c) ‖ R_c)
            R0      R1       R2      R3            chunk roots
            /\      /\       /\      /\
Segment   64 leaves each (4 KiB)    32 data + 32 empty leaves
subtrees  [########][########][########][####....]     # segment with data
                                                       . empty segment, leaf("")
Data      chunk 0   chunk 1   chunk 2   chunk 3
          256 KiB   256 KiB   256 KiB   128 KiB

A segment proof climbs all three levels: 6 siblings in its segment subtree,
then its siblings in the chunk tree, then the size witness as the last hash.
```

Read it from the bottom up: each chunk's 64 segments hash into a chunk root; each chunk root is hashed with its chunk index into a chunk leaf; the chunk leaves form the chunk tree, whose root is `data_root`; `data_commitment` joins that root with the size witness. Every change, against v1 as it exists today:

| Area | v1 (today) | v2 |
| --- | --- | --- |
| Hash function `H` | SHA-256. Each leaf and node first hashes its parts, then hashes their concatenation (4 SHA-256 calls per node) | SHA-256, one call per leaf or node |
| Leaf | one chunk: `H(H(chunk) ‖ H(note))` | one 4 KiB segment: `tagged_hash("irys/l1/data-root/v1/segment-leaf", bytes)` |
| Node | `H(H(left) ‖ H(right) ‖ H(note))`, with a 32-byte offset note | `tagged_hash("irys/l1/data-root/v1/node", left ‖ right)`, no note |
| Domain separation | none: a leaf and a node differ only in how many parts they hash | BIP-340 tagged-hash names from the L1 registry (§3, §12, §13) |
| Tree shape | `build_layer`: pair nodes left to right, carry an unpaired node up a level | the same shape at the chunk level; inside each chunk, a perfect subtree of 64 segment leaves, with empty leaves past the data |
| Position in a proof | read from the byte-offset notes | computed from the chunk index `c` and the chunk count `C`; `c` is also hashed into the chunk leaf (§3) |
| Proof contents | at each level, both children and a note (96 B), plus the leaf (64 B) | at each level, only the sibling (32 B), then the size witness (32 B) |
| Proof order | root to leaf | leaf to root: each step is one hash, so the check starts at the leaf and climbs. The size witness is the last hash |
| Chunk proof | 2,464 B at 5 TiB; 64 B for a one-chunk upload | 832 B at 5 TiB; 32 B for a one-chunk upload |
| Segment proof | none | 224 B (one chunk) to 1,024 B (5 TiB) |
| Size | implicit: the note of the rightmost leaf | `size_witness(G, data_size) = tagged_hash("irys/l1/data-commitment/v1/size-witness", be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk))`, the last hash of every chunk proof and every segment proof. The verifier requires it to equal its own witness before the climb. The size check takes `(G, data_commitment, data_root, data_size)` and no proof bytes. A verified proof of the rightmost chunk, or of the rightmost data segment, also pins the size without a trusted size field (§9, size proof) |
| Root | v1 `data_root` | `data_root` (over the data) and the data-commitment tagged hash |
| Sizes per root | many: txs can name one v1 `data_root` with different sizes | one: a `data_commitment` fixes its size and its geometry |
| Chunk identity key | `H(data_path)` | `chunk_key = tagged_hash("irys/l1/chunk-key/v1", data_commitment ‖ be32(c))` |
| Malleable proof bytes | 24 per node (unchecked note padding) | none |
| Builder memory at 5 TiB | every proof built up front: about 51 GB | chunk leaves and internal nodes: about 1.3 GB |
| Hashing cost | baseline | +11% to hash a chunk, +3% to check a chunk proof (§8) |

**Why.**

| Goal | Change that gives it | Effect |
| --- | --- | --- |
| Smaller segment answers | segment leaves and segment proofs | an answer shrinks from a whole chunk plus its path (about 258 KiB) to segments plus paths (about 5 to 18 KB): less block space and gossip bandwidth |
| One size per commitment | the size witness in every chunk proof and every segment proof; the commitment covers data, size and geometry | removes parking that exists only to resolve a provisional size. The node can still park a chunk that arrives before its header. Two transactions can name one tree root with different sizes, but they have different commitments |
| Canonical proofs | proofs of sibling hashes and the size witness, no notes | removes 24 malleable bytes per node; independent verifiers accept exactly the same proofs; proofs compare byte for byte |
| Correct chunk identity | `chunk_key` by position | identical chunks at different offsets no longer collide, as keys made from proof hashes would |
| Shorter chunk proofs | 32 B per level instead of 96 B | a chunk proof at 5 TiB drops from 2,464 B to 832 B |
| Domain separation | BIP-340 tagged-hash names | a leaf can never be read as a node or a size witness |
| Size from one proof | the chunk index inside the chunk leaf | one verified rightmost proof fixes `n` against a bare `data_root`; a chunk proof of an inner chunk can no longer be shown at another index (§6, §9) |
| A standard to test against | the RFC 6962 and RFC 9162 tree, proof and check (§4) | SDKs and third parties implement a published algorithm; the shape equals today's `build_layer` |
| Lower builder memory | chunk leaves and a node cache instead of every proof | about 51 GB down to about 1.3 GB at 5 TiB |

The price: about 11% more hashing per chunk and 3% per chunk-proof check (§8).

## 2. Definitions

`H` is single SHA-256. `‖` is byte concatenation. `be64`, `be32` and `be16` are big-endian integers. Sizes are in bytes.

| Parameter | Mainnet and testnet | `testing()` | Rule |
| --- | --- | --- | --- |
| `chunk_size` | 262,144 | 32 | unchanged consensus field |
| `segments_per_chunk` (SPC) | 64 | 4 | NEW consensus config field: a power of two, 1 ≤ SPC ≤ 256 in the tree; consumers may impose tighter rules. `chunk_size ≥ 1`, `chunk_size % SPC == 0`, and `chunk_size × MAX_CHUNK_COUNT < 2^64` (no `u64` overflow), checked at config load |
| `segment_size` | 4,096 | 8 | `chunk_size / SPC` |
| `h` | 6 | 2 | `log2(SPC)`, the height of a chunk subtree |

`G = (chunk_size, segments_per_chunk)`.

The tree is a general primitive. `MAX_CHUNK_COUNT = 2^32 − 1` is the largest
chunk count it encodes because `chunk_key` and `chunk_leaf` encode `c` as
`be32`. The maximum transaction size is a consumer admission rule, not part of
`G`; any bound tighter than `MAX_CHUNK_COUNT` belongs to the consumer.

| Name | Value |
| --- | --- |
| `data_root` | the root over the data only (`T` below). It has the name of the v1 root but not its value: v1 text says "v1 `data_root`" |
| `size_witness` | tagged hash of `be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk)`. It binds size and geometry |
| `data_commitment` | tagged hash of `data_root ‖ size_witness`: the identity of a v2 upload |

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

Each `SHA-256(name)` hashes only the ASCII bytes of `name`, with no terminator, length, or other prefix. `name` is lowercase ASCII with `/`-separated segments that each match `[a-z0-9-]+`. Segment 1 is `irys`. Segment 2 is the owner prefix: `l1` for the node or `bundle` for the Bundle V2 codec. The product follows the owner. The next segment is `v` plus decimal digits. One optional part name can follow the version. Thus, the form is `irys/<owner>/<product>/v<N>[/<part>]`. The node owns `irys/l1/`. The Bundle V2 codec owns `irys/bundle/`. A name is never reused. If any part of a product changes, every part of that product gets a new version. Unchanged products keep their versions.

This table is the L1 name registry. `msg` excludes the 64-byte tagged-hash prefix.

| Name | `msg` layout and length | Use |
| --- | --- | --- |
| `irys/l1/data-root/v1/segment-leaf` | segment bytes, 0 to `segment_size` bytes | segment leaf at the exact byte length |
| `irys/l1/data-root/v1/node` | `left ‖ right` (64 B) | every internal node |
| `irys/l1/data-root/v1/chunk-leaf` | `be32(c) ‖ R_c` (36 B) | chunk-level leaf |
| `irys/l1/data-commitment/v1/size-witness` | `be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk)` (18 B) | size and geometry witness |
| `irys/l1/data-commitment/v1` | `data_root ‖ size_witness` (64 B) | identity of a v2 upload; not an internal tree node |
| `irys/l1/chunk-key/v1` | `data_commitment ‖ be32(c)` (36 B) | chunk identity key; not part of the tree |
| `irys/l1/ingress-root/v1/segment-leaf` | `signer[20] ‖ segment_bytes` (20 to `20 + segment_size` B) | signer-bound segment leaf |
| `irys/l1/ingress-root/v1/chunk-leaf` | `be32(c) ‖ R_c^(S)` (36 B) | absolute chunk index and signer-bound chunk root |
| `irys/l1/ingress-root/v1/node` | `left ‖ right` (64 B) | every internal ingress-tree node and the final ingress root |
| `irys/l1/ingress-root/v1/range-witness` | `D ‖ be64(n) ‖ be64(chunk_size) ‖ be16(SPC) ‖ signer[20] ‖ be32(chunk_start) ‖ be32(chunk_count) ‖ be64(range_size)` (86 B) | signer, commitment, geometry, position, count, and byte-size witness |
| `irys/l1/tx-root/v2/tx-entry` | `be32(ledger_id) ‖ tx.id[32] ‖ data_root[32] ‖ be64(data_size) ‖ be64(prefix_size) ‖ u8(metadata_format)` (85 B) | node ledger transaction entry |
| `irys/l1/tx-root/v2/leaf` | `entry ‖ be64(start) ‖ be64(end)` (48 B) | node `tx_root` leaf (§13.5) |
| `irys/l1/tx-root/v2/node` | `left ‖ right` (64 B) | node `tx_root` internal node (§13.5) |
| `irys/l1/tx-root/v2/count` | `inner_root ‖ be32(N) ‖ be64(block_total_chunks)` (44 B) | node `tx_root` count and total root (§13.5) |

```
leaf(bytes) = tagged_hash("irys/l1/data-root/v1/segment-leaf", bytes)
node(l, r) = tagged_hash("irys/l1/data-root/v1/node", l ‖ r)
size_witness(G, n) = tagged_hash("irys/l1/data-commitment/v1/size-witness",
    be64(n) ‖ be64(chunk_size) ‖ be16(segments_per_chunk))
empty(0) = leaf("")
empty(k) = node(empty(k−1), empty(k−1))
chunk_key(D, c) = tagged_hash("irys/l1/chunk-key/v1", D ‖ be32(c))
chunk_leaf(c, R) = tagged_hash("irys/l1/data-root/v1/chunk-leaf", be32(c) ‖ R)
ingress_segment_leaf(S, bytes) = tagged_hash("irys/l1/ingress-root/v1/segment-leaf", S ‖ bytes)
ingress_chunk_leaf(c, R) = tagged_hash("irys/l1/ingress-root/v1/chunk-leaf", be32(c) ‖ R)
ingress_node(l, r) = tagged_hash("irys/l1/ingress-root/v1/node", l ‖ r)
data_commitment(T, w) = tagged_hash("irys/l1/data-commitment/v1", T ‖ w)
ingress_range_witness(...) = tagged_hash("irys/l1/ingress-root/v1/range-witness",
    D ‖ be64(n) ‖ be64(chunk_size) ‖ be16(SPC) ‖ S
      ‖ be32(chunk_start) ‖ be32(chunk_count) ‖ be64(range_size))
tx_entry(...) = tagged_hash("irys/l1/tx-root/v2/tx-entry",
    be32(ledger_id) ‖ tx.id ‖ data_root ‖ be64(data_size)
      ‖ be64(prefix_size) ‖ u8(metadata_format))
```

Every message has fixed-width fields followed by at most one variable-length field, so it has one reading. The size-witness message is 18 bytes. `Geometry::new` requires `chunk_size` to fit in `u64` and `segments_per_chunk` to be at most 256, so neither field truncates. The witness binds geometry to an anchored commitment. It does not authenticate geometry chosen by a consumer; the consumer gets geometry from a trusted source such as consensus configuration (§6).

A segment hashes at its exact length. No padding is hashed. A segment leaf does not include its index; the fixed shape gives the position (§9). A chunk leaf includes its index, so a chunk root shown at another index fails (§6, §9).

Tagged hashes are not domain-separated from untagged hashes over raw data, such as packed-chunk hashes, v1 Merkle hashes, VDF steps, block ids, and transaction ids. Never compare a tagged hash with an untagged raw-data hash. Every verifier rebuilds a leaf value from its complete named message. It never accepts an untyped 32-byte value as a leaf.

Implementation note: an implementation can hash `name` once, initialize a SHA-256 state with the repeated 64-byte tag hash, and clone that state for each message. This midstate cache is an optimization, not a protocol rule.

## 4. Tree

**Chunk subtree.** Every chunk, the last one included, is a perfect binary tree of SPC leaves and height `h`. Leaf `j` is `leaf(segment j)` at its exact length. A segment past the data is `leaf("") = empty(0)`. The chunk root `R_c` depends only on the chunk bytes.

**Chunk level.** Each chunk root is wrapped with its index: `L_c = chunk_leaf(c, R_c)`. The `C` chunk leaves combine into one root with the same shape as today's v1 builder (`build_layer`): pair nodes left to right, and carry an unpaired last node up one level unchanged. Only the node hash changes, to `node()`. The chunk leaves are already hashes, so this level does not hash them again. Written recursively, the shape is:

```
L_c = chunk_leaf(c, R_c)                                  // c in 0 .. C
T(L[0..C]):
    if C == 1: return L[0]
    k = largest power of two < C
    return node(T(L[0..k]), T(L[k..C]))

data_root  = T(L_0 ..= L_{C−1})
data_commitment = tagged_hash("irys/l1/data-commitment/v1",
                              data_root ‖ size_witness(G, data_size))
```

**Why the commitment has its own name.** A commitment must not have the same hash form as an internal tree node. For an honest upload of `2^k` chunks, a party can name the commitment as a tree root without hash work and can open the chunks under that name. A store or an API that keeps tree roots and commitments together can then use one type as the other type. Separate tagged-hash names make the commitment and internal-node constructions different.

**Why this spec cites RFC 6962 and RFC 9162.** These two IETF documents specify the Merkle trees of Certificate Transparency, the public logs of TLS certificates. RFC 6962 (2013) is the original; RFC 9162 (2021) replaces it. Their tree has exactly the shape of v1's `build_layer` and of `T` above (checked for every `C` from 1 to 5,000). They also define the two algorithms this spec reuses at the chunk level:

- the **audit path**: how to build the proof for one leaf (RFC 6962 §2.1.1; `path()` below);
- the **inclusion check**: how to verify that proof from only the leaf's index and the leaf count (RFC 9162 §2.1.3.2; `climb()` in §5).

Reusing them gives SDKs and third parties a public, widely implemented reference to test against. This spec uses the same tree shape and supplies its own tagged leaf and node hashes.

One difference matters for anyone who takes code from an RFC library: use `chunk_leaf(c, R_c) = tagged_hash("irys/l1/data-root/v1/chunk-leaf", be32(c) ‖ R_c)` instead of the RFC leaf hash. The index is the leaf's position in the chunk level, counted from 0.

```
data_commitment for 3.5 chunks (917,504 bytes): data tree left, size witness right

                        data_commitment
                       /               \
              data_root          size_witness(G, 917504)
              /            \
     node(L_0, L_1)   node(L_2, L_3)
        /      \         /      \
     L_0      L_1     L_2      L_3 = chunk_leaf(3, R3), R3 = node(A, empty(5))
                                      /          \
                     A: tree over segments 0..=31  empty(5): segments 32..=63,
                        (data)                     all leaf("")
```

**Example: 3.5 chunks.** `data_size = 917,504`, so `C = 4`. Chunks 0 to 2 are full. Chunk 3 holds segments 0 to 31; segments 32 to 63 are empty, so `R_3 = node(A, empty(5))`, where `A` is the tree over segments 0 to 31. `L_c = chunk_leaf(c, R_c)` for `c` in `0 ..= 3`, and `T = node(node(L_0, L_1), node(L_2, L_3))`. Then `data_commitment = tagged_hash("irys/l1/data-commitment/v1", T ‖ size_witness(G, 917504))`.

**Non-power-of-two.** With `C = 5`, `T = node(node(node(L_0, L_1), node(L_2, L_3)), L_4)`. The chunk proof for `c = 4` has one sibling, then the size witness. The chunk proof for `c = 0` has three siblings, then the size witness.

**Building.** A streaming builder keeps a stack of at most `log2(C) + 1` subtree roots, plus the chunk leaves. To serve proofs it caches every layer. Layer `l` stores `ceil(C / 2^l)` hashes, from the chunk leaves (`l = 0`) through the single root. The stored count is `Σ_l ceil(C / 2^l)`, at most about `2C + log2(C)` hashes: 64 B per chunk in all (256 KiB per GiB). At 5 TiB that sum is 41,943,041 hashes, 1,342,177,312 bytes, about 1.3 GB. A carried node is copied into each layer it passes through, so a proof lookup is a plain index in that layer. `path()` below is the sibling list. The chunk proof is that list and then `size_witness(G, n)`. An implementation reads the siblings from the node cache and does not recompute subtrees:

```
path(c, L[0..C]):                         // siblings of chunk c, leaf to root (RFC 6962 audit path)
    if C == 1: return []
    k = largest power of two < C
    if c < k: return path(c, L[0..k]) ++ [T(L[k..C])]
    else:     return path(c − k, L[k..C]) ++ [T(L[0..k])]
```

The builder wraps each pushed chunk root with its push index before it enters layer 0. A caller that hashes chunk roots in parallel pushes `R_c`, and the builder computes `L_c`.

- The chunk proof is `path(c) ++ [size_witness(G, n)]`.
- A segment proof is the `h` in-chunk siblings, built from the chunk bytes, then the chunk proof.
- A segment range proof rebuilds in-chunk boundary siblings from the first and last covered chunk bytes that the caller supplies. The tree does not store segment leaves.
- For `C = 1` the root is `L_0 = chunk_leaf(0, R_0)`, not `R_0`.
- `path` is empty when `C = 1`. The chunk proof is not: it is the size witness. The sibling count is `depth(c, C)` (§5). Do not read the proof length from the streaming builder's stack: after the final merges, a stack height is not the height of the subtree it holds.

## 5. Proofs and verification

A chunk proof or a segment proof is concatenated 32-byte hashes: the sibling hashes, leaf to root, then `size_witness(G, n)`. No header, no leaf hash, no notes. The order is leaf to root, so the witness is the last hash. Leaf to root is the default order for every proof in the protocol. Only a leaf-to-root proof verifies, so a store that holds verified proofs holds them leaf to root. Why the order changes from v1: a v1 proof holds both children of every node plus an offset note, so a verifier can check it from the root down. A v2 proof holds only the sibling at each level, so the check must start at the leaf and climb, because a parent's hash cannot be computed before the child's. Leaf to root stores the hashes in the order the check uses them; root to leaf would store the same hashes reversed, and every verifier would read the list backwards. The verifier computes the exact length from `(data_size, c[, j])` and rejects any other length. It then computes `size_witness(G, n)` from the geometry and that `data_size` and requires the last hash to equal it. Only then does it climb the siblings. A supplied witness that was not checked must not be climbed: a false `data_size` would pass with the true witness attached.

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
| 1 | 0 (the chunk proof is the size witness alone) |
| 3 | `c` = 0, 1: 2; `c` = 2: 1 |
| 5 | `c` = 0 to 3: 3; `c` = 4: 1 |
| 4,096 (1 GiB) | 12 |
| 20,971,520 (5 TiB) | `c < 2^24`: 25; `c ≥ 2^24`: 23 |

```
rightmost_chunk(n)   = C − 1
rightmost_segment(n) = (C − 1, s_last − 1),  s_last = ceil(chunk_len(n, C − 1) / segment_size)
```

A size proof is a chunk proof of `rightmost_chunk(n)` or a segment proof of `rightmost_segment(n)`, where `n` is the size the verifier is checking. The verifier computes those indexes from `n`. It does not take them from the prover. A proof of any other chunk or segment is not a size proof (§9).

| Proof | Content | Hashes |
| --- | --- | --- |
| Chunk (`data_path`) | chunk-level siblings, then `size_witness(G, n)` | `depth(c, C) + 1`; the witness alone when `C = 1` |
| Segment | `h` in-chunk siblings (level 0 first), then the chunk proof | `h + depth(c, C) + 1` |
| Segment range | For each covered chunk in increasing chunk index: its missing in-chunk boundary siblings, level 0 first, left boundary before right boundary. Then the missing chunk-level boundary siblings in the same order. Then `size_witness(G, n)` | `sum(boundary(a_c, b_c, SPC)) + boundary(c_first, c_last + 1, C) + 1` |
| Multi-segment (`m` segments of one chunk) | `m` independent segment proofs that share one chunk proof. Each segment carries its `h` in-chunk siblings. The shared chunk proof ends with `size_witness(G, n)`, and for `C = 1` it is that witness alone. A segment's full proof is its in-chunk siblings concatenated with the chunk proof. That concatenation is the full proof in every case, including one chunk. The tree defines only these per-segment proof bytes; how a multi-segment answer is framed (segment order, index rules, where the shared chunk proof goes) belongs to the consumer that sends it | `m × h + depth(c, C) + 1` |
| Size check | `(G, data_commitment, data_root, data_size)`; no proof bytes | none |

```
max = MAX_CHUNK_COUNT × chunk_size
A proof is a byte string of 32 × k bytes; proof[i] is its i-th 32-byte hash.

verify_chunk(G, D, n, c, bytes, proof):   // D: an anchored data_commitment (§6)
    require 1 ≤ n ≤ max; C = ceil(n / chunk_size); require c < C
    require len(bytes) == chunk_len(n, c)
    require len(proof) == 32 × (depth(c, C) + 1)
    w = size_witness(G, n)                 // computed here, from G and this n
    require the last hash of proof == w   // else stop; do not climb
    r = climb(chunk_leaf(c, chunk_root(bytes)), c, C, proof without its last hash)
    require tagged_hash("irys/l1/data-commitment/v1", r ‖ w) == D

verify_segment(G, D, n, c, j, bytes, proof):
    require 1 ≤ n ≤ max; C = ceil(n / chunk_size); require c < C and j < SPC
    require len(bytes) == segment_len(n, c, j)
    require len(proof) == 32 × (h + depth(c, C) + 1)
    w = size_witness(G, n)                 // computed here, from G and this n
    require the last hash of proof == w   // else stop; do not climb
    siblings = proof without its last hash
    s = ceil(chunk_len(n, c) / segment_size)   // a segment at or past s is empty
    r = leaf(bytes); i = j
    for level in 0 .. h:                  // bit `level` of j picks the side
        start = ((j >> level) ^ 1) << level    // first segment of the sibling subtree
        if start ≥ s: require siblings[level] == empty(level)
        r = node(r, siblings[level]) if i is even else node(siblings[level], r)
        i = i >> 1
    r = chunk_leaf(c, r)                  // the chunk root takes its index before the chunk level
    r = climb(r, c, C, siblings[h ..])
    require tagged_hash("irys/l1/data-commitment/v1", r ‖ w) == D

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

**Segment range proof.** `first_segment` is a `u64` global segment index:
`c * SPC + j`. A legal index fits because `c` is `u32` and `SPC <= 256`.
The proof covers `m >= 1` consecutive segments. Every covered segment must
hold at least one data byte.

To generate the proof, the caller supplies the complete bytes of the first and
last covered chunks. Each slice must have exactly `chunk_len(n, c)` bytes, and
`chunk_leaf(c, chunk_root(bytes))` must equal the stored chunk leaf. These
checks finish before the generator builds a boundary sibling. If the range is
in one chunk, the caller supplies that chunk twice and the two slices must be
equal. A tree built from prehashed chunk roots can generate the proof when the
caller supplies these bytes.

The verifier derives `m` from `len(bytes)`. If the length is zero, `m` is zero
and the range fails. Otherwise, `m = ceil(len(bytes) / segment_size)`. Let
`S = ceil(n / segment_size)`. The verifier requires
`first_segment + m <= S`, with checked addition, and requires:

```
len(bytes) = min(n, (first_segment + m) * segment_size)
             - first_segment * segment_size
```

The products use checked arithmetic. This equality requires `bytes` to end at
the exact end of the derived segment range. The last segment can be short only
when it is the last data segment.

Verification binds `bytes` to `first_segment`, the derived `m`, `G`, `n`, and
`D`. A caller must compare `first_segment` with the requested first segment.
The caller must compare the derived `m` with the requested count. The caller
must use an anchored `D` (§6).

For a half-open node interval `[a, b)` in a pair-and-carry tree with `N`
nodes at level 0, `boundary(a, b, N)` is the number of missing boundary
siblings. It is also the order in which the proof stores them:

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

Inside each covered chunk, `[a_c, b_c)` is the local part of the global range.
The chunk subtree is perfect, so `N = SPC`. The proof lists these boundary
hashes for each chunk in increasing chunk index. The verifier hashes the exact
segment bytes, adds the supplied boundary hashes in the specified order, and
rebuilds `R_c`. A supplied in-chunk boundary subtree whose first segment is at
or past the data-segment count of that chunk must equal `empty(level)`.

The verifier changes each rebuilt root to `chunk_leaf(c, R_c)`. It then applies
the same boundary walk to `[c_first, c_last + 1)` with `N = C`. At this level,
an unpaired last node is carried without a hash, as in the RFC 9162 shape. The
last proof hash must equal `size_witness(G, n)` before either climb starts. The
final check is
`tagged_hash("irys/l1/data-commitment/v1", data_root ‖ size_witness(G, n)) == data_commitment`.

For `m = 1`, each in-chunk level has exactly the sibling of that segment. The
chunk-level walk has exactly the RFC audit path of that chunk. For one segment
that contains data, the range proof bytes equal the segment proof bytes. The
two verifiers accept the corresponding location, bytes, and proof. The segment
verifier also accepts an empty segment in a valid chunk. The range verifier
rejects empty bytes and a first segment at or after the data-segment count.

**Range proof from stored chunk proofs.** `segment_range_proof_from_chunk_proofs` builds a segment range proof without a materialized data tree. The caller supplies the complete bytes and the chunk proofs for the first and last covered chunks. The helper verifies both chunk proofs against the data commitment before it uses a sibling.

For each endpoint proof, the helper maps each sibling to its chunk-tree level. It takes the left outside siblings from the first proof. It takes the right outside siblings from the last proof. It writes them in the boundary order above. It builds in-chunk boundary hashes from the endpoint chunk bytes. It writes one checked size witness last. The result is byte-for-byte equal to `DataTree::segment_range_proof` for the same range.

The leaf that `climb` starts from is `chunk_leaf(c, R_c)`. The index is hashed into that leaf and also drives the left/right steps. A proof that climbs from the right chunk root under the wrong index fails at the leaf, before any step can match.

- **Size check.** The inputs are `(G, data_commitment, data_root, data_size)`. There are no proof bytes. The verifier computes `size_witness(G, data_size)`. `verify_size` takes any `u64` `data_size` as input and does not range-check it. The check uses the data-commitment tagged hash. It fails the comparison unless `data_size` and the geometry are the committed ones.
- **Packed bytes:** unpack, then trim to `chunk_len` or `segment_len` before hashing.
- **Empty in-chunk siblings.** At level `ℓ` the sibling subtree starts at `start = ((j >> ℓ) ^ 1) << ℓ`. Let `s = ceil(chunk_len(n, c) / segment_size)`. A segment at or past `s` is empty (`segment_len` is 0). If `start ≥ s`, that subtree is entirely past the data, and the sibling must be `empty(ℓ)`. `(n, c, j)` fixes `start` and `s` before the climb. An honest proof already carries `empty(ℓ)`. Any other hash at that sibling fails, the same way a bad climb fails. The pin does not open a sibling that is only partly past the data. A bad hash in an empty leaf of that mixed sibling leaves the other data segments verifying. Test geometry (`chunk_size` 32, SPC 4, `segment_size` 8), `n = 20`, `s = 3`: a hash other than `empty(0)` at leaf 3, segments 0 and 1 verify, and segments 2 and 3 fail. The rightmost data segment's path meets every empty leaf through a sibling that lies entirely past the data. That holds for every power-of-two `segments_per_chunk` in `1..=256` and every data-segment count. A hash other than `empty(0)` at an empty leaf therefore fails that proof. `verify_chunk` fails for every byte string of length `chunk_len`. `chunk_root` places `empty(k)` on every subtree that starts at or past the bytes. Rejecting the mixed sibling would reject an honest proof of a data segment whose sibling is only partly past the data.
- **Empty segments carry no data.** A segment proof for `j ≥ s` has `segment_len` 0 and verifies with empty bytes. It is valid but proves nothing about the data. A consumer that uses segment proofs as evidence of holding data must require `j < s`.
- **No chunk or segment proof is empty.** Each ends with its size witness. For `C = 1` the chunk proof is `[size_witness(G, n)]`. A missing proof and a present proof differ in length, so a container does not have to tell an empty value from an absent one (§11 Q10). A last hash that is not `size_witness(G, n)` fails (`SizeWitnessMismatch`) before the climb.

| Upload | `C` | Max depth | v1 chunk path | Chunk proof | Segment proof | 4 segments of one chunk (option B) |
| --- | --- | --- | --- | --- | --- | --- |
| ≤ 1 chunk | 1 | 0 | 64 | **32** | 224 | 800 |
| 1 GiB | 4,096 | 12 | 1,216 | **416** | 608 | 1,184 |
| 5 TiB (max) | 20,971,520 | 25 | 2,464 | **832** (768 for `c ≥ 2^24`) | 1,024 | 1,600 |

All sizes are in bytes and exclude the segment and chunk bytes. The last column is option B (`4 × h` in-chunk siblings plus one chunk proof).

## 6. Trust anchor rule

Verify chunks and segments only against an **anchored** `data_commitment`. A `data_commitment` is anchored when it is taken from a source the verifier already trusts, for example a signature-checked header, and never when a verifier re-derives it from an unauthenticated `(data_root, data_size)`. A commitment derived that way, under a chosen geometry, binds nothing. The witness is not a secret. The attacker chooses the claimed size and the claimed chunk index, and writes `size_witness(G, claimed n)` as the proof's last hash. The claimed size may be smaller or larger than the size the tree was built for. The claimed index may differ from the honest index.

A signed header binds `data_root` and `data_size`. It does not bind the geometry. A consumer must get the geometry from a trusted source. For the node, this source is the consensus configuration. If the consumer chooses the geometry, a commitment derived from the signed root and size does not authenticate that geometry. The prover can supply the proof witness for the chosen geometry. An unchanged proof or a commitment that is already anchored under the correct geometry fails under another geometry (§3).

**Derive the commitment; do not sign it.** A consumer signs `data_root` and `data_size`, and derives `data_commitment` from them. It does not sign `data_commitment` next to a separate size field. A signed commitment carries its size inside the size witness, but a separate size field is not checked against it: a verifier cannot read `n` out of a commitment without the root. A record can then name one commitment and a different size. Every proof of that record fails, because the verifier's witness for the record's size is not the witness in the commitment. But the record shares its key (§7) with every honest record of the same data. Anything bound only to the commitment, for example a signature over the commitment, then also covers the divergent record, and the divergent size reaches state that is sized by the record (fees, ledger space). A derived commitment is consistent with the signed size by construction, so two records with different sizes always have different keys.

The bytes that pass are always honest bytes of that tree. They are never bytes from outside it. They are also at their honest chunk index. Identical segments of one chunk can still pass at another segment index, with equal bytes.

Under the same geometry, a chunk proof for `(c, C)` passes as `(c', C')` against the re-derived commitment when, and only when, three checks hold. `c' = c`. The left/right step sequence of `(c, C')` equals that of `(c, C)` at every level. `chunk_len(n', c)` equals `chunk_len(n, c)`. The first check comes from the index in the chunk leaf: the leaf hash differs for another index. For the rightmost chunk, `c = C − 1`, the steps are all left and there are `popcount(C − 1)` of them; the same holds for `(c, C')` only when `C' = c + 1 = C`. Then `chunk_len(n', C − 1) = chunk_len(n, C − 1)` forces `n' = n`. A rightmost chunk proof passes for no other size (§9). A step is the side `path` and `climb` give the sibling at that level, left or right (§4, §5).

Under the same geometry, a segment proof passes as `(c', j)` against the re-derived commitment when four checks hold. `c' = c`. The chunk-level left/right steps of `(c, C')` equal those of `(c, C)`. `segment_len(n', c, j)` equals `segment_len(n, c, j)`. Every in-chunk sibling at or past the claimed data-segment count is already `empty(ℓ)`. `chunk_len(n', c)` need not equal `chunk_len(n, c)` when `j` is not the last data segment of the claim. The claimed data-segment count is `s' = ceil(chunk_len(n', c) / segment_size)`. When the claim is a size proof, `c = C' − 1` and `j = s' − 1` computed from `n'`, the pinned siblings cover every segment index at or past `s'`, so `chunk_len(n', c) = chunk_len(n, c)` and `n' = n` (§9). At level `ℓ` the sibling subtree starts at `start = ((j >> ℓ) ^ 1) << ℓ` (§5). That sibling is at or past the claimed data when `start ≥ s'`.

The data-commitment tagged hash for the claimed size equals the re-derived commitment, so the proof passes against it and fails against the anchored commitment. A proof that still carries the true witness fails earlier, before the climb: the last hash is not `size_witness(G, claimed n)`.

Across geometries the commitment differs. `size_witness` binds `chunk_size` and `segments_per_chunk` (§3), so the data-commitment tagged hash under `G'` is not the commitment under `G`. Equal steps and an equal `chunk_len` are not the accept rule under `G'`.

| Honest chunk proof | Passes against the re-derived commitment as |
| --- | --- |
| `n = 128` (`C = 4`), chunk 0, last hash `size_witness(G, 96)` | chunk 0 of `C' = 3` |
| `n = 96` (`C = 3`), chunk 2 | nothing else. Before the chunk leaf carried its index this proof passed as chunk 1 of `n' = 64`; `chunk_leaf(2, R_2) ≠ chunk_leaf(1, R_2)` now stops it at the leaf |

Test geometry, full chunks, same geometry. Both proofs fail against the anchored commitment.

| Honest segment proof | Passes against the re-derived commitment as |
| --- | --- |
| `n = 56` (`C = 2`), chunk 1, segment 0, `chunk_len = 24` | segment 0 of chunk 1 for every `n'` in `49..=64` (`C' = 2`). `chunk_len(n', 1)` is 17 to 32. `n'` in `33..=48` does not pass |
| `n = 56` (`C = 2`), chunk 1, segment 2 (the rightmost data segment) | segment 2 of chunk 1 for every `n'` in `57..=64`, where segment 2 is not the rightmost data segment (`s' = 4`). As a size proof, with `j` computed from `n'`, nothing else passes: `n'` in `49..=55` keeps `j = 2` but gives `segment_len` 1 to 7, not 8; `n'` in `33..=48` moves the rightmost data segment to `j ≤ 1`; `n'` in `57..=64` moves it to `j = 3`, where the honest leaf is `empty(0)`. Every `n'` ≤ 32 or ≥ 65 fails in both senses: chunk 1 does not exist (`n'` ≤ 32), or the byte length, the proof length or the chunk leaf differs (`n'` ≥ 65) |

Test geometry, same geometry. The last chunk holds three segments (`s = 3`). The anchored commitment rejects each of those claims whose size is not 56.

## 7. Chunk identity and keys

**Chunk identity.** A validated chunk is identified by `chunk_key(data_commitment, c)`, not by `H(data_path)`. Identical chunks at different indices of one upload (all-zero data is common) have one chunk root and different chunk leaves. A proof is a sibling list, not a name: identity is `chunk_key`, which also covers the commitment. The chunk leaf covers `(c, R_c)` only, so two uploads share a chunk leaf when they share a chunk at one index.

`chunk_key` is the chunk-key tagged hash of `data_commitment ‖ be32(c)`. The chunk leaf does not cover the commitment, so two uploads with the same chunk bytes at the same index have the same chunk leaf. Identity needs the commitment, which carries the size and the geometry. `chunk_key` keeps both.

**Keys.** Everything keyed by data uses `data_commitment`, never `data_root`. Two txs with the same `data_root` and different sizes then never share a key, so the multi-size state that v2 deletes cannot come back. `data_commitment` and `chunk_key` bind the geometry. Two geometries that split the same bytes do not share a key. A change of `chunk_size` or `segments_per_chunk` does not alias those keys, so that change needs no reset and no re-key.

## 8. Cost

v2 adds about 11% to hashing a chunk (tx creation) and about 3% to verifying a chunk proof. About 11% is this table's +10.6%. About 3% is this table's +2.70%. Both formats spend almost all their time hashing the chunk bytes once. v2 hashes them as 64 segments of 4 KiB instead of one 256 KiB input.

The timing model uses rates measured with `openssl speed -evp sha256 -bytes N` on one core of an Intel i9-13900HK with SHA-NI: 1.82 GB/s on 256 KiB inputs, 1.75 GB/s on 4,097-byte inputs, and about 0.15 µs per 65-byte input. The tagged implementation clones a cached 64-byte prefix state, then hashes a 4,096-byte segment message, a 64-byte node message, or an 18-byte size-witness message. These messages need the same number of SHA-256 compression blocks as the measured one-byte-prefix inputs, so the table keeps those rates as a model. It is not a measurement of the tagged implementation. 1 GB is 10^9 bytes. v1 applies the small-hash rate to each 32-byte hash and each 96-byte hash: a v1 node is four hashes, three of 32 bytes and one of 96 bytes (§9).

Each time and each change has three significant figures. A change is the ratio or the difference of the unrounded sums. A v2 proof ends with the size witness, and the verifier hashes that witness (§5). The verify rows include it.

| Operation | v1 | v2 | Change |
| --- | --- | --- | --- |
| Hash one chunk (build or verify) | 0.144 ms: one 262,144-byte hash | 0.159 ms: 64 tagged hashes of 4,096-byte messages + 63 nodes | +10.6% |
| Verify one chunk proof at 5 TiB (depth 25) | 0.159 ms: chunk hash + 25 × 4 small hashes | 0.163 ms: chunk hashes + the chunk leaf + 25 nodes + the size witness | +2.70% |
| Build the tree of a 1 GiB upload, one core | 0.590 s: 4,096 × the unrounded chunk time | 0.652 s: 4,096 × the unrounded chunk time | +0.0625 s |
| Verify one segment proof at 5 TiB | — | 7.44 µs: one tagged hash of a 4,096-byte message + 34 small hashes, the size witness hashed once (§5) | new |
| Builder memory, 1 GiB | every proof up front: 4.98 MB | chunk leaves and nodes: 256 KiB | lower |
| Builder memory, 5 TiB | every proof up front: 50.9 GB | chunk leaves and nodes: 1.34 GB, proofs on demand | lower |

The 34 small hashes are 6 in-chunk nodes, the chunk leaf, 25 climb nodes, the size witness, and the commitment hash. A chunk-verify sum that stops after the 25 climb nodes also rounds to 0.163 ms. The commitment message is 64 bytes, so it has the same modeled compression-block cost as the old `node(r, w)` hash. §5 hashes the size witness once, and the verify rows count it once. The crate's `verify_chunk` and `verify_segment` hash that witness again in `data_commitment`, before the commitment hash. Under the same model, `verify_chunk` is 0.164 ms (+2.89%) and `verify_segment` is 7.59 µs (35 small hashes).

The build row counts the chunk hashing only. The chunk leaf adds one small hash per chunk: 4,096 × 0.15 µs = 0.614 ms per GiB, about 0.1% of that row. At 5 TiB that is 20,971,520 hashes, about 3.15 s of one core.

Memory uses the same three significant figures. 1 MB is 10^6 bytes and 1 GB is 10^9 bytes. v1 stores every proof at 64 + 96 × depth bytes. 1 GiB is 4,096 × 1,216 = 4,980,736 bytes, 4.98 MB. 5 TiB is 2^24 × 2,464 + 2^22 × 2,272 = 50,868,518,912 bytes, 50.9 GB. v2 stores the chunk leaves and the nodes at 32 bytes each, and builds proofs on demand. 1 GiB uses the §4 bound of 64 bytes per chunk: 4,096 × 64 = 262,144 bytes, 256 KiB. 5 TiB is the §4 sum, 41,943,041 × 32 = 1,342,177,312 bytes, 1.34 GB.

Range proof generation does not add persistent tree memory. The caller supplies
the first and last covered chunk bytes. The generator hashes each supplied
chunk to check it against the stored chunk leaf, then rebuilds the required
in-chunk boundary subtrees. Verification hashes each covered segment once and
hashes the nodes that join the covered range and its boundary siblings.

- Chunk roots and chunk leaves are independent, so tree building parallelizes per chunk, as v1's leaf hashes do.
- The empty-segment hashes of a last chunk come from a fixed table of `h + 1` values.
- Other tx-creation steps (signing, upload) do not change.

## 9. Security properties

| Property | How it holds |
| --- | --- |
| Positional binding | The shape is a function of `(data_size, chunk_size, SPC)`. The verifier derives every direction bit from `(c, j)` and requires the exact proof length. Known attacks on RFC 6962-style proofs (an inner node shown as a leaf, or a proof checked against another leaf count) need a verifier that does not know the leaf count; here `C` is fixed before any hashing. A proof for position `i` shown as position `k` fails when the bytes differ. A chunk shown at another chunk index always fails: the chunk leaf hashes the index, so it fails at the leaf even when the bytes match. A segment shown at another segment index of the same chunk with equal bytes can still fail, because the verifier also requires the left/right steps of that index; when the steps match too, it passes, and the bytes are honest. Identity is still `chunk_key` (§7) |
| Range offset and length binding | `first_segment` fixes the first leaf, every in-chunk direction, and every chunk index. The exact byte-length check fixes the derived segment count before hashing. Each shared boundary hash has one level, side, and subtree position from the deterministic boundary walk. Moving the range changes a direction, a `chunk_leaf` index, or the required boundary list. Extending or shortening the range changes the exact byte length, the boundary list, or both. A shared sibling cannot move with the range because its side and level are not encoded by the proof; the verifier derives them from the anchored start and count |
| Size and geometry binding | The verifier computes `size_witness(G, data_size)` itself and requires the proof's last hash to equal it before the climb (§5). It then checks the data-commitment tagged hash against an anchored commitment (§6). A wrong size or geometry fails. The size-witness message is 18 bytes and every field is fixed width. `Geometry::new` requires `chunk_size` to fit in `u64` and `segments_per_chunk` ≤ 256, so neither field truncates |
| Domain separation | Distinct BIP-340 names and fixed-width messages (§3). A 64-byte segment equal to `l ‖ r` hashes under the segment-leaf name, never the node name. A data commitment does not have the internal-node hash form. A tagged value and an untagged raw-data hash are not separated and must never be compared. Key by the commitment, never the bare root (§7) |
| One hash per node | v1 hashes each part of a node first, then the concatenation (4 SHA-256 calls per node). v2 applies one tagged hash to `l ‖ r`. With the cached 64-byte name prefix, this uses the same SHA-256 block count as the former one-byte construction. The inner hashes add no security: `l` and `r` are already 32-byte hashes, and forging any proof still needs a SHA-256 collision at the first node where the honest and forged inputs differ (about 2^128 work). Fixed widths make `l ‖ r` readable only one way. Length extension does not apply: the tree has no secrets and every node message is fixed-width |
| No malleability | A proof is the sibling hashes and then the size witness. The witness must equal the verifier's own `size_witness(G, data_size)`. For a fixed `(data_commitment, G, data_size, c[, j])` the valid proof is unique up to SHA-256 collisions |
| Padding | Segments hash at their true length. `n` bytes and `n` bytes plus zeros differ in a leaf and in the size witness. Packed storage pads with entropy; verifiers trim before hashing |
| Identical data | Identity is `chunk_key`, never proof bytes (§7) |
| Denial of service | Length checks run before any hashing. A range verifier computes the exact byte length and proof length before it hashes a segment. Work per proof is bounded by the covered segment count and the boundary hash count. |
| Determinism | Integers and bytes only, checked arithmetic, no map iteration order |
| Size proof | Let `T` be a `data_root` and `G` a geometry. Let `D(G, T, n)` be the data-commitment tagged hash of `T ‖ size_witness(G, n)`. A verifier that computes `C = ceil(n / chunk_size)` and `c = C − 1` from the `n` it checks, and accepts `verify_chunk(G, D(G, T, n), n, c, bytes, proof)`, has a size proof for `n`. So has one that computes `j = ceil(chunk_len(n, c) / segment_size) − 1` and accepts `verify_segment(G, D(G, T, n), n, c, j, bytes, proof)`. Two size proofs against one `T` for sizes `n'` and `n''` give `n' = n''` or a SHA-256 collision (binding). If `T` is the root the builder returns for bytes of size `n`, the honest proof of the rightmost chunk is a size proof for `n`, so every size proof against `T` is for `n` (correctness). The proof holds for `C = 1` (the climb is empty and `T` is the chunk leaf), a full last chunk, a last chunk that ends on a segment boundary, and one that ends mid-segment. A chunk proof pins the tail: the byte-length check fixes `chunk_len(n, c)`, and `R_c` is the root of exact-length segment leaves with `empty(0)` past the data. A segment proof pins it with three checks: the exact-length leaf of the rightmost data segment; the empty-sibling pin, which covers every segment index past the rightmost data segment (at or past `s`); and the in-chunk left/right steps of the claimed segment index, which must match the honest steps, or the climb does not reach the root (§6). The claimed rightmost segment has at least one byte, so a padding leaf cannot stand in for it. A proof of any other chunk or segment is not a size proof: §6 lists what it still aliases. The size witness in the proof contributes nothing to a size proof; it pins `n` only against an anchored commitment |
| Availability | Not proven by any root. A dishonest builder can commit to a tree with no preimage for some chunks. A segment proof pins an in-chunk sibling to `empty(ℓ)` only when that subtree lies entirely past the data (§5). A bad hash in an empty leaf of a mixed sibling does not fail every data segment. Test geometry, `n = 20`: segments 0 and 1 verify, and segments 2 and 3 fail. The rightmost data segment's proof fails. `verify_chunk` fails for every byte string of length `chunk_len` |

## 10. Test vectors

The generator `examples/gen_vectors.rs` printed the values below. `tests/integration/spec_reference/` holds a Rust reference written from this spec only. It implements the plain BIP-340 formula without importing this crate and re-derives every printed value and generated shared vector. `tests/integration/spec_reference.rs` checks the crate against it. The separate `ingress-independent.json` set comes from `tests/python/ingress_ref.py` and is checked by its own integration test. Proof order is leaf to root (§5). The four size-witness lines below use mainnet geometry.

- the streaming builder against the recursive definition for every `C` from 1 to 299;
- that every chunk proof and segment proof verifies, for every `data_size` from 1 to 199 in test geometry;
- these negative cases: wrong size with the same and with another `C`, `c ≥ C`, a proof one hash too long and too short, a flipped sibling bit, a zero-padded segment, a 64 B segment equal to `l ‖ r`, and an unanchored commitment;
- the depths 25 and 23 at the maximum size.

With the chunk leaf, the crate tests check those four items again, and also:

- for every `data_size` `n` from 1 to 199 in test geometry, no rightmost chunk proof and no rightmost data-segment proof for an `n' ≠ n` in `1 ..= 224` passes against the re-derived data commitment for `n'`. The candidates are every honest chunk proof and segment proof of `n`, at the indexes computed from `n'`, and the honest rightmost proofs of the `n'`-byte upload. This includes `C = 1` against `C' = 2` and `C = 2` against `C' = 1`, which fail at the leaf;
- for the §6 chunk rows, the `n = 96` chunk 2 proof fails as chunk 1 of `n' = 64`;
- the same checks over other geometries, `segments_per_chunk = 1` included.

Data is `b[i] = i mod 251`. Proofs are leaf to root and end with `size_witness(G, data_size)`.

```
leaf("")              8eb04a374f552f39db73c204512fe4846907d94d0390be3cfcd68e332983adf1
empty(6)  (SPC 64)    a3d9024a1541bd3defe24668ed8b1501711fef24326a0e115f8bc8e07034d65a
size_witness(G, 1)       231682c979289dea598a0c7c5ebd11c8f142fc755b3761e5445457df42e45942
size_witness(G, 4096)    648b7aac2b945ae869dff64c43277b2a3efd5f01713c4e60acb886fb8972085f
size_witness(G, 262144)  8530188c4fca84019466ce8d7807bb40dfdde4ada6d62e1a554607eef3c57e3d
size_witness(G, 917504)  7a3167415eb98f2d7bec09415e9d039aa7539ca6d8799420df366306e54bf90a
```

Test geometry (`chunk_size` 32, SPC 4, `segment_size` 8):

```
n    C  data_root                                                    data_commitment
1    1  f2a0cb19ccdca6afbfac2fc7896e15749833407363fee574dbd09779fe6a1382  8084dc38e4a1c9f35b41f4d7fc158db71085e1c4086ae1b5b6b1802850f7a5ce
8    1  7892def72f21fd1a39871622c80693a8182b488a2f79b419d91bc33512e26b2c  2903d1bf3aa938b1edd54138f7443a8ede121ebaeec8ae2b1eb8e7aec5e7027f
9    1  64f7d0c3a015bad3bd0b3e04b83e4cfb80054edbeaf36bef7d791a677c346e6e  f2c61bcf0914cfacac5059929d9ee85b30a933bd02291f130a9fd27f87f16b8b
32   1  4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d  22bb2ab489fc1ea466f1122832ac23537d4704200616e68207e0f18ff58e2ffa
33   2  92e460157dc6ff6b6932a47d88072910ebf513dc7936158f800cdc15c508be2d  2600dbbfde6c127299b6a30f01e6b49172cc4e4999870b354dbb80b7cec93b74
112  4  fbe819b8e5a6a056cfd8d4b8243d5c5c6693afea2912bab29f2f7de68729e29b  8b38e3bba7ec37c9d3b984c223d2c1ee50e1e39c69a9d6d1c74313a5433edb9e
157  5  5dde742c538c840a0ed31633c454aa9a0a007b8d58d3109eb0cf099ba583a903  b5af0d58668e0e2dcbdefb6363b0cf4e5610e2553475b2acd837f50def867bb0

For C = 1 the data_root is the chunk leaf chunk_leaf(0, R_0) (§4):
n = 1, chunk_leaf(0, R_0):
  f2a0cb19ccdca6afbfac2fc7896e15749833407363fee574dbd09779fe6a1382
n = 32, chunk_leaf(0, R_0):
  4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d
n = 112, R_3 and chunk_leaf(3, R_3):
  0fabf06511a01ffd95a880593e0fb50e98ebd2e6983235914bb0a28aa85547c2
  c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742

The generator printed the sibling hashes. The last line of each proof is size_witness(G, 112) under test geometry:
  2d4039ab06653a999ecb02f62bda0701f15d51c2efb424fe40e05b06c3c4a50d
n = 112, chunk proof c = 2:
  c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742
  8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934
  2d4039ab06653a999ecb02f62bda0701f15d51c2efb424fe40e05b06c3c4a50d
n = 112, segment proof (c = 3, j = 1):
  c1dceced98e1e13638fe98c89922d577e2f5ad926f608b2af90dbed4d6d5eb31
  a642b4f0d759254ca69923daf375b3b326ffed4f7290cc3fb9afa6ba4348cf10
  9f8c81ac3e91b44a65b87932edbc26a21bc24deb532401f53e58e4aaa7cd3972
  8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934
  2d4039ab06653a999ecb02f62bda0701f15d51c2efb424fe40e05b06c3c4a50d
n = 112, chunk_key(c = 3):
  0dab2c62a5c557c9b7705d1571b2501b8253dbe6ec0e131d48aee55ad684b5b8
```

Mainnet geometry (`chunk_size` 262,144, SPC 64):

```
n        C  data_root                                                    data_commitment
1        1  7232f1b5d5fa7d49cc2ea4ebf5399bc9f4ca5282d5127295dcc9b40d309e700b  81541bf20dc6e3b8a1c2b0725cd21b7588ceeaa2154685e1117022a7015176ad
4095     1  ed96c8f7d57d511c8e617b3de0398fc27ee58d7123cefc8029f0a1ac44127328  d5f29dd210e6f91d0c3a4511c8a4dde7f6e6d6480bd5505254177884b99e3c78
4096     1  348af6752f79447afc7328d6a3f7c16a5a1117bfac1a45f4eba2ccd346d4a1b8  723427b865512433a4bc8162d996312544fae1f65d9c614857af8f3fcb5c3e74
4097     1  ced9b1beb0e51841ad80ab8bc7d2e494655d4bb0f8443b0249d886c095f2caf0  a77116564062c2c9e13f2b86d0003bdd6c7f76d38b721ea2a04fba2885a263f6
262143   1  c843ec0da8fa1c48315f51fdc55dae90e48a9663cbd879448bcc0648ba7f3d22  b5b23f6f4f4936d52eb9afb7ec4ccaa1fbbcd6b304c0ad3c1ff6c2ac459cb6dd
262144   1  d775a5ca8d6b94197bfa1217233194c3edbba1984c8571383947228a6fd0c3ef  fc43bac97ab5391b170c3c4fe73ccb90d4e56f00aad267a7901ccf7715828fc0
262145   2  9129ad6cb023e604714a761d3a3a768cfec298e546f2adbd104dfd4eb561da0b  5404c1d83f34d753d3fcda32da28fa388a2caecfd7578a25c3b9c1aca16d768e
917504   4  bae320586048e4ae1bae0348fd6a584e81592fbf7c511a6dead603c12ed0e5b6  e31792297b65a685d3f3fe5a0634f706f42b52cb75c6289d17c7a999b58e78b1
1310720  5  ce139d506bd3d9486a2bad5f5a3dd44465d6aa00a0ceabbef60e1deb4552b71c  a6edaea056aab9c6875cebfe4d5b7d810cbc8e3d75cbd60790e890097666c756
```

**Signer-bound ingress vectors.** These use signer `0x31` repeated 20 times, data `b[i] = i mod 251`, `n = chunk_size + 1`, and range `[0, 2)`. The final chunk is one byte, so every remaining segment position uses the signer-bound empty tree. The naive RFC-shaped tree and `IngressTreeBuilder` both produce these values. `src/tests/ingress.rs` pins them.

| Geometry | `ingress_empty(S, h)` | final signer chunk root | range witness | ingress root |
| --- | --- | --- | --- | --- |
| testing (`chunk_size = 32`, SPC 4) | `c8a4e178b94e81172bbf7ac551345f867923553d913d1117fa89b5db5c468981` | `6f95d71fe8d656c48be58ff6a833f27b948614e5fa8cd2579db5d1b520579abc` | `c1e270d46f6df8664cb2ddf15f94c21632be292f61b273c9d50819fd2f8744fb` | `240e58826a0a67a9eb327072d01ba3b803eacf93b749de4e78f492a4cbb13b80` |
| mainnet (`chunk_size = 262144`, SPC 64) | `91c83c94b2468deab83b0787aa097721ee7213eae402d4d5f1eedc9b550dec7a` | `c03a65ba089dd5e6f38cb32120e98cbb84cf1be04a385c538f390460fc956004` | `5416f0e61c02aaa98bda7481c7e6430e3790f412638a8cd7cba99bd18e10b9cd` | `3a0d7aed1da23b1129fbaf0ff9b6024782bd64bdf97d2d5c04bb70eb635e0fa1` |

For both geometries:

```
ingress_segment_leaf(S, "segment") = d4a5d9c963c1b6512666f349874648ad2ddf99021caf54c4bb904e67f59c3002
ingress_empty(S, 0)                 = e95d8578c805f3ff8db7bc8067286b39dc774a51f607fe71616e8b2a06f2280d
```

**Full shared set.** The shared vector files under `crates/data-tree/vectors/` are generated by `examples/gen_vectors.rs` (`cargo run -p irys-data-tree --example gen_vectors -- <out_dir>`). `tests/integration/vectors.rs` checks them. These generated files are `chunk_proofs.json`, `ingress.json`, `multi_segment.json`, `negative.json`, `noted_tree.json`, `primitives.json`, `roots_mainnet.json`, `roots_testing.json`, `segment_proofs.json`, `segment_range_negative.json`, `segment_range_proofs.json`, and `tx_root.json`. `ingress-independent.json` is a separate implementation's signer-bound set. `tests/python/ingress_ref.py` writes all its output fields. That script uses the Python standard library only and is written from this spec only (§2–§5, §12). It reads no crate source. CI does not run it. Run it again after a change to those hashes. `tests/integration/ingress_independent.rs` checks all 39 cases and both paired verifiers against the file. Do not regenerate the file with the crate.

| Group | Cases |
| --- | --- |
| Primitives | `leaf` of 0, 1, 4,095 and 4,096 B; `node`; `size_witness` of 1, 4,096, 262,144, 917,504, `2^40` and 5 TiB; `empty(0..=8)`; `chunk_key` at `c` = 0, 1, `2^24`, and the printed `c` = 3; `chunk_leaf` at `(c, R)` = `(0, leaf(""))`, `(1, empty(6))`, `(2^24, empty(6))`, `(20,971,519, empty(6))`, and the printed `(3, R_3)` of `n = 112` |
| Roots, mainnet geometry | `data_size` 1; 4,095; 4,096; 4,097; 262,143; 262,144; 262,145; 524,288; 786,432; 917,504; 1,310,720; `C` = 8, 9, 16, 17; 1 GiB; 1 GiB + 1. Each with `i mod 251` bytes and with all-zero bytes. Output: chunk roots, chunk leaves, `data_root`, `size_witness`, `data_commitment` |
| Roots, test geometry | `chunk_size` 32, SPC 4: `data_size` 1, 8, 9, 32, 33, 112, 157. Same output |
| Chunk proofs | every chunk for `C ≤ 17`; chunks 0, 2,047 and 4,095 of 1 GiB; `C = 5`, `c = 4` (one sibling, then the size witness); every chunk of the printed testing upload `n` = 112. `size_proof` is true for `rightmost_chunk(n)` (§5); every upload has that case |
| Signer-bound ingress | testing and mainnet geometry; `n = chunk_size + 1`; signer `0x31` repeated 20 times; range `[0, 2)`; output: data commitment, range witness, and ingress root |
| Segment proofs | every segment for `C ≤ 2`; for 917,504: `(3, 5)`, `(3, 31)` (last full), `(3, 32)` (first empty), `(3, 63)`; the partial segment `(0, 1)` of 4,097 B; the printed testing proof `(n = 112, c = 3, j = 1)`; testing geometry, `n = 20`, segments 0 and 1, under the commitment whose leaf 3 is not `empty(0)` (§5). `size_proof` is true for `rightmost_segment(n)` (§5); every upload under an honest commitment has that case |
| Segment range proofs | testing geometry, `n = 117`: one segment; a range inside one chunk; a range across a chunk boundary; one whole chunk; multiple chunks; the first segment; the last partial segment; and the whole data. The one-segment proof equals the segment-proof format |
| Multi-segment | option B. In one chunk, `m` = 1, 2, 4 and 64: each case is `m` segment proofs (the `h` in-chunk siblings each) and one shared chunk proof. The full segment proof is those siblings concatenated with the chunk proof, including when `C = 1`. An adjacent pair in one chunk. A pair in two chunks, which is two chunk proofs |
| Negative | wrong `data_size` with the same `C` and with another `C`; `c ≥ C`; proof one hash too long and too short; empty proof for `C > 1`; chunk length ±1; one flipped bit per sibling; a zero-padded segment; `data_size = 0`; a valid proof shown at another index with different bytes; a 64 B segment equal to `l ‖ r`; a commitment re-derived from an unauthenticated pair (§6); a pinned sibling that is not `empty(ℓ)`, one at level 0 and one at a higher level, each under its malicious commitment; test geometry, `n = 20`, a hash other than `empty(0)` at leaf 3: segments 0 and 1 verify and segments 2 and 3 fail (§5); an honest chunk proof and an honest segment proof whose last hash is `size_witness(G, n+1)`; `n = 96` chunk 2 shown as chunk 1 of `n' = 64` against the re-derived commitment (§6); `size_proof_wrong_size`: for `n` in {1, 8, 9, 32, 33, 112, 157}, test geometry, the honest rightmost chunk proof and rightmost segment proof of the `n'`-byte upload against the re-derived commitment for `n'`, for `n' = n − 1`, `n + 1`, the nearest size with another `C`, and the nearest segment boundary with the same `C`; `chunk_root_as_leaf`: a one-chunk proof against a commitment built from `R_0` instead of `chunk_leaf(0, R_0)`; `rightmost_segment_padding_slot`: `n = 20`, claimed `n' = 25` (`s' = 4`, `j = 3`, one byte), the honest siblings of position 3 and the re-derived commitment for 25, which fails because the honest leaf 3 is `leaf("")`. Each of the last four fails with `CommitmentMismatch` |
| Noted tree | positive trees with 0, 1, 2, 3, 5, and 8 leaves; first, middle, and last proofs for each applicable non-empty shape. The empty tree root is 32 zero bytes and has no proof. Negative cases use a wrong leaf index, a wrong leaf count that changes the path length, a wrong count with the same path shape (`N = 3` against `N = 4`), one bad note for each of rules a, b, and c in §13 (each against the count root of that mutated proof), one extra step, one missing step, `leaf_index >= leaf_count`, a non-zero root when the leaf count is 0, and a leaf count of `2^32` |
| Transaction root | plain RFC 9162 trees with 0, 1, 2, 3, 5, 8, and 100 entries; first, middle, and last paths for each non-empty shape. The empty root is 32 zero bytes and has no path. Each path has its block-relative start, authenticated block total, and 32-byte siblings. Publish sizes sit above 2^32 and are not exact in binary64. One entry has a prefix above 2^32. One path is index 0 of `N = u32::MAX`, plus a flipped sibling and a short path. One honest tree gives its second entry another chunk size. Rejected paths: zero chunk size, zero data size, nonzero index-0 start, last end not equal to the block total, end past the block total, and a trusted offset that is not the path start. The reference decodes the 16-byte path header itself |

## 11. Decision log

The log is append-only. Each table keeps the order in which its rows were added. A new row goes at the end of that table. Dates are not re-sorted. A row is not reworded, except that terms removed from the protocol may be redacted. A superseded row gets a final `superseded YYYY-MM-DD: <one line>` annotation. This table binds the data tree.

**Decided — the data tree (binding).**

| Date | Decision |
| --- | --- |
| 2026-12-10 | Data tree geometry is only `(chunk_size, segments_per_chunk)`. The tree accepts up to `MAX_CHUNK_COUNT = 2^32 − 1`, the be32 chunk-index limit. Maximum transaction size remains a consumer admission rule, because lowering an admission cap must never make stored transactions unverifiable or unminable. |
| 2026-10-21 | Q1. Proof order is leaf to root, and leaf to root is the default order for every proof in the protocol. Compression is not a reason to pick an order: the measured gap comes from where the constant row bytes sit, not from the order (Appendix A.1) |
| 2026-10-21 | Q2. A multi-segment answer is independent segment proofs that share one chunk proof. superseded 2026-12-08: one boundary proof now covers a consecutive segment range. |
| 2026-10-21 | Q5. The size witness covers `data_size` only. Geometry is already on the consensus surface a client needs before it can verify, so the commitment does not repeat it. superseded 2026-10-22: the size witness now binds the geometry. |
| 2026-10-21 | Q10. Every proof ends with `size_witness(n)`, leaf to root, so the witness is the last hash. A chunk proof is the chunk-level siblings then the witness: `32 × (depth(c, C) + 1)` bytes, and for `C = 1` it is `[size_witness(n)]`. A segment proof is the `h` in-chunk siblings then that chunk proof. Plain concatenation is the full segment proof in every case, including one chunk. The verifier checks the length, requires the last hash to equal `size_witness` computed from the `data_size` it is checking, and does not climb until that matches. It then climbs the siblings and requires `node(root, size_witness(n))` to equal the commitment. A sibling-only proof of a one-leaf tree is empty, and containers that store or sign proofs confuse empty with missing: a header binding with empty lists becomes absent, nested inner proofs are skipped when empty, and `ChunkWithProof.proof` defaults to empty. Witness-last costs 32 B per proof on the wire. In a storage-module row the witness is the same for every chunk of an upload, so LZ4 shares it. Rejected: leaf-first for every proof, which adds 32 B per proof and per storage row, and the leaf differs per row so LZ4 cannot share it; and a leaf only when the proof would otherwise be empty, which is a special-case branch. superseded 2026-12-08: the commitment has its own domain and the witness binds geometry. |
| 2026-10-19 | Initial one-byte domain registry and `segments_per_chunk ≤ 256`. superseded 2026-12-14: tagged hash names replace the one-byte registry. |
| 2026-10-18 | Chunk identity is `chunk_key(data_commitment, c)` |
| 2026-10-18 | `segments_per_chunk` is a validated consensus config field (64 on mainnet and testnet, 4 in `testing()`) |
| 2026-10-18 | Names: `data_tree_root`, `size_witness`, `data_commitment`; `data_root` means v1 only; a newtype per value |
| 2026-10-18 | Witness layout: `data_commitment = node(data_root, size_witness)`, the size witness as the root's right child. superseded 2026-12-08: the commitment uses its own domain. |
| 2026-10-22 | A segment proof pins each in-chunk sibling whose subtree lies entirely past the data to `empty(ℓ)` (§5). The subtree starts at `start = ((j >> ℓ) ^ 1) << ℓ`. It is pinned when `start ≥ ceil(chunk_len(n, c) / segment_size)`. Those indexes follow from `(n, c, j)` before the climb. Honest proofs already carry `empty(ℓ)` there. Without the pin, a last chunk can put another hash in that position: every data segment of the chunk verifies, and no bytes pass `verify_chunk`. Segment proofs would then miss a chunk with no preimage |
| 2026-10-22 | The size witness binds size and geometry. The name stays `size_witness`. Its message is `be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk)` (18 B). Every field is fixed width, so distinct `(data_size, chunk_size, segments_per_chunk)` give distinct messages. A commitment and a `chunk_key` are specific to one geometry. Two geometries that split the same bytes do not share a key. A change of `chunk_size` or `segments_per_chunk` does not alias those keys, so that change needs no reset and no re-key. Geometry stays on the consensus surface a client already has. The witness repeats it, so a commitment describes its own geometry. Supersedes Q5. superseded 2026-12-08: the commitment no longer uses the internal-node formula. |
| 2026-10-22 | The empty-sibling pin does not fail every data segment of a malformed last chunk. It applies only to a sibling whose subtree lies entirely past the data (§5). A bad hash in an empty leaf of a mixed sibling is not opened. Other data segments of that chunk still verify. Test geometry, `n = 20`, SPC 4: segments 0 and 1 verify, and segments 2 and 3 fail. The rightmost data segment's path meets every empty leaf, for every power-of-two `segments_per_chunk` in `1..=256` and every data-segment count, so that proof fails. `verify_chunk` fails for every byte string of length `chunk_len`. Rejecting the mixed sibling would reject an honest proof. The 2026-10-22 empty-sibling row's "every data segment verifies" is the tree with the pin removed. It is not the result of this check |
| 2026-10-22 | Size-witness formula. The witness in Q10 is `size_witness(G, n)`. See the row that supersedes Q5. The verifier computes it from `G` and `n`. It checks the derived data commitment. Q10's witness-last rule stays. superseded 2026-12-08: the derived commitment uses its own domain. |
| 2026-10-28 | The chunk-level leaf is the chunk-leaf tagged hash of `be32(c) ‖ R_c`. The chunk root `R_c` keeps its meaning and the chunk level keeps its shape. A proof has the same length and layout. Its chunk-level sibling hashes change; its in-chunk siblings and size witness do not. The verifier hashes the chunk root with its index before the chunk-level climb. A chunk root shown at another index fails at the leaf. A verified proof of the rightmost chunk, or of the rightmost data segment, is a size proof: no other `n` passes against that root (§9). `chunk_key` stays over the commitment and the index: the chunk leaf does not cover the commitment. Considered and rejected: the index in every segment leaf, which costs SPC hashes of index bytes per chunk and pins nothing the chunk leaf does not; the chunk count in the chunk leaf, which the index and the all-left rightmost path already fix. superseded 2026-12-08: the commitment no longer uses the internal-node formula. |
| 2026-10-28 | A consumer signs `data_root` and `data_size` and derives `data_commitment` (§6). It does not sign the commitment beside a separate size. A separate size can disagree with the size inside the commitment, and a verifier cannot check it without the root. The divergent record shares the honest record's key, so state bound only to the commitment (a signature over it, a key-scoped row) also covers the divergent record, and the divergent size reaches size-scoped state. A derived commitment cannot disagree with the signed size. Considered and rejected: signing the commitment directly to bind the geometry in the signature. Neither form authenticates a geometry that the consumer chooses. The node gets the geometry from trusted consensus configuration. |
| 2026-12-08 | A segment range proof stores only boundary siblings. It lists in-chunk boundaries for each covered chunk, then chunk-level boundaries, then the size witness. Within one level, the left boundary is first. This order lets the verifier consume hashes while it rebuilds the range from leaves to root. For one segment that contains data, each level has the same one sibling as the segment proof, so the proof bytes are identical. The segment verifier also accepts an empty segment in a valid chunk. The range verifier rejects an empty range and a first segment at or after the data-segment count. Considered and rejected: a recursive subtree order, which does not make the one-segment equality direct; and independent segment proofs, which repeat shared siblings. |
| 2026-12-08 | A noted tree is an index for leaves that have no fixed position. Each leaf has a positive size. Its note is its cumulative exclusive end. A proof opens the leaf value and proves the byte range of that leaf. The node ledger `tx_root` is the last v1 tree in the proof chain. It has no domain tags, it uses double hashing, and its proof walk ignores note bytes. The ledger `tx_root` will use the noted tree. The external gateway uses the same noted tree for its bundle root, so both repositories use the same format and vectors. superseded 2026-12-14: node and gateway trees use separate tagged domains and units. superseded 2026-12-15: the node `tx_root` does not use the noted tree. |
| 2026-12-08 | A noted proof gets every direction from `(leaf_index, leaf_count)` with the RFC 9162 walk. Pivots do not select directions. This rule matches the chunk-level climb, binds the leaf index and the tree shape, and permits one verifier design in the node and the gateway. |
| 2026-12-08 | `leaf_index` and `leaf_count` are verifier inputs, as they are for chunk proofs. A stored transaction path is kept for each chunk. If the path stored both values, each storage row would use 8 more bytes. A receipt carries both values beside the proof. The verifier checks them against the block transaction list. |
| 2026-12-08 | Noted-tree note checks are consistency checks. They do not select the path. The tree has no root wrapper and does not commit a separate total. The raw total is not in the block header. A receipt needs the proven range of its leaf. It does not need a total from the root. superseded 2026-12-11: the non-empty root binds the leaf count. |
| 2026-12-08 | The data commitment uses its own domain. It does not use the internal-node domain. A commitment that uses the node form can also be named as a tree root for an honest upload of `2^k` chunks. No hash work is necessary to name it, and its chunks open under that name. A store or an API that keeps tree roots and commitments together can then use one type as the other type. The distinct domain makes the two constructions different. Proof bytes do not change. Commitments, chunk keys, and values derived from them change. This rule supersedes the commitment formulas in the 2026-10-18 witness-layout row, Q10, the 2026-10-22 size-witness rows, and the 2026-10-28 chunk-leaf row. superseded 2026-12-14: tagged names replace the domain registry. |
| 2026-12-11 | A shared one-byte registry assigned the ledger, noted-tree, ingress-tree, and data-commitment domains. This row superseded the 2026-12-08 commitment-domain row. superseded 2026-12-14: tagged hash names replace the shared registry. |
| 2026-12-11 | The non-empty noted root applies the noted count-root domain to `inner_root ‖ be32(leaf_count)`. The verifier already has the leaf count, so this costs one hash and no proof bytes. It closes the shape ambiguity and lets the root alone fix the tree shape and count. Receipts remain valid if headers later drop the transaction id list. The root has no total-size witness. The last leaf's note proves the total, the raw total is not in the header, and a second total could disagree with the notes. This row supersedes the 2026-12-08 noted-tree note-checks row where that row says the tree has no root wrapper. superseded 2026-12-14: transaction receipts also anchor the prior signed ledger total. |
| 2026-12-11 | An empty noted tree has leaf count 0 and a root of 32 zero bytes. The count wrapper is not applied. An empty ledger uses this root, so the wrapper must not change it. A proof has no leaf to open, so every leaf index fails. |
| 2026-12-11 | The node and gateway codec use separate one-byte domain spaces. This row superseded the shared registry row. superseded 2026-12-14: product-owned tagged names replace both spaces. |
| 2026-12-14 | Noted-tree sizes are unit-agnostic. A node ledger `tx_root` leaf has size `ceil(data_size / chunk_size)`, so its notes are cumulative chunk counts within the block ledger entry. The gateway bundle root continues to use byte sizes. A node proof now gives the transaction's block chunk range directly. Adding the previous block's ledger `total_chunks` to the proved start gives the absolute ledger chunk offset. This row supersedes the 2026-12-08 noted-tree row where it makes the node `tx_root` notes raw byte sizes. superseded 2026-12-15 for the node `tx_root`. |
| 2026-12-14 | The node replaces every one-byte domain registry with BIP-340 tagged hashes. Names are self-describing, need no numeric allocation, avoid cross-team registry collisions through the `irys/l1/` and `irys/bundle/` ownership prefixes, and carry message-layout versions. The construction is widely known. A cached 64-byte name prefix keeps the same SHA-256 block count as the former byte prefix. This row supersedes every one-byte registry row. |
| 2026-12-14 | A hash name states the exact value it produces. Per-root tree names separate the node `tx_root` and Bundle V2 roots at the tree level. The product version follows the product name. All parts of one product share that version and change together. A change bumps only that product. This keeps one product's parts in step and does not re-key unchanged products. This matters for long-lived identities such as data commitments and chunk keys. |
| 2026-12-14 | The ingress tree uses `irys/l1/ingress-root/v1/node` for every internal node, every empty subtree, and the final range-root/witness node. Offset-annotated roots and proofs carry their tree domain in their Rust types, and each domain derives its entry value and width. Transaction entry is the name for the 85-byte value; leaf names refer only to tree leaves. |
| 2026-12-14 | A transaction receipt carries `leaf_index` and `leaf_count`. Header verification requires both hints to equal the signed transaction-list position and count. A verifier that trusts its block index may instead use the receipt hints with the indexed `tx_root`, current ledger total, and previous ledger total. The count root binds `leaf_count`. Another `leaf_index` cannot authenticate this transaction because the transaction entry binds `tx_id`, and consensus rejects a repeated transaction ID in one ledger. This row supersedes the 2026-12-08 receipt-hint row where that row requires the block transaction list for every verification. |
| 2026-12-15 | The node ledger `tx_root` uses a plain RFC 9162 tree (§13.5), not the noted tree. Pivots let a verifier check that ranges do not overlap under a root that nobody validated. A node rebuilds `tx_root` and `total_chunks` from the transaction list, so pivots add nothing for a root from a validated block. A leaf binds the entry, `start` and `end`. The `end` value makes a wrong geometry fail when it changes the chunk count. The count root binds `N` and the block total, so each proof gives the total. Given up: non-overlap of two accepted proofs under a root from an unvalidated block, and a walk to a leaf by offset. The gateway bundle root keeps the noted tree. |
| 2026-12-15 | Name: the v2 root is `data_root`, not `data_tree_root`. It is the common name, and the node builds no v1 data trees. `data_commitment` and the newtype per value stay |

Status: binding. The last chunk is a perfect subtree with empty leaves, and the chunk level keeps today's RFC 6962 shape over chunk leaves. Those shape rules are part of the confirmed data tree. They are not a separate log row.

## 12. Signer-bound ingress tree

This section is normative. An ingress root commits one signer to the exact segment bytes in one non-empty, half-open chunk range. It reuses the geometry, perfect in-chunk shape, and RFC 9162 chunk-level shape defined above, with the ingress node name from §3. It does not reuse the data-tree node name or the v1 offset-note ingress tree.

### 12.1 Inputs and range witness

Let:

- `D` be an anchored `data_commitment` under geometry `G`;
- `n` be the upload byte size;
- `S` be the 20-byte signer address;
- `C = G.chunk_count(n)`;
- `[chunk_start, chunk_end)` be absolute, transaction-relative chunk indexes.

The range must satisfy `chunk_start < chunk_end <= C`. Validate this before computing either subtraction below. All multiplication and subtraction is checked.

```
chunk_count = chunk_end - chunk_start
range_start = chunk_start * chunk_size
range_end   = min(n, chunk_end * chunk_size)
range_size  = range_end - range_start

ingress_range_witness(G, D, n, S, chunk_start, chunk_end) =
    tagged_hash("irys/l1/ingress-root/v1/range-witness",
        D ‖ be64(n) ‖ be64(chunk_size) ‖ be16(SPC) ‖ S
          ‖ be32(chunk_start) ‖ be32(chunk_count) ‖ be64(range_size))
```

The witness has only fixed-width fields. It repeats the size and geometry beside `D`, and binds the signer, absolute start, chunk count, and exact byte size. Pairing an anchored commitment with inconsistent metadata cannot produce an accepted paired opening.

`tx_id` and the proof anchor are not tree inputs. A root is reusable only for the same `(D, S, chunk_start, chunk_end)` under the same geometry and size.

### 12.2 Signer-bound chunk roots

Present segment bytes have length `segment_len(n, c, j)` from §2, hash at that exact length, and are never zero-padded:

```
S_(c,j) = ingress_segment_leaf(S, exact_segment_bytes)
        = tagged_hash("irys/l1/ingress-root/v1/segment-leaf", S ‖ exact_segment_bytes)
```

Unused trailing positions in a short final chunk use signer-bound empty subtrees:

```
ingress_empty(S, 0) = tagged_hash("irys/l1/ingress-root/v1/segment-leaf", S)
ingress_empty(S, k) = ingress_node(ingress_empty(S, k - 1),
                                   ingress_empty(S, k - 1))
```

An implementation precomputes heights `0..=h` in `h + 1` hashes for one signer. Fold all `SPC = geometry.segments_per_chunk()` positions into the same perfect binary tree used by a data chunk: pair adjacent leaves left to right at every level. Because `SPC` is a power of two, this is also `T` over those positions. It is not a chained left fold. The result is the signer-bound chunk root `R_c^(S)`. Wrap it with the absolute chunk index:

```
L_c = ingress_chunk_leaf(c, R_c^(S))
    = tagged_hash("irys/l1/ingress-root/v1/chunk-leaf", be32(c) ‖ R_c^(S))
```

No rule uses the literal values 64 or 6. It uses `SPC` and `h = geometry.height()`.

### 12.3 Range tree and incremental builder

Combine `L_chunk_start ..= L_(chunk_end-1)` with the RFC 9162 shape from §4: pair left to right and carry an unpaired rightmost node unchanged. Let that result be `range_tree_root`. The final root always appends the range witness:

```
ingress_root = ingress_node(range_tree_root, ingress_range_witness(...))
```

A one-chunk range still has this final node. Its `range_tree_root` is its `ingress_chunk_leaf`.

`IngressTreeBuilder::new(G, D, n, S, chunk_start, chunk_end)` validates the fixed range before hashing. Each push corresponds to the next absolute chunk index `c`; this is the transaction-relative `TxChunkOffset` used in the `ingress_chunk_leaf` preimage. `push_chunk(bytes)` requires exactly `Geometry::chunk_len(n, c)` bytes, hashes the exact signer-bound segment leaves, and fills only the unused tail with signer-bound empties. `push_signer_chunk_root(root, chunk_len)` requires the same exact length and wraps the supplied signer-bound chunk root with `c`. The latter is the compact-cache path. The builder cannot validate a supplied root: the caller must compute it from chunk bytes that the caller verified against `D`, using the same signer and geometry. A root supplied from any other bytes is invalid input even if `chunk_len` matches.

The builder requires exactly `chunk_end - chunk_start` successful pushes. It keeps a binary-counter frontier of at most one peak per level: a push starts at level 0 and carries `ingress_node(old_peak, new_hash)` through occupied levels. Memory is `O(log chunk_count)`. `finish` visits occupied peaks from lowest to highest, which is rightmost to leftmost, and sets `acc = ingress_node(left_peak, acc)`. This is the RFC shape for odd and non-power-of-two counts. It appends the range witness only after that fold.

### 12.4 Paired chunk opening

`verify_ingress_chunk` accepts the opened chunk bytes, a normal `data_path`, and an `ingress_path`. It verifies both the anchored data commitment and ingress root. It never verifies an ingress root without also verifying the bytes against `D` with `verify_chunk`.

For absolute chunk index `c`, define `r = c - chunk_start`. The ingress path is the RFC range siblings for `(r, chunk_count)`, leaf to root, followed by the 32-byte `ingress_range_witness`. Its exact length is:

```
32 * (depth(r, chunk_count) + 1)
```

The path is non-empty for a one-chunk range and then contains only the witness. The normal `data_path` is the complete chunk proof from §5, including its final size witness. The verifier checks `n`, then `c < C`, then the range and `chunk_start <= c < chunk_end`, exact chunk byte length, exact data-path length, and exact ingress-path length before hashing. Thus `c >= C` returns `ChunkIndexOutOfRange` before the selected-range check. A valid upload index outside the selected range fails the paired binding. It then:

1. calls `verify_chunk(G, D, n, c, bytes, data_path)`;
2. requires the final ingress hash to equal its own range witness;
3. hashes the exact bytes into `R_c^(S)` and forms `ingress_chunk_leaf(c, R_c^(S))`;
4. climbs the range siblings with relative index `r`;
5. requires `ingress_node(range_tree_root, witness) == ingress_root`.

### 12.5 Paired segment opening

`verify_ingress_segment` accepts one exact segment, its normal data-tree segment path, and an ingress path. The normal `data_path` is the complete segment proof from §5: `h` data-tree in-chunk siblings, chunk-level siblings, and the final size witness. Its length is `32 * (h + depth(c, C) + 1)`. It verifies the segment against both roots. The ingress path contains `h = geometry.height()` signer-bound in-chunk siblings in level order starting with level 0, the RFC range siblings for `r`, and the range witness as its final hash. Its exact length is:

```
32 * (h + depth(r, chunk_count) + 1)
```

Before hashing, the verifier performs every size, range, index, byte-length, and path-length check. In particular, the sampled segment index must be below the chunk's real segment count:

```
real_segment_count = ceil(Geometry::chunk_len(n, c) / geometry.segment_size())
j < real_segment_count
```

Checking only `j < geometry.segments_per_chunk()` is invalid for a short final chunk. Padding positions are not sampling targets.

After `verify_segment(G, D, n, c, j, bytes, data_path)` succeeds, the verifier first requires the ingress path's final hash to equal `ingress_range_witness(G, D, n, S, chunk_start, chunk_end)`. It does not hash the ingress leaf or climb before this check.

It then starts at `ingress_segment_leaf(S, bytes)` and processes the `h` in-chunk siblings, level 0 first. At level `k`, the running index is `j >> k`; even means the sibling is on the right and odd means it is on the left. The sibling subtree starts at

```
sibling_start = ((j >> k) ^ 1) << k
```

When `sibling_start >= real_segment_count`, the whole sibling subtree is unused and the supplied hash must equal `ingress_empty(S, k)`. A mixed subtree whose start is below `real_segment_count` is not pinned. After the in-chunk climb, the verifier forms `ingress_chunk_leaf(c, R_c^(S))`, climbs the range siblings with relative index `r`, appends the already checked witness as the right child, and compares the final ingress root. A bad data path, signer, empty-tail sibling, range witness, or ingress climb fails the paired opening. These are raw verifier inputs; any container encoding for a larger proof format is outside this crate.

## 13. Noted tree

The noted tree is an offset-annotated Merkle tree. It is for an index whose leaves have no fixed position. Each leaf is a 32-byte value and a positive size. A proof of a leaf also proves its half-open range. The tree does not define the unit of that range.

The tree is generic over three caller-supplied tagged-hash names: leaf, node, and count root. One domain container supplies all three. A built tree and its verifier use the same container, so the domain is fixed by type.

The Bundle V2 codec in the gateway uses the generic noted tree. It sizes leaves in bytes and uses `irys/bundle/root/v1/leaf`, `irys/bundle/root/v1/node`, and `irys/bundle/root/v1/count`. Each verifier rebuilds every leaf value from its complete preimage.

### 13.1 Hashes and shape

```
noted_leaf(domain, value, end) = tagged_hash(domain.leaf, value ‖ be64(end))
noted_node(domain, left, right, pivot) = tagged_hash(domain.node,
    left ‖ right ‖ be64(pivot))
noted_count_root(domain, inner_root, leaf_count) = tagged_hash(domain.count,
    inner_root ‖ be32(leaf_count))    when leaf_count > 0
                                         = 32 zero bytes when leaf_count = 0
```

When `leaf_count` is 0, the result ignores `inner_root`. The noted-leaf message is 40 bytes. The noted-node message is 72 bytes. The count-root message is 36 bytes when `leaf_count` is greater than 0. `end` is the cumulative exclusive end. It is the sum of the sizes from the first leaf through this leaf. `pivot` is the left child's end. Both notes are big-endian `u64` values. The leaf count must fit in `u32`.

The shape is the RFC 9162 shape. For `n` leaves, `k` is the largest power of two that is strictly below `n`.

```
T(domain, L):
    if |L| == 1: return noted_leaf(domain, L[0].value, L[0].end)
    k = largest power of two below |L|
    return noted_node(domain, T(domain, L[0..k]), T(domain, L[k..]), L[k - 1].end)

root(domain, L) = 32 zero bytes                                if |L| = 0
                = noted_count_root(domain, T(domain, L), |L|)  if |L| > 0
```

A one-leaf inner tree is its noted leaf hash. The count root wraps every non-empty inner tree, including a one-leaf tree. An empty leaf list has a root of 32 zero bytes. The builder does not apply the count wrapper. It rejects a leaf count above `u32::MAX`. It rejects a size of 0 at every position. It uses checked addition for each cumulative end. It rejects a sum that is greater than `u64::MAX`.

### 13.2 Proof format

A proof is leaf to root. The first step is:

```
value[32] ‖ be64(end)
```

Each later step is:

```
sibling[32] ‖ be64(pivot)
```

Each step is 40 bytes. `leaf_index` and `leaf_count` are verifier inputs. They are not proof bytes. Let `depth(leaf_index, leaf_count)` be the RFC 9162 path length. The exact proof length is:

```
40 + 40 × depth(leaf_index, leaf_count)
```

The verifier rejects any other length before it hashes. It rejects a count above `u32::MAX` and `leaf_index >= leaf_count`. For `leaf_count == 0` the root must be 32 zero bytes. There is no leaf, so the path check then fails. The verifier does not hash a proof for an empty tree.

### 13.3 Verification

The verifier does these steps in order:

1. If `leaf_count` is 0, require the supplied root to be 32 zero bytes. Then reject the path: no leaf index is valid. Do not apply the count wrapper. Otherwise check that `leaf_count` fits in `u32` and that `leaf_index < leaf_count`.
2. Compute the RFC 9162 depth. Check the exact proof length.
3. Read the leaf value and `end`. Require `end > 0`. Start with `noted_leaf(domain, value, end)`.
4. Get all directions from `(leaf_index, leaf_count)` with the RFC 9162 inclusion walk. A pivot does not select a direction.
5. Walk from the leaf to the root. Apply these note rules:
   a. The leaf `start` is the pivot of the first step where the current node is a right child. If there is no such step, `start` is 0. Require `start < end`.
   b. At a right-child step, the sibling is on the left. The first pivot is `start`. Each later right-child pivot is strictly below the previous right-child pivot. Each right-child pivot is greater than 0. These checks show that each left sibling is non-empty.
   c. At a left-child step, the sibling is on the right. The first pivot equals the leaf `end`. Each later left-child pivot is strictly above the previous left-child pivot. Each left-child pivot is less than `u64::MAX`. These checks show that each right sibling is non-empty.
6. At a right-child step, compute `noted_node(domain, sibling, current, pivot)`. At a left-child step, compute `noted_node(domain, current, sibling, pivot)`.
7. Let the computed value be `inner_root`. Compute `noted_count_root(domain, inner_root, leaf_count)`.
8. Require the count root to equal the supplied root.
9. Derive the expected entry value from the domain's complete entry. Require it to equal the opened value.
10. Derive the expected entry width from the domain. Require `end - start` to equal that width.

The result is the proven range `[start, end)`.

The caller applies these rules that are not part of the verifier:

- Take `leaf_index` and `leaf_count` from the containing protocol data, such as the block's transaction list. They are not proof bytes. The count root binds `leaf_count`, so another count fails even when it gives the same path shape.
- If the caller knows the total and `leaf_index == leaf_count - 1`, require `end == total`.
- Apply any protocol-specific range rule.

### 13.4 Cost

For zero leaves the builder hashes nothing and returns 32 zero bytes. For `n > 0` leaves, the builder hashes `n` leaves, `n - 1` nodes, and one count root. It uses `O(n)` memory. A proof has `depth + 1` steps and uses `40 × (depth + 1)` bytes. Verification hashes one leaf, one node for each path step, and one count root. It uses `O(depth)` proof bytes and constant working memory. An empty path check hashes nothing.

### 13.5 Plain transaction-root tree

The node ledger `tx_root` uses a plain RFC 9162 tree. It does not use the generic noted-tree proof. Plain siblings reduce proof size, while block validation rebuilds the root and ledger total from the ordered transaction list.

Let `N` be the transaction count. For entry `i`, let `width_i = ceil(data_size_i / chunk_size)`, `start_i` be the sum of earlier widths, and `end_i = start_i + width_i`. Geometry comes from trusted consensus configuration.

```
entry_i = tagged_hash("irys/l1/tx-root/v2/tx-entry",
    be32(ledger_id) ‖ tx_id ‖ data_root ‖ be64(data_size)
      ‖ be64(prefix_size) ‖ u8(metadata_format))
leaf_i = tagged_hash("irys/l1/tx-root/v2/leaf",
    entry_i ‖ be64(start_i) ‖ be64(end_i))
tx_node(left, right) = tagged_hash("irys/l1/tx-root/v2/node", left ‖ right)
tx_root = tagged_hash("irys/l1/tx-root/v2/count",
    inner_root ‖ be32(N) ‖ be64(block_total_chunks))  when N > 0
        = 32 zero bytes                                 when N = 0
```

The inner tree uses the RFC 9162 split rule from §13.1, with `tx_node` and no pivots. The count root binds both `N` and the sum of widths. The builder rejects `N > u32::MAX`. On each entry it rejects zero `chunk_size`, zero `data_size`, and arithmetic overflow. An empty entry list has no geometry to check, so `chunk_size` 0 is accepted and the root is 32 zero bytes.

A path is leaf to root:

```
be64(start) ‖ be64(block_total_chunks) ‖ sibling_0 ‖ ... ‖ sibling_(depth-1)
```

Its exact length is `16 + 32 × depth(index, N)`. The verifier checks this length before it hashes. It requires `1 <= N <= u32::MAX` and `index < N`. It rejects every inclusion check when `N = 0`. It derives the width with overflow-safe ceiling division, computes `end` with checked addition, and requires `end <= block_total_chunks`. The first leaf must start at 0. The last leaf must end at `block_total_chunks`. It gets every direction from only `(index, N)`, climbs the siblings, applies the count root, and compares the trusted root. It returns `[start, end)` and the authenticated block total. The at-offset form also requires `start` to equal a trusted offset.

Receipt verification also requires the authenticated block total to equal `total_chunks - previous_total_chunks`, with checked subtraction. PoA validation applies the same rule with the trusted block ledger totals already available to it. Block validation still recomputes `total_chunks`, because the zero root does not bind a total.

A plain proof does not prove that ranges in a root from an unvalidated block are ordered and non-overlapping. Internal offset boundaries are not committed in the path. `[start, end)` is block-relative. Under a validated root, a transaction owns absolute ledger offset `X` when `X.checked_sub(previous_total)` succeeds and the result lies in `[start, end)`. Previous total 17 and range `[1, 4)` own ledger offsets `[18, 21)`.

No fraud proof is defined for a malformed range layout. One can be added without a format change because each leaf binds `start` and `end`, and the count root binds `N` and `block_total_chunks`.

`tx_root.json` contains the plain roots and paths. The spec-only reference in `tests/integration/spec_reference` derives them from this section and does not import the implementation. It reads `be64(start)` and `be64(block_total_chunks)` from the path header. It does not take those integers from the JSON fields.

## Appendix A. Measurements

### A.1 Proof order and RocksDB compression

This measures the stored size of leaf-to-root and root-to-leaf chunk proofs under LZ4, and the effect of the row trailer.

**Rows.** 65,536 proofs, mainnet geometry (`chunk_size` 262,144, SPC 64). The one-upload case is one 16 GiB upload. Every proof has depth 16. The measured sibling list, without the size witness, is 512 bytes. A raw row is that proof plus a 6-byte trailer: 518 bytes. Value-only LZ4 stores that row at about 80 bytes.

These measurements used proofs without the size witness (§11 Q10). The witness is identical for every row of an upload, so LZ4 shares it. The tables were not re-run. They also predate the chunk leaf (§3), which changes the hash values but not the proof lengths.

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

**Rebuilding the measurement.** The bench code is not in this repo. Two programs produced the tables. Both use `Geometry::MAINNET` and the streaming builder: `push_chunk_root(leaf(preimage), chunk_size)`, then `finish`, then `chunk_proof`. The preimage is 12 bytes: a `u64` upload id in little-endian, then the chunk index as a `u32` in little-endian. Leaf to root is the proof the builder returns. Root to leaf lists those 32-byte hashes from the last hash back to the first.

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
