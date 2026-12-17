# HTTP deviations

| **Kind** | reference |
|---|---|
| **Status** | current |
| **Authority** | where this node's HTTP API keeps a form the portable rules do not |
| **Read when** | changing a public route, the OpenAPI document, or a client of this node |

The portable rules are [HTTP conventions](./http-conventions.md). This page is the node's list. A route that is not named here follows those rules.

1. **Protocol objects keep their canonical JSON.** A data transaction header, a commitment transaction, a block header, an execution header, a chunk and the consensus config stay in the form clients already hash or sign. The OpenAPI marker `x-irys-protocol-object: true` sits on each of those schemas and on every nested inline schema. It does not follow a `$ref`. Inside a marked schema the document may use a wide integer, a null, a lower-case enum value, or a name that is not camelCase. Spellings that stay include `unpacked`, `sha256Matrix`, `stake`, `pledge`, `unpledge`, `unstake` and `updateRewardAddress`. A proof chunk and `permFee` may be null, because the canonical JSON sends null. `permFee` is a decimal string or null, not a `oneOf`, so a request still rejects unknown members. A partition assignment is an HTTP type, not a protocol object. `vdfLimiterInfo` keeps its form inside a block header. `GET /v1/mining/info` sends its own HTTP type for the same idea.

2. **Chunk bytes are unpadded base64url** in JSON.

3. **`POST /v1/execution-rpc` forwards the execution client.** A success body is that client's body, unchanged. An error this node makes is a Problem. The node does not read the request body, so the client answers a wrong call with its own JSON-RPC error. The document describes the calls the client understands. There is no allow-list of method names. The route does not catch a panic.

4. **No `catch_unwind`.** A panic in any thread stops the process. The process hook is the protection, not a caught panic on one request.

5. **Small counts are JSON integers.** A count or index that cannot reach 2^31 (peers, slots, partitions, replicas, mempool entries, proofs) is an `int32`. The conversion into that integer saturates or is checked. Heights, chunk offsets, chunk totals, byte sizes and amounts are decimal strings.

6. **`GET /v1/info` keeps two existing spellings.** `uptimeSecs` is a decimal string. `peerCount` is a number. Peers already parse them that way.

7. **Block tags are lower case.** `latest` is the tag, as Ethereum clients send it.

8. **`/internal/*` is unchanged and undocumented.** Its paths and success bodies stay as they are. Those routes are not in the OpenAPI document.

9. **A parked chunk is `202`.** The chunk route has no status resource of its own. The client posts the transaction header, then reads `GET /v1/txs/{txId}/ingress-status`.
