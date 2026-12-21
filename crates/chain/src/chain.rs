use crate::genesis_utilities::{ensure_genesis_header_version, save_genesis_block_to_disk};
use crate::metrics;
use crate::peer_utilities::{fetch_genesis_block, fetch_genesis_commitments};
use crate::vdf_seed_source::DbVdfSeedSource;
use actix_web::dev::Server;
use eyre::{Context as _, OptionExt as _};
use futures::FutureExt as _;
use irys_actors::{
    BlockValidationTracker, DataSyncService, StorageModuleService, StorageModuleServiceMessage,
    block_discovery::{
        BlockDiscoveryFacadeImpl, BlockDiscoveryMessage, BlockDiscoveryService,
        BlockDiscoveryServiceInner,
    },
    block_migration_service::BlockMigrationService,
    block_producer::BlockProducerCommand,
    block_tree_service::{BlockTreeLifecycleTimestamps, BlockTreeService, BlockTreeServiceMessage},
    cache_service::{
        ChunkCacheService,
        replica_custody::{
            ChainCustodyTopology, CoverageLimits, HttpReplicaCoverage, ReplicaCustody,
        },
    },
    chunk_fetcher::{ChunkFetcherFactory, HttpChunkFetcher},
    chunk_migration_service::ChunkMigrationService,
    mempool_guard::MempoolReadGuard,
    mempool_service::{MempoolService, MempoolServiceFacadeImpl},
    mining_bus::{MiningBus, MiningBusBroadcaster},
    partition_mining_service::{
        PartitionMiningController, PartitionMiningService, PartitionMiningServiceInner,
    },
    pledge_provider::MempoolPledgeProvider,
    reth_service::{ForkChoiceUpdateMessage, RethServiceMessage},
    services::ServiceSenders,
    validation_service::ValidationService,
};
use irys_api_server::{API_VERSION, ApiState, create_listener, run_server};
use irys_config::submodules::StorageSubmodulesConfig;
use irys_database::DatabaseProvider;
use irys_database::database;
use irys_database::db::{IrysDatabaseExt as _, RethDbWrapper};
use irys_database::open_or_create_db;
use irys_database::tables::{CacheTables, ConsensusTables};
use irys_domain::chain_sync_state::ChainSyncState;
use irys_domain::forkchoice_markers::ForkChoiceMarkers;
use irys_domain::{
    BlockIndex, BlockIndexReadGuard, BlockTree, BlockTreeReadGuard, ChunkProvider, EpochReplayData,
    ExecutionPayloadCache, IrysRethProvider, IrysRethProviderInner, PeerList, StorageModule,
    StorageModuleInfo, StorageModulesReadGuard, SupplyState, SupplyStateReadGuard, drive_verdict,
    reth_provider,
};
use irys_p2p::{
    BlockPool, BlockStatusProvider, ChainSyncService, ChainSyncServiceInner, GossipDataHandler,
    GossipServer, P2PService, ServiceHandleWithShutdownSignal, SyncChainServiceFacade,
    SyncChainServiceMessage, spawn_peer_network_service_with_circuit_breaker, wait_for_peer_tip,
};
use irys_price_oracle::IrysPriceOracle;
use irys_price_oracle::SingleOracle;
use irys_reth_node_bridge::IrysRethNodeAdapter;
use irys_reth_node_bridge::node::{NodeProvider, RethNode, RethNodeHandle};
pub use irys_reth_node_bridge::node::{RethNodeAddOns, RethNodeProvider};
use irys_reward_curve::HalvingCurve;
use irys_types::BlockHash;
use irys_types::ToBase58 as _;
use irys_types::chainspec::irys_chain_spec;
use irys_types::{
    BlockBody, CommitmentTransaction, CommitmentTypeV2, Config, ConsensusOptions, CorePinning,
    H256, IrysBlockHeader, IrysPeerId, NodeConfig, NodeMode, OracleConfig, PeerNetworkSender,
    PeerNetworkServiceMessage, RethPeerInfo, SealedBlock, SendTraced as _, ServiceSet,
    SystemLedger, TokioServiceHandle, Traced, U256, VdfFreeRun,
};
use irys_types::{NetworkConfigWithDefaults as _, ShutdownReason};
use irys_utils::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
use irys_vdf::{
    ReanchorReceiver, ReanchorSignals, VdfStep,
    state::{AtomicVdfState, VdfController, VdfStateReadonly},
    vdf::{reset_applied_anchor_hash, run_vdf},
    vdf_sha,
};
use reth::{
    chainspec::ChainSpec,
    tasks::{RuntimeBuilder, RuntimeConfig, TaskExecutor, TokioConfig},
};
use reth_db::Database as _;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener},
    sync::{Arc, RwLock},
};
use tokio::{
    runtime::Handle,
    sync::{
        Semaphore, mpsc,
        mpsc::{Receiver, UnboundedReceiver, UnboundedSender},
        oneshot::{self},
    },
};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, debug, error, info, instrument, warn};

#[derive(Debug, Clone)]
pub struct IrysNodeCtx {
    // todo replace this with `IrysRethNodeAdapter` but that requires quite a bit of refactoring
    pub reth_handle: RethNodeProvider,
    pub reth_node_adapter: IrysRethNodeAdapter,
    pub reth_db: RethDbWrapper,

    pub db: DatabaseProvider,
    pub config: Config,
    pub genesis_hash: H256, // The actual genesis block hash for network consensus
    pub reward_curve: Arc<HalvingCurve>,
    pub chunk_provider: Arc<ChunkProvider>,
    pub block_index_guard: BlockIndexReadGuard,
    pub block_tree_guard: BlockTreeReadGuard,
    pub mempool_guard: MempoolReadGuard,
    pub vdf_steps_guard: VdfStateReadonly,
    pub service_senders: ServiceSenders,
    /// Shared block-stream handle; live producer when `http.expose_internal_api`, else
    /// [`BlockStreamHandle::disabled`]. Cloned into [`ApiState`] for `/internal` SSE handlers.
    pub block_stream_handle: Arc<irys_actors::block_stream_service::BlockStreamHandle>,
    pub partition_controllers: Vec<PartitionMiningController>,
    pub packing_waiter: irys_actors::packing_service::PackingIdleWaiter,
    // Shutdown channel — send a ShutdownReason to trigger graceful shutdown of the lifecycle task
    pub shutdown_sender: tokio::sync::mpsc::Sender<ShutdownReason>,
    // JoinHandle for the lifecycle task (replaces reth_done_rx)
    pub lifecycle_handle: Arc<std::sync::Mutex<Option<tokio::task::JoinHandle<ShutdownReason>>>>,
    // Top-level cancellation token for coordinated shutdown
    shutdown_token: CancellationToken,
    pub block_producer_inner: Arc<irys_actors::BlockProducerInner>,
    stop_guard: StopGuard,
    pub peer_list: PeerList,
    pub sync_state: ChainSyncState,
    pub validation_enabled: Arc<AtomicBool>,
    pub block_pool: Arc<BlockPool<BlockDiscoveryFacadeImpl, MempoolServiceFacadeImpl>>,
    pub gossip_data_handler:
        Arc<GossipDataHandler<MempoolServiceFacadeImpl, BlockDiscoveryFacadeImpl>>,
    pub storage_modules_guard: StorageModulesReadGuard,
    pub mempool_pledge_provider: Arc<MempoolPledgeProvider>,
    pub sync_service_facade: SyncChainServiceFacade,
    /// Controller over the single shared VDF mining-enable flag (same `Arc` as
    /// `VdfState.is_vdf_mining_enabled`). Start/stop route through it.
    pub vdf_controller: VdfController,
    /// Whether this machine is fast enough for the local VDF to free-run, as
    /// measured by the startup throughput benchmark. Always true for a mining
    /// node — one too slow to free-run fails startup outright. False only for a
    /// non-mining node on hardware past [`MAX_FREE_RUN_STEP_MULTIPLE`], which
    /// follows the chain from fast-forward steps instead.
    ///
    /// A plain `bool`, not shared state: [`IrysNode::start`] writes it on the
    /// value it returns, after the benchmark. Clones taken before that keep the
    /// permissive default, so read it from the handle `start` handed back.
    pub vdf_free_run: bool,
    pub started_at: Instant,
    pub supply_state_guard: Option<SupplyStateReadGuard>,
    pub chunk_ingress_state: irys_actors::ChunkIngressState,
    pub http_chunk_admission: Arc<Semaphore>,
    pub http_chunk_waiters: Arc<Semaphore>,
    pub tx_ingress_admission: Arc<Semaphore>,
    pub persisted_query_admission: Arc<Semaphore>,
    pub receipt_query_admission: Arc<Semaphore>,
    /// Atomic timestamps tracking the last canonical advance / last reorg
    /// observed by [`BlockTreeService`]; same `Arc` is shared with the
    /// service worker and with [`ApiState`] so `/v1/tip` does not have to
    /// scrape its own metrics endpoint.
    pub block_tree_lifecycle: Arc<BlockTreeLifecycleTimestamps>,
    backfill_complete: Arc<tokio::sync::Notify>,
}

impl IrysNodeCtx {
    pub fn get_api_state(&self) -> ApiState {
        ApiState {
            mempool_service: self.service_senders.mempool.clone(),
            chunk_ingress: self.service_senders.chunk_ingress.clone(),
            mempool_guard: self.mempool_guard.clone(),
            chunk_provider: self.chunk_provider.clone(),
            peer_list: self.peer_list.clone(),
            db: self.db.clone(),
            config: self.config.clone(),
            reth_provider: self.reth_handle.clone(),
            reth_http_url: self.reth_handle.rpc_server_handle().http_url().unwrap(),
            block_tree: self.block_tree_guard.clone(),
            block_index: self.block_index_guard.clone(),
            supply_state: self.supply_state_guard.clone(),
            sync_state: self.sync_state.clone(),
            mempool_pledge_provider: self.mempool_pledge_provider.clone(),
            chunk_ingress_state: self.chunk_ingress_state.clone(),
            http_chunk_admission: Arc::clone(&self.http_chunk_admission),
            http_chunk_waiters: Arc::clone(&self.http_chunk_waiters),
            tx_ingress_admission: Arc::clone(&self.tx_ingress_admission),
            persisted_query_admission: Arc::clone(&self.persisted_query_admission),
            receipt_query_admission: Arc::clone(&self.receipt_query_admission),
            started_at: self.started_at,
            mining_address: self.config.node_config.miner_address(),
            block_tree_lifecycle: self.block_tree_lifecycle.clone(),
            block_stream: self.block_stream_handle.clone(),
        }
    }

    pub fn get_gossip_server(
        &self,
    ) -> GossipServer<MempoolServiceFacadeImpl, BlockDiscoveryFacadeImpl> {
        GossipServer::new(
            self.gossip_data_handler.clone(),
            self.peer_list.clone(),
            self.config
                .node_config
                .p2p_gossip
                .max_concurrent_gossip_chunks,
            self.config.node_config.gossip.actix_workers,
            self.shutdown_token.clone(),
        )
    }

    #[tracing::instrument(level = "trace", skip_all)]
    pub async fn stop(self, reason: ShutdownReason) {
        info!("stop function called, shutting down due to: {}", reason);
        metrics::record_node_shutdown(reason.as_label());
        // Cancel all subsystems via token (VDF, actor, backfill all observe this)
        self.shutdown_token.cancel();

        // Wait for backfill task to complete (with timeout)
        match tokio::time::timeout(
            std::time::Duration::from_secs(5),
            self.backfill_complete.notified(),
        )
        .await
        {
            Ok(()) => {
                debug!("Backfill task stopped cleanly");
            }
            Err(_) => {
                warn!("Backfill task did not stop within 5 second timeout");
            }
        }

        if let Err(e) = self.stop_mining() {
            error!("Failed to stop mining during shutdown: {:#}", e);
        }

        // Send shutdown reason to lifecycle task
        if let Err(e) = self.shutdown_sender.send(reason).await {
            debug!("Shutdown channel already closed: {}", e);
        }

        // Await lifecycle task completion (with timeout)
        let handle = self.lifecycle_handle.lock().unwrap().take();
        match handle {
            Some(jh) => {
                let abort_handle = jh.abort_handle();
                tokio::pin!(jh);
                tokio::select! {
                    result = &mut jh => {
                        match result {
                            Ok(reason) => info!("Lifecycle task stopped: {}", reason),
                            Err(e) => error!("Lifecycle task panicked: {:?}", e),
                        }
                    }
                    _ = tokio::time::sleep(RETH_THREAD_STOP_TIMEOUT) => {
                        error!("Lifecycle task did not stop within {RETH_THREAD_STOP_TIMEOUT:?}, aborting");
                        abort_handle.abort();
                        let _ = jh.await;
                    }
                }
            }
            None => debug!("Lifecycle handle already consumed"),
        }
        debug!("Lifecycle task stopped");

        // Flush telemetry before marking as stopped to ensure all logs are exported
        #[cfg(feature = "telemetry")]
        {
            match tokio::time::timeout(
                Duration::from_secs(15),
                tokio::task::spawn_blocking(irys_utils::flush_telemetry),
            )
            .await
            {
                Ok(Ok(Ok(_))) => {
                    // Successfully shut down telemetry - all logs exported
                }
                Ok(Ok(Err(e))) => {
                    error!("Telemetry shutdown error: {:?}", e);
                }
                Ok(Err(e)) => {
                    error!("Telemetry shutdown task panicked: {:?}", e);
                }
                Err(_) => {
                    error!("Telemetry shutdown timed out after 15s");
                }
            }
        }

        self.stop_guard.mark_stopped();

        // Drop self to release our references to all shared state (services,
        // block pool, gossip handler, etc. — all hold DatabaseProvider clones).
        drop(self);
    }

    pub fn get_http_port(&self) -> u16 {
        self.config.node_config.http.bind_port
    }

    /// Stop the VDF thread and send a message to all known partition actors to ignore any received VDF steps
    pub fn stop_mining(&self) -> eyre::Result<()> {
        // stop the VDF thread
        self.stop_vdf();
        self.set_partition_mining(false)
    }
    /// Start VDF thread and send a message to all known partition actors to begin mining when they receive a VDF step
    ///
    /// Does not consult `node_mode`: on a node whose mode does not mine, this
    /// enables mining anyway. `main` gates the call instead.
    pub fn start_mining(&self) -> eyre::Result<()> {
        // start the VDF thread
        self.start_vdf();
        self.set_partition_mining(true)
    }
    // Send a custom control message to all known partition actors to enable/disable partition mining
    // does NOT modify the state of the  VDF thread!
    pub fn set_partition_mining(&self, should_mine: bool) -> eyre::Result<()> {
        // Send a control command to all partition mining services
        for ctrl in &self.partition_controllers {
            ctrl.set_mining(should_mine);
        }
        Ok(())
    }
    // starts the VDF thread
    pub fn start_vdf(&self) {
        self.vdf_state(true)
    }
    // stops the VDF thread
    pub fn stop_vdf(&self) {
        self.vdf_state(false)
    }
    // sets the running state of the VDF thread
    pub fn vdf_state(&self, running: bool) {
        self.vdf_controller.set_enabled(running);
    }

    /// Sets whether the validation service should process incoming validation messages
    pub fn set_validation_enabled(&self, enabled: bool) {
        self.validation_enabled.store(enabled, Ordering::Relaxed);
    }
}

// Shared stop guard that can be cloned
#[derive(Debug)]
struct StopGuard(Arc<AtomicBool>);

impl StopGuard {
    fn new() -> Self {
        Self(Arc::new(AtomicBool::new(false)))
    }

    fn mark_stopped(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    fn is_stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl Drop for StopGuard {
    fn drop(&mut self) {
        // Only check if this is the last reference to the guard
        if Arc::strong_count(&self.0) == 1 && !self.is_stopped() && !std::thread::panicking() {
            error!("\x1b[1;31m============================================================\x1b[0m");
            error!("\x1b[1;31mIrysNodeCtx must be stopped before all instances are dropped\x1b[0m");
            error!("\x1b[1;31m============================================================\x1b[0m");
        }
    }
}

impl Clone for StopGuard {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

/// Polls the IrysNodeCtx oneshot recv concurrently with the lifecycle JoinHandle so that
/// init failures surface their real cause and lifecycle panics rethrow with their original
/// payload — instead of being hidden behind a generic `RecvError` ("channel closed").
///
/// `biased;` makes the recv arm strictly preferred so that when the lifecycle's
/// early-return path fires both `tx.send(Err(err))` *and* a return-from-task in the
/// same scheduler tick, the cause-bearing oneshot wins the select instead of the
/// JoinHandle arm collapsing the chain into a generic
/// `"lifecycle exited during init with reason: ..."`. The cause is also embedded
/// in the `FatalError` reason at the call sites (defense-in-depth).
///
/// Returns the constructed `T` on success. On error the caller's `?` propagates the eyre
/// error chain that includes the underlying cause from the lifecycle's early-return paths.
async fn await_lifecycle_init<T>(
    rx: &mut oneshot::Receiver<eyre::Result<T>>,
    handle: &mut tokio::task::JoinHandle<ShutdownReason>,
) -> eyre::Result<T> {
    tokio::select! {
        biased;

        res = rx => match res {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(e)) => Err(e.wrap_err("node lifecycle failed during init")),
            Err(_) => Err(eyre::eyre!(
                "lifecycle dropped IrysNodeCtx sender without producing a result"
            )),
        },
        res = handle => match res {
            Ok(reason) => Err(eyre::eyre!(
                "lifecycle exited during init with reason: {reason}"
            )),
            Err(je) if je.is_panic() => std::panic::resume_unwind(je.into_panic()),
            Err(je) => Err(eyre::eyre!("lifecycle task aborted: {je}")),
        },
    }
}

async fn start_reth_node(
    task_executor: TaskExecutor,
    chainspec: Arc<ChainSpec>,
    config: Config,
    latest_evm_block_hash: irys_types::EvmBlockHash,
    index_tip_height: u64,
) -> eyre::Result<(RethNodeHandle, RethNode)> {
    let random_ports = config.node_config.reth.network.use_random_ports;
    let (node_handle, _reth_node_adapter) = irys_reth_node_bridge::node::run_node(
        chainspec.clone(),
        task_executor.clone(),
        config.node_config.clone(),
        latest_evm_block_hash,
        index_tip_height,
        random_ports,
    )
    .in_current_span()
    .await?;

    debug!("Reth node started");

    let reth_node = node_handle.node.clone();
    Ok((node_handle, reth_node))
}

/// Builder pattern for configuring and bootstrapping an Irys blockchain node.
pub struct IrysNode {
    pub config: Config,
    pub http_listener: TcpListener,
    pub gossip_listener: TcpListener,
    pub irys_db: DatabaseProvider,
    /// Tokio runtime handle for spawning async tasks.
    /// Resolved lazily in [`start()`] via `Handle::current()` unless
    /// explicitly set with [`with_runtime_handle()`] (used in tests).
    runtime_handle: Option<Handle>,
}

/// Timeout for stopping the API server during graceful shutdown.
const API_SERVER_STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for waiting for the embedded API server to begin serving requests during startup.
const API_SERVER_READY_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for waiting on the forced API stop signal path before moving on.
const FORCED_API_SERVER_STOP_TIMEOUT: Duration = Duration::from_millis(250);
/// Timeout for waiting on the actix server task to exit after stop is requested.
const ACTIX_TASK_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Timeout for stopping the gossip service during graceful shutdown.
const GOSSIP_STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// Timeout for the VDF thread to finish during graceful shutdown.
const VDF_THREAD_TIMEOUT: Duration = Duration::from_secs(10);
/// Timeout for the lifecycle task to complete its full shutdown sequence.
/// Budget: API(5s) + gossip(5s) + VDF(10s) + service_set(~10 services × 10s) + reth tasks(10s).
/// Using 60s to cover typical case with margin; worst-case depends on service count.
const RETH_THREAD_STOP_TIMEOUT: Duration = Duration::from_secs(60);

/// A non-mining node may free-run its VDF at up to this multiple of the
/// one-step-per-second target.
///
/// Past it the free-run stops earning its keep and starts costing. The run loop
/// drains fast-forward steps once per step, so a long step starves that drain;
/// and validation's stall budget (`vdf.progress_timeout_secs`) is spent on step
/// *advancement*, not wall clock, so a step longer than the budget trips the
/// never-mislabel panic. A node past this point follows the chain from validated
/// fast-forward steps, which the paused VDF loop drains every 200ms.
const MAX_FREE_RUN_STEP_MULTIPLE: u32 = 10;

/// Fraction of `vdf.progress_timeout_secs` a permitted free-run step may
/// consume, as `(numerator, denominator)`.
///
/// A bare "under the budget" test would leave no headroom: the benchmark is one
/// sample taken on an idle machine, and validation's waiter trips the moment a
/// step reaches the budget. At the shipped 15s default, 2/3 is exactly
/// `MAX_FREE_RUN_STEP_MULTIPLE` seconds, so this generalises the headroom the
/// default already ships rather than inventing a new one — the two bounds
/// coincide there, and only a lowered budget makes this one bind.
const MAX_FREE_RUN_STALL_BUDGET_FRACTION: (u128, u128) = (2, 3);

/// Whether a measured VDF step duration leaves free-running worthwhile.
///
/// Two bounds, both of which must hold:
///
/// - `MAX_FREE_RUN_STEP_MULTIPLE` of the chain-rate target — past it the
///   free-run costs more than it earns, however generous the stall budget.
/// - `MAX_FREE_RUN_STALL_BUDGET_FRACTION` of `stall_budget`
///   (`vdf.progress_timeout_secs`). Validation's waiter resets its stall clock
///   only when the local step counter advances, so a step approaching the budget
///   freezes the counter and trips the never-mislabel panic.
///
/// Separate from the benchmark that measures it, so the thresholds are testable
/// without depending on the speed of the machine running the test.
const fn vdf_free_run_allowed(
    measured_step: Duration,
    target_step: Duration,
    stall_budget: Duration,
) -> bool {
    let measured_ms = measured_step.as_millis();
    let (num, den) = MAX_FREE_RUN_STALL_BUDGET_FRACTION;
    measured_ms <= target_step.as_millis() * MAX_FREE_RUN_STEP_MULTIPLE as u128
        && measured_ms <= stall_budget.as_millis() * num / den
}

impl IrysNode {
    /// Binds HTTP and gossip TCP listeners, updates config with assigned ports.
    /// Call once, then pass results to [`new_with_listeners()`].
    pub fn bind_listeners(
        mut node_config: NodeConfig,
    ) -> eyre::Result<(NodeConfig, TcpListener, TcpListener)> {
        let http_listener = create_listener(
            format!(
                "{}:{}",
                node_config.http.bind_ip(&node_config.network_defaults),
                node_config.http.bind_port
            )
            .parse()
            .expect("A valid HTTP IP & port"),
        )?;
        let gossip_listener = create_listener(
            format!(
                "{}:{}",
                node_config.gossip.bind_ip(&node_config.network_defaults),
                node_config.gossip.bind_port
            )
            .parse()
            .expect("A valid gossip IP & port"),
        )?;
        let local_addr = http_listener
            .local_addr()
            .map_err(|e| eyre::eyre!("Error getting local address: {:?}", &e))?;
        let local_gossip = gossip_listener
            .local_addr()
            .map_err(|e| eyre::eyre!("Error getting local address: {:?}", &e))?;

        // if `config.port` == 0, the assigned port will be random (decided by the OS)
        // we re-assign the configuration with the actual port here.
        if node_config.http.bind_port == 0 {
            node_config.http.bind_port = local_addr.port();
        }

        // If the public port is not specified, use the same as the private one
        if node_config.http.public_port == 0 {
            node_config.http.public_port = node_config.http.bind_port;
        }

        if node_config.gossip.bind_port == 0 {
            node_config.gossip.bind_port = local_gossip.port();
        }

        if node_config.gossip.public_port == 0 {
            node_config.gossip.public_port = node_config.gossip.bind_port;
        }

        Ok((node_config, http_listener, gossip_listener))
    }

    /// Creates an IrysNode with pre-bound listeners.
    /// Performs peer_id creation, DB initialization, and config validation.
    pub fn new_with_listeners(
        node_config: NodeConfig,
        http_listener: TcpListener,
        gossip_listener: TcpListener,
    ) -> eyre::Result<Self> {
        // Refuse an unbootable store before writing a peer key.
        let irys_db = init_irys_db(&node_config)?;
        let peer_id = get_or_create_peer_id(&node_config)?;
        let config = Config::new(node_config, peer_id);
        config.validate()?;

        Ok(Self {
            config,
            http_listener,
            gossip_listener,
            irys_db,
            runtime_handle: None,
        })
    }

    /// Override the runtime handle used for spawning async tasks.
    /// Use this in tests to pass a dedicated multi-thread runtime handle.
    pub fn with_runtime_handle(mut self, handle: Handle) -> Self {
        self.runtime_handle = Some(handle);
        self
    }

    async fn get_or_create_genesis_info(
        &self,
        node_mode: &NodeMode,
        irys_db: &DatabaseProvider,
        block_index: &BlockIndex,
    ) -> eyre::Result<(IrysBlockHeader, Vec<CommitmentTransaction>, Arc<ChainSpec>)> {
        info!(
            config.miner_address = ?self.config.node_config.miner_address(),
            "Starting Irys Node: {:?}", node_mode
        );

        // Check if blockchain data already exists
        let has_existing_data = block_index.num_blocks() > 0;

        if has_existing_data {
            // CASE 1: Load existing genesis block and commitments from database
            let (block, commitments) = self.load_existing_genesis(irys_db, block_index);
            let timestamp_secs = block.timestamp_secs().as_secs();
            return Ok((
                block,
                commitments,
                irys_chain_spec(
                    self.config.consensus.chain_id,
                    &self.config.consensus.reth,
                    &self.config.consensus.hardforks,
                    timestamp_secs,
                )?,
            ));
        }

        // CASE 2: No existing data - handle based on node mode
        match node_mode {
            NodeMode::Genesis => {
                // Create a new genesis block for network initialization
                self.create_new_genesis_block().await
            }
            NodeMode::Miner | NodeMode::Observer => {
                let expected_genesis_hash = self.config.consensus.expected_genesis_hash.expect(
                    "expected_genesis_hash must be configured for Miner and Observer nodes",
                );
                // Fetch genesis data from trusted peer when joining network
                let (block, commitments) = self
                    .fetch_genesis_from_trusted_peer(expected_genesis_hash)
                    .await;
                let timestamp_secs = block.timestamp_secs().as_secs();
                // TODO: we should enforce this
                // assert_eq!(
                //     timestamp_secs,
                //     (self.config.consensus.genesis.timestamp_millis / 1000) as u64
                // );
                Ok((
                    block,
                    commitments,
                    irys_chain_spec(
                        self.config.consensus.chain_id,
                        &self.config.consensus.reth,
                        &self.config.consensus.hardforks,
                        timestamp_secs,
                    )?,
                ))
            }
        }
    }

    // Helper methods to flatten the main function
    fn load_existing_genesis(
        &self,
        irys_db: &DatabaseProvider,
        block_index: &BlockIndex,
    ) -> (IrysBlockHeader, Vec<CommitmentTransaction>) {
        // Get the genesis block hash from index
        let block_item = block_index
            .get_item(0)
            .expect("a block index item at index 0 in the block_index");

        // Retrieve genesis block header from database
        let tx = irys_db.tx().unwrap();
        let genesis_block = database::block_header_by_hash(&tx, &block_item.block_hash, false)
            .unwrap()
            .expect("Expect to find genesis block header in irys_db");
        ensure_genesis_header_version(&genesis_block).expect("genesis header must be version 1");

        // Find commitment ledger in system ledgers
        let commitment_ledger = genesis_block
            .system_ledgers
            .iter()
            .find(|e| e.ledger_id == SystemLedger::Commitment)
            .expect("Commitment ledger should exist in the genesis block");

        // Load all commitment transactions referenced in the ledger
        let mut commitments = Vec::new();
        for commitment_txid in commitment_ledger.tx_ids.iter() {
            let commitment_tx = database::commitment_tx_by_txid(&tx, commitment_txid)
                .expect("Expect to be able to read tx_header from db")
                .expect("Expect commitment transaction to be present in irys_db");

            commitments.push(commitment_tx);
        }

        drop(tx);

        (genesis_block, commitments)
    }

    async fn create_new_genesis_block(
        &self,
    ) -> eyre::Result<(IrysBlockHeader, Vec<CommitmentTransaction>, Arc<ChainSpec>)> {
        use crate::genesis_builder::{GenesisMinerEntry, build_signed_genesis_block};

        // Build a single-miner entry from the node's own config.
        // StorageSubmodulesConfig::load enforces >= 3 submodules for Genesis mode.
        let storage_submodule_config = StorageSubmodulesConfig::load(
            self.config.node_config.base_directory.clone(),
            self.config.node_config.node_mode,
        )
        .context("failed to load storage_submodules config for genesis node")?;
        let pledge_count = storage_submodule_config.submodule_paths.len() as u64;

        let miner_entry = GenesisMinerEntry {
            signing_key: self.config.node_config.mining_key.clone(),
            pledge_count,
        };

        let output = build_signed_genesis_block(&self.config, &[miner_entry]).await?;

        Ok((output.block, output.commitments, output.reth_chain_spec))
    }

    #[tracing::instrument(level = "trace", skip_all, fields(expected_genesis_hash))]
    async fn fetch_genesis_from_trusted_peer(
        &self,
        expected_genesis_hash: H256,
    ) -> (IrysBlockHeader, Vec<CommitmentTransaction>) {
        tracing::Span::current().record(
            "expected_genesis_hash",
            format_args!("{}", expected_genesis_hash),
        );

        // Get trusted peer from config
        let trusted_peer = &self
            .config
            .node_config
            .trusted_peers
            .first()
            .expect("expected at least one trusted peer in config")
            .api;

        info!("Fetching genesis block from trusted peer: {}", trusted_peer);

        let genesis_block = fetch_genesis_block(
            trusted_peer,
            self.config.node_config.max_peer_response_bytes,
        )
        .await
        .expect("expected genesis block from http api");

        // Check the header before its transactions. A wrong version, signature
        // or pinned hash must not start those requests.
        ensure_genesis_header_version(&genesis_block).expect("genesis header must be version 1");
        if !genesis_block.is_signature_and_poa_chunk_valid(&self.config.consensus) {
            panic!(
                "FATAL: Invalid genesis block signature or PoA chunk from trusted peer. Block hash: {} miner: {}",
                genesis_block.block_hash, genesis_block.miner_address
            );
        }
        if genesis_block.block_hash != expected_genesis_hash {
            panic!(
                "FATAL: Genesis block hash mismatch!\nExpected: {}\nReceived: {}\nCannot join network - wrong genesis block",
                expected_genesis_hash, genesis_block.block_hash
            );
        }

        let commitments = fetch_genesis_commitments(
            trusted_peer,
            &genesis_block,
            self.config.node_config.max_peer_response_bytes,
        )
        .await
        .expect("Must be able to read genesis commitment tx from trusted peer");

        (genesis_block, commitments)
    }

    /// Persists the genesis block and its associated commitment transactions to the database
    ///
    /// This function is called only during initial blockchain setup
    ///
    /// # Arguments
    /// * `genesis_block` - The genesis block header to persist
    /// * `genesis_commitments` - The commitment transactions associated with the genesis block
    ///
    /// # Returns
    /// * `eyre::Result<()>` - Success or error result of the database operations
    #[tracing::instrument(level = "trace", skip_all)]
    fn persist_genesis_block_and_commitments(
        &self,
        genesis_block: &IrysBlockHeader,
        genesis_commitments: &[CommitmentTransaction],
        irys_db: &DatabaseProvider,
    ) -> eyre::Result<()> {
        info!("Initializing database with genesis block and commitments");

        // Save genesis block to disk for reference
        if let Err(e) = save_genesis_block_to_disk(
            Arc::new(genesis_block.clone()),
            &self.config.node_config.base_directory,
        ) {
            warn!("Failed to save genesis block to disk: {}", e);
            // Continue even if saving to disk fails - not critical
        }

        // Single gated RW txn (consensus writer gate + irys-consensus scope).
        irys_db.update_eyre_at("chain.persist_genesis", |write_tx| {
            database::insert_block_header(write_tx, genesis_block)?;

            for commitment_tx in genesis_commitments {
                debug!("Persisting genesis commitment: {}", commitment_tx.id());
                database::insert_commitment_tx(write_tx, commitment_tx)?;
            }

            // Full sealing verifies genesis commitments match the header.
            let genesis_body = BlockBody {
                block_hash: genesis_block.block_hash,
                data_transactions: vec![],
                commitment_transactions: genesis_commitments.to_vec(),
            };
            let genesis_sealed = SealedBlock::new(
                genesis_block.clone(),
                genesis_body,
                self.config.consensus.chain_id,
            )?;
            BlockIndex::push_block(write_tx, &genesis_sealed, self.config.consensus.chunk_size)?;
            Ok(())
        })?;

        info!("Genesis block and commitments successfully persisted");
        Ok(())
    }

    /// Initializes the node (genesis or non-genesis)
    #[tracing::instrument(level = "trace", skip_all, fields(node.mode = ?self.config.node_config.node_mode))]
    pub async fn start(mut self) -> eyre::Result<IrysNodeCtx> {
        // Determine node startup mode (Copy, avoids borrowing self.config)
        let node_mode = self.config.node_config.node_mode;
        // Resolved before any service starts: once the lifecycle is running, a
        // failed startup must stop the node rather than return early.
        let api_probe_addr = Self::api_probe_addr(&self.config.node_config)?;

        // Use the irys_db already initialized in new()
        let irys_db = self.irys_db.clone();
        let block_index = BlockIndex::new(&self.config.node_config, irys_db.clone())
            .expect("initializing a new block index should be doable");

        // Gets or creates the genesis block and commitments regardless of node mode
        let (genesis_block, genesis_commitments, reth_chainspec) = self
            .get_or_create_genesis_info(&node_mode, &irys_db, &block_index)
            .await?;

        // Capture the genesis hash for network consensus
        let genesis_hash = genesis_block.block_hash;
        info!("Node starting with genesis hash: {}", genesis_hash);

        // Once genesis is known, pin expected_genesis_hash for P2P handshakes.
        // Pre-set pin must match built/loaded genesis (wrong network preset or DB).
        if let Some(expected) = self.config.consensus.expected_genesis_hash {
            eyre::ensure!(
                genesis_hash == expected,
                "genesis block hash {} does not match consensus.expected_genesis_hash {}; \
                 this node's genesis (built or loaded from the database) belongs to a \
                 different network than its consensus config — refusing to start",
                genesis_hash,
                expected,
            );
            info!(
                "expected_genesis_hash already set to {}, consensus hash: {}",
                expected,
                self.config.consensus.keccak256_hash()
            );
        } else {
            info!(
                "Setting expected_genesis_hash to {} (was None)",
                genesis_hash
            );
            self.config = self.config.clone().with_expected_genesis_hash(genesis_hash);
            info!(
                "Consensus config hash after update: {}",
                self.config.consensus.keccak256_hash()
            );
        }

        // Before genesis is persisted, Reth starts, or any drive opens: a
        // misconfigured genesis activation would cut every drive.
        crate::genesis_builder::ensure_genesis_matches_fission_activation(
            &self.config,
            &genesis_block,
            &genesis_commitments,
        )?;

        // Persist the genesis block to the block_index and db if it's not there already
        if block_index.num_blocks() == 0 {
            self.persist_genesis_block_and_commitments(
                &genesis_block,
                &genesis_commitments,
                &irys_db,
            )?;
        }

        // Genesis first-includes its commitments but, as the block-index head, never
        // flows through the migration metadata writer, so no commitment
        // dedup row is ever written for it. Backfill it here — the single seam that
        // runs on both fresh init (genesis just persisted above) and restart (genesis
        // already in the db) — so already-initialized nodes converge on upgrade
        // restart. The dedup's finalized lookup needs this row once genesis passes
        // the reorg floor.
        irys_database::backfill_genesis_commitment_included_height(&irys_db)?;

        #[cfg(feature = "nvidia")]
        {
            use irys_packing::cuda_config::{CUDAConfig, NvidiaGpuConfig};
            let device_count =
                NvidiaGpuConfig::get_device_count().map_err(|e| eyre::eyre!("{}", &e))?;
            // only check GPU0, we can only use a single GPU right now.
            let gpu_info = NvidiaGpuConfig::query_device(0).map_err(|e| eyre::eyre!("{}", &e))?;
            if device_count > 1 {
                warn!("Unable to use multiple GPUs right now - using device 0")
            }
            info!("Found 1 CUDA GPUs - {}", &gpu_info.device_name);
            let gpu_config = CUDAConfig::from_device_default()?;
            info!(
                "GPU packing: {} SMs x {} cores, {} threads per block",
                &gpu_config.sm_count, &gpu_config.cores_per_sm, &gpu_config.threads_per_block
            );
        }

        // VDF throughput check — measure this CPU against the chain's VDF
        // difficulty before committing to a full startup.
        // Skipped when sha_1s_difficulty is low (test configs use ~1000).
        //
        // A mining node must hold the one-step-per-second rate, so failing the
        // check aborts startup. A non-mining node has no such need: its local
        // VDF only serves as validation's fast path, and it follows the chain
        // from validated fast-forward steps without one. Such a node therefore
        // starts, and gives up only the free-run, and only once it is slow
        // enough for the free-run to cost more than it earns — see
        // [`vdf_free_run_allowed`].
        //
        // This is the `Auto` verdict. `vdf.free_run` overrides it below, so the
        // benchmark still runs and reports even when the operator has decided.
        let mut benchmark_allows_free_run = true;
        if self.config.vdf.sha_1s_difficulty >= 1_000_000 {
            let vdf_config = &self.config.vdf;
            let hashes_per_step = vdf_config.sha_1s_difficulty;
            let num_checkpoints = vdf_config.num_checkpoints_in_vdf_step;
            let iterations_per_checkpoint = vdf_config.num_iterations_per_checkpoint();
            let block_time_secs = self.config.consensus.difficulty_adjustment.block_time;
            // VDF target: 1 step per second, so steps_per_block == block_time
            let steps_per_block = block_time_secs;
            let target_step_ms = 1_000_u128;
            let target_block_ms = block_time_secs as u128 * 1_000;

            // Run a single VDF step and measure wall-clock time
            let mut seed = H256::random();
            let salt = U256::from(1_u64);
            let mut checkpoints = vec![H256::default(); num_checkpoints];

            let start = std::time::Instant::now();
            vdf_sha(
                salt,
                &mut seed,
                num_checkpoints,
                iterations_per_checkpoint,
                &mut checkpoints,
            );
            let elapsed = start.elapsed();
            let hashes_per_sec = (hashes_per_step as f64 / elapsed.as_secs_f64()) as u64;

            let step_duration_secs = elapsed.as_secs_f64();
            let step_duration_ms = elapsed.as_millis();
            let block_duration_ms = step_duration_ms * steps_per_block as u128;

            // Mining efficiency: how much of each VDF step window is available
            // for mining. If a step takes 1.5s instead of the 1.0s target,
            // the miner receives seeds late and loses 33% of mining time.
            let mining_efficiency = (1.0 / step_duration_secs).min(1.0);
            let efficiency_pct = (mining_efficiency * 100.0) as u32;

            info!(
                "VDF benchmark: {hashes_per_sec} H/s, {hashes_per_step} hashes/step, \
                 {step_duration_ms}ms/step (target {target_step_ms}ms), \
                 {block_duration_ms}ms/block (target {target_block_ms}ms), \
                 {steps_per_block} steps/block, \
                 mining efficiency {efficiency_pct}%"
            );

            if block_duration_ms > target_block_ms {
                let ratio = block_duration_ms as f64 / target_block_ms as f64;
                let node_mode = self.config.node_config.node_mode;
                if node_mode.mines() {
                    error!(
                        "This CPU cannot keep up with the chain. \
                         VDF requires {hashes_per_step} hashes/step ({steps_per_block} steps/block), \
                         but this CPU only manages {hashes_per_sec} H/s. \
                         Block would take {block_duration_ms}ms vs {target_block_ms}ms target \
                         ({ratio:.1}x too slow). The node will fall behind and be unable to \
                         validate blocks."
                    );
                    return Err(eyre::eyre!(
                        "VDF throughput check failed: {hashes_per_sec} H/s, need \
                         {hashes_per_step} hashes/step to keep up with {block_time_secs}s blocks."
                    ));
                }

                let stall_budget = Duration::from_secs(vdf_config.progress_timeout_secs);
                benchmark_allows_free_run = vdf_free_run_allowed(
                    elapsed,
                    Duration::from_millis(target_step_ms as u64),
                    stall_budget,
                );
                if benchmark_allows_free_run {
                    warn!(
                        "VDF step takes {step_duration_ms}ms against a {target_step_ms}ms target \
                         ({ratio:.1}x slower than chain rate). node_mode {node_mode:?} does not \
                         mine, so this only slows validation's local fast path. The node follows \
                         the chain normally."
                    );
                } else {
                    warn!(
                        "VDF step takes {step_duration_ms}ms, past the free-run cutoff: \
                         {MAX_FREE_RUN_STEP_MULTIPLE}x the {target_step_ms}ms target, and it must \
                         stay under the {stall_budget:?} vdf.progress_timeout_secs budget. Local \
                         VDF free-run is disabled: at this rate it would starve the fast-forward \
                         drain rather than serve as validation's fast path, and a step outlasting \
                         the budget would freeze the step counter. node_mode {node_mode:?} does \
                         not mine, so the node follows the chain from validated fast-forward \
                         steps instead — a supported way to run a non-mining node, not a fault."
                    );
                }
            } else if efficiency_pct < 100 {
                warn!(
                    "VDF step takes {step_duration_ms}ms (target {target_step_ms}ms). \
                     Mining will operate at {efficiency_pct}% efficiency. \
                     VDF difficulty is {hashes_per_step} hashes/step but this CPU achieves \
                     {hashes_per_sec} H/s. Consider a CPU with faster sequential SHA-256 \
                     performance."
                );
            } else {
                info!("VDF throughput OK: mining at full efficiency");
            }
        }

        // Resolve the operator's choice against what the benchmark measured. An
        // explicit setting wins, and says so when it disagrees — an override that
        // silently contradicts the measurement is the one thing an operator
        // debugging VDF behaviour must not have to guess at.
        let vdf_free_run = match self.config.vdf.free_run {
            VdfFreeRun::Auto => benchmark_allows_free_run,
            VdfFreeRun::Enabled => {
                if !benchmark_allows_free_run {
                    warn!(
                        "vdf.free_run = \"Enabled\" overrides a benchmark that measured this \
                         machine too slow to free-run safely. A step outlasting \
                         vdf.progress_timeout_secs freezes the step counter and panics the \
                         process. Set \"Auto\" to defer to the benchmark, or \"Disabled\" to \
                         follow the chain from fast-forward steps."
                    );
                }
                true
            }
            VdfFreeRun::Disabled => {
                info!(
                    "vdf.free_run = \"Disabled\": the local VDF will not compute steps and will \
                     follow the chain from validated fast-forward steps."
                );
                false
            }
        };

        let runtime_handle = self.runtime_handle.unwrap_or_else(Handle::current);

        let reth_runtime = RuntimeBuilder::new(
            RuntimeConfig::default()
                .with_tokio(TokioConfig::existing_handle(runtime_handle.clone())),
        )
        .build()?;

        let (shutdown_tx, shutdown_rx) = tokio::sync::mpsc::channel::<ShutdownReason>(1);
        let (irys_node_ctx_tx, mut irys_node_ctx_rx) =
            oneshot::channel::<eyre::Result<IrysNodeCtx>>();
        let irys_provider = reth_provider::create_provider();
        let shutdown_token = CancellationToken::new();

        // read the latest block info
        let (latest_block_height, latest_block) = read_latest_block_data(&block_index, &irys_db);
        let task_executor = reth_runtime.clone();

        let mut lifecycle_handle = runtime_handle.spawn(
            Self::node_lifecycle(
                self.config.clone(),
                Arc::clone(&latest_block),
                latest_block_height,
                genesis_hash,
                shutdown_rx,
                irys_node_ctx_tx,
                irys_provider.clone(),
                reth_runtime,
                reth_chainspec.clone(),
                task_executor.clone(),
                self.http_listener,
                irys_db,
                block_index,
                self.gossip_listener,
                runtime_handle.clone(),
                shutdown_token.clone(),
            )
            .in_current_span(),
        );

        let mut ctx = await_lifecycle_init(&mut irys_node_ctx_rx, &mut lifecycle_handle).await?;
        ctx.lifecycle_handle = Arc::new(std::sync::Mutex::new(Some(lifecycle_handle)));
        ctx.shutdown_sender = shutdown_tx;
        ctx.shutdown_token = shutdown_token;
        ctx.vdf_free_run = vdf_free_run;
        let node_config = &ctx.config.node_config;

        // Log startup information
        info!(
            target = "started-node",
            "Started node! ({:?})\nMining address: {}\nReth Peer ID: {}\nHTTP: {}:{},\nGossip: {}:{}\nReth peering: {}:{}",
            &node_mode,
            &ctx.config.node_config.miner_address().to_base58(),
            ctx.reth_handle.network.peer_id(),
            node_config.http.bind_ip(&node_config.network_defaults),
            &node_config.http.bind_port,
            node_config.gossip.bind_ip(&node_config.network_defaults),
            &node_config.gossip.bind_port,
            node_config
                .reth
                .network
                .bind_ip(&node_config.network_defaults),
            &node_config.reth.network.bind_port,
        );

        // This is going to resolve instantly for a genesis node with 0 blocks,
        //  going to wait for sync otherwise.
        if let Err(err) = ctx.sync_service_facade.initial_sync().await {
            // Stop before returning: dropping the context instead leaves the API
            // and gossip servers answering while the services behind them go away.
            error!(error = ?err, "Initial sync failed during startup");
            ctx.stop(ShutdownReason::InitialSyncFailed).await;
            return Err(eyre::Report::new(err).wrap_err("initial sync failed during node startup"));
        }

        info!(
            startup.phase = "api_ready_wait",
            api.addr = %api_probe_addr,
            timeout = ?API_SERVER_READY_TIMEOUT,
            "Waiting for API server readiness"
        );
        if let Err(err) = Self::wait_for_api_ready(api_probe_addr, API_SERVER_READY_TIMEOUT).await {
            error!(error = ?err, "API server failed readiness check during startup");
            ctx.stop(ShutdownReason::ApiReadinessFailed).await;
            return Err(err.wrap_err("API server did not become ready during node startup"));
        }

        // Call stake_and_pledge after mempool service is initialized
        if ctx.config.node_config.stake_pledge_drives {
            let block_tree_guard = ctx.block_tree_guard.clone();
            let service_senders = ctx.service_senders.clone();
            let config = ctx.config.clone();
            let storage_modules = ctx.storage_modules_guard.clone();
            let mempool_pledge_provider = ctx.mempool_pledge_provider.clone();
            let sync_state = ctx.sync_state.clone();
            let gossip_client = ctx.gossip_data_handler.gossip_client.clone();
            let peer_list = ctx.peer_list.clone();
            let shutdown_token = ctx.shutdown_token.clone();
            // this is a task as we don't want to block startup, & it lets us gossip blocks to the peer in the auto_stake_pledge test so it syncs to the network tip
            runtime_handle.spawn(async move {
                // wait for sync to complete so gossiped blocks are pre-validated
                let _ = sync_state.wait_for_sync().await;
                // The anchor and the pledge count come from the canonical chain. If
                // blocks are still missing, the anchor can be too old and the count
                // too low, and the network rejects the commitments.
                // Operators can share one list of trusted peers, so it can contain this
                // node. Its own tip proves nothing.
                let own_address = config.node_config.peer_address();
                let mut trusted_peers = config.node_config.trusted_peers.clone();
                trusted_peers.retain(|peer| {
 peer.gossip != own_address.gossip && peer.api != own_address.api });
                let caught_up = wait_for_peer_tip(
                    &trusted_peers,
                    &peer_list,
                    &gossip_client,
                    config.consensus.chain_id,
                    || {
                        block_tree_guard
                            .read()
                            .get_latest_canonical_entry()
                            .header()
                            .cumulative_diff
                    },
                );
                tokio::select! {
                    () = shutdown_token.cancelled() => return,
                    () = caught_up => {}
                }
                let mut validation_tracker =
                    BlockValidationTracker::new(block_tree_guard.clone(), service_senders);
                // Wait for any pending blocks to finish validating so the canonical
                // tip is stable before we pick an anchor. This task is detached
                // (no JoinHandle held); log and return instead of panicking so
                // an auto-stake/pledge failure does not silently terminate the
                // task or take down the runtime.
                if let Err(e) = validation_tracker
                    .wait_for_validation()
                    .await
                    .context("Unable to wait for validation to finish")
                {
                    tracing::error!(error = ?e, "auto stake/pledge: aborting before anchor selection");
                    return;
                }

                // Anchor commitments at `tip - block_migration_depth`. This
                // satisfies both anchor windows simultaneously:
                //   * mempool ingress (`latest_height - tx_anchor_expiry_depth`
                //     <= anchor_height), which the stale pre-sync `latest_block`
                //     used to violate on long-syncing nodes (InvalidAnchor at
                //     submit), and
                //   * block-production selection in `tx_selector`, which also
                //     requires `anchor_height <= latest_height - block_migration_depth`
                //     and would reject the bare tip as "too new" until the chain
                //     advances another `block_migration_depth` blocks.
                // Saturating-sub so chains shorter than `block_migration_depth`
                // (e.g. tests with just genesis + a couple blocks) fall back to
                // the oldest in-memory entry, which is genesis in practice.
                let (anchor_hash, anchor_height, tip_height) = {
                    let btrg = block_tree_guard.read();
                    let chain = &btrg.get_canonical_chain().0;
                    let tip_idx = chain.len().saturating_sub(1);
                    let tip = &chain[tip_idx];
                    let depth = usize::try_from(config.consensus.block_migration_depth)
                        .expect("block_migration_depth u32 fits usize");
                    let anchor_idx = tip_idx.saturating_sub(depth);
                    let anchor = &chain[anchor_idx];
                    (anchor.block_hash(), anchor.height(), tip.height())
                };
                debug!(
                    "Checking stakes & pledges at tip height {tip_height}, \
                     anchoring at height {anchor_height} (hash {anchor_hash})"
                );
                if let Err(e) = stake_and_pledge(
                    &config,
                    block_tree_guard,
                    storage_modules,
                    anchor_hash,
                    mempool_pledge_provider,
                )
                .await
                .context("Unable to automatically stake & pledge")
                {
                    tracing::error!(error = ?e, "auto stake/pledge failed");
                }
            });
        }

        // spawn a task to periodically log system info
        {
            use irys_actors::MempoolServiceMessage;

            let block_index = ctx.block_index_guard.clone();
            let block_tree = ctx.block_tree_guard.clone();
            let peer_list = ctx.peer_list.clone();
            let sync_state = ctx.sync_state.clone();
            let started_at = ctx.started_at;
            let mining_address = ctx.config.node_config.miner_address();
            let chain_id = ctx.config.consensus.chain_id;
            // let mempool_tx = ctx.service_senders.mempool.clone();
            let (tx, rx) = oneshot::channel();
            let mempool = async {
                ctx.service_senders
                    .mempool
                    .send_traced(MempoolServiceMessage::GetState(tx))?;
                eyre::Ok(rx.await?)
            }
            .await;
            let mempool = match mempool {
                Ok(mempool) => mempool,
                Err(err) => {
                    error!(error = ?err, "Mempool service unavailable during startup");
                    ctx.stop(ShutdownReason::ServiceExited).await;
                    return Err(err.wrap_err("mempool service unavailable during node startup"));
                }
            };
            let config = ctx.config.clone();
            let vdf_controller = ctx.vdf_controller.clone();
            let storage_modules_guard = ctx.storage_modules_guard.clone();
            let chunk_ingress_state = ctx.chunk_ingress_state.clone();
            let irys_db_for_metrics = ctx.db.clone();
            // use executor so we get automatic termination when the node starts to shut down
            task_executor.spawn_task(async move {
                let mut interval = tokio::time::interval(Duration::from_secs(60));

                loop {
                    interval.tick().await;

                    let info = match irys_domain::get_node_info(
                        &block_index,
                        &block_tree,
                        &peer_list,
                        &sync_state,
                        started_at,
                        mining_address,
                        chain_id,
                        config.consensus.keccak256_hash(),
                    )
                    .await
                    {
                        Ok(info) => info,
                        Err(e) => {
                            tracing::warn!(error = %e, "failed to retrieve node info");
                            continue;
                        }
                    };

                    let pl_info = peer_list
                        .all_peers_sorted_by_score()
                        .into_iter()
                        .map(|(_, i)| i)
                        .collect::<Vec<_>>();

                    let mempool_status = mempool.get_status(&config.node_config, &chunk_ingress_state).await;

                    info!(
                    target = "node-state",
                    node_version = %irys_types::get_version(),
                    "Info:\n{:#?}\nPeer List: {:#?}\nMempool: pending_chunks: {}, pending_submit_txs: {}, pending_pledges: {}", &info, &pl_info, mempool_status.pending_chunks_count, mempool_status.data_tx_count, mempool_status.pending_pledges_count
                );

                    metrics::record_block_height(info.height);
                    metrics::record_peer_count(info.peer_count);
                    metrics::record_pending_chunks(mempool_status.pending_chunks_count as u64);
                    metrics::record_pending_data_txs(mempool_status.data_tx_count as u64);
                    metrics::record_sync_state(!info.is_syncing);
                    metrics::record_node_up();
                    metrics::record_node_uptime();
                    irys_vdf::metrics::record_vdf_mining_enabled(vdf_controller.is_enabled());
                    let modules = storage_modules_guard.read();
                    let total = modules.len() as u64;
                    let assigned = modules
                        .iter()
                        .filter(|sm| sm.partition_assignment().is_some())
                        .count() as u64;
                    for module in modules.iter() {
                        module.report_index_metrics();
                    }
                    drop(modules);
                    metrics::record_storage_modules_total(total);
                    metrics::record_partitions_assigned(assigned);
                    metrics::record_partitions_unassigned(total - assigned);

                    // Counterpart to Reth's metrics_hooks() throttled
                    // report_metrics() — that hook only covers Reth's DB.
                    // Surfaces freelist, table sizes, and timed-out-reader
                    // gauges so MDBX contention shows up alongside the per-tx
                    // commit-latency histograms. Run for both Irys envs so the
                    // cache DB (added in V4) gets the same observability.
                    use irys_database::db_metrics::report_db_gauges;
                    use irys_database::scoped_tx::{Cache, Consensus};
                    report_db_gauges::<Consensus>(irys_db_for_metrics.consensus().as_ref());
                    report_db_gauges::<Cache>(irys_db_for_metrics.cache().as_ref());
                }
            });
        }

        Ok(ctx)
    }

    fn api_probe_addr(node_config: &NodeConfig) -> eyre::Result<SocketAddr> {
        let bind_ip = node_config.http.bind_ip(&node_config.network_defaults);
        let parsed_ip: IpAddr = bind_ip
            .parse()
            .wrap_err_with(|| format!("invalid HTTP bind IP for readiness probe: {bind_ip}"))?;
        let probe_ip = match parsed_ip {
            IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
            ip => ip,
        };

        Ok(SocketAddr::new(probe_ip, node_config.http.bind_port))
    }

    async fn wait_for_api_ready(addr: SocketAddr, timeout: Duration) -> eyre::Result<()> {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(250))
            .timeout(Duration::from_millis(250))
            .build()?;
        let url = format!("http://{addr}/{API_VERSION}/ready");
        let started_at = tokio::time::Instant::now();
        let deadline = started_at + timeout;

        loop {
            match client.get(&url).send().await {
                Ok(response) if response.status().is_success() => {
                    info!(
                        startup.phase = "api_ready",
                        api.addr = %addr,
                        elapsed_ms = started_at.elapsed().as_millis(),
                        "API server readiness confirmed"
                    );
                    return Ok(());
                }
                Ok(response) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(eyre::eyre!(
                            "API server at {addr} did not become ready within {timeout:?} (unexpected status {})",
                            response.status()
                        ));
                    }
                }
                Err(error) => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(eyre::eyre!(
                            "API server at {addr} did not become ready within {timeout:?} ({error})"
                        ));
                    }
                }
            }

            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Single async lifecycle task that replaces the old init_services_thread + init_reth_thread.
    /// Performs reth startup, service init, runs until exit, then performs ordered shutdown.
    #[tracing::instrument(level = "trace", skip_all, fields(block.hash = %latest_block.block_hash, block.height = %latest_block.height))]
    async fn node_lifecycle(
        config: Config,
        latest_block: Arc<IrysBlockHeader>,
        latest_block_height: u64,
        genesis_hash: H256,
        mut shutdown_rx: tokio::sync::mpsc::Receiver<ShutdownReason>,
        irys_node_ctx_tx: oneshot::Sender<eyre::Result<IrysNodeCtx>>,
        irys_provider: IrysRethProvider,
        reth_runtime: reth::tasks::Runtime,
        reth_chainspec: Arc<ChainSpec>,
        task_exec: TaskExecutor,
        http_listener: TcpListener,
        irys_db: DatabaseProvider,
        block_index: BlockIndex,
        gossip_listener: TcpListener,
        runtime_handle: Handle,
        shutdown_token: CancellationToken,
    ) -> ShutdownReason {
        // Phase 0: Fetch initial oracle prices. A failure here must return
        // before reth or any service starts, so nothing needs shutdown.
        let price_oracle_instances = match Self::fetch_initial_oracle_prices(&config).await {
            Ok(instances) => instances,
            Err(err) => {
                let reason = format!("{err:?}");
                error!(error = ?err, "Failed to fetch initial oracle prices");
                let _ = irys_node_ctx_tx.send(Err(err));
                return ShutdownReason::FatalError(reason);
            }
        };

        // Phase 1: Start reth (sequential)
        let exec = reth_runtime.clone();
        let (node_handle, reth_node) = match start_reth_node(
            exec,
            reth_chainspec,
            config.clone(),
            latest_block.evm_block_hash,
            latest_block_height,
        )
        .in_current_span()
        .await
        {
            Ok(result) => result,
            Err(e) => {
                let err = e.wrap_err(format!(
                    "start_reth_node failed at block height {latest_block_height}"
                ));
                let reason = format!("{err:?}");
                error!(error = ?err, "Failed to start reth node");
                let _ = irys_node_ctx_tx.send(Err(err));
                return ShutdownReason::FatalError(reason);
            }
        };

        // Phase 2: Init services (sequential, receives reth_node directly)
        let (irys_node_ctx, actix_server, vdf_exit_token, gossip_service_handle, service_set) =
            match Self::init_services(
                &config,
                genesis_hash,
                reth_node,
                block_index,
                latest_block,
                irys_provider.clone(),
                &task_exec,
                http_listener,
                irys_db,
                gossip_listener,
                price_oracle_instances,
                runtime_handle.clone(),
                shutdown_token.clone(),
            )
            .in_current_span()
            .await
            {
                Ok(result) => result,
                Err(e) => {
                    let err = e.wrap_err("init_services failed");
                    let reason = format!("{err:?}");
                    error!(error = ?err, "Failed to initialize services");
                    // Tasks init_services already spawned (the supply state
                    // backfill) hold child tokens of this one. Stop them, as
                    // the normal shutdown does, before reporting the error.
                    shutdown_token.cancel();
                    let _ = irys_node_ctx_tx.send(Err(err));
                    return ShutdownReason::FatalError(reason);
                }
            };

        // Spawn the actix API server so its future gets polled and it accepts connections.
        // (The gossip server is spawned separately via spawn_p2p_server_watcher_task.)
        let api_server_handle = actix_server.handle();
        let mut actix_task = runtime_handle.spawn(actix_server);

        // Send IrysNodeCtx back to start()
        let early_shutdown = match irys_node_ctx_tx.send(Ok(irys_node_ctx)) {
            Ok(()) => None,
            Err(_) => {
                error!("IrysNodeCtx receiver dropped before context could be sent");
                Some(ShutdownReason::FatalError(
                    "IrysNodeCtx receiver dropped".into(),
                ))
            }
        };

        // Phase 3: Run until exit signal
        let mut service_set = std::pin::pin!(service_set);
        let task_manager_handle = reth_runtime.take_task_manager_handle();
        let reth_exit = std::pin::pin!(node_handle.node_exit_future);

        let shutdown_reason = if let Some(reason) = early_shutdown {
            reason
        } else {
            tokio::select! {
                _ = &mut service_set => {
                    ShutdownReason::ServiceExited
                },
                res = async {
                    match task_manager_handle {
                        Some(handle) => handle.await.ok(),
                        None => std::future::pending().await,
                    }
                } => {
                    let _ = res;
                    ShutdownReason::RethTaskManager
                },
                _ = reth_exit => {
                    ShutdownReason::RethExit
                },
                // VDF thread exit (poisoned-lock graceful return, panic, or
                // unexpected return) — without this arm, the node continues
                // running mining-less but appears healthy.
                _ = vdf_exit_token.cancelled() => {
                    ShutdownReason::VdfExited
                },
                _ = shutdown_token.cancelled() => {
                    ShutdownReason::CancellationToken
                },
                reason = shutdown_rx.recv() => {
                    reason.unwrap_or(ShutdownReason::ShutdownChannelClosed)
                },
                _ = tokio::signal::ctrl_c() => {
                    ShutdownReason::CtrlC
                },
            }
        };

        info!("Lifecycle task shutting down: {}", shutdown_reason);

        // Phase 4: Ordered shutdown
        // Cancel the shutdown token so all subsystems (VDF, actors, backfill) see it
        // regardless of which select arm triggered the shutdown (ctrl_c, reth_exit, etc.).
        shutdown_token.cancel();

        info!(
            shutdown.phase = "api_stop_graceful",
            "Lifecycle shutdown phase"
        );
        let api_stopped_gracefully =
            match tokio::time::timeout(API_SERVER_STOP_TIMEOUT, api_server_handle.stop(true)).await
            {
                Ok(()) => {
                    debug!("API server stopped gracefully");
                    true
                }
                Err(_) => {
                    warn!("API server graceful stop timed out after {API_SERVER_STOP_TIMEOUT:?}");
                    false
                }
            };

        if !api_stopped_gracefully {
            warn!("Forcing API server shutdown");
            info!(
                shutdown.phase = "api_stop_forced",
                "Lifecycle shutdown phase"
            );
            let forced_stop = api_server_handle.stop(false);
            tokio::pin!(forced_stop);
            match tokio::time::timeout(FORCED_API_SERVER_STOP_TIMEOUT, &mut forced_stop).await {
                Ok(()) => debug!("API server force-stop completed"),
                Err(_) => warn!(
                    "API server force-stop did not return within {FORCED_API_SERVER_STOP_TIMEOUT:?}; proceeding to task join"
                ),
            }
        }

        info!(shutdown.phase = "api_join", "Lifecycle shutdown phase");
        match tokio::time::timeout(ACTIX_TASK_JOIN_TIMEOUT, &mut actix_task).await {
            Ok(Ok(Ok(()))) => debug!("API server task exited"),
            Ok(Ok(Err(e))) => error!("API server task exited with error: {:?}", e),
            Ok(Err(e)) => error!("API server task panicked: {:?}", e),
            Err(_) => {
                warn!("API server task did not exit within {ACTIX_TASK_JOIN_TIMEOUT:?}; aborting");
                actix_task.abort();
                match actix_task.await {
                    Ok(Ok(())) => warn!("API server task completed after abort request"),
                    Ok(Err(e)) => {
                        warn!(
                            "API server task exited with error after abort request: {:?}",
                            e
                        )
                    }
                    Err(e) if e.is_cancelled() => {
                        warn!("API server task aborted after join timeout")
                    }
                    Err(e) => error!("API server task failed after abort: {:?}", e),
                }
            }
        }

        // Stop gossip
        info!(shutdown.phase = "gossip_stop", "Lifecycle shutdown phase");
        match tokio::time::timeout(GOSSIP_STOP_TIMEOUT, gossip_service_handle.stop()).await {
            Ok(Ok(())) => info!("Gossip service stopped"),
            Ok(Err(e)) => warn!("Gossip service already stopped: {:?}", e),
            Err(_) => error!("Gossip service stop timed out after {GOSSIP_STOP_TIMEOUT:?}"),
        }

        // Wait for VDF thread. The CancelOnDrop guard inside the spawned
        // thread cancels this token on any exit (clean return, poisoned-lock
        // graceful exit, or panic via Drop unwind), so an immediate
        // resolution here means the VDF thread is fully done.
        info!(shutdown.phase = "vdf_wait", "Lifecycle shutdown phase");
        debug!("Waiting for VDF thread to finish");
        match tokio::time::timeout(VDF_THREAD_TIMEOUT, vdf_exit_token.cancelled()).await {
            Ok(()) => debug!("VDF thread finished"),
            Err(_) => error!("VDF thread did not finish within {VDF_THREAD_TIMEOUT:?}"),
        }

        // Graceful shutdown of actor services
        info!(shutdown.phase = "service_set", "Lifecycle shutdown phase");
        service_set.graceful_shutdown().await;
        debug!("Shutting down the rest of the reth jobs in case there are unfinished ones");

        // Graceful shutdown of reth tasks — sync spin loop, so run on a blocking thread
        // (mirrors master's dedicated OS thread behavior)
        info!(shutdown.phase = "reth_shutdown", "Lifecycle shutdown phase");
        let reth_rt = reth_runtime.clone();
        if let Err(e) = tokio::task::spawn_blocking(move || reth_rt.graceful_shutdown()).await {
            error!(
                shutdown.phase = "reth_shutdown",
                "Reth graceful shutdown task failed: {e:?}"
            );
        }

        // Close reth DB (MDBX close is sync, use spawn_blocking)
        info!(shutdown.phase = "db_close", "Lifecycle shutdown phase");
        let reth_node_for_close = node_handle.node;
        if let Err(e) = tokio::task::spawn_blocking(move || {
            reth_node_for_close.provider.database.db.close();
            reth_provider::cleanup_provider(&irys_provider);
        })
        .await
        {
            error!(shutdown.phase = "db_close", "DB close task failed: {e:?}");
        }

        info!("Lifecycle task finished with reason: {}", shutdown_reason);
        shutdown_reason
    }

    #[tracing::instrument(level = "trace", skip_all, fields(block.hash = %latest_block.block_hash, block.height = %latest_block.height))]
    async fn init_services(
        config: &Config,
        genesis_hash: H256,
        reth_node: RethNode,
        block_index: BlockIndex,
        latest_block: Arc<IrysBlockHeader>,
        irys_provider: IrysRethProvider,
        task_exec: &TaskExecutor,
        http_listener: TcpListener,
        irys_db: DatabaseProvider,
        gossip_listener: TcpListener,
        price_oracle_instances: Vec<Arc<SingleOracle>>,
        runtime_handle: tokio::runtime::Handle,
        shutdown_token: CancellationToken,
    ) -> eyre::Result<(
        IrysNodeCtx,
        Server,
        CancellationToken,
        ServiceHandleWithShutdownSignal,
        ServiceSet,
    )> {
        // initialize the databases
        let (reth_node, reth_db) = init_reth_db(reth_node)?;
        debug!("Reth DB initialized");
        let reth_node_adapter = IrysRethNodeAdapter::new(reth_node.clone().into());

        // initialize packing service early
        let packing_service =
            irys_actors::packing_service::PackingService::new(Arc::new(config.clone()));
        // start service senders/receivers with packing sender
        let (service_senders, receivers) = ServiceSenders::new();
        // attach the receiver loop and obtain a handle for waiters/tests
        let packing_handle = packing_service.attach_receiver_loop(
            runtime_handle.clone(),
            receivers.packing,
            service_senders.packing_sender.clone(),
        );

        // create the block reward curve
        let reward_curve = Arc::new(irys_actors::block_reward::reward_curve_from_config(
            &config.consensus,
        ));

        // Initialize supply state for tracking cumulative emissions
        let supply_state = Arc::new(SupplyState::new(&config.node_config)?);
        let supply_state_guard = SupplyStateReadGuard::new(supply_state.clone());

        let block_index_guard = BlockIndexReadGuard::new(block_index.clone());

        // Create cancellation token as child of the top-level shutdown token
        let backfill_cancel = shutdown_token.child_token();

        // Notify to signal backfill completion for clean shutdown
        let backfill_complete = Arc::new(tokio::sync::Notify::new());

        // Spawn async task to backfill historical supply state
        {
            let supply_state_for_backfill = supply_state.clone();
            let block_index_for_backfill = block_index_guard.clone();
            let db_for_backfill = irys_db.clone();
            let reward_curve_for_backfill = Arc::clone(&reward_curve);
            let block_time_secs = config.consensus.difficulty_adjustment.block_time;
            let cancel_for_task = backfill_cancel.clone();
            let backfill_complete_signal = backfill_complete.clone();
            let backfill_handle = runtime_handle.spawn(async move {
                irys_actors::supply_state_calculator::backfill_supply_state(
                    supply_state_for_backfill,
                    block_index_for_backfill,
                    db_for_backfill,
                    reward_curve_for_backfill,
                    block_time_secs,
                    cancel_for_task,
                )
                .await
            });

            // Monitor backfill task - panic the node on failure.
            // Backfill errors indicate data integrity issues (missing blocks, database corruption)
            // that require investigation and won't self-resolve.
            runtime_handle.spawn(async move {
                let result = backfill_handle.await;
                // Signal completion before potential panic to allow clean shutdown path
                backfill_complete_signal.notify_one();
                match result {
                    Ok(Ok(())) => {
                        tracing::info!("Supply state backfill completed successfully");
                    }
                    Ok(Err(e)) => {
                        panic!(
                            "FATAL: Supply state backfill failed: {}. \
                            This indicates data integrity issues that require investigation.",
                            e
                        );
                    }
                    Err(join_error) => {
                        panic!(
                            "FATAL: Supply state backfill task panicked: {}. \
                            This indicates data integrity issues that require investigation.",
                            join_error
                        );
                    }
                }
            });
        }

        // use the Tokio-native mining bus from ServiceSenders
        let mining_bus = service_senders.mining_bus();

        // start the epoch service
        let replay_data =
            EpochReplayData::query_replay_data(&irys_db, &block_index_guard, config).await?;

        let storage_submodules_config = StorageSubmodulesConfig::load(
            config.node_config.base_directory.clone(),
            config.node_config.node_mode,
        )?;

        // One breaker for the pull client and the inactive-peer health client.
        // A health reply must close the breaker that gates pulls and pushes.
        let gossip_circuit_breaker: CircuitBreakerManager<IrysPeerId> =
            CircuitBreakerManager::new(CircuitBreakerConfig::p2p_defaults());
        let p2p_service = P2PService::with_circuit_breaker(
            config.node_config.miner_address(),
            config.peer_id(),
            &config.consensus,
            receivers.gossip_broadcast,
            runtime_handle.clone(),
            config.node_config.max_peer_response_bytes,
            gossip_circuit_breaker.clone(),
        );
        let sync_state = p2p_service.sync_state.clone();

        // Restore the block tree cache (synchronous DB read during startup)
        let block_tree_cache = Arc::new(RwLock::new(BlockTree::restore_from_db(
            block_index_guard.clone(),
            replay_data,
            irys_db.clone(),
            config.clone(),
        )?));

        // Start reth service — needs a BlockTreeReadGuard created from the cache
        // before the cache Arc is moved into the block tree service.
        let reth_block_tree_guard = BlockTreeReadGuard::new(Arc::clone(&block_tree_cache));
        let reth_service_task = init_reth_service(
            &irys_db,
            reth_node_adapter.clone(),
            reth_block_tree_guard,
            receivers.reth_service,
            runtime_handle.clone(),
        );
        debug!("Reth service initialized");
        // Get the correct Reth peer info
        let (peering_tx, peering_rx) = oneshot::channel();
        service_senders
            .reth_service
            .send_traced(RethServiceMessage::GetPeeringInfo {
                response: peering_tx,
            })
            .map_err(|e| eyre::eyre!("Failed to send GetPeeringInfo to Reth service: {}", e))?;
        let reth_peering = tokio::time::timeout(std::time::Duration::from_secs(30), peering_rx)
            .await
            .map_err(|_| eyre::eyre!("Timed out waiting for Reth peering info (30s)"))?
            .map_err(|_| {
                eyre::eyre!("Reth service channel closed before responding with peering info")
            })??;

        // overwrite config as we now have reth peering information
        // TODO: Consider if starting the reth service should happen outside of init_services() instead of overwriting config here
        let mut node_config = config.node_config.clone();
        node_config.reth.network.peer_id = reth_peering.peer_id;
        node_config.reth.network.bind_ip = Some(reth_peering.peering_tcp_addr.ip().to_string());
        node_config.reth.network.bind_port = reth_peering.peering_tcp_addr.port();

        if node_config.reth.network.public_port == 0 {
            node_config.reth.network.public_port = reth_peering.peering_tcp_addr.port();
        }

        // Preserve the runtime-resolved consensus (especially expected_genesis_hash) when
        // rebuilding Config for updated reth networking values.
        node_config.consensus = ConsensusOptions::Custom(config.consensus.clone());
        let config = Config::new(node_config, config.peer_id());

        // Construct the block migration service
        let block_migration_service = BlockMigrationService::new(
            irys_db.clone(),
            block_index_guard.clone(),
            Some(supply_state.clone()),
            Arc::clone(&reward_curve),
            config.consensus.difficulty_adjustment.block_time,
            config.data_tree_geometry(),
            config.consensus.epoch.num_blocks_in_epoch,
            config.consensus.block_tree_depth,
            u64::from(config.consensus.block_migration_depth),
            Arc::clone(&block_tree_cache),
            service_senders.chunk_migration.clone(),
            service_senders.packing_sender(),
            service_senders.storage_modules.clone(),
            // Same gate as `/internal/*` and the durable producer: skip the
            // 10k-entry de-dup seed when the stream is not written.
            config.node_config.http.expose_internal_api,
        );

        // Create the VDF state before the block tree service: its re-anchor
        // gate reads the live step through the read-only handle. The DB/header
        // seed replay lives in irys-chain (DbVdfSeedSource); irys-vdf only sees
        // the VdfSeedSource trait. Borrow block_index/irys_db here —
        // block_index is moved later (init_block_producer).
        let is_vdf_mining_enabled = Arc::new(AtomicBool::new(false));
        let vdf_state = Arc::new(RwLock::new(irys_vdf::state::create_state(
            &DbVdfSeedSource {
                block_index: &block_index,
                db: &irys_db,
            },
            Arc::clone(&is_vdf_mining_enabled),
            &config,
        )));
        let vdf_state_readonly = VdfStateReadonly::new(Arc::clone(&vdf_state));
        // Single controller over the shared mining flag (same Arc as VdfState).
        let vdf_controller = VdfController::new(&is_vdf_mining_enabled);

        // Start the block tree service
        let block_tree_lifecycle = Arc::new(BlockTreeLifecycleTimestamps::default());
        let block_tree_handle = BlockTreeService::spawn_service(
            receivers.block_tree,
            irys_db.clone(),
            block_index_guard.clone(),
            &config,
            &service_senders,
            sync_state.clone(),
            block_migration_service,
            block_tree_cache,
            block_tree_lifecycle.clone(),
            vdf_state_readonly.clone(),
            runtime_handle.clone(),
        );

        // Block-stream producer + durable log only when `/internal/*` is exposed. Default-off
        // nodes (Observers, miners without a trusted gateway) must not pay consensus-MDBX
        // writer tax for a stream nobody can read.
        let (block_stream_service_handle, block_stream_handle) = if config
            .node_config
            .http
            .expose_internal_api
        {
            let (service_handle, handle) =
                irys_actors::block_stream_service::BlockStreamService::spawn_service(
                    receivers.block_stream,
                    irys_db.clone(),
                    config.consensus.chunk_size,
                    runtime_handle.clone(),
                );
            (Some(service_handle), handle)
        } else {
            drop(receivers.block_stream);
            // While disabled, no frames append and no stream prune runs; an existing log tail is
            // left as-is. Re-enabling later can leave a semantic history gap for blocks migrated
            // offline — see docs/90-services/06-rpc-api.md ("Flag toggle gap").
            info!(
                "block-stream producer disabled (http.expose_internal_api=false); no durable stream log will be written"
            );
            (
                None,
                Arc::new(
                    irys_actors::block_stream_service::BlockStreamHandle::disabled(irys_db.clone()),
                ),
            )
        };

        let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        let block_tree_sender = service_senders.block_tree.clone();
        if let Err(e) =
            block_tree_sender.send_traced(BlockTreeServiceMessage::GetBlockTreeReadGuard {
                response: oneshot_tx,
            })
        {
            error!(
                "Failed to send GetBlockTreeReadGuard message to block tree service: {}",
                e
            );
        }
        let block_tree_guard = oneshot_rx
            .await
            .expect("to receive BlockTreeReadGuard response from GetBlockTreeReadGuard Message");

        let epoch_snapshot = block_tree_guard.read().canonical_epoch_snapshot();
        // Fission can only activate on a chain whose data ledgers are empty;
        // fail here instead of at the first epoch block past its timestamp.
        if epoch_snapshot.consensus_context().pending_activation()
            && let Some(ledger) = latest_block
                .data_ledgers
                .iter()
                .find(|l| l.total_chunks != 0)
        {
            eyre::bail!(
                "Fission is scheduled but ledger {} already holds {} chunks, so its activation block could never be valid; remove [hardforks.fission] or start from an empty chain",
                ledger.ledger_id,
                ledger.total_chunks
            );
        }
        let (storage_module_infos, chain_identity) = Self::drives_at_startup(
            &config,
            &storage_submodules_config.submodule_paths,
            &block_index_guard,
        )?;
        let finalized_resize =
            epoch_snapshot.finalized_partition_resize(block_index_guard.read())?;
        let logical_chunks = epoch_snapshot.partition_chunks();

        let storage_modules = Self::init_storage_modules(
            &config,
            storage_module_infos,
            Arc::clone(irys_db.consensus()),
            logical_chunks,
            finalized_resize,
        )
        .await?;
        for module in storage_modules.read().unwrap().iter() {
            module.set_chain_identity(chain_identity.genesis_hash);
            module.set_partition_chunks(logical_chunks)?;
            // Drives already carry a finalized resize the chain view has not
            // reached (DB restored or wiped): mine and pack the retained prefix
            // until the resync passes the activation.
            if module.partition_chunks() < logical_chunks {
                tracing::warn!(
                    storage_module.id = module.id,
                    retained = module.partition_chunks(),
                    canonical = logical_chunks,
                    "storage module is truncated beyond the canonical partition size; ledger mapping is refused until the chain passes the activation; mining and packing remain bounded to the retained prefix"
                );
            }
        }
        let storage_modules_guard = StorageModulesReadGuard::new(storage_modules.clone());
        let ingress_proof_generation_state =
            irys_actors::chunk_ingress_service::IngressProofGenerationState::new(
                service_senders.chunk_ingress.clone(),
            );
        let ingress_proof_sweep_generation_state = ingress_proof_generation_state.clone();

        // Provide storage modules guard to block migration service for partition recovery
        service_senders
            .block_tree
            .send_traced(BlockTreeServiceMessage::SetStorageModulesGuard(
                storage_modules_guard.clone(),
            ))?;

        // Spawn peer list service
        let (peer_network_handle, peer_list_guard) = init_peer_list_service(
            &irys_db,
            &config,
            service_senders.reth_service.clone(),
            receivers.peer_network,
            service_senders.peer_network.clone(),
            service_senders.peer_events.clone(),
            runtime_handle.clone(),
            gossip_circuit_breaker,
        );

        // Spawned after the storage modules: capacity pruning asks them which
        // cached bodies are already fsynced before reclaiming any. Spawned
        // after the peer list: a body this node alone holds is released only
        // once a remote assignee attests a persisted copy.
        let replica_custody = ReplicaCustody::new(Arc::new(HttpReplicaCoverage::new(
            Arc::new(ChainCustodyTopology::new(
                block_tree_guard.clone(),
                peer_list_guard.clone(),
            )),
            config.irys_signer().address(),
            HttpReplicaCoverage::http_fetchers(config.node_config.max_peer_response_bytes),
            CoverageLimits::default(),
            runtime_handle.clone(),
        )));
        let chunk_cache_handle = ChunkCacheService::spawn_service(
            block_index_guard.clone(),
            block_tree_guard.clone(),
            irys_db.clone(),
            receivers.chunk_cache,
            config.clone(),
            service_senders.gossip_broadcast.clone(),
            service_senders.chunk_cache.clone(),
            storage_modules_guard.clone(),
            replica_custody,
            runtime_handle.clone(),
        );
        debug!("Chunk cache initialized");

        let execution_payload_cache = ExecutionPayloadCache::new(
            peer_list_guard.clone(),
            reth_node_adapter.clone().into(),
            std::time::Duration::from_millis(
                config
                    .node_config
                    .sync
                    .execution_payload_wait_timeout_millis,
            ),
        );

        // Spawn chunk ingress service
        let (chunk_ingress_handle, chunk_ingress_state) =
            irys_actors::chunk_ingress_service::ChunkIngressService::spawn_service(
                irys_db.clone(),
                storage_modules_guard.clone(),
                &block_tree_guard,
                &block_index_guard,
                receivers.chunk_ingress,
                &config,
                &service_senders,
                ingress_proof_generation_state,
                runtime_handle.clone(),
                task_exec.clone(),
            );

        // Spawn mempool service
        let mempool_handle = MempoolService::spawn_service(
            irys_db.clone(),
            reth_node_adapter.clone(),
            &block_tree_guard,
            receivers.mempool,
            &config,
            &service_senders,
            runtime_handle.clone(),
            chunk_ingress_state.clone(),
            shutdown_token.clone(),
        )?;
        let mempool_facade = MempoolServiceFacadeImpl::from(&service_senders);

        // Get the mempool state to create the pledge provider
        let (tx, rx) = oneshot::channel();
        service_senders
            .mempool
            .send_traced(irys_actors::mempool_service::MempoolServiceMessage::GetState(tx))
            .map_err(|_| eyre::eyre!("Failed to send GetState message to mempool service"))?;

        let mempool_state = rx
            .await
            .map_err(|_| eyre::eyre!("Failed to receive mempool state from mempool service"))?;

        // Create the MempoolReadGuard for block discovery service
        let mempool_guard = MempoolReadGuard::new(mempool_state.clone());

        // Create the MempoolPledgeProvider
        let mempool_pledge_provider = Arc::new(MempoolPledgeProvider::new(
            mempool_state,
            block_tree_guard.clone(),
        ));

        // spawn the chunk migration service
        let chunk_migration_handle = ChunkMigrationService::spawn_service(
            receivers.chunk_migration,
            block_index.clone(),
            &storage_modules_guard,
            irys_db.clone(),
            service_senders.clone(),
            &config,
            runtime_handle.clone(),
        );

        // Spawn the validation service (the VDF state it reads was created
        // above, before the block tree service)
        let (validation_handle, validation_enabled) = ValidationService::spawn_service(
            block_index_guard.clone(),
            block_tree_guard.clone(),
            mempool_guard.clone(),
            vdf_state_readonly.clone(),
            &config,
            &service_senders,
            reth_node_adapter.clone(),
            irys_db.clone(),
            storage_modules_guard.clone(),
            execution_payload_cache.clone(),
            receivers.validation_service,
            runtime_handle.clone(),
            sync_state.clone(),
            Arc::clone(&reward_curve),
        );

        // spawn block discovery
        let block_discovery_handle = Self::init_block_discovery_service(
            &config,
            &irys_db,
            &service_senders,
            &block_index_guard,
            &block_tree_guard,
            &mempool_guard,
            &vdf_state_readonly,
            Arc::clone(&reward_curve),
            receivers.block_discovery,
            runtime_handle.clone(),
        );

        let block_discovery_facade =
            BlockDiscoveryFacadeImpl::new(service_senders.block_discovery.clone());

        let block_status_provider =
            BlockStatusProvider::new(block_index_guard.clone(), block_tree_guard.clone());

        // The storage module service applies every assignment change. Every
        // module opened parked, so it applies the startup verdict now.
        // Startup waits until every decision is applied. A waiting or deferred
        // drive is only parked; the acknowledgement does not mean every drive
        // holds its epoch assignment. Nothing that can move the tip, migrate
        // chunks or prune the cache (gossip, p2p, sync, the API, mining) starts
        // before this point. Here `in_sync` is false, which only disables
        // `decide`'s stamp flag for a v1 or incomplete file. A store still
        // records the height when the file records no partition or is already
        // trusted v2 for this chain.
        debug!("Starting StorageModuleService");
        let storage_module_handle = StorageModuleService::spawn_service(
            receivers.storage_modules,
            storage_modules.clone(),
            block_index_guard.clone(),
            block_tree_guard.clone(),
            service_senders.clone(),
            &config,
            chain_identity,
            runtime_handle.clone(),
        );
        let (startup_assignments, startup_applied) =
            StorageModuleServiceMessage::assignments_updated(
                &block_tree_guard.read().canonical_epoch_snapshot(),
                config.node_config.miner_address(),
                false,
            )
            .with_applied_ack();
        service_senders
            .storage_modules
            .send_traced(startup_assignments)?;
        startup_applied.await.map_err(|_| {
            eyre::eyre!("storage module service stopped before applying the startup assignments")
        })?;
        let ingress_proof_sweep_handle =
            irys_actors::ingress_proof_sweep_service::IngressProofSweepService::spawn_service(
                irys_db.clone(),
                block_tree_guard.clone(),
                block_index_guard.clone(),
                config.clone(),
                service_senders.gossip_broadcast.clone(),
                storage_modules_guard.clone(),
                ingress_proof_sweep_generation_state,
                runtime_handle.clone(),
            );

        // In case if you're wondering why this channel is not in the service senders:
        // It's because ChainSyncService depends on the BlockPool, and moving it to actors will
        // create a circular dependency, since BlockPool also depends on actors. This can be
        // resolved once all actors are converted to tokio services, and BlockPool is moved into
        // domain
        let (chain_sync_tx, chain_sync_rx) = mpsc::unbounded_channel();
        let (
            gossip_server,
            gossip_server_handle,
            broadcast_task_handle,
            block_pool,
            gossip_data_handler,
        ) = p2p_service.run(
            mempool_facade,
            block_discovery_facade.clone(),
            task_exec,
            peer_list_guard.clone(),
            irys_db.clone(),
            gossip_listener,
            block_status_provider.clone(),
            execution_payload_cache,
            config.clone(),
            service_senders.clone(),
            chain_sync_tx.clone(),
            mempool_guard.clone(),
            block_index_guard.clone(),
            block_tree_guard.clone(),
            std::time::Instant::now(),
            shutdown_token.clone(),
        )?;

        // set up the price oracles (initial price(s) fetched before startup)
        let (price_oracle, price_oracle_handles) =
            Self::init_price_oracle(price_oracle_instances, &runtime_handle);

        // set up the block producer
        let (block_producer_inner, block_producer_handle) = Self::init_block_producer(
            &config,
            Arc::clone(&reward_curve),
            &irys_db,
            &service_senders,
            &block_tree_guard,
            &mempool_guard,
            &vdf_state_readonly,
            block_discovery_facade,
            mining_bus.clone(),
            price_oracle,
            reth_node_adapter.clone(),
            receivers.block_producer,
            reth_node.provider.clone(),
            block_index,
            chunk_ingress_state.clone(),
            runtime_handle.clone(),
        );

        let (global_step_number, last_step_hash) =
            vdf_state_readonly.read().get_last_step_and_seed();
        let initial_hash = last_step_hash.0;
        irys_vdf::metrics::record_vdf_global_step(global_step_number);

        // spawn packing controllers
        let packing_controller_handles =
            packing_service.spawn_packing_controllers(runtime_handle.clone());

        // set up partition mining services (tokio). They read the live step
        // counter through the VDF handle (current_step()).
        let (partition_controllers, partition_handles) = Self::init_partition_mining_services(
            &config,
            &block_tree_guard,
            &storage_modules_guard,
            &vdf_state_readonly,
            &service_senders,
            latest_block.diff,
            &irys_db,
            runtime_handle.clone(),
        );

        // set up the vdf thread. It reads the mining flag from vdf_state (the
        // SSOT Arc).
        let vdf_exit_token = Self::init_vdf_thread(
            &config,
            receivers.vdf_fast_forward,
            receivers.vdf_reanchor,
            service_senders.vdf_reanchor_signals.clone(),
            latest_block,
            initial_hash,
            global_step_number,
            mining_bus.clone(),
            vdf_state,
            block_status_provider,
            sync_state.clone(),
            shutdown_token.clone(),
        );

        // set up chunk provider (main irys_db powers cache-backed data_commitment GETs)
        let chunk_provider =
            Self::init_chunk_provider(&config, storage_modules_guard.clone(), irys_db.clone());

        // set up sync service
        let (sync_service_facade, sync_service_handle) = Self::init_sync_service(
            sync_state.clone(),
            peer_list_guard.clone(),
            config.clone(),
            block_index_guard.clone(),
            runtime_handle.clone(),
            Arc::clone(&block_pool),
            Arc::clone(&gossip_data_handler),
            (chain_sync_tx, chain_sync_rx),
            vdf_controller.clone(),
        );

        // set up initial FCU states on reth
        let fcu_markers = {
            let block_index = block_index_guard.read();
            ForkChoiceMarkers::from_index(
                block_index,
                &irys_db,
                config.consensus.block_migration_depth as usize,
                config.consensus.block_tree_depth as usize,
            )?
        };
        // Persist the startup finalized block before sending the initial FCU; when no
        // record exists yet (first start after an upgrade, or after an operator rollback
        // deleted it), this establishes the durable `FinalizedBlock` floor.
        fcu_markers.store_finalized_block(&irys_db)?;

        let (fcu_tx, fcu_rx) = oneshot::channel();
        service_senders
            .reth_service
            .send_traced(RethServiceMessage::ForkChoice {
                update: ForkChoiceUpdateMessage {
                    head_hash: fcu_markers.head.block_hash,
                    confirmed_hash: fcu_markers.migration_block.block_hash,
                    finalized_hash: fcu_markers.prune_block.block_hash,
                },
                response: fcu_tx,
            })
            .map_err(|err| eyre::eyre!("failed to enqueue initial FCU for reth service: {err}"))?;
        fcu_rx
            .await
            .map_err(|err| eyre::eyre!("reth service dropped initial FCU acknowledgment: {err}"))?;

        debug!(
            fcu.head = %fcu_markers.head.block_hash,
            fcu.confirmed = %fcu_markers.migration_block.block_hash,
            fcu.finalized = %fcu_markers.prune_block.block_hash,
            "Initial fork choice update applied to Reth"
        );
        irys_actors::record_reth_fcu_head_height(fcu_markers.head.height);

        // set up IrysNodeCtx
        let irys_node_ctx = IrysNodeCtx {
            reward_curve,
            reth_handle: reth_node.clone(),
            reth_db,
            db: irys_db.clone(),
            genesis_hash,
            chunk_provider: chunk_provider.clone(),
            block_index_guard: block_index_guard.clone(),
            vdf_steps_guard: vdf_state_readonly,
            mempool_guard: mempool_guard.clone(),
            service_senders: service_senders.clone(),
            block_stream_handle,
            partition_controllers,
            packing_waiter: packing_handle.waiter(),
            shutdown_sender: tokio::sync::mpsc::channel::<ShutdownReason>(1).0,
            lifecycle_handle: Arc::new(std::sync::Mutex::new(None)),
            shutdown_token: shutdown_token.clone(),
            block_tree_guard: block_tree_guard.clone(),
            config: config.clone(),
            stop_guard: StopGuard::new(),
            peer_list: peer_list_guard.clone(),
            sync_state: sync_state.clone(),
            reth_node_adapter,
            block_producer_inner,
            block_pool,
            gossip_data_handler,
            validation_enabled,
            storage_modules_guard,
            mempool_pledge_provider: mempool_pledge_provider.clone(),
            sync_service_facade,
            vdf_controller,
            // `start` overwrites this from the throughput benchmark. Services
            // built here never read it, so the permissive default only stands
            // for the paths that skip the benchmark.
            vdf_free_run: true,
            started_at: Instant::now(),
            supply_state_guard: Some(supply_state_guard.clone()),
            chunk_ingress_state,
            http_chunk_admission: Arc::new(Semaphore::new(config.mempool.max_http_chunk_admission)),
            http_chunk_waiters: Arc::new(Semaphore::new(config.mempool.max_http_chunk_waiters)),
            tx_ingress_admission: Arc::new(Semaphore::new(
                irys_api_server::routes::tx_ingress::MAX_IN_FLIGHT_TX_INGRESS,
            )),
            persisted_query_admission: Arc::new(Semaphore::new(
                irys_api_server::routes::storage::MAX_IN_FLIGHT_PERSISTED_QUERIES,
            )),
            receipt_query_admission: Arc::new(Semaphore::new(
                irys_api_server::routes::tx::MAX_IN_FLIGHT_RECEIPT_QUERIES,
            )),
            block_tree_lifecycle: block_tree_lifecycle.clone(),
            backfill_complete,
        };

        // Production chunk fetcher is the HTTP chunk fetcher
        let max_peer_response_bytes = config.node_config.max_peer_response_bytes;
        let http_factory: ChunkFetcherFactory = Box::new(move |ledger_id| {
            Arc::new(HttpChunkFetcher::new(ledger_id, max_peer_response_bytes))
        });

        let data_sync_handle = DataSyncService::spawn_service(
            receivers.data_sync,
            block_tree_guard.clone(),
            storage_modules.clone(),
            peer_list_guard.clone(),
            irys_db.clone(),
            http_factory,
            &service_senders,
            &config,
            runtime_handle.clone(),
            sync_state.clone(),
        );

        let mut services = Vec::new();
        {
            // Services are shut down in FIFO order (first added = first to shut down)
            // 1. Mining operations
            services.extend(price_oracle_handles.into_iter());
            services.extend(partition_handles.into_iter());
            // Add packing controllers to services
            services.extend(packing_controller_handles.into_iter());

            // 2. Block production flow
            services.push(block_producer_handle);
            services.push(block_discovery_handle);

            // 3. Validation
            services.push(validation_handle);

            // 4. Storage operations
            services.push(ingress_proof_sweep_handle);
            services.push(chunk_cache_handle);
            services.push(storage_module_handle);
            services.push(data_sync_handle);
            services.push(chunk_migration_handle);

            // 5. Sync operations
            services.push(sync_service_handle);

            // 6. Chain management
            services.push(block_tree_handle);
            if let Some(block_stream_service_handle) = block_stream_service_handle {
                services.push(block_stream_service_handle);
            }

            // 7. State management
            services.push(mempool_handle);
            services.push(chunk_ingress_handle);

            // 8. Core infrastructure (shutdown last)
            services.push(peer_network_handle);
            services.push(reth_service_task);
        }

        let server = run_server(
            ApiState {
                mempool_service: service_senders.mempool.clone(),
                chunk_ingress: service_senders.chunk_ingress.clone(),
                mempool_guard: mempool_guard.clone(),
                chunk_provider: chunk_provider.clone(),
                peer_list: peer_list_guard,
                db: irys_db,
                reth_provider: reth_node.clone(),
                block_tree: block_tree_guard.clone(),
                block_index: block_index_guard.clone(),
                supply_state: Some(supply_state_guard),
                config: config.clone(),
                reth_http_url: reth_node
                    .rpc_server_handle()
                    .http_url()
                    .expect("Missing reth rpc url!"),
                sync_state,
                mempool_pledge_provider,
                chunk_ingress_state: irys_node_ctx.chunk_ingress_state.clone(),
                http_chunk_admission: Arc::clone(&irys_node_ctx.http_chunk_admission),
                http_chunk_waiters: Arc::clone(&irys_node_ctx.http_chunk_waiters),
                tx_ingress_admission: Arc::clone(&irys_node_ctx.tx_ingress_admission),
                persisted_query_admission: Arc::clone(&irys_node_ctx.persisted_query_admission),
                receipt_query_admission: Arc::clone(&irys_node_ctx.receipt_query_admission),
                started_at: irys_node_ctx.started_at,
                mining_address: irys_node_ctx.config.node_config.miner_address(),
                block_tree_lifecycle: irys_node_ctx.block_tree_lifecycle.clone(),
                block_stream: irys_node_ctx.block_stream_handle.clone(),
            },
            http_listener,
        );

        let p2p_service_handle = irys_p2p::spawn_p2p_server_watcher_task(
            gossip_server,
            gossip_server_handle,
            broadcast_task_handle,
            Arc::clone(&irys_node_ctx.gossip_data_handler.chunk_announce),
            task_exec,
        );

        // this OnceLock is due to the cyclic chain between Reth & the Irys node, where the IrysRethProvider requires both
        // this is "safe", as the OnceLock is always set before this start function returns
        let mut w = irys_provider
            .write()
            .map_err(|_| eyre::eyre!("lock poisoned"))?;
        *w = Some(IrysRethProviderInner { chunk_provider });

        Ok((
            irys_node_ctx,
            server,
            vdf_exit_token,
            p2p_service_handle,
            ServiceSet::new(services),
        ))
    }

    fn init_chunk_provider(
        config: &Config,
        storage_modules_guard: StorageModulesReadGuard,
        irys_db: DatabaseProvider,
    ) -> Arc<ChunkProvider> {
        let chunk_provider = ChunkProvider::new(config.clone(), storage_modules_guard, irys_db);

        Arc::new(chunk_provider)
    }

    #[tracing::instrument(level = "trace", skip_all, fields(block.hash = %latest_block.block_hash, block.height = %latest_block.height, custom.global_step_number = global_step_number))]
    fn init_vdf_thread(
        config: &Config,
        vdf_fast_forward_receiver: Receiver<Traced<VdfStep>>,
        vdf_reanchor_receiver: ReanchorReceiver,
        reanchor_signals: ReanchorSignals,
        latest_block: Arc<IrysBlockHeader>,
        initial_hash: H256,
        global_step_number: u64,
        mining_bus: MiningBus,
        vdf_state: AtomicVdfState,
        block_status_provider: BlockStatusProvider,
        chain_sync_state: ChainSyncState,
        shutdown_token: CancellationToken,
    ) -> CancellationToken {
        let next_canonical_vdf_seed = latest_block.vdf_limiter_info.next_seed;
        // Fold the anchor step's own reset boundary into the (raw) buffer hash if it lands on one,
        // so run_vdf's first step continues the canonical lineage rather than mis-stepping local
        // mining until it heals (finding #5). The boundary seed is `latest_block`'s OWN `seed`: when
        // a block's step range contains a reset boundary, `set_seeds` pins that boundary's entropy in
        // `seed` (while `next_seed` targets the next one). A no-op when the anchor is off a boundary.
        let initial_hash = reset_applied_anchor_hash(
            config.vdf.reset_frequency as u64,
            global_step_number,
            initial_hash,
            latest_block.vdf_limiter_info.seed,
        );
        let span = tracing::Span::current();
        // Cancelled when the VDF thread exits for any reason (clean exit,
        // poisoned-lock graceful return, or panic via Drop unwind). The
        // lifecycle's steady-state select! watches this so a silent VDF
        // exit triggers shutdown instead of leaving the node mining-less.
        let vdf_exit_token = CancellationToken::new();

        std::thread::spawn({
            let vdf_config = config.vdf.clone();
            let core_pinning = config.vdf.core_pinning;
            let exit_token = vdf_exit_token.clone();
            move || {
                struct CancelOnDrop(CancellationToken);
                impl Drop for CancelOnDrop {
                    fn drop(&mut self) {
                        self.0.cancel();
                    }
                }
                let _exit_guard = CancelOnDrop(exit_token);

                let _span = span.enter();

                match core_pinning {
                    CorePinning::Disabled => {
                        info!("VDF core pinning disabled");
                    }
                    CorePinning::Auto => {
                        if let Some(core_ids) = core_affinity::get_core_ids() {
                            let pinned = core_ids.into_iter().any(|core| {
                                if core_affinity::set_for_current(core) {
                                    info!("VDF thread pinned to core {:?}", core);
                                    true
                                } else {
                                    false
                                }
                            });
                            if !pinned {
                                warn!(
                                    "VDF core pinning failed: no core could be set, running unpinned"
                                );
                            }
                        } else {
                            warn!("VDF core pinning skipped: could not enumerate core IDs");
                        }
                    }
                    CorePinning::Core(id) => {
                        let core = core_affinity::CoreId { id };
                        if core_affinity::set_for_current(core) {
                            info!("VDF thread pinned to core {:?}", core);
                        } else {
                            warn!("Failed to pin VDF thread to core {}", id);
                        }
                    }
                }

                run_vdf(
                    &vdf_config,
                    global_step_number,
                    initial_hash,
                    next_canonical_vdf_seed,
                    vdf_fast_forward_receiver,
                    vdf_reanchor_receiver,
                    reanchor_signals,
                    MiningBusBroadcaster::from(mining_bus.clone()),
                    vdf_state.clone(),
                    block_status_provider,
                    chain_sync_state,
                    shutdown_token,
                );
            }
        });
        vdf_exit_token
    }

    fn init_partition_mining_services(
        config: &Config,
        block_tree: &irys_domain::BlockTreeReadGuard,
        storage_modules_guard: &StorageModulesReadGuard,
        vdf_steps_guard: &VdfStateReadonly,
        service_senders: &ServiceSenders,
        initial_difficulty: U256,
        irys_db: &DatabaseProvider,
        runtime_handle: tokio::runtime::Handle,
    ) -> (Vec<PartitionMiningController>, Vec<TokioServiceHandle>) {
        let mut controllers = Vec::new();
        let mut handles = Vec::new();
        let configured = config.node_config.storage.tx_path_derive_threads;
        let available = std::thread::available_parallelism()
            .map(std::num::NonZero::get)
            .unwrap_or(1);
        let tx_path_threads = configured.min(available).max(1);
        let tx_path_pool = Arc::new(
            match irys_database::tx_path_derive::tx_path_derive_pool(tx_path_threads) {
                Ok(pool) => pool,
                Err(error) => {
                    tracing::error!(
                        %error,
                        threads = tx_path_threads,
                        "tx path derive pool failed; falling back to one thread"
                    );
                    irys_database::tx_path_derive::tx_path_derive_pool(1)
                        .expect("one-thread tx path derive pool")
                }
            },
        );
        for sm in storage_modules_guard.read().iter() {
            let inner = PartitionMiningServiceInner::new(
                config,
                service_senders.clone(),
                sm.clone(),
                false, // do not start mining automatically
                vdf_steps_guard.clone(),
                initial_difficulty,
                Some(irys_db.clone()),
                Some(Arc::clone(&tx_path_pool)),
            )
            .with_block_tree(block_tree.clone());
            let (controller, handle) =
                PartitionMiningService::spawn_service(inner, runtime_handle.clone());
            controllers.push(controller);
            handles.push(handle);
        }

        // Modules open parked. The storage module service packs each
        // module's Uninitialized spans when it applies the startup verdict.
        (controllers, handles)
    }

    fn init_block_producer(
        config: &Config,
        reward_curve: Arc<HalvingCurve>,
        irys_db: &DatabaseProvider,
        service_senders: &ServiceSenders,
        block_tree_guard: &BlockTreeReadGuard,
        mempool_guard: &MempoolReadGuard,
        vdf_steps_guard: &VdfStateReadonly,
        block_discovery: BlockDiscoveryFacadeImpl,
        mining_bus: MiningBus,
        price_oracle: Arc<IrysPriceOracle>,
        reth_node_adapter: IrysRethNodeAdapter,
        block_producer_rx: UnboundedReceiver<Traced<BlockProducerCommand>>,
        reth_provider: NodeProvider,
        block_index: BlockIndex,
        chunk_ingress_state: irys_actors::ChunkIngressState,
        runtime_handle: tokio::runtime::Handle,
    ) -> (Arc<irys_actors::BlockProducerInner>, TokioServiceHandle) {
        let reth_payload_builder = reth_node_adapter.payload_builder_handle.clone();
        let consensus_engine_handle = reth_node_adapter.beacon_engine_handle.clone();
        let block_producer_inner = Arc::new(irys_actors::BlockProducerInner {
            db: irys_db.clone(),
            config: config.clone(),
            reward_curve,
            mining_broadcaster: mining_bus,
            block_discovery,
            vdf_steps_guard: vdf_steps_guard.clone(),
            block_tree_guard: block_tree_guard.clone(),
            mempool_guard: mempool_guard.clone(),
            price_oracle,
            service_senders: service_senders.clone(),
            reth_payload_builder,
            reth_provider,
            consensus_engine_handle,
            block_index,
            reth_node_adapter,
            chunk_ingress_state,
            tx_path_fail_streak: std::sync::atomic::AtomicU32::new(0),
            recall_window_cache: Arc::new(irys_actors::block_validation::RecallWindowCache::new()),
        });

        // Spawn the service and get the handle
        let tokio_service_handle = irys_actors::BlockProducerService::spawn_service(
            block_producer_inner.clone(),
            None, // blocks_remaining_for_test
            block_producer_rx,
            runtime_handle,
        );

        (block_producer_inner, tokio_service_handle)
    }

    /// Builds every configured oracle and fetches its initial price.
    /// This is the part that can fail, so it runs before any service starts.
    async fn fetch_initial_oracle_prices(config: &Config) -> eyre::Result<Vec<Arc<SingleOracle>>> {
        let oracle_cfgs: Vec<OracleConfig> = if config.node_config.oracles.is_empty() {
            tracing::info!(
                "No oracles configured — block production will reuse the \
                 previous block's oracle price."
            );
            vec![]
        } else {
            config.node_config.oracles.clone()
        };

        let mut instances: Vec<Arc<SingleOracle>> = Vec::new();

        for oc in oracle_cfgs {
            let oracle = match oc {
                OracleConfig::Mock {
                    initial_price,
                    incremental_change,
                    smoothing_interval,
                    initial_direction_up,
                    poll_interval_ms,
                } => SingleOracle::new_mock(
                    initial_price,
                    incremental_change,
                    smoothing_interval,
                    initial_direction_up,
                    poll_interval_ms,
                ),
                OracleConfig::CoinMarketCap {
                    api_key,
                    id,
                    poll_interval_ms,
                } => SingleOracle::new_coinmarketcap(api_key, id, poll_interval_ms)
                    .await
                    .wrap_err("coinmarketcap initial price")?,
                OracleConfig::CoinGecko {
                    api_key,
                    coin_id,
                    demo_api_key,
                    poll_interval_ms,
                } => SingleOracle::new_coingecko(api_key, coin_id, demo_api_key, poll_interval_ms)
                    .await
                    .wrap_err("coingecko initial price")?,
            };
            instances.push(oracle);
        }

        Ok(instances)
    }

    fn init_price_oracle(
        instances: Vec<Arc<SingleOracle>>,
        runtime_handle: &tokio::runtime::Handle,
    ) -> (Arc<IrysPriceOracle>, Vec<irys_types::TokioServiceHandle>) {
        let handles = instances
            .iter()
            .map(|oracle| Arc::clone(oracle).spawn_poller(runtime_handle))
            .collect();

        (IrysPriceOracle::new(instances), handles)
    }

    fn init_block_discovery_service(
        config: &Config,
        irys_db: &DatabaseProvider,
        service_senders: &ServiceSenders,
        block_index_guard: &BlockIndexReadGuard,
        block_tree_guard: &BlockTreeReadGuard,
        mempool_guard: &MempoolReadGuard,
        vdf_steps_guard: &VdfStateReadonly,
        reward_curve: Arc<HalvingCurve>,
        block_discovery_rx: UnboundedReceiver<Traced<BlockDiscoveryMessage>>,
        runtime_handle: Handle,
    ) -> TokioServiceHandle {
        let block_discovery_inner = BlockDiscoveryServiceInner {
            block_index_guard: block_index_guard.clone(),
            block_tree_guard: block_tree_guard.clone(),
            mempool_guard: mempool_guard.clone(),
            db: irys_db.clone(),
            config: config.clone(),
            // Prevalidation keeps its own pool, separate from the one in
            // `ValidationService`. Prevalidation is latency-critical (a block
            // is forwarded only after it passes) while a validation task is a
            // whole VDF step, and rayon has no priority lanes: sharing a pool
            // would park prevalidation behind an in-flight validation batch.
            // The cost is that a node doing both at once runs up to twice
            // `vdf.parallel_verification_thread_limit` threads.
            pool: Arc::new(irys_vdf::build_verification_pool(&config.vdf)),
            vdf_steps_guard: vdf_steps_guard.clone(),
            service_senders: service_senders.clone(),
            reward_curve,
        };
        BlockDiscoveryService::spawn_service(
            Arc::new(block_discovery_inner),
            block_discovery_rx,
            runtime_handle,
        )
    }

    /// [`drive_verdict::read_startup_drives`] with the genesis hash from the
    /// block index: one parked module per drive, and this node's chain
    /// identity, whose genesis hash later writes stamp.
    fn drives_at_startup(
        config: &Config,
        paths: &[std::path::PathBuf],
        block_index_guard: &BlockIndexReadGuard,
    ) -> eyre::Result<(Vec<StorageModuleInfo>, drive_verdict::ChainIdentity)> {
        let genesis_hash = block_index_guard
            .read()
            .get_item(0)
            .ok_or_eyre("block index has no genesis item")?
            .block_hash;
        let startup = drive_verdict::read_startup_drives(config, paths, genesis_hash)?;
        Ok((startup.parked, startup.identity))
    }

    async fn init_storage_modules(
        config: &Config,
        storage_module_infos: Vec<StorageModuleInfo>,
        consensus: Arc<irys_database::reth_db::DatabaseEnv>,
        partition_chunks: u64,
        finalized_resize: Option<irys_types::partition_resize::PartitionResizeState>,
    ) -> eyre::Result<Arc<RwLock<Vec<Arc<StorageModule>>>>> {
        let storage_modules = crate::storage_module_init::open_storage_modules(
            config,
            storage_module_infos,
            consensus,
            partition_chunks,
            finalized_resize,
            #[cfg(test)]
            Duration::ZERO,
        )
        .await?;
        Ok(Arc::new(RwLock::new(storage_modules)))
    }

    fn init_sync_service(
        sync_state: ChainSyncState,
        peer_list: PeerList,
        config: Config,
        block_index_guard: BlockIndexReadGuard,
        runtime_handle: tokio::runtime::Handle,
        block_pool: Arc<BlockPool<BlockDiscoveryFacadeImpl, MempoolServiceFacadeImpl>>,
        gossip_data_handler: Arc<
            GossipDataHandler<MempoolServiceFacadeImpl, BlockDiscoveryFacadeImpl>,
        >,
        (tx, rx): (
            UnboundedSender<SyncChainServiceMessage>,
            UnboundedReceiver<SyncChainServiceMessage>,
        ),
        vdf_controller: VdfController,
    ) -> (SyncChainServiceFacade, TokioServiceHandle) {
        let facade = SyncChainServiceFacade::new(tx);

        let inner = ChainSyncServiceInner::new(
            sync_state,
            peer_list,
            config,
            block_index_guard,
            block_pool,
            gossip_data_handler,
            vdf_controller,
            runtime_handle,
        );

        let handle = ChainSyncService::spawn_service(inner, rx);

        (facade, handle)
    }
}

fn read_latest_block_data(
    block_index: &BlockIndex,
    irys_db: &DatabaseProvider,
) -> (u64, Arc<IrysBlockHeader>) {
    // Read latest from the block index; if no entries, panic
    let latest_block_index = block_index
        .get_latest_item()
        .expect("block index must have at least one entry");
    let latest_block_height = block_index.latest_height();
    let latest_block = Arc::new(
        database::block_header_by_hash(
            &irys_db.tx().unwrap(),
            &latest_block_index.block_hash,
            false,
        )
        .unwrap()
        .unwrap(),
    );
    (latest_block_height, latest_block)
}

fn init_peer_list_service(
    irys_db: &DatabaseProvider,
    config: &Config,
    reth_service: UnboundedSender<Traced<RethServiceMessage>>,
    service_receiver: UnboundedReceiver<PeerNetworkServiceMessage>,
    service_sender: PeerNetworkSender,
    peer_events: tokio::sync::broadcast::Sender<irys_domain::PeerEvent>,
    runtime_handle: Handle,
    gossip_circuit_breaker: CircuitBreakerManager<IrysPeerId>,
) -> (TokioServiceHandle, PeerList) {
    let reth_peer_sender = {
        let reth_service = reth_service;
        Arc::new(move |reth_peer_info: RethPeerInfo| {
            let reth_service = reth_service.clone();
            async move {
                let (response_tx, response_rx) = oneshot::channel();

                if let Err(send_error) = reth_service.send_traced(RethServiceMessage::ConnectToPeer {
                    peer: reth_peer_info,
                    response: response_tx,
                }) {
                    error!(
                        custom.error = %send_error,
                        "Failed to enqueue connect-to-peer request for reth service"
                    );
                    return;
                }

                match response_rx.await {
                    Ok(Ok(())) => {
                        debug!("Successfully connected to reth peer");
                    }
                    Ok(Err(err)) => {
                        error!(custom.error = %err, "Reth service failed to connect to peer");
                    }
                    Err(recv_error) => {
                        error!(custom.error = %recv_error, "Reth service connect-to-peer response channel closed");
                    }
                }
            }
            .boxed()
        })
    };

    spawn_peer_network_service_with_circuit_breaker(
        irys_db.clone(),
        config,
        reth_peer_sender,
        service_receiver,
        service_sender,
        peer_events,
        runtime_handle,
        gossip_circuit_breaker,
    )
}

fn init_reth_service(
    irys_db: &DatabaseProvider,
    reth_node_adapter: IrysRethNodeAdapter,
    block_tree: BlockTreeReadGuard,
    reth_rx: UnboundedReceiver<Traced<RethServiceMessage>>,
    runtime_handle: tokio::runtime::Handle,
) -> TokioServiceHandle {
    irys_actors::reth_service::RethService::spawn_service(
        reth_node_adapter,
        irys_db.clone(),
        block_tree,
        reth_rx,
        runtime_handle,
    )
}

fn init_reth_db(
    reth_node: RethNode,
) -> Result<(RethNodeProvider, irys_database::db::RethDbWrapper), eyre::Error> {
    let reth_node = RethNodeProvider(Arc::new(reth_node));
    let reth_db = reth_node.provider.database.db.clone();
    Ok((reth_node, reth_db))
}

#[tracing::instrument(level = "trace", skip_all)]
fn init_irys_db(node_config: &NodeConfig) -> Result<DatabaseProvider, eyre::Error> {
    // Existing stores are checked before either environment is created.
    // A missing database file must not become a directory.
    irys_database::migration::preflight_existing_store_pair(
        &node_config.irys_consensus_data_dir(),
        &node_config.irys_cache_data_dir(),
        irys_database::consensus_db_args(&node_config.database)?,
        irys_database::cache_db_args(&node_config.database)?,
    )?;
    // The pair was checked above. These opens must not scan the tables again.
    // Callers that do not check a pair still use the storage openers.
    let consensus = open_or_create_db(
        node_config.irys_consensus_data_dir(),
        ConsensusTables::ALL,
        // Args (incl. the test geometry cap) derived from the node's DatabaseConfig.
        irys_database::consensus_db_args(&node_config.database)?,
    )?;
    let cache = open_or_create_db(
        node_config.irys_cache_data_dir(),
        CacheTables::ALL,
        // Cache env: `cache_sync_mode` plus the same geometry cap.
        irys_database::cache_db_args(&node_config.database)?,
    )?;
    irys_database::migration::ensure_db_version_compatible(&consensus, &cache)?;
    let db = DatabaseProvider::new(Arc::new(consensus), Arc::new(cache));
    debug!("Irys DB initialized (consensus + cache)");
    Ok(db)
}

/// Gets the peer_id from the peer key file, or generates a new keypair and stores it.
///
/// The private key is stored as raw 32 bytes in `<peer_info_dir>/peer_key.bin`.
/// The PeerId is derived from the key using standard secp256k1 address derivation.
pub fn get_or_create_peer_id(node_config: &NodeConfig) -> eyre::Result<irys_types::IrysPeerId> {
    let peer_info_dir = node_config.peer_info_dir();
    let key_path = peer_info_dir.join("peer_key.bin");

    let signing_key = match std::fs::read(&key_path) {
        Ok(bytes) => {
            let key = k256::ecdsa::SigningKey::from_slice(&bytes)
                .with_context(|| "Failed to parse peer key file as secp256k1 private key")?;
            let peer_id =
                irys_types::IrysPeerId::from(irys_types::IrysAddress::from_private_key(&key));
            info!("Loaded peer_id from {}: {:?}", key_path.display(), peer_id);
            key
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            use rand::rngs::OsRng;
            let key = k256::ecdsa::SigningKey::random(&mut OsRng);
            std::fs::create_dir_all(&peer_info_dir).with_context(|| {
                format!(
                    "Failed to create peer info directory {}",
                    peer_info_dir.display()
                )
            })?;
            std::fs::write(&key_path, key.to_bytes().as_slice())
                .with_context(|| format!("Failed to write peer key to {}", key_path.display()))?;
            let peer_id =
                irys_types::IrysPeerId::from(irys_types::IrysAddress::from_private_key(&key));
            info!(
                "Generated new peer_id, key saved to {}: {:?}",
                key_path.display(),
                peer_id
            );
            key
        }
        Err(e) => {
            return Err(e)
                .with_context(|| format!("Failed to read peer key from {}", key_path.display()));
        }
    };

    let peer_id =
        irys_types::IrysPeerId::from(irys_types::IrysAddress::from_private_key(&signing_key));
    Ok(peer_id)
}

/// Posts one stake for this address, when the canonical chain has none, and one pledge per local
/// storage module that is not already counted.
///
/// The pledge count is the count stored on the transaction just built. A pledge whose count is
/// at or above the number of storage modules is not posted.
///
/// Nothing is posted while an unstake or an unpledge for this address is pending.
///
/// `latest_block_hash` must be an anchor from a caught-up chain. An old anchor is rejected.
#[instrument(skip_all)]
pub async fn stake_and_pledge(
    config: &Config,
    block_tree_guard: BlockTreeReadGuard,
    storage_modules_guard: StorageModulesReadGuard,
    latest_block_hash: BlockHash,
    mempool_pledge_provider: Arc<MempoolPledgeProvider>,
) -> eyre::Result<()> {
    let total_module_count = {
        let sms = storage_modules_guard.read();
        sms.len()
    };

    if total_module_count == 0 {
        debug!("No storage modules configured locally, skipping...");
        return Ok(());
    }

    debug!("Checking Stake & Pledge status");
    // NOTE: this assumes we're caught up with the chain
    // primarily for the anchor used for the produced txs
    // if we aren't caught up, the txs will be rejected
    let signer = config.irys_signer();
    let address = signer.address();

    let api_uri = config.node_config.local_api_url();

    let post_commitment_tx = async |commitment_tx: &CommitmentTransaction| -> eyre::Result<()> {
        let client = reqwest::Client::new();
        let url = format!("{}/v1/commitment-tx", api_uri);

        let resp = client
            .post(&url)
            .json(commitment_tx)
            .send()
            .await
            .with_context(|| format!("POST {url} failed"))?;

        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            eyre::bail!(
                "POST {url} returned {status} for commitment tx {:?}: {body}",
                commitment_tx.id()
            );
        }
        Ok(())
    };

    // The operator is removing the stake or a pledge: do not pay for it again.
    if mempool_pledge_provider
        .has_pending_unstake_or_unpledge(&address)
        .await
        .context("checking for a pending unstake or unpledge")?
    {
        warn!(
            ?address,
            "Unstake or unpledge is pending, not posting a stake or pledges"
        );
        return Ok(());
    }

    // now check the canonical state

    let (is_historically_staked, commitment_snapshot) = {
        let block_tree_guard = block_tree_guard.read();
        let is_historically_staked = block_tree_guard
            .canonical_epoch_snapshot()
            .is_staked(address);
        let commitment_snapshot = (*block_tree_guard.canonical_commitment_snapshot()).clone();
        (is_historically_staked, commitment_snapshot)
    };

    // check the commitment snapshot (pending commitment txs for the next epoch rollup)
    // to see if we have pending stakes/commitments already
    let has_pending_stake = commitment_snapshot
        .commitments
        .get(&address)
        .is_some_and(|commitments| commitments.stake.is_some());

    let mut total_cost = U256::zero();

    // if we have a historic or pending stake, don't send another
    let is_staked = is_historically_staked || has_pending_stake;
    if !is_staked {
        debug!(
            "Local mining address {:?} is not staked, staking...",
            &address
        );

        // post a stake tx
        let mut stake_tx = CommitmentTransaction::new_stake(&config.consensus, latest_block_hash);
        signer.sign_commitment(&mut stake_tx)?;

        total_cost += stake_tx.total_cost();

        post_commitment_tx(&stake_tx)
            .await
            .context("posting stake tx")?;
        debug!(
            "Posted stake tx {:?} (value: {}, fee: {})",
            &stake_tx.id(),
            &stake_tx.value(),
            &stake_tx.fee()
        );
    } else {
        debug!("Local mining address {:?} is staked", &address);
    }

    // Consensus accepts a pledge only if the count it carries is the miner's real pledge
    // count. So a pledge posted here cannot raise the real count above the current number of
    // storage modules, even if this node counted on an old chain. Read the count
    // from the built transaction: a second query can give a different one.
    let drive_count = total_module_count as u64;
    for _ in 0..total_module_count {
        let mut pledge_tx = CommitmentTransaction::new_pledge(
            &config.consensus,
            latest_block_hash,
            mempool_pledge_provider.as_ref(),
            address,
        )
        .await;

        let CommitmentTypeV2::Pledge {
            pledge_count_before_executing,
        } = pledge_tx.commitment_type()
        else {
            unreachable!("new_pledge builds a pledge");
        };
        if pledge_count_before_executing >= drive_count {
            debug!(
                pledge_count = pledge_count_before_executing,
                total_module_count, "Pledge count covers the local storage modules"
            );
            break;
        }

        signer.sign_commitment(&mut pledge_tx)?;

        post_commitment_tx(&pledge_tx).await.with_context(|| {
            format!("posting pledge tx with count {pledge_count_before_executing}")
        })?;
        total_cost += pledge_tx.total_cost();
        metrics::record_pledge_tx_posted();

        debug!(
            pledge_count = pledge_count_before_executing,
            tx.id = ?pledge_tx.id(),
            value = %pledge_tx.value(),
            fee = %pledge_tx.fee(),
            "Posted pledge tx"
        );
    }
    debug!(
        "Stake & Pledge check complete - total cost: {}",
        &total_cost
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::runtime::Handle;

    fn v6_config_with_a_data_transaction()
    -> (NodeConfig, irys_testing_utils::utils::tempfile::TempDir) {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::reth_db::mdbx::DatabaseArguments;
        use irys_database::tables::ConsensusTables;
        use irys_database::{
            IrysDatabaseArgs as _, insert_tx_header, open_or_create_db, set_database_schema_version,
        };
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{ConsensusConfig, DataTransactionHeader, DatabaseVersion};

        let dir = TempDirBuilder::new().build();
        let mut config = NodeConfig::testing();
        config.base_directory = dir.path().to_path_buf();
        let db = open_or_create_db(
            config.irys_consensus_data_dir(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open consensus");
        db.update_eyre(|tx| {
            set_database_schema_version(tx, DatabaseVersion::V6)?;
            insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
            Ok(())
        })
        .expect("seed V6 data transaction");
        drop(db);
        (config, dir)
    }

    #[test]
    fn refusing_a_populated_v6_store_does_not_write_a_peer_key() {
        let (config, _dir) = v6_config_with_a_data_transaction();
        let key_path = config.peer_info_dir().join("peer_key.bin");
        assert!(!key_path.exists());
        let http = std::net::TcpListener::bind("127.0.0.1:0").expect("http listener");
        let gossip = std::net::TcpListener::bind("127.0.0.1:0").expect("gossip listener");
        let err = match IrysNode::new_with_listeners(config, http, gossip) {
            Ok(_) => panic!("populated V6 must be refused"),
            Err(err) => err,
        };
        assert_eq!(
            err.downcast_ref::<irys_database::migration::DatabaseMigrationError>(),
            Some(
                &irys_database::migration::DatabaseMigrationError::DataTransactionsBeforeCurrentHeader
            )
        );
        assert!(
            !key_path.exists(),
            "a refused startup must not write peer_key.bin"
        );
    }

    #[test]
    fn populated_v6_without_a_cache_dir_is_refused_before_the_cache_is_created() {
        let (config, _dir) = v6_config_with_a_data_transaction();
        let cache_dir = config.irys_cache_data_dir();
        assert!(!cache_dir.exists());
        let err = super::init_irys_db(&config).expect_err("populated V6 must be refused");
        assert_eq!(
            err.downcast_ref::<irys_database::migration::DatabaseMigrationError>(),
            Some(
                &irys_database::migration::DatabaseMigrationError::DataTransactionsBeforeCurrentHeader
            )
        );
        assert!(
            !cache_dir.exists(),
            "refusing a populated V6 store must not create the cache dir"
        );
    }

    #[test]
    fn newer_cache_stamp_still_reports_populated_v6_data_transactions() {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::metadata::MetadataKey;
        use irys_database::reth_db::mdbx::DatabaseArguments;
        use irys_database::reth_db::transaction::DbTxMut as _;
        use irys_database::tables::{CacheMetadata, CacheTables};
        use irys_database::{IrysDatabaseArgs as _, open_or_create_db};
        use irys_types::DatabaseVersion;

        let (config, _dir) = v6_config_with_a_data_transaction();
        let cache = open_or_create_db(
            config.irys_cache_data_dir(),
            CacheTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open cache");
        cache
            .update_eyre(|tx| {
                tx.put::<CacheMetadata>(
                    MetadataKey::DBSchemaVersion,
                    (u32::from(DatabaseVersion::CURRENT) + 1)
                        .to_le_bytes()
                        .to_vec(),
                )?;
                Ok(())
            })
            .expect("stamp a newer cache");
        drop(cache);

        let err = super::init_irys_db(&config).expect_err("populated V6 must be refused");
        assert_eq!(
            err.downcast_ref::<irys_database::migration::DatabaseMigrationError>(),
            Some(
                &irys_database::migration::DatabaseMigrationError::DataTransactionsBeforeCurrentHeader
            )
        );
    }

    #[test]
    fn v5_with_a_legacy_proof_after_a_clean_block_does_not_create_the_cache_dir() {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::reth_db::mdbx::DatabaseArguments;
        use irys_database::reth_db::tables::{RawKey, RawTable, RawValue};
        use irys_database::reth_db::transaction::DbTxMut as _;
        use irys_database::tables::{ConsensusTables, IrysBlockHeaders};
        use irys_database::{
            IrysDatabaseArgs as _, open_or_create_db, set_database_schema_version,
        };
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::Compact;
        use irys_types::{DatabaseVersion, H256, IrysBlockHeader};

        let dir = TempDirBuilder::new().build();
        let mut config = NodeConfig::testing();
        config.base_directory = dir.path().to_path_buf();
        let db = open_or_create_db(
            config.irys_consensus_data_dir(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open consensus");
        let mut block = IrysBlockHeader::new_mock_header();
        block.block_hash = H256::zero();
        db.update_eyre(|tx| {
            // The proof scan accepts only a version byte of 1. A new tag stops the scan.
            let mut bytes = Vec::new();
            Compact::to_compact(&block, &mut bytes);
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(block.block_hash),
                RawValue::from_vec(bytes),
            )?;
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(H256::repeat_byte(0x22)),
                RawValue::from_vec(
                    include_bytes!("../../database/fixtures/v5_publish_v1_proof_header.bin")
                        .to_vec(),
                ),
            )?;
            set_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })
        .expect("seed V5 header with a later legacy proof");
        drop(db);

        let cache_dir = config.irys_cache_data_dir();
        assert!(!cache_dir.exists());
        let err = super::init_irys_db(&config)
            .expect_err("a V5 store with a legacy proof must be refused");
        assert_eq!(
            err.downcast_ref::<irys_database::migration::DatabaseMigrationError>(),
            Some(&irys_database::migration::DatabaseMigrationError::BlockHeadersWithIngressProofV1)
        );
        assert!(
            !cache_dir.exists(),
            "refusing a V5 store with a legacy proof must not create the cache dir"
        );
    }

    #[test]
    fn bad_v7_cache_without_consensus_does_not_create_the_consensus_dir() {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::reth_db::mdbx::DatabaseArguments;
        use irys_database::reth_db::tables::{RawKey, RawTable, RawValue};
        use irys_database::reth_db::transaction::DbTxMut as _;
        use irys_database::tables::{CacheTables, CachedDataRoots};
        use irys_database::{IrysDatabaseArgs as _, open_or_create_db};
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{DataCommitment, DatabaseVersion, H256};

        let dir = TempDirBuilder::new().build();
        let mut config = NodeConfig::testing();
        config.base_directory = dir.path().to_path_buf();
        let consensus_dir = config.irys_consensus_data_dir();
        let cache_dir = config.irys_cache_data_dir();
        assert!(!consensus_dir.exists());
        let cache = open_or_create_db(
            &cache_dir,
            CacheTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open cache");
        cache
            .update_eyre(|tx| {
                irys_database::set_cache_database_schema_version(tx, DatabaseVersion::V7)?;
                tx.put::<RawTable<CachedDataRoots>>(
                    RawKey::new(DataCommitment(H256::repeat_byte(0x61))),
                    RawValue::from_vec(vec![0, 0x80]),
                )?;
                Ok(())
            })
            .expect("seed a tagged V7 cache row");
        drop(cache);

        let err = super::init_irys_db(&config).expect_err("a bad V7 cache must be refused");
        assert!(err.to_string().contains("CachedDataRoots"), "{err}");
        assert!(
            !consensus_dir.exists(),
            "refusing the cache must not create the consensus directory"
        );
    }

    fn testing_config(dir: &std::path::Path) -> NodeConfig {
        let mut config = NodeConfig::testing();
        config.base_directory = dir.to_path_buf();
        config
    }

    fn consensus_open_args() -> irys_database::reth_db::mdbx::DatabaseArguments {
        irys_database::consensus_db_args(&NodeConfig::testing().database)
            .expect("testing consensus args")
            .with_log_level(None)
            .with_exclusive(Some(false))
    }

    fn open_error_code(err: &irys_database::reth_db::DatabaseError) -> Option<i32> {
        match err {
            irys_database::reth_db::DatabaseError::Open(info)
            | irys_database::reth_db::DatabaseError::InitTx(info)
            | irys_database::reth_db::DatabaseError::Read(info) => Some(info.code),
            _ => None,
        }
    }

    fn is_wanna_recovery(err: &irys_database::reth_db::DatabaseError) -> bool {
        open_error_code(err)
            == Some(irys_database::reth_db::mdbx::Error::WannaRecovery.to_err_code())
    }

    /// The child commits with `UtterlyNoSync` and exits without closing the
    /// environment, so the next read-only open needs recovery.
    fn leave_unsynced_consensus(path: &std::ffi::OsStr) -> ! {
        use irys_database::reth_db::Database as _;

        let path = std::path::Path::new(path);
        let with_row = std::env::var_os("IRYS_UNSYNCED_MDBX_ROW").is_some();
        let env = irys_database::reth_db::DatabaseEnv::open(
            path,
            irys_database::reth_db::DatabaseEnvKind::RW,
            consensus_open_args(),
        )
        .expect("open env to leave unsynced");
        // A commit with no page change does not leave an unsteady meta. A
        // deleted row still commits, and the named table stays empty.
        env.update(|tx| {
            let db = tx
                .inner()
                .create_db(
                    Some("IrysBlockHeaders"),
                    irys_database::reth_db::mdbx::DatabaseFlags::empty(),
                )
                .map_err(|err| eyre::eyre!("create table: {err}"))?;
            tx.inner()
                .put(
                    db.dbi(),
                    b"k",
                    b"v",
                    irys_database::reth_db::mdbx::WriteFlags::empty(),
                )
                .map_err(|err| eyre::eyre!("put row: {err}"))?;
            if !with_row {
                tx.inner()
                    .del(db.dbi(), b"k", None)
                    .map_err(|err| eyre::eyre!("delete row: {err}"))?;
            }
            Ok::<(), eyre::Report>(())
        })
        .expect("commit")
        .expect("seed");
        std::fs::write(path.join("left-unsynced"), b"1").expect("marker");
        std::mem::forget(env);
        unsafe extern "C" {
            fn _exit(status: i32) -> !;
        }
        unsafe { _exit(0) }
    }

    fn spawn_unsynced_consensus(path: &std::path::Path, with_row: bool, test_name: &str) {
        let mut cmd = std::process::Command::new(std::env::current_exe().expect("test exe"));
        cmd.env("IRYS_UNSYNCED_MDBX_PATH", path);
        if with_row {
            cmd.env("IRYS_UNSYNCED_MDBX_ROW", "1");
        } else {
            cmd.env_remove("IRYS_UNSYNCED_MDBX_ROW");
        }
        cmd.args(["--exact", test_name, "--test-threads", "1"]);
        let output = cmd.output().expect("spawn unsynced child");
        assert!(
            output.status.success(),
            "unsynced child failed: status {} stderr {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(
            path.join("left-unsynced").is_file(),
            "child exited before the unsynced commit"
        );
    }

    fn assert_consensus_wants_recovery(path: &std::path::Path) {
        let err = irys_database::reth_db::DatabaseEnv::open(
            path,
            irys_database::reth_db::DatabaseEnvKind::RO,
            consensus_open_args(),
        )
        .expect_err("read-only open of an unsynced env");
        assert!(
            is_wanna_recovery(&err),
            "expected MDBX recovery, got {err:?}"
        );
    }

    #[test]
    fn existing_v8_pair_scans_consensus_twice() {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::open_or_create_db;
        use irys_database::tables::{CacheTables, ConsensusTables};
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::DatabaseVersion;

        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus = open_or_create_db(
            config.irys_consensus_data_dir(),
            ConsensusTables::ALL,
            irys_database::consensus_db_args(&config.database).expect("consensus args"),
        )
        .expect("open consensus");
        let cache = open_or_create_db(
            config.irys_cache_data_dir(),
            CacheTables::ALL,
            irys_database::cache_db_args(&config.database).expect("cache args"),
        )
        .expect("open cache");
        consensus
            .update_eyre(|tx| {
                irys_database::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                Ok(())
            })
            .expect("stamp consensus V8");
        cache
            .update_eyre(|tx| {
                irys_database::set_cache_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                Ok(())
            })
            .expect("stamp cache V8");
        irys_database::migration::reset_full_consensus_scans(&consensus);
        drop(cache);
        drop(consensus);

        let db = super::init_irys_db(&config).expect("open an existing V8 pair");
        assert_eq!(irys_database::migration::full_consensus_scans(&db), 2);
    }

    #[test]
    fn empty_env_without_named_tables_opens_through_init() {
        use irys_testing_utils::utils::TempDirBuilder;

        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus_dir = config.irys_consensus_data_dir();
        std::fs::create_dir_all(&consensus_dir).expect("consensus dir");
        let env = irys_database::reth_db::DatabaseEnv::open(
            &consensus_dir,
            irys_database::reth_db::DatabaseEnvKind::RW,
            consensus_open_args(),
        )
        .expect("create an env with no named tables");
        drop(env);

        super::init_irys_db(&config).expect("an empty store with no named tables must open");
    }

    #[test]
    fn rows_without_a_metadata_table_are_refused_through_init() {
        use irys_database::reth_db::Database as _;
        use irys_testing_utils::utils::TempDirBuilder;

        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus_dir = config.irys_consensus_data_dir();
        let cache_dir = config.irys_cache_data_dir();
        std::fs::create_dir_all(&consensus_dir).expect("consensus dir");
        let env = irys_database::reth_db::DatabaseEnv::open(
            &consensus_dir,
            irys_database::reth_db::DatabaseEnvKind::RW,
            consensus_open_args(),
        )
        .expect("create an env with no named tables");
        env.update(|tx| {
            let db = tx
                .inner()
                .create_db(
                    Some("IrysBlockHeaders"),
                    irys_database::reth_db::mdbx::DatabaseFlags::empty(),
                )
                .map_err(|err| eyre::eyre!("create table: {err}"))?;
            tx.inner()
                .put(
                    db.dbi(),
                    b"k",
                    b"v",
                    irys_database::reth_db::mdbx::WriteFlags::empty(),
                )
                .map_err(|err| eyre::eyre!("put row: {err}"))?;
            Ok::<(), eyre::Report>(())
        })
        .expect("write txn")
        .expect("seed one block-header row");
        drop(env);

        let err = super::init_irys_db(&config)
            .expect_err("a named table with a row and no metadata table must be refused");
        assert!(
            err.downcast_ref::<irys_database::reth_db::DatabaseError>()
                .is_some(),
            "got: {err}"
        );
        assert!(!cache_dir.exists(), "refusal must not create the cache dir");
    }

    fn cache_open_args() -> irys_database::reth_db::mdbx::DatabaseArguments {
        irys_database::cache_db_args(&NodeConfig::testing().database)
            .expect("testing cache args")
            .with_log_level(None)
            .with_exclusive(Some(false))
    }

    fn create_bare_env(
        path: &std::path::Path,
        args: irys_database::reth_db::mdbx::DatabaseArguments,
    ) {
        std::fs::create_dir_all(path).expect("database directory");
        let env = irys_database::reth_db::DatabaseEnv::open(
            path,
            irys_database::reth_db::DatabaseEnvKind::RW,
            args,
        )
        .expect("create an env with no named tables");
        drop(env);
    }

    fn write_raw_row(
        path: &std::path::Path,
        table: &str,
        args: irys_database::reth_db::mdbx::DatabaseArguments,
    ) {
        use irys_database::reth_db::Database as _;

        std::fs::create_dir_all(path).expect("database directory");
        let env = irys_database::reth_db::DatabaseEnv::open(
            path,
            irys_database::reth_db::DatabaseEnvKind::RW,
            args,
        )
        .expect("create env");
        env.update(|tx| {
            let db = tx
                .inner()
                .create_db(
                    Some(table),
                    irys_database::reth_db::mdbx::DatabaseFlags::empty(),
                )
                .map_err(|err| eyre::eyre!("create table: {err}"))?;
            tx.inner()
                .put(
                    db.dbi(),
                    b"k",
                    b"v",
                    irys_database::reth_db::mdbx::WriteFlags::empty(),
                )
                .map_err(|err| eyre::eyre!("put row: {err}"))?;
            Ok::<(), eyre::Report>(())
        })
        .expect("write txn")
        .expect("seed one row");
        drop(env);
    }

    fn schema_table_is_missing(path: &std::path::Path, cache: bool) -> bool {
        use irys_database::reth_db::Database as _;

        let args = if cache {
            cache_open_args()
        } else {
            consensus_open_args()
        };
        let env = irys_database::reth_db::DatabaseEnv::open(
            path,
            irys_database::reth_db::DatabaseEnvKind::RO,
            args,
        )
        .expect("reopen the store");
        let read = if cache {
            env.view(irys_database::cache_database_schema_version)
        } else {
            env.view(irys_database::database_schema_version)
        };
        match read {
            Ok(Ok(_)) => false,
            Ok(Err(err)) | Err(err) => {
                open_error_code(&err)
                    == Some(irys_database::reth_db::mdbx::Error::NotFound.to_err_code())
            }
        }
    }

    fn stamp_opened_cache(path: &std::path::Path, version: irys_types::DatabaseVersion) {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::open_or_create_db;
        use irys_database::tables::CacheTables;

        let cache = open_or_create_db(
            path,
            CacheTables::ALL,
            irys_database::cache_db_args(&NodeConfig::testing().database).expect("cache args"),
        )
        .expect("open cache");
        cache
            .update_eyre(|tx| {
                irys_database::set_cache_database_schema_version(tx, version)?;
                Ok(())
            })
            .expect("stamp cache");
    }

    fn assert_current_pair(db: &irys_database::DatabaseProvider) {
        use irys_database::reth_db::Database as _;
        use irys_types::DatabaseVersion;

        let consensus = db
            .view(irys_database::database_schema_version)
            .expect("consensus tx")
            .expect("consensus stamp");
        let cache = db
            .cache()
            .view(irys_database::cache_database_schema_version)
            .expect("cache tx")
            .expect("cache stamp");
        assert_eq!(consensus, Some(u32::from(DatabaseVersion::CURRENT)));
        assert_eq!(cache, Some(u32::from(DatabaseVersion::CURRENT)));
    }

    /// An empty consensus file has no `Metadata` table. A V7 cache must not
    /// make that missing table a hard error.
    #[test]
    fn empty_consensus_with_v7_cache_opens_through_init() {
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::DatabaseVersion;

        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        create_bare_env(&config.irys_consensus_data_dir(), consensus_open_args());
        stamp_opened_cache(&config.irys_cache_data_dir(), DatabaseVersion::V7);

        let db = super::init_irys_db(&config)
            .expect("an empty consensus store paired with a V7 cache must open");
        assert_current_pair(&db);
    }

    /// Same pair as the V7 case, with a cache that is already at the current stamp.
    #[test]
    fn empty_consensus_with_v8_cache_opens_through_init() {
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::DatabaseVersion;

        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        create_bare_env(&config.irys_consensus_data_dir(), consensus_open_args());
        stamp_opened_cache(&config.irys_cache_data_dir(), DatabaseVersion::CURRENT);

        let db = super::init_irys_db(&config)
            .expect("an empty consensus store paired with a V8 cache must open");
        assert_current_pair(&db);
    }

    /// A crash can leave the cache file before `CacheMetadata` exists.
    /// A current consensus store must still open that empty cache.
    #[test]
    fn current_consensus_with_empty_cache_opens_through_init() {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::open_or_create_db;
        use irys_database::tables::ConsensusTables;
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::DatabaseVersion;

        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus = open_or_create_db(
            config.irys_consensus_data_dir(),
            ConsensusTables::ALL,
            irys_database::consensus_db_args(&config.database).expect("consensus args"),
        )
        .expect("open consensus");
        consensus
            .update_eyre(|tx| {
                irys_database::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                Ok(())
            })
            .expect("stamp consensus");
        drop(consensus);
        create_bare_env(&config.irys_cache_data_dir(), cache_open_args());
        assert!(
            schema_table_is_missing(&config.irys_cache_data_dir(), true),
            "the cache fixture must have no CacheMetadata table"
        );

        let db = super::init_irys_db(&config)
            .expect("a current consensus store with an empty unstamped cache must open");
        assert_current_pair(&db);
    }

    /// A cache row with no `CacheMetadata` table is refused before the
    /// consensus directory is created.
    #[test]
    fn populated_cache_without_metadata_does_not_create_consensus() {
        use irys_testing_utils::utils::TempDirBuilder;

        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus_dir = config.irys_consensus_data_dir();
        let cache_dir = config.irys_cache_data_dir();
        assert!(!consensus_dir.exists());
        write_raw_row(&cache_dir, "CachedDataRoots", cache_open_args());
        assert!(schema_table_is_missing(&cache_dir, true));

        let err = super::init_irys_db(&config)
            .expect_err("a populated cache with no metadata table must be refused");
        assert!(
            err.downcast_ref::<irys_database::reth_db::DatabaseError>()
                .is_some(),
            "got: {err}"
        );
        assert!(
            !consensus_dir.exists(),
            "refusal must not create the consensus directory"
        );
        assert!(
            schema_table_is_missing(&cache_dir, true),
            "refusal must not create CacheMetadata"
        );
    }

    /// One row in a table outside the fixed name list, and no `Metadata` table.
    /// Startup must refuse before it creates `Metadata` or the cache store.
    #[test]
    fn unknown_table_without_metadata_is_refused_before_init_writes() {
        use irys_testing_utils::utils::TempDirBuilder;

        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus_dir = config.irys_consensus_data_dir();
        let cache_dir = config.irys_cache_data_dir();
        write_raw_row(&consensus_dir, "OutsideIrysTables", consensus_open_args());
        assert!(schema_table_is_missing(&consensus_dir, false));

        let err = super::init_irys_db(&config)
            .expect_err("a row in an unknown table with no metadata table must be refused");
        assert!(
            err.downcast_ref::<irys_database::reth_db::DatabaseError>()
                .is_some(),
            "got: {err}"
        );
        assert!(
            schema_table_is_missing(&consensus_dir, false),
            "refusal must not create Metadata"
        );
        assert!(!cache_dir.exists(), "refusal must not create the cache dir");
    }

    #[test]
    fn directory_at_the_cache_file_does_not_create_consensus() {
        use irys_testing_utils::utils::TempDirBuilder;

        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus_dir = config.irys_consensus_data_dir();
        let cache_file = config.irys_cache_data_dir().join("mdbx.dat");
        std::fs::create_dir_all(&cache_file).expect("directory where mdbx.dat would be");
        assert!(!consensus_dir.exists());

        let err = super::init_irys_db(&config).expect_err("a directory is not a database file");
        assert!(
            !consensus_dir.exists(),
            "a directory at the cache file must not create the consensus dir, got: {err}"
        );
        assert!(
            err.to_string().contains("not a database file"),
            "got: {err}"
        );
    }

    #[test]
    fn corrupt_consensus_file_keeps_the_database_error() {
        use irys_testing_utils::utils::TempDirBuilder;

        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus_dir = config.irys_consensus_data_dir();
        let cache_dir = config.irys_cache_data_dir();
        std::fs::create_dir_all(&consensus_dir).expect("consensus dir");
        std::fs::write(consensus_dir.join("mdbx.dat"), b"not a database").expect("bad file");

        let err = super::init_irys_db(&config).expect_err("a corrupt file must not open");
        assert!(
            err.downcast_ref::<irys_database::reth_db::DatabaseError>()
                .is_some(),
            "the MDBX error code must survive preflight, got: {err}"
        );
        assert!(
            !cache_dir.exists(),
            "the failed open must not create the cache"
        );
    }

    #[test]
    fn unsynced_empty_consensus_opens_through_init() {
        use irys_testing_utils::utils::TempDirBuilder;

        if let Some(path) = std::env::var_os("IRYS_UNSYNCED_MDBX_PATH") {
            leave_unsynced_consensus(&path);
        }
        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus_dir = config.irys_consensus_data_dir();
        std::fs::create_dir_all(&consensus_dir).expect("consensus dir");
        spawn_unsynced_consensus(
            &consensus_dir,
            false,
            "chain::tests::unsynced_empty_consensus_opens_through_init",
        );
        assert_consensus_wants_recovery(&consensus_dir);

        super::init_irys_db(&config).expect("recovery of an empty unsynced env must open");
    }

    /// The second open does not repair the file. The caller still receives the
    /// MDBX recovery code and the store path.
    #[test]
    fn unsynced_consensus_without_retry_returns_the_recovery_code() {
        use irys_testing_utils::utils::TempDirBuilder;

        if let Some(path) = std::env::var_os("IRYS_UNSYNCED_MDBX_PATH") {
            leave_unsynced_consensus(&path);
        }
        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus_dir = config.irys_consensus_data_dir();
        let cache_dir = config.irys_cache_data_dir();
        std::fs::create_dir_all(&consensus_dir).expect("consensus dir");
        spawn_unsynced_consensus(
            &consensus_dir,
            false,
            "chain::tests::unsynced_consensus_without_retry_returns_the_recovery_code",
        );
        assert_consensus_wants_recovery(&consensus_dir);

        let err = irys_database::migration::check_existing_store_pair_without_recovery(
            &consensus_dir,
            &cache_dir,
            irys_database::consensus_db_args(&config.database).expect("consensus args"),
            irys_database::cache_db_args(&config.database).expect("cache args"),
        )
        .expect_err("a no-retry open of an unsynced store must fail");
        let code = err.chain().find_map(|cause| {
            cause
                .downcast_ref::<irys_database::reth_db::DatabaseError>()
                .and_then(open_error_code)
        });
        assert_eq!(
            code,
            Some(irys_database::reth_db::mdbx::Error::WannaRecovery.to_err_code()),
            "{err:?}"
        );
        assert!(
            err.to_string()
                .contains(&consensus_dir.display().to_string()),
            "{err}"
        );
        assert!(
            !cache_dir.exists(),
            "the no-retry refusal must not create the cache"
        );
    }

    #[test]
    fn unsynced_rows_without_metadata_are_refused_after_recovery() {
        use irys_testing_utils::utils::TempDirBuilder;

        if let Some(path) = std::env::var_os("IRYS_UNSYNCED_MDBX_PATH") {
            leave_unsynced_consensus(&path);
        }
        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus_dir = config.irys_consensus_data_dir();
        let cache_dir = config.irys_cache_data_dir();
        std::fs::create_dir_all(&consensus_dir).expect("consensus dir");
        spawn_unsynced_consensus(
            &consensus_dir,
            true,
            "chain::tests::unsynced_rows_without_metadata_are_refused_after_recovery",
        );
        assert_consensus_wants_recovery(&consensus_dir);

        let err = super::init_irys_db(&config)
            .expect_err("rows without metadata must still be refused after recovery");
        assert!(
            err.downcast_ref::<irys_database::reth_db::DatabaseError>()
                .is_some(),
            "got: {err}"
        );
        assert!(!cache_dir.exists(), "refusal must not create the cache dir");
        irys_database::reth_db::DatabaseEnv::open(
            &consensus_dir,
            irys_database::reth_db::DatabaseEnvKind::RO,
            consensus_open_args(),
        )
        .expect("recovery runs before the row refusal, so a later read-only open works");
    }

    #[test]
    fn readable_bad_cache_is_refused_before_consensus_recovery() {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::reth_db::mdbx::DatabaseArguments;
        use irys_database::reth_db::tables::{RawKey, RawTable, RawValue};
        use irys_database::reth_db::transaction::DbTxMut as _;
        use irys_database::tables::{CacheTables, CachedDataRoots};
        use irys_database::{IrysDatabaseArgs as _, open_or_create_db};
        use irys_testing_utils::utils::TempDirBuilder;
        use irys_types::{DataCommitment, DatabaseVersion, H256};

        if let Some(path) = std::env::var_os("IRYS_UNSYNCED_MDBX_PATH") {
            leave_unsynced_consensus(&path);
        }
        let dir = TempDirBuilder::new().build();
        let config = testing_config(dir.path());
        let consensus_dir = config.irys_consensus_data_dir();
        std::fs::create_dir_all(&consensus_dir).expect("consensus dir");
        spawn_unsynced_consensus(
            &consensus_dir,
            false,
            "chain::tests::readable_bad_cache_is_refused_before_consensus_recovery",
        );
        assert_consensus_wants_recovery(&consensus_dir);

        let cache = open_or_create_db(
            config.irys_cache_data_dir(),
            CacheTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open cache");
        cache
            .update_eyre(|tx| {
                irys_database::set_cache_database_schema_version(tx, DatabaseVersion::V7)?;
                tx.put::<RawTable<CachedDataRoots>>(
                    RawKey::new(DataCommitment(H256::repeat_byte(0x61))),
                    RawValue::from_vec(vec![0, 0x80]),
                )?;
                Ok(())
            })
            .expect("seed a tagged V7 cache row");
        drop(cache);

        let err = super::init_irys_db(&config).expect_err("a bad V7 cache must be refused");
        assert!(err.to_string().contains("CachedDataRoots"), "{err}");
        assert_consensus_wants_recovery(&consensus_dir);
    }

    mod vdf_free_run {
        use super::*;

        const TARGET: Duration = Duration::from_secs(1);
        /// The shipped default, under which the multiple is the binding bound.
        const BUDGET: Duration = Duration::from_secs(15);

        /// At or under the target the free-run is unambiguously worth keeping —
        /// this is the mining node's own operating point.
        #[test]
        fn allowed_at_and_under_chain_rate() {
            assert!(vdf_free_run_allowed(
                Duration::from_millis(200),
                TARGET,
                BUDGET
            ));
            assert!(vdf_free_run_allowed(TARGET, TARGET, BUDGET));
        }

        /// The boundary is inclusive, so a machine measured exactly at the
        /// multiple keeps free-running rather than flapping on rounding.
        #[test]
        fn boundary_is_inclusive() {
            let boundary = TARGET * MAX_FREE_RUN_STEP_MULTIPLE;
            assert!(vdf_free_run_allowed(boundary, TARGET, BUDGET));
            assert!(!vdf_free_run_allowed(
                boundary + Duration::from_millis(1),
                TARGET,
                BUDGET
            ));
        }

        /// An operator who lowers `vdf.progress_timeout_secs` below the fixed
        /// multiple gets the tighter bound. Without this the cutoff would permit
        /// a free-run whose every step outlasts the budget, freezing the step
        /// counter and tripping the never-mislabel panic at the tip.
        #[test]
        fn a_lowered_stall_budget_binds_before_the_multiple() {
            let budget = Duration::from_secs(6);
            // 2/3 of a 6s budget, so the boundary sits at 4s.
            assert!(vdf_free_run_allowed(Duration::from_secs(4), TARGET, budget));
            assert!(!vdf_free_run_allowed(
                Duration::from_millis(4001),
                TARGET,
                budget
            ));
            // Well inside the 10x multiple, but past the budget fraction.
            assert!(!vdf_free_run_allowed(
                Duration::from_secs(5),
                TARGET,
                budget
            ));
        }

        /// The budget bound must leave real headroom, not merely land under the
        /// budget: the benchmark is a single idle-machine sample, and the waiter
        /// trips the moment a step reaches the budget.
        #[rstest::rstest]
        #[case(3)]
        #[case(6)]
        #[case(15)]
        #[case(60)]
        fn the_budget_bound_leaves_headroom(#[case] budget_secs: u64) {
            let budget = Duration::from_secs(budget_secs);
            // A step lasting the whole budget is always refused...
            assert!(!vdf_free_run_allowed(budget, TARGET, budget));
            // ...and so is anything in the top third of it.
            let (num, den) = MAX_FREE_RUN_STALL_BUDGET_FRACTION;
            let boundary_ms = budget.as_millis() * num / den;
            assert!(!vdf_free_run_allowed(
                Duration::from_millis(boundary_ms as u64 + 1),
                Duration::from_secs(budget_secs),
                budget
            ));
        }

        /// The budget only ever tightens. A generous timeout must not license a
        /// free-run past the multiple, which bounds usefulness rather than safety.
        #[test]
        fn a_generous_budget_does_not_relax_the_multiple() {
            let budget = Duration::from_secs(600);
            let boundary = TARGET * MAX_FREE_RUN_STEP_MULTIPLE;
            assert!(vdf_free_run_allowed(boundary, TARGET, budget));
            assert!(!vdf_free_run_allowed(
                boundary + Duration::from_millis(1),
                TARGET,
                budget
            ));
        }

        /// At the shipped default the two bounds coincide exactly, so adding the
        /// budget bound changed no default behaviour and the fraction is the
        /// headroom the default already shipped. If either constant moves, this
        /// is the test that says so.
        #[test]
        fn the_two_bounds_coincide_at_the_default_stall_budget() {
            let budget = Duration::from_secs(NodeConfig::testing().vdf.progress_timeout_secs);
            assert_eq!(budget, BUDGET, "BUDGET must track the shipped default");
            let (num, den) = MAX_FREE_RUN_STALL_BUDGET_FRACTION;
            assert_eq!(
                budget.as_millis() * num / den,
                (TARGET * MAX_FREE_RUN_STEP_MULTIPLE).as_millis(),
                "the budget fraction must equal the fixed multiple at the default budget, \
                 or the default's free-run behaviour has changed"
            );
        }

        /// Scales with the target rather than assuming one second.
        #[test]
        fn scales_with_the_target_step() {
            let target = Duration::from_millis(500);
            assert!(vdf_free_run_allowed(Duration::from_secs(5), target, BUDGET));
            assert!(!vdf_free_run_allowed(
                Duration::from_millis(5001),
                target,
                BUDGET
            ));
        }
    }

    /// Drives `await_lifecycle_init` against a synthetic lifecycle that mirrors how
    /// `node_lifecycle`'s early-return paths behave: send `Err` on the oneshot, then
    /// park forever so the recv arm reliably wins the select (without the park, the
    /// JoinHandle arm could race the recv and surface a different — still
    /// informative — error). Verifies the recv-arm error carries the real cause
    /// instead of the previous opaque `"channel closed"`.
    #[tokio::test]
    async fn await_lifecycle_init_surfaces_real_init_error() {
        let (tx, mut rx) = oneshot::channel::<eyre::Result<u32>>();
        let mut handle: tokio::task::JoinHandle<ShutdownReason> =
            Handle::current().spawn(async move {
                let err = eyre::eyre!("init_services failed: simulated db open error");
                let _ = tx.send(Err(err));
                std::future::pending::<ShutdownReason>().await
            });

        let result = await_lifecycle_init(&mut rx, &mut handle).await;
        handle.abort();
        let err = result.expect_err("expected error from synthetic lifecycle");
        let chain = format!("{err:?}");
        assert!(
            chain.contains("init_services failed") && chain.contains("simulated db open error"),
            "expected real cause in error chain, got: {chain}"
        );
        assert!(
            !chain.contains("channel closed"),
            "should not contain 'channel closed' opacity, got: {chain}"
        );
    }

    /// If the lifecycle drops the sender without producing a result (sender goes out
    /// of scope), the recv arm sees `RecvError`; we surface a self-describing eyre
    /// error instead of leaking the raw recv error text.
    #[tokio::test]
    async fn await_lifecycle_init_reports_dropped_sender() {
        let (tx, mut rx) = oneshot::channel::<eyre::Result<u32>>();
        let mut handle = Handle::current().spawn(async move {
            drop(tx);
            ShutdownReason::FatalError("sender dropped before send".into())
        });

        let result = await_lifecycle_init(&mut rx, &mut handle).await;
        let err = result.expect_err("expected error when sender is dropped");
        let chain = format!("{err:?}");
        // The lifecycle JoinHandle arm may resolve first (returning the FatalError reason)
        // or the recv arm may win the race — both are valid surfaces, both must be informative
        // and neither must be the previous opaque `"channel closed"`.
        let acceptable = chain.contains("lifecycle dropped IrysNodeCtx sender")
            || chain.contains("lifecycle exited during init")
            || chain.contains("sender dropped before send");
        assert!(acceptable, "expected informative error, got: {chain}");
    }

    /// A panic inside the lifecycle task is rethrown with its original payload so the
    /// global panic hook sees the real panic, instead of `start()` masking it as a
    /// generic recv error.
    #[tokio::test]
    #[should_panic(expected = "deliberate lifecycle panic")]
    async fn await_lifecycle_init_resumes_unwind_on_lifecycle_panic() {
        let (_tx, mut rx) = oneshot::channel::<eyre::Result<u32>>();
        let mut handle: tokio::task::JoinHandle<ShutdownReason> =
            Handle::current().spawn(async move {
                panic!("deliberate lifecycle panic");
            });
        let _ = await_lifecycle_init(&mut rx, &mut handle).await;
    }

    /// On the success path the helper returns the produced value cleanly.
    #[tokio::test]
    async fn await_lifecycle_init_returns_value_on_success() {
        let (tx, mut rx) = oneshot::channel::<eyre::Result<u32>>();
        let mut handle = Handle::current().spawn(async move {
            let _ = tx.send(Ok(42));
            // Hold the lifecycle alive past the recv so the recv arm wins the select.
            std::future::pending::<ShutdownReason>().await
        });

        let value = await_lifecycle_init(&mut rx, &mut handle)
            .await
            .expect("expected success");
        assert_eq!(value, 42);
        handle.abort();
    }

    /// Regression: when the lifecycle's early-return path fires both
    /// `tx.send(Err(err))` AND the JoinHandle return in the same scheduler
    /// tick, the recv arm must win — otherwise the cause-bearing oneshot
    /// loses to the JoinHandle arm and the caller sees a generic
    /// "lifecycle exited during init with reason: ...". `biased;` enforces
    /// the recv-first ordering.
    ///
    /// Run 50 iterations: without `biased;`, tokio's select! picks a random
    /// ready branch each call, so ~half would surface the wrong arm. 50
    /// iterations make the regression effectively impossible to miss
    /// (probability of all 50 hitting recv by chance is ~(0.5)^50 ≈ 10^-15).
    #[tokio::test]
    async fn await_lifecycle_init_recv_arm_wins_race_with_joinhandle() {
        for iteration in 0..50 {
            let (tx, mut rx) = oneshot::channel::<eyre::Result<u32>>();
            let mut handle: tokio::task::JoinHandle<ShutdownReason> =
                Handle::current().spawn(async move {
                    let err = eyre::eyre!("init_services failed: real cause");
                    let _ = tx.send(Err(err));
                    ShutdownReason::FatalError("init_services failed: real cause".into())
                });
            // Wait until the spawned task has both sent on the oneshot and
            // returned — so both branches become Ready in the next select! poll.
            while !handle.is_finished() {
                tokio::task::yield_now().await;
            }
            let result = await_lifecycle_init(&mut rx, &mut handle).await;
            let err = result.expect_err("expected error");
            let chain = format!("{err:?}");
            assert!(
                chain.contains("real cause"),
                "iteration {iteration}: recv arm must win the race so the cause survives; got: {chain}"
            );
            assert!(
                !chain.contains("lifecycle exited during init with reason"),
                "iteration {iteration}: JoinHandle arm must not win when oneshot is also ready; got: {chain}"
            );
        }
    }

    /// `fetch_genesis_from_trusted_peer` checks the header, then requests
    /// commitment transactions. Moving that fetch above the checks requests a
    /// transaction for a header the node is about to reject.
    mod genesis_header_before_commitments {
        use super::*;
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_testing_utils::{TempDirBuilder, mock_header_with_commitments};
        use irys_types::{
            BlockIndexItem, CombinedBlockHeader, ExecutionHeader, H256, IrysBlockHeader, NodeMode,
            PeerAddress, RethPeerInfo,
        };
        use std::io::{ErrorKind, Read as _, Write as _};
        use std::net::TcpListener;
        use std::panic::AssertUnwindSafe;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc::{self, TryRecvError};
        use std::time::Duration;

        #[derive(Clone, Copy, Debug)]
        enum HeaderFault {
            Version2,
            BadV1Signature,
            WrongPin,
        }

        fn panic_text(payload: Box<dyn std::any::Any + Send>) -> String {
            if let Some(message) = payload.downcast_ref::<String>() {
                return message.clone();
            }
            if let Some(message) = payload.downcast_ref::<&str>() {
                return (*message).to_string();
            }
            "panic payload was not text".to_string()
        }

        fn system_tx_id() -> H256 {
            H256::repeat_byte(0x11)
        }

        /// A signed header with one commitment id, and the pin the node expects.
        fn header_and_pin(fault: HeaderFault) -> (IrysBlockHeader, H256) {
            let mut header = mock_header_with_commitments(0, vec![system_tx_id()]);
            match fault {
                HeaderFault::Version2 => {
                    header = match header {
                        IrysBlockHeader::V1(inner) => IrysBlockHeader::V2(inner),
                        IrysBlockHeader::V2(inner) => IrysBlockHeader::V2(inner),
                    };
                    header.vdf_limiter_info.global_step_number = 1;
                    header.vdf_limiter_info.steps = irys_types::H256List(vec![H256::zero()]);
                    // A version 2 capacity header carries no chunk.
                    header.poa.tx_path = None;
                    header.poa.data_path = None;
                    header.poa.ledger_id = None;
                    header.poa.chunk = None;
                    header.test_sign();
                    let pin = H256::repeat_byte(0xAB);
                    assert_ne!(pin, header.block_hash, "the pin must miss this header");
                    assert!(
                        header.is_signature_and_poa_chunk_valid(
                            &irys_types::ConsensusConfig::testing()
                        ),
                        "a later version check would still pass the signature"
                    );
                    (header, pin)
                }
                HeaderFault::BadV1Signature => {
                    header.test_sign();
                    let pin = header.block_hash;
                    // `reward_address` is in the version 1 signing preimage.
                    // The stored id is the hash of the signature, so it stays.
                    header.reward_address = irys_types::IrysAddress::repeat_byte(0x42);
                    let chain_id = irys_types::ConsensusConfig::testing().chain_id;
                    assert_eq!(header.block_hash, pin, "the stored id is unchanged");
                    assert_eq!(
                        header.compute_block_hash(chain_id),
                        pin,
                        "a version 1 id is the hash of the signature"
                    );
                    assert!(
                        !header.is_signature_and_poa_chunk_valid(
                            &irys_types::ConsensusConfig::testing()
                        ),
                        "a signed field no longer matches the signature"
                    );
                    (header, pin)
                }
                HeaderFault::WrongPin => {
                    header.test_sign();
                    let pin = H256::repeat_byte(0xAB);
                    assert_ne!(pin, header.block_hash);
                    assert!(
                        header.is_signature_valid(irys_types::ConsensusConfig::testing().chain_id),
                        "the signature is valid, so only the pin rejects this header"
                    );
                    (header, pin)
                }
            }
        }

        fn expected_panic(fault: HeaderFault) -> &'static str {
            match fault {
                HeaderFault::Version2 => "genesis header must be version 1",
                HeaderFault::BadV1Signature => "Invalid genesis block signature",
                HeaderFault::WrongPin => "Genesis block hash mismatch",
            }
        }

        const REQUEST_LINE_LIMIT: usize = 8192;

        /// Stops the accept loop when dropped.
        struct ServeGuard(Option<mpsc::Sender<()>>);

        impl Drop for ServeGuard {
            fn drop(&mut self) {
                if let Some(shutdown) = self.0.take() {
                    let _ = shutdown.send(());
                }
            }
        }

        /// Read until the request line ends, the size bound, EOF, or the 2 s
        /// read timeout. `partial_reads` counts reads that have not reached
        /// the terminator yet.
        fn read_request(stream: &mut std::net::TcpStream, partial_reads: &AtomicUsize) -> String {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = Vec::new();
            let mut tmp = [0_u8; 512];
            while buf.len() < REQUEST_LINE_LIMIT && !buf.windows(2).any(|window| window == b"\r\n")
            {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        let room = REQUEST_LINE_LIMIT - buf.len();
                        buf.extend_from_slice(&tmp[..n.min(room)]);
                        if !buf.windows(2).any(|window| window == b"\r\n") {
                            partial_reads.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                    Err(_) => break,
                }
            }
            String::from_utf8_lossy(&buf).into_owned()
        }

        /// Serves the block index and the header. A transaction route returns
        /// 404 and counts the request. The listener stops when the guard drops.
        /// `split_body` writes the headers and then the body. The body is larger
        /// than one 4,096-byte read and smaller than the 8,192-byte limit, so
        /// that one read cannot include the end marker. The genesis tests
        /// leave the split off.
        fn serve(
            index_json: String,
            block_json: String,
            tx_requests: Arc<AtomicUsize>,
            split_body: bool,
        ) -> (std::net::SocketAddr, ServeGuard, Arc<AtomicUsize>) {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind the mock peer");
            listener.set_nonblocking(true).expect("nonblocking accept");
            let addr = listener.local_addr().expect("mock peer address");
            let (shutdown_tx, shutdown_rx) = mpsc::channel();
            let partial_reads = Arc::new(AtomicUsize::new(0));
            let partial = Arc::clone(&partial_reads);
            std::thread::spawn(move || {
                loop {
                    match shutdown_rx.try_recv() {
                        Ok(()) | Err(TryRecvError::Disconnected) => break,
                        Err(TryRecvError::Empty) => {}
                    }
                    match listener.accept() {
                        Ok((mut stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let request = read_request(&mut stream, &partial);
                            let line = request.lines().next().unwrap_or("");
                            let (status, body) = if line.contains("/v1/tx/") {
                                tx_requests.fetch_add(1, Ordering::SeqCst);
                                ("404 Not Found", String::new())
                            } else if line.contains("block-index") {
                                ("200 OK", index_json.clone())
                            } else if line.contains("/v1/block/") {
                                ("200 OK", block_json.clone())
                            } else {
                                ("404 Not Found", String::new())
                            };
                            let headers = format!(
                                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            );
                            if split_body {
                                let _ = stream.set_nodelay(true);
                                let _ = stream.write_all(headers.as_bytes());
                                let _ = stream.flush();
                                let _ = stream.write_all(body.as_bytes());
                                let _ = stream.flush();
                            } else {
                                let _ = stream.write_all(headers.as_bytes());
                                let _ = stream.write_all(body.as_bytes());
                            }
                        }
                        Err(err) if err.kind() == ErrorKind::WouldBlock => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        Err(_) => break,
                    }
                }
            });
            (addr, ServeGuard(Some(shutdown_tx)), partial_reads)
        }

        #[rstest::rstest]
        #[case::version_2(HeaderFault::Version2)]
        #[case::bad_v1_signature(HeaderFault::BadV1Signature)]
        #[case::wrong_pin(HeaderFault::WrongPin)]
        #[tokio::test]
        async fn genesis_header_is_rejected_before_commitment_requests(#[case] fault: HeaderFault) {
            let (header, pin) = header_and_pin(fault);
            let index_json = serde_json::to_string(&vec![BlockIndexItem {
                block_hash: header.block_hash,
                ..BlockIndexItem::default()
            }])
            .expect("index json");
            let block_json = serde_json::to_string(&CombinedBlockHeader {
                irys: header,
                execution: ExecutionHeader::default(),
            })
            .expect("block json");
            let tx_requests = Arc::new(AtomicUsize::new(0));
            let (peer, _guard, _partial_reads) =
                serve(index_json, block_json, Arc::clone(&tx_requests), false);

            let dir = TempDirBuilder::new().build();
            let mut node_config = NodeConfig::testing();
            node_config.base_directory = dir.path().to_path_buf();
            node_config.node_mode = NodeMode::Miner;
            node_config.trusted_peers = vec![PeerAddress {
                api: peer,
                gossip: peer,
                execution: RethPeerInfo::default(),
            }];
            node_config.consensus.get_mut().expected_genesis_hash = Some(pin);
            let (node_config, http_listener, gossip_listener) =
                IrysNode::bind_listeners(node_config).expect("bind node listeners");
            let node = IrysNode::new_with_listeners(node_config, http_listener, gossip_listener)
                .expect("open the joining node");

            let result = futures::FutureExt::catch_unwind(AssertUnwindSafe(
                node.fetch_genesis_from_trusted_peer(pin),
            ))
            .await;
            let text = panic_text(result.expect_err("a bad genesis header panics"));
            assert!(
                text.contains(expected_panic(fault)),
                "expected {}, got {text}",
                expected_panic(fault)
            );
            assert_eq!(
                tx_requests.load(Ordering::SeqCst),
                0,
                "a rejected header must not request its transactions"
            );
        }

        /// A read that ends inside `/v1/block/` must wait for the rest of the
        /// request line. Routing the first fragment returns 404. The response
        /// body is larger than one 4,096-byte read and smaller than the
        /// 8,192-byte limit. Its end marker is present only when the read
        /// continues through the body.
        #[test]
        fn split_request_line_reaches_the_block_route() {
            let marker = "END-OF-BODY";
            let body_len = 5_000;
            assert!(
                body_len > 4_096 && body_len < REQUEST_LINE_LIMIT,
                "the body must exceed one 4096-byte read and fit under 8192"
            );
            let mut body_bytes = vec![b'a'; body_len];
            let marker_at = body_len - marker.len();
            body_bytes[marker_at..].copy_from_slice(marker.as_bytes());
            let body = String::from_utf8(body_bytes).expect("the marker body is ascii");
            let (addr, _guard, partial_reads) =
                serve(String::new(), body, Arc::new(AtomicUsize::new(0)), true);
            let mut stream = std::net::TcpStream::connect(addr).expect("connect");
            stream.set_nodelay(true).expect("nodelay");
            stream.write_all(b"GET /v1/bl").expect("partial line");
            let started = std::time::Instant::now();
            while partial_reads.load(Ordering::SeqCst) == 0 {
                assert!(
                    started.elapsed() < Duration::from_secs(2),
                    "the server did not observe the partial line"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            stream
                .write_all(b"ock/abc HTTP/1.1\r\nHost: peer\r\n\r\n")
                .expect("rest of the request line");
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .expect("read timeout");
            let mut buf = Vec::new();
            let mut tmp = [0_u8; 512];
            while buf.len() < REQUEST_LINE_LIMIT {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        let room = REQUEST_LINE_LIMIT - buf.len();
                        buf.extend_from_slice(&tmp[..n.min(room)]);
                    }
                    Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                    Err(err)
                        if err.kind() == ErrorKind::WouldBlock
                            || err.kind() == ErrorKind::TimedOut =>
                    {
                        break;
                    }
                    Err(_) => break,
                }
            }
            let response = String::from_utf8_lossy(&buf);
            assert!(
                response.starts_with("HTTP/1.1 200"),
                "a split request line still selects the block route, got {response}"
            );
            assert!(
                response.ends_with(marker),
                "the read must include the end marker, got {} bytes",
                response.len()
            );
        }
    }
}
