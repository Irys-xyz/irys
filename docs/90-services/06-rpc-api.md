# Node-internal block-follower API (`/internal/*`)

The `/internal/*` HTTP surface serves the gateway block follower and its verification pipeline. It
exposes the node's durable block-event log two ways — a push stream and an equivalent paged poll — plus
canonical block reads and an unpacked chunk-range read. Both transports carry the **same** `StreamFrame`s
from the **same** seq-keyed log, so a follower may use either and reach identical state.

> **Security / runtime.** These routes carry no application-layer authentication. They are mounted only
> when the node sets `http.expose_internal_api` (off by default). That same flag starts the durable
> block-stream producer that appends `observed` / `finalized` / `reorged` frames; when the flag is off
> the producer is not started and no stream log is written. When enabled they ride the same HTTP
> listener as the public API. A deployment that enables them **must** restrict `/internal/*` at the
> network layer (firewall / reverse proxy / bind address) to the trusted gateway.
>
> **Flag toggle gap.** If the flag was on (log written), then off across restarts (no appends, no
> prune), then on again, `seq` stays contiguous but the event history has a hole for every block that
> migrated while the producer was disabled. Startup reconciliation only backfills missing `finalized`
> frames within `RECONCILE_SCAN_CAP` of the index tail; after a long disabled window it may abort and
> log a warning. Followers that resume from an old cursor will not receive a `truncated` signal for
> that semantic hole — they must re-bootstrap from canonical block reads. A stronger guarantee would
> require recording the disable period (e.g. a reset-marker frame).

## The event log and its cursor

The node appends `observed` / `finalized` / `reorged` events to a durable, append-only log keyed by a
monotonic `seq` (the 0-based append index). Within one log lifetime the **durable log** never rewinds
or repeats a `seq` — that is the follower's resume cursor (never height, which repeats across forks).

The **live SSE channel** is best-effort delivery of already-durable frames. In steady state the single
block-tree task enqueues in commit order so live order matches `seq`. At startup, reconciliation can
append frames that fan out before earlier writer frames still queued on the channel, so a connected
subscriber may briefly see `N+1` before `N`. Consumers should therefore track the highest *contiguous*
`seq` they have processed, not the highest `seq` they have seen, and ignore only frames at or below that
watermark. A frame that arrives above the watermark leaves a gap: buffer it until the missing frames
arrive, or re-sync from the first missing `seq` via poll/replay. Discarding on `seq <= highest seen`
instead loses `N` whenever `N+1` overtakes it. Poll pages always read the log in ascending `seq`.

The log is pruned: once it exceeds `RETENTION_EVENTS` (100,000) the oldest events are deleted (batched, so
the retained count is ~100k with up to `PRUNE_INTERVAL` overshoot). Two quantities therefore matter:

- **`logical_len`** — the highest `seq` ever appended, plus one. This is *not* the retained row count;
  after pruning they differ.
- **`lowest_retained_seq`** — the lowest `seq` still held (the prune floor). It advances over time.

## `GET /internal/blocks/stream?from_seq=`

A Server-Sent Events stream. Replays the durable suffix from `from_seq`, then tails live frames, each
framed as `data: {json}\n\n`. A lagging subscriber is dropped and reconnects with `from_seq` to replay
from the log. The connection does not close on its own; a reader stops at a chosen `seq`. A cursor past
the tip (`from_seq > logical_len`, only after a reset) replays from the retained floor — the same
beyond-tip clamp as the poll endpoint — so the follower sees below-`seq` frames and rewinds.

## `GET /internal/blocks/events?from_seq=&limit=`

The poll half: a bounded JSON page over the same log, for consumers that cannot hold a stream open. It
registers no live subscriber and reads in a single transaction.

**Query**

- `from_seq` — inclusive resume cursor; default `0`.
- `limit` — page size; default `256`, clamped to `MAX_PAGE` (1024). Over-size is clamped, not rejected.
  `limit=0` is a valid zero-frame probe.

**Response — `200 application/json`**

```jsonc
{
  "from_seq": 100,              // echoed
  "frames": [ /* StreamFrame, ascending seq, contiguous from the page's start */ ],
  "next_seq": 164,              // start + frames.len(); the next poll's from_seq
  "has_more": true,             // next_seq < logical_len
  "lowest_retained_seq": 0,     // prune floor (0 if unpruned)
  "truncated": false            // true iff from_seq < lowest_retained_seq
}
```

**Cursor regimes** (all `200`):

| `from_seq` vs the window | behaviour | `truncated` |
| --- | --- | --- |
| in-window / at-tip (`lowest_retained_seq..=logical_len`) | page from `from_seq`; `from_seq == logical_len` is a normal empty page (caught up) | `false` |
| below the floor (`< lowest_retained_seq`) | empty page; `next_seq` is the floor the follower resyncs forward to; the requested span was pruned | `true` |
| beyond the tip (`> logical_len`) | clamp to `lowest_retained_seq` (`0` on a fresh log) | `false` |

A `truncated` page is a resync signal: it carries no frames, and `next_seq` is the floor
(`lowest_retained_seq`). The follower discards any frames, force-resets its cursor forward to `next_seq`,
re-bootstraps current state (the reads below) up to the floor, and resumes streaming from there. The
endpoint never silently returns a page whose first `seq` exceeds `from_seq` without `truncated`.

**Equivalence.** For every in-window `seq`, the frame `/events` returns equals the frame the SSE stream
would push for that `seq`; concatenating poll pages from `from_seq=0` yields the identical sequence as the
SSE stream from `0`.

## Canonical reads

- `GET /internal/blocks/{height}` — the canonical block at `height` as a `BlockEvent`, or `404`.
- `GET /internal/blocks?from_height=&to_height=` — the canonical blocks in `[from, to]`, ascending. The
  span is bounded by `MAX_BLOCK_RANGE` (1000); a larger span is `400`.

These return current canonical state, not transition history; they back a follower's reconciliation after
a `truncated` poll.

## `GET /internal/chunks?ledger=&offset=from-to`

The stored chunks of one inclusive absolute-ledger-offset span, **unpacked** (packing entropy reversed,
tail chunk trimmed to the data). This backs the gateway's verification pipeline: the relay reads bodies
back in 8-chunk windows to verify them against the block's committed `data_root`, and the data service
acquires extents through the same route.

**Query**

- `ledger` — numeric `DataLedger` id (0 = Publish, 1 = Submit, 10 = OneYear, 20 = ThirtyDay).
- `offset` — the inclusive span, `from-to`, in absolute ledger chunk offsets (the space `tx_start_offset`
  in a `StreamFrame`'s `TxMeta` points into). The span is bounded by `MAX_CHUNK_SPAN` (64 chunks); a wider
  span is `400`.

**Response — `200 application/json`**

```jsonc
[
  {
    "ledger_id": 1,
    "offset": 42,            // absolute ledger chunk offset
    "tx_offset": 0,          // chunk index inside the transaction
    "data_root": "…",        // data tree root, the node's H256 JSON
    "data_size": "917504",   // decimal string, the transaction size in bytes
    "bytes": [7, 0, 255],    // unpacked chunk data, plain integer array (not Base64)
    "proof": [1, 2, 3]       // the chunk's dataPath: be32(c) ‖ R_c ‖ siblings
  }
]
```

`tx_offset`, `data_root`, and `data_size` are the placement the path opens. `verify_chunk` checks
`proof` against the commitment of `data_root` and `data_size`. Response fields alone do not
authenticate placement: consumers must compare the placement with trusted transaction metadata,
or verify against an independently trusted commitment and expected offset. `data_size` is a
decimal string so a size above 2^53 stays exact.

`bytes` and `proof` are JSON integer arrays, unlike the `Base64` strings of the public chunk routes — the
gateway decodes them as raw byte vectors.

**Short reads.** A chunk the node does not hold is omitted from the array; a fully unstored span is `[]`.
The response is still `200`: the gateway reads a shortfall as "this node lacks the range" and fails over
to another node, so absence must stay distinguishable from a malformed request. Consumers must therefore
size requests within `MAX_CHUNK_SPAN`, or a conforming node would answer with a permanently short page.

## Public chunk upload: `POST /v1/chunk`

The request body is an `UnpackedChunk` JSON object. It uses `dataRoot`,
`dataSize`, `dataPath`, `bytes`, and `txOffset`. `dataSize` is a JSON string.
`dataPath` is a data tree v2 chunk proof.

The node returns `200` after it admits the body to chunk ingress. This status
does not confirm proof validation, cache storage, or durable placement. The
node can return `503` when admission or the cache watermark blocks new bodies.

An HTTP upload sends the full chunk body to peers. Gossip and data-sync
ingress rebroadcast chunk announcements. An announcement identifies the
commitment and chunk index. It also includes `chunkPathHash` to bind the fetch
to the announced proof. The receiver fetches through the dedicated chunk route.
Generic gossip pulls do not serve chunk bodies.

## Public chunk read: `GET /v1/chunk/data-commitment/{ledger_id}/{data_commitment}/{offset}`

This route is public (not under `/internal`). It returns one chunk of one tx's data as a `ChunkFormat`
JSON object (packed or unpacked), or `404` when the node does not hold it.

- `ledger_id` — the data ledger id: Publish is `0`, Submit is `1`, OneYear is
  `10`, and ThirtyDay is `20`.
- `data_commitment` — base58, 32 bytes. A malformed value is `400`.
- `offset` — the chunk index in the tx's data, from `0`.

The node keys data by the data commitment, not by the data tree root: two txs with the same `dataRoot`
and a different `dataSize` are different data. A client computes the commitment from the tx header's
`dataRoot` and `dataSize` and the chain's geometry:

```text
data_commitment = tagged_hash("irys/l1/data-commitment/v2",
                              data_root ‖ be64(data_size) ‖ be64(chunk_size) ‖ be16(segments_per_chunk))
```

The message is 50 bytes. A chunk path is `be32(c) ‖ R_c ‖` sibling hashes. Its length is 36 bytes
plus a multiple of 32.

`tagged_hash` is the BIP-340 construction in the data-tree spec. `‖` is
concatenation, `be64` / `be16` are big-endian integers, and `data_root` is the 32 bytes of
`dataRoot`. `chunk_size` and `segments_per_chunk` come from `GET /v1/network/config` (the consensus
config): `chunkSize` is a JSON string (a `u64`), `segmentsPerChunk` is a JSON number.

A packed response includes `packingFormat` and `packingIterations`: the packing
that produced `bytes`. A client unpacks with these values. A node first checks
that they match the packing of the partition's assignment.

## Transaction receipt: `GET /v1/tx/{tx_id}/receipt?ledger={submit|publish}`

This public route returns a transaction inclusion receipt. `ledger` is
required. Use `submit` for the first inclusion block. Use `publish` for the
promotion block. Receipts are available only for the Submit and Publish
ledgers. Term-ledger receipts are not supported.

The receipt can be verified against a signed block header or against a trusted
block-index anchor. A version 1 header must contain its signed PoA chunk. A
version 2 header can have `poa.chunk` set to `null`. The version 2 signing
preimage contains `chunkHash`, but it does not contain `poa.chunk`. Block
validation binds the chunk bytes to this hash.

The response fields are:

- `blockHash`, `txId`, and `dataRoot`: Base58 strings.
- `ledgerId`, `leafIndex`, `leafCount`, and `metadataFormat`: JSON numbers.
  The leaf fields are in the `u32` range.
- `dataSize` and `prefixSize`: Decimal JSON strings.
- `txPath`: A Base64url, unpadded (no `=`), string.
- `status`: `final` or `pending`. This is the serving node's view of whether
  the inclusion height was at or below its stored finalized height when it
  started the request. A block that becomes final during the request stays
  `pending`. The verifiers do not read `status`. It is not part of the proof.
  To decide finality, check the block against your own trusted chain.

Example:

```json
{
  "blockHash": "base58-block-hash",
  "ledgerId": 1,
  "txId": "base58-transaction-id",
  "leafIndex": 0,
  "leafCount": 3,
  "dataRoot": "base58-data-tree-root",
  "dataSize": "524289",
  "prefixSize": "32",
  "metadataFormat": 1,
  "txPath": "base64url-noted-proof",
  "status": "pending"
}
```

Add `chunk_start` and `chunk_end` to prove that a half-open chunk range belongs
to the transaction. Set both, or set neither. `chunk_end` is exclusive. One
chunk is a range of length 1. The maximum range is 256 chunks. The node reads
stored chunk paths. It does not read `chunks.dat` and it does not unpack. A
cache row may include a chunk body. That body is decoded with the row and is
not used.

If more than 16 chunks in the range would be read from the chunk cache, the
node does not read it. A chunk a storage module failed to read counts. When
the storage-module search finished, the request is refused with 400 and the
message
`a request can read at most 16 chunks from the chunk cache; ask for a shorter range`.
If 1 to 16 paths are missing, the node checks the cache. It can serve the
range only if it finds and verifies every path.
A range whose paths are in storage modules can still be 256 chunks.
A shorter request can still fail.

The scan reads at most 64 placement rows. It reads the next key and defers
its value. A malformed row counts toward the 64-row cap. When the scan stops
before every placement is examined and at least one requested path is still
missing, the node returns 503 and
`the placement search stopped before it finished; this node cannot serve this range now, try another node`.
When more than 16 paths are still missing, the node returns 503 and does not
read the cache. After the cache read, one missing path is enough for the
same 503. A finished search with more than 16 missing paths returns 400 and
the cache-limit message above.

When both bounds are set, the response adds `chunkRange`:

- `chunkStart`: the first chunk index.
- `chunkEnd`: the exclusive end chunk index.
- `proof`: a Base64url, unpadded (no `=`), chunk-range proof.

`proof` does not repeat `dataRoot`, `dataSize`, or the geometry. When the query
has no chunk bounds, `chunkRange` is absent. It is not `null`.

Verify the transaction receipt first, against a signed header or a trusted
block-index anchor. `verify_tx_receipt` and `verify_tx_receipt_against_anchor`
do not check `chunkRange`. After that check, open `proof` for the same
`[chunk_start, chunk_end)` with `verify_chunk_range_proof`, under the verified
data root, data size, and the caller's geometry. It returns the chunk roots in
order. A proof for another range is rejected before the bytes are opened.

This proves that those chunk roots belong to the transaction. It does not prove
that the node stores those chunks now. A later read can miss.

Pass the transaction id from the request URL and the ledger from the query
into the verifier. A receipt for another transaction in the same block, or for
the other ledger, does not verify. The header path checks the position and
count against the signed transaction list and takes the previous ledger total
from a trusted chain index. The anchor path takes the root and both ledger
totals from a trusted block index. The anchor fixes the ledger, so that path
takes only the requested transaction id. The node builds `txPath` with its own
consensus geometry. A verifier passes the geometry of the chain it trusts.
That geometry must not come from the receipt or from the serving node. The
receipt has no geometry field. In both paths, `txPath` is a noted-tree proof:
40-byte steps, leaf to root. The first step is the leaf value and `be64(end)`.
Each later step is a sibling and `be64(pivot)`. The verifier rejects an opened
end above the trusted block total (`total_chunks` minus the previous total).
For the last leaf it also requires that end to equal the trusted block total.
The proved block chunk range is the opened range. It does not come from a
receipt field. The full trust rules are in
[Ledger transaction root](../20-datachain/04-transaction-root.md#transaction-receipt).

A transaction receipt proves inclusion only. The chunk-range proof is a
separate check, described above. To prove data content, fetch the chunks in a
separate read and check them against `dataRoot` with their data paths.

- `200`: The receipt was built and verified.
- `400`: The ledger is invalid. Only one of `chunk_start` and `chunk_end` is
  set (`chunk_start and chunk_end must both be set`). The range is empty or
  inverted (`chunk range is empty`). The range is longer than 256 chunks
  (`chunk range is longer than 256 chunks`). More than 16 chunks would be read
  from the chunk cache
  (`a request can read at most 16 chunks from the chunk cache; ask for a shorter range`).
  The node checks the range length before it builds the transaction part. The
  cache limit is checked after a finished storage-module search. A stopped
  search that still has more than 16 chunks without a path is 503, not this 400.
- `404`: The transaction is unknown, is not in the requested ledger, or its
  canonical inclusion block is unavailable. A chunk range past the end of the
  transaction returns `chunk range is past the end of the transaction`. A range
  whose stored paths are not all on this node returns
  `this node does not store a chunk path for every chunk in the range`.
- `500`: Receipt construction fails, a required
  transaction header is unavailable, a chunk-path read fails, or another
  internal error occurs. A missing path is not a 500.
- `503`: The canonical chain is empty
  (`Canonical chain is empty - no blocks found`). Too many receipt lookups are
  in flight
  (`Too many receipt lookups in flight. Please try again later.`). On a
  chunk-range request, the placement search stopped before it finished
  (`the placement search stopped before it finished; this node cannot serve this range now, try another node`), or
  too many chunk-path reads are in flight
  (`Too many chunk path reads in flight. Please try again later.`).

## Error and probe conventions

- `200` for any valid `from_seq` / `limit`, including every cursor regime above, and for any well-formed
  chunk span (however little of it is stored).
- `400` only for an unparsable `from_seq` / `limit`, a range read exceeding `MAX_BLOCK_RANGE`, or a chunk
  request that is malformed (bad `ledger`, unparsable or inverted `offset`) or wider than `MAX_CHUNK_SPAN`.
- `5xx` only on a genuine log-read fault.
- **`404` means the endpoint is not available.** The `/internal` routes are mounted only when the node
  sets `http.expose_internal_api` (off by default); with the flag off the durable producer is also not
  started. A node with it disabled, or an older build that lacks the route entirely, serves a normal
  not-found. The gateway's transport selector treats `404` / connection-refused as "this transport is
  unsupported" and falls back accordingly. When the routes are mounted they never return `404` for an
  empty, short, or out-of-range log. The one exception is `GET /internal/blocks/{height}`, whose `404`
  also means "no canonical block at that height" — a transport prober must key on the stream/events
  routes, never on the by-height read.

## Durability: frames commit with their transitions

Production frames are appended inside the same consensus database transaction as the state
transition they report: confirmation writes `observed`/`reorged` frames with its metadata, and
migration writes `finalized` with its block-index push. A crash therefore cannot lose a frame for a
transition that persisted — the two are atomic — and a frame cannot exist for a transition that did
not. The producer's remaining append path is startup reconciliation, which repairs `finalized`
frames that a pre-atomic-append build lost between a migration commit and its separate producer
append, walking the block index tail and appending the gap in height order. Live SSE delivery is
best-effort on top of this durable log: a committed frame whose fan-out is missed (say, a halted
producer) is recovered through replay on reconnect for as long as it remains retained. Within one log
lifetime the only cursor replay cannot recover is one that has fallen below `lowest_retained_seq` —
the `truncated` case, which returns no frames and requires a re-bootstrap from canonical block reads.
Log recreation is a separate failure, not a deeper truncation: `seq` restarts at `0`, so a cursor
above the new floor replays *different* frames rather than none. See "Limitation: log recreation
(reset)" below — it needs an operator-coordinated re-bootstrap, which replay cannot signal.

**FCU timing.** An `observed` (or `reorged`) frame becomes durable when confirmation's consensus
txn commits, which is **before** the execution-layer fork-choice update (FCU) for that tip.
Live SSE defers fan-out until after a successful FCU ack; the poll transport reads the log with no
FCU gate, so a poll can return `observed` for a block whose EL head has not advanced yet (window:
one FCU round-trip). Presence in the log does not imply the EL head has moved. Gateways that
cross-read `eth_*` at `latest` on `observed` must tolerate that lag or wait for EL confirmation
separately.

## Limitation: log recreation (reset)

`seq` is node-local and not stable across a log recreation. The log is stripped from snapshots, so a
snapshot restore or DB wipe restarts it at `seq 0` while block headers survive. The beyond-tip clamp gives
only *partial* reset detection (it fires only when the follower's cursor exceeds the new, shorter log's
tip), and low-`seq` frames do not by themselves recover lost history. Robust handling needs a
generation/epoch identifier — a `(stream_id, seq)` cursor across both transports — which is a planned
follow-up. For now a node reset requires an operator-coordinated follower re-bootstrap.
