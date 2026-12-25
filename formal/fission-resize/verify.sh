#!/usr/bin/env bash
# Run the Fission arithmetic and anchor Kani proofs.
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

cd "$root"
cargo kani -j 2 --output-format terse
