# Mempool transaction API

`GET /v1/mempool/status` returns aggregate counts and capacity information. `GET
/v1/mempool/txs` returns the unconfirmed transactions in this node's mempool.
Both routes are public and unauthenticated.

## Pending transactions

```http
GET /v1/mempool/txs
GET /v1/mempool/txs?limit=100
GET /v1/mempool/txs?limit=100&cursor=<nextCursor>
```

`limit` defaults to 100 and is clamped to 1–500. `cursor` is opaque: clients send
back the `nextCursor` value without reading its contents. A malformed cursor is
`400 CURSOR_INVALID`.

The response is one cursor page. Data transactions precede commitment transactions.
The view is live, so an item can appear or disappear between pages. A data
transaction that arrives after the commitments have started is in the next full read.
Each part is in ascending order of the id bytes.

```json
{
  "items": [
    {
      "kind": "DATA",
      "id": "<base58 transaction id>",
      "byteSize": "1234",
      "chunks": "1",
      "dataRoot": "<base58 data root>",
      "ledgerId": 1
    },
    {
      "kind": "COMMITMENT",
      "id": "<base58 transaction id>",
      "address": "<base58 address>"
    }
  ],
  "nextCursor": "<opaque value>"
}
```

`nextCursor` is omitted on the last page. An empty mempool returns `200` with
`{"items":[]}`.

## Status

`GET /v1/mempool/status` uses camelCase members. Counts are JSON integers. The
total byte size and the commitment fee are decimal strings. Its `config` object
uses the same camelCase and wide-integer rules.

```json
{
  "dataTxCount": 1,
  "commitmentTxCount": 0,
  "pendingChunksCount": 3,
  "pendingPledgesCount": 0,
  "recentValidTxCount": 1,
  "recentInvalidTxCount": 0,
  "dataTxTotalSize": "1234",
  "config": {
    "maxDataTxsPerBlock": 1000,
    "maxPublishTxsPerBlock": 110,
    "maxDataTxChunks": "20971520",
    "maxCommitmentTxsPerBlock": 1000,
    "txAnchorExpiryDepth": 50,
    "ingressProofAnchorExpiryDepth": 100,
    "commitmentAnchorExpiryDepth": 100,
    "commitmentFee": "0"
  },
  "dataTxCapacityPct": 0.1,
  "commitmentAddressCapacityPct": 0.0
}
```
