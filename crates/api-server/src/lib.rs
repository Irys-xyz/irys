pub mod blocking;
pub mod conventions;
pub mod error;
pub mod extract;
pub mod metrics;
pub mod openapi;
pub mod pagination;
pub mod registration;
pub mod routes;

use actix_cors::Cors;
use actix_web::{
    App, HttpResponse, HttpServer,
    body::{EitherBody, MessageBody},
    dev::{HttpServiceFactory, Server, ServiceRequest, ServiceResponse},
    guard,
    http::header::CONTENT_ENCODING,
    middleware::{Next, from_fn},
    web::{self, Redirect},
};
use irys_actors::{
    block_tree_service::BlockTreeLifecycleTimestamps,
    chunk_ingress_service::{ChunkIngressMessage, ChunkIngressState},
    mempool_guard::MempoolReadGuard,
    mempool_service::MempoolServiceMessage,
    pledge_provider::MempoolPledgeProvider,
};
use irys_api_routes::{Method, PublicRoute};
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
use tracing::info;
use tracing_actix_web::TracingLogger;

use crate::blocking::BlockingPools;
use crate::registration::register;
use crate::routes::anchor;

#[derive(Clone)]
pub struct ApiCache {
    pub genesis_supply: Result<irys_types::U256, Arc<str>>,
    pub consensus_config_hash: irys_types::H256,
    pub network_config_body: Result<web::Bytes, Arc<str>>,
}

impl ApiCache {
    pub fn new(config: &Config) -> Self {
        let genesis_supply =
            config
                .consensus
                .reth
                .alloc()
                .map_or(Ok(irys_types::U256::zero()), |alloc| {
                    alloc
                        .values()
                        .try_fold(irys_types::U256::zero(), |sum, account| {
                            sum.checked_add(irys_types::U256::from_le_bytes(
                                account.balance.to_le_bytes(),
                            ))
                            .ok_or_else(|| Arc::<str>::from("genesis supply overflow"))
                        })
                });
        let network_config_body =
            serde_json::to_vec(&irys_types::canonical::Canonical(config.consensus.clone()))
                .map(web::Bytes::from)
                .map_err(|error| Arc::<str>::from(error.to_string()));
        Self {
            genesis_supply,
            consensus_config_hash: config.consensus.keccak256_hash(),
            network_config_body,
        }
    }
}

/// API version prefix for all routes
pub const API_VERSION: &str = "v1";
/// Timeout for the embedded actix server's own graceful shutdown before workers are dropped.
const API_SERVER_SHUTDOWN_TIMEOUT_SECS: u64 = 2;
pub(crate) const TRANSACTION_BODY_LIMIT: usize = 4 * 1024;
pub(crate) const CHUNK_BODY_LIMIT: usize = 1024 * 1024;

#[derive(Clone)]
pub struct ApiState {
    pub mempool_service: UnboundedSender<Traced<MempoolServiceMessage>>,
    pub chunk_ingress: UnboundedSender<Traced<ChunkIngressMessage>>,
    pub http_chunk_admission: Arc<Semaphore>,
    pub http_chunk_waiters: Arc<Semaphore>,
    pub tx_ingress_admission: Arc<Semaphore>,
    pub persisted_query_admission: Arc<Semaphore>,
    pub blocking_pools: BlockingPools,
    pub execution_rpc_admission: Arc<Semaphore>,
    pub cache: Arc<ApiCache>,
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
    register(PublicRoute::Index)
        .on(Method::Get, || async { Redirect::to("/v1/info") })
        .finish()
        .wrap(from_fn(reject_compressed_requests))
        .wrap(public_cors())
}

fn public_cors() -> Cors {
    Cors::permissive().expose_headers(["Deprecation", "ETag", "Retry-After", "traceparent"])
}

pub fn routes() -> impl HttpServiceFactory {
    // CORS covers only the public API; the unauthenticated `/internal/*` routes get none.
    web::scope("")
        .guard(guard::fn_guard(|context| {
            !context.head().uri.path().starts_with("/internal/")
        }))
        .configure(conventions::configure)
        .wrap(from_fn(reject_compressed_requests))
        .wrap(public_cors())
        .service(
            register(PublicRoute::InfoRoot)
                .on(Method::Get, index::info_route)
                .finish(),
        )
        .service(
            register(PublicRoute::Health)
                .on(Method::Get, index::health_route)
                .finish(),
        )
        .service(
            register(PublicRoute::Readyz)
                .on(Method::Get, index::readyz_route)
                .finish(),
        )
        .service(
            register(PublicRoute::Block)
                .on(Method::Get, block::get_block_without_poa)
                .finish(),
        )
        .service(
            register(PublicRoute::BlockFull)
                .on(Method::Get, block::get_block_with_poa)
                .finish(),
        )
        .service(
            register(PublicRoute::Blocks)
                .on(Method::Get, block_index::blocks_route)
                .finish(),
        )
        .service(
            register(PublicRoute::BlockTreeForks)
                .on(Method::Get, block_tree::get_block_tree_forks)
                .finish(),
        )
        .service(
            register(PublicRoute::CommitmentTx)
                .on(Method::Post, commitment::post_commitment_tx)
                .app_data(crate::extract::JsonBodyConfig::default().limit(TRANSACTION_BODY_LIMIT))
                .finish(),
        )
        .service(
            register(PublicRoute::Chunk)
                .on(Method::Post, post_chunk::post_chunk)
                .app_data(crate::extract::JsonBodyConfig::default().limit(CHUNK_BODY_LIMIT))
                .finish(),
        )
        .service(
            register(PublicRoute::ChunkByDataCommitmentOffset)
                .on(Method::Get, get_chunk::get_chunk_by_data_commitment_offset)
                .finish(),
        )
        .service(
            register(PublicRoute::ChunkByLedgerOffset)
                .on(Method::Get, get_chunk::get_chunk_by_ledger_offset)
                .finish(),
        )
        .service(
            register(PublicRoute::ExecutionRpc)
                .on(Method::Post, proxy)
                .finish(),
        )
        .service(
            register(PublicRoute::Info)
                .on(Method::Get, index::info_route)
                .finish(),
        )
        .service(
            register(PublicRoute::Tip)
                .on(Method::Get, tip::tip_route)
                .finish(),
        )
        .service(
            register(PublicRoute::Genesis)
                .on(Method::Get, index::genesis_route)
                .finish(),
        )
        // TODO: need to fix serialization here
        .service(
            register(PublicRoute::NetworkConfig)
                .on(Method::Get, config::get_config)
                .finish(),
        )
        .service(
            register(PublicRoute::NetworkPeers)
                .on(Method::Get, peer_list::network_peers_route)
                .finish(),
        )
        .service(
            register(PublicRoute::PriceStake)
                .on(Method::Get, price::get_stake_price)
                .finish(),
        )
        .service(
            register(PublicRoute::PriceUnstake)
                .on(Method::Get, price::get_unstake_price)
                .finish(),
        )
        .service(
            register(PublicRoute::PricePledge)
                .on(Method::Get, price::get_pledge_price)
                .finish(),
        )
        .service(
            register(PublicRoute::PriceUnpledge)
                .on(Method::Get, price::get_unpledge_price)
                .finish(),
        )
        .service(
            register(PublicRoute::Price)
                .on(Method::Get, price::get_price)
                .finish(),
        )
        .service(
            register(PublicRoute::Tx)
                .on(Method::Post, tx::post_tx)
                .app_data(crate::extract::JsonBodyConfig::default().limit(TRANSACTION_BODY_LIMIT))
                .finish(),
        )
        .service(
            register(PublicRoute::TxById)
                .on(Method::Get, tx::get_transaction_api)
                .finish(),
        )
        .service(
            register(PublicRoute::TxStatus)
                .on(Method::Get, tx::get_tx_status)
                .finish(),
        )
        .service(
            register(PublicRoute::TxPromotionStatus)
                .on(Method::Get, tx::get_tx_promotion_status)
                .finish(),
        )
        .service(
            register(PublicRoute::TxIngressStatus)
                .on(Method::Get, tx::get_tx_ingress_status)
                .finish(),
        )
        .service(
            register(PublicRoute::TxLocalDataStartOffset)
                .on(Method::Get, tx::get_tx_local_start_offset)
                .finish(),
        )
        .service(
            register(PublicRoute::Anchor)
                .on(Method::Get, anchor::anchor_route)
                .finish(),
        )
        .service(
            register(PublicRoute::Balance)
                .on(Method::Get, balance::get_balance)
                .finish(),
        )
        // Ledger endpoints
        .service(
            register(PublicRoute::LedgerMinerSummary)
                .on(Method::Get, ledger::get_miner_summary)
                .finish(),
        )
        .service(
            register(PublicRoute::LedgerMinerAssignments)
                .on(Method::Get, ledger::get_ledger_assignments)
                .finish(),
        )
        .service(
            register(PublicRoute::MinerAssignments)
                .on(Method::Get, ledger::get_all_assignments)
                .finish(),
        )
        .service(
            register(PublicRoute::LedgerOffsetTx)
                .on(Method::Get, ledger::get_tx_by_ledger_offset)
                .finish(),
        )
        .service(
            register(PublicRoute::LedgerSlotTx)
                .on(Method::Get, ledger::get_tx_by_slot_offset)
                .finish(),
        )
        .service(
            register(PublicRoute::LedgerTxs)
                .on(Method::Get, ledger::get_txs_by_ledger_offset_range)
                .finish(),
        )
        .service(
            register(PublicRoute::LedgerSlotTxs)
                .on(Method::Get, ledger::get_txs_by_slot_offset_range)
                .finish(),
        )
        // Epoch endpoints
        .service(
            register(PublicRoute::EpochCurrent)
                .on(Method::Get, ledger::get_current_epoch)
                .finish(),
        )
        .service(
            register(PublicRoute::EpochCurrentPartitionAssignments)
                .on(Method::Get, ledger::get_current_partition_assignments)
                .finish(),
        )
        .service(
            register(PublicRoute::EpochLatest)
                .on(Method::Get, ledger::get_epoch_latest)
                .finish(),
        )
        .service(
            register(PublicRoute::EpochLedgerSummary)
                .on(Method::Get, ledger::get_epoch_ledger_summary)
                .finish(),
        )
        .service(
            register(PublicRoute::LedgerSlot)
                .on(Method::Get, ledger::get_ledger_slot)
                .finish(),
        )
        // Storage endpoints
        .service(
            register(PublicRoute::StorageCapacity)
                .on(Method::Get, storage::capacity::get_capacity)
                .finish(),
        )
        .service(
            register(PublicRoute::StorageIntervals)
                .on(Method::Get, storage::get_intervals)
                .finish(),
        )
        .service(
            register(PublicRoute::StorageCounts)
                .on(Method::Get, storage::get_chunk_counts)
                .finish(),
        )
        .service(
            register(PublicRoute::PartitionIntervals)
                .on(Method::Get, storage::get_partition_intervals)
                .finish(),
        )
        .service(
            register(PublicRoute::StoragePersisted)
                .on(Method::Post, storage::post_persisted)
                .finish(),
        )
        .service(
            register(PublicRoute::MempoolStatus)
                .on(Method::Get, mempool::get_mempool_status)
                .finish(),
        )
        .service(
            register(PublicRoute::MempoolTxs)
                .on(Method::Get, mempool::get_mempool_txs)
                .finish(),
        )
        // Mining endpoint
        .service(
            register(PublicRoute::MiningInfo)
                .on(Method::Get, mining::get_mining_info)
                .finish(),
        )
        // Supply endpoint
        .service(
            register(PublicRoute::Supply)
                .on(Method::Get, routes::supply::supply)
                .finish(),
        )
        .service(
            register(PublicRoute::OpenApi)
                .on(Method::Get, openapi::openapi_route)
                .finish(),
        )
        .service(routes::legacy::routes())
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
    let blocking_threads =
        blocking::threads_for_all_permits(app_state.config.node_config.http.blocking_pools);
    let state = web::Data::new(app_state);
    let declared_codes = web::Data::new(openapi::declared_codes());
    let mut server = HttpServer::new(move || {
        let span = tracing::info_span!(target: "irys-api-http", "api_server");
        let _guard = span.enter();

        let awc_client = awc::Client::new();
        let app = App::new()
            .app_data(state.clone())
            .app_data(declared_codes.clone())
            .app_data(web::Data::new(awc_client))
            .configure(conventions::configure)
            .service(root_redirect())
            .service(routes());
        let app = if expose_internal_api {
            app.service(routes::internal::internal_routes())
        } else {
            app
        };
        app.wrap(from_fn(conventions::problem_layer))
            .wrap(TracingLogger::default())
            .wrap(metrics::RequestMetrics)
    })
    .disable_signals()
    .shutdown_timeout(API_SERVER_SHUTDOWN_TIMEOUT_SECS);

    server = server
        .workers(actix_workers)
        .worker_max_blocking_threads(blocking_threads);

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
                .configure(conventions::configure)
                .app_data(crate::extract::JsonBodyConfig::default().limit(1024))
                .wrap(from_fn(reject_compressed_requests))
                .wrap(from_fn(conventions::problem_layer))
                .route(
                    "/echo",
                    web::post().to(|body: crate::extract::Json<serde_json::Value>| async move {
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
            assert_eq!(
                resp.headers().get(header::CONTENT_TYPE).unwrap(),
                "application/problem+json"
            );
            let problem: serde_json::Value = test::read_body_json(resp).await;
            assert_eq!(problem["code"], "UNSUPPORTED_MEDIA_TYPE");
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

#[cfg(test)]
mod route_contract_tests {
    use actix_web::{App, http::StatusCode, test};
    use irys_api_routes::{InternalRoute, LegacyRoute, Method, PublicRoute, Route};

    use super::*;

    fn concrete_path(template: &str) -> String {
        let mut path = String::new();
        let mut in_parameter = false;
        for character in template.chars() {
            match character {
                '{' => {
                    in_parameter = true;
                    path.push('1');
                }
                '}' => in_parameter = false,
                _ if !in_parameter => path.push(character),
                _ => {}
            }
        }
        path
    }

    async fn assert_wrong_method_is_405<R: Route>(routes_to_check: &[R], internal: bool) {
        for route in routes_to_check {
            let app = if internal {
                test::init_service(
                    App::new()
                        .service(root_redirect())
                        .service(routes())
                        .service(routes::internal::internal_routes()),
                )
                .await
            } else {
                test::init_service(App::new().service(root_redirect()).service(routes())).await
            };
            let method = if route.methods().contains(&Method::Post) {
                actix_web::http::Method::GET
            } else {
                actix_web::http::Method::POST
            };
            let response = test::call_service(
                &app,
                test::TestRequest::default()
                    .method(method)
                    .uri(&concrete_path(route.template()))
                    .to_request(),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::METHOD_NOT_ALLOWED,
                "{} is not registered as one resource",
                route.template()
            );
        }
    }

    async fn assert_get_and_head_match<R: Route>(routes_to_check: &[R], internal: bool) {
        for route in routes_to_check
            .iter()
            .filter(|route| route.methods().contains(&Method::Get) && route.head_exempt().is_none())
        {
            let app = if internal {
                test::init_service(
                    App::new()
                        .service(root_redirect())
                        .service(routes())
                        .service(routes::internal::internal_routes()),
                )
                .await
            } else {
                test::init_service(App::new().service(root_redirect()).service(routes())).await
            };
            let path = concrete_path(route.template());
            let get =
                test::call_service(&app, test::TestRequest::get().uri(&path).to_request()).await;
            let head = test::call_service(
                &app,
                test::TestRequest::default()
                    .method(actix_web::http::Method::HEAD)
                    .uri(&path)
                    .to_request(),
            )
            .await;
            assert_eq!(
                head.status(),
                get.status(),
                "HEAD differs for {}",
                route.template()
            );
        }
    }

    #[actix_web::test]
    async fn served_paths_equal_the_catalog() {
        assert_wrong_method_is_405(PublicRoute::ALL, false).await;
        assert_wrong_method_is_405(LegacyRoute::ALL, false).await;
        assert_wrong_method_is_405(InternalRoute::ALL, true).await;
    }

    #[actix_web::test]
    async fn path_parameters_match_the_real_route_table() {
        let requests = [
            (actix_web::http::Method::GET, "/v1/blocks/1"),
            (actix_web::http::Method::GET, "/v1/blocks/1/full"),
            (actix_web::http::Method::GET, "/v1/blocks"),
            (actix_web::http::Method::POST, "/v1/txs"),
            (actix_web::http::Method::POST, "/v1/commitment-txs"),
            (actix_web::http::Method::POST, "/v1/chunks"),
            (
                actix_web::http::Method::GET,
                "/v1/chunks/data-commitment/1/11111111111111111111111111111111/0",
            ),
            (actix_web::http::Method::GET, "/v1/chunks/ledger/1/0"),
            (
                actix_web::http::Method::GET,
                "/v1/txs/11111111111111111111111111111111",
            ),
            (
                actix_web::http::Method::GET,
                "/v1/txs/11111111111111111111111111111111/status",
            ),
            (
                actix_web::http::Method::GET,
                "/v1/txs/11111111111111111111111111111111/promotion-status",
            ),
            (
                actix_web::http::Method::GET,
                "/v1/txs/11111111111111111111111111111111/ingress-status",
            ),
            (
                actix_web::http::Method::GET,
                "/v1/txs/11111111111111111111111111111111/local/data-start-offset",
            ),
            (actix_web::http::Method::GET, "/v1/balances/1"),
            (actix_web::http::Method::GET, "/v1/prices/1/262144"),
            (actix_web::http::Method::GET, "/v1/prices/commitment/stake"),
            (
                actix_web::http::Method::GET,
                "/v1/prices/commitment/unstake",
            ),
            (
                actix_web::http::Method::GET,
                "/v1/prices/commitment/pledge/1",
            ),
            (
                actix_web::http::Method::GET,
                "/v1/prices/commitment/unpledge/1",
            ),
            (actix_web::http::Method::GET, "/v1/anchor"),
        ];

        for (method, path) in requests {
            let app = test::init_service(App::new().service(routes())).await;
            let response = test::call_service(
                &app,
                test::TestRequest::default()
                    .method(method)
                    .uri(path)
                    .to_request(),
            )
            .await;
            if response.status() == StatusCode::NOT_FOUND {
                let problem: serde_json::Value = test::read_body_json(response).await;
                assert_ne!(
                    problem["code"], "ROUTE_NOT_FOUND",
                    "{path} did not match the real route table"
                );
            }
        }
    }

    #[actix_web::test]
    async fn legacy_routes_send_the_deprecation_header() {
        let app = test::init_service(App::new().service(routes())).await;
        let legacy = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/v1/block/not-a-selector")
                .to_request(),
        )
        .await;
        assert_eq!(legacy.headers().get("Deprecation").unwrap(), "true");

        let current = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/v1/blocks/not-a-selector")
                .to_request(),
        )
        .await;
        assert!(!current.headers().contains_key("Deprecation"));

        let unknown = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/v1/no-such-route")
                .to_request(),
        )
        .await;
        assert_eq!(unknown.status(), actix_web::http::StatusCode::NOT_FOUND);
        assert!(!unknown.headers().contains_key("Deprecation"));
    }

    #[actix_web::test]
    async fn every_catalog_get_answers_head() {
        assert_get_and_head_match(PublicRoute::ALL, false).await;
        assert_get_and_head_match(LegacyRoute::ALL, false).await;
        assert_get_and_head_match(InternalRoute::ALL, true).await;
    }

    #[actix_web::test]
    async fn internal_routes_are_absent_when_not_mounted() {
        let app = test::init_service(App::new().service(root_redirect()).service(routes())).await;
        for route in InternalRoute::ALL {
            let response = test::call_service(
                &app,
                test::TestRequest::get()
                    .uri(&concrete_path(route.template()))
                    .to_request(),
            )
            .await;
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{}",
                route.template()
            );
        }
    }
}

#[cfg(test)]
mod problem_contract_tests {
    use actix_web::{
        App, HttpResponse,
        http::{StatusCode, header},
        test, web,
    };
    use irys_types::{H256, U256};
    use serde::Deserialize;

    use super::*;
    use crate::error::ApiError;

    #[derive(Deserialize)]
    struct Body {
        count: u64,
    }

    async fn accept_body(body: crate::extract::Json<Body>) -> HttpResponse {
        HttpResponse::Ok().json(body.count)
    }

    async fn accept_query(query: crate::extract::Query<Body>) -> HttpResponse {
        HttpResponse::Ok().json(query.count)
    }

    fn assert_problem_headers(response: &actix_web::dev::ServiceResponse) {
        assert_eq!(
            response.headers().get(header::CONTENT_TYPE).unwrap(),
            "application/problem+json"
        );
        assert_eq!(
            response.headers().get(header::CACHE_CONTROL).unwrap(),
            "no-store"
        );
        assert!(response.headers().contains_key("traceparent"));
    }

    #[actix_web::test]
    async fn an_unmatched_route_is_a_route_not_found_problem() {
        let app = test::init_service(
            App::new()
                .configure(conventions::configure)
                .service(root_redirect())
                .service(routes())
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;
        let response = test::call_service(
            &app,
            test::TestRequest::get().uri("/v1/not-a-route").to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_problem_headers(&response);
        let body: serde_json::Value = test::read_body_json(response).await;
        assert_eq!(body["code"], "ROUTE_NOT_FOUND");
        assert!(
            body["traceId"]
                .as_str()
                .is_some_and(|value| value.len() == 32)
        );
    }

    #[actix_web::test]
    async fn malformed_json_does_not_echo_input() {
        let marker = "private-marker";
        let app = test::init_service(
            App::new()
                .configure(conventions::configure)
                .route("/body", web::post().to(accept_body))
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;
        let response = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/body")
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .set_payload(format!(r#"{{"count":"{marker}"}}"#))
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_problem_headers(&response);
        let bytes = test::read_body(response).await;
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("MALFORMED_BODY"));
        assert!(!text.contains(marker));
    }

    #[actix_web::test]
    async fn body_limit_and_content_type_are_problems() {
        let app = test::init_service(
            App::new()
                .configure(conventions::configure)
                .app_data(crate::extract::JsonBodyConfig::default().limit(8))
                .route("/body", web::post().to(accept_body))
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;

        let oversized = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/body")
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .set_payload(r#"{"count":123456}"#)
                .to_request(),
        )
        .await;
        assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_problem_headers(&oversized);

        for content_type in [None, Some("text/plain")] {
            let mut request = test::TestRequest::post().uri("/body");
            if let Some(content_type) = content_type {
                request = request.insert_header((header::CONTENT_TYPE, content_type));
            }
            let unsupported =
                test::call_service(&app, request.set_payload(r#"{"count":1}"#).to_request()).await;
            assert_eq!(unsupported.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
            assert_problem_headers(&unsupported);
        }
    }

    #[actix_web::test]
    async fn transaction_body_limit_accepts_the_largest_wire_transaction() {
        async fn accept_data(
            _: crate::extract::Json<crate::routes::tx::DataTransactionRequest>,
        ) -> HttpResponse {
            HttpResponse::NoContent().finish()
        }
        async fn accept_commitment(
            _: crate::extract::Json<crate::routes::commitment::CommitmentTransactionRequest>,
        ) -> HttpResponse {
            HttpResponse::NoContent().finish()
        }

        let mut transaction = irys_types::DataTransactionHeader::default();
        transaction.id = irys_types::H256::repeat_byte(0xff);
        transaction.anchor = irys_types::H256::repeat_byte(0xff);
        transaction.signer = irys_types::IrysAddress::repeat_byte(0xff);
        transaction.data_root = irys_types::DataRoot(irys_types::H256::repeat_byte(0xff));
        transaction.data_size = u64::MAX;
        transaction.prefix_size = u64::MAX;
        transaction.prefix_hash = irys_types::H256::repeat_byte(0xff);
        transaction.term_fee = irys_types::BoundedFee::from_u64(u64::MAX);
        transaction.ledger_id = u32::MAX;
        transaction.chain_id = u64::MAX;
        transaction.metadata_format = u8::MAX;
        transaction.perm_fee = Some(irys_types::BoundedFee::from_u64(u64::MAX));
        let data_body = serde_json::to_vec(&crate::routes::tx::DataTransactionRequest::from(
            transaction,
        ))
        .expect("serialize largest data transaction");
        let commitment =
            irys_types::CommitmentTransaction::V2(irys_types::CommitmentV2WithMetadata {
                tx: irys_types::CommitmentTransactionV2 {
                    id: irys_types::H256::repeat_byte(0xff),
                    anchor: irys_types::H256::repeat_byte(0xff),
                    signer: irys_types::IrysAddress::repeat_byte(0xff),
                    commitment_type: irys_types::CommitmentTypeV2::Unpledge {
                        pledge_count_before_executing: u64::MAX,
                        partition_hash: irys_types::H256::repeat_byte(0xff),
                    },
                    chain_id: u64::MAX,
                    fee: u64::MAX,
                    value: irys_types::U256::MAX,
                    signature: irys_types::IrysSignature::default(),
                },
                metadata: irys_types::CommitmentTransactionMetadata::new(),
            });
        let commitment_body = serde_json::to_vec(
            &crate::routes::commitment::CommitmentTransactionRequest::from(commitment),
        )
        .expect("serialize largest commitment");
        assert!(
            data_body.len() < TRANSACTION_BODY_LIMIT,
            "data transaction is {} bytes",
            data_body.len()
        );
        assert!(
            commitment_body.len() < TRANSACTION_BODY_LIMIT,
            "commitment is {} bytes",
            commitment_body.len()
        );
        const {
            assert!(TRANSACTION_BODY_LIMIT < CHUNK_BODY_LIMIT);
        };
        let (path, body) = if commitment_body.len() > data_body.len() {
            (PublicRoute::CommitmentTx, commitment_body)
        } else {
            (PublicRoute::Tx, data_body)
        };

        let app = test::init_service(
            App::new()
                .service(
                    register(PublicRoute::Tx)
                        .on(Method::Post, accept_data)
                        .app_data(
                            crate::extract::JsonBodyConfig::default().limit(TRANSACTION_BODY_LIMIT),
                        )
                        .finish(),
                )
                .service(
                    register(PublicRoute::CommitmentTx)
                        .on(Method::Post, accept_commitment)
                        .app_data(
                            crate::extract::JsonBodyConfig::default().limit(TRANSACTION_BODY_LIMIT),
                        )
                        .finish(),
                )
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;
        let response = test::call_service(
            &app,
            test::TestRequest::post()
                .uri(path.template())
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .set_payload(body)
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    #[actix_web::test]
    async fn existing_body_unknown_members_remain_accepted() {
        let app = test::init_service(
            App::new()
                .configure(conventions::configure)
                .route("/body", web::post().to(accept_body))
                .route("/query", web::get().to(accept_query))
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;
        let response = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/body")
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .set_payload(r#"{"count":1,"future":true}"#)
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);

        let response = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/query?count=1&future=true")
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[actix_web::test]
    async fn new_transaction_and_chunk_bodies_are_closed_but_legacy_bodies_are_tolerant() {
        async fn data(
            _: crate::extract::Json<crate::routes::tx::DataTransactionRequest>,
        ) -> HttpResponse {
            HttpResponse::NoContent().finish()
        }
        async fn commitment(
            _: crate::extract::Json<crate::routes::commitment::CommitmentTransactionRequest>,
        ) -> HttpResponse {
            HttpResponse::NoContent().finish()
        }
        async fn chunk(
            _: crate::extract::Json<crate::routes::post_chunk::ChunkRequest>,
        ) -> HttpResponse {
            HttpResponse::Accepted().finish()
        }
        async fn legacy(
            _: crate::extract::Json<irys_types::DataTransactionHeader>,
        ) -> HttpResponse {
            HttpResponse::Ok().finish()
        }
        async fn legacy_chunk(_: crate::extract::Json<irys_types::UnpackedChunk>) -> HttpResponse {
            HttpResponse::Ok().finish()
        }

        let app = test::init_service(
            App::new()
                .configure(conventions::configure)
                .route("/data", web::post().to(data))
                .route("/commitment", web::post().to(commitment))
                .route("/chunk", web::post().to(chunk))
                .route("/legacy", web::post().to(legacy))
                .route("/legacy-chunk", web::post().to(legacy_chunk))
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;
        let bodies = [
            (
                "/data",
                serde_json::to_value(irys_types::DataTransactionHeader::default()).unwrap(),
            ),
            (
                "/commitment",
                serde_json::to_value(irys_types::CommitmentTransaction::default()).unwrap(),
            ),
            (
                "/chunk",
                serde_json::to_value(irys_types::UnpackedChunk::default()).unwrap(),
            ),
        ];
        for (path, mut body) in bodies {
            body.as_object_mut()
                .expect("request object")
                .insert("future".to_owned(), serde_json::Value::Bool(true));
            let response = test::call_service(
                &app,
                test::TestRequest::post()
                    .uri(path)
                    .set_json(body)
                    .to_request(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
            let problem: serde_json::Value = test::read_body_json(response).await;
            assert_eq!(problem["code"], "UNKNOWN_FIELD", "{path}");
            assert_eq!(problem["errors"][0]["name"], "/future", "{path}");
        }

        for (path, mut legacy_body) in [
            (
                "/legacy",
                serde_json::to_value(irys_types::DataTransactionHeader::default()).unwrap(),
            ),
            (
                "/legacy-chunk",
                serde_json::to_value(irys_types::UnpackedChunk::default()).unwrap(),
            ),
        ] {
            legacy_body
                .as_object_mut()
                .expect("legacy request object")
                .insert("future".to_owned(), serde_json::Value::Bool(true));
            let legacy_response = test::call_service(
                &app,
                test::TestRequest::post()
                    .uri(path)
                    .set_json(legacy_body)
                    .to_request(),
            )
            .await;
            assert_eq!(legacy_response.status(), StatusCode::OK, "{path}");
        }
    }

    #[actix_web::test]
    async fn new_queries_are_closed() {
        async fn blocks(
            _: crate::extract::Query<crate::routes::block_index::BlocksQuery>,
        ) -> HttpResponse {
            HttpResponse::Ok().finish()
        }
        async fn balance(
            _: crate::extract::Query<crate::routes::balance::BalanceQuery>,
        ) -> HttpResponse {
            HttpResponse::Ok().finish()
        }
        async fn legacy(_: crate::extract::Query<irys_types::BlockIndexQuery>) -> HttpResponse {
            HttpResponse::Ok().finish()
        }
        let app = test::init_service(
            App::new()
                .configure(conventions::configure)
                .route("/blocks", web::get().to(blocks))
                .route("/balance", web::get().to(balance))
                .route("/legacy", web::get().to(legacy))
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;
        for path in ["/blocks?future=true", "/balance?future=true"] {
            let response =
                test::call_service(&app, test::TestRequest::get().uri(path).to_request()).await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
            let problem: serde_json::Value = test::read_body_json(response).await;
            assert_eq!(problem["code"], "UNKNOWN_FIELD", "{path}");
            assert_eq!(problem["errors"][0]["name"], "future", "{path}");
        }
        let response = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/legacy?height=0&limit=1&future=true")
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[actix_web::test]
    async fn malformed_path_is_400_and_method_error_preserves_allow() {
        let path_app = test::init_service(
            App::new()
                .configure(conventions::configure)
                .route(
                    "/items/{id}",
                    web::get().to(|_: crate::extract::Path<u64>| async { "ok" }),
                )
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;
        let invalid = test::call_service(
            &path_app,
            test::TestRequest::get()
                .uri("/items/not-a-number")
                .to_request(),
        )
        .await;
        assert_eq!(invalid.status(), StatusCode::BAD_REQUEST);
        assert_problem_headers(&invalid);
        let problem: serde_json::Value = test::read_body_json(invalid).await;
        assert_eq!(problem["code"], "INVALID_PATH_PARAMETER");

        let route_app = test::init_service(
            App::new()
                .configure(conventions::configure)
                .service(routes())
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;
        let wrong_method = test::call_service(
            &route_app,
            test::TestRequest::post().uri("/v1/info").to_request(),
        )
        .await;
        assert_eq!(wrong_method.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_problem_headers(&wrong_method);
        assert!(wrong_method.headers().contains_key(header::ALLOW));
        let problem: serde_json::Value = test::read_body_json(wrong_method).await;
        assert_eq!(problem["code"], "METHOD_NOT_ALLOWED");
    }

    #[actix_web::test]
    async fn incoming_trace_id_is_returned_and_cors_covers_errors() {
        let trace_id = "11111111111111111111111111111111";
        let app = test::init_service(
            App::new()
                .configure(conventions::configure)
                .service(routes())
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;
        let response = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/v1/info")
                .insert_header((header::ORIGIN, "https://example.com"))
                .insert_header(("traceparent", format!("00-{trace_id}-2222222222222222-01")))
                .to_request(),
        )
        .await;
        assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_problem_headers(&response);
        assert!(
            response
                .headers()
                .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN)
        );
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.to_ascii_lowercase().contains("traceparent"))
        );
        assert!(
            response
                .headers()
                .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.to_ascii_lowercase().contains("deprecation"))
        );
        let problem: serde_json::Value = test::read_body_json(response).await;
        assert_eq!(problem["traceId"], trace_id);
    }

    #[actix_web::test]
    async fn handler_refusals_name_the_limit_or_the_parameter_but_not_the_input() {
        let app = test::init_service(
            App::new()
                .route(
                    "/limit",
                    web::get().to(|| async {
                        Err::<HttpResponse, _>(ApiError::RangeTooLarge {
                            err: "private-marker".to_owned(),
                            limit: 64,
                        })
                    }),
                )
                .route(
                    "/query",
                    web::get().to(|| async {
                        Err::<HttpResponse, _>(ApiError::InvalidQueryParameter {
                            name: "block",
                            err: "private-marker".to_owned(),
                        })
                    }),
                )
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;

        let response =
            test::call_service(&app, test::TestRequest::get().uri("/limit").to_request()).await;
        let problem: serde_json::Value = test::read_body_json(response).await;
        assert_eq!(problem["code"], "RANGE_TOO_LARGE");
        assert_eq!(problem["detail"], "The limit for one request is 64.");
        assert!(!problem.to_string().contains("private-marker"));

        let response =
            test::call_service(&app, test::TestRequest::get().uri("/query").to_request()).await;
        let problem: serde_json::Value = test::read_body_json(response).await;
        assert_eq!(problem["code"], "INVALID_QUERY_PARAMETER");
        assert_eq!(problem["errors"][0]["in"], "QUERY");
        assert_eq!(problem["errors"][0]["name"], "block");
        assert!(!problem.to_string().contains("private-marker"));
    }

    #[actix_web::test]
    async fn insufficient_balance_includes_the_refusal_amounts() {
        let app = test::init_service(
            App::new()
                .configure(conventions::configure)
                .route(
                    "/balance",
                    web::get().to(|| async {
                        Err::<HttpResponse, _>(ApiError::InsufficientBalance {
                            tx_id: H256::zero(),
                            required: U256::from(9),
                            balance: U256::from(4),
                        })
                    }),
                )
                .wrap(from_fn(conventions::problem_layer)),
        )
        .await;
        let response =
            test::call_service(&app, test::TestRequest::get().uri("/balance").to_request()).await;
        assert_eq!(response.status(), StatusCode::PAYMENT_REQUIRED);
        assert_problem_headers(&response);
        let problem: serde_json::Value = test::read_body_json(response).await;
        assert_eq!(problem["code"], "INSUFFICIENT_BALANCE");
        assert_eq!(problem["requiredAmount"], "9");
        assert_eq!(problem["balance"], "4");
    }
}
