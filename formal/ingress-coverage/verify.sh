#!/usr/bin/env bash
# Run the partial ingress-proof coverage and reward Kani proofs.
# See README.md. Does not install Kani. Requires `gcc` on PATH for goto-cc.
set -euo pipefail

root=$(CDPATH='' cd -- "$(dirname -- "$0")" && pwd)

missing() {
  printf 'missing %s\n' "$1" >&2
  exit 1
}

command -v cargo >/dev/null 2>&1 || missing cargo
command -v cargo-kani >/dev/null 2>&1 || missing 'cargo-kani (cargo install --locked kani-verifier && cargo kani setup)'
command -v gcc >/dev/null 2>&1 || missing 'gcc (required by CBMC goto-cc)'
command -v bitwuzla >/dev/null 2>&1 || missing "bitwuzla (required by touched_slot_ranges_mainnet)"

cd "$root"
# Limit CBMC pointer encoding cost. The reward comparison reads eight bytes,
# independently of the three-element input loops. Keep unwinding checks on.
cargo kani -j 2 --output-format terse -Z unstable-options --cbmc-args --object-bits 11 --unwindset memcmp.0:10
