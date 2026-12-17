# OpenAPI document

`GET /openapi.json` returns the public HTTP API as OpenAPI 3.1 JSON. There is no documentation page.

The document lists every public route that has an operation id. Legacy routes, `/internal` routes, `HEAD`, `/`, `/v1/`, and `/openapi.json` are absent.

## How to read it

`info.version` is the node version. An error body is `application/problem+json`. For one status, `code` is a closed set: the operation names every code it can send. A `503` or `504` that names `Retry-After` requires that header. Every response names `traceparent`.

Heights, chunk offsets, chunk totals, byte sizes and amounts are decimal strings matching `^[0-9]+$`. Identifiers are base58 matching `^[1-9A-HJ-NP-Za-km-z]+$`. HTTP timestamps use `date-time`. Counts that stay below 2^31 are integers. A protocol object carries `x-irys-protocol-object`, including each inline object nested inside it.

A debug build turns a Problem code the operation does not name into `500` `INTERNAL`. The client detail stays the fixed server sentence. The log records the method, path, status and code.

## Regenerate the snapshot

The reviewed copy is `crates/api-server/openapi/openapi.json`. Object keys are sorted. Array order is kept.

```sh
UPDATE_SNAPSHOTS=1 cargo nextest run -p irys-api-server the_snapshot_matches_the_served_document
```

## Check it

```sh
XTASK_NO_PRUNE=1 cargo nextest run -p irys-api-server -p irys-api-routes
```

The tests check that the path and method set matches the public catalog, that each Problem example deserializes, and that the snapshot matches the served document.
