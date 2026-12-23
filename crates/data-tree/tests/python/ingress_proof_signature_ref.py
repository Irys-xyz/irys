#!/usr/bin/env python3
"""Independent reference for the ingress-proof signing digest.

Written from crates/data-tree/docs/spec.md section 3 and section 12.9 only.
Python 3 standard library only. It reads no crate source.

It writes crates/data-tree/vectors/ingress-proof-signature.json. CI does not
run this script. Run it after a change to that digest:

    python3 -I crates/data-tree/tests/python/ingress_proof_signature_ref.py
"""

import hashlib
import json
from pathlib import Path

NAME_DATA_COMMITMENT = "irys/l1/data-commitment/v1"
NAME_SIGNATURE = "irys/l1/ingress-proof/v2/signature"
MESSAGE_LEN = 8 + 32 + 32 + 4 + 4 + 32 + 32


def tagged_hash(name, message):
    tag = hashlib.sha256(name.encode("ascii")).digest()
    return hashlib.sha256(tag + tag + message).digest()


def data_commitment(chunk_size, segments_per_chunk, data_root, data_size):
    message = (
        data_root
        + data_size.to_bytes(8, "big")
        + chunk_size.to_bytes(8, "big")
        + segments_per_chunk.to_bytes(2, "big")
    )
    if len(message) != 50:
        raise SystemExit(f"data commitment message is {len(message)} bytes, not 50")
    return tagged_hash(NAME_DATA_COMMITMENT, message)


def signing_message(chain_id, tx_id, commitment, chunk_start, chunk_end, ingress_root, anchor):
    message = (
        chain_id.to_bytes(8, "big")
        + tx_id
        + commitment
        + chunk_start.to_bytes(4, "big")
        + chunk_end.to_bytes(4, "big")
        + ingress_root
        + anchor
    )
    if len(message) != MESSAGE_LEN:
        raise SystemExit(f"signing message is {len(message)} bytes, not {MESSAGE_LEN}")
    return message


def fill(first):
    # Not the same when reversed, so a byte-order error changes the digest.
    return bytes((first + index) % 256 for index in range(32))


def case(name, chunk_size, segments_per_chunk, chain_id, tx_byte, root_byte, data_size,
         chunk_start, chunk_end, ingress_byte, anchor_byte):
    tx_id = fill(tx_byte)
    data_root = fill(root_byte)
    ingress_root = fill(ingress_byte)
    anchor = fill(anchor_byte)
    commitment = data_commitment(chunk_size, segments_per_chunk, data_root, data_size)
    message = signing_message(
        chain_id, tx_id, commitment, chunk_start, chunk_end, ingress_root, anchor
    )
    digest = tagged_hash(NAME_SIGNATURE, message)
    return {
        "name": name,
        "chunk_size": chunk_size,
        "segments_per_chunk": segments_per_chunk,
        "chain_id": chain_id,
        "tx_id_hex": tx_id.hex(),
        "data_root_hex": data_root.hex(),
        "data_size": data_size,
        "chunk_start": chunk_start,
        "chunk_end": chunk_end,
        "ingress_root_hex": ingress_root.hex(),
        "anchor_hex": anchor.hex(),
        "commitment_hex": commitment.hex(),
        "digest_hex": digest.hex(),
        "message_len": len(message),
    }


def main():
    cases = [
        case(
            "testing-one-chunk",
            32,
            4,
            7,
            0x11,
            0x22,
            32,
            0,
            1,
            0x33,
            0x44,
        ),
        case(
            "mainnet-partial",
            262144,
            64,
            1270,
            0xAB,
            0xCD,
            0x10300 * 262144 + 7,
            0x10203,
            0x10207,
            0xEF,
            0x10,
        ),
        # Chain id uses both 32-bit halves. The range sets bit 31.
        # The size does not fit in 32 bits. The end is inside the chunk count.
        case(
            "wide-chain-and-range",
            262144,
            64,
            0x0102030405060708,
            0x55,
            0x66,
            0x80000001 * 262144,
            0x80000000,
            0x80000001,
            0x77,
            0x88,
        ),
    ]
    out = Path(__file__).resolve().parents[2] / "vectors" / "ingress-proof-signature.json"
    out.write_text(json.dumps(cases, indent=2) + "\n", encoding="ascii")
    empty = tagged_hash(NAME_SIGNATURE, b"").hex()
    print(f"wrote {out}")
    print(f"empty-message digest {empty}")


if __name__ == "__main__":
    main()
