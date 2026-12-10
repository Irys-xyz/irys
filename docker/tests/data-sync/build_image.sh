#!/usr/bin/env bash
# Compile this checkout's `irys` binary (working tree, including uncommitted
# files) inside the bookworm builder image, then wrap it in the debug runtime.
#
# Host glibc is newer than debian:bookworm, so the binary cannot be copied from
# `target/` — it is built in Docker. Cargo caches live in
# `$HOME/.cache/irys-docker-cargo` and are reused across runs.
#
# Full in-image rebuild (no cache mounts): FULL_DOCKER_BUILD=1 ./build_image.sh
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$SCRIPT_DIR/../../.."

IMAGE_NAME="${IMAGE_NAME:-localhost/irys-test:latest}"
ENABLE_TELEMETRY="${ENABLE_TELEMETRY:-false}"
CARGO_CACHE_DIR="${CARGO_CACHE_DIR:-$HOME/.cache/irys-docker-cargo}"
# Nix docker CLI defaults to a buildx docker-container driver that fails here
# (missing catatonit). Classic builder talks to Podman directly.
export DOCKER_BUILDKIT=0
BUILD_OUTPUT="$REPO_ROOT/docker/build-output"
CARGO_JOBS="${CARGO_JOBS:-$(( $(nproc 2>/dev/null || echo 4) / 2 ))}"
if (( CARGO_JOBS < 1 )); then
    CARGO_JOBS=1
fi
local_mem_gb="$(free -g 2>/dev/null | awk '/Mem:/{print $2}' || echo 0)"
if [[ -z "$local_mem_gb" || "$local_mem_gb" -lt 1 ]]; then
    local_mem_gb=14
fi
BUILD_MEMORY="${BUILD_MEMORY:-$(( local_mem_gb * 3 / 4 ))}g"
unset local_mem_gb

echo "========================================"
echo "Building Irys Docker Image"
echo "========================================"
echo "Image: $IMAGE_NAME"
echo "Context: $REPO_ROOT"
echo "Telemetry: $ENABLE_TELEMETRY"
echo ""

cd "$REPO_ROOT"

GIT_SHA="$(git rev-parse --short=7 HEAD 2>/dev/null || echo unknown)"
GIT_HAS_TAG="$(git describe --exact-match --tags HEAD >/dev/null 2>&1 && echo true || echo false)"
GIT_DIRTY="$(git diff-index --quiet HEAD -- 2>/dev/null && echo false || echo true)"
GIT_COMMIT="$(git rev-parse HEAD 2>/dev/null || echo unknown)"

echo "Git SHA: $GIT_SHA (dirty=$GIT_DIRTY, tagged=$GIT_HAS_TAG)"

FEATURE_ARGS=""
if [ "$ENABLE_TELEMETRY" = "true" ] || [ "$ENABLE_TELEMETRY" = "1" ]; then
    FEATURE_ARGS="--features telemetry"
    echo "Building with telemetry support..."
else
    echo "Building without telemetry (set ENABLE_TELEMETRY=true to enable)"
fi

if [ "${FULL_DOCKER_BUILD:-0}" = "1" ]; then
    echo "FULL_DOCKER_BUILD=1: compiling inside Dockerfile.debug (no cargo cache mounts)"
    BUILD_ARGS=(
        --build-arg "GIT_SHA=$GIT_SHA"
        --build-arg "GIT_HAS_TAG=$GIT_HAS_TAG"
        --build-arg "GIT_DIRTY=$GIT_DIRTY"
        --build-arg "GIT_COMMIT=$GIT_COMMIT"
    )
    if [ -n "$FEATURE_ARGS" ]; then
        BUILD_ARGS+=(--build-arg CARGO_FEATURES=telemetry)
    fi
    docker build \
        "${BUILD_ARGS[@]}" \
        -t "$IMAGE_NAME" \
        -f docker/Dockerfile.debug \
        .
    echo ""
    echo "========================================"
    echo "Image built: $IMAGE_NAME"
    echo "========================================"
    exit 0
fi

mkdir -p "$BUILD_OUTPUT" \
    "$CARGO_CACHE_DIR/registry" \
    "$CARGO_CACHE_DIR/git" \
    "$CARGO_CACHE_DIR/target"

echo "Building irys-builder image..."
docker build -f "$REPO_ROOT/docker/Dockerfile.builder" -t irys-builder:latest "$REPO_ROOT/docker"

echo "Compiling Linux binary in Docker (-j$CARGO_JOBS, mem=$BUILD_MEMORY)..."
docker run --rm \
    --memory="$BUILD_MEMORY" --memory-swap=-1 \
    -e GIT_SHA="$GIT_SHA" \
    -e GIT_HAS_TAG="$GIT_HAS_TAG" \
    -e GIT_DIRTY="$GIT_DIRTY" \
    -e FEATURE_ARGS="$FEATURE_ARGS" \
    -e CARGO_JOBS="$CARGO_JOBS" \
    -v "$REPO_ROOT:/workspace:ro" \
    -v "$CARGO_CACHE_DIR/registry:/usr/local/cargo/registry" \
    -v "$CARGO_CACHE_DIR/git:/usr/local/cargo/git" \
    -v "$CARGO_CACHE_DIR/target:/workspace-target" \
    -v "$BUILD_OUTPUT:/build-output" \
    -w /workspace \
    irys-builder:latest \
    bash -c 'set -euo pipefail
        CARGO_TARGET_DIR=/workspace-target cargo build --release --bin irys -p irys-node --locked -j"$CARGO_JOBS" ${FEATURE_ARGS:-}
        cp /workspace-target/release/irys /build-output/irys
    '

echo "Packaging runtime image..."
docker build -f "$REPO_ROOT/docker/Dockerfile.local" -t "$IMAGE_NAME" "$REPO_ROOT"

echo ""
echo "========================================"
echo "Image built: $IMAGE_NAME"
echo "========================================"
