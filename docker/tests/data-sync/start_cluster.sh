#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

IMAGE_NAME="${IMAGE_NAME:-localhost/irys-test:latest}"
export IMAGE_NAME

echo "========================================"
echo "Irys Test Cluster"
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

echo "Checking if containers are running..."
containers_running=true
for container in test-irys-1 test-irys-2 test-irys-3; do
    if ! docker ps --format '{{.Names}}' | grep -q "^${container}$"; then
        containers_running=false
        break
    fi
done

if [ "$containers_running" = false ]; then
    echo "Starting containers..."
    docker compose up -d

    echo "Waiting for genesis node..."
    wait_for_http "http://localhost:19080/v1/info" "localhost:19080"

    echo "Waiting for peer nodes (they start at MIN_HEIGHT 40 / 50)..."
    wait_for_http "http://localhost:19081/v1/info" "localhost:19081" 180 5
    wait_for_http "http://localhost:19082/v1/info" "localhost:19082" 180 5
else
    echo "Containers already running."
fi

echo ""
echo "========================================"
echo "Cluster is running"
echo ""
echo "Nodes:"
echo "  - http://localhost:19080"
echo "  - http://localhost:19081"
echo "  - http://localhost:19082"
echo ""
echo "To stop: docker compose down -v"
echo "========================================"
