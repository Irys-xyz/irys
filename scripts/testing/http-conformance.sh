#!/usr/bin/env bash
# Start one testing node on loopback and run Schemathesis against the committed OpenAPI snapshot.
# Positive checks are GET only. Malformed-input checks use negative_data_rejection.
# The run fails if the node process exits. Requests go to 127.0.0.1 only.
set -euo pipefail

root=$(cd "$(dirname "$0")/../.." && pwd)
cd "$root"

config="$root/scripts/testing/schemathesis.toml"
node_config="$root/scripts/testing/fuzz-node.toml"
schema="$root/crates/api-server/openapi/openapi.json"
version="${SCHEMATHESIS_VERSION:-4.29.3}"
venv="${SCHEMATHESIS_VENV:-}"
log="$root/.tmp/http-conformance/node.log"
data="$root/.tmp/http-conformance/data"
pid=""

cleanup() {
  if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
    kill -TERM -- "-$pid" 2>/dev/null || kill -TERM "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
}
trap cleanup EXIT

if [[ -z "$venv" ]]; then
  venv=$(mktemp -d)/venv
fi
if [[ ! -x "$venv/bin/schemathesis" ]]; then
  if command -v uv >/dev/null 2>&1; then
    uv venv "$venv"
    uv pip install --python "$venv/bin/python" "schemathesis==${version}"
  else
    python3 -m venv "$venv"
    "$venv/bin/pip" install "schemathesis==${version}"
  fi
fi

if [[ -n "${IRYS_BIN:-}" ]]; then
  bin="$IRYS_BIN"
else
  XTASK_NO_PRUNE=1 cargo build -p irys-node --bin irys
  bin="$root/target/debug/irys"
fi

# Each run starts from genesis, so a seed gives the same requests and answers.
rm -rf "$data"
mkdir -p "$data" "$(dirname "$log")" "$root/.tmp/http-conformance/report"
: >"$log"

CONFIG="$node_config" IRYS_LOG_FORMAT=json RUST_LOG="${RUST_LOG:-info}" \
  setsid "$bin" >"$log" 2>&1 &
pid=$!

port=""
for _ in $(seq 1 900); do
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "the node exited before the API server started" >&2
    cat "$log" >&2
    pid=""
    exit 1
  fi
  port=$(python3 - "$log" <<'PY'
import json, sys
path = sys.argv[1]
found = ""
with open(path, encoding="utf-8", errors="replace") as handle:
    for line in handle:
        if "Starting API server" not in line:
            continue
        try:
            event = json.loads(line)
        except json.JSONDecodeError:
            continue
        fields = event.get("fields") or {}
        value = fields.get("custom.port", fields.get("port"))
        if value is not None:
            found = str(int(value))
print(found)
PY
)
  if [[ -n "$port" ]]; then
    break
  fi
  sleep 1
done

if [[ -z "$port" ]]; then
  echo "the node produced no API port within 900s" >&2
  cat "$log" >&2
  exit 1
fi

base="http://127.0.0.1:${port}"
echo "API server ${base}"

node_alive() {
  if ! kill -0 "$pid" 2>/dev/null; then
    echo "the node process exited" >&2
    cat "$log" >&2
    pid=""
    exit 1
  fi
}

run_schemathesis() {
  node_alive
  "$venv/bin/schemathesis" --config-file "$config" run "$schema" \
    --url "$base" \
    --seed 1 \
    --max-examples 20 \
    --phases examples,fuzzing \
    --generation-database none \
    --report-dir "$root/.tmp/http-conformance/report" \
    "$@" &
  local fuzz=$!
  while kill -0 "$fuzz" 2>/dev/null; do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "the node process exited during Schemathesis" >&2
      kill -TERM "$fuzz" 2>/dev/null || true
      wait "$fuzz" 2>/dev/null || true
      cat "$log" >&2
      pid=""
      exit 1
    fi
    sleep 1
  done
  wait "$fuzz"
  node_alive
}

# Read-only: schema-valid GET checks. No POST of a body the schema accepts.
run_schemathesis \
  --include-method GET \
  --checks not_a_server_error,status_code_conformance,content_type_conformance,response_schema_conformance,response_headers_conformance

# Malformed input, including POST bodies. Valid writes stay off.
# The execution client answers a wrong JSON-RPC call with its own 200 body.
run_schemathesis \
  --exclude-path /v1/execution-rpc \
  --checks negative_data_rejection

node_alive
echo "conformance checks passed"
