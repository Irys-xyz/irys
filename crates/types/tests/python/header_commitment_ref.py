#!/usr/bin/env python3
"""Independent rebuild of the version 2 block hash.

Written from the header-commitment design text alone. This file reads no
crate source. ``main`` writes ``vectors/header-commitment.json``. ``--check``
compares that file and writes nothing. Do not replace those expected hashes
with values computed by the Rust crate.
"""

import hashlib
import json
import sys
from pathlib import Path
from typing import Optional

VECTORS = Path(__file__).resolve().parents[2] / "vectors" / "header-commitment.json"


def tagged(name: str, message: bytes) -> bytes:
    tag_hash = hashlib.sha256(name.encode("utf-8")).digest()
    return hashlib.sha256(tag_hash + tag_hash + message).digest()


def be(value: int, width: int) -> bytes:
    return value.to_bytes(width, "big")


def opt(value: Optional[bytes], width: int) -> bytes:
    if value is None:
        return bytes([0]) + bytes(width)
    if len(value) != width:
        raise ValueError(f"optional width {width}, got {len(value)}")
    return bytes([1]) + value


def bytes_hash(payload: bytes) -> bytes:
    return tagged("irys/l1/header/v2/bytes", payload)


def hash_list(domain: str, items: list[bytes]) -> bytes:
    return tagged(domain, b"".join(items))


def hex32(raw: bytes) -> str:
    if len(raw) != 32:
        raise ValueError(len(raw))
    return raw.hex()


def encode_proof(proof: dict) -> bytes:
    if proof["version"] != 2:
        raise ValueError(f"unsupported proof version {proof['version']}")
    version = bytes([proof["version"]])
    signature = bytes.fromhex(proof["signature_hex"])
    chunk_start = be(proof["chunk_start"], 4)
    chunk_end = be(proof["chunk_end"], 4)
    ingress_root = bytes.fromhex(proof["ingress_root_hex"])
    anchor = bytes.fromhex(proof["anchor_hex"])
    # A short root and a long anchor can still sum to 138 bytes.
    fields = (
        ("version", version, 1),
        ("signature", signature, 65),
        ("chunk start", chunk_start, 4),
        ("chunk end", chunk_end, 4),
        ("ingress root", ingress_root, 32),
        ("anchor", anchor, 32),
    )
    for name, raw, width in fields:
        if len(raw) != width:
            raise ValueError(f"{name} is {width} bytes")
    recovery = signature[64]
    if recovery not in (27, 28):
        raise ValueError(f"recovery byte must be 27 or 28, got {recovery}")
    encoded = b"".join(raw for _name, raw, _width in fields)
    if len(encoded) != 138:
        raise ValueError(f"proof width {len(encoded)}")
    return encoded


def proofs_hash(groups: Optional[list]) -> Optional[bytes]:
    if groups is None:
        return None
    group_hashes = []
    for group in groups:
        encoded = b"".join(encode_proof(proof) for proof in group)
        group_hashes.append(tagged("irys/l1/header/v2/ingress-proof-group", encoded))
    return hash_list("irys/l1/header/v2/ingress-proofs", group_hashes)


def data_ledger_detail(ledger: dict) -> bytes:
    tx_ids = b"".join(bytes.fromhex(item) for item in ledger["tx_ids_hex"])
    expires = None if ledger["expires"] is None else be(ledger["expires"], 8)
    required = (
        None
        if ledger["required_proof_count"] is None
        else be(ledger["required_proof_count"], 1)
    )
    proofs = proofs_hash(ledger["proofs"])
    message = b"".join(
        [
            opt(expires, 8),
            opt(required, 1),
            bytes_hash(tx_ids),
            opt(proofs, 32),
        ]
    )
    return tagged("irys/l1/header/v2/data-ledger-detail", message)


def data_ledger_hash(ledger: dict) -> bytes:
    detail = data_ledger_detail(ledger)
    message = b"".join(
        [
            be(ledger["ledger_id"], 4),
            bytes.fromhex(ledger["tx_root_hex"]),
            be(ledger["total_chunks"], 8),
            detail,
        ]
    )
    if len(message) != 76:
        raise ValueError(f"data ledger message {len(message)}")
    return tagged("irys/l1/header/v2/data-ledger", message)


def system_ledger_hash(ledger: dict) -> bytes:
    tx_ids = b"".join(bytes.fromhex(item) for item in ledger["tx_ids_hex"])
    message = be(ledger["ledger_id"], 4) + bytes_hash(tx_ids)
    return tagged("irys/l1/header/v2/system-ledger", message)


def path_hash(path_hex: Optional[str]) -> Optional[bytes]:
    if path_hex is None:
        return None
    return bytes_hash(bytes.fromhex(path_hex))


def commitment(case: dict) -> dict:
    header = case["header"]
    poa = header["poa"]
    vdf = header["vdf"]
    chain = b"".join(
        [
            be(case["chain_id"], 8),
            be(header["height"], 8),
            bytes.fromhex(header["previous_block_hash_hex"]),
            be(header["timestamp_ms"], 16),
            bytes.fromhex(header["cumulative_diff_hex"]),
            bytes.fromhex(header["evm_block_hash_hex"]),
            bytes.fromhex(header["miner_address_hex"]),
        ]
    )
    if len(chain) != 148:
        raise ValueError(f"chain message {len(chain)}")
    state = b"".join(
        [
            bytes.fromhex(header["diff_hex"]),
            bytes.fromhex(header["previous_cumulative_diff_hex"]),
            be(header["last_diff_timestamp_ms"], 16),
            bytes.fromhex(header["last_epoch_hash_hex"]),
            bytes.fromhex(header["reward_address_hex"]),
            bytes.fromhex(header["reward_amount_hex"]),
            bytes.fromhex(header["oracle_irys_price_hex"]),
            bytes.fromhex(header["ema_irys_price_hex"]),
            bytes.fromhex(header["treasury_hex"]),
        ]
    )
    if len(state) != 260:
        raise ValueError(f"state message {len(state)}")
    checkpoints = b"".join(bytes.fromhex(item) for item in vdf["last_step_checkpoints_hex"])
    steps = b"".join(bytes.fromhex(item) for item in vdf["steps_hex"])
    ledger_id = None if poa["ledger_id"] is None else be(poa["ledger_id"], 4)
    vdf_difficulty = None if vdf["vdf_difficulty"] is None else be(vdf["vdf_difficulty"], 8)
    next_difficulty = (
        None if vdf["next_vdf_difficulty"] is None else be(vdf["next_vdf_difficulty"], 8)
    )
    mining = b"".join(
        [
            bytes.fromhex(header["solution_hash_hex"]),
            bytes.fromhex(header["previous_solution_hash_hex"]),
            bytes.fromhex(header["chunk_hash_hex"]),
            be(poa["partition_chunk_offset"], 4),
            bytes.fromhex(poa["partition_hash_hex"]),
            opt(ledger_id, 4),
            opt(path_hash(poa["tx_path_hex"]), 32),
            opt(path_hash(poa["data_path_hex"]), 32),
            bytes.fromhex(vdf["output_hex"]),
            be(vdf["global_step_number"], 8),
            bytes.fromhex(vdf["seed_hex"]),
            bytes.fromhex(vdf["next_seed_hex"]),
            bytes.fromhex(vdf["prev_output_hex"]),
            bytes_hash(checkpoints),
            bytes_hash(steps),
            opt(vdf_difficulty, 8),
            opt(next_difficulty, 8),
        ]
    )
    if len(mining) != 421:
        raise ValueError(f"mining message {len(mining)}")
    chain_hash = tagged("irys/l1/header/v2/chain", chain)
    state_hash = tagged("irys/l1/header/v2/state", state)
    mining_hash = tagged("irys/l1/header/v2/mining", mining)
    detail = tagged("irys/l1/header/v2/detail", state_hash + mining_hash)
    system_hashes = [system_ledger_hash(ledger) for ledger in header["system_ledgers"]]
    system = hash_list("irys/l1/header/v2/system-ledgers", system_hashes)
    data_hashes = [data_ledger_hash(ledger) for ledger in header["data_ledgers"]]
    data = hash_list("irys/l1/header/v2/data-ledgers", data_hashes)
    block_hash = tagged("irys/l1/header/v2", chain_hash + detail + system + data)
    signature_digest = tagged("irys/l1/header/v2/signature", block_hash)
    return {
        "chain": hex32(chain_hash),
        "state": hex32(state_hash),
        "mining": hex32(mining_hash),
        "detail": hex32(detail),
        "system_ledgers": hex32(system),
        "data_ledger_hashes": [hex32(item) for item in data_hashes],
        "data_ledgers": hex32(data),
        "block_hash": hex32(block_hash),
        "signature_digest": hex32(signature_digest),
    }


def h(byte: int) -> str:
    return (bytes([byte]) * 32).hex()


def limb(tag: int, width: int = 32) -> str:
    """Distinct bytes in one integer. A reversed copy is a different value."""
    if not 0 <= tag < 251:
        raise ValueError(tag)
    return bytes((tag + index * 17) % 251 for index in range(width)).hex()


def address(byte: int) -> str:
    return (bytes([byte]) * 20).hex()


def u256(byte: int) -> str:
    return (bytes([byte]) * 32).hex()


def empty_ledger(ledger_id: int) -> dict:
    return {
        "ledger_id": ledger_id,
        "tx_root_hex": h(0),
        "total_chunks": 0,
        "expires": None,
        "required_proof_count": None,
        "tx_ids_hex": [],
        "proofs": None,
    }


def empty_header() -> dict:
    return {
        "height": 0,
        "diff_hex": u256(0),
        "cumulative_diff_hex": u256(0),
        "previous_cumulative_diff_hex": u256(0),
        "last_diff_timestamp_ms": 0,
        "timestamp_ms": 0,
        "solution_hash_hex": h(0),
        "previous_solution_hash_hex": h(0),
        "last_epoch_hash_hex": h(0),
        "chunk_hash_hex": h(0),
        "previous_block_hash_hex": h(0),
        "evm_block_hash_hex": h(0),
        "miner_address_hex": address(0),
        "reward_address_hex": address(0),
        "reward_amount_hex": u256(0),
        "oracle_irys_price_hex": u256(0),
        "ema_irys_price_hex": u256(0),
        "treasury_hex": u256(0),
        "poa": {
            "partition_chunk_offset": 0,
            "partition_hash_hex": h(0),
            "ledger_id": None,
            "tx_path_hex": None,
            "data_path_hex": None,
        },
        "vdf": {
            "output_hex": h(0),
            "global_step_number": 0,
            "seed_hex": h(0),
            "next_seed_hex": h(0),
            "prev_output_hex": h(0),
            "last_step_checkpoints_hex": [],
            "steps_hex": [],
            "vdf_difficulty": None,
            "next_vdf_difficulty": None,
        },
        "system_ledgers": [],
        "data_ledgers": [],
    }


def some_zero_header() -> dict:
    header = empty_header()
    header["poa"]["ledger_id"] = 0
    header["poa"]["tx_path_hex"] = ""
    header["poa"]["data_path_hex"] = ""
    header["vdf"]["vdf_difficulty"] = 0
    header["vdf"]["next_vdf_difficulty"] = 0
    ledger = empty_ledger(0)
    ledger["expires"] = 0
    ledger["required_proof_count"] = 0
    ledger["proofs"] = [[]]
    header["data_ledgers"] = [ledger]
    header["system_ledgers"] = [{"ledger_id": 0, "tx_ids_hex": []}]
    return header


def populated_header() -> dict:
    proof = {
        "version": 2,
        "signature_hex": ("01" * 32) + ("02" * 32) + "1b",
        "chunk_start": 3,
        "chunk_end": 9,
        "ingress_root_hex": h(4),
        "anchor_hex": h(5),
    }
    publish = empty_ledger(0)
    publish["tx_root_hex"] = h(6)
    publish["total_chunks"] = 11
    publish["required_proof_count"] = 1
    publish["tx_ids_hex"] = [h(7)]
    publish["proofs"] = [[proof]]
    submit = empty_ledger(1)
    submit["tx_root_hex"] = h(8)
    submit["total_chunks"] = 2
    submit["expires"] = 5
    submit["tx_ids_hex"] = [h(9), h(10)]
    header = empty_header()
    header.update(
        {
            "height": 42,
            "diff_hex": u256(1),
            "cumulative_diff_hex": u256(2),
            "previous_cumulative_diff_hex": u256(3),
            "last_diff_timestamp_ms": 1_700_000_000_000,
            "timestamp_ms": 1_700_000_000_123,
            "solution_hash_hex": h(11),
            "previous_solution_hash_hex": h(12),
            "last_epoch_hash_hex": h(13),
            "chunk_hash_hex": h(14),
            "previous_block_hash_hex": h(15),
            "evm_block_hash_hex": h(16),
            "miner_address_hex": address(17),
            "reward_address_hex": address(18),
            "reward_amount_hex": u256(19),
            "oracle_irys_price_hex": u256(20),
            "ema_irys_price_hex": u256(21),
            "treasury_hex": u256(22),
        }
    )
    header["poa"] = {
        "partition_chunk_offset": 64,
        "partition_hash_hex": h(23),
        "ledger_id": 0,
        "tx_path_hex": "aabb",
        "data_path_hex": "cc",
    }
    header["vdf"] = {
        "output_hex": h(24),
        "global_step_number": 100,
        "seed_hex": h(25),
        "next_seed_hex": h(26),
        "prev_output_hex": h(27),
        "last_step_checkpoints_hex": [h(28), h(29)],
        "steps_hex": [h(30)],
        "vdf_difficulty": None,
        "next_vdf_difficulty": None,
    }
    header["system_ledgers"] = [{"ledger_id": 1, "tx_ids_hex": [h(31)]}]
    header["data_ledgers"] = [publish, submit]
    return header


def ingress_proof(
    recovery_byte: str, chunk_start: int, chunk_end: int, root: int, anchor: int
) -> dict:
    return {
        "version": 2,
        "signature_hex": ("01" * 32) + ("02" * 32) + recovery_byte,
        "chunk_start": chunk_start,
        "chunk_end": chunk_end,
        "ingress_root_hex": h(root),
        "anchor_hex": h(anchor),
    }


def proof_groups_header() -> dict:
    """Recovery byte 28, two proofs in one group, and two groups."""
    header = populated_header()
    publish = header["data_ledgers"][0]
    publish["tx_ids_hex"] = [h(7), h(46)]
    publish["proofs"] = [
        [
            ingress_proof("1b", 1, 2, 40, 41),
            ingress_proof("1c", 2, 4, 42, 43),
        ],
        [ingress_proof("1c", 4, 8, 44, 45)],
    ]
    return header


def asymmetric_header() -> dict:
    """One distinct byte pattern per 256-bit field, including each proof scalar."""
    proof = {
        "version": 2,
        "signature_hex": limb(40) + limb(41) + "1b",
        "chunk_start": 0x01020304,
        "chunk_end": 0x05060708,
        "ingress_root_hex": limb(42),
        "anchor_hex": limb(43),
    }
    publish = empty_ledger(0)
    publish["tx_root_hex"] = limb(6)
    publish["total_chunks"] = 0x010203
    publish["required_proof_count"] = 1
    publish["tx_ids_hex"] = [limb(7)]
    publish["proofs"] = [[proof]]
    submit = empty_ledger(1)
    submit["tx_root_hex"] = limb(8)
    submit["total_chunks"] = 0x040506
    submit["expires"] = 0x070809
    submit["tx_ids_hex"] = [limb(9), limb(10)]
    header = empty_header()
    header.update(
        {
            "height": 0x010203,
            "diff_hex": limb(1),
            "cumulative_diff_hex": limb(2),
            "previous_cumulative_diff_hex": limb(3),
            "last_diff_timestamp_ms": 0x010203040506,
            "timestamp_ms": 0x0708090A0B0C,
            "solution_hash_hex": limb(11),
            "previous_solution_hash_hex": limb(12),
            "last_epoch_hash_hex": limb(13),
            "chunk_hash_hex": limb(14),
            "previous_block_hash_hex": limb(15),
            "evm_block_hash_hex": limb(16),
            "miner_address_hex": limb(17, 20),
            "reward_address_hex": limb(18, 20),
            "reward_amount_hex": limb(19),
            "oracle_irys_price_hex": limb(20),
            "ema_irys_price_hex": limb(21),
            "treasury_hex": limb(22),
        }
    )
    header["poa"] = {
        "partition_chunk_offset": 0x01020304,
        "partition_hash_hex": limb(23),
        "ledger_id": 0,
        "tx_path_hex": "0102",
        "data_path_hex": "030405",
    }
    header["vdf"] = {
        "output_hex": limb(24),
        "global_step_number": 0x0102030405,
        "seed_hex": limb(25),
        "next_seed_hex": limb(26),
        "prev_output_hex": limb(27),
        "last_step_checkpoints_hex": [limb(28), limb(29)],
        "steps_hex": [limb(30)],
        "vdf_difficulty": None,
        "next_vdf_difficulty": None,
    }
    header["system_ledgers"] = [{"ledger_id": 1, "tx_ids_hex": [limb(31)]}]
    header["data_ledgers"] = [publish, submit]
    return header


def assert_reversed_limb_changes_the_hash(case: dict) -> None:
    original = commitment(case)["block_hash"]

    def changed(edit) -> None:
        mutated = json.loads(json.dumps(case))
        edit(mutated)
        if commitment(mutated)["block_hash"] == original:
            raise SystemExit("a reversed limb did not change the block hash")

    def flip_diff(mutated: dict) -> None:
        raw = bytes.fromhex(mutated["header"]["diff_hex"])
        if raw == raw[::-1]:
            raise SystemExit("asymmetric diff is reversible")
        mutated["header"]["diff_hex"] = raw[::-1].hex()

    def flip_scalar(mutated: dict) -> None:
        proof = mutated["header"]["data_ledgers"][0]["proofs"][0][0]
        signature = bytes.fromhex(proof["signature_hex"])
        if signature[:32] == signature[:32][::-1]:
            raise SystemExit("asymmetric proof scalar is reversible")
        proof["signature_hex"] = (signature[:32][::-1] + signature[32:]).hex()

    changed(flip_diff)
    changed(flip_scalar)


def reject_other_recovery_bytes() -> None:
    """The reference hashes the recovery byte as written. Only 27 and 28 are canonical."""
    for recovery in ("00", "01", "23"):
        try:
            encode_proof(ingress_proof(recovery, 1, 2, 40, 41))
        except ValueError as error:
            if "27 or 28" not in str(error):
                raise
        else:
            raise SystemExit(f"recovery byte {recovery} was accepted")


def reject_unsupported_proof_versions() -> None:
    proof = ingress_proof("1b", 1, 2, 40, 41)
    proof["version"] = 1
    try:
        encode_proof(proof)
    except ValueError as error:
        if "unsupported proof version" not in str(error):
            raise
    else:
        raise SystemExit("proof version 1 was accepted")


def case_inputs() -> list[dict]:
    return [
        {"name": "empty", "chain_id": 1, "header": empty_header()},
        {"name": "chain_id", "chain_id": 2, "header": empty_header()},
        {"name": "some_zero_and_empty", "chain_id": 1, "header": some_zero_header()},
        {"name": "populated", "chain_id": 7, "header": populated_header()},
        {"name": "proof_groups", "chain_id": 7, "header": proof_groups_header()},
        {"name": "asymmetric", "chain_id": 7, "header": asymmetric_header()},
    ]


def built_cases() -> list[dict]:
    reject_other_recovery_bytes()
    reject_unsupported_proof_versions()
    cases = case_inputs()
    for case in cases:
        case["expected"] = commitment(case)
    asymmetric = next(case for case in cases if case["name"] == "asymmetric")
    assert_reversed_limb_changes_the_hash(
        {"chain_id": asymmetric["chain_id"], "header": asymmetric["header"]}
    )
    empty_hash = cases[0]["expected"]["block_hash"]
    if empty_hash == cases[1]["expected"]["block_hash"]:
        raise SystemExit("chain id did not change the block hash")
    if empty_hash == cases[2]["expected"]["block_hash"]:
        raise SystemExit("Some(0) and Some(empty) did not change the block hash")
    if cases[3]["expected"]["block_hash"] == cases[4]["expected"]["block_hash"]:
        raise SystemExit("proof groups did not change the block hash")
    if cases[4]["expected"]["block_hash"] == cases[5]["expected"]["block_hash"]:
        raise SystemExit("asymmetric fields did not change the block hash")
    return cases


def check_vectors(path: Path) -> None:
    """Compare the generator to the checked-in file. This mode writes nothing."""
    stored = json.loads(path.read_text(encoding="utf-8"))
    built = built_cases()
    if stored == built:
        print(f"ok {path}")
        return
    stored_names = [case.get("name") for case in stored]
    built_names = [case["name"] for case in built]
    print(f"vector mismatch: stored {stored_names}, built {built_names}", file=sys.stderr)
    by_name = {case.get("name"): case for case in stored}
    for case in built:
        previous = by_name.get(case["name"])
        if previous != case:
            print(f"differs: {case['name']}", file=sys.stderr)
    raise SystemExit(1)


def main() -> None:
    cases = built_cases()
    VECTORS.parent.mkdir(parents=True, exist_ok=True)
    VECTORS.write_text(json.dumps(cases, indent=2) + "\n", encoding="utf-8")
    print(VECTORS)


if __name__ == "__main__":
    if sys.argv[1:] == ["--check"]:
        check_vectors(VECTORS)
    elif sys.argv[1:] == []:
        main()
    else:
        raise SystemExit("usage: header_commitment_ref.py [--check]")
