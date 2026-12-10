#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$SCRIPT_DIR/../../.."
cd "$SCRIPT_DIR"

IMAGE_NAME="${IMAGE_NAME:-localhost/irys-test:latest}"
export IMAGE_NAME

cleanup() {
    echo ""
    echo "Shutting down containers..."
    docker compose down -v 2>/dev/null || true
}

trap cleanup EXIT

echo "========================================"
echo "Irys Remote Partition Sync Test"
echo "========================================"
echo "Using image: $IMAGE_NAME"
echo ""

if [ "${SKIP_BUILD:-0}" != "1" ]; then
    "$SCRIPT_DIR/build_image.sh"
elif ! docker image inspect "$IMAGE_NAME" >/dev/null 2>&1; then
    echo "Image '$IMAGE_NAME' not found."
    echo "Run ./build_image.sh, or omit SKIP_BUILD=1."
    exit 1
fi

wait_for_http() {
    local url=$1
    local label=$2
    local max_attempts=${3:-30}
    local sleep_sec=${4:-5}
    local attempt=0

    echo -n "  Checking $label... "
    while [ "$attempt" -lt "$max_attempts" ]; do
        if curl -s --fail --max-time 5 "$url" >/dev/null 2>&1; then
            echo "ready"
            return 0
        fi
        attempt=$((attempt + 1))
        sleep "$sleep_sec"
    done
    echo "failed"
    echo "ERROR: $label not responding after $((max_attempts * sleep_sec)) seconds"
    return 1
}

echo "Resetting cluster volumes..."
docker compose down -v >/dev/null 2>&1 || true
echo "Starting containers..."
docker compose up -d

echo "Waiting for genesis node..."
wait_for_http "http://localhost:19080/v1/info" "localhost:19080"
echo "Peers join at MIN_HEIGHT (40 / 50); the rust test waits for them."

echo ""
echo "Running sync_partition_data_remote_test..."
echo "========================================"

set +e
NODE_URLS="http://localhost:19080,http://localhost:19081,http://localhost:19082" \
    BLOCKS_FOR_EPOCH="${BLOCKS_FOR_EPOCH:-21}" \
    RUST_LOG="${RUST_LOG:-info,irys_chain_tests=info}" \
    cargo test --manifest-path "$REPO_ROOT/Cargo.toml" \
    --package irys-chain-tests --lib sync_partition_data_remote_test \
    -- --nocapture --ignored
test_result=$?
set -e

echo ""
echo "========================================"
if [ "$test_result" -eq 0 ]; then
    echo "Test passed"
else
    echo "Test failed"
fi

exit "$test_result"
