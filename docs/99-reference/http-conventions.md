# HTTP conventions

| **Kind** | design |
|---|---|
| **Status** | current |
| **Authority** | the portable rules every HTTP route follows — error format, status codes, casing, versioning, wire values, pagination, headers — and how they are enforced |
| **Read when** | adding or changing a route, a request or response type, an error, or an HTTP client |

This page is self-contained. It defines rules that can be used in any Irys HTTP API.

## Scope

- **Public routes** are the contract with users and SDKs. Every rule applies.
- **Internal routes** (service to service) follow the same rules. An internal route may deviate only
  where the rule costs real efficiency (a framed binary body, a stream) or where the route passes
  another system's response through. Each deviation is declared on the route with its reason, and
  deviations of one kind are the same on every internal route.
- **Passthrough routes** forward another system's response unchanged, errors included (for example
  a proxy to a node or a JSON-RPC endpoint). This is the only case where a body that is not a Problem
  leaves on an error status. Each one is declared in the route catalog and in the OpenAPI document.
- **Operational probes** (`/health`, `/readyz`) follow [Probes](#probes), not the error rules.
- **Content hosts** — a host that serves stored content at the content's own paths, such as a
  sandbox host, a custom-domain host, or a redirect path — are not API routes. These rules do not
  apply to their content paths.
- **Outbound webhooks** (a JSON body this system sends to a third party) follow every rule that
  applies to a response body.

## Rules

### Errors

Every `4xx` and `5xx` response has an RFC 9457 body with `Content-Type: application/problem+json`.
The exceptions: a response to `HEAD` has no body; a passthrough route; the probes.

```json
{
  "type": "https://docs.irys.xyz/api/errors/payment-required",
  "title": "Payment required",
  "status": 402,
  "code": "PAYMENT_REQUIRED",
  "detail": "The balance does not cover the fee.",
  "traceId": "0af7651916cd43dd8448eb211c80319c",
  "currency": "eth",
  "fee": "1200000",
  "balance": "900000"
}
```

| Member | Rule |
|---|---|
| `code` | The machine key. Clients branch on `code`, and may read Problem `errors` for which input failed. They do not parse `detail`. A status resource is not a Problem: the client branches on its `status`. A value of a closed enum: each service has one error enum, plus the [common codes](#common-codes). SCREAMING_SNAKE. A name is unique across the system: a service enum may include common codes but never redefines one, and two services do not define one name twice. A handler never picks a code by switching on an upstream status. `INTERNAL` is the only residual code |
| `type` | A URI derived from `code` (`…/errors/<code in kebab-case>`). Each one resolves to an entry in the generated error reference |
| `title` | Fixed per `code` |
| `status` | Equal to the HTTP status |
| `detail` | Optional human text. Clients never parse it. It never contains raw input, a database or upstream error string, a URL, or a secret. On a `5xx` it is a fixed generic sentence |
| `traceId` | Always present. The W3C trace id of the request. The server starts a trace when the request brings none, so there is no response without one |
| `errors` | A JSON array of `{code, in, name, detail, received?}` when one or more inputs failed. Omitted when empty, on `401`, and on every `5xx`. Always an array when present, including a single failure. `in` is `BODY`, `QUERY`, `PATH`, or `HEADER`. `name` is an RFC 6901 JSON Pointer for `BODY` and the parameter or header name otherwise; omitted when any segment is not a short ASCII token (`A–Z`, `a–z`, `0–9`, `.`, `_`, `-`, at most 64). `received` is present only for a parsed id (at most 68), a number (at most 20 digits), a closed spelling, or a key name, and only when the server built that token. Free text, emails, URLs, bodies, signatures, credentials, header values, and parser or upstream text are never returned, in `received` or in any other member. `detail` is a fixed sentence and does not contain the received value. A `404` that hides existence carries none |
| `retryAfterSecs` | Present when `Retry-After` is set, with the same value. See [Retry](#retry) |
| extensions | A `code` may define more members (for example the fee and balance on a payment refusal). They are typed per `code`, camelCase, and in the OpenAPI document |

Every `5xx` writes the full internal error to the log at `error` level with its `traceId`, and that
log is never sampled out. The `traceId` is the whole support handle: a user who quotes it gives the
operator everything the generic `detail` withheld.

When the status is the whole meaning (an unknown item), the handler returns the common code for it
(`NOT_FOUND`) and no `detail`. A service defines its own `*_NOT_FOUND` code only when a client acts
on the difference.

The shared layer attaches a common code to a response that has none only where the framework
status has exactly one meaning: `405`, `413`, `415`, and `404` from an unmatched route. Any other
error without a Problem becomes `500` `INTERNAL`; the layer does not invent a client error.

Each Problem response names, in backticks in its description, every code it sends with that status.
The document lists only those codes for that response, with one example for each. A test build
answers `500` `INTERNAL` when a handler sends a code its route does not list.

#### Common codes

One shared enum, used by every service:

| Code | Status | When |
|---|---|---|
| `MALFORMED_BODY` | 400 | The body does not parse |
| `INVALID_PATH_PARAMETER` | 400 | A path segment does not parse |
| `INVALID_QUERY_PARAMETER` | 400 | A query parameter does not parse |
| `UNKNOWN_FIELD` | 400 | The body has a field the route does not define |
| `INVALID_HEADER` | 400 | A request header the route needs is missing or does not parse |
| `HEADER_REQUIRED` | 400 | Part of an item arrived before the item's header, which the route needs first |
| `ROUTE_NOT_FOUND` | 404 | No route matches. Never used for an entity |
| `NOT_FOUND` | 404 | The entity the route names is not known |
| `ITEM_PENDING` | 409 | The item the route names is known, or accepted, and not available yet. `Retry-After` is set |
| `METHOD_NOT_ALLOWED` | 405 | The route exists; the method does not. `Allow` is set |
| `UNSUPPORTED_MEDIA_TYPE` | 415 | The request `Content-Type` is not accepted |
| `CONTENT_TOO_LARGE` | 413 | The body is above the route's limit |
| `RANGE_NOT_SATISFIABLE` | 416 | The `Range` does not overlap the content. `Content-Range: bytes */<size>` is set |
| `UNAUTHENTICATED` | 401 | No valid credential. `WWW-Authenticate` is set. The body does not say which check failed |
| `FORBIDDEN` | 403 | A valid credential without the permission |
| `RATE_LIMITED` | 429 | See [Retry](#retry) |
| `UNAVAILABLE` | 503 | This service cannot serve now: overloaded, a breaker is open, or its own store cannot be read |
| `UPSTREAM_FAILED` | 502 | A dependency gave an error or an invalid response |
| `UPSTREAM_TIMEOUT` | 504 | A dependency did not answer in time |
| `INTERNAL` | 500 | Anything else. The only residual code |
| `NOT_IMPLEMENTED` | 501 | The route or the capability is not built |

### Status codes

| Condition | Status |
|---|---|
| Bad input, syntax or meaning | `400`. `422` is not used |
| The payer cannot cover the price | `402` with a service code; the fee and balance are extension members |
| The entity is not known | `404` |
| The entity is known but not available yet | `409` with a `*_PENDING` code and `Retry-After`. Not `202`: a client that checks only for success would take the empty body as the finished content |
| The request started work that finishes later | `202`, with a way to read the work's state |
| The entity was known and is past retention (a pruned record, a cursor below the floor) | `410` |
| The request conflicts with current state | `409` |
| A dependency failed / timed out / this service is overloaded, its breaker is open, or its own store cannot be read | A busy dependency (an upstream `503` or `429`, or an open breaker) or a store that cannot be read is `503` `UNAVAILABLE`. Another dependency error is `502` `UPSTREAM_FAILED`. A timeout, including an upstream `408` or `504`, is `504` `UPSTREAM_TIMEOUT`. [Retry](#retry) says which carry `Retry-After` |
| The request asks for more work than the route allows | `400` with a service code. The limit is a deterministic work budget (for example, steps of a query engine), so the same request always fails the same way |
| A wall-clock limit on this service's own work fires | `503` `UNAVAILABLE` with `Retry-After`. It is a safety net next to the work budget, because the result depends on load |
| A batch route with one or more invalid items | `400` with a service code and an outcome per item as an extension member. When the items are idempotent, the valid items are applied and each outcome says so. When they are not, nothing is applied |
| The route or the capability is not built | `501` `NOT_IMPLEMENTED`, or a service code when a client acts on which capability is missing |
| Existence must stay hidden | `404`, never `403` |

A status resource (one whose job is to report state) answers `200` with the state in the body; a
pending state there is not an error.

A dependency's own error body and code never reach the caller, except on a passthrough route. When
the dependency is the authority for the fact, its not-found, pending and gone become this service's
`404`, `409 *_PENDING` and `410`. A busy dependency (an upstream `503` or `429`, or an open breaker) is
`503` `UNAVAILABLE`. A timeout, including an upstream `408` or `504`, is `504` `UPSTREAM_TIMEOUT`.
Another dependency error, or a body that does not parse, is `502` `UPSTREAM_FAILED`. An upstream
`4xx` on that `502` carries no `Retry-After`.

### Casing

| Surface | Case |
|---|---|
| JSON member names | camelCase |
| Query parameter names | camelCase |
| Path parameter names in templates | camelCase (`{itemId}`) |
| Path segments | kebab-case, plural nouns for collections |
| Enum values and error codes | SCREAMING_SNAKE |
| Custom headers | `X-Irys-` prefix. A copy of a standard header that must pass intermediaries that rewrite standard headers is `X-Irys-<standard name>` (`X-Irys-Content-Type`) |

### Versioning

- Public routes: `/v1/…`.
- Internal routes: `/internal/v1/…`. Services are deployed apart, so an internal API is a contract
  across versions like a public one.
- Each surface has its own version. A breaking change adds a new version next to the old one.
- The probes and the OpenAPI document routes (`/openapi.json`, `/swagger-ui/…`) have no
  version prefix: a document describes a version, it is not part of one.

### Wire values

| Value | Form |
|---|---|
| Integers of 32 bits or less | JSON number |
| Closed numeric code | JSON integer with `format: int32` and an `enum` of the accepted numbers. The screaming-snake rule matches string enums only |
| Integers wider than 32 bits (`u64`, `i64`, `u128`, `usize`) | decimal JSON string. JavaScript cannot hold them as numbers |
| Amounts | decimal string, in the smallest unit |
| 32-byte ids and hashes | canonical base58. A parser decodes and checks for exactly 32 bytes; it never accepts or rejects by string length |
| Account addresses | the spelling of the signing scheme: base58 for Irys, `0x` hex for Ethereum |
| Variable-length bytes | base64url without padding. Bulk data is a binary body, never a JSON member |
| Signatures | the signing scheme's spelling. A recovered Ethereum signature is 130 lowercase hex characters: the recovery id, then the 64 signature bytes. It is not base64url |
| Timestamps | RFC 3339 UTC string with `Z`, member name ends in `At` |
| Durations | integer with the unit in the member name (`retentionSecs`, `timeoutMs`) |
| Absent value | the member is omitted. `null` is not sent, and no schema is nullable |

A publishing-key signature is the exception for variable-length bytes: 130 lowercase hex
characters, recovery id `0` or `1`, then 64-byte `r || s`, rather than base64url.

Servers reject unknown request members (`UNKNOWN_FIELD`); every request schema has
`additionalProperties: false`. A `oneOf` request closes every variant. A query parameter is a
request member: an unlisted query key is also `UNKNOWN_FIELD`, not a silently ignored parameter.
Clients ignore unknown response members, so adding a response member is not a breaking change.

A value outside a closed list (an enum, a closed numeric code) in a path segment, a query
parameter or a JSON body member does not parse: it is `INVALID_PATH_PARAMETER`,
`INVALID_QUERY_PARAMETER` or `MALFORMED_BODY`, by where it arrived. A listed value that this
deployment does not serve is a different answer, the service's own `UNSUPPORTED_*` code.

Members that describe one sub-thing, and are present or absent together, form one object named
after the thing (`resource: {id, digest}`), not prefixed members (`resourceId`, `resourceDigest`). When the
group can be absent, the object is optional, not each member. The members of one variant of a tagged
union need no extra object: the variant already groups them.

#### Schema exemptions

Use `x-irys-external-identifier: true` on a schema for an external or configured identifier whose
spelling this API does not control. The property-name and string-enum casing rules do not apply to
that schema. Other rules still apply.

Use `x-irys-protocol-object: true` on a schema for a signed or hashed protocol object with a fixed
JSON form. Property-name casing, string-enum casing, integer formats and nullable members are not
checked on that schema. The marker exempts only the schema object that carries it, so a document
generator sets it on each nested inline schema too. It does not cross a `$ref`: a referenced
schema is checked unless it has its own marker.

### Pagination

One shape on each surface for a response that is a page of a longer list. A complete small list
(a price table) is a plain array member.

**Cursor page (REST)**

- Request: `limit` (32-bit, clamped to the route's maximum) and `cursor` (opaque string, from the
  previous page).
- Response: `{"items": […], "nextCursor": "…"}`. No `nextCursor` means the last page.
- A cursor resumes after the last item returned.

**Sequence page**

An append-only log read by sequence uses this shape, and no other.

- Request: `limit` (32-bit, clamped to the route's maximum) and `after` (a decimal sequence,
  exclusive). Absent `after` means the start of the retained log.
- Response: `{"items": […], "lastSeq": "…", "hasMore": true}`.
- `items` is the page, in sequence order. It has the same role as `items` on a cursor page.
- `lastSeq` is the sequence of the last item. The caller sends it as the next `after`. It is
  omitted on an empty page. A cursor page states that same "where the next page starts" fact as
  `nextCursor`.
- `hasMore` is true when another item exists past this page now. A cursor page says that by
  including `nextCursor`.
- A sequence page does not use `cursor` or `nextCursor`. A cursor page does not use `after`,
  `lastSeq` or `hasMore`.

A sequence page may also send `lowestRetainedSeq`, the lowest sequence the log still holds.

**GraphQL**

- A list field takes `first` (clamped to the server maximum) and `after` (an opaque cursor).
- Each element carries its own `cursor`. A client passes the last element's `cursor` as `after` to
  get the next page. An empty page means the last page; a short page does not, because the
  server clamps `first`.
- The cursor encodes the order. A cursor used with another order is refused.

**Stream**

A stream (one SSE event per record) uses `after` with the same exclusive meaning as a sequence
page. It is not a page: the response has no `items` array and no `nextCursor`.

### Retry

`Retry-After` (in seconds) means the same request is safe to repeat and can succeed. A client
retries a request when the answer carries it, after at least that many seconds, and never when it
does not. A server sets it on every answer whose state may recover, and on no other: every `429`,
every `503` except a probe's, every `409` that says the entity is not ready yet, every `504`
`UPSTREAM_TIMEOUT`, and a `502` `UPSTREAM_FAILED` when the dependency can come back. A conflict
`409`, every other `4xx`, and `500` and `501` carry none. `404`, including `NOT_FOUND`, never
carries `Retry-After`. A busy dependency (it answers `503` or `429`, or its breaker is open) is
`503` `UNAVAILABLE`, not `502`.

The Problem body repeats the value as `retryAfterSecs`, so a reader of the body alone (a person,
an agent, a log) sees it. The shared layer sets both from one value; a handler never writes either
by hand. A client that meets a `code` it does not know acts on the status and `Retry-After` alone,
as on an answer that is not a Problem.

The OpenAPI document declares `Retry-After` on each of these responses. It marks the header
required on every `429`, `503` and `504` that declares it, and on every `409` that declares it
and whose description does not name a code that omits the header. Where every answer of that
`409` sets the header, the document marks it required. An operation returns only one kind of
`409`, so a pending `409` is unambiguous in its document, and a `409` that declares
`Retry-After` requires that header. A probe and a passthrough operation are exempt: a passthrough
answer can be the dependency's own, with or without the header. The lint ruleset fails a `429`, a
`503` or a `504` without the declaration (a probe's `503` and a passthrough route's `504` are
exempt). The lint does not check a `409`. A `502` declares it when that operation can send it; the
lint cannot tell a recoverable `502` from a final one in the document, so it does not check `502`,
and the header is never required on a `502`. The run-time conformance test fails a response that
omits a required header.

### Headers

- Every response carries `traceparent`. The OpenAPI documents declare it on every response. Every
  outbound call between services sends it.
- Every error response sets `Cache-Control: no-store` unless the route documents a cache time.
  A content read may cache its `404` for an unknown id for a short time, so a flood of requests for
  one id stops at the edge. The time is configured, short (seconds), and on the route in the
  OpenAPI document. A pending answer is never cached: the entity may be ready on the next request.
- CORS is one shared layer. `Access-Control-Allow-Headers` is the scope's request headers, then
  `traceparent` when the scope did not already name it. `Access-Control-Expose-Headers` lists
  every custom header, `Retry-After` and `traceparent`. A cookie route is same-origin only and
  sends no CORS headers. A request with a valid login and a missing or foreign `Origin` is `403`
  `FORBIDDEN`. Logout checks `Origin` before the cookie, so that `403` does not clear it.
- Request bodies are `application/json` unless the route declares a binary type; anything else is
  `415`.
- A success that has no representation is `204`. A JSON route never answers an empty `200`. A
  `201` may have no body when the `Location` header names the result.
- `HEAD` returns the status and headers of the matching read, including
  `Content-Length`, and no body, on success and on error. A `Range` that that read answers
  `206` or `416` answers the same on `HEAD`.
- `416` sets `Content-Range: bytes */<size>`.

### Probes

`GET /health` is `200` with `{"status": "OK"}` when the process runs. `GET /readyz` is `200` or
`503`. `503` is only a fault of this process: its own store cannot be read, a worker it supervises
is dead, or a task it supervises stopped. The state of a dependency never fails the probe, so an
upstream that is down does not by itself make this probe `503`. A stall in upstream progress is a
`reason` on `200`, not a `503`. Otherwise one stalled dependency takes every service that calls it
out of rotation, including routes that do not need it.

The body is `{"ready": bool, "reason": CODE?}`. `reason`, when present, is a SCREAMING_SNAKE value
of the service's readiness enum, never an error string. A service that probes another service's
`/readyz` puts each of those services in a required `dependencies` object of booleans, one boolean
per service. A member is `true` when that service's last sample answered `2xx`. It is `false`
before the first sample returns, when that service is not configured, and when the last sample
was not `2xx` or did not return inside the probe deadline. A background task refreshes those
booleans. `/readyz` reads that cache and does not call an upstream. A service that holds no store
of its own is always ready: `ready` is true, there is no `reason`, and each upstream appears only
in `dependencies`. A probe's `503` carries no `Retry-After`. The probes have no version prefix.

### Public text

OpenAPI text is for the API user. It states the contract: what the route does, what each member
means, which codes it sends. Operator configuration, private design references, and implementation
notes stay out of it; put them in code comments or private service documents. A handler's doc
comment may become its OpenAPI summary and description.

## Enforcement

A rule that is only written down drifts. Each rule is held by one of these:

1. **One shared error layer.** The `Problem` type, the common code enum and an error trait
   (`code`, `status`, `title`) live in shared code. The same code covers every place a response
   starts: handler errors, body/path/query extraction, unmatched routes, handler panics and
   framework errors. Parser text never reaches `detail`. The layer preserves meaningful headers
   such as `Allow`, `WWW-Authenticate` and `Content-Range`, writes `Retry-After` only from
   `retryAfterSecs`, and writes no body for `HEAD`.

   The layer skips only the probes and, on a route declared as passthrough in the route catalog,
   the answer forwarded from the other system. Every answer a passthrough route makes itself is a
   Problem. The layer does not guess from `Content-Type`.
2. **An OpenAPI document for every service**, public and internal, generated from the code, with a
   committed snapshot and a test that the registered routes equal the documented routes.
3. **A lint ruleset over every document** (Spectral). It checks casing, versioned path prefixes
   (the probes are exempt), that every error response is `application/problem+json` with the
   Problem schema (an operation marked `x-irys-passthrough: true` is exempt), that every operation
   that is not a probe or preflight declares `500`, that every integer schema has `format: int32`,
   that no schema is nullable, that every request schema has `additionalProperties: false`, that
   string-enum values are SCREAMING_SNAKE, that `Retry-After` is declared where
   [Retry](#retry) requires it, that a cursor page is `{items, nextCursor}` and a sequence page is
   `{items, lastSeq, hasMore}`, and that every operation has an `operationId`. The
   [schema markers](#schema-exemptions) define the narrow exceptions.
4. **A run-time conformance test** against each running service in CI checks status codes, content
   types, response schemas, response headers and invalid data. Server errors are allowed when they
   are part of the declared contract.
5. **A generated error reference.** One registry lists every code with its status, title, `type`
   URI and extension schema. The OpenAPI extension schemas are generated from the same enums, and
   a test fails when the registry, the enums and the document disagree.
6. **A log test.** A `5xx` writes one unsampled `error` line that carries the `traceId`. The rule
   that `detail` never holds raw input, an upstream string or a secret has no automatic check; the
   fixed `5xx` sentence and fixed extractor sentences hold most of it, and review holds the rest.
