use crate::ApiState;
use crate::error::ApiError;
use crate::extract::Path;
pub use crate::routes::block_selector::BlockSelector as BlockParam;
use actix_web::{HttpRequest, HttpResponse, http::header, web};
use irys_database::{
    block_header_by_hash, block_index_hash_by_height, block_index_item_by_height,
    block_index_latest_height, db::IrysDatabaseExt as _,
};
use irys_types::{CombinedBlockHeader, ExecutionHeader, H256};
use reth::{providers::BlockReader as _, revm::primitives::alloy_primitives::TxHash};
use serde::Deserialize;
use std::str::FromStr as _;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
#[derive(utoipa::IntoParams)]
pub struct BlockPath {
    block: String,
}

#[utoipa::path(
    get,
    path = "/v1/blocks/{block}/full",
    params(BlockPath),
    operation_id = "getBlockFull",
    summary = "Block header with proof",
    description = "A block header with the proof-of-access chunk.",
    responses(
        (status = 200, description = "Block header with proof.", body = irys_types::CombinedBlockHeader),
        (status = 304, description = "`If-None-Match` names the current `ETag`. Only a migrated block read by hash has one."),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 501, description = "Problem (`NOT_IMPLEMENTED`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_block_with_poa(
    request: HttpRequest,
    state: web::Data<ApiState>,
    path: Path<BlockPath>,
) -> Result<HttpResponse, ApiError> {
    get_block(request, state, path, true).await
}

#[utoipa::path(
    get,
    path = "/v1/blocks/{block}",
    params(BlockPath),
    operation_id = "getBlock",
    summary = "Block header",
    description = "A block header. `poa.chunk` is null.",
    responses(
        (status = 200, description = "Block header.", body = irys_types::CombinedBlockHeader),
        (status = 304, description = "`If-None-Match` names the current `ETag`. Only a migrated block read by hash has one."),
        (status = 400, description = "Problem (`INVALID_PATH_PARAMETER`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 404, description = "Problem (`NOT_FOUND`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 415, description = "Problem (`UNSUPPORTED_MEDIA_TYPE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 500, description = "Problem (`INTERNAL`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 501, description = "Problem (`NOT_IMPLEMENTED`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json"),
        (status = 503, description = "Problem (`UNAVAILABLE`).", body = irys_api_routes::problem::Problem<irys_api_routes::problem::NodeCode>, content_type = "application/problem+json", headers(("Retry-After" = String, description = "Seconds to wait before the next try.")))
    )
)]
pub async fn get_block_without_poa(
    request: HttpRequest,
    state: web::Data<ApiState>,
    path: Path<BlockPath>,
) -> Result<HttpResponse, ApiError> {
    get_block(request, state, path, false).await
}

pub async fn get_block(
    request: HttpRequest,
    state: web::Data<ApiState>,
    path: Path<BlockPath>,
    with_poa: bool,
) -> Result<HttpResponse, ApiError> {
    let tag_param =
        BlockParam::from_str(&path.block).map_err(|_| ApiError::InvalidPathParameter {
            name: "block",
            err: path.block.clone(),
        })?;

    let cache_by_hash = matches!(tag_param, BlockParam::Hash(_));
    let (mut irys_header, migrated) = match tag_param {
        BlockParam::Latest => (
            state
                .block_tree
                .read()
                .canonical_tip()
                .ok_or(ApiError::EmptyCanonicalChain)?
                .header()
                .as_ref()
                .clone(),
            false,
        ),
        BlockParam::Earliest => resolve_block_height(&state, 0, &path.block, with_poa).await?,
        BlockParam::Height(height) => {
            resolve_block_height(&state, height, &path.block, with_poa).await?
        }
        BlockParam::Pending | BlockParam::Safe | BlockParam::Finalized => {
            return Err(ApiError::NotImplemented {
                feature: format!("Block tag '{tag_param}' is not yet supported"),
            });
        }
        BlockParam::Hash(hash) => resolve_block_hash(&state, hash, with_poa).await?,
    };
    if !with_poa {
        irys_header.poa.chunk = None;
    }
    let etag = migrated_block_etag(cache_by_hash, migrated, irys_header.block_hash);
    if let Some(etag) = etag.as_deref()
        && if_none_match(&request, etag)
    {
        return Ok(immutable_response(HttpResponse::NotModified(), etag).finish());
    }

    let provider = state.reth_provider.provider.clone();
    let evm_block_hash = irys_header.evm_block_hash;
    let reth_block = state
        .blocking_pools
        .state
        .run(move || provider.block_by_hash(evm_block_hash))
        .await?
        .map_err(|error| ApiError::Internal {
            err: format!("execution block lookup failed: {error}"),
        })?
        .ok_or_else(|| ApiError::Internal {
            err: "execution block is missing".to_owned(),
        })?;

    let exec_txs = reth_block
        .body
        .transactions
        .iter()
        .map(|tx| *tx.hash())
        .collect::<Vec<TxHash>>();
    let body = CombinedBlockHeader {
        irys: irys_header,
        execution: ExecutionHeader {
            header: reth_block.header,
            transactions: exec_txs,
        },
    };
    let mut response = HttpResponse::Ok();
    if let Some(etag) = etag.as_deref() {
        response = immutable_response(response, etag);
    }
    Ok(response.json(body))
}

async fn resolve_block_height(
    state: &web::Data<ApiState>,
    height: u64,
    received: &str,
    with_poa: bool,
) -> Result<(irys_types::IrysBlockHeader, bool), ApiError> {
    if let Some(entry) = state.block_tree.read().canonical_entry_at_height(height) {
        return Ok((entry.header().as_ref().clone(), false));
    }
    let database = state.db.clone();
    let header = state
        .blocking_pools
        .database
        .run(move || {
            database.view_eyre(|tx| {
                if block_index_latest_height(tx)?.is_none_or(|latest| height > latest) {
                    return Ok(None);
                }
                let item = block_index_item_by_height(tx, &height)?;
                block_header_by_hash(tx, &item.block_hash, with_poa)
            })
        })
        .await?
        .map_err(|error| ApiError::Internal {
            err: format!("failed to read block at height {height}: {error:#}"),
        })?
        .ok_or(ApiError::ErrNoId {
            id: received.to_owned(),
            err: String::from("Invalid block height"),
        })?;
    Ok((header, true))
}

async fn resolve_block_hash(
    state: &web::Data<ApiState>,
    block_hash: H256,
    with_poa: bool,
) -> Result<(irys_types::IrysBlockHeader, bool), ApiError> {
    if let Some(header) = state.block_tree.read().get_block(&block_hash).cloned() {
        return Ok((header, false));
    }
    let database = state.db.clone();
    // A database hit is cached only when this hash is the index entry at its height.
    // A non-canonical header at the same height must stay no-store.
    let found = state
        .blocking_pools
        .database
        .run(move || {
            database.view_eyre(|tx| {
                let Some(header) = block_header_by_hash(tx, &block_hash, with_poa)? else {
                    return Ok(None);
                };
                let indexed = block_index_hash_by_height(tx, header.height)?;
                Ok(Some((header, indexed == Some(block_hash))))
            })
        })
        .await?
        .map_err(|error| ApiError::Internal {
            err: format!("failed to read block {block_hash}: {error:#}"),
        })?
        .ok_or_else(|| ApiError::ErrNoId {
            id: block_hash.to_string(),
            err: "block hash not found".to_owned(),
        })?;
    Ok(found)
}

const MIGRATED_BLOCK_CACHE_CONTROL: &str = "public, max-age=31536000, immutable";

/// Strong ETag for a migrated block fetched by hash. Anything else is uncacheable.
fn migrated_block_etag(by_hash: bool, migrated: bool, block_hash: H256) -> Option<String> {
    (by_hash && migrated).then(|| format!("\"{block_hash}\""))
}

fn if_none_match(request: &HttpRequest, etag: &str) -> bool {
    request
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| {
            value.split(',').map(str::trim).any(|candidate| {
                candidate == "*" || candidate == etag || candidate.strip_prefix("W/") == Some(etag)
            })
        })
}

fn immutable_response(
    mut response: actix_web::HttpResponseBuilder,
    etag: &str,
) -> actix_web::HttpResponseBuilder {
    response
        .insert_header((header::CACHE_CONTROL, MIGRATED_BLOCK_CACHE_CONTROL))
        .insert_header((header::ETAG, etag));
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use actix_web::test::TestRequest;

    #[test]
    fn only_a_migrated_block_fetched_by_hash_is_cached() {
        let hash = H256::repeat_byte(7);
        let etag = migrated_block_etag(true, true, hash).expect("migrated hash has an etag");
        assert_eq!(etag, format!("\"{hash}\""));
        assert!(!etag.starts_with("W/"));
        assert_eq!(
            MIGRATED_BLOCK_CACHE_CONTROL,
            "public, max-age=31536000, immutable"
        );
        assert!(migrated_block_etag(true, false, hash).is_none());
        assert!(migrated_block_etag(false, true, hash).is_none());
    }

    #[test]
    fn if_none_match_accepts_the_strong_tag_a_weak_tag_and_star() {
        let etag = "\"abc\"";
        let matches = |value: &str| {
            let request = TestRequest::default()
                .insert_header((header::IF_NONE_MATCH, value))
                .to_http_request();
            if_none_match(&request, etag)
        };
        assert!(matches(etag));
        assert!(matches("*"));
        assert!(matches("W/\"abc\", \"other\""));
        assert!(!matches("\"other\""));
    }
}

// #[cfg(test)]
// mod tests {
//     use crate::routes;

//     use super::*;
//     use actix::{Actor, SystemRegistry, SystemService as _};
//     use actix_web::{middleware::Logger, test, App, Error};
//     use awc::http::StatusCode;
//     use base58::ToBase58;
//     use database::open_or_create_db;
//     use irys_actors::mempool_service::MempoolService;
//     use irys_database::tables::ConsensusTables;
//     use irys_storage::ChunkProvider;
//     use irys_types::{app_state::DatabaseProvider, irys::IrysSigner, StorageConfig};
//     use log::{error, info};
//     use reth::tasks::TaskManager;
//     use std::sync::Arc;
//     use tempfile::tempdir;

//     #[ignore = "broken due to reth provider/block tree dependency"]
//     #[tokio::test]
//     async fn test_get_block() -> eyre::Result<()> {
//         //std::env::set_var("RUST_LOG", "debug");
//         let _ = env_logger::try_init();

//         //let path = get_data_dir();
//         let path = tempdir().unwrap();
//         let db = open_or_create_db(path, ConsensusTables::ALL, None).unwrap();
//         let blk = IrysBlockHeader::default();

//         let res =
//             db.update(|tx| -> eyre::Result<()> { database::insert_block_header(tx, &blk) })?;
//         res.unwrap();

//         match db.view_eyre(|tx| database::block_header_by_hash(tx, &blk.block_hash))? {
//             None => error!("block not found, test db error!"),
//             Some(blk_get) => {
//                 info!("block found!");
//                 assert_eq!(blk, blk_get, "retrieved another block");
//             }
//         };

//         let db_arc = Arc::new(db);
//         let task_manager = TaskManager::current();
//         let storage_config = StorageConfig::default();

//         let mempool_service = MempoolService::new(
//             irys_database::DatabaseProvider(db_arc.clone()),
//             task_manager.executor(),
//             IrysSigner::random_signer(),
//             storage_config.clone(),
//             Arc::new(Vec::new()).to_vec(),
//         );
//         SystemRegistry::set(mempool_service.start());
//         let mempool_addr = MempoolService::from_registry();
//         let chunk_provider = ChunkProvider::new(
//             storage_config.clone(),
//             Arc::new(Vec::new()).to_vec(),
//             DatabaseProvider(db_arc.clone()),
//         );

//         let app_state = ApiState {
//             reth_provider: None,
//             reth_http_url: None,
//             block_index: None,
//             block_tree: None,
//             db: DatabaseProvider(db_arc.clone()),
//             mempool: mempool_addr,
//             chunk_provider: Arc::new(chunk_provider),
//         };

//         let app = test::init_service(
//             App::new()
//                 .wrap(Logger::default())
//                 .app_data(web::Data::new(app_state))
//                 .service(routes()),
//         )
//         .await;

//         let blk_hash: String = blk.block_hash.as_bytes().to_base58();
//         let req = test::TestRequest::get()
//             .uri(&format!("/v1/block/{}", &blk_hash))
//             .to_request();

//         let resp = test::call_service(&app, req).await;
//         assert_eq!(resp.status(), StatusCode::OK);
//         let result: IrysBlockHeader = test::read_body_json(resp).await;
//         assert_eq!(blk, result);
//         Ok(())
//     }

//     #[ignore = "broken due to reth provider/block tree dependency"]
//     #[tokio::test]
//     async fn test_get_non_existent_block() -> Result<(), Error> {
//         let path = tempdir().unwrap();
//         let db = open_or_create_db(path, ConsensusTables::ALL, None).unwrap();
//         let blk = IrysBlockHeader::default();

//         let db_arc = Arc::new(db);

//         let task_manager = TaskManager::current();
//         let storage_config = StorageConfig::default();

//         let mempool_service = MempoolService::new(
//             irys_database::DatabaseProvider(db_arc.clone()),
//             task_manager.executor(),
//             IrysSigner::random_signer(),
//             storage_config.clone(),
//             Arc::new(Vec::new()).to_vec(),
//         );
//         SystemRegistry::set(mempool_service.start());
//         let mempool_addr = MempoolService::from_registry();
//         let chunk_provider = ChunkProvider::new(
//             storage_config.clone(),
//             Arc::new(Vec::new()).to_vec(),
//             DatabaseProvider(db_arc.clone()),
//         );

//         let app_state = ApiState {
//             reth_provider: None,
//             reth_http_url: None,
//             block_index: None,
//             block_tree: None,
//             db: DatabaseProvider(db_arc.clone()),
//             mempool: mempool_addr,
//             chunk_provider: Arc::new(chunk_provider),
//         };

//         let app = test::init_service(
//             App::new()
//                 .app_data(web::Data::new(app_state))
//                 .service(routes()),
//         )
//         .await;

//         let id: String = blk.block_hash.as_bytes().to_base58();
//         let req = test::TestRequest::get()
//             .uri(&format!("/v1/block/{}", &id))
//             .to_request();

//         let resp = test::call_service(&app, req).await;
//         assert_eq!(resp.status(), StatusCode::NOT_FOUND);
//         let result: ApiError = test::read_body_json(resp).await;
//         let blk_error = ApiError::ErrNoId {
//             id: blk.block_hash.to_string(),
//             err: String::from("block hash not found"),
//         };
//         assert_eq!(blk_error, result);
//         Ok(())
//     }
// }
