# Data Tree v2 Specification — ratified, implemented by this crate

This is the only binding document for the data tree and this crate. Everything here is implemented by this crate.

Code in this crate cites a section of this file as "spec §N".

Data tree v2 replaces the v1 `data_root` tree for uploaded data. It drops offset notes, adds 4 KiB segment leaves inside each 256 KiB chunk, and binds size and geometry into the commitment through `size_witness(G, n)`. The signer-bound ingress tree in §12 commits one signer to the exact bytes of a chunk range and supports paired openings against both roots. The noted tree in §13 indexes leaves that have no fixed position. The node ledger `tx_root` uses that tree. §10 names the source of the printed values and of the shared vector files. §11 logs the data-tree decisions.

Change this file in the same commit as the code that implements the change.

## 1. Summary

Chunks stay 256 KiB for storage and transfer. Segments of 4 KiB exist only inside the tree, for proofs. One tree gives chunk proofs, segment proofs and the size.

```
Example: 917,504 bytes = 3.5 chunks, so C = 4.

Commitment           data_commitment = H(0x0c ‖ data_tree_root ‖ size_witness)
(binds data, size,          /                                  \
 and geometry)     data_tree_root                   size_witness(G, size) (§3)
                   /            \
Chunk tree   node(L0, L1)    node(L2, L3)          same shape as v1; leaves are
             /      \         /      \             chunk leaves L_c = chunk_leaf(c, R_c)
            L0      L1       L2      L3
            |       |        |       |             L_c = H(0x08 ‖ be32(c) ‖ R_c)
            R0      R1       R2      R3            chunk roots
            /\      /\       /\      /\
Segment   64 leaves each (4 KiB)    32 data + 32 empty leaves
subtrees  [########][########][########][####....]     # segment with data
                                                       . empty segment, H(0x00)
Data      chunk 0   chunk 1   chunk 2   chunk 3
          256 KiB   256 KiB   256 KiB   128 KiB

A segment proof climbs all three levels: 6 siblings in its segment subtree,
then its siblings in the chunk tree, then the size witness as the last hash.
```

Read it from the bottom up: each chunk's 64 segments hash into a chunk root; each chunk root is hashed with its chunk index into a chunk leaf; the chunk leaves form the chunk tree, whose root is `data_tree_root`; `data_commitment` joins that root with the size witness. Every change, against v1 as it exists today:

| Area | v1 (today) | v2 |
| --- | --- | --- |
| Hash function `H` | SHA-256. Each leaf and node first hashes its parts, then hashes their concatenation (4 SHA-256 calls per node) | SHA-256, one call per leaf or node |
| Leaf | one chunk: `H(H(chunk) ‖ H(note))` | one 4 KiB segment: `H(0x00 ‖ bytes)` |
| Node | `H(H(left) ‖ H(right) ‖ H(note))`, with a 32-byte offset note | `H(0x01 ‖ left ‖ right)`, no note |
| Domain separation | none: a leaf and a node differ only in how many parts they hash | one-byte tags from the L1 registry: `0x00` leaf, `0x01` node, `0x02` size witness, `0x03` chunk key, `0x05` tx-root leaf, `0x06` and `0x07` noted-tree values, `0x08` chunk leaf, `0x09` to `0x0b` signer-bound ingress values, `0x0c` data commitment, `0x0f` to `0x13` reserved for the L1 header signing commitment, `0x14` noted count, and `0xff` the L2 escape (§3, §12, §13) |
| Tree shape | `build_layer`: pair nodes left to right, carry an unpaired node up a level | the same shape at the chunk level; inside each chunk, a perfect subtree of 64 segment leaves, with empty leaves past the data |
| Position in a proof | read from the byte-offset notes | computed from the chunk index `c` and the chunk count `C`; `c` is also hashed into the chunk leaf (§3) |
| Proof contents | at each level, both children and a note (96 B), plus the leaf (64 B) | at each level, only the sibling (32 B), then the size witness (32 B) |
| Proof order | root to leaf | leaf to root: each step is one hash, so the check starts at the leaf and climbs. The size witness is the last hash |
| Chunk proof | 2,464 B at 5 TiB; 64 B for a one-chunk upload | 832 B at 5 TiB; 32 B for a one-chunk upload |
| Segment proof | none | 224 B (one chunk) to 1,024 B (5 TiB) |
| Size | implicit: the note of the rightmost leaf | `size_witness(G, data_size) = H(0x02 ‖ be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk))` (19 B), the last hash of every chunk proof and every segment proof. The verifier requires it to equal its own witness before the climb. The size check takes `(G, data_commitment, data_tree_root, data_size)` and no proof bytes. A verified proof of the rightmost chunk, or of the rightmost data segment, also pins the size without a trusted size field (§9, size proof) |
| Root | `data_root` | `data_tree_root` (over the data) and `data_commitment = H(0x0c ‖ data_tree_root ‖ size_witness)` |
| Sizes per root | many: txs can name one `data_root` with different sizes | one: a `data_commitment` fixes its size and its geometry |
| Chunk identity key | `H(data_path)` | `chunk_key = H(0x03 ‖ data_commitment ‖ be32(c))` |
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
| Domain separation | one-byte tags | a leaf can never be read as a node or a size witness |
| Size from one proof | the chunk index inside the chunk leaf | one verified rightmost proof fixes `n` against a bare `data_tree_root`; a chunk proof of an inner chunk can no longer be shown at another index (§6, §9) |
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
| `data_tree_root` | the root over the data only (`T` below) |
| `size_witness` | `H(0x02 ‖ be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk))` (19 B). It binds size and geometry |
| `data_commitment` | `H(0x0c ‖ data_tree_root ‖ size_witness)`: the identity of a v2 upload |
| `data_root` | the v1 value only. A v2 value is never called `data_root` |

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

Every tagged L1 hash input starts with a one-byte domain tag. This table is the L1 registry for this crate and the node ledger `tx_root`. No tagged L1 preimage starts with `0xff`. L1 also has untagged hashes over raw bytes (for example the packed-chunk hash, the v1 merkle tree, VDF steps, block and tx ids). Their first byte can be any value, so they are not domain-separated from L2 hashes, and L2 must not compare its hashes with them. The gateway owns its own name registry for L2 hashes. `0x0d` and `0x0e` are free. L1 does not list gateway tags. The next free tag after the count root is `0x15`.

| Tag | Name | Preimage | Use |
| --- | --- | --- | --- |
| `0x00` | LEAF | `0x00 ‖ segment bytes` (0 to `segment_size` bytes, exact length) | segment leaf |
| `0x01` | NODE | `0x01 ‖ left ‖ right` (65 B) | every internal node, chunk roots and the root; for `C = 1` the root is the chunk leaf (`0x08`), not a node |
| `0x02` | SIZE | `0x02 ‖ be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk)` (19 B) | size and geometry witness |
| `0x03` | CHUNK_KEY | `0x03 ‖ data_commitment ‖ be32(c)` (37 B) | chunk identity key; not part of the tree |
| `0x04` | TICKET | defined by the segment-PoA spec | mining ticket; not part of the tree |
| `0x05` | TX_ROOT_LEAF_TAG | `0x05 ‖ be32(ledger_id) ‖ tx.id[32] ‖ data_tree_root[32] ‖ be64(data_size) ‖ be64(prefix_size) ‖ metadata_format` (86 B) | node ledger `tx_root` leaf. The 86-byte layout is in `docs/20-datachain/04-transaction-root.md` and in `DataTransactionLedger::tx_root_leaf_fields` (`crates/types/src/block.rs`) |
| `0x06` | NOTED_LEAF | `0x06 ‖ value ‖ be64(end)` (41 B) | noted-tree leaf (§13) |
| `0x07` | NOTED_NODE | `0x07 ‖ left ‖ right ‖ be64(pivot)` (73 B) | noted-tree node (§13) |
| `0x08` | CHUNK_INDEX | `0x08 ‖ be32(c) ‖ R_c` (37 B) | chunk-level leaf: the chunk index and the chunk root |
| `0x09` | INGRESS_SEGMENT | `0x09 ‖ signer[20] ‖ segment_bytes` | signer-bound segment leaf at the segment's exact length |
| `0x0a` | INGRESS_CHUNK | `0x0a ‖ be32(c) ‖ R_c^(S)` (37 B) | absolute chunk index and signer-bound chunk root |
| `0x0b` | INGRESS_RANGE | `0x0b ‖ D ‖ be64(n) ‖ be64(chunk_size) ‖ be16(SPC) ‖ signer[20] ‖ be32(chunk_start) ‖ be32(chunk_count) ‖ be64(range_size)` (87 B) | signer, commitment, geometry, position, count, and byte-size witness for one range |
| `0x0c` | DATA_COMMITMENT | `0x0c ‖ data_tree_root ‖ size_witness` (65 B) | identity of a v2 upload; not an internal tree node |
| `0x0f`–`0x13` | HEADER_SIGNING | draft | L1 header signing commitment (draft, reserved). The miner signs it. |
| `0x14` | NOTED_COUNT | `0x14 ‖ inner_root ‖ be32(leaf_count)` (37 B) | noted-tree count root (§13) |
| `0xff` | L2_ESCAPE | external | External domain. Never an L1 structure. L1 never assigns it. Every hash input that a non-L1 component of the Irys protocol family defines starts with `0xff`. |

```
leaf(bytes)     = H(0x00 ‖ bytes)
node(l, r)      = H(0x01 ‖ l ‖ r)
size_witness(G, n) = H(0x02 ‖ be64(n) ‖ be64(chunk_size) ‖ be16(segments_per_chunk))
empty(0)        = leaf("") = H(0x00)
empty(k)        = node(empty(k−1), empty(k−1))      // empty perfect subtree of height k
chunk_key(D, c) = H(0x03 ‖ D ‖ be32(c))              // D = data_commitment, c = chunk index
chunk_leaf(c, R) = H(0x08 ‖ be32(c) ‖ R)             // c = chunk index, R = chunk root R_c
ingress_segment_leaf(S, bytes) = H(0x09 ‖ S ‖ bytes)
ingress_chunk_leaf(c, R) = H(0x0a ‖ be32(c) ‖ R)
noted_leaf(v, end) = H(0x06 ‖ v ‖ be64(end))          // v = 32-byte value
noted_node(l, r, p) = H(0x07 ‖ l ‖ r ‖ be64(p))       // p = left child's end
data_commitment(T, w) = H(0x0c ‖ T ‖ w)               // T = data_tree_root, w = size_witness
ingress_range_witness(G, D, n, S, chunk_start, chunk_end) =
    H(0x0b ‖ D ‖ be64(n) ‖ be64(chunk_size) ‖ be16(SPC) ‖ S
           ‖ be32(chunk_start) ‖ be32(chunk_count) ‖ be64(range_size))
noted_count_root(inner_root, leaf_count) = H(0x14 ‖ inner_root ‖ be32(leaf_count))
```

- Every preimage is fixed-width fields followed by at most one variable-length field, so no preimage can be read two ways.
- The size witness is 19 B. Every field is fixed width and there is no variable field, so distinct `(data_size, chunk_size, segments_per_chunk)` give distinct preimages. Tag `0x02` at 19 B matches no other row in this registry. A leaf of 18 data bytes is also 19 B and starts with `0x00`. `Geometry::new` requires `chunk_size` to fit in `u64` and `segments_per_chunk` ≤ 256, so `be64` and `be16` store both values with no truncation.
- The witness binds geometry to an anchored commitment. It does not authenticate geometry that a consumer chooses. A signature over only `data_tree_root` and `data_size` does not authenticate geometry. The consumer must get geometry from a trusted source, such as consensus configuration (§6).
- A segment is hashed at its exact length. No padding is ever hashed: `n` bytes and `n` bytes plus zeros give different leaves.
- A segment leaf does not include its index. The fixed shape gives the position (§9).
- The chunk leaf (`0x08`), the chunk key (`0x03`), the ingress chunk leaf (`0x0a`), and the noted count root (`0x14`) are each 37 B. Every field is fixed width. Distinct `(c, R_c)` give distinct chunk-leaf preimages. The four preimages differ in the first byte. A segment of 36 bytes gives a 37 B leaf preimage with tag `0x00`.
- A chunk leaf includes its index. A segment leaf does not. The index makes the chunk-level leaf a function of its position, so a chunk root shown at another index fails (§6, §9).

## 4. Tree

**Chunk subtree.** Every chunk, the last one included, is a perfect binary tree of SPC leaves and height `h`. Leaf `j` is `leaf(segment j)` at its exact length. A segment past the data is `leaf("") = empty(0)`. The chunk root `R_c` depends only on the chunk bytes.

**Chunk level.** Each chunk root is wrapped with its index: `L_c = chunk_leaf(c, R_c)`. The `C` chunk leaves combine into one root with the same shape as today's v1 builder (`build_layer`): pair nodes left to right, and carry an unpaired last node up one level unchanged. Only the node hash changes, to `node()`. The chunk leaves are already hashes, so this level does not hash them again. Written recursively, the shape is:

```
L_c = chunk_leaf(c, R_c)                                  // c in 0 .. C
T(L[0..C]):
    if C == 1: return L[0]
    k = largest power of two < C
    return node(T(L[0..k]), T(L[k..C]))

data_tree_root  = T(L_0 ..= L_{C−1})
data_commitment = H(0x0c ‖ data_tree_root ‖ size_witness(G, data_size))
```

**Why the commitment has its own tag.** A commitment must not have the same hash form as an internal tree node. For an honest upload of `2^k` chunks, a party can name the commitment as a tree root without hash work and can open the chunks under that name. A store or an API that keeps tree roots and commitments together can then use one type as the other type. Tag `0x0c` makes the commitment preimage and an internal-node preimage different by construction. The commitment still has a 65-byte preimage, but its first byte is not the node tag.

**Why this spec cites RFC 6962 and RFC 9162.** These two IETF documents specify the Merkle trees of Certificate Transparency, the public logs of TLS certificates. RFC 6962 (2013) is the original; RFC 9162 (2021) replaces it. Their tree has exactly the shape of v1's `build_layer` and of `T` above (checked for every `C` from 1 to 5,000). They also define the two algorithms this spec reuses at the chunk level:

- the **audit path**: how to build the proof for one leaf (RFC 6962 §2.1.1; `path()` below);
- the **inclusion check**: how to verify that proof from only the leaf's index and the leaf count (RFC 9162 §2.1.3.2; `climb()` in §5).

Reusing them gives SDKs and third parties a public, widely implemented reference to test against. Their leaf and node prefixes, `0x00` and `0x01`, are also the same as the tags in §3.

One difference matters for anyone who takes code from an RFC library: an RFC tree hashes every leaf as `H(0x00 ‖ leaf)`. Here the chunk-level leaf is `chunk_leaf(c, R_c) = H(0x08 ‖ be32(c) ‖ R_c)`. Replace the library's leaf hash with that function, with `R_c` as the leaf value. The index is the leaf's position in the chunk level, counted from 0.

```
data_commitment for 3.5 chunks (917,504 bytes): data tree left, size witness right

                        data_commitment
                       /               \
              data_tree_root          size_witness(G, 917504)
              /            \
       node(L0, L1)     node(L2, L3)
        /      \         /      \
      L0       L1      L2       L3 = chunk_leaf(3, R3), R3 = node(A, empty(5))
                                      /          \
                     A: tree over segments 0..=31  empty(5): segments 32..=63,
                        (data)                     all leaf("") = H(0x00)
```

**Example: 3.5 chunks.** `data_size = 917,504`, so `C = 4`. Chunks 0 to 2 are full. Chunk 3 holds segments 0 to 31; segments 32 to 63 are empty, so `R_3 = node(A, empty(5))`, where `A` is the tree over segments 0 to 31. `L_c = chunk_leaf(c, R_c)` for `c` in `0 ..= 3`, and `T = node(node(L_0, L_1), node(L_2, L_3))`. Then `data_commitment = H(0x0c ‖ T ‖ size_witness(G, 917504))`.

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
| Size check | `(G, data_commitment, data_tree_root, data_size)`; no proof bytes | none |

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
    require H(0x0c ‖ r ‖ w) == D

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
    require H(0x0c ‖ r ‖ w) == D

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
`H(0x0c ‖ data_tree_root ‖ size_witness(G, n)) == data_commitment`.

For `m = 1`, each in-chunk level has exactly the sibling of that segment. The
chunk-level walk has exactly the RFC audit path of that chunk. For one segment
that contains data, the range proof bytes equal the segment proof bytes. The
two verifiers accept the corresponding location, bytes, and proof. The segment
verifier also accepts an empty segment in a valid chunk. The range verifier
rejects empty bytes and a first segment at or after the data-segment count.

**Range proof from stored chunk proofs.** `segment_range_proof_from_chunk_proofs` builds a segment range proof without a materialized data tree. The caller supplies the complete bytes and the chunk proofs for the first and last covered chunks. The helper verifies both chunk proofs against the data commitment before it uses a sibling.

For each endpoint proof, the helper maps each sibling to its chunk-tree level. It takes the left outside siblings from the first proof. It takes the right outside siblings from the last proof. It writes them in the boundary order above. It builds in-chunk boundary hashes from the endpoint chunk bytes. It writes one checked size witness last. The result is byte-for-byte equal to `DataTree::segment_range_proof` for the same range.

The leaf that `climb` starts from is `chunk_leaf(c, R_c)`. The index is hashed into that leaf and also drives the left/right steps. A proof that climbs from the right chunk root under the wrong index fails at the leaf, before any step can match.

- **Size check.** The inputs are `(G, data_commitment, data_tree_root, data_size)`. There are no proof bytes. The verifier computes `size_witness(G, data_size)`. `verify_size` takes any `u64` `data_size` as input and does not range-check it. The check is `H(0x0c ‖ data_tree_root ‖ size_witness(G, data_size)) == data_commitment`. It fails the comparison unless `data_size` and the geometry are the committed ones.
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

Verify chunks and segments only against an **anchored** `data_commitment`. A `data_commitment` is anchored when it is taken from a source the verifier already trusts, for example a signature-checked header, and never when a verifier re-derives it from an unauthenticated `(data_tree_root, data_size)`. A commitment derived that way, under a chosen geometry, binds nothing. The witness is not a secret. The attacker chooses the claimed size and the claimed chunk index, and writes `size_witness(G, claimed n)` as the proof's last hash. The claimed size may be smaller or larger than the size the tree was built for. The claimed index may differ from the honest index.

A signed header binds `data_tree_root` and `data_size`. It does not bind the geometry. A consumer must get the geometry from a trusted source. For the node, this source is the consensus configuration. If the consumer chooses the geometry, a commitment derived from the signed root and size does not authenticate that geometry. The prover can supply the proof witness for the chosen geometry. An unchanged proof or a commitment that is already anchored under the correct geometry fails under another geometry (§3).

**Derive the commitment; do not sign it.** A consumer signs `data_tree_root` and `data_size`, and derives `data_commitment` from them. It does not sign `data_commitment` next to a separate size field. A signed commitment carries its size inside the size witness, but a separate size field is not checked against it: a verifier cannot read `n` out of a commitment without the root. A record can then name one commitment and a different size. Every proof of that record fails, because the verifier's witness for the record's size is not the witness in the commitment. But the record shares its key (§7) with every honest record of the same data. Anything bound only to the commitment, for example a signature over the commitment, then also covers the divergent record, and the divergent size reaches state that is sized by the record (fees, ledger space). A derived commitment is consistent with the signed size by construction, so two records with different sizes always have different keys.

The bytes that pass are always honest bytes of that tree. They are never bytes from outside it. They are also at their honest chunk index. Identical segments of one chunk can still pass at another segment index, with equal bytes.

Under the same geometry, a chunk proof for `(c, C)` passes as `(c', C')` against the re-derived commitment when, and only when, three checks hold. `c' = c`. The left/right step sequence of `(c, C')` equals that of `(c, C)` at every level. `chunk_len(n', c)` equals `chunk_len(n, c)`. The first check comes from the index in the chunk leaf: the leaf hash differs for another index. For the rightmost chunk, `c = C − 1`, the steps are all left and there are `popcount(C − 1)` of them; the same holds for `(c, C')` only when `C' = c + 1 = C`. Then `chunk_len(n', C − 1) = chunk_len(n, C − 1)` forces `n' = n`. A rightmost chunk proof passes for no other size (§9). A step is the side `path` and `climb` give the sibling at that level, left or right (§4, §5).

Under the same geometry, a segment proof passes as `(c', j)` against the re-derived commitment when four checks hold. `c' = c`. The chunk-level left/right steps of `(c, C')` equal those of `(c, C)`. `segment_len(n', c, j)` equals `segment_len(n, c, j)`. Every in-chunk sibling at or past the claimed data-segment count is already `empty(ℓ)`. `chunk_len(n', c)` need not equal `chunk_len(n, c)` when `j` is not the last data segment of the claim. The claimed data-segment count is `s' = ceil(chunk_len(n', c) / segment_size)`. When the claim is a size proof, `c = C' − 1` and `j = s' − 1` computed from `n'`, the pinned siblings cover every segment index at or past `s'`, so `chunk_len(n', c) = chunk_len(n, c)` and `n' = n` (§9). At level `ℓ` the sibling subtree starts at `start = ((j >> ℓ) ^ 1) << ℓ` (§5). That sibling is at or past the claimed data when `start ≥ s'`.

`H(0x0c ‖ data_tree_root ‖ size_witness(G, claimed n))` equals the re-derived commitment, so the proof passes against it and fails against the anchored commitment. A proof that still carries the true witness fails earlier, before the climb: the last hash is not `size_witness(G, claimed n)`.

Across geometries the commitment differs. `size_witness` binds `chunk_size` and `segments_per_chunk` (§3), so `H(0x0c ‖ data_tree_root ‖ size_witness(G', n'))` is not the commitment under `G`. Equal steps and an equal `chunk_len` are not the accept rule under `G'`.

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

`chunk_key` stays `H(0x03 ‖ data_commitment ‖ be32(c))`. The chunk leaf does not cover the commitment, so two uploads with the same chunk bytes at the same index have the same chunk leaf. Identity needs the commitment, which carries the size and the geometry. `chunk_key` keeps both.

**Keys.** Everything keyed by data uses `data_commitment`, never `data_tree_root`. Two txs with the same `data_tree_root` and different sizes then never share a key, so the multi-size state that v2 deletes cannot come back. `data_commitment` and `chunk_key` bind the geometry. Two geometries that split the same bytes do not share a key. A change of `chunk_size` or `segments_per_chunk` does not alias those keys, so that change needs no reset and no re-key.

## 8. Cost

v2 adds about 11% to hashing a chunk (tx creation) and about 3% to verifying a chunk proof. About 11% is this table's +10.6%. About 3% is this table's +2.70%. Both formats spend almost all their time hashing the chunk bytes once. v2 hashes them as 64 segments of 4 KiB instead of one 256 KiB input.

Rates measured with openssl speed -evp sha256 -bytes N on one core of an Intel i9-13900HK with SHA-NI: 1.82 GB/s on 256 KiB inputs, 1.75 GB/s on 4,097-byte inputs, about 0.15 µs per 65-byte node. 1 GB is 10^9 bytes. The sums use 0.15 µs for every small hash. That rate was measured on a 65-byte node. v1 applies it to each 32-byte hash and each 96-byte hash: a v1 node is four hashes, three of 32 bytes and one of 96 bytes (§9). The 19-byte size witness uses the same rate. That is an assumption of this model.

Each time and each change has three significant figures. A change is the ratio or the difference of the unrounded sums. A v2 proof ends with the size witness, and the verifier hashes that witness (§5). The verify rows include it.

| Operation | v1 | v2 | Change |
| --- | --- | --- | --- |
| Hash one chunk (build or verify) | 0.144 ms: one 262,144-byte hash | 0.159 ms: 64 hashes of 4,097 bytes + 63 nodes | +10.6% |
| Verify one chunk proof at 5 TiB (depth 25) | 0.159 ms: chunk hash + 25 × 4 small hashes | 0.163 ms: chunk hashes + the chunk leaf + 25 nodes + the size witness | +2.70% |
| Build the tree of a 1 GiB upload, one core | 0.590 s: 4,096 × the unrounded chunk time | 0.652 s: 4,096 × the unrounded chunk time | +0.0625 s |
| Verify one segment proof at 5 TiB | — | 7.44 µs: one 4,097-byte leaf + 34 small hashes, the size witness hashed once (§5) | new |
| Builder memory, 1 GiB | every proof up front: 4.98 MB | chunk leaves and nodes: 256 KiB | lower |
| Builder memory, 5 TiB | every proof up front: 50.9 GB | chunk leaves and nodes: 1.34 GB, proofs on demand | lower |

The 34 small hashes are 6 in-chunk nodes, the chunk leaf, 25 climb nodes, the size witness, and the commitment hash. A chunk-verify sum that stops after the 25 climb nodes also rounds to 0.163 ms. The commitment hash still has a 65-byte preimage, so it has the same cost as the old `node(r, w)` hash. §5 hashes the size witness once, and the verify rows count it once. The crate's `verify_chunk` and `verify_segment` hash that witness again in `data_commitment`, before the commitment hash. Under the same rate, a measurement of `verify_chunk` is then 0.164 ms (+2.89%), and one of `verify_segment` is 7.59 µs (35 small hashes).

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
| Size and geometry binding | The verifier computes `size_witness(G, data_size)` itself and requires the proof's last hash to equal it, before the climb (§5). It then checks `H(0x0c ‖ root ‖ size_witness(G, data_size))` against an anchored commitment (§6). A wrong size fails. A wrong geometry fails the same way. A proof that carries the true witness fails the witness check even when a re-derived commitment would match that witness. The preimage is 19 B and every field is fixed width: `0x02 ‖ be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk)`. There is no variable field, so distinct `(data_size, chunk_size, segments_per_chunk)` give distinct preimages. Tag `0x02` at 19 B matches no other registered preimage. `Geometry::new` requires `chunk_size` to fit in `u64` and `segments_per_chunk` ≤ 256, which fits `be16`, so neither field is truncated |
| Domain separation | Distinct tags and fixed widths (§3). A 64-byte segment equal to `l ‖ r` hashes as a leaf, never as `node(l, r)`. A data commitment uses tag `0x0c`, so it does not have the form of an internal node with tag `0x01`. A v2 `data_commitment` and a v1 root can collide only by a SHA-256 collision. A bare `data_tree_root` is a chunk leaf (`C = 1`, 37 B preimage) or a node (65 B). A v1 id has a 64 B or 96 B preimage. They collide only by a SHA-256 collision. The chunk leaf (`0x08`), the ingress chunk leaf (`0x0a`), the noted count root (`0x14`), and the chunk key (`0x03`) are each 37 B and differ in the first byte. Key by the commitment, never the bare root (§7) |
| One hash per node | v1 hashes each part of a node first, then the concatenation (4 SHA-256 calls per node). v2 hashes once: H(0x01 ‖ l ‖ r), the RFC 6962 construction. The inner hashes add no security: l and r are already 32-byte hashes, and forging any proof still needs a SHA-256 collision at the first node where the honest and forged inputs differ (about 2^128 work). Fixed widths make 0x01 ‖ l ‖ r readable only one way, and the tags replace v1's leaf and node separation by part count. Length extension does not apply: the tree has no secrets, and every node input is fixed-width |
| No malleability | A proof is the sibling hashes and then the size witness. The witness must equal the verifier's own `size_witness(G, data_size)`. For a fixed `(data_commitment, G, data_size, c[, j])` the valid proof is unique up to SHA-256 collisions |
| Padding | Segments hash at their true length. `n` bytes and `n` bytes plus zeros differ in a leaf and in the size witness. Packed storage pads with entropy; verifiers trim before hashing |
| Identical data | Identity is `chunk_key`, never proof bytes (§7) |
| Denial of service | Length checks run before any hashing. A range verifier computes the exact byte length and proof length before it hashes a segment. Work per proof is bounded by the covered segment count and the boundary hash count. |
| Determinism | Integers and bytes only, checked arithmetic, no map iteration order |
| Size proof | Let `T` be a `data_tree_root` and `G` a geometry. Let `D(G, T, n) = H(0x0c ‖ T ‖ size_witness(G, n))`. A verifier that computes `C = ceil(n / chunk_size)` and `c = C − 1` from the `n` it checks, and accepts `verify_chunk(G, D(G, T, n), n, c, bytes, proof)`, has a size proof for `n`. So has one that computes `j = ceil(chunk_len(n, c) / segment_size) − 1` and accepts `verify_segment(G, D(G, T, n), n, c, j, bytes, proof)`. Two size proofs against one `T` for sizes `n'` and `n''` give `n' = n''` or a SHA-256 collision (binding). If `T` is the root the builder returns for bytes of size `n`, the honest proof of the rightmost chunk is a size proof for `n`, so every size proof against `T` is for `n` (correctness). The proof holds for `C = 1` (the climb is empty and `T` is the chunk leaf), a full last chunk, a last chunk that ends on a segment boundary, and one that ends mid-segment. A chunk proof pins the tail: the byte-length check fixes `chunk_len(n, c)`, and `R_c` is the root of exact-length segment leaves with `empty(0)` past the data. A segment proof pins it with three checks: the exact-length leaf of the rightmost data segment; the empty-sibling pin, which covers every segment index past the rightmost data segment (at or past `s`); and the in-chunk left/right steps of the claimed segment index, which must match the honest steps, or the climb does not reach the root (§6). The claimed rightmost segment has at least one byte, so a padding leaf cannot stand in for it. A proof of any other chunk or segment is not a size proof: §6 lists what it still aliases. The size witness in the proof contributes nothing to a size proof; it pins `n` only against an anchored commitment |
| Availability | Not proven by any root. A dishonest builder can commit to a tree with no preimage for some chunks. A segment proof pins an in-chunk sibling to `empty(ℓ)` only when that subtree lies entirely past the data (§5). A bad hash in an empty leaf of a mixed sibling does not fail every data segment. Test geometry, `n = 20`: segments 0 and 1 verify, and segments 2 and 3 fail. The rightmost data segment's proof fails. `verify_chunk` fails for every byte string of length `chunk_len` |

## 10. Test vectors

The printed values below have the chunk leaf (§3, §11). The generator `examples/gen_vectors.rs` printed them. `tests/integration/spec_reference/` holds a Rust reference written from this spec only. It re-derives every printed value, including every signer-bound value, and every vector in the generated shared files below; `tests/integration/spec_reference.rs` checks the crate against it. The separate `ingress-independent.json` set comes from the independent Python reference `tests/python/ingress_ref.py` and is checked by its own integration test. Before the chunk leaf, the printed `data_tree_root` values and the sibling hashes came from an independent Python reference of the tree, and the printed `size_witness`, `data_commitment` and `chunk_key` lines came from a second independent Python reference of `size_witness(G, n)`. Both use the Python standard library only. They are not in this repo, and they do not have the chunk leaf. The `leaf("")`, `empty(6)` and `size_witness` lines do not change, and the generator still matches both Python references on them byte for byte. Proof order is leaf to root (§5). The size witness binds size and geometry: `H(0x02 ‖ be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk))` (19 B, §3). The four size-witness lines below use mainnet geometry. Before the chunk leaf, the Python tree reference also checked:

- the streaming builder against the recursive definition for every `C` from 1 to 299;
- that every chunk proof and segment proof verifies, for every `data_size` from 1 to 199 in test geometry;
- these negative cases: wrong size with the same and with another `C`, `c ≥ C`, a proof one hash too long and too short, a flipped sibling bit, a zero-padded segment, a 64 B segment equal to `l ‖ r`, and an unanchored commitment;
- the depths 25 and 23 at the maximum size.

With the chunk leaf, the crate tests check those four items again, and also:

- for every `data_size` `n` from 1 to 199 in test geometry, no rightmost chunk proof and no rightmost data-segment proof for an `n' ≠ n` in `1 ..= 224` passes against `H(0x0c ‖ data_tree_root ‖ size_witness(G, n'))`. The candidates are every honest chunk proof and segment proof of `n`, at the indexes computed from `n'`, and the honest rightmost proofs of the `n'`-byte upload. This includes `C = 1` against `C' = 2` and `C = 2` against `C' = 1`, which fail at the leaf;
- for the §6 chunk rows, the `n = 96` chunk 2 proof fails as chunk 1 of `n' = 64`;
- the same checks over other geometries, `segments_per_chunk = 1` included.

Data is `b[i] = i mod 251`. Proofs are leaf to root and end with `size_witness(G, data_size)`.

```
leaf("")              6e340b9cffb37a989ca544e6bb780a2c78901d3fb33738768511a30617afa01d
empty(6)  (SPC 64)    2be3cf0551cc6936d461e3dc43f3c4bf50cbee1bc091925254e879f4e7665e94
size_witness(G, 1)       e677df7f858cd910622cfd5c6ac7bbf6200e7829c3e4a7325590a6b6309c0597
size_witness(G, 4096)    c0c06f04b271e626a424dad90c9ad30189e210d4b9690f231d9147cdeca448f0
size_witness(G, 262144)  86b2be42530761806437d0632cfb93c56f9294c8cc1c8776ad01d08b3078fa49
size_witness(G, 917504)  438a131aaf3445c16ab8b8f66374f8ec253f8bce7acc9efd91f722e2409ef89e
```

Test geometry (`chunk_size` 32, SPC 4, `segment_size` 8):

```
n    C  data_tree_root                                                    data_commitment
1    1  0f5fe2ca48d3d3f37848fc851257fc094c8b27feaa82c905b2b8ffbd177f6543  1484789ef786ac19d899870f09c570e3b30fe569357bd172b51042e87735ab87
8    1  bed46322520adad4b5c1808a4a30269e4fdbf89e89b83a1b8439442c01db2c83  4c36a645fd462ec81947122bc1c8b0a943867677cc71b9bab829b11f0dafebb6
9    1  ffa37bcad0b5968333e8f06b23b1f4cc430d4ae8a37a344de34ffc631dd8bf21  bca6ca8075a805cba8ad4bfb37bf75aac9c1a3fed412d9b0b11168741e3cd723
32   1  5a3b3c37b21874d69166aa06c52a0b5dd87ec378187adab4bc9d4ee42eb0ef0d  7687e7107bc1fb06ec30d9511d9fde36dd6593290c2f987deeba1ec96798d9fc
33   2  3bf5a0750be0980d8941fdf6778ba8b61b633599aee08a7d710d8566a4baa787  77c6b9844bda984296e32693cb0e2e476318b0e5f0815372e89a0d4759756d32
112  4  0a22641c8d9f53afbe333e832a5187307f4d4f31a0b43dad7ea3dfc0f84deb6e  0e3fd80b79b948ba038780b224bbde1ffa99e68982ebd3f1934b37d7be64715b
157  5  ca4c355dba86031d9f6eb8d8955305abf03cdc51de06ed264873a247148d64e1  bee0d214ef6d2eaad82388b88e0177ec34ba4c6d7b59a4b280b8dd2bc8517df3

For C = 1 the data_tree_root is the chunk leaf chunk_leaf(0, R_0) (§4):
n = 1, chunk_leaf(0, R_0):
  0f5fe2ca48d3d3f37848fc851257fc094c8b27feaa82c905b2b8ffbd177f6543
n = 32, chunk_leaf(0, R_0):
  5a3b3c37b21874d69166aa06c52a0b5dd87ec378187adab4bc9d4ee42eb0ef0d
n = 112, R_3 and chunk_leaf(3, R_3):
  dbc3c2433981a503f8ffa38629a9ec5d41501618b2afd860af52d6a93e06e8b6
  ec954565828ae61fff557dcb9cc3b4e6a5da4b5417db597bffc7e9d6ac716332

The generator printed the sibling hashes. The last line of each proof is size_witness(G, 112) under test geometry:
  80a98067aa92e3bf32b45c5afa5ff2bf38640d51a0e4e338b938bf735f99b0e9
n = 112, chunk proof c = 2:
  ec954565828ae61fff557dcb9cc3b4e6a5da4b5417db597bffc7e9d6ac716332
  4bde04027ed46b4dc676b850d95e5b4f8ab4092f4c374528905967fbc157e399
  80a98067aa92e3bf32b45c5afa5ff2bf38640d51a0e4e338b938bf735f99b0e9
n = 112, segment proof (c = 3, j = 1):
  82bdff7cd7950d248431b84dd588f1777777ee141ebc86ac8f72080aaf11e0e5
  fe43d66afa4a9a5c4f9c9da89f4ffb52635c8f342e7ffb731d68e36c5982072a
  fbc10578ab6a756a167ab57c071797202dd7a56d16acca9b268c230c87b0a7cc
  4bde04027ed46b4dc676b850d95e5b4f8ab4092f4c374528905967fbc157e399
  80a98067aa92e3bf32b45c5afa5ff2bf38640d51a0e4e338b938bf735f99b0e9
n = 112, chunk_key(c = 3):
  27529e20d53a20340c56e189d82a0d5eeaabbd7eb71679a7b4a6685fef753d76
```

Mainnet geometry (`chunk_size` 262,144, SPC 64):

```
n        C  data_tree_root                                                    data_commitment
1        1  646847d975529f524fd1f887a1dbdfb4514bece22e63e115d8a27b596bc5b827  6b37e8d38bffbd2f6c6d98fdb751c5336e3989d3df58c5f7839794b27fcda179
4095     1  ead4d363fdb5a39a35e89c15b67574c9116018ad3f02264c1ab7a7248f44b632  02dd57454fc5f775d271430b72ff9371391b0820951268eb9b6f0b0d11b83102
4096     1  b298a715260a196611a1a200298372756ad785dd459933d83ddfde245cd93bed  7002aa691c604d33274d43a38e11a9f18c8095584c437a7a7c6fa2061fb0c519
4097     1  2a6d480a36e68670061d18861bb2c4308663b7c26963d4b13fbc5ccf42b463d2  95f947072ba1acfbf3282ea46c9251a2362804367539464103c2e8aa9187f431
262143   1  32ca509db863c5bccc517b8f6e94927da71404e1023f89c93390ff58af9326da  fef86c8f6698ed0472d3d2e429b3449553903bd145ce66e78cdb528ed69b4c78
262144   1  cc7b595dd3aecd15cfb5ce7a733f449e63c05545a8d5f9e8e67d5bf4b6069b0d  b261308eaced11c8415adc30130caa81b0176866d10f3b7d605b221c842b20d4
262145   2  5504c86e3cf316bf05ecd96a2585c3b09781382c25f6c664b5330a5a444c3101  6d8c4b4e8b74e1fe76fd271673dcd9122c8237deab746d581947c0e33265d28c
917504   4  7f4f92981ff51822adf2c7f7a394a9536e764256c8bd8b4d5daef31a62b8de07  9e8167dfda6281659470abcf2a89e0529e79142f29d7e198061b41c6d1bb907d
1310720  5  29f12d7ecbcface82c0ca4787c60bd6d6a0fb271a173599c977eee68aff59731  c6802612d7ac5f95b10733288ddba51dbc85f83844c0863337fdc69c6c6f41c0
```

**Signer-bound ingress vectors.** These use signer `0x31` repeated 20 times, data `b[i] = i mod 251`, `n = chunk_size + 1`, and range `[0, 2)`. The final chunk is one byte, so every remaining segment position uses the signer-bound empty tree. The naive RFC-shaped tree and `IngressTreeBuilder` both produce these values. `src/tests/ingress.rs` pins them.

| Geometry | `ingress_empty(S, h)` | final signer chunk root | range witness | ingress root |
| --- | --- | --- | --- | --- |
| testing (`chunk_size = 32`, SPC 4) | `4b904bdf79780c1e567865174b000f4f44ab0df700ab89300784058635317bc3` | `79edcae98d1bd3ef9ebe4ca9a4c5f001a3537a6066e65c3d441ba947a6e3da19` | `057cbb287badea4af311673e3b181b2b819536a4ddd991f1fd4efbfa037ca8aa` | `e4769eb187baa5c948582b7a646a68043eae64b3903ecf6d4f344255eb35a71d` |
| mainnet (`chunk_size = 262144`, SPC 64) | `b967f765443088decff43bcb6f19d3236444250ba75226770d969811721d1c3c` | `925c26cd6607ae2f94a8b22eb4cdc4a62ab0ebb128fbe2b8976a61f78810bdb1` | `0561051cd9f1fc96852571d251d236489117d8d3e9099681f88458d421355907` | `6bad7a1f92e34cace8d891feb652e2bc64522715cee01b8733ce89abaf970e7e` |

For both geometries:

```
ingress_segment_leaf(S, "segment") = fcf16a1cd50e0eb8d33bcfaa4d529ac8a3993b51cfa0ab28514bb85cfb9e3fca
ingress_empty(S, 0)                 = 0b61b49d1022b3768ea85ae73f92d2995b189eb012228eca13e889fe565cdef3
```

**Full shared set.** The shared vector files under `crates/data-tree/vectors/` are generated by `examples/gen_vectors.rs` (`cargo run -p irys-data-tree --example gen_vectors -- <out_dir>`). `tests/integration/vectors.rs` checks them. These generated files are `chunk_proofs.json`, `ingress.json`, `multi_segment.json`, `negative.json`, `noted_tree.json`, `primitives.json`, `roots_mainnet.json`, `roots_testing.json`, `segment_proofs.json`, `segment_range_negative.json`, and `segment_range_proofs.json`. `ingress-independent.json` is a separate implementation's signer-bound set. `tests/python/ingress_ref.py` writes all its output fields. That script uses the Python standard library only and is written from this spec only (§2–§5, §12). It reads no crate source. CI does not run it. Run it again after a change to those hashes. `tests/integration/ingress_independent.rs` checks all 39 cases and both paired verifiers against the file. Do not regenerate the file with the crate.

| Group | Cases |
| --- | --- |
| Primitives | `leaf` of 0, 1, 4,095 and 4,096 B; `node`; `size_witness` of 1, 4,096, 262,144, 917,504, `2^40` and 5 TiB; `empty(0..=8)`; `chunk_key` at `c` = 0, 1, `2^24`, and the printed `c` = 3; `chunk_leaf` at `(c, R)` = `(0, leaf(""))`, `(1, empty(6))`, `(2^24, empty(6))`, `(20,971,519, empty(6))`, and the printed `(3, R_3)` of `n = 112` |
| Roots, mainnet geometry | `data_size` 1; 4,095; 4,096; 4,097; 262,143; 262,144; 262,145; 524,288; 786,432; 917,504; 1,310,720; `C` = 8, 9, 16, 17; 1 GiB; 1 GiB + 1. Each with `i mod 251` bytes and with all-zero bytes. Output: chunk roots, chunk leaves, `data_tree_root`, `size_witness`, `data_commitment` |
| Roots, test geometry | `chunk_size` 32, SPC 4: `data_size` 1, 8, 9, 32, 33, 112, 157. Same output |
| Chunk proofs | every chunk for `C ≤ 17`; chunks 0, 2,047 and 4,095 of 1 GiB; `C = 5`, `c = 4` (one sibling, then the size witness); every chunk of the printed testing upload `n` = 112. `size_proof` is true for `rightmost_chunk(n)` (§5); every upload has that case |
| Signer-bound ingress | testing and mainnet geometry; `n = chunk_size + 1`; signer `0x31` repeated 20 times; range `[0, 2)`; output: data commitment, range witness, and ingress root |
| Segment proofs | every segment for `C ≤ 2`; for 917,504: `(3, 5)`, `(3, 31)` (last full), `(3, 32)` (first empty), `(3, 63)`; the partial segment `(0, 1)` of 4,097 B; the printed testing proof `(n = 112, c = 3, j = 1)`; testing geometry, `n = 20`, segments 0 and 1, under the commitment whose leaf 3 is not `empty(0)` (§5). `size_proof` is true for `rightmost_segment(n)` (§5); every upload under an honest commitment has that case |
| Segment range proofs | testing geometry, `n = 117`: one segment; a range inside one chunk; a range across a chunk boundary; one whole chunk; multiple chunks; the first segment; the last partial segment; and the whole data. The one-segment proof equals the segment-proof format |
| Multi-segment | option B. In one chunk, `m` = 1, 2, 4 and 64: each case is `m` segment proofs (the `h` in-chunk siblings each) and one shared chunk proof. The full segment proof is those siblings concatenated with the chunk proof, including when `C = 1`. An adjacent pair in one chunk. A pair in two chunks, which is two chunk proofs |
| Negative | wrong `data_size` with the same `C` and with another `C`; `c ≥ C`; proof one hash too long and too short; empty proof for `C > 1`; chunk length ±1; one flipped bit per sibling; a zero-padded segment; `data_size = 0`; a valid proof shown at another index with different bytes; a 64 B segment equal to `l ‖ r`; a commitment re-derived from an unauthenticated pair (§6); a pinned sibling that is not `empty(ℓ)`, one at level 0 and one at a higher level, each under its malicious commitment; test geometry, `n = 20`, a hash other than `empty(0)` at leaf 3: segments 0 and 1 verify and segments 2 and 3 fail (§5); an honest chunk proof and an honest segment proof whose last hash is `size_witness(G, n+1)`; `n = 96` chunk 2 shown as chunk 1 of `n' = 64` against the re-derived commitment (§6); `size_proof_wrong_size`: for `n` in {1, 8, 9, 32, 33, 112, 157}, test geometry, the honest rightmost chunk proof and rightmost segment proof of the `n'`-byte upload against `H(0x0c ‖ data_tree_root(n) ‖ size_witness(G, n'))`, for `n' = n − 1`, `n + 1`, the nearest size with another `C`, and the nearest segment boundary with the same `C`; `chunk_root_as_leaf`: a one-chunk proof against `H(0x0c ‖ R_0 ‖ size_witness(G, n))`, a climb that starts at `R_0` instead of `chunk_leaf(0, R_0)`; `rightmost_segment_padding_slot`: `n = 20`, claimed `n' = 25` (`s' = 4`, `j = 3`, one byte), the honest siblings of position 3 and the re-derived commitment for 25, which fails because the honest leaf 3 is `leaf("")`. Each of the last four fails with `CommitmentMismatch` |
| Noted tree | positive trees with 0, 1, 2, 3, 5, and 8 leaves; first, middle, and last proofs for each applicable non-empty shape. The empty tree root is 32 zero bytes and has no proof. Negative cases use a wrong leaf index, a wrong leaf count that changes the path length, a wrong count with the same path shape (`N = 3` against `N = 4`), one bad note for each of rules a, b, and c in §13 (each against the count root of that mutated proof), one extra step, one missing step, `leaf_index >= leaf_count`, a non-zero root when the leaf count is 0, and a leaf count of `2^32` |

## 11. Decision log

The log is append-only. Each table keeps the order in which its rows were added. A new row goes at the end of that table. Dates are not re-sorted. A row is not reworded. This table binds the data tree.

**Decided — the data tree (binding).**

| Date | Decision |
| --- | --- |
| 2026-12-10 | Data tree geometry is only `(chunk_size, segments_per_chunk)`. The tree accepts up to `MAX_CHUNK_COUNT = 2^32 − 1`, the be32 chunk-index limit. Maximum transaction size remains a consumer admission rule, because lowering an admission cap must never make stored transactions unverifiable or unminable. |
| 2026-10-21 | Q1. Proof order is leaf to root, and leaf to root is the default order for every proof in the protocol. Compression is not a reason to pick an order: the measured gap comes from where the constant row bytes sit, not from the order (Appendix A.1) |
| 2026-10-21 | Q2. A multi-segment answer is independent segment proofs that share one chunk proof. |
| 2026-10-21 | Q5. The size witness covers `data_size` only: `H(0x02 ‖ be64(data_size))`. Geometry is already on the consensus surface a client needs before it can verify, so the commitment does not repeat it. Superseded 2026-10-22 |
| 2026-10-21 | Q10. Every proof ends with `size_witness(n)`, leaf to root, so the witness is the last hash. A chunk proof is the chunk-level siblings then the witness: `32 × (depth(c, C) + 1)` bytes, and for `C = 1` it is `[size_witness(n)]`. A segment proof is the `h` in-chunk siblings then that chunk proof. Plain concatenation is the full segment proof in every case, including one chunk. The verifier checks the length, requires the last hash to equal `size_witness` computed from the `data_size` it is checking, and does not climb until that matches. It then climbs the siblings and requires `node(root, size_witness(n))` to equal the commitment. A sibling-only proof of a one-leaf tree is empty, and containers that store or sign proofs confuse empty with missing: a header binding with empty lists becomes absent, nested inner proofs are skipped when empty, and `ChunkWithProof.proof` defaults to empty. Witness-last costs 32 B per proof on the wire. In a storage-module row the witness is the same for every chunk of an upload, so LZ4 shares it. Rejected: leaf-first for every proof, which adds 32 B per proof and per storage row, and the leaf differs per row so LZ4 cannot share it; and a leaf only when the proof would otherwise be empty, which is a special-case branch. Formula superseded 2026-10-22, see the size-witness formula row |
| 2026-10-19 | Tag registry `0x00` to `0x04` (`0x04` is the mining ticket) and `segments_per_chunk ≤ 256` |
| 2026-10-18 | Chunk identity is `chunk_key(data_commitment, c)` |
| 2026-10-18 | `segments_per_chunk` is a validated consensus config field (64 on mainnet and testnet, 4 in `testing()`) |
| 2026-10-18 | Names: `data_tree_root`, `size_witness`, `data_commitment`; `data_root` means v1 only; a newtype per value |
| 2026-10-18 | Witness layout: `data_commitment = node(data_tree_root, size_witness)`, the size witness as the root's right child |
| 2026-10-22 | A segment proof pins each in-chunk sibling whose subtree lies entirely past the data to `empty(ℓ)` (§5). The subtree starts at `start = ((j >> ℓ) ^ 1) << ℓ`. It is pinned when `start ≥ ceil(chunk_len(n, c) / segment_size)`. Those indexes follow from `(n, c, j)` before the climb. Honest proofs already carry `empty(ℓ)` there. Without the pin, a last chunk can put another hash in that position: every data segment of the chunk verifies, and no bytes pass `verify_chunk`. Segment proofs would then miss a chunk with no preimage |
| 2026-10-22 | The size witness binds size and geometry. The name stays `size_witness`. `size_witness(G, n) = H(0x02 ‖ be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk))` (19 B). Every field is fixed width and the total length is fixed, so distinct `(data_size, chunk_size, segments_per_chunk)` give distinct preimages. `data_commitment = node(data_tree_root, size_witness(G, n))`. A commitment and a `chunk_key` are specific to one geometry. Two geometries that split the same bytes do not share a key. A change of `chunk_size` or `segments_per_chunk` does not alias those keys, so that change needs no reset and no re-key. Geometry stays on the consensus surface a client already has. The witness repeats it, so a commitment describes its own geometry. Supersedes Q5. |
| 2026-10-22 | The empty-sibling pin does not fail every data segment of a malformed last chunk. It applies only to a sibling whose subtree lies entirely past the data (§5). A bad hash in an empty leaf of a mixed sibling is not opened. Other data segments of that chunk still verify. Test geometry, `n = 20`, SPC 4: segments 0 and 1 verify, and segments 2 and 3 fail. The rightmost data segment's path meets every empty leaf, for every power-of-two `segments_per_chunk` in `1..=256` and every data-segment count, so that proof fails. `verify_chunk` fails for every byte string of length `chunk_len`. Rejecting the mixed sibling would reject an honest proof. The 2026-10-22 empty-sibling row's "every data segment verifies" is the tree with the pin removed. It is not the result of this check |
| 2026-10-22 | Size-witness formula. The witness in Q10 is `size_witness(G, n)` (19 B). See the row that supersedes Q5. The verifier computes it from `G` and `n`. It checks `node(root, size_witness(G, n)) == data_commitment`. This supersedes that formula. Q10's witness-last rule stays |
| 2026-10-28 | The chunk-level leaf is `chunk_leaf(c, R_c) = H(0x08 ‖ be32(c) ‖ R_c)` (37 B). The chunk root `R_c` keeps its meaning and the chunk level keeps its shape. A proof has the same length and layout. Its chunk-level sibling hashes change; its in-chunk siblings and size witness do not. The verifier hashes the chunk root with its index before the chunk-level climb. A chunk root shown at another index fails at the leaf. A verified proof of the rightmost chunk, or of the rightmost data segment, against `node(data_tree_root, size_witness(G, n))` is a size proof: no other `n` passes against that root (§9). `chunk_key` stays over the commitment and the index: the chunk leaf does not cover the commitment. Considered and rejected: the index in every segment leaf, which costs SPC hashes of index bytes per chunk and pins nothing the chunk leaf does not; the chunk count in the chunk leaf, which the index and the all-left rightmost path already fix |
| 2026-10-28 | A consumer signs `data_tree_root` and `data_size` and derives `data_commitment` (§6). It does not sign the commitment beside a separate size. A separate size can disagree with the size inside the commitment, and a verifier cannot check it without the root. The divergent record shares the honest record's key, so state bound only to the commitment (a signature over it, a key-scoped row) also covers the divergent record, and the divergent size reaches size-scoped state. A derived commitment cannot disagree with the signed size. Considered and rejected: signing the commitment directly to bind the geometry in the signature. Neither form authenticates a geometry that the consumer chooses. The node gets the geometry from trusted consensus configuration. |
| 2026-12-08 | A segment range proof stores only boundary siblings. It lists in-chunk boundaries for each covered chunk, then chunk-level boundaries, then the size witness. Within one level, the left boundary is first. This order lets the verifier consume hashes while it rebuilds the range from leaves to root. For one segment that contains data, each level has the same one sibling as the segment proof, so the proof bytes are identical. The segment verifier also accepts an empty segment in a valid chunk. The range verifier rejects an empty range and a first segment at or after the data-segment count. Considered and rejected: a recursive subtree order, which does not make the one-segment equality direct; and independent segment proofs, which repeat shared siblings. |
| 2026-12-08 | A noted tree is an index for leaves that have no fixed position. Each leaf has a positive size. Its note is its cumulative exclusive end. A proof opens the leaf value and proves the byte range of that leaf. The node ledger `tx_root` is the last v1 tree in the proof chain. It has no domain tags, it uses double hashing, and its proof walk ignores note bytes. The ledger `tx_root` will use the noted tree. The external gateway uses the same noted tree for its bundle root, so both repositories use the same format and vectors. |
| 2026-12-08 | A noted proof gets every direction from `(leaf_index, leaf_count)` with the RFC 9162 walk. Pivots do not select directions. This rule matches the chunk-level climb, binds the leaf index and the tree shape, and permits one verifier design in the node and the gateway. |
| 2026-12-08 | `leaf_index` and `leaf_count` are verifier inputs, as they are for chunk proofs. A stored transaction path is kept for each chunk. If the path stored both values, each storage row would use 8 more bytes. A receipt carries both values beside the proof. The verifier checks them against the block transaction list. |
| 2026-12-08 | Noted-tree note checks are consistency checks. They do not select the path. The tree has no root wrapper and does not commit a separate total. The raw total is not in the block header. A receipt needs the proven range of its leaf. It does not need a total from the root. |
| 2026-12-08 | The data commitment uses its own tag: `data_commitment = H(0x0E ‖ data_tree_root ‖ size_witness(G, n))`. It does not use the internal-node tag `0x01`. A commitment that uses the node form can also be named as a tree root for an honest upload of `2^k` chunks. No hash work is necessary to name it, and its chunks open under that name. A store or an API that keeps tree roots and commitments together can then use one type as the other type. The distinct tag makes the two preimage forms different by construction. The external gateway requested this rule and uses the same vectors. Proof bytes do not change. Commitments, chunk keys, and values derived from them change. This rule supersedes the commitment formulas in the 2026-10-18 witness-layout row, Q10, the 2026-10-22 size-witness rows, and the 2026-10-28 chunk-leaf row. |
| 2026-12-11 | One registry is shared with the gateway to prevent further collisions. It assigns `0x05` to node-ledger `tx_root` leaves, `0x06` and `0x07` to the noted tree, `0x09` through `0x0b` to the ingress tree, `0x0c` to data commitments, `0x0d` through `0x13` to gateway values, and `0x14` to the noted count root. Tags `0x05` through `0x07` were reserved for an earlier `tx_root` design that this work replaces. The ingress tree took `0x09` through `0x0b`. This row supersedes the 2026-12-08 commitment-tag row. That row sets the commitment to `H(0x0e ‖ data_tree_root ‖ size_witness(G, n))`. The commitment tag is `0x0c`. |
| 2026-12-11 | The noted root is `H(0x14 ‖ inner_root ‖ be32(leaf_count))` when the leaf count is greater than 0. The verifier already has the leaf count, so this costs one hash and no proof bytes. It closes the shape ambiguity and lets the root alone fix the tree shape and count. Receipts remain valid if headers later drop the transaction id list. The root has no total-size witness. The last leaf's note proves the total, the raw total is not in the header, and a second total could disagree with the notes. This row supersedes the 2026-12-08 noted-tree note-checks row where that row says the tree has no root wrapper. |
| 2026-12-11 | An empty noted tree has leaf count 0 and a root of 32 zero bytes. The count wrapper is not applied. An empty ledger uses this root, so the wrapper must not change it. A proof has no leaf to open, so every leaf index fails. |
| 2026-12-11 | L1 and L2 use separate hash-tag spaces. `0xff` is the L2 escape. It is an external domain, never an L1 structure, and L1 never assigns it. Every hash input that a non-L1 component of the Irys protocol family defines starts with `0xff`. No tagged L1 preimage starts with `0xff`. L1 also has untagged hashes over raw bytes (for example the packed-chunk hash, the v1 merkle tree, VDF steps, block and tx ids). Their first byte can be any value, so they are not domain-separated from L2 hashes, and L2 must not compare its hashes with them. The gateway owns its own name registry for L2 hashes. `0x0d` and `0x0e` are free. `0x0f` to `0x13` stay reserved for the L1 header signing commitment, because the miner signs it. This row supersedes the 2026-12-11 registry row above where that row shares one registry with the gateway and assigns `0x0d` through `0x13` to gateway values. The other assignments in that row stay: `0x05`, `0x06`, `0x07`, `0x09` through `0x0b`, `0x0c`, and `0x14`. |
| 2026-12-14 | Noted-tree sizes are unit-agnostic. A node ledger `tx_root` leaf has size `ceil(data_size / chunk_size)`, so its notes are cumulative chunk counts within the block ledger entry. The gateway bundle root continues to use byte sizes. A node proof now gives the transaction's block chunk range directly. Adding the previous block's ledger `total_chunks` to the proved start gives the absolute ledger chunk offset. This row supersedes the 2026-12-08 noted-tree row where it makes the node `tx_root` notes raw byte sizes. |

Status: binding. The last chunk is a perfect subtree with empty leaves, and the chunk level keeps today's RFC 6962 shape over chunk leaves. Those shape rules are part of the confirmed data tree. They are not a separate log row.

## 12. Signer-bound ingress tree

This section is normative. An ingress root commits one signer to the exact segment bytes in one non-empty, half-open chunk range. It reuses the geometry, node hash, perfect in-chunk shape, and RFC 9162 chunk-level shape defined above. It does not reuse the v1 offset-note ingress tree.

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
    H(0x0b ‖ D ‖ be64(n) ‖ be64(chunk_size) ‖ be16(SPC) ‖ S
           ‖ be32(chunk_start) ‖ be32(chunk_count) ‖ be64(range_size))
```

The witness has only fixed-width fields. It repeats the size and geometry beside `D`, and binds the signer, absolute start, chunk count, and exact byte size. Pairing an anchored commitment with inconsistent metadata cannot produce an accepted paired opening.

`tx_id` and the proof anchor are not tree inputs. A root is reusable only for the same `(D, S, chunk_start, chunk_end)` under the same geometry and size.

### 12.2 Signer-bound chunk roots

Present segment bytes have length `segment_len(n, c, j)` from §2, hash at that exact length, and are never zero-padded:

```
S_(c,j) = ingress_segment_leaf(S, exact_segment_bytes)
        = H(0x09 ‖ S ‖ exact_segment_bytes)
```

Unused trailing positions in a short final chunk use signer-bound empty subtrees:

```
ingress_empty(S, 0) = H(0x09 ‖ S)
ingress_empty(S, k) = node(ingress_empty(S, k - 1),
                           ingress_empty(S, k - 1))
```

An implementation precomputes heights `0..=h` in `h + 1` hashes for one signer. Fold all `SPC = geometry.segments_per_chunk()` positions into the same perfect binary tree used by a data chunk: pair adjacent leaves left to right at every level. Because `SPC` is a power of two, this is also `T` over those positions. It is not a chained left fold. The result is the signer-bound chunk root `R_c^(S)`. Wrap it with the absolute chunk index:

```
L_c = ingress_chunk_leaf(c, R_c^(S))
    = H(0x0a ‖ be32(c) ‖ R_c^(S))
```

No rule uses the literal values 64 or 6. It uses `SPC` and `h = geometry.height()`.

### 12.3 Range tree and incremental builder

Combine `L_chunk_start ..= L_(chunk_end-1)` with the RFC 9162 shape from §4: pair left to right and carry an unpaired rightmost node unchanged. Let that result be `range_tree_root`. The final root always appends the range witness:

```
ingress_root = node(range_tree_root, ingress_range_witness(...))
```

A one-chunk range still has this final node. Its `range_tree_root` is its `INGRESS_CHUNK` leaf.

`IngressTreeBuilder::new(G, D, n, S, chunk_start, chunk_end)` validates the fixed range before hashing. Each push corresponds to the next absolute chunk index `c`; this is the transaction-relative `TxChunkOffset` used in the `INGRESS_CHUNK` preimage. `push_chunk(bytes)` requires exactly `Geometry::chunk_len(n, c)` bytes, hashes the exact signer-bound segment leaves, and fills only the unused tail with signer-bound empties. `push_signer_chunk_root(root, chunk_len)` requires the same exact length and wraps the supplied signer-bound chunk root with `c`. The latter is the compact-cache path. The builder cannot validate a supplied root: the caller must compute it from chunk bytes that the caller verified against `D`, using the same signer and geometry. A root supplied from any other bytes is invalid input even if `chunk_len` matches.

The builder requires exactly `chunk_end - chunk_start` successful pushes. It keeps a binary-counter frontier of at most one peak per level: a push starts at level 0 and carries `node(old_peak, new_hash)` through occupied levels. Memory is `O(log chunk_count)`. `finish` visits occupied peaks from lowest to highest, which is rightmost to leftmost, and sets `acc = node(left_peak, acc)`. This is the RFC shape for odd and non-power-of-two counts. It appends the range witness only after that fold.

### 12.4 Paired chunk opening

`verify_ingress_chunk` accepts the opened chunk bytes, a normal `data_path`, and an `ingress_path`. It verifies both the anchored data commitment and ingress root. It never verifies an ingress root without also verifying the bytes against `D` with `verify_chunk`.

For absolute chunk index `c`, define `r = c - chunk_start`. The ingress path is the RFC range siblings for `(r, chunk_count)`, leaf to root, followed by the 32-byte `INGRESS_RANGE` witness. Its exact length is:

```
32 * (depth(r, chunk_count) + 1)
```

The path is non-empty for a one-chunk range and then contains only the witness. The normal `data_path` is the complete chunk proof from §5, including its final size witness. The verifier checks `n`, then `c < C`, then the range and `chunk_start <= c < chunk_end`, exact chunk byte length, exact data-path length, and exact ingress-path length before hashing. Thus `c >= C` returns `ChunkIndexOutOfRange` before the selected-range check. A valid upload index outside the selected range fails the paired binding. It then:

1. calls `verify_chunk(G, D, n, c, bytes, data_path)`;
2. requires the final ingress hash to equal its own range witness;
3. hashes the exact bytes into `R_c^(S)` and forms `ingress_chunk_leaf(c, R_c^(S))`;
4. climbs the range siblings with relative index `r`;
5. requires `node(range_tree_root, witness) == ingress_root`.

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

The node ledger `tx_root` and the gateway bundle root share this tree. The node ledger sizes each leaf in chunks: `ceil(data_size / chunk_size)`. Its proof range is the transaction's chunk range within the block ledger entry. The gateway bundle root sizes each leaf in bytes, so its proof range is a byte range. Their leaf preimages start with different tags. The `tx_root` leaf preimage is `0x05 ‖ …` and is 86 bytes. The layout is in `docs/20-datachain/04-transaction-root.md` and in `DataTransactionLedger::tx_root_leaf_fields` (`crates/types/src/block.rs`). A gateway bundle leaf preimage is `0xff ‖ len ‖ name ‖ …`. Each leaf value is the 32-byte digest of its preimage. A gateway leaf is an L2 hash. The L1 registry does not assign `0xff`.

### 13.1 Hashes and shape

```
noted_leaf(value, end) = H(0x06 ‖ value ‖ be64(end))
noted_node(left, right, pivot) = H(0x07 ‖ left ‖ right ‖ be64(pivot))
noted_count_root(inner_root, leaf_count) = H(0x14 ‖ inner_root ‖ be32(leaf_count))    when leaf_count > 0
                                         = 32 zero bytes                               when leaf_count = 0
```

When `leaf_count` is 0, the result ignores `inner_root`. The noted-leaf preimage is 41 bytes. The noted-node preimage is 73 bytes. The count-root preimage is 37 bytes when `leaf_count` is greater than 0. `end` is the cumulative exclusive end. It is the sum of the sizes from the first leaf through this leaf. `pivot` is the left child's end. Both notes are big-endian `u64` values. The leaf count must fit in `u32`.

The shape is the RFC 9162 shape. For `n` leaves, `k` is the largest power of two that is strictly below `n`.

```
T(L):
    if |L| == 1: return noted_leaf(L[0].value, L[0].end)
    k = largest power of two below |L|
    return noted_node(T(L[0..k]), T(L[k..]), L[k - 1].end)

root(L) = 32 zero bytes                    if |L| = 0
        = noted_count_root(T(L), |L|)      if |L| > 0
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
3. Read the leaf value and `end`. Require `end > 0`. Start with `noted_leaf(value, end)`.
4. Get all directions from `(leaf_index, leaf_count)` with the RFC 9162 inclusion walk. A pivot does not select a direction.
5. Walk from the leaf to the root. Apply these note rules:
   a. The leaf `start` is the pivot of the first step where the current node is a right child. If there is no such step, `start` is 0. Require `start < end`.
   b. At a right-child step, the sibling is on the left. The first pivot is `start`. Each later right-child pivot is strictly below the previous right-child pivot. Each right-child pivot is greater than 0. These checks show that each left sibling is non-empty.
   c. At a left-child step, the sibling is on the right. The first pivot equals the leaf `end`. Each later left-child pivot is strictly above the previous left-child pivot. Each left-child pivot is less than `u64::MAX`. These checks show that each right sibling is non-empty.
6. At a right-child step, compute `noted_node(sibling, current, pivot)`. At a left-child step, compute `noted_node(current, sibling, pivot)`.
7. Let the computed value be `inner_root`. Compute `noted_count_root(inner_root, leaf_count)`.
8. Require the count root to equal the supplied root.

The result is the leaf value and its proven range `[start, end)`.

The caller applies four rules that are not part of the verifier:

- Take `leaf_index` and `leaf_count` from the containing protocol data, such as the block's transaction list. They are not proof bytes. The count root binds `leaf_count`, so another count fails even when it gives the same path shape.
- Rebuild the expected leaf value from its domain-tagged preimage and require that value to equal the opened value. Never accept a raw 32-byte value as a leaf.
- If the caller knows the total and `leaf_index == leaf_count - 1`, require `end == total`.
- Apply the width rule for the leaf. The node ledger requires `end - start == ceil(data_size / chunk_size)`. The gateway bundle root requires the bundle leaf's byte size.

### 13.4 Cost

For zero leaves the builder hashes nothing and returns 32 zero bytes. For `n > 0` leaves, the builder hashes `n` leaves, `n - 1` nodes, and one count root. It uses `O(n)` memory. A proof has `depth + 1` steps and uses `40 × (depth + 1)` bytes. Verification hashes one leaf, one node for each path step, and one count root. It uses `O(depth)` proof bytes and constant working memory. An empty path check hashes nothing.

## Appendix A. Measurements

### A.1 Proof order and RocksDB compression

This measures the stored size of leaf-to-root and root-to-leaf chunk proofs under LZ4, and the effect of the row trailer.

**Rows.** 65,536 proofs, mainnet geometry (`chunk_size` 262,144, SPC 64). The one-upload case is one 16 GiB upload. Every proof has depth 16. The measured sibling list, without the size witness, is 512 bytes. A raw row is that proof plus a 6-byte trailer: 518 bytes. Value-only LZ4 stores that row at about 80 bytes.

These measurements used proofs without the size witness (§11 Q10). The witness is identical for every row of an upload, so LZ4 shares it. The tables were not re-run. They also predate the chunk leaf (§3), which changes the hash values but not the proof lengths.

**Production settings, as of this writing.** `ChunkMetaByOffset` uses `RocksTuning::baseline` (`crates/database/src/submodule/rocks.rs:172-192`) through `column_options` (`rocks.rs:3617-3696`). Compression is LZ4 (`rocks.rs:3646-3658`). The block size is `BLOCK_BYTES`, 64 KiB (`rocks.rs:60`). `encode_offset_meta` (`crates/database/src/submodule/records.rs:30-54`) writes a non-empty proof, then the CRC little-endian when present (`records.rs:48-50`), then the flags byte (`records.rs:52`). `HAS_PROOF | CRC_PRESENT` is `0x03` (`records.rs:16-18`). The format byte is `1` (`records.rs:14`, `records.rs:53`). An empty proof returns an error (`records.rs:37-39`).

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

**Conclusion.** There is no storage reason to prefer an order. Place the constant row bytes next to the shared run. Leaf to root is the protocol default (§5), so that run is a suffix: the flags and the format byte go directly after the proof, and the CRC goes last.

**Rebuilding the measurement.** The bench code is not in this repo. Two programs produced the tables. Both use `Geometry::MAINNET` and the streaming builder: `push_chunk_root(leaf(preimage), chunk_size)`, then `finish`, then `chunk_proof`. The preimage is 12 bytes: a `u64` upload id in little-endian, then the chunk index as a `u32` in little-endian. Leaf to root is the proof the builder returns. Root to leaf lists those 32-byte hashes from the last hash back to the first.

The per-row CRC is `splitmix32` of the offset, as a wrapping `u32`. Start from `offset + 0x9E3779B9`. Then `x = (x xor (x >> 16)) * 0x85EBCA6B`, `x = (x xor (x >> 13)) * 0xC2B2AE35`, and the result is `x xor (x >> 16)`. This is not a checksum of a chunk. It makes four trailer bytes differ per row. The same CRC is used for both orders.

Value-only table. One upload, id 1, 65,536 chunks. Three trailers, each 6 bytes:

- today: CRC little-endian, then `0x03`, then `0x01`
- constants first: `0x03`, `0x01`, then the CRC little-endian
- 6 random bytes: CRC little-endian, then the low 2 bytes of `splitmix32(offset xor 0xFFFF)`. Every one of those six bytes can differ per row. None is constant

Pack the rows in order into groups of at most 64 KiB. Split only between rows. Compress each group with `LZ4_compress_default`. The `lz4` 1.28.1 crate calls this `lz4::block::compress` with `CompressionMode::DEFAULT` and the size prefix off. Sum the compressed lengths and divide by 65,536.

SST table. Today's trailer only. A non-empty value is the byte string `encode_offset_meta` writes for a proof and a CRC. One-chunk rows in this measurement are the 6-byte trailer and no proof bytes: the measured proof is the sibling list, and that list is empty for one chunk. `encode_offset_meta` returns an error for an empty proof (`records.rs:37-39`), so the measurement writes those six bytes directly.

- One 16 GiB upload: upload id 1, every proof 512 bytes.
- Mixed uploads: each upload is its own tree. Lengths are log-uniform on 1..=4,096 chunks, seed `0xA11CE`, and the last upload is clipped to the chunks left in the 65,536 span. Upload ids start at 1. Draw with xorshift64 (`x ^= x << 13`, `x ^= x >> 7`, `x ^= x << 17`). Bucket `draw % 13` selects the size class: bucket 0 is 1 chunk, and bucket `k` (1..=12) is `2^(k-1)+1 ..= 2^k`. The size inside the class is uniform in the draw. This draw yields 96 uploads.
- One-chunk uploads: 65,536 trees of one chunk. The measured one-chunk proof is empty, so the order does not change a byte.
- Key: the offset as 4 big-endian bytes. Offsets are `0..=65535`.
- Open `ChunkMetaByOffset` with the baseline options cited above. Write one batch, flush the family, then compact the whole key range with bottommost compaction forced. The SST size is the sum of live file sizes for that family.

The one-chunk SST matches to the byte in either order. The blobs preset sends a value to a blob file at or above 2,048 bytes (`BLOB_MIN_BYTES`, `rocks.rs` line 67). Every row here is 6 to 518 bytes, so that preset writes the same SST and no blob file. Block-cache size does not change these SST bytes.
