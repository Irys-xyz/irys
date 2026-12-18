pub mod error;
pub mod metrics;
pub mod routes;

use actix_cors::Cors;
use actix_web::{
    App, HttpResponse, HttpServer,
    body::{EitherBody, MessageBody},
    dev::{HttpServiceFactory, Server, ServiceRequest, ServiceResponse},
    error::InternalError,
    http::header::CONTENT_ENCODING,
    middleware::{Next, from_fn},
    web::{self, JsonConfig, Redirect},
};
use irys_actors::{
    block_tree_service::BlockTreeLifecycleTimestamps,
    chunk_ingress_service::{ChunkIngressMessage, ChunkIngressState},
    mempool_guard::MempoolReadGuard,
    mempool_service::MempoolServiceMessage,
    pledge_provider::MempoolPledgeProvider,
};
use irys_database::DatabaseProvider;
use irys_domain::chain_sync_state::ChainSyncState;
use irys_domain::{
    BlockIndexReadGuard, BlockTreeReadGuard, ChunkProvider, PeerList, SupplyStateReadGuard,
};
use irys_reth_node_bridge::node::RethNodeProvider;
use irys_types::{Config, IrysAddress, PeerAddress, Traced};
use routes::{
    balance, block, block_index, block_tree, commitment, config, get_chunk, index, ledger, mempool,
    mining, peer_list, post_chunk, price, proxy::proxy, storage, tip, tx,
};
use std::{
    net::{SocketAddr, TcpListener},
    sync::Arc,
    time::Instant,
};
use tokio::sync::{Semaphore, mpsc::UnboundedSender};
use tracing::{info, warn};
use tracing_actix_web::TracingLogger;

use crate::routes::anchor;

/// API version prefix for all routes
pub const API_VERSION: &str = "v1";
/// Timeout for the embedded actix server's own graceful shutdown before workers are dropped.
const API_SERVER_SHUTDOWN_TIMEOUT_SECS: u64 = 2;

#[derive(Clone)]
pub struct ApiState {
    pub mempool_service: UnboundedSender<Traced<MempoolServiceMessage>>,
    pub chunk_ingress: UnboundedSender<Traced<ChunkIngressMessage>>,
    pub http_chunk_admission: Arc<Semaphore>,
    pub http_chunk_waiters: Arc<Semaphore>,
    pub tx_ingress_admission: Arc<Semaphore>,
    pub persisted_query_admission: Arc<Semaphore>,
    pub receipt_query_admission: Arc<Semaphore>,
    pub chunk_path_admission: Arc<Semaphore>,
    pub mempool_guard: MempoolReadGuard,
    pub chunk_provider: Arc<ChunkProvider>,
    pub peer_list: PeerList,
    pub db: DatabaseProvider,
    pub config: Config,
    // TODO: slim this down to what we actually use - beware the types!
    pub reth_provider: RethNodeProvider,
    pub reth_http_url: String,
    pub block_tree: BlockTreeReadGuard,
    pub block_index: BlockIndexReadGuard,
    pub supply_state: Option<SupplyStateReadGuard>,
    pub sync_state: ChainSyncState,
    pub mempool_pledge_provider: Arc<MempoolPledgeProvider>,
    pub chunk_ingress_state: ChunkIngressState,
    pub started_at: Instant,
    pub mining_address: IrysAddress,
    /// Shared with `BlockTreeService` so `/v1/tip` reads the same in-process
    /// canonical-advance / reorg timestamps the OTEL gauges record.
    pub block_tree_lifecycle: Arc<BlockTreeLifecycleTimestamps>,
    /// Shared handle to the block-stream producer; the `/internal` SSE handlers call
    /// `subscribe(from_seq)` on it.
    pub block_stream: Arc<irys_actors::block_stream_service::BlockStreamHandle>,
}

impl ApiState {
    pub fn get_known_peers(&self) -> Vec<PeerAddress> {
        self.peer_list.all_known_peers()
    }
}

/// `/` redirects to the info route of the highest API version. It is public, so
/// it has CORS like the routes in [`routes`].
fn root_redirect() -> impl HttpServiceFactory {
    // not a permanent redirect, so we can redirect to the highest API version
    web::resource("/")
        .wrap(Cors::permissive())
        .route(web::get().to(|| async { Redirect::to("/v1/info") }))
}

pub fn routes() -> impl HttpServiceFactory {
    // CORS covers only the public API; the unauthenticated `/internal/*` routes get none.
    web::scope(API_VERSION)
        .wrap(Cors::permissive())
        .route("/", web::get().to(index::info_route))
        .route("/ready", web::get().to(index::ready_route))
        .route(
            "/block/{block_tag}",
            web::get().to(block::get_block_without_poa),
        )
        .route(
            "/block/{block_tag}/full",
            web::get().to(block::get_block_with_poa),
        )
        .route(
            "/block-index",
            web::get().to(block_index::block_index_route),
        )
        .route(
            "/block-tree/forks",
            web::get().to(block_tree::get_block_tree_forks),
        )
        .route(
            "/commitment-tx",
            web::post().to(commitment::post_commitment_tx),
        )
        .route("/chunk", web::post().to(post_chunk::post_chunk))
        .route(
            "/chunk/data-commitment/{ledger_id}/{data_commitment}/{offset}",
            web::get().to(get_chunk::get_chunk_by_data_commitment_offset),
        )
        .route(
            "/chunk/ledger/{ledger_id}/{ledger_offset}",
            web::get().to(get_chunk::get_chunk_by_ledger_offset),
        )
        .route("/execution-rpc", web::to(proxy))
        .route("/info", web::get().to(index::info_route))
        .route("/tip", web::get().to(tip::tip_route))
        .route("/genesis", web::get().to(index::genesis_route))
        // TODO: need to fix serialization here
        .route("/network/config", web::get().to(config::get_config))
        .route("/peer-list", web::get().to(peer_list::peer_list_route))
        .route(
            "/network/peers",
            web::get().to(peer_list::network_peers_route),
        )
        .route(
            "/price/commitment/stake",
            web::get().to(price::get_stake_price),
        )
        .route(
            "/price/commitment/unstake",
            web::get().to(price::get_unstake_price),
        )
        .route(
            "/price/commitment/pledge/{user_address}",
            web::get().to(price::get_pledge_price),
        )
        .route(
            "/price/commitment/unpledge/{user_address}",
            web::get().to(price::get_unpledge_price),
        )
        .route("/price/{ledger}/{size}", web::get().to(price::get_price))
        .route("/tx", web::post().to(tx::post_tx))
        .route("/tx/{tx_id}", web::get().to(tx::get_transaction_api))
        .route("/tx/{tx_id}/receipt", web::get().to(tx::get_tx_receipt))
        .route("/tx/{tx_id}/status", web::get().to(tx::get_tx_status))
        .route(
            "/tx/{tx_id}/promotion-status",
            web::get().to(tx::get_tx_promotion_status),
        )
        .route(
            "/tx/{tx_id}/ingress-status",
            web::get().to(tx::get_tx_ingress_status),
        )
        .route(
            "/tx/{tx_id}/local/data-start-offset",
            web::get().to(tx::get_tx_local_start_offset),
        )
        .route("/anchor", web::get().to(anchor::anchor_route))
        .route("/balance/{address}", web::get().to(balance::get_balance))
        // Ledger endpoints
        .route(
            "/ledger/submit/{miner_address}/summary",
            web::get().to(ledger::get_submit_summary),
        )
        .route(
            "/ledger/publish/{miner_address}/summary",
            web::get().to(ledger::get_publish_summary),
        )
        .route(
            "/ledger/submit/{miner_address}/assignments",
            web::get().to(ledger::get_submit_assignments),
        )
        .route(
            "/ledger/publish/{miner_address}/assignments",
            web::get().to(ledger::get_publish_assignments),
        )
        .route(
            "/ledger/{miner_address}/assignments",
            web::get().to(ledger::get_all_assignments),
        )
        .route(
            "/ledger/{ledger_id}/offset/{ledger_offset}/tx",
            web::get().to(ledger::get_tx_by_ledger_offset),
        )
        .route(
            "/ledger/{ledger_id}/slot/{slot_index}/offset/{slot_offset}/tx",
            web::get().to(ledger::get_tx_by_slot_offset),
        )
        .route(
            "/ledger/{ledger_id}/txs",
            web::get().to(ledger::get_txs_by_ledger_offset_range),
        )
        .route(
            "/ledger/{ledger_id}/slot/{slot_index}/txs",
            web::get().to(ledger::get_txs_by_slot_offset_range),
        )
        // Epoch endpoints
        .route("/epoch/current", web::get().to(ledger::get_current_epoch))
        .route(
            "/epoch/current/partition-assignments",
            web::get().to(ledger::get_current_partition_assignments),
        )
        .route("/epoch/latest", web::get().to(ledger::get_epoch_latest))
        .route(
            "/epoch/latest/ledger/{ledger_id}",
            web::get().to(ledger::get_epoch_ledger_summary),
        )
        .route(
            "/epoch/latest/ledger/{ledger_id}/slot/{slot_number}",
            web::get().to(ledger::get_ledger_slot),
        )
        // Storage endpoints
        .route(
            "/storage/capacity",
            web::get().to(storage::capacity::get_capacity),
        )
        .route(
            storage::INTERVALS_ROUTE,
            web::get().to(storage::get_intervals),
        )
        .route(
            storage::COUNTS_ROUTE,
            web::get().to(storage::get_chunk_counts),
        )
        .route(
            storage::PARTITION_INTERVALS_ROUTE,
            web::get().to(storage::get_partition_intervals),
        )
        .route(
            storage::PERSISTED_ROUTE,
            web::post().to(storage::post_persisted),
        )
        .route(
            "/mempool/status",
            web::get().to(mempool::get_mempool_status),
        )
        .route("/mempool/txs", web::get().to(mempool::get_mempool_txs))
        // Mining endpoint
        .route("/mining/info", web::get().to(mining::get_mining_info))
        // Supply endpoint
        .route("/supply", web::get().to(routes::supply::supply))
}

pub fn run_server(app_state: ApiState, listener: TcpListener) -> Server {
    let port = listener.local_addr().expect("listener to work").port();
    let actix_workers = app_state.config.node_config.http.actix_workers.max(1);
    info!(
        custom.port = ?port,
        shutdown_timeout_s = API_SERVER_SHUTDOWN_TIMEOUT_SECS,
        actix_workers = ?actix_workers,
        "Starting API server"
    );
    // The `/internal/*` routes are unauthenticated; mount them only when the deployment opts in
    // (having network-restricted the HTTP bind to a trusted gateway), never by default.
    let expose_internal_api = app_state.config.node_config.http.expose_internal_api;
    let state = web::Data::new(app_state);
    let mut server = HttpServer::new(move || {
        let span = tracing::info_span!(target: "irys-api-http", "api_server");
        let _guard = span.enter();

        let awc_client = awc::Client::new();
        let app = App::new()
            .app_data(state.clone())
            .app_data(web::Data::new(awc_client))
            .app_data(
                JsonConfig::default()
                    .limit(1024 * 1024) // Set JSON payload limit to 1MB
                    .error_handler(|err, req| {
                        warn!("JSON decode error for req {} - {}", &req.path(), &err);
                        let error_message = format!("JSON decode/parse error: {}", err);
                        InternalError::from_response(
                            err,
                            HttpResponse::BadRequest().body(error_message),
                        )
                        .into()
                    }),
            )
            .service(root_redirect())
            .service(routes());
        let app = if expose_internal_api {
            app.service(routes::internal::internal_routes())
        } else {
            app
        };
        app.wrap(from_fn(reject_compressed_requests))
            .wrap(TracingLogger::default())
            .wrap(metrics::RequestMetrics)
    })
    .disable_signals()
    .shutdown_timeout(API_SERVER_SHUTDOWN_TIMEOUT_SECS);

    server = server.workers(actix_workers);

    server.listen(listener).unwrap().run()
}
// Adapted from /actix-web-4.9.0/src/server.rs create_listener
// This is required as we need to access the TcpListener directly to figure out what port we've been assigned
// if randomisation (requested port 0) is used.
pub fn create_listener(addr: SocketAddr) -> eyre::Result<TcpListener> {
    use socket2::{Domain, Protocol, Socket, Type};
    let backlog = 1024;
    let domain = Domain::for_address(addr);
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    // need this so application restarts can pick back up the same port without suffering from time-wait
    socket.set_reuse_address(true)?;
    socket.bind(&addr.into())?;
    // clamp backlog to max u32 that fits in i32 range
    let backlog = core::cmp::min(backlog, i32::MAX as u32) as i32;
    socket.listen(backlog)?;
    let listener = TcpListener::from(socket);
    Ok(listener)
}

//==============================================================================
// Tests
//------------------------------------------------------------------------------
// #[cfg(test)]
// #[tokio::test]
// async fn post_tx_and_chunks_golden_path() {
//     use irys_database::tables::ConsensusTables;
//     use reth::tasks::TaskManager;
//     use std::sync::Arc;

//     std::env::set_var("RUST_LOG", "trace");

//     use ::irys_database::{config::get_data_dir, open_or_create_db};
//     use actix::{Actor, SystemRegistry, SystemService as _};
//     use actix_web::{middleware::Logger, test};
//     use awc::http::StatusCode;
//     use irys_actors::mempool_service::MempoolService;
//     use irys_types::{irys::IrysSigner, Base64, StorageConfig, UnpackedChunk, MAX_CHUNK_SIZE};

//     use rand::Rng;

//     let path = get_data_dir();
//     let db = open_or_create_db(path, ConsensusTables::ALL, None).unwrap();
//     let arc_db = Arc::new(db);

//     let task_manager = TaskManager::current();
//     let storage_config = StorageConfig::default();

//     // TODO Fixup this test, maybe with some stubs
//     let mempool_service = MempoolService::new(
//         irys_database::DatabaseProvider(arc_db.clone()),
//         task_manager.executor(),
//         IrysSigner::random_signer(),
//         storage_config.clone(),
//         Arc::new(Vec::new()).to_vec(),
//     );
//     SystemRegistry::set(mempool_service.start());
//     let mempool_addr = MempoolService::from_registry();

//     let chunk_provider = ChunkProvider::new(
//         storage_config.clone(),
//         Arc::new(Vec::new()).to_vec(),
//         DatabaseProvider(arc_db.clone()),
//     );

//     let app_state = ApiState {
//         db: DatabaseProvider(arc_db.clone()),
//         mempool: mempool_addr,
//         chunk_provider: Arc::new(chunk_provider),
//         reth_provider: None,
//         reth_http_url: None,
//         block_tree: None,
//         block_index: None,
//     };

//     // Initialize the app
//     let app = test::init_service(
//         App::new()
//             .app_data(JsonConfig::default().limit(1024 * 1024)) // 1MB limit
//             .app_data(web::Data::new(app_state))
//             .wrap(Logger::default())
//             .service(routes()),
//     )
//     .await;

//     // Create 2.5 chunks worth of data *  fill the data with random bytes
//     let data_size = (MAX_CHUNK_SIZE as f64 * 2.5).round() as usize;
//     let mut data_bytes = vec![0_u8; data_size];
//     rand::thread_rng().fill(&mut data_bytes[..]);

//     // Create a new Irys API instance & a signed transaction
//     let irys = IrysSigner::random_signer();
//     let tx = irys.create_transaction(data_bytes.clone(), None).unwrap();
//     let tx = irys.sign_transaction(tx).unwrap();

//     // Make a POST request with JSON payload
//     let req = test::TestRequest::post()
//         .uri("/v1/tx")
//         .set_json(&tx.header)
//         .to_request();

//     println!("{}", serde_json::to_string_pretty(&tx.header).unwrap());

//     // Call the service
//     let resp = test::call_service(&app, req).await;
//     assert_eq!(resp.status(), StatusCode::OK);

//     // Loop though each of the transaction chunks
//     for (tx_chunk_offset, chunk_node) in tx.chunks.iter().enumerate() {
//         let data_root = tx.header.data_root;
//         let data_size = tx.header.data_size;
//         let min = chunk_node.min_byte_range;
//         let max = chunk_node.max_byte_range;
//         let data_path = Base64(tx.proofs[tx_chunk_offset].proof.to_vec());

//         let chunk = UnpackedChunk {
//             data_root,
//             data_size,
//             data_path,
//             bytes: Base64(data_bytes[min..max].to_vec()),
//             tx_offset: tx_chunk_offset.try_into().expect("Value exceeds u32::MAX"),
//         };

//         // Make a POST request with JSON payload
//         let req = test::TestRequest::post()
//             .uri("/v1/chunk")
//             .set_json(&chunk)
//             .to_request();

//         let resp = test::call_service(&app, req).await;
//         // println!("{:#?}", resp.into_body());
//         assert_eq!(resp.status(), StatusCode::OK);
//     }
// }

/// Rejects HTTP requests that declare any non-`identity` `Content-Encoding`.
///
/// Actix's `Json` extractor passes the payload through `Decompress::from_headers`
/// before enforcing `JsonConfig::limit`, inflating compressed chunks into an
/// unbounded buffer (allowing a tiny brotli/gzip payload to allocate gigabytes).
/// Rejecting compressed request bodies here stops decompression before any
/// extractor polls the body.
pub async fn reject_compressed_requests(
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<EitherBody<impl MessageBody>>, actix_web::Error> {
    let has_unsupported_encoding = req.headers().get_all(CONTENT_ENCODING).any(|val| {
        val.to_str()
            .map(|s| !s.trim().eq_ignore_ascii_case("identity"))
            .unwrap_or(true)
    });
    if has_unsupported_encoding {
        let resp = HttpResponse::UnsupportedMediaType()
            .body("Compressed request bodies (Content-Encoding) are not supported");
        return Ok(req.into_response(resp).map_into_right_body());
    }
    Ok(next.call(req).await?.map_into_left_body())
}

#[cfg(test)]
mod cors_tests {
    use super::*;
    use actix_web::{http::header, test};

    async fn origin_header_for(path: &str) -> Option<String> {
        let app = test::init_service(
            App::new()
                .service(root_redirect())
                .service(routes())
                .service(routes::internal::internal_routes()),
        )
        .await;
        let req = test::TestRequest::default()
            .method(actix_web::http::Method::OPTIONS)
            .uri(path)
            .insert_header((header::ORIGIN, "http://example.com"))
            .insert_header((header::ACCESS_CONTROL_REQUEST_METHOD, "GET"))
            .to_request();
        let resp = test::call_service(&app, req).await;
        resp.headers()
            .get(header::ACCESS_CONTROL_ALLOW_ORIGIN)
            .map(|value| value.to_str().unwrap().to_owned())
    }

    #[actix_web::test]
    async fn public_routes_allow_cross_origin() {
        assert!(origin_header_for("/v1/info").await.is_some());
    }

    #[actix_web::test]
    async fn root_redirect_allows_cross_origin() {
        assert!(origin_header_for("/").await.is_some());
    }

    #[actix_web::test]
    async fn internal_routes_do_not_allow_cross_origin() {
        assert_eq!(origin_header_for("/internal/blocks").await, None);
    }

    #[actix_web::test]
    async fn compressed_request_bodies_are_rejected_before_json_extraction() {
        use actix_web::http::StatusCode;

        let app = test::init_service(
            App::new()
                .app_data(JsonConfig::default().limit(1024))
                .wrap(from_fn(reject_compressed_requests))
                .route(
                    "/echo",
                    web::post().to(|body: web::Json<serde_json::Value>| async move {
                        HttpResponse::Ok().json(body.into_inner())
                    }),
                ),
        )
        .await;

        for encoding in ["br", "BR", "gzip", "deflate", "zstd", "identity, br"] {
            let req = test::TestRequest::post()
                .uri("/echo")
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .insert_header((header::CONTENT_ENCODING, encoding))
                .set_payload(vec![0_u8; 32])
                .to_request();
            let resp = test::call_service(&app, req).await;
            assert_eq!(
                resp.status(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "encoding {encoding:?} must be rejected with 415 before decompression"
            );
        }

        // Plain and explicit `identity` requests pass through normally.
        for maybe_encoding in [None, Some("identity"), Some(" IDENTITY ")] {
            let mut builder = test::TestRequest::post()
                .uri("/echo")
                .insert_header((header::CONTENT_TYPE, "application/json"));
            if let Some(enc) = maybe_encoding {
                builder = builder.insert_header((header::CONTENT_ENCODING, enc));
            }
            let req = builder.set_payload(r#"{"ok":true}"#).to_request();
            let resp = test::call_service(&app, req).await;
            assert_eq!(resp.status(), StatusCode::OK);
        }
    }
}
