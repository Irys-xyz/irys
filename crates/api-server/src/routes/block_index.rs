use crate::{
    ApiState,
    error::ApiError,
    extract::{Json, Query},
    pagination::{decode_cursor, encode_cursor},
};
use actix_web::web;
use irys_types::{BlockIndexItem, BlockIndexQuery, H256, LedgerIndexItem, string_u64};
use serde::{Deserialize, Serialize};

const MAX_BLOCK_INDEX_QUERY_LIMIT: u32 = 1_000;
const DEFAULT_BLOCK_INDEX_QUERY_LIMIT: u32 = 100;
const BLOCK_CURSOR_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
#[derive(utoipa::ToSchema)]
pub enum BlockOrder {
    Asc,
    #[default]
    Desc,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
#[derive(utoipa::IntoParams)]
pub struct BlocksQuery {
    #[param(value_type = Option<irys_types::openapi::DecimalString>)]
    pub from_height: Option<u64>,
    #[serde(default)]
    pub order: BlockOrder,
    pub limit: Option<u32>,
    pub cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BlockCursor {
    version: u8,
    order: BlockOrder,
    from_height: Option<u64>,
    #[serde(with = "string_u64")]
    last_height: u64,
    last_hash: H256,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct BlockIndexEntry {
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub height: u64,
    pub block_hash: H256,
    pub num_ledgers: u8,
    pub ledgers: Vec<LedgerIndexEntry>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct LedgerIndexEntry {
    #[schema(value_type = irys_types::openapi::DecimalString)]
    #[serde(with = "string_u64")]
    pub total_chunks: u64,
    pub tx_root: H256,
    #[schema(value_type = irys_types::openapi::LedgerId)]
    pub ledger_id: u32,
}

impl BlockIndexEntry {
    fn from_domain(height: u64, item: BlockIndexItem) -> Self {
        Self {
            height,
            block_hash: item.block_hash,
            num_ledgers: item.num_ledgers,
            ledgers: item
                .ledgers
                .into_iter()
                .map(LedgerIndexEntry::from)
                .collect(),
        }
    }
}

impl From<LedgerIndexItem> for LedgerIndexEntry {
    fn from(item: LedgerIndexItem) -> Self {
        Self {
            total_chunks: item.total_chunks,
            tx_root: item.tx_root,
            ledger_id: item.ledger.into(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::ToSchema)]
pub struct BlocksPage {
    pub items: Vec<BlockIndexEntry>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[utoipa::path(
    get,
    path = "/v1/blocks",
    params(BlocksQuery),
    operation_id = "getBlocks",
    summary = "Block index page",
    description = "One page of the block index.",
    responses(
        (status = 200, description = "One page of block index entries.", body = BlocksPage),
        (status = 400, description = "Problem (`INVALID_QUERY_PARAMETER`, `UNKNOWN_FIELD`, `CURSOR_INVALID`, `CURSOR_EXPIRED`, `RANGE_TOO_LARGE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn blocks_route(
    state: web::Data<ApiState>,
    query: Query<BlocksQuery>,
) -> Result<Json<BlocksPage>, ApiError> {
    let query = query.into_inner();
    let limit = query
        .limit
        .unwrap_or(DEFAULT_BLOCK_INDEX_QUERY_LIMIT)
        .clamp(1, MAX_BLOCK_INDEX_QUERY_LIMIT);
    let block_index = state.block_index.inner();
    let page = state
        .blocking_pools
        .database
        .run(move || -> Result<_, ApiError> {
            let latest = block_index
                .try_latest_item()
                .map_err(|error| ApiError::Internal {
                    err: format!("failed to read latest block index item: {error:#}"),
                })?;
            let latest_height = latest.as_ref().map(|(height, _)| *height);
            build_page(&query, limit, latest, |height| {
                if latest_height.is_none_or(|latest| height > latest) {
                    return Ok(None);
                }
                block_index
                    .try_get_item(height)
                    .map(Some)
                    .map_err(|error| ApiError::Internal {
                        err: format!("failed to read block index height {height}: {error:#}"),
                    })
            })
        })
        .await??;
    Ok(Json(page))
}

fn build_page(
    query: &BlocksQuery,
    limit: u32,
    latest: Option<(u64, BlockIndexItem)>,
    mut item_at: impl FnMut(u64) -> Result<Option<BlockIndexItem>, ApiError>,
) -> Result<BlocksPage, ApiError> {
    let Some((latest_height, _)) = latest else {
        return Ok(BlocksPage {
            items: Vec::new(),
            next_cursor: None,
        });
    };

    let start = if let Some(cursor) = query.cursor.as_deref() {
        let cursor: BlockCursor = decode_cursor(cursor)?;
        if cursor.version != BLOCK_CURSOR_VERSION
            || cursor.order != query.order
            || cursor.from_height != query.from_height
        {
            return Err(ApiError::CursorInvalid {
                err: "cursor does not match the query".to_owned(),
            });
        }
        let current = item_at(cursor.last_height)?.ok_or_else(|| ApiError::CursorExpired {
            err: "cursor block is no longer indexed".to_owned(),
        })?;
        if current.block_hash != cursor.last_hash {
            return Err(ApiError::CursorExpired {
                err: "cursor block was replaced".to_owned(),
            });
        }
        match query.order {
            BlockOrder::Asc => cursor.last_height.checked_add(1),
            BlockOrder::Desc => cursor.last_height.checked_sub(1),
        }
    } else {
        match query.order {
            BlockOrder::Asc => Some(query.from_height.unwrap_or(0)),
            BlockOrder::Desc => Some(
                query
                    .from_height
                    .unwrap_or(latest_height)
                    .min(latest_height),
            ),
        }
    };

    let Some(mut height) = start else {
        return Ok(BlocksPage {
            items: Vec::new(),
            next_cursor: None,
        });
    };
    if query.order == BlockOrder::Asc && height > latest_height {
        return Ok(BlocksPage {
            items: Vec::new(),
            next_cursor: None,
        });
    }

    let capacity = usize::try_from(limit).map_err(|error| ApiError::Internal {
        err: format!("block page limit conversion failed: {error}"),
    })?;
    let mut items = Vec::with_capacity(capacity);
    while items.len() < capacity {
        let Some(item) = item_at(height)? else {
            break;
        };
        items.push(BlockIndexEntry::from_domain(height, item));
        let next = match query.order {
            BlockOrder::Asc if height < latest_height => height.checked_add(1),
            BlockOrder::Desc => height.checked_sub(1),
            BlockOrder::Asc => None,
        };
        let Some(next) = next else {
            break;
        };
        height = next;
    }

    let next_height = items.last().and_then(|last| match query.order {
        BlockOrder::Asc if last.height < latest_height => last.height.checked_add(1),
        BlockOrder::Desc => last.height.checked_sub(1),
        BlockOrder::Asc => None,
    });
    let has_more = match next_height {
        Some(height) => item_at(height)?.is_some(),
        None => false,
    };
    let next_cursor = if has_more {
        let last = items.last().ok_or_else(|| ApiError::Internal {
            err: "non-empty block page lost its last item".to_owned(),
        })?;
        Some(encode_cursor(&BlockCursor {
            version: BLOCK_CURSOR_VERSION,
            order: query.order,
            from_height: query.from_height,
            last_height: last.height,
            last_hash: last.block_hash,
        })?)
    } else {
        None
    };

    Ok(BlocksPage { items, next_cursor })
}

fn resolve_legacy_limit(limit: usize) -> Result<usize, ApiError> {
    let effective = if limit == 0 {
        usize::try_from(DEFAULT_BLOCK_INDEX_QUERY_LIMIT).unwrap_or(100)
    } else {
        limit
    };
    let maximum = usize::try_from(MAX_BLOCK_INDEX_QUERY_LIMIT).unwrap_or(1_000);
    if effective > maximum {
        return Err(ApiError::RangeTooLarge {
            err: format!("limit exceeds maximum allowed value of {maximum}"),
            limit: u64::from(MAX_BLOCK_INDEX_QUERY_LIMIT),
        });
    }
    Ok(effective)
}

pub(crate) async fn legacy_block_index_route(
    state: web::Data<ApiState>,
    query: Query<BlockIndexQuery>,
) -> Result<Json<Vec<BlockIndexItem>>, ApiError> {
    let limit = resolve_legacy_limit(query.limit)?;
    let block_index = state.block_index.inner();
    let items = state
        .blocking_pools
        .database
        .run(move || block_index.try_get_range(query.height as u64, limit))
        .await?
        .map_err(|error| ApiError::Internal {
            err: format!("failed to read legacy block index page: {error:#}"),
        })?;
    Ok(Json(items))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(height: u64) -> BlockIndexItem {
        BlockIndexItem {
            block_hash: H256::from_low_u64_be(height + 1),
            ..Default::default()
        }
    }

    fn page(
        query: &BlocksQuery,
        limit: u32,
        indexed: &[BlockIndexItem],
    ) -> Result<BlocksPage, ApiError> {
        let latest = indexed.last().cloned().map(|item| {
            let height = u64::try_from(indexed.len() - 1).expect("test index height");
            (height, item)
        });
        build_page(query, limit, latest, |height| {
            Ok(usize::try_from(height)
                .ok()
                .and_then(|height| indexed.get(height))
                .cloned())
        })
    }

    #[test]
    fn a_block_index_read_error_fails_the_page() {
        let indexed: Vec<_> = (0..3).map(item).collect();
        let latest = Some((2, indexed[2].clone()));
        let error = build_page(&BlocksQuery::default(), 10, latest, |_| {
            Err(ApiError::Internal {
                err: "block index read failed".to_owned(),
            })
        })
        .expect_err("a read error must fail the page");
        assert!(matches!(error, ApiError::Internal { .. }));
    }

    #[test]
    fn blocks_page_orders_and_bounds() {
        let indexed: Vec<_> = (0..5).map(item).collect();
        let desc = page(&BlocksQuery::default(), 2, &indexed).expect("desc page");
        assert_eq!(
            desc.items
                .iter()
                .map(|item| item.height)
                .collect::<Vec<_>>(),
            [4, 3]
        );
        assert!(desc.next_cursor.is_some());

        let asc = page(
            &BlocksQuery {
                from_height: Some(1),
                order: BlockOrder::Asc,
                ..Default::default()
            },
            10,
            &indexed,
        )
        .expect("asc page");
        assert_eq!(
            asc.items.iter().map(|item| item.height).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert!(asc.next_cursor.is_none());

        let past_end = page(
            &BlocksQuery {
                from_height: Some(9),
                order: BlockOrder::Asc,
                ..Default::default()
            },
            2,
            &indexed,
        )
        .expect("past end");
        assert!(past_end.items.is_empty());
    }

    #[test]
    fn cursor_expires_after_index_truncation() {
        let indexed: Vec<_> = (0..5).map(item).collect();
        let first = page(&BlocksQuery::default(), 2, &indexed).expect("first page");
        let query = BlocksQuery {
            cursor: first.next_cursor,
            ..Default::default()
        };
        let truncated = &indexed[..3];
        assert!(matches!(
            page(&query, 2, truncated),
            Err(ApiError::CursorExpired { .. })
        ));
    }
}
