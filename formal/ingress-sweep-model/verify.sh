#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname -- "$0")/../lean-spec"
lake build IngressSweep
