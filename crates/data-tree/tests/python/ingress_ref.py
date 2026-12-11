#!/usr/bin/env python3
"""Independent reference for the signer-bound ingress vectors.

Written from crates/data-tree/docs/spec.md only (sections 2-5 and 12).
Python 3 standard library only. Data bytes: b[i] = (i * 31 + seed) mod 251
(the vector file's data rule).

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

# §3 tags
TAG_LEAF = b"\x00"
TAG_NODE = b"\x01"
TAG_SIZE = b"\x02"
TAG_CHUNK_INDEX = b"\x08"
TAG_INGRESS_SEGMENT = b"\x09"
TAG_INGRESS_CHUNK = b"\x0a"
TAG_INGRESS_RANGE = b"\x0b"
TAG_DATA_COMMITMENT = b"\x0c"


def sha256(data):
    return hashlib.sha256(data).digest()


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
    return sha256(TAG_LEAF + segment_bytes)


def node(left, right):
    return sha256(TAG_NODE + left + right)


def size_witness(chunk_size, segments_per_chunk, data_size):
    return sha256(TAG_SIZE + be64(data_size) + be64(chunk_size) + be16(segments_per_chunk))


def chunk_leaf(chunk_index, chunk_root):
    return sha256(TAG_CHUNK_INDEX + be32(chunk_index) + chunk_root)


def data_commitment(data_tree_root, witness):
    return sha256(TAG_DATA_COMMITMENT + data_tree_root + witness)


def ingress_segment_leaf(signer, segment_bytes):
    return sha256(TAG_INGRESS_SEGMENT + signer + segment_bytes)


def ingress_chunk_leaf(chunk_index, signer_chunk_root):
    return sha256(TAG_INGRESS_CHUNK + be32(chunk_index) + signer_chunk_root)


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


# Perfect in-chunk subtree: pair adjacent leaves left to right at every level.
def perfect_levels(leaves):
    levels = [list(leaves)]
    while len(levels[-1]) > 1:
        below = levels[-1]
        levels.append([node(below[i], below[i + 1]) for i in range(0, len(below), 2)])
    return levels


def perfect_root(leaves):
    return perfect_levels(leaves)[-1][0]


def perfect_siblings(leaves, index):
    levels = perfect_levels(leaves)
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
    # §12.2: unused trailing positions use ingress_empty(S, 0) = H(0x09 ‖ S).
    empty_leaf = sha256(TAG_INGRESS_SEGMENT + signer)
    return [empty_leaf if s is None else ingress_segment_leaf(signer, s) for s in segments]


def ingress_empty(signer, height):
    value = sha256(TAG_INGRESS_SEGMENT + signer)
    for _ in range(height):
        value = node(value, value)
    return value


def ingress_range_witness(geometry, commitment, data_size, signer, chunk_start, chunk_end):
    chunk_count_total = geometry.chunk_count(data_size)
    assert chunk_start < chunk_end <= chunk_count_total
    chunk_count = chunk_end - chunk_start
    range_start = chunk_start * geometry.chunk_size
    range_end = min(data_size, chunk_end * geometry.chunk_size)
    range_size = range_end - range_start
    witness = sha256(
        TAG_INGRESS_RANGE
        + commitment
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
        ingress_chunk_leaf(c, perfect_root(ingress_segment_leaves(signer, all_segments[c])))
        for c in range(chunk_start, chunk_end)
    ]
    ingress_root = node(tree_root(range_leaves), range_witness)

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
        ingress_in_chunk = perfect_siblings(ingress_segment_leaves(signer, segments), j)
        real_count = geometry.real_segment_count(data_size, c)
        for level, sibling in enumerate(ingress_in_chunk):
            if ((j >> level) ^ 1) << level >= real_count:
                assert sibling == ingress_empty(signer, level)
        ingress_path = ingress_in_chunk + audit_path(c - chunk_start, range_leaves) + [range_witness]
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
    expect("leaf('')", leaf(b""), "6e340b9cffb37a989ca544e6bb780a2c78901d3fb33738768511a30617afa01d")
    expect(
        "size_witness(G,917504)",
        size_witness(262144, 64, 917504),
        "438a131aaf3445c16ab8b8f66374f8ec253f8bce7acc9efd91f722e2409ef89e",
    )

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
        1: ("0f5fe2ca48d3d3f37848fc851257fc094c8b27feaa82c905b2b8ffbd177f6543",
            "1484789ef786ac19d899870f09c570e3b30fe569357bd172b51042e87735ab87"),
        33: ("3bf5a0750be0980d8941fdf6778ba8b61b633599aee08a7d710d8566a4baa787",
             "77c6b9844bda984296e32693cb0e2e476318b0e5f0815372e89a0d4759756d32"),
        157: ("ca4c355dba86031d9f6eb8d8955305abf03cdc51de06ed264873a247148d64e1",
              "bee0d214ef6d2eaad82388b88e0177ec34ba4c6d7b59a4b280b8dd2bc8517df3"),
    }
    for n, (want_root, want_commitment) in printed_testing.items():
        _, root, commitment = roots(testing, plain_data(n))
        expect(f"testing root n={n}", root, want_root)
        expect(f"testing commitment n={n}", commitment, want_commitment)
    _, root, commitment = roots(mainnet, plain_data(917504))
    expect("mainnet root 917504", root, "7f4f92981ff51822adf2c7f7a394a9536e764256c8bd8b4d5daef31a62b8de07")
    expect("mainnet commitment 917504", commitment,
           "9e8167dfda6281659470abcf2a89e0529e79142f29d7e198061b41c6d1bb907d")

    # Printed n = 112 segment proof (c = 3, j = 1).
    data = plain_data(112)
    leaves, _, _ = roots(testing, data)
    proof = (
        perfect_siblings(data_segment_leaves(chunk_segments(testing, data, 112, 3)), 1)
        + audit_path(3, leaves)
        + [size_witness(32, 4, 112)]
    )
    expect("n=112 segment proof (3,1)", b"".join(proof), "".join([
        "82bdff7cd7950d248431b84dd588f1777777ee141ebc86ac8f72080aaf11e0e5",
        "fe43d66afa4a9a5c4f9c9da89f4ffb52635c8f342e7ffb731d68e36c5982072a",
        "fbc10578ab6a756a167ab57c071797202dd7a56d16acca9b268c230c87b0a7cc",
        "4bde04027ed46b4dc676b850d95e5b4f8ab4092f4c374528905967fbc157e399",
        "80a98067aa92e3bf32b45c5afa5ff2bf38640d51a0e4e338b938bf735f99b0e9",
    ]))

    # Signer-bound ingress table: signer 0x31 x 20, b[i] = i mod 251, n = chunk_size + 1, [0, 2).
    signer = b"\x31" * 20
    expect("ingress_segment_leaf(S,'segment')", ingress_segment_leaf(signer, b"segment"),
           "fcf16a1cd50e0eb8d33bcfaa4d529ac8a3993b51cfa0ab28514bb85cfb9e3fca")
    expect("ingress_empty(S,0)", ingress_empty(signer, 0),
           "0b61b49d1022b3768ea85ae73f92d2995b189eb012228eca13e889fe565cdef3")
    printed_ingress = [
        (testing, "4b904bdf79780c1e567865174b000f4f44ab0df700ab89300784058635317bc3",
         "79edcae98d1bd3ef9ebe4ca9a4c5f001a3537a6066e65c3d441ba947a6e3da19",
         "057cbb287badea4af311673e3b181b2b819536a4ddd991f1fd4efbfa037ca8aa",
         "e4769eb187baa5c948582b7a646a68043eae64b3903ecf6d4f344255eb35a71d"),
        (mainnet, "b967f765443088decff43bcb6f19d3236444250ba75226770d969811721d1c3c",
         "925c26cd6607ae2f94a8b22eb4cdc4a62ab0ebb128fbe2b8976a61f78810bdb1",
         "0561051cd9f1fc96852571d251d236489117d8d3e9099681f88458d421355907",
         "6bad7a1f92e34cace8d891feb652e2bc64522715cee01b8733ce89abaf970e7e"),
    ]
    for geometry, want_empty, want_final_root, want_witness, want_ingress_root in printed_ingress:
        n = geometry.chunk_size + 1
        data = plain_data(n)
        label = f"ingress cs={geometry.chunk_size}"
        expect(label + " ingress_empty(S,h)", ingress_empty(signer, geometry.height), want_empty)
        _, _, commitment = roots(geometry, data)
        signer_roots = [
            perfect_root(ingress_segment_leaves(signer, chunk_segments(geometry, data, n, c)))
            for c in range(2)
        ]
        expect(label + " final signer chunk root", signer_roots[1], want_final_root)
        witness, _ = ingress_range_witness(geometry, commitment, n, signer, 0, 2)
        expect(label + " range witness", witness, want_witness)
        root = node(tree_root([ingress_chunk_leaf(c, r) for c, r in enumerate(signer_roots)]), witness)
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
        output_text = json.dumps(regenerated, indent=2) + "\n"
        with open(sys.argv[2], "w") as handle:
            handle.write(output_text)
        print("byte-identical to source:", output_text == source_text)
    return 0 if not failures and matched == total else 1


if __name__ == "__main__":
    sys.exit(main())
