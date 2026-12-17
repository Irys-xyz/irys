# HTTP API migration

This guide maps the previous public API to the current `/v1` API. New clients
should use only the new paths. A path marked **temporary** is served for one
compatibility release, includes `Deprecation: true`, and is not part of the
OpenAPI document.

## Blocks

| Old path | New path | Form changes | Old path served? |
|---|---|---|---|
| `GET /v1/block/{tag}` | `GET /v1/blocks/{block}` | `{block}` accepts a decimal height, base58 hash, `latest`, or `earliest`. | Temporary |
| `GET /v1/block/{tag}/full` | `GET /v1/blocks/{block}/full` | Same selector rules as the block route. | Temporary |
| `GET /v1/block-index?height=&limit=` | `GET /v1/blocks?fromHeight=&order=&limit=&cursor=` | Returns `items` and optional `nextCursor`; each item includes its height. A cursor is opaque. | Temporary |

## Transactions and chunks

| Old path | New path | Form changes | Old path served? |
|---|---|---|---|
| `POST /v1/tx` | `POST /v1/txs` | New and already-known transactions return `204`. | Temporary; keeps old `200` form |
| `POST /v1/commitment-tx` | `POST /v1/commitment-txs` | New and already-known transactions return `204`. | No |
| `GET /v1/tx/{id}` | `GET /v1/txs/{txId}` | Path member name changes only. | Temporary |
| `GET /v1/tx/{id}/status` | `GET /v1/txs/{txId}/status` | Wide integers are decimal strings and members are camelCase. | Temporary |
| `GET /v1/tx/{id}/promotion-status` | `GET /v1/txs/{txId}/promotion-status` | The new response is the promotion height as a decimal string. | Temporary; keeps old wrapper |
| `GET /v1/tx/{id}/local/data-start-offset` | `GET /v1/txs/{txId}/local/data-start-offset` | Chunk offsets are decimal strings. | Temporary |
| `GET /v1/tx/{id}/ingress-status` | `GET /v1/txs/{txId}/ingress-status` | Members are camelCase; chunk totals are decimal strings. | No |
| `POST /v1/chunk` | `POST /v1/chunks` | A checked or already stored chunk returns `204`. A valid chunk with no known header returns `202`. A rejected chunk returns `400` with a code. | Temporary; keeps `200` for every accepted chunk, parked included |
| `GET /v1/chunk/ledger/{ledger}/{offset}` | `GET /v1/chunks/ledger/{ledgerId}/{ledgerOffset}` | Numeric ledger id; offsets are decimal path values. | No |
| `GET /v1/chunk/data-commitment/{ledger}/{commitment}/{offset}` | `GET /v1/chunks/data-commitment/{ledgerId}/{dataCommitment}/{offset}` | Uses the data commitment, not the data root. | No |

## Balances and prices

| Old path | New path | Form changes | Old path served? |
|---|---|---|---|
| `GET /v1/balance/{address}` | `GET /v1/balances/{address}` | `block` accepts the common block selector. `0x` block selectors are not accepted. | No |
| `GET /v1/price/{ledger}/{size}` | `GET /v1/prices/{ledgerId}/{size}` | The ledger is its numeric id; byte sizes and amounts are decimal strings. | Temporary |
| `GET /v1/price/commitment/{action}` | `GET /v1/prices/commitment/{action}` | Amounts are decimal strings. | No |

## Ledgers, miners, and epochs

| Old path | New path | Form changes | Old path served? |
|---|---|---|---|
| `GET /v1/ledger/submit/{miner}/summary`, `GET /v1/ledger/publish/{miner}/summary` | `GET /v1/ledgers/{ledgerId}/miners/{minerAddress}/summary` | Numeric ledger id, camelCase members, and wide integers as strings. | No |
| `GET /v1/ledger/submit/{miner}/assignments`, `GET /v1/ledger/publish/{miner}/assignments` | `GET /v1/ledgers/{ledgerId}/miners/{minerAddress}/assignments` | Assignment enums use SCREAMING_SNAKE_CASE. | No |
| `GET /v1/ledger/{miner}/assignments` | `GET /v1/miners/{minerAddress}/assignments` | Assignment enums use SCREAMING_SNAKE_CASE. | No |
| `GET /v1/ledger/{ledger}/offset/{offset}/tx` | `GET /v1/ledgers/{ledgerId}/offsets/{offset}/tx` | The response uses `ledgerId`; the redundant `ledger` member is removed. | Temporary |
| `GET /v1/ledger/{ledger}/slot/{slot}/offset/{offset}/tx` | `GET /v1/ledgers/{ledgerId}/slots/{slotIndex}/offsets/{offset}/tx` | As above; `slotIndex` is a JSON integer. | No |
| `GET /v1/ledger/{ledger}/txs` | `GET /v1/ledgers/{ledgerId}/txs` | Returns `items`, the resolved range, and optional `nextCursor`. | No |
| `GET /v1/ledger/{ledger}/slot/{slot}/txs` | `GET /v1/ledgers/{ledgerId}/slots/{slotIndex}/txs` | Returns `items`, the resolved range, and optional `nextCursor`. | No |
| `/v1/epoch/...` | `/v1/epochs/...` | Members are camelCase; partition assignments are a cursor page. | No |

## Storage

| Old path | New path | Form changes | Old path served? |
|---|---|---|---|
| `GET /v1/storage/intervals/{ledger}/{slot}/{type}` | `GET /v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/intervals/{chunkType}` | `{chunkType}` is `DATA` or `ENTROPY`. The response is a cursor page; `scannedEnd` is the last offset it is complete through. | No |
| `GET /v1/storage/counts/{ledger}/{slot}` | `GET /v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/counts` | Counts use camelCase and wide totals are decimal strings. | No |
| `POST /v1/storage/persisted/{ledger}/{slot}` | `POST /v1/storage/ledgers/{ledgerId}/slots/{slotIndex}/persisted` | The request is `{"items":[...]}` instead of a bare array. | No |
| `GET /v1/storage/partition/{hash}/intervals/{type}` | `GET /v1/storage/partitions/{partitionHash}/intervals/{chunkType}` | `{chunkType}` is `DATA` or `ENTROPY`. The response is a cursor page; `scannedEnd` is the last offset it is complete through. | No |

## Same-path response changes

| Old path | New path | Form changes | Old path served? |
|---|---|---|---|
| `GET /v1/info` | same | Existing member names stay unchanged. `uptimeSecs` stays a decimal string and `peerCount` stays a JSON integer. New members may be present. | Yes |
| `GET /v1/tip` | same | Members are camelCase; heights are strings; `lastBlockAt` and `lastReorgAt` are RFC 3339 UTC timestamps and are omitted when no event occurred. | Yes, new form only |
| `GET /v1/genesis` | same | `genesis_block_hash` becomes `genesisBlockHash`; `height` is a decimal string. | Yes, new form only |
| `GET /v1/anchor` | same | Uses the corrected anchor response; no canonical tip is `503`. | Yes, new form only |
| `GET /v1/supply` | same | Members are camelCase; `calculationMethod` is `ACTUAL` or `ESTIMATED`. | Yes, new form only |
| `GET /v1/mining/info` | same | Times are RFC 3339 UTC with milliseconds, zero timestamps and absent VDF difficulties are omitted, and addresses are plain base58. | Yes, new form only |
| `GET /v1/mempool/status` | same | Members are camelCase; counts are integers; byte sizes and amounts are strings. | Yes, new form only |
| `GET /v1/mempool/txs` | same | The two lists become one `items` list tagged with `DATA` or `COMMITMENT`, plus optional `nextCursor`. | Yes, new form only |
| `GET /v1/block-tree/forks` | same | Members are camelCase; heights are strings; block times are RFC 3339 UTC with milliseconds and are omitted when stored as zero. | Yes, new form only |
| `GET /v1/network/peers` | same | `lastSeenAt` is RFC 3339 UTC; absent values are omitted; the response remains a complete set, not a cursor page. | Yes, new form only |
| `GET /v1/storage/capacity` | same | Members are camelCase; counts are integers; heights, chunk totals, and byte sizes are strings. | Yes, new form only |

`GET /v1/network/config`, `/`, and `/v1/` keep their previous success forms.

## Peers and operational probes

| Old path | New path | Form changes | Old path served? |
|---|---|---|---|
| `GET /v1/peer-list` | `GET /v1/network/peers` | A flat address array becomes `{self, peers}` with peer identity, version, status, addresses, and optional configuration hash. | Temporary |
| `GET /v1/ready` | `GET /health` and `GET /readyz` | `/health` is `{"status":"OK"}`. `/readyz` is `{"ready":bool,"reason":CODE?}` and uses `503` only for a local fault. | Temporary |

The probe paths have no version prefix. Probe failures use the probe response body,
not an RFC 9457 Problem.
