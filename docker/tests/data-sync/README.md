# Data Sync Test

Remote data synchronization test for validating partition data sync across a multi-node Irys cluster.

The image is compiled from **this checkout** (working tree, including uncommitted files).

## Prerequisites

- Docker and Docker Compose installed and running
- Host network access so the builder image can fetch crates on the first build

## Building the Image

```bash
./build_image.sh
```

This compiles `irys` in a Debian bookworm builder container (glibc-matched to the runtime image), then packages `localhost/irys-test:latest`. Cargo caches live in `~/.cache/irys-docker-cargo` and are reused.

With telemetry support (required for the observability stack):

```bash
ENABLE_TELEMETRY=true ./build_image.sh
```

Override the tag:

```bash
IMAGE_NAME=my-image:tag ./build_image.sh
```

Full in-image rebuild with no cache mounts:

```bash
FULL_DOCKER_BUILD=1 ./build_image.sh
```

## Running the Cluster

### Start the cluster

```bash
./start_cluster.sh
```

This builds the image from this checkout unless `SKIP_BUILD=1`, starts all 3 Irys nodes, waits for genesis, then waits for peers (they join at heights 40 and 50).

Nodes:

- <http://localhost:19080> (Node 1 - Genesis)
- <http://localhost:19081> (Node 2 - Peer)
- <http://localhost:19082> (Node 3 - Peer)

### View logs

```bash
docker compose logs -f
```

### Stop the cluster

```bash
docker compose down -v
```

## Running the Sync Test

### Automated (Recommended)

```bash
./run_test.sh
```

Builds this checkout, starts the cluster, runs `sync_partition_data_remote_test` from `irys-chain-tests`, and tears the cluster down on exit.

Skip a rebuild if the image is already this checkout:

```bash
SKIP_BUILD=1 ./run_test.sh
```

### Manual

```bash
docker compose down && docker compose up -d --force-recreate --remove-orphans && \
NODE_URLS="http://localhost:19080,http://localhost:19081,http://localhost:19082" \
cargo test --package irys-chain-tests --lib sync_partition_data_remote_test -- --nocapture --ignored
```

## Configuration

### Irys Nodes

- 3 Irys nodes on ports 19080, 19081, 19082
- Environment variables (can be overridden):
  - `IMAGE_NAME`: Docker image to use (default: `localhost/irys-test:latest`)
  - `SKIP_BUILD`: `1` to reuse an existing image
  - `MIN_HEIGHT`: Height when peer nodes start in the Docker compose (default: 40 for node 2, 50 for node 3)
  - `PEER_START_HEIGHT`: Height when rust test begins peer interaction (default: 60)

### Observability Stack

This test environment can send telemetry to the shared observability stack from `docker/observation/`. See [Observation README](../../observation/README.md) for full details. Sidecars start with the cluster; they are optional for the sync test itself.

| Service | Port | Description |
|---------|------|-------------|
| Grafana | 3000 | Visualization dashboards (credentials: admin/admin) |
| Prometheus | 9090 | Metrics storage and querying |
| Tempo | 3200 | Distributed tracing backend |
| Elasticsearch | 9200 | Log storage with full-text search |
| OTEL Collector | 4317 (gRPC), 4318 (HTTP) | OpenTelemetry receiver |

**Accessing Grafana:**

```text
http://localhost:3000
Username: admin
Password: admin
```

**Telemetry Flow:**

```text
Irys Nodes → OTEL Collector → Tempo (traces)
                            → Prometheus (metrics)
                            → Elasticsearch (logs)
```

Irys nodes export to the OTEL Collector when the image is built with `ENABLE_TELEMETRY=true`.
