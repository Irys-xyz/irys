# ADR 0003: HTTP chunk POST checks the chunk before it replies

**Status:** Accepted. This record replaces the reply contract of ADR 0001. Admission and the queue design of that record stay.

## Context

ADR 0001 answers `POST /v1/chunk` as soon as the body is on the ingress channel. The status means the node admitted the body. It does not mean the proof is valid. A client that sent a bad chunk learns nothing from the reply: the worker drops the chunk later, and the client treats the success status as acceptance.

The check that the worker runs before its first write can run in the request. The client then learns that its chunk was rejected. Storing the chunk stays asynchronous. A header can arrive or be pruned between the reply and the worker, so the worker runs the same check again before it writes.

## Decision

`POST /v1/chunks` checks the chunk after it takes an admission permit, on the blocking pool's proof group, and before it enqueues the body.

- `204` when the proof is valid and a header or a storage placement is known, or the chunk is already stored.
- `202` when the proof is valid and no header for this commitment is known yet. The worker may park the chunk. `202` does not mean the park succeeded.
- `400` with a `NodeCode` when the chunk is rejected. A node-side failure is `500` or `503`, never `400`.

A failed check releases the admission permit at once and does not enqueue. The check reads only. It does not pop a recent-chunk key, touch an LRU order, park, write, or record a worker metric. A full proof group answers `503` and releases the admission permit.

The temporary path `POST /v1/chunk` runs the same check. It keeps `200` for every accepted chunk, parked included.

Gossip and data sync still wait for the worker result and still score peers from it. They do not use this HTTP reply.

## Consequences

- A client can stop retrying a chunk the node has rejected.
- `202` means "the proof is valid, but no header for this commitment is known yet." It does not mean the chunk was stored.
- The admission semaphore, the waiter semaphore, the cache watermark, and the enqueue channel are unchanged from ADR 0001.
