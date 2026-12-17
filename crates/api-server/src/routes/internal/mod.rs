//! The `/internal/*` HTTP surface: the block-stream SSE endpoint, the canonical block reads, and
//! the unpacked chunk-range read.
//!
//! These routes serve the gateway block follower and its verification pipeline. The block wire
//! shapes live in [`irys_types::block_stream`]. `stream` is registered before `{height}` so it is
//! matched as a literal segment rather than captured as a height.
//!
//! SECURITY: these endpoints carry no application-layer authentication. They are mounted only when
//! `http.expose_internal_api` is set (off by default); that same flag also starts the durable
//! block-stream producer that writes the seq log these routes read. When enabled they ride the
//! same HTTP listener as the public API. They expose internal block data and a long-lived SSE
//! stream, so a deployment that enables them MUST restrict `/internal/*` at the network layer
//! (firewall / reverse proxy / bind address) to the trusted gateway.

use crate::ApiState;
use crate::error::ApiError;
use crate::extract::{Json, Path, Query};
use crate::registration::register;
use actix_web::{HttpResponse, dev::HttpServiceFactory, middleware::from_fn, web};
use irys_api_routes::{InternalRoute, Method};
use irys_database::db::IrysDatabaseExt as _;
use irys_domain::BlockTreeEntry;
use irys_types::block_stream::{BlockEvent, EventsPage, StreamFrame};
use irys_types::{DataLedger, LedgerChunkOffset};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

pub fn internal_routes() -> impl HttpServiceFactory {
    web::scope("")
        .guard(actix_web::guard::fn_guard(|context| {
            context.head().uri.path().starts_with("/internal/")
        }))
        .configure(crate::conventions::configure)
        .wrap(from_fn(crate::reject_compressed_requests))
        .service(
            register(InternalRoute::BlocksStream)
                .on(Method::Get, blocks_stream)
                .finish(),
        )
        .service(
            register(InternalRoute::BlocksEvents)
                .on(Method::Get, blocks_events)
                .finish(),
        )
        .service(
            register(InternalRoute::BlockByHeight)
                .on(Method::Get, block_by_height)
                .finish(),
        )
        .service(
            register(InternalRoute::BlocksRange)
                .on(Method::Get, blocks_range)
                .finish(),
        )
        .service(
            register(InternalRoute::ChunksRange)
                .on(Method::Get, chunks_range)
                .finish(),
        )
}

#[derive(Debug, Deserialize)]
struct StreamQuery {
    #[serde(default)]
    from_seq: u64,
}

fn replay_failed(error: &impl std::fmt::Display) -> actix_web::Error {
    tracing::error!(%error, "block stream replay failed");
    actix_web::error::ErrorInternalServerError("block stream replay failed")
}

/// `GET /internal/blocks/stream?from_seq=` — the SSE stream. Replays the durable suffix `[start, end)`
/// captured atomically by `subscribe` (looping the same poll primitive via `replay_page`), then tails the
/// live frames, each framed as `data: {json}\n\n`.
async fn blocks_stream(
    state: web::Data<ApiState>,
    query: Query<StreamQuery>,
) -> Result<HttpResponse, ApiError> {
    // Subscribe before the body starts, so a full pool is still a Problem response.
    let handle = Arc::clone(&state.block_stream);
    let from_seq = query.from_seq;
    let (start, end, mut live) = state
        .blocking_pools
        .database
        .run(move || handle.subscribe(from_seq))
        .await?
        .map_err(|error| ApiError::Internal {
            err: format!("block stream subscribe failed: {error:#}"),
        })?;
    let handle = Arc::clone(&state.block_stream);
    let pools = state.blocking_pools.clone();
    let body = async_stream::try_stream! {
        // Replay the immutable [start, end) snapshot one bounded page at a time. replay_page caps each
        // page by `end` (not events_page's has_more, which tracks a moving tip), so the live tail begins
        // exactly at seq=end. Each page takes its own database permit and releases it before the next.
        let mut cursor = start;
        while cursor < end {
            let page_handle = Arc::clone(&handle);
            let page = pools
                .database
                .run(move || page_handle.replay_page(cursor, end))
                .await
                .map_err(|error| replay_failed(&error))?
                .map_err(|error| replay_failed(&error))?;
            let Some((next, frames)) = page else {
                // replay_page returned None before reaching `end`: a prune advanced the floor past the
                // cursor mid-replay. End the SSE as a clean EOF so the follower reconnects and resyncs.
                return;
            };
            for frame in &frames {
                yield sse_bytes(frame)?;
            }
            cursor = next;
        }
        // Live tail [end, ..). `recv` yields `None` when the producer halts and drops the sender,
        // ending the SSE cleanly after replay. The handle skips live delivery of frames with
        // `seq < end` (already covered by the durable replay snapshot).
        while let Some(frame) = live.recv().await {
            yield sse_bytes(&frame)?;
        }
    };

    Ok(HttpResponse::Ok()
        .content_type("text/event-stream")
        // Explicit error type: try_stream! cannot infer it through actix's generic `.streaming`, which
        // only bounds `E: Into<BoxError>`.
        .streaming::<_, actix_web::Error>(body))
}

fn sse_bytes(frame: &StreamFrame) -> Result<web::Bytes, actix_web::Error> {
    let json = serde_json::to_string(frame).map_err(actix_web::error::ErrorInternalServerError)?;
    Ok(web::Bytes::from(format!("data: {json}\n\n")))
}

#[derive(Debug, Deserialize)]
struct EventsQuery {
    #[serde(default)]
    from_seq: u64,
    limit: Option<u64>,
}

/// Default page size for `GET /internal/blocks/events` when `limit` is omitted.
const DEFAULT_EVENTS_PAGE: u64 = 256;

/// `GET /internal/blocks/events?from_seq=&limit=` — a bounded JSON page over the same durable event log
/// the SSE stream tails (the poll half of the follower contract). The page envelope (`next_seq`,
/// `has_more`, `truncated`, `lowest_retained_seq`) is built by `events_page` on the block-stream handle.
async fn blocks_events(
    state: web::Data<ApiState>,
    query: Query<EventsQuery>,
) -> Result<Json<EventsPage>, ApiError> {
    let handle = Arc::clone(&state.block_stream);
    let from_seq = query.from_seq;
    let limit = query.limit.unwrap_or(DEFAULT_EVENTS_PAGE);
    let page = state
        .blocking_pools
        .database
        .run(move || handle.events_page(from_seq, limit))
        .await?
        .map_err(|error| ApiError::Internal {
            err: format!("block stream events page failed: {error:#}"),
        })?;
    Ok(Json(page))
}

/// `GET /internal/blocks/{height}` — the canonical block at `height` as a `BlockEvent`, or `404`.
async fn block_by_height(
    state: web::Data<ApiState>,
    path: Path<u64>,
) -> Result<Json<BlockEvent>, ApiError> {
    let height = path.into_inner();
    // Resolve through the same stabilised snapshot the range path uses (a single-height span), so a
    // reorg landing mid-read cannot return a block that has just been orphaned.
    snapshot_canonical_events(&state, height, height)
        .await?
        .into_iter()
        .next()
        .map(Json)
        .ok_or(ApiError::ErrNoId {
            id: height.to_string(),
            err: "no canonical block at height".to_string(),
        })
}

#[derive(Debug, Deserialize)]
struct RangeQuery {
    from_height: u64,
    to_height: u64,
}

/// Max number of heights one range request may span, to bound the per-request DB work.
const MAX_BLOCK_RANGE: u64 = 1_000;
const CANONICAL_SNAPSHOT_ATTEMPTS: usize = 3;

/// `GET /internal/blocks?from_height=&to_height=` — the canonical blocks in `[from, to]`, ascending.
async fn blocks_range(
    state: web::Data<ApiState>,
    query: Query<RangeQuery>,
) -> Result<Json<Vec<BlockEvent>>, ApiError> {
    // An inverted range is a malformed request, not an empty span: answering `200 []` here would
    // be indistinguishable from a genuinely empty canonical range on the endpoint a follower uses
    // to reconcile after truncation.
    if query.from_height > query.to_height {
        return Err(ApiError::RangeInvalid {
            err: format!(
                "block range {}..={} is inverted (from_height exceeds to_height)",
                query.from_height, query.to_height
            ),
        });
    }
    // Inclusive count: the handler resolves `from_height..=to_height`, so a span of N covers N + 1
    // heights. Cap the inclusive count so the documented MAX_BLOCK_RANGE bound is exact.
    let height_count = query
        .to_height
        .saturating_sub(query.from_height)
        .saturating_add(1);
    if height_count > MAX_BLOCK_RANGE {
        return Err(ApiError::RangeTooLarge {
            limit: MAX_BLOCK_RANGE,
            err: format!(
                "block range {}..={} spans {height_count} heights, exceeding the maximum {MAX_BLOCK_RANGE}",
                query.from_height, query.to_height
            ),
        });
    }
    let events = snapshot_canonical_events(&state, query.from_height, query.to_height).await?;
    if !events.windows(2).all(|pair| {
        pair[0].header.height.checked_add(1) == Some(pair[1].header.height)
            && pair[1].header.previous_block_hash == pair[0].header.block_hash
    }) {
        return Err(ApiError::Internal {
            err: "canonical block range snapshot is not a contiguous parent-linked chain"
                .to_string(),
        });
    }
    Ok(Json(events))
}

#[derive(Debug, Deserialize)]
struct ChunksQuery {
    ledger: u32,
    offset: String,
}

/// Max chunks one `/internal/chunks` request may span. Sized above the gateway's request sizes —
/// the relay verifies bodies in 8-chunk fetches and the data service acquires extents of up to
/// 16 MiB (64 chunks) — because a conforming consumer must never see a capped response: it would
/// misread the shortfall as the node lacking the data.
const MAX_CHUNK_SPAN: u64 = 64;

/// One chunk of `GET /internal/chunks`, unpacked. `bytes` and `proof` serialise as JSON integer
/// arrays (plain `Vec<u8>`), NOT the node's usual `Base64` strings — the gateway decodes them as
/// `Vec<u8>`. `proof` is the chunk's `data_path`: a data tree v2 chunk proof, which gateway
/// consumers check with `verify_chunk` against the commitment of the transaction's data tree root
/// (JSON `dataRoot`) and `data_size`.
#[derive(Debug, Serialize)]
struct ChunkRead {
    ledger_id: u32,
    offset: u64,
    bytes: Vec<u8>,
    proof: Vec<u8>,
}

/// Parses the `offset=from-to` query form into an inclusive span.
fn parse_offset_span(s: &str) -> Option<(u64, u64)> {
    let (from, to) = s.split_once('-')?;
    let from: u64 = from.parse().ok()?;
    let to: u64 = to.parse().ok()?;
    (from <= to).then_some((from, to))
}

/// `GET /internal/chunks?ledger=&offset=from-to` — the stored chunks of one inclusive
/// absolute-ledger-offset span, unpacked. Chunks the node does not hold are omitted rather than
/// erred: the gateway reads a shortfall as "this node lacks the range" and fails over to another
/// node, so absence must stay distinguishable from a malformed request (which 400s).
async fn chunks_range(
    state: web::Data<ApiState>,
    query: Query<ChunksQuery>,
) -> Result<Json<Vec<ChunkRead>>, ApiError> {
    // A follower reads 400 as "bad request" and anything else as "ask another
    // node", so an unknown ledger is not a 404 here.
    let ledger =
        DataLedger::try_from(query.ledger).map_err(|_| ApiError::InvalidQueryParameter {
            name: "ledger",
            err: "unknown data ledger".to_owned(),
        })?;
    let Some((from, to)) = parse_offset_span(&query.offset) else {
        return Err(ApiError::InvalidQueryParameter {
            name: "offset",
            err: format!(
                "offset span {:?} is malformed: expected from-to with from <= to",
                query.offset
            ),
        });
    };
    if to - from >= MAX_CHUNK_SPAN {
        return Err(ApiError::RangeTooLarge {
            limit: MAX_CHUNK_SPAN,
            err: format!("chunk span {from}-{to} exceeds the maximum of {MAX_CHUNK_SPAN} chunks"),
        });
    }
    // Unpacking recomputes packing entropy per chunk (CPU-bound, millions of hash rounds at
    // mainnet packing strength), so the read loop has its own small group
    // and cannot take the permits of plain reads.
    let provider = Arc::clone(&state.chunk_provider);
    let ledger_id = query.ledger;
    let chunks = state
        .blocking_pools
        .unpack
        .run(move || {
            provider.get_unpacked_chunks_by_ledger_span(
                ledger,
                LedgerChunkOffset::from(from),
                LedgerChunkOffset::from(to),
            )
        })
        .await?
        .map_err(|e| ApiError::Internal { err: e.to_string() })?;
    let out = chunks
        .into_iter()
        .map(|(offset, unpacked)| ChunkRead {
            ledger_id,
            offset: *offset,
            bytes: unpacked.bytes.0,
            proof: unpacked.data_path.0,
        })
        .collect();
    Ok(Json(out))
}

/// One stable canonical window. The tree guard is dropped before the database read.
/// In-tree blocks and migrated blocks are merged by height, so a missing index row
/// does not shift the later events.
async fn snapshot_canonical_events(
    state: &ApiState,
    from_height: u64,
    to_height: u64,
) -> Result<Vec<BlockEvent>, ApiError> {
    let chunk_size = state.config.consensus.chunk_size;
    for _ in 0..CANONICAL_SNAPSHOT_ATTEMPTS {
        let (ids, entries) = {
            let tree = state.block_tree.read();
            (
                tree.canonical_ids(),
                tree.canonical_range(from_height, to_height),
            )
        };
        let in_tree_heights: BTreeSet<u64> = entries.iter().map(BlockTreeEntry::height).collect();
        let database = state.db.clone();
        let migrated = state
            .blocking_pools
            .database
            .run(move || {
                database.view_eyre(|tx| {
                    let mut migrated = BTreeMap::new();
                    for height in from_height..=to_height {
                        if in_tree_heights.contains(&height) {
                            continue;
                        }
                        let Some(block_hash) =
                            irys_database::block_index_hash_by_height(tx, height)?
                        else {
                            continue;
                        };
                        let Some(header) =
                            irys_database::block_header_by_hash(tx, &block_hash, false)?
                        else {
                            return Err(eyre::eyre!(
                                "canonical range snapshot block {block_hash} at height {height} is unavailable"
                            ));
                        };
                        // One read resolves every ledger. A missing header fails the read: a dropped
                        // transaction would shift tx_start_offset for every later transaction.
                        let mut resolve_err: Option<eyre::Report> = None;
                        let event = BlockEvent::from_header_and_txs(
                            &header,
                            |ledger| {
                                match irys_database::block_ledger_tx_headers(tx, &header, ledger) {
                                    Ok(txs) => txs,
                                    Err(error) => {
                                        resolve_err.get_or_insert(error);
                                        Vec::new()
                                    }
                                }
                            },
                            chunk_size,
                        );
                        if let Some(error) = resolve_err {
                            return Err(error);
                        }
                        migrated.insert(height, event);
                    }
                    Ok(migrated)
                })
            })
            .await?
            .map_err(|error| ApiError::Internal {
                err: format!("canonical range snapshot failed: {error:#}"),
            })?;
        if state.block_tree.read().canonical_ids() != ids {
            continue;
        }
        let mut events = BTreeMap::new();
        for entry in entries {
            events.insert(
                entry.height(),
                BlockEvent::from_sealed(entry.sealed_block(), chunk_size),
            );
        }
        events.extend(migrated);
        return Ok(events.into_values().collect());
    }
    Err(ApiError::Internal {
        err: "canonical chain changed repeatedly while snapshotting block range".to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::parse_offset_span;

    #[test]
    fn offset_span_parses_inclusive_bounds() {
        assert_eq!(parse_offset_span("0-0"), Some((0, 0)));
        assert_eq!(parse_offset_span("3-11"), Some((3, 11)));
    }

    #[test]
    fn offset_span_rejects_malformed_or_inverted() {
        for bad in ["", "5", "-", "a-b", "1-2-3", "-4", "4-", "9-3"] {
            assert_eq!(parse_offset_span(bad), None, "{bad:?}");
        }
    }
}
