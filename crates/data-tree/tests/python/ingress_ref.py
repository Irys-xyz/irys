#!/usr/bin/env python3
"""Independent reference for the signer-bound ingress vectors.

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
"""

import hashlib
import json
import sys

# §3 L1 name registry
NAME_SEGMENT_LEAF = "irys/l1/data-root/v1/segment-leaf"
NAME_NODE = "irys/l1/data-root/v1/node"
NAME_CHUNK_LEAF = "irys/l1/data-root/v1/chunk-leaf"
NAME_SIZE_WITNESS = "irys/l1/data-commitment/v1/size-witness"
NAME_DATA_COMMITMENT = "irys/l1/data-commitment/v1"
NAME_INGRESS_SEGMENT_LEAF = "irys/l1/ingress-root/v1/segment-leaf"
NAME_INGRESS_CHUNK_LEAF = "irys/l1/ingress-root/v1/chunk-leaf"
NAME_INGRESS_NODE = "irys/l1/ingress-root/v1/node"
NAME_INGRESS_RANGE_WITNESS = "irys/l1/ingress-root/v1/range-witness"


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


def size_witness(chunk_size, segments_per_chunk, data_size):
    return tagged_hash(
        NAME_SIZE_WITNESS, be64(data_size) + be64(chunk_size) + be16(segments_per_chunk)
    )


def chunk_leaf(chunk_index, chunk_root):
    return tagged_hash(NAME_CHUNK_LEAF, be32(chunk_index) + chunk_root)


def data_commitment(data_tree_root, witness):
    return tagged_hash(NAME_DATA_COMMITMENT, data_tree_root + witness)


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


def ingress_range_witness(geometry, commitment, data_size, signer, chunk_start, chunk_end):
    chunk_count_total = geometry.chunk_count(data_size)
    assert chunk_start < chunk_end <= chunk_count_total
    chunk_count = chunk_end - chunk_start
    range_start = chunk_start * geometry.chunk_size
    range_end = min(data_size, chunk_end * geometry.chunk_size)
    range_size = range_end - range_start
    witness = tagged_hash(
        NAME_INGRESS_RANGE_WITNESS,
        commitment
        + be64(data_size)
        + be64(geometry.chunk_size)
        + be16(geometry.segments_per_chunk)
        + signer
        + be32(chunk_start)
        + be32(chunk_count)
        + be64(range_size)
    )
    return witness, range_size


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
    chunk_leaves = [
        chunk_leaf(c, perfect_root(data_segment_leaves(all_segments[c]))) for c in range(chunk_total)
    ]
    data_tree_root = tree_root(chunk_leaves)
    witness = size_witness(geometry.chunk_size, geometry.segments_per_chunk, data_size)
    commitment = data_commitment(data_tree_root, witness)

    range_witness, range_size = ingress_range_witness(
        geometry, commitment, data_size, signer, chunk_start, chunk_end
    )
    range_leaves = [
        ingress_chunk_leaf(
            c, perfect_root(ingress_segment_leaves(signer, all_segments[c]), ingress_node)
        )
        for c in range(chunk_start, chunk_end)
    ]
    ingress_root = ingress_node(ingress_tree_root(range_leaves), range_witness)

    result = {
        "range_size": range_size,
        "data_tree_root_hex": data_tree_root.hex(),
        "data_commitment_hex": commitment.hex(),
        "ingress_root_hex": ingress_root.hex(),
        "opening": None,
    }

    opening = case["opening"]
    if opening is not None:
        c = opening["chunk"]
        j = opening["segment"]
        assert chunk_start <= c < chunk_end
        assert j < geometry.real_segment_count(data_size, c)  # §12.5 sampling rule
        segments = all_segments[c]
        # §5: segment proof = h in-chunk siblings, chunk-level path, size witness.
        data_path = (
            perfect_siblings(data_segment_leaves(segments), j)
            + audit_path(c, chunk_leaves)
            + [witness]
        )
        # §12.5: h signer-bound in-chunk siblings, range path for r, range witness.
        ingress_in_chunk = perfect_siblings(
            ingress_segment_leaves(signer, segments), j, ingress_node
        )
        real_count = geometry.real_segment_count(data_size, c)
        for level, sibling in enumerate(ingress_in_chunk):
            if ((j >> level) ^ 1) << level >= real_count:
                assert sibling == ingress_empty(signer, level)
        ingress_path = ingress_in_chunk + ingress_audit_path(c - chunk_start, range_leaves) + [range_witness]
        result["opening"] = {
            "chunk": c,
            "segment": j,
            "segment_hex": segments[j].hex(),
            "data_path_hex": b"".join(data_path).hex(),
            "ingress_path_hex": b"".join(ingress_path).hex(),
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
    printed_size_witness = {
        1: "231682c979289dea598a0c7c5ebd11c8f142fc755b3761e5445457df42e45942",
        4096: "648b7aac2b945ae869dff64c43277b2a3efd5f01713c4e60acb886fb8972085f",
        262144: "8530188c4fca84019466ce8d7807bb40dfdde4ada6d62e1a554607eef3c57e3d",
        917504: "7a3167415eb98f2d7bec09415e9d039aa7539ca6d8799420df366306e54bf90a",
    }
    for n, want in printed_size_witness.items():
        expect(f"size_witness(G,{n})", size_witness(262144, 64, n), want)

    def plain_data(data_size):
        return bytes(i % 251 for i in range(data_size))

    def roots(geometry, data):
        n = len(data)
        leaves = [
            chunk_leaf(c, perfect_root(data_segment_leaves(chunk_segments(geometry, data, n, c))))
            for c in range(geometry.chunk_count(n))
        ]
        root = tree_root(leaves)
        return leaves, root, data_commitment(
            root, size_witness(geometry.chunk_size, geometry.segments_per_chunk, n)
        )

    printed_testing = {
        1: ("f2a0cb19ccdca6afbfac2fc7896e15749833407363fee574dbd09779fe6a1382",
            "8084dc38e4a1c9f35b41f4d7fc158db71085e1c4086ae1b5b6b1802850f7a5ce"),
        8: ("7892def72f21fd1a39871622c80693a8182b488a2f79b419d91bc33512e26b2c",
            "2903d1bf3aa938b1edd54138f7443a8ede121ebaeec8ae2b1eb8e7aec5e7027f"),
        9: ("64f7d0c3a015bad3bd0b3e04b83e4cfb80054edbeaf36bef7d791a677c346e6e",
            "f2c61bcf0914cfacac5059929d9ee85b30a933bd02291f130a9fd27f87f16b8b"),
        32: ("4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d",
             "22bb2ab489fc1ea466f1122832ac23537d4704200616e68207e0f18ff58e2ffa"),
        33: ("92e460157dc6ff6b6932a47d88072910ebf513dc7936158f800cdc15c508be2d",
             "2600dbbfde6c127299b6a30f01e6b49172cc4e4999870b354dbb80b7cec93b74"),
        112: ("fbe819b8e5a6a056cfd8d4b8243d5c5c6693afea2912bab29f2f7de68729e29b",
              "8b38e3bba7ec37c9d3b984c223d2c1ee50e1e39c69a9d6d1c74313a5433edb9e"),
        157: ("5dde742c538c840a0ed31633c454aa9a0a007b8d58d3109eb0cf099ba583a903",
              "b5af0d58668e0e2dcbdefb6363b0cf4e5610e2553475b2acd837f50def867bb0"),
    }
    for n, (want_root, want_commitment) in printed_testing.items():
        _, root, commitment = roots(testing, plain_data(n))
        expect(f"testing root n={n}", root, want_root)
        expect(f"testing commitment n={n}", commitment, want_commitment)
    printed_mainnet = {
        1: ("7232f1b5d5fa7d49cc2ea4ebf5399bc9f4ca5282d5127295dcc9b40d309e700b",
            "81541bf20dc6e3b8a1c2b0725cd21b7588ceeaa2154685e1117022a7015176ad"),
        4095: ("ed96c8f7d57d511c8e617b3de0398fc27ee58d7123cefc8029f0a1ac44127328",
               "d5f29dd210e6f91d0c3a4511c8a4dde7f6e6d6480bd5505254177884b99e3c78"),
        4096: ("348af6752f79447afc7328d6a3f7c16a5a1117bfac1a45f4eba2ccd346d4a1b8",
               "723427b865512433a4bc8162d996312544fae1f65d9c614857af8f3fcb5c3e74"),
        4097: ("ced9b1beb0e51841ad80ab8bc7d2e494655d4bb0f8443b0249d886c095f2caf0",
               "a77116564062c2c9e13f2b86d0003bdd6c7f76d38b721ea2a04fba2885a263f6"),
        262143: ("c843ec0da8fa1c48315f51fdc55dae90e48a9663cbd879448bcc0648ba7f3d22",
                 "b5b23f6f4f4936d52eb9afb7ec4ccaa1fbbcd6b304c0ad3c1ff6c2ac459cb6dd"),
        262144: ("d775a5ca8d6b94197bfa1217233194c3edbba1984c8571383947228a6fd0c3ef",
                 "fc43bac97ab5391b170c3c4fe73ccb90d4e56f00aad267a7901ccf7715828fc0"),
        262145: ("9129ad6cb023e604714a761d3a3a768cfec298e546f2adbd104dfd4eb561da0b",
                 "5404c1d83f34d753d3fcda32da28fa388a2caecfd7578a25c3b9c1aca16d768e"),
        917504: ("bae320586048e4ae1bae0348fd6a584e81592fbf7c511a6dead603c12ed0e5b6",
                 "e31792297b65a685d3f3fe5a0634f706f42b52cb75c6289d17c7a999b58e78b1"),
        1310720: ("ce139d506bd3d9486a2bad5f5a3dd44465d6aa00a0ceabbef60e1deb4552b71c",
                  "a6edaea056aab9c6875cebfe4d5b7d810cbc8e3d75cbd60790e890097666c756"),
    }
    for n, (want_root, want_commitment) in printed_mainnet.items():
        _, root, commitment = roots(mainnet, plain_data(n))
        expect(f"mainnet root n={n}", root, want_root)
        expect(f"mainnet commitment n={n}", commitment, want_commitment)

    # Printed n = 112 values: R_3, chunk_leaf(3, R_3), chunk proof c = 2, segment proof (3, 1).
    data = plain_data(112)
    leaves, _, _ = roots(testing, data)
    chunk_3_leaves = data_segment_leaves(chunk_segments(testing, data, 112, 3))
    expect("n=112 R_3", perfect_root(chunk_3_leaves),
           "0fabf06511a01ffd95a880593e0fb50e98ebd2e6983235914bb0a28aa85547c2")
    expect("n=112 chunk_leaf(3,R_3)", leaves[3],
           "c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742")
    expect("size_witness(testing,112)", size_witness(32, 4, 112),
           "2d4039ab06653a999ecb02f62bda0701f15d51c2efb424fe40e05b06c3c4a50d")
    chunk_proof = audit_path(2, leaves) + [size_witness(32, 4, 112)]
    expect("n=112 chunk proof c=2", b"".join(chunk_proof), "".join([
        "c8c91cb1194dc6a01b5c021b06e3f376782ae1560db0d88b3080a1f35639a742",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
        "2d4039ab06653a999ecb02f62bda0701f15d51c2efb424fe40e05b06c3c4a50d",
    ]))
    proof = (
        perfect_siblings(chunk_3_leaves, 1)
        + audit_path(3, leaves)
        + [size_witness(32, 4, 112)]
    )
    expect("n=112 segment proof (3,1)", b"".join(proof), "".join([
        "c1dceced98e1e13638fe98c89922d577e2f5ad926f608b2af90dbed4d6d5eb31",
        "a642b4f0d759254ca69923daf375b3b326ffed4f7290cc3fb9afa6ba4348cf10",
        "9f8c81ac3e91b44a65b87932edbc26a21bc24deb532401f53e58e4aaa7cd3972",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
        "2d4039ab06653a999ecb02f62bda0701f15d51c2efb424fe40e05b06c3c4a50d",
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
         "c1e270d46f6df8664cb2ddf15f94c21632be292f61b273c9d50819fd2f8744fb",
         "240e58826a0a67a9eb327072d01ba3b803eacf93b749de4e78f492a4cbb13b80"),
        (mainnet, "91c83c94b2468deab83b0787aa097721ee7213eae402d4d5f1eedc9b550dec7a",
         "c03a65ba089dd5e6f38cb32120e98cbb84cf1be04a385c538f390460fc956004",
         "5416f0e61c02aaa98bda7481c7e6430e3790f412638a8cd7cba99bd18e10b9cd",
         "3a0d7aed1da23b1129fbaf0ff9b6024782bd64bdf97d2d5c04bb70eb635e0fa1"),
    ]
    for geometry, want_empty, want_final_root, want_witness, want_ingress_root in printed_ingress:
        n = geometry.chunk_size + 1
        data = plain_data(n)
        label = f"ingress cs={geometry.chunk_size}"
        expect(label + " ingress_empty(S,h)", ingress_empty(signer, geometry.height), want_empty)
        _, _, commitment = roots(geometry, data)
        signer_roots = [
            perfect_root(
                ingress_segment_leaves(signer, chunk_segments(geometry, data, n, c)),
                ingress_node,
            )
            for c in range(2)
        ]
        expect(label + " final signer chunk root", signer_roots[1], want_final_root)
        witness, _ = ingress_range_witness(geometry, commitment, n, signer, 0, 2)
        expect(label + " range witness", witness, want_witness)
        root = ingress_node(
            ingress_tree_root([ingress_chunk_leaf(c, r) for c, r in enumerate(signer_roots)]),
            witness,
        )
        expect(label + " ingress root", root, want_ingress_root)
    return failures


OUTPUT_FIELDS = ["range_size", "data_tree_root_hex", "data_commitment_hex", "ingress_root_hex"]
OPENING_FIELDS = ["segment_hex", "data_path_hex", "ingress_path_hex"]


def main():
    failures = spec_section_10_self_check()
    print("spec §10 self-check:", "PASS" if not failures else "FAIL")
    for failure in failures:
        print("  " + failure)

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
        new_case = dict(case)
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
