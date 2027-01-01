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
NAME_DATA_COMMITMENT = "irys/l1/data-commitment/v1"
NAME_INGRESS_SEGMENT_LEAF = "irys/l1/ingress-root/v1/segment-leaf"
NAME_INGRESS_CHUNK_LEAF = "irys/l1/ingress-root/v1/chunk-leaf"
NAME_INGRESS_NODE = "irys/l1/ingress-root/v1/node"
NAME_INGRESS_ROOT = "irys/l1/ingress-root/v1"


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
        + be64(geometry.segment_size)
    )
    assert len(message) == 56
    return tagged_hash(NAME_DATA_COMMITMENT, message)


def ingress_segment_leaf(signer, segment_bytes):
    return tagged_hash(NAME_INGRESS_SEGMENT_LEAF, signer + segment_bytes)


def ingress_chunk_leaf(chunk_index, signer_chunk_root):
    return tagged_hash(NAME_INGRESS_CHUNK_LEAF, be32(chunk_index) + signer_chunk_root)


class Geometry:
    """§2 geometry G = (chunk_size, segment_size)."""

    def __init__(self, chunk_size, segment_size):
        assert chunk_size >= 1 and segment_size >= 1
        assert chunk_size % segment_size == 0
        segments_per_chunk = chunk_size // segment_size
        assert segments_per_chunk >= 1 and segments_per_chunk & (segments_per_chunk - 1) == 0
        assert segments_per_chunk <= 256
        self.chunk_size = chunk_size
        self.segment_size = segment_size
        self.segments_per_chunk = segments_per_chunk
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


def chunk_segments(geometry, data, data_size, chunk_index):
    """Exact segment bytes for each real segment of `chunk_index` (no empty padding)."""
    real_count = geometry.real_segment_count(data_size, chunk_index)
    segments = []
    for segment_index in range(real_count):
        length = geometry.segment_len(data_size, chunk_index, segment_index)
        assert length > 0
        start = chunk_index * geometry.chunk_size + segment_index * geometry.segment_size
        segments.append(data[start:start + length])
    return segments


def data_segment_leaves(segments):
    # §4: unpadded RFC 9162 over real segments only.
    return [leaf(s) for s in segments]


def ingress_segment_leaves(signer, segments):
    # §12.2: unpadded RFC 9162 over real signer-bound segments only.
    return [ingress_segment_leaf(signer, s) for s in segments]


def ingress_root(range_root, commitment, signer, chunk_start, chunk_end):
    """§12.3 final root over half-open [chunk_start, chunk_end) (start inclusive, end exclusive)."""
    assert chunk_start < chunk_end
    message = range_root + commitment + signer + be32(chunk_start) + be32(chunk_end)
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
        lambda first, count: tree_root(segment_leaves[first:first + count]),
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
    geometry = Geometry(case["geometry"]["chunk_size"], case["geometry"]["segment_size"])
    data_size = case["data_size"]
    signer = bytes.fromhex(case["signer_hex"])
    assert len(signer) == 20
    chunk_start = case["chunk_start"]
    chunk_end = case["chunk_end"]
    data = vector_bytes(data_size, case["seed"])
    chunk_total = geometry.chunk_count(data_size)

    all_segments = [chunk_segments(geometry, data, data_size, c) for c in range(chunk_total)]
    chunk_roots = [tree_root(data_segment_leaves(all_segments[c])) for c in range(chunk_total)]
    chunk_leaves = [chunk_leaf(c, root) for c, root in enumerate(chunk_roots)]
    data_root = tree_root(chunk_leaves)
    commitment = data_commitment(geometry, data_root, data_size)

    assert chunk_start < chunk_end <= chunk_total
    signer_roots = {
        c: ingress_tree_root(ingress_segment_leaves(signer, all_segments[c]))
        for c in range(chunk_start, chunk_end)
    }
    range_leaves = [ingress_chunk_leaf(c, signer_roots[c]) for c in range(chunk_start, chunk_end)]
    final_root = ingress_root(
        ingress_tree_root(range_leaves), commitment, signer, chunk_start, chunk_end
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
        # §5: single-segment proof = be16(s), d in-chunk siblings, then the chunk path.
        # The ingress path below has no be16(s).
        data_path = be16(j) + b"".join(audit_path(j, data_segment_leaves(segments))) + chunk_path(
            c, chunk_roots, chunk_leaves
        )
        # §12.4: d signer-bound in-chunk siblings, be32(c), R_c^(S), range siblings of r.
        ingress_in_chunk = ingress_audit_path(j, ingress_segment_leaves(signer, segments))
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

    testing = Geometry(32, 8)
    mainnet = Geometry(262144, 4096)
    expect("leaf('')", leaf(b""), "8eb04a374f552f39db73c204512fe4846907d94d0390be3cfcd68e332983adf1")

    def plain_data(data_size):
        return bytes(i % 251 for i in range(data_size))

    def roots(geometry, data):
        n = len(data)
        chunk_roots = [
            tree_root(data_segment_leaves(chunk_segments(geometry, data, n, c)))
            for c in range(geometry.chunk_count(n))
        ]
        leaves = [chunk_leaf(c, chunk_root) for c, chunk_root in enumerate(chunk_roots)]
        root = tree_root(leaves)
        return chunk_roots, leaves, root, data_commitment(geometry, root, n)

    printed_testing = {
        1: ("dacd92381d3059c5e1bac21c5c590d40814fc6b500951721d132d2b23d9beda5",
            "b3dc7000f18bfcbdb4015fc98d007afd0485fb45ab5fcd3a7b9c4a60240c3938"),
        8: ("7168d45c5b4cfa6508c7b2daaddef6f7177595d814c3e287b0a0f120a3eb7e49",
            "4b35c67f053ea1462f864e2520650db8ad2e30fe654fe41a388313903d043177"),
        9: ("d764abb7a95898e804454fdcb65ff1024786055b3586c77e345baec0932543c3",
            "a753f9297fb44782a28898579c774489c6964a6a4433b0cd80c9d0f83c89f68b"),
        32: ("4cebbf84774b22e1852979cd98c5c905a07e6f9e99fe5d344824796c9a45bf8d",
             "3d5e79e69e7b82acc71113713677abb731b36f885f163212b46b6ee967d13ccf"),
        33: ("7a30db5bcdad151f8fb0d45628ad38e5cac50045d6ae4ced02756d9a934e6755",
             "c31d361f742dfab9a699442ebadc8ea625d1b4f32299a0d210d4ab8578b6bbd3"),
        112: ("a6f282feab927c626bb97531beaaff8fa33eaaf7ca42a0a0d2b33f5f96d3ae82",
              "d99d15bae1ac66dfd7202f0030b47c67af1570d083107cf3d84ade67ddfcac2c"),
        157: ("5dde742c538c840a0ed31633c454aa9a0a007b8d58d3109eb0cf099ba583a903",
              "2409c70d2e4816f7eed822010e7fe45cad3a1b745e0170f85e373034a6a01589"),
    }
    for n, (want_root, want_commitment) in printed_testing.items():
        _, _, root, commitment = roots(testing, plain_data(n))
        expect(f"testing root n={n}", root, want_root)
        expect(f"testing commitment n={n}", commitment, want_commitment)
    printed_mainnet = {
        1: ("dacd92381d3059c5e1bac21c5c590d40814fc6b500951721d132d2b23d9beda5",
            "ae300596b0587ad89d07caa496f952d7fce02c6c51b56bafcef07e2b427c78ad"),
        4095: ("d2ca8e20e74b080cfec5dab1d520269af4bcbd85b777de33359aed64254b27dc",
               "77e95b5084c5ca8cd038ad53a4b67f8f4949d23f4cd7cef4b7a2b750c288c1bf"),
        4096: ("f55095c26b395c04fe3f93bf3ff648564770b0f3b787dc66f89d22f9eca1c2e3",
               "4fcf1e2aeb67d7fa1cda95212349c46f3b9173464b0025e6eca3c7cdf2b48922"),
        4097: ("a4d17438d154b815ff1f526f73ff67b5a03fc7670e1bedc8d23d2974b6869f16",
               "b3225adc1c321b5cc67aece4d206ab80322b03cce29e0f7d81d114cfe8397a02"),
        262143: ("c843ec0da8fa1c48315f51fdc55dae90e48a9663cbd879448bcc0648ba7f3d22",
                 "e520bb5496132f95e754e25137775387361c358bc9f1aeac6c12fd503a902e14"),
        262144: ("d775a5ca8d6b94197bfa1217233194c3edbba1984c8571383947228a6fd0c3ef",
                 "54d3a260efd37b0d0bb2cebbc94c8e25d782a701967e0ac70dfe3b041ce08202"),
        262145: ("2b44582c7a324f0af64da58a0745107bfa00e442bd984ff21e321180f15e6cf2",
                 "97923faf24873c2c01f8471f786081a08ccf141eccb6f62df402c3172376cba6"),
        917504: ("4f8056329fd6acfddfe3b0d676dfacecac76ce3b6fca403e91f31993e932baa7",
                 "2f97c8bfd1d8b44ee5678f74c0bc0a6c4fb34985b697f9077820d12ae00bbdba"),
        1310720: ("ce139d506bd3d9486a2bad5f5a3dd44465d6aa00a0ceabbef60e1deb4552b71c",
                  "cc50addb041222efae333fa097995f5a03d01275027f12b344c937e355c923b2"),
    }
    for n, (want_root, want_commitment) in printed_mainnet.items():
        _, _, root, commitment = roots(mainnet, plain_data(n))
        expect(f"mainnet root n={n}", root, want_root)
        expect(f"mainnet commitment n={n}", commitment, want_commitment)

    # Printed n = 112 values: R_3, chunk_leaf(3, R_3), chunk proof c = 2, segment proof (3, 1).
    data = plain_data(112)
    chunk_roots, leaves, _, _ = roots(testing, data)
    chunk_3_leaves = data_segment_leaves(chunk_segments(testing, data, 112, 3))
    expect("n=112 R_3", tree_root(chunk_3_leaves),
           "3a80ace0b6eed49ab81fee246ab255f779fe50b84a86690febbd54734e7f6c7c")
    expect("n=112 chunk_leaf(3,R_3)", leaves[3],
           "0171795a70e762f8faf1d79ca15438c7846419c3f5611e240182b1c1279c953a")
    expect("n=112 chunk proof c=2", chunk_path(2, chunk_roots, leaves), "".join([
        "00000002",
        "7405ba8c3e47f4e6801ebe82f359b2ef77c686214b57faac553e185f5042edab",
        "0171795a70e762f8faf1d79ca15438c7846419c3f5611e240182b1c1279c953a",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
    ]))
    proof = be16(1) + b"".join(audit_path(1, chunk_3_leaves)) + chunk_path(3, chunk_roots, leaves)
    expect("n=112 segment proof (3,1)", proof, "".join([
        "0001",
        "c1dceced98e1e13638fe98c89922d577e2f5ad926f608b2af90dbed4d6d5eb31",
        "00000003",
        "3a80ace0b6eed49ab81fee246ab255f779fe50b84a86690febbd54734e7f6c7c",
        "9f8c81ac3e91b44a65b87932edbc26a21bc24deb532401f53e58e4aaa7cd3972",
        "8445631a02af313cade00989234d6428a931629717ccf00150dc4f1a9ee0f934",
    ]))

    # Signer-bound ingress table: signer 0x31 x 20, b[i] = i mod 251, n = chunk_size + 1, [0, 2).
    signer = b"\x31" * 20
    expect("ingress_segment_leaf(S,'segment')", ingress_segment_leaf(signer, b"segment"),
           "d4a5d9c963c1b6512666f349874648ad2ddf99021caf54c4bb904e67f59c3002")
    printed_ingress = [
        (testing,
         "6d7ccf1188a43614033654c5d85dc14a3cb51e02a53f802af151e9172584d180",
         "d8af931f38902d949814b59cceb62bebfb7062e8e13ee60e851d2fd968ed468c",
         "dccce71f8e10abac571363c36aa4e3cb3e820fb4fc8d14cd54c58dece80adb01"),
        (mainnet,
         "53aaa06273b7a0539093d365fb76bf017b0544c3c215bf62d50b692385a83c89",
         "4d388d8db80ce43984dccfc6a4f91e8135cfd06ed99a0bf87ec1d9489addae8b",
         "4ce9516e2adbc5f3b644f94d71ae76ea4e1cae3f468007aabb4328d7b56be749"),
    ]
    for geometry, want_final_root, want_range_root, want_ingress_root in printed_ingress:
        n = geometry.chunk_size + 1
        data = plain_data(n)
        label = f"ingress cs={geometry.chunk_size}"
        _, _, _, commitment = roots(geometry, data)
        signer_roots = [
            ingress_tree_root(
                ingress_segment_leaves(signer, chunk_segments(geometry, data, n, c))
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

    def __init__(self, geometry, data_size):
        self.geometry = geometry
        self.data_size = data_size
        self.chunk_roots = [
            tree_root(self.segment_leaves(c)) for c in range(geometry.chunk_count(data_size))
        ]
        self.chunk_leaves = [chunk_leaf(c, root) for c, root in enumerate(self.chunk_roots)]
        self.commitment = data_commitment(geometry, tree_root(self.chunk_leaves), data_size)

    def segment_leaves(self, chunk_index):
        length = self.geometry.chunk_len(self.data_size, chunk_index)
        offset = chunk_index * self.geometry.chunk_size % 251
        repeats = (offset + length) // 251 + 1
        chunk = (self.PERIOD * repeats)[offset:offset + length]
        size = self.geometry.segment_size
        real_count = self.geometry.real_segment_count(self.data_size, chunk_index)
        return [leaf(chunk[j * size:(j + 1) * size]) for j in range(real_count)]


def check_data_vectors(directory):
    """Recompute every commitment and proof of the data proof files."""
    uploads = {}

    def upload_of(case, geometry):
        assert case["pattern"] == "mod251"
        key = (geometry["chunk_size"], geometry["segment_size"], case["data_size"])
        if key not in uploads:
            uploads[key] = Upload(Geometry(key[0], key[1]), key[2])
        return uploads[key]

    def chunk_case(upload, case):
        return chunk_path(case["chunk_index"], upload.chunk_roots, upload.chunk_leaves)

    def segment_case(upload, case):
        siblings = audit_path(
            case["segment_index"], upload.segment_leaves(case["chunk_index"])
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
