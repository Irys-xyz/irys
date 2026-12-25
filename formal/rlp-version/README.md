# Versioned RLP framing

Run `formal/rlp-version/verify.sh` with cargo-kani and gcc on PATH. The
suite calls the codec in `crates/rlp-version/src/lib.rs`, re-exported by
`crates/types/src/rlp.rs`. Both lockfiles select alloy-rlp 0.3.13 and
bytes 1.11.1.

- `arbitrary_framing` checks every byte slice of length 0–32. A successful
  decode consumes exactly the declared list, reconstructs the inner header
  and preserves every remaining payload byte and every byte of the suffix.
- `missing_or_truncated_version` rejects the empty list, an empty list
  followed by two arbitrary bytes and a version split across the list end.
- `round_trip_and_adjacent_value` checks all 256 versions with a canonical
  single-byte element and an adjacent empty list.

The encoder takes a trusted list and sufficient output capacity. Arbitrary
input checks target the decoder. Element decoding belongs to the caller.
The Rust regression covers short and long headers at payload lengths
around 55 and 255 bytes.
