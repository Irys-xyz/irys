#!/usr/bin/env python3
"""Independent reference for the data paths, the data commitment and the
signer-bound ingress vectors.

Written from crates/data-tree/docs/spec.md only (sections 2-5 and 12).
Every hash is the BIP-340 tagged hash of spec section 3 under its L1 registry
name. Python 3 standard library only. Data bytes:
b[i] = (i * 31 + seed) mod 251 (the vector file's data rule).

It reads no crate source. It is the source of the output fields of
crates/data-tree/vectors/ingress-independent.json, so that file checks the
crate against a separate implementation. CI does not run it. Run it after a
change to the hashes of spec sections 2-5 or 12:

    python3 -I crates/data-tree/tests/python/ingress_ref.py \
        crates/data-tree/vectors/ingress-independent.json \
        crates/data-tree/vectors/ingress-independent.json

Usage: ingress_ref.py <ingress-independent.json> [<output.json>]
Prints a per-case, per-field match table. With <output.json>, writes the
file with every output field taken from this script.

Usage: ingress_ref.py --check-data <vectors directory>
Recomputes every commitment and proof in chunk_proofs.json,
segment_proofs.json and segment_range_proofs.json, and compares them.
"""

import hashlib
import json
import sys

# §3 L1 name registry
NAME_SEGMENT_LEAF = "irys/l1/data-root/v1/segment-leaf"
NAME_NODE = "irys/l1/data-root/v1/node"
NAME_CHUNK_LEAF = "irys/l1/data-root/v1/chunk-leaf"
NAME_DATA_COMMITMENT = "irys/l1/data-commitment/v2"
NAME_INGRESS_SEGMENT_LEAF = "irys/l1/ingress-root/v1/segment-leaf"
NAME_INGRESS_CHUNK_LEAF = "irys/l1/ingress-root/v1/chunk-leaf"
NAME_INGRESS_NODE = "irys/l1/ingress-root/v1/node"
NAME_INGRESS_ROOT = "irys/l1/ingress-root/v2"


def sha256(data):
    return hashlib.sha256(data).digest()


# §3: tagged_hash(name, msg) = SHA-256(SHA-256(name) ‖ SHA-256(name) ‖ msg)
def tagged_hash(name, msg):
    name_hash = sha256(name.encode("ascii"))
    return sha256(name_hash + name_hash + msg)


def be16(value):
    assert 0 <= value < 1 << 16
    return value.to_bytes(2, "big")


def be32(value):
    assert 0 <= value < 1 << 32
    return value.to_bytes(4, "big")


def be64(value):
    assert 0 <= value < 1 << 64
    return value.to_bytes(8, "big")


# §3 hash functions
def leaf(segment_bytes):
    return tagged_hash(NAME_SEGMENT_LEAF, segment_bytes)


def node(left, right):
    return tagged_hash(NAME_NODE, left + right)


def ingress_node(left, right):
    return tagged_hash(NAME_INGRESS_NODE, left + right)


def chunk_leaf(chunk_index, chunk_root):
    return tagged_hash(NAME_CHUNK_LEAF, be32(chunk_index) + chunk_root)


def data_commitment(geometry, data_root, data_size):
    message = (
        data_root
        + be64(data_size)
        + be64(geometry.chunk_size)
        + be16(geometry.segments_per_chunk)
    )
    assert len(message) == 50
    return tagged_hash(NAME_DATA_COMMITMENT, message)


def ingress_segment_leaf(signer, segment_bytes):
    return tagged_hash(NAME_INGRESS_SEGMENT_LEAF, signer + segment_bytes)


def ingress_chunk_leaf(chunk_index, signer_chunk_root):
    return tagged_hash(NAME_INGRESS_CHUNK_LEAF, be32(chunk_index) + signer_chunk_root)


class Geometry:
    """§2 geometry G = (chunk_size, segments_per_chunk)."""

    def __init__(self, chunk_size, segments_per_chunk):
        assert segments_per_chunk >= 1 and segments_per_chunk & (segments_per_chunk - 1) == 0
        assert segments_per_chunk <= 256
        assert chunk_size >= 1 and chunk_size % segments_per_chunk == 0
        self.chunk_size = chunk_size
        self.segments_per_chunk = segments_per_chunk
        self.segment_size = chunk_size // segments_per_chunk
        self.height = segments_per_chunk.bit_length() - 1

    def chunk_count(self, data_size):
        assert data_size >= 1
        return -(-data_size // self.chunk_size)

    def chunk_len(self, data_size, chunk_index):
        assert chunk_index < self.chunk_count(data_size)
        return min(self.chunk_size, data_size - chunk_index * self.chunk_size)

    def segment_len(self, data_size, chunk_index, segment_index):
        segment_start = chunk_index * self.chunk_size + segment_index * self.segment_size
        if segment_start >= data_size:
            return 0
        return min(self.segment_size, data_size - segment_start)

    def real_segment_count(self, data_size, chunk_index):
        return -(-self.chunk_len(data_size, chunk_index) // self.segment_size)


def largest_power_of_two_below(count):
    assert count > 1
    power = 1
    while power * 2 < count:
        power *= 2
    return power


# §4 chunk-level shape T and audit path
def tree_root(hashes):
    if len(hashes) == 1:
        return hashes[0]
    split = largest_power_of_two_below(len(hashes))
    return node(tree_root(hashes[:split]), tree_root(hashes[split:]))


def audit_path(index, hashes):
    """Siblings of hashes[index], leaf to root (RFC 6962 PATH)."""
    if len(hashes) == 1:
        return []
    split = largest_power_of_two_below(len(hashes))
    if index < split:
        return audit_path(index, hashes[:split]) + [tree_root(hashes[split:])]
    return audit_path(index - split, hashes[split:]) + [tree_root(hashes[:split])]


def ingress_tree_root(hashes):
    if len(hashes) == 1:
        return hashes[0]
    split = largest_power_of_two_below(len(hashes))
    return ingress_node(ingress_tree_root(hashes[:split]), ingress_tree_root(hashes[split:]))


def ingress_audit_path(index, hashes):
    if len(hashes) == 1:
        return []
    split = largest_power_of_two_below(len(hashes))
    if index < split:
        return ingress_audit_path(index, hashes[:split]) + [ingress_tree_root(hashes[split:])]
    return ingress_audit_path(index - split, hashes[split:]) + [
        ingress_tree_root(hashes[:split])
    ]


# Perfect in-chunk subtree: pair adjacent leaves left to right at every level.
def perfect_levels(leaves, node_hash=node):
    levels = [list(leaves)]
    while len(levels[-1]) > 1:
        below = levels[-1]
        levels.append([node_hash(below[i], below[i + 1]) for i in range(0, len(below), 2)])
    return levels


def perfect_root(leaves, node_hash=node):
    return perfect_levels(leaves, node_hash)[-1][0]


def perfect_siblings(leaves, index, node_hash=node):
    levels = perfect_levels(leaves, node_hash)
    siblings = []
    for level in levels[:-1]:
        siblings.append(level[index ^ 1])
        index >>= 1
    return siblings


def chunk_segments(geometry, data, data_size, chunk_index):
    """Exact segment bytes for each of the SPC positions; None past the data."""
    segments = []
    for segment_index in range(geometry.segments_per_chunk):
        length = geometry.segment_len(data_size, chunk_index, segment_index)
        if length == 0:
            segments.append(None)
            continue
        start = chunk_index * geometry.chunk_size + segment_index * geometry.segment_size
        segments.append(data[start:start + length])
    return segments


def data_segment_leaves(segments):
    # §4: a segment past the data is leaf("") = empty(0).
    return [leaf(b"" if s is None else s) for s in segments]


def ingress_segment_leaves(signer, segments):
    # §12.2: unused trailing positions use
    # ingress_empty(S, 0) = tagged_hash("irys/l1/ingress-root/v1/segment-leaf", S).
    empty_leaf = tagged_hash(NAME_INGRESS_SEGMENT_LEAF, signer)
    return [empty_leaf if s is None else ingress_segment_leaf(signer, s) for s in segments]


def ingress_empty(signer, height):
    value = tagged_hash(NAME_INGRESS_SEGMENT_LEAF, signer)
    for _ in range(height):
        value = ingress_node(value, value)
    return value


def ingress_root(range_root, commitment, signer, chunk_start, chunk_count):
    """§12.3 final root."""
    assert chunk_count >= 1
    message = range_root + commitment + signer + be32(chunk_start) + be32(chunk_count)
    assert len(message) == 92
    return tagged_hash(NAME_INGRESS_ROOT, message)


# §5 proofs
def chunk_path(chunk_index, chunk_roots, chunk_leaves):
    """be32(c) || R_c || chunk siblings, leaf to root."""
    return (
        be32(chunk_index)
        + chunk_roots[chunk_index]
        + b"".join(audit_path(chunk_index, chunk_leaves))
    )


def boundary_hashes(start, end, width, subtree):
    """Boundary hashes of leaves [start, end) in a tree of `width` leaves.

    Level 0 first, the left boundary before the right boundary. At level k, node i
    covers leaves [i * 2^k, (i + 1) * 2^k). subtree(first, count) is the hash of
    that aligned group of leaves, cut at `width`.
    """
    assert 0 <= start < end <= width
    hashes = []
    group = 1
    while group < width:
        first_node = start // group
        end_node = -(-end // group)
        node_count = -(-width // group)
        if first_node % 2 == 1:
            hashes.append(subtree((first_node - 1) * group, group))
        if end_node % 2 == 1 and end_node < node_count:
            hashes.append(subtree(end_node * group, group))
        group *= 2
    return hashes


def in_chunk_boundary(segment_leaves, start, end):
    return boundary_hashes(
        start, end, len(segment_leaves),
        lambda first, count: perfect_root(segment_leaves[first:first + count]),
    )


def chunk_range_part(first_chunk, last_chunk, chunk_roots, chunk_leaves):
    items = b"".join(be32(k) + chunk_roots[k] for k in range(first_chunk, last_chunk + 1))
    boundary = boundary_hashes(
        first_chunk, last_chunk + 1, len(chunk_leaves),
        lambda first, count: tree_root(chunk_leaves[first:first + count]),
    )
    return items + b"".join(boundary)


def segment_range_proof(geometry, first_segment, segment_count, leaves_of_chunk, chunk_roots, chunk_leaves):
    """b(first) || b(last) || chunk-range part; b(last) only for another chunk."""
    per_chunk = geometry.segments_per_chunk
    end_segment = first_segment + segment_count
    first_chunk = first_segment // per_chunk
    last_chunk = (end_segment - 1) // per_chunk
    proof = b""
    for chunk_index in sorted({first_chunk, last_chunk}):
        chunk_start = chunk_index * per_chunk
        start = max(first_segment, chunk_start) - chunk_start
        end = min(end_segment, chunk_start + per_chunk) - chunk_start
        proof += b"".join(in_chunk_boundary(leaves_of_chunk(chunk_index), start, end))
    return proof + chunk_range_part(first_chunk, last_chunk, chunk_roots, chunk_leaves)


def vector_bytes(data_size, seed):
    return bytes((index * 31 + seed) % 251 for index in range(data_size))


def compute_case(case):
    geometry = Geometry(case["geometry"]["chunk_size"], case["geometry"]["segments_per_chunk"])
    data_size = case["data_size"]
    signer = bytes.fromhex(case["signer_hex"])
    assert len(signer) == 20
    chunk_start = case["chunk_start"]
    chunk_end = case["chunk_end"]
    data = vector_bytes(data_size, case["seed"])
    chunk_total = geometry.chunk_count(data_size)

    all_segments = [chunk_segments(geometry, data, data_size, c) for c in range(chunk_total)]
    chunk_roots = [perfect_root(data_segment_leaves(all_segments[c])) for c in range(chunk_total)]
    chunk_leaves = [chunk_leaf(c, root) for c, root in enumerate(chunk_roots)]
    data_root = tree_root(chunk_leaves)
    commitment = data_commitment(geometry, data_root, data_size)

    assert chunk_start < chunk_end <= chunk_total
    signer_roots = {
        c: perfect_root(ingress_segment_leaves(signer, all_segments[c]), ingress_node)
        for c in range(chunk_start, chunk_end)
    }
    range_leaves = [ingress_chunk_leaf(c, signer_roots[c]) for c in range(chunk_start, chunk_end)]
    final_root = ingress_root(
        ingress_tree_root(range_leaves), commitment, signer, chunk_start, chunk_end - chunk_start
    )

    result = {
        "data_root_hex": data_root.hex(),
        "data_commitment_hex": commitment.hex(),
        "ingress_root_hex": final_root.hex(),
        "opening": None,
    }

    opening = case["opening"]
    if opening is not None:
        c = opening["chunk"]
        j = opening["segment"]
        assert chunk_start <= c < chunk_end
        assert j < geometry.real_segment_count(data_size, c)  # §12.7 sampling rule
        segments = all_segments[c]
        # §5: single-segment proof = be16(s), h in-chunk siblings, then the chunk path.
        # The ingress path below has no be16(s).
        data_path = be16(j) + b"".join(perfect_siblings(data_segment_leaves(segments), j)) + chunk_path(
            c, chunk_roots, chunk_leaves
        )
        # §12.4: h signer-bound in-chunk siblings, be32(c), R_c^(S), range siblings of r.
        ingress_in_chunk = perfect_siblings(
            ingress_segment_leaves(signer, segments), j, ingress_node
        )
        real_count = geometry.real_segment_count(data_size, c)
        for level, sibling in enumerate(ingress_in_chunk):
            if ((j >> level) ^ 1) << level >= real_count:
                assert sibling == ingress_empty(signer, level)
        ingress_path = (
            b"".join(ingress_in_chunk)
            + be32(c)
            + signer_roots[c]
            + b"".join(ingress_audit_path(c - chunk_start, range_leaves))
        )
        result["opening"] = {
            "chunk": c,
            "segment": j,
            "segment_hex": segments[j].hex(),
            "data_path_hex": data_path.hex(),
            "ingress_path_hex": ingress_path.hex(),
        }
    return result


def spec_section_10_self_check():
    """Check this script against values printed in spec §10."""
    failures = []

    def expect(label, got, want):
        if got.hex() != want:
            failures.append(f"{label}: got {got.hex()} want {want}")

    testing = Geometry(32, 4)
    mainnet = Geometry(262144, 64)
    expect("leaf('')", leaf(b""), "8eb04a374f552f39db73c204512fe4846907d94d0390be3cfcd68e332983adf1")
    empty = leaf(b"")
    for _ in range(6):
        empty = node(empty, empty)
    expect("empty(6)", empty, "a3d9024a1541bd3defe24668ed8b1501711fef24326a0e115f8bc8e07034d65a")
    def plain_data(data_size):
        return bytes(i % 251 for i in range(data_size))

    def roots(geometry, data):
        n = len(data)
        chunk_roots = [
            perfect_root(data_segment_leaves(chunk_segments(geometry, data, n, c)))
            for c in range(geometry.chunk_count(n))
        ]
        leaves = [chunk_leaf(c, chunk_root) for c, chunk_root in enumerate(chunk_roots)]
        root = tree_root(leaves)
        return chunk_roots, leaves, root, data_commitment(geometry, root, n)

    printed_testing = {
        1: ("f2a0cb19ccdca6afbfac2fc7896e15749833407363fee574dbd09779fe6a1382",
            "fe1e836ac9a2462f1165f1dffd55281f6b835bed57692a6ba605f1c573cfa679"),
        8: ("7892def72f21fd1a39871622c80693a8182b488a2f79b419d91bc33512e26b2c",
            "d5dfed24f995792ff09f38d684c71f3a95f7d58f85552948d10db8b4a10b6fd4"),
        9: ("64f7d0c3a015bad3bd0b3e04b83e4cfb80054edbeaf36bef7d791a677c346e6e",
            "06b9ce11cff4f92e38466cc26f076b2195f5c04260552d2651393e5ffd604036"),
        32: ("4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d",
             "69a78b2153f6e91a3e66f8176d6334f273510355a1ee5e94933588c1505b5be2"),
        33: ("92e460157dc6ff6b6932a47d88072910ebf513dc7936158f800cdc15c508be2d",
             "0e32792f72d73cfa263ab6c5dfdec20018f994c1bd439f486c4cb9c128465912"),
        112: ("fbe819b8e5a6a056cfd8d4b8243d5c5c6693afea2912bab29f2f7de68729e29b",
              "2ba72399460db7c48c4e4615280d5b70cbe932640cb549ac2f10fe55aa4f1e05"),
        157: ("5dde742c538c840a0ed31633c454aa9a0a007b8d58d3109eb0cf099ba583a903",
              "7e6fe027aaa70f9d22ad518fd42a8fd9d97e649f2772f6c9996392f75a91f885"),
    }
    for n, (want_root, want_commitment) in printed_testing.items():
        _, _, root, commitment = roots(testing, plain_data(n))
        expect(f"testing root n={n}", root, want_root)
        expect(f"testing commitment n={n}", commitment, want_commitment)
    printed_mainnet = {
        1: ("7232f1b5d5fa7d49cc2ea4ebf5399bc9f4ca5282d5127295dcc9b40d309e700b",
            "80cdbef8e8f5fd198597b71b82c620446026da22b16b31af390bfbdfc12ae1be"),
        4095: ("ed96c8f7d57d511c8e617b3de0398fc27ee58d7123cefc8029f0a1ac44127328",
               "e81c93cfc9d0f79879c83040b3a941fbb3e8aa9013694507ec20b548c7e4e6c9"),
        4096: ("348af6752f79447afc7328d6a3f7c16a5a1117bfac1a45f4eba2ccd346d4a1b8",
               "1102e429ac735a2e14862366d910b49a1a3ea0980ee9945453bfd8f190249e4d"),
        4097: ("ced9b1beb0e51841ad80ab8bc7d2e494655d4bb0f8443b0249d886c095f2caf0",
               "5d9844ccb285f0e8a4b4f2012d54f4aa32daf1a3cce1e5a3e2ede14992f6c8c4"),
        262143: ("c843ec0da8fa1c48315f51fdc55dae90e48a9663cbd879448bcc0648ba7f3d22",
                 "1f5a47b9fb23910a0ce1344e9b7c643c7c605ec6a54a29004ae0bceb851f1366"),
        262144: ("d775a5ca8d6b94197bfa1217233194c3edbba1984c8571383947228a6fd0c3ef",
                 "700064c0b96561131e090315d2f4bfcb2658e14935a6f179116103ce3517d054"),
        262145: ("9129ad6cb023e604714a761d3a3a768cfec298e546f2adbd104dfd4eb561da0b",
                 "3a089acbceda165f29756272929c07c80cb098af61aaa895ae9b9cab4e753534"),
        917504: ("bae320586048e4ae1bae0348fd6a584e81592fbf7c511a6dead603c12ed0e5b6",
                 "e24227c2d2c2e9718a3ed22b5f1eb27e8ef25865b979cca3f0ffc03804a2caa8"),
        1310720: ("ce139d506bd3d9486a2bad5f5a3dd44465d6aa00a0ceabbef60e1deb4552b71c",
                  "5563822a608ed6e6e0b0b507c19ea60a191e96f663fa4204419d605347bea06a"),
    }
    for n, (want_root, want_commitment) in printed_mainnet.items():
        _, _, root, commitment = roots(mainnet, plain_data(n))
        expect(f"mainnet root n={n}", root, want_root)
        expect(f"mainnet commitment n={n}", commitment, want_commitment)

    # Printed n = 112 values: R_3, chunk_leaf(3, R_3), chunk proof c = 2, segment proof (3, 1).
    data = plain_data(112)
    chunk_roots, leaves, _, _ = roots(testing, data)
    chunk_3_leaves = data_segment_leaves(chunk_segments(testing, data, 112, 3))
    expect("n=112 R_3", perfect_root(chunk_3_leaves),
           "0fabf06511a01ffd95a880593e0fb50e98ebd2e6983235914bb0a28aa85547c2")
    expect("n=112 chunk_leaf(3,R_3)", leaves[3],
           "c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742")
    expect("n=112 chunk proof c=2", chunk_path(2, chunk_roots, leaves), "".join([
        "00000002",
        "7405ba8c3e47f4e6801ebe82f359b2ef77c686214b57faac553e185f5042edab",
        "c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
    ]))
    proof = be16(1) + b"".join(perfect_siblings(chunk_3_leaves, 1)) + chunk_path(3, chunk_roots, leaves)
    expect("n=112 segment proof (3,1)", proof, "".join([
        "0001",
        "c1dceced98e1e13638fe98c89922d577e2f5ad926f608b2af90dbed4d6d5eb31",
        "a642b4f0d759254ca69923daf375b3b326ffed4f7290cc3fb9afa6ba4348cf10",
        "00000003",
        "0fabf06511a01ffd95a880593e0fb50e98ebd2e6983235914bb0a28aa85547c2",
        "9f8c81ac3e91b44a65b87932edbc26a21bc24deb532401f53e58e4aaa7cd3972",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
    ]))

    # Signer-bound ingress table: signer 0x31 x 20, b[i] = i mod 251, n = chunk_size + 1, [0, 2).
    signer = b"\x31" * 20
    expect("ingress_segment_leaf(S,'segment')", ingress_segment_leaf(signer, b"segment"),
           "d4a5d9c963c1b6512666f349874648ad2ddf99021caf54c4bb904e67f59c3002")
    expect("ingress_empty(S,0)", ingress_empty(signer, 0),
           "e95d8578c805f3ff8db7bc8067286b39dc774a51f607fe71616e8b2a06f2280d")
    printed_ingress = [
        (testing, "c8a4e178b94e81172bbf7ac551345f867923553d913d1117fa89b5db5c468981",
         "6f95d71fe8d656c48be58ff6a833f27b948614e5fa8cd2579db5d1b520579abc",
         "681d4eead6c4d90b6904bce6705a7606b83040e044bc0fe35a175f1e7ae6ca4c",
         "91ef60becb06eabb99d301aaad2a92a8cb8a2ac829841cd82df0c7f29ccd25a6"),
        (mainnet, "91c83c94b2468deab83b0787aa097721ee7213eae402d4d5f1eedc9b550dec7a",
         "c03a65ba089dd5e6f38cb32120e98cbb84cf1be04a385c538f390460fc956004",
         "62a611a8e058bbbb41b88a44dc373ee462aaafa0390c455e0758cc6b950765de",
         "c7c327380d38f0a4016786b51bb72830382ca89f1dc5561b10b7006fe953ef40"),
    ]
    for geometry, want_empty, want_final_root, want_range_root, want_ingress_root in printed_ingress:
        n = geometry.chunk_size + 1
        data = plain_data(n)
        label = f"ingress cs={geometry.chunk_size}"
        expect(label + " ingress_empty(S,h)", ingress_empty(signer, geometry.height), want_empty)
        _, _, _, commitment = roots(geometry, data)
        signer_roots = [
            perfect_root(
                ingress_segment_leaves(signer, chunk_segments(geometry, data, n, c)),
                ingress_node,
            )
            for c in range(2)
        ]
        expect(label + " final signer chunk root", signer_roots[1], want_final_root)
        range_root = ingress_tree_root(
            [ingress_chunk_leaf(c, r) for c, r in enumerate(signer_roots)]
        )
        expect(label + " range root", range_root, want_range_root)
        root = ingress_root(range_root, commitment, signer, 0, 2)
        expect(label + " ingress root", root, want_ingress_root)
    return failures


class Upload:
    """Data tree of `data_size` bytes b[i] = i mod 251, one chunk in memory at a time."""

    PERIOD = bytes(range(251))

    def __init__(self, geometry, data_size, replaced_leaf):
        self.geometry = geometry
        self.data_size = data_size
        self.replaced_leaf = replaced_leaf
        self.chunk_roots = [
            perfect_root(self.segment_leaves(c)) for c in range(geometry.chunk_count(data_size))
        ]
        self.chunk_leaves = [chunk_leaf(c, root) for c, root in enumerate(self.chunk_roots)]
        self.commitment = data_commitment(geometry, tree_root(self.chunk_leaves), data_size)

    def segment_leaves(self, chunk_index):
        length = self.geometry.chunk_len(self.data_size, chunk_index)
        offset = chunk_index * self.geometry.chunk_size % 251
        repeats = (offset + length) // 251 + 1
        chunk = (self.PERIOD * repeats)[offset:offset + length]
        size = self.geometry.segment_size
        leaves = [
            leaf(chunk[j * size:(j + 1) * size]) for j in range(self.geometry.segments_per_chunk)
        ]
        if self.replaced_leaf is not None:
            # §5: a one-chunk tree whose builder did not use empty(0) at one leaf.
            assert len(range(0, self.data_size, self.geometry.chunk_size)) == 1
            leaves[self.replaced_leaf[0]] = self.replaced_leaf[1]
        return leaves


def check_data_vectors(directory):
    """Recompute every commitment and proof of the data proof files."""
    uploads = {}

    def upload_of(case, geometry):
        assert case["pattern"] == "mod251"
        replaced = case.get("replaced_leaf")
        if replaced is not None:
            replaced = (replaced["leaf_index"], bytes.fromhex(replaced["hash"]))
        key = (geometry["chunk_size"], geometry["segments_per_chunk"], case["data_size"], replaced)
        if key not in uploads:
            uploads[key] = Upload(Geometry(key[0], key[1]), key[2], replaced)
        return uploads[key]

    def chunk_case(upload, case):
        return chunk_path(case["chunk_index"], upload.chunk_roots, upload.chunk_leaves)

    def segment_case(upload, case):
        siblings = perfect_siblings(
            upload.segment_leaves(case["chunk_index"]), case["segment_index"]
        )
        return be16(case["segment_index"]) + b"".join(siblings) + chunk_case(upload, case)

    def range_case(upload, case):
        return segment_range_proof(
            upload.geometry,
            case["first_segment"],
            case["segment_count"],
            upload.segment_leaves,
            upload.chunk_roots,
            upload.chunk_leaves,
        )

    all_matched = True
    for name, proof_of in [
        ("chunk_proofs.json", chunk_case),
        ("segment_proofs.json", segment_case),
        ("segment_range_proofs.json", range_case),
    ]:
        with open(f"{directory}/{name}") as handle:
            file = json.load(handle)
        matched = 0
        for index, case in enumerate(file["cases"]):
            upload = upload_of(case, case.get("geometry") or file["geometry"])
            ok = (
                upload.commitment.hex() == case["data_commitment"]
                and proof_of(upload, case).hex() == case["proof"]
            )
            matched += ok
            if not ok:
                print(f"{name} case {index}: MISMATCH")
        print(f"{name}: matched {matched}/{len(file['cases'])} cases")
        all_matched &= matched == len(file["cases"]) and matched > 0
    return all_matched


OUTPUT_FIELDS = ["data_root_hex", "data_commitment_hex", "ingress_root_hex"]
OPENING_FIELDS = ["segment_hex", "data_path_hex", "ingress_path_hex"]


def main():
    failures = spec_section_10_self_check()
    print("spec §10 self-check:", "PASS" if not failures else "FAIL")
    for failure in failures:
        print("  " + failure)

    if sys.argv[1] == "--check-data":
        matched = check_data_vectors(sys.argv[2])
        return 0 if matched and not failures else 1

    source_path = sys.argv[1]
    with open(source_path) as handle:
        source_text = handle.read()
    cases = json.loads(source_text)
    total = matched = 0
    regenerated = []
    for case in cases:
        computed = compute_case(case)
        cells = []
        for field in OUTPUT_FIELDS:
            ok = computed[field] == case[field]
            total += 1
            matched += ok
            cells.append(f"{field}={'ok' if ok else 'MISMATCH'}")
        if (case["opening"] is None) != (computed["opening"] is None):
            cells.append("opening=MISMATCH(presence)")
            total += 1
        elif case["opening"] is not None:
            for field in OPENING_FIELDS:
                ok = computed["opening"][field] == case["opening"][field]
                total += 1
                matched += ok
                cells.append(f"{field}={'ok' if ok else 'MISMATCH'}")
        print(f"{case['name']}: " + " ".join(cells))
        # The range byte size is bound through the commitment and is not an output.
        new_case = {key: value for key, value in case.items() if key != "range_size"}
        for field in OUTPUT_FIELDS:
            new_case[field] = computed[field]
        new_case["opening"] = computed["opening"]
        regenerated.append(new_case)
    print(f"matched {matched}/{total} fields over {len(cases)} cases")

    if len(sys.argv) > 2:
        if failures:
            print("self-check failed; output was not written")
            return 1
        output_text = json.dumps(regenerated, indent=2) + "\n"
        with open(sys.argv[2], "w") as handle:
            handle.write(output_text)
        print("byte-identical to source:", output_text == source_text)
        return 0
    return 0 if not failures and matched == total else 1


if __name__ == "__main__":
    sys.exit(main())
