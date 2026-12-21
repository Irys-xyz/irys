use actix_http::Request;
use actix_web::App;
use actix_web::http::StatusCode;
use actix_web::test::call_service;
use actix_web::test::{self, TestRequest};
use actix_web::{
    Error,
    body::{BoxBody, MessageBody},
    dev::{Service, ServiceResponse},
};
use alloy_core::primitives::FixedBytes;
use alloy_eips::BlockId;
use eyre::{OptionExt as _, eyre};
use futures::future::select;
use irys_actors::block_discovery::{BlockDiscoveryFacade as _, BlockDiscoveryFacadeImpl};
use irys_actors::shadow_tx_generator::PublishLedgerWithTxs;
use irys_actors::{
    MempoolServiceFacadeImpl,
    block_producer::BlockProducerCommand,
    block_tree_service::{BlockStateUpdated, ReorgEvent},
    block_validation,
    mempool_service::{MempoolServiceMessage, MempoolTxs, TxIngressError},
};
use irys_api_client::{ApiClientExt as _, IrysApiClient};
use irys_api_server::routes;
use irys_api_server::routes::price::{CommitmentPriceInfo, PriceInfo};
use irys_chain::{IrysNode, IrysNodeCtx};
use irys_database::walk_all;
use irys_database::{
    cached_chunk_by_chunk_offset,
    db::{DatabaseProviderCacheExt as _, IrysDatabaseExt as _},
    get_cache_size,
    tables::{CachedChunks, IngressProofs, IrysBlockHeaders},
    tx_header_by_txid,
};
use irys_domain::{
    BlockState, BlockTreeEntry, ChainState, ChunkType, CommitmentSnapshotStatus, EmaSnapshot,
    EpochSnapshot, get_canonical_chain, tip_in_last_quarter_of_ema_interval,
};
use irys_macros_diag_slow::diag_slow;
use irys_p2p::{GossipClient, GossipServer};
use irys_packing::capacity_single::compute_entropy_chunk;
use irys_packing::unpack;

use irys_database::DatabaseProvider;
use irys_storage::ii;
use irys_testing_utils::chunk_bytes_gen;
use irys_testing_utils::utils::TempDirBuilder;
use irys_testing_utils::utils::tempfile::TempDir;
use irys_types::SendTraced as _;
use irys_types::v2::GossipBroadcastMessageV2;
use irys_types::{
    Base64, ChunkBytes, CommitmentTransaction, CommitmentTransactionV2, CommitmentTypeV2,
    CommitmentV2WithMetadata, Config, ConsensusConfig, DataTransaction, DataTransactionHeader,
    IngressProof, IrysBlockHeader, IrysTransactionId, LedgerChunkOffset, NodeConfig, NodeMode,
    PackedChunk, PeerAddress, TxChunkOffset, UnpackedChunk, compute_solution_hash,
};
use irys_types::{
    BlockBody, BlockHash, BlockTransactions, DataLedger, EvmBlockHash, H256, H256List, IrysAddress,
    NetworkConfigWithDefaults as _, SealedBlock, SyncMode, SystemLedger, U256,
    block_production::Seed, block_production::SolutionContext, irys::IrysSigner,
    partition::PartitionAssignment,
};
use irys_types::{
    HandshakeRequest, HandshakeRequestV2, Interval, PartitionChunkOffset, ProtocolVersion,
    partition_resize::PartitionGeometry,
};
use irys_vdf::compute_step_checkpoints;
use irys_vdf::state::VdfStateReadonly;
use itertools::Itertools as _;
use reth::{
    network::{PeerInfo, Peers as _},
    payload::EthBuiltPayload,
    rpc::types::RpcBlockHash,
    rpc::{api::EthApiServer as _, types::BlockNumberOrTag},
};
use reth_db::{Database as _, cursor::*};
use std::collections::{HashMap, HashSet};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::OnceLock;
use std::{
    future::Future,
    time::{Duration, Instant},
};
use tokio::sync::oneshot;
use tokio::{sync::oneshot::error::RecvError, time::sleep};
use tracing::{debug, error, error_span, info, instrument, warn};

/// Accelerated-mode time multiplier (virtual ms per real ms). Sized near the
/// ~25ms VDF step cadence so virtual block spacing stays close to the ~1s target
/// block time (limiting difficulty-retargeting noise), while still crossing
/// second/minute-scale hardfork activation offsets in a fraction of a real second.
const ACCEL_FACTOR: u64 = 25;

/// Probability in `[0.0, 1.0]` that an unpinned test runs in Accelerated mode
/// under the random default (e.g. `0.5` = 50% accelerated, 50% real). `0.0`
/// disables acceleration by default; `1.0` always accelerates.
const ACCEL_PROBABILITY: f64 = 0.9;

/// The time mode is decided once per process and shared by every node in the
/// test. This relies on nextest's process-per-test isolation (one test = one
/// process = one mode). Under plain `cargo test` all tests in a binary share a
/// process, so the first test to start a node fixes the mode for the whole
/// binary — run these tests under nextest (`cargo nextest run`), the sanctioned
/// runner, not `cargo test`.
static PROCESS_TIME_MODE: OnceLock<(TimeMode, String)> = OnceLock::new();

/// Which wall clock a test node runs on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TimeMode {
    /// Real OS clock (current behavior; ~1 block/sec).
    Real,
    /// Accelerated virtual clock: free-running, anchored at now(), advancing at
    /// a fixed factor x real time.
    Accelerated,
}

/// Resolve the effective time mode by precedence:
/// per-test `override_mode` > `IRYS_TEST_TIME` env > harness default.
/// Returns the mode and a human-readable reason for logging.
pub fn resolve_time_mode(override_mode: Option<TimeMode>) -> (TimeMode, String) {
    if let Some(m) = override_mode {
        return (m, "per-test pin (.with_time_mode)".to_string());
    }
    if let Ok(v) = std::env::var("IRYS_TEST_TIME") {
        match v.trim().to_ascii_lowercase().as_str() {
            "real" => return (TimeMode::Real, "IRYS_TEST_TIME=real".to_string()),
            "accelerated" | "accel" => {
                return (
                    TimeMode::Accelerated,
                    "IRYS_TEST_TIME=accelerated".to_string(),
                );
            }
            other => {
                warn!("ignoring unknown IRYS_TEST_TIME value {other:?}; using default");
            }
        }
    }
    // Harness default: random draw against ACCEL_PROBABILITY, logged (pin via
    // IRYS_TEST_TIME to reproduce a specific mode).
    let roll: f64 = rand::random();
    let mode = if roll < ACCEL_PROBABILITY {
        TimeMode::Accelerated
    } else {
        TimeMode::Real
    };
    (
        mode,
        format!(
            "random default (accel_p={ACCEL_PROBABILITY}) [roll={roll:.4}] \
             (pin with IRYS_TEST_TIME=real|accelerated)"
        ),
    )
}

/// Insert a synthetic canonical block header at `height` carrying the given
/// per-ledger `tx_ids`, and repoint `MigratedBlockHashes[height]` at it. Returns
/// the block hash.
///
/// The `canonical_submit_height` / `canonical_promoted_height` /
/// `canonical_commitment_included_height` helpers content-verify the metadata
/// hint against the canonical block at the hint height — a bare metadata +
/// `MigratedBlockHashes` row is no longer trusted (the stranded-row defense).
/// Genesis carries no data txs, so tests that drive the validator's canonical-DB
/// fallback must supply a canonical block that actually carries the tx. The
/// by-hash inclusion walk is unaffected (it follows parent pointers, not
/// `MigratedBlockHashes`), so repointing the row here only feeds the fallback's
/// content check.
pub fn plant_canonical_block(
    db: &DatabaseProvider,
    height: u64,
    ledgers: Vec<(DataLedger, Vec<H256>, u64)>,
) -> eyre::Result<H256> {
    use irys_database::{insert_block_header, tables::MigratedBlockHashes};
    use irys_types::DataTransactionLedger;
    use reth_db::transaction::DbTxMut as _;

    let mut header = IrysBlockHeader::new_mock_header();
    header.height = height;
    header.block_hash = H256::random();
    header.data_ledgers = ledgers
        .into_iter()
        .map(|(id, tx_ids, total_chunks)| DataTransactionLedger {
            ledger_id: id as u32,
            tx_root: H256::zero(),
            tx_ids: H256List(tx_ids),
            total_chunks,
            expires: None,
            proofs: None,
            required_proof_count: None,
        })
        .collect();
    let block_hash = header.block_hash;
    db.update_eyre(|tx| {
        insert_block_header(tx, &header)?;
        tx.put::<MigratedBlockHashes>(height, block_hash)?;
        Ok(())
    })?;
    Ok(block_hash)
}

/// Coverage instrumentation multiplier for in-test timeouts.
///
/// `cargo-llvm-cov` sets `LLVM_PROFILE_FILE` when running under coverage.
/// Coverage adds ~3x overhead; this multiplier keeps in-test wait loops
/// from timing out under instrumented builds.
const COVERAGE_TIMEOUT_MULTIPLIER: u8 = 3;

/// Adjust a timeout (in seconds) for coverage instrumentation overhead.
///
/// Returns `base_seconds * 3` when `LLVM_PROFILE_FILE` is set (i.e. running
/// under `cargo llvm-cov`), otherwise returns `base_seconds` unchanged.
pub fn coverage_adjusted_timeout<T>(base_seconds: T) -> T
where
    T: Copy + std::ops::Mul<Output = T> + From<u8>,
{
    if std::env::var_os("LLVM_PROFILE_FILE").is_some() {
        base_seconds * T::from(COVERAGE_TIMEOUT_MULTIPLIER)
    } else {
        base_seconds
    }
}

/// Mines the capacity (entropy) chunks of `partition_hash`. Validators only
/// accept the solution if the partition is assigned to `miner_addr`.
///
/// `entropy_packing_iterations` is the assignment's packing count. After
/// Fission that count is not the legacy consensus field. The validator
/// recomputes with the assignment, so this helper must use the same count.
pub async fn capacity_chunk_solution(
    miner_addr: IrysAddress,
    partition_hash: H256,
    vdf_steps_guard: VdfStateReadonly,
    config: &Config,
    geometry: PartitionGeometry,
    difficulty: U256,
    reset_seed: H256,
    entropy_packing_iterations: u32,
) -> SolutionContext {
    // Wait until we have at least 2 new VDF steps so we can compute checkpoints for (step-1, step)
    let max_wait_retries = 20;
    let mut i = 1;
    let initial_step_num = vdf_steps_guard.current_step();
    let mut step_num: u64 = 0;
    while i < max_wait_retries && step_num < initial_step_num + 2 {
        sleep(Duration::from_secs(1)).await;
        step_num = vdf_steps_guard.current_step();
        i += 1;
    }

    // Scan across VDF steps and chunk offsets within the recall range until we find a valid solution
    let max_scan_steps: u64 = 100;
    let mut current_step = step_num;

    for _ in 0..max_scan_steps {
        // Get steps for (current_step - 1, current_step)
        let get_steps = {
            vdf_steps_guard
                .read()
                .get_steps(ii(current_step.saturating_sub(1), current_step))
        };
        let steps: H256List = match get_steps {
            Ok(s) => s,
            Err(_) => {
                // If steps are not yet available, wait briefly and try again
                sleep(Duration::from_millis(200)).await;
                continue;
            }
        };

        let (_seed, checkpoints) =
            compute_step_checkpoints(&config.vdf, current_step, steps[0], reset_seed);

        // Determine recall range for this step
        let recall_range_idx = block_validation::get_recall_range(
            current_step,
            geometry,
            &vdf_steps_guard,
            &partition_hash,
        )
        .expect("valid recall range");

        // Try each chunk within the recall range window
        for local_idx in 0..geometry.recall_chunks {
            let offset_u64 = (recall_range_idx as u64) * geometry.recall_chunks + local_idx;
            let partition_chunk_offset: u32 = offset_u64 as u32;

            // Compute the PoA chunk for this offset
            let mut entropy_chunk = Vec::<u8>::with_capacity(config.consensus.chunk_size as usize);
            compute_entropy_chunk(
                miner_addr,
                offset_u64,
                partition_hash.into(),
                entropy_packing_iterations,
                config.consensus.chunk_size as usize,
                &mut entropy_chunk,
                config.consensus.chain_id,
            );

            // Same order choice as the miner: Delta at the clock now.
            let delta = config.consensus.hardforks.delta_for_block(
                irys_types::global_clock()
                    .now_ms()
                    .expect("clock")
                    .to_secs(),
            );
            let solution_hash =
                compute_solution_hash(&entropy_chunk, partition_chunk_offset, &steps[1], delta);

            // Check difficulty: interpret hash as little-endian number
            let solution_val = irys_types::u256_from_le_bytes(&solution_hash.0);
            if solution_val >= difficulty {
                return SolutionContext {
                    partition_hash,
                    chunk_offset: partition_chunk_offset,
                    mining_address: miner_addr,
                    chunk: entropy_chunk,
                    vdf_step: current_step,
                    checkpoints: H256List(checkpoints),
                    seed: Seed(steps[1]),
                    solution_hash,
                    ..Default::default()
                };
            }
        }

        // Advance to next step and wait a bit to allow VDF to progress
        let next_step_target = current_step.saturating_add(1);
        let mut tries = 0_u8;
        while vdf_steps_guard.current_step() < next_step_target && tries < 10 {
            sleep(Duration::from_millis(200)).await;
            tries += 1;
        }
        // Never advance past the latest AVAILABLE VDF step: when the VDF is paused (sync,
        // a pending re-anchor) the step counter stops here, and targeting an un-produced step
        // would make `get_steps` fail.
        current_step = vdf_steps_guard.current_step();
    }

    // Fallback: if no valid solution found, return the best-effort solution for the latest step (may fail prevalidation)
    let current_step = vdf_steps_guard.current_step();
    let steps: H256List = vdf_steps_guard
        .read()
        .get_steps(ii(current_step.saturating_sub(1), current_step))
        .expect("steps available for fallback");
    let recall_range_idx = block_validation::get_recall_range(
        current_step,
        geometry,
        &vdf_steps_guard,
        &partition_hash,
    )
    .expect("valid recall range");
    let offset_u64 = (recall_range_idx as u64) * geometry.recall_chunks;
    let partition_chunk_offset: u32 = offset_u64 as u32;

    let mut entropy_chunk = Vec::<u8>::with_capacity(config.consensus.chunk_size as usize);
    compute_entropy_chunk(
        miner_addr,
        offset_u64,
        partition_hash.into(),
        entropy_packing_iterations,
        config.consensus.chunk_size as usize,
        &mut entropy_chunk,
        config.consensus.chain_id,
    );

    let delta = config.consensus.hardforks.delta_for_block(
        irys_types::global_clock()
            .now_ms()
            .expect("clock")
            .to_secs(),
    );
    let solution_hash =
        compute_solution_hash(&entropy_chunk, partition_chunk_offset, &steps[1], delta);

    SolutionContext {
        partition_hash,
        chunk_offset: partition_chunk_offset,
        mining_address: miner_addr,
        chunk: entropy_chunk,
        vdf_step: current_step,
        checkpoints: H256List(
            compute_step_checkpoints(&config.vdf, current_step, steps[0], reset_seed).1,
        ),
        seed: Seed(steps[1]),
        solution_hash,
        ..Default::default()
    }
}

// Reasons tx could fail to be added to mempool
#[derive(Debug, thiserror::Error)]
pub enum AddTxError {
    #[error("Failed to create transaction")]
    CreateTx(eyre::Report),
    #[error("Failed to add transaction to mempool")]
    TxIngress(TxIngressError),
    #[error("Failed to send transaction to mailbox")]
    Mailbox(RecvError),
}

// TODO: add an "name" field for debug logging
pub struct IrysNodeTest<T = ()> {
    pub node_ctx: T,
    pub cfg: NodeConfig,
    pub temp_dir: TempDir,
    pub name: Option<String>,
    // Preserve caller intent for port allocation across restarts.
    restart_http_ports: bool,
    restart_gossip_ports: bool,
    restart_reth_ports: bool,
    /// Dedicated multi-thread runtime for test isolation.
    /// Wrapped in RuntimeGuard to safely drop from async contexts.
    runtime: RuntimeGuard,
    /// Per-test time-mode override; `None` means use `resolve_time_mode`'s default.
    time_mode_override: Option<TimeMode>,
    /// Sockets the next `start` uses instead of binding new ones.
    /// A test holds a pinned port with these until the node owns the socket.
    held_listeners: Option<(TcpListener, TcpListener)>,
}

/// Wrapper that safely drops a tokio Runtime from any context (including async).
/// When dropped, moves the runtime to a background OS thread so `Runtime::drop()`
/// can block without panicking.
struct RuntimeGuard(Option<tokio::runtime::Runtime>);

impl RuntimeGuard {
    fn none() -> Self {
        Self(None)
    }

    fn into_inner(mut self) -> Option<tokio::runtime::Runtime> {
        self.0.take()
    }
}

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            std::thread::spawn(move || drop(rt));
        }
    }
}

impl IrysNodeTest<()> {
    pub fn default_async() -> Self {
        let config = NodeConfig::testing();
        Self::new_genesis(config)
    }

    /// Start a new test node in peer-sync mode with full block validation
    pub fn new(mut config: NodeConfig) -> Self {
        // Do not override node_mode; allow caller to set consensus.expected_genesis_hash
        config.sync_mode = SyncMode::Full;
        Self::new_inner(config)
    }

    /// Start a new test node in genesis mode
    pub fn new_genesis(mut config: NodeConfig) -> Self {
        config.node_mode = NodeMode::Genesis;
        Self::new_inner(config)
    }

    fn new_inner(mut config: NodeConfig) -> Self {
        let temp_dir = TempDirBuilder::new().build();
        config.base_directory = temp_dir.path().to_path_buf();
        let restart_http_ports = config.http.bind_port == 0;
        let restart_gossip_ports = config.gossip.bind_port == 0;
        let restart_reth_ports =
            config.reth.network.use_random_ports || config.reth.network.bind_port == 0;
        Self {
            cfg: config,
            temp_dir,
            node_ctx: (),
            name: None,
            restart_http_ports,
            restart_gossip_ports,
            restart_reth_ports,
            runtime: RuntimeGuard::none(),
            time_mode_override: None,
            held_listeners: None,
        }
    }

    #[diag_slow(state = "start".to_string())]
    pub async fn start(self) -> IrysNodeTest<IrysNodeCtx> {
        match self.try_start().await {
            Ok(node) => node,
            Err((err, _stopped)) => panic!("node cannot be initialized: {err:?}"),
        }
    }

    /// [`Self::start`], returning the error and the stopped node when the
    /// node cannot be initialized (for example a drive it refuses to start
    /// with) instead of panicking. The node's runtime is dropped on a
    /// blocking thread on that error (dropping it inside an async context
    /// panics), and that drop is awaited.
    pub async fn try_start(mut self) -> Result<IrysNodeTest<IrysNodeCtx>, (eyre::Report, Self)> {
        let held_listeners = self.held_listeners.take();
        let span = self.get_span();
        let _enter = span.enter();
        // Resolve and install the process time source before the node boots.
        {
            // Decide once per process so all nodes in a multi-node test agree
            // (see PROCESS_TIME_MODE). The first node's pin (if any) wins.
            let (mode, reason) = PROCESS_TIME_MODE
                .get_or_init(|| resolve_time_mode(self.time_mode_override))
                .clone();
            match mode {
                TimeMode::Real => {
                    info!("⏱ test time mode: REAL [{reason}]");
                }
                TimeMode::Accelerated => {
                    // The virtual clock is a test-only device. Refuse to install it
                    // on a named consensus variant (Testnet/Testing/Mainnet/Path),
                    // which model real/network parameters — only an explicit Custom
                    // config may run accelerated. Pin such tests with
                    // `.with_time_mode(TimeMode::Real)`.
                    assert!(
                        matches!(self.cfg.consensus, irys_types::ConsensusOptions::Custom(_)),
                        "accelerated test time requires a Custom consensus config; \
                         refusing to install the virtual clock on a named consensus \
                         variant (Testnet/Testing/Mainnet/Path)"
                    );
                    let anchor_wall_ms = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .expect("system clock before UNIX epoch")
                        .as_millis() as u64;
                    let installed =
                        irys_types::install_clock(irys_types::Clock::Test(std::sync::Arc::new(
                            irys_types::TestClock::new(anchor_wall_ms, ACCEL_FACTOR),
                        )));
                    info!(
                        "⏱ test time mode: ACCELERATED factor={ACCEL_FACTOR} anchor={anchor_wall_ms} \
                         installed={installed} [{reason}] \
                         (reproduce with IRYS_TEST_TIME=accelerated or .with_time_mode(Accelerated))"
                    );
                }
            }
        }
        let cfg_for_start = self.cfg.clone();
        let (cfg, http_listener, gossip_listener) = if let Some((http_listener, gossip_listener)) =
            held_listeners
        {
            // The caller already bound these ports and kept them until here.
            // Binding again would release the port first, and another process
            // could take it. A pinned port also skips the address-in-use
            // retry, which binds a different port.
            let http_port = http_listener
                .local_addr()
                .expect("held http listener has a local address")
                .port();
            let gossip_port = gossip_listener
                .local_addr()
                .expect("held gossip listener has a local address")
                .port();
            assert_eq!(
                cfg_for_start.http.bind_port, http_port,
                "held http listener port does not match config"
            );
            assert_eq!(
                cfg_for_start.gossip.bind_port, gossip_port,
                "held gossip listener port does not match config"
            );
            // Same defaulting as `bind_listeners`: an unset public port
            // advertises the bound port.
            let mut cfg_for_start = cfg_for_start;
            if cfg_for_start.http.public_port == 0 {
                cfg_for_start.http.public_port = http_port;
            }
            if cfg_for_start.gossip.public_port == 0 {
                cfg_for_start.gossip.public_port = gossip_port;
            }
            (cfg_for_start, http_listener, gossip_listener)
        } else {
            match IrysNode::bind_listeners(cfg_for_start.clone()) {
                Ok(bound) => bound,
                Err(err) => {
                    let addr_in_use = err.to_string().contains("Address already in use");
                    if !(addr_in_use && (self.restart_http_ports || self.restart_gossip_ports)) {
                        panic!("Failed to bind TCP listeners: {err:?}");
                    }

                    warn!(
                        error = ?err,
                        "Bind failed with address-in-use; retrying with fresh local ports"
                    );
                    let mut retry_cfg = cfg_for_start;
                    if self.restart_http_ports {
                        retry_cfg.http.bind_port = 0;
                        retry_cfg.http.public_port = 0;
                    }
                    if self.restart_gossip_ports {
                        retry_cfg.gossip.bind_port = 0;
                        retry_cfg.gossip.public_port = 0;
                    }
                    if self.restart_reth_ports {
                        retry_cfg.reth.network.bind_port = 0;
                        retry_cfg.reth.network.public_port = 0;
                        retry_cfg.reth.network.use_random_ports = true;
                    }
                    IrysNode::bind_listeners(retry_cfg).expect("Failed to bind TCP listeners")
                }
            }
        };

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("Failed to build dedicated tokio runtime");

        let node = IrysNode::new_with_listeners(cfg, http_listener, gossip_listener)
            .expect("Failed to create IrysNode")
            .with_runtime_handle(runtime.handle().clone());

        let node_ctx = match node.start().await {
            Ok(node_ctx) => node_ctx,
            Err(err) => {
                // Drop the node's runtime off the async thread and wait for
                // it, so the failed start releases its databases before the
                // caller starts again.
                tokio::task::spawn_blocking(move || drop(runtime))
                    .await
                    .expect("runtime shutdown should not panic");
                return Err((err, self));
            }
        };
        Ok(IrysNodeTest {
            cfg: node_ctx.config.node_config.clone(),
            node_ctx,
            temp_dir: self.temp_dir,
            name: self.name,
            restart_http_ports: self.restart_http_ports,
            restart_gossip_ports: self.restart_gossip_ports,
            restart_reth_ports: self.restart_reth_ports,
            runtime: RuntimeGuard(Some(runtime)),
            time_mode_override: self.time_mode_override,
            held_listeners: None,
        })
    }

    fn get_span(&self) -> tracing::Span {
        match &self.name {
            Some(name) => error_span!("NODE", node.name = %name),
            None => error_span!("NODE", node.name = "genesis"),
        }
    }

    pub fn with_name(mut self, name: &str) -> Self {
        self.name = Some(name.to_string());
        self
    }

    /// Bind the next `start` to these sockets instead of calling `bind_listeners`.
    ///
    /// The sockets stay owned by the caller until `start` moves them into the
    /// node, so the port is not free in between.
    pub fn with_listeners(mut self, http: TcpListener, gossip: TcpListener) -> Self {
        self.held_listeners = Some((http, gossip));
        self
    }

    /// Pin this node's wall-clock mode, opting out of the random default.
    /// Use `Accelerated` for tests that jump time far forward via `advance_time`.
    /// The pin applies process-wide, decided by whichever node starts first
    /// (see `PROCESS_TIME_MODE`); this assumes nextest's process-per-test isolation.
    pub fn with_time_mode(mut self, mode: TimeMode) -> Self {
        self.time_mode_override = Some(mode);
        self
    }

    pub async fn start_with_name(self, log_name: &str) -> IrysNodeTest<IrysNodeCtx> {
        self.with_name(log_name).start().await
    }

    #[diag_slow(state = "start_and_wait_for_packing".to_string())]
    pub async fn start_and_wait_for_packing(
        self,
        log_name: &str,
        seconds_to_wait: usize,
    ) -> IrysNodeTest<IrysNodeCtx> {
        let span = error_span!("NODE", node.name = %log_name);
        let _enter = span.enter();
        let node = self.start().await;
        node.wait_for_packing(seconds_to_wait).await;
        node
    }
}

impl IrysNodeTest<IrysNodeCtx> {
    /// The drive paths in this node's `.irys_submodules.toml`: the list
    /// startup opens drives from.
    pub fn submodule_paths(&self) -> Vec<std::path::PathBuf> {
        use irys_config::submodules::{SUBMODULES_CONFIG_FILE_NAME, StorageSubmodulesConfig};
        StorageSubmodulesConfig::from_toml(
            self.cfg.base_directory.join(SUBMODULES_CONFIG_FILE_NAME),
            NodeMode::Miner,
        )
        .and_then(|config| config.resolved(&self.cfg.base_directory))
        .expect("submodule config is readable")
        .submodule_paths
    }

    /// Jump virtual time forward. In Accelerated mode this advances the virtual
    /// clock instantly. In Real mode it is a no-op: real wall-clock time advances
    /// on its own as the producer sleeps between blocks. For pure time-passage
    /// (no intervening blocks) in Real mode, sleep instead; for hour/day-scale
    /// jumps, pin Accelerated with `.with_time_mode(TimeMode::Accelerated)`.
    pub fn advance_time(&self, by: std::time::Duration) {
        if let irys_types::Clock::Test(t) = irys_types::global_clock() {
            t.advance_millis(by.as_millis() as u64);
        }
    }

    fn ensure_vdf_running_for_sync(&self, context: &str) {
        if !self.node_ctx.vdf_controller.is_enabled() {
            self.node_ctx.start_vdf();
            info!("Auto-started VDF for sync context={}", context);
        }
    }

    async fn diag_wait_state(&self) -> String {
        let (
            canonical_tip_height,
            canonical_tip_hash,
            canonical_chain_len,
            not_onchain_count,
            max_diff_height,
            max_diff_hash,
        ) = {
            let tree = self.node_ctx.block_tree_guard.read();
            let (canonical_chain, not_onchain_count) = tree.get_canonical_chain();
            let canonical_tip = canonical_chain
                .last()
                .map(|entry| (entry.height(), entry.block_hash()));
            let (max_diff_height, max_diff_hash) = tree.get_max_cumulative_difficulty_block();

            (
                canonical_tip.map(|(height, _)| height),
                canonical_tip.map(|(_, block_hash)| block_hash),
                canonical_chain.len(),
                not_onchain_count,
                max_diff_height,
                max_diff_hash,
            )
        };

        let (
            block_index_height,
            block_index_hash,
            block_index_submit_total_chunks,
            block_index_publish_total_chunks,
        ) = {
            let block_index = self.node_ctx.block_index_guard.read();
            let latest = block_index.get_latest_item();

            let (submit_total_chunks, publish_total_chunks) = latest
                .as_ref()
                .map(|item| {
                    let submit_total = item
                        .ledgers
                        .iter()
                        .find(|ledger| ledger.ledger == DataLedger::Submit)
                        .map(|ledger| ledger.total_chunks)
                        .unwrap_or(0);
                    let publish_total = item
                        .ledgers
                        .iter()
                        .find(|ledger| ledger.ledger == DataLedger::Publish)
                        .map(|ledger| ledger.total_chunks)
                        .unwrap_or(0);
                    (submit_total, publish_total)
                })
                .unwrap_or((0, 0));

            (
                latest.as_ref().map(|_| block_index.latest_height()),
                latest.as_ref().map(|item| item.block_hash),
                submit_total_chunks,
                publish_total_chunks,
            )
        };

        let known_peers = self.node_ctx.peer_list.all_peers().iter().count();
        let gossip_broadcast = self.node_ctx.sync_state.is_gossip_broadcast_enabled();
        let gossip_reception = self.node_ctx.sync_state.is_gossip_reception_enabled();

        let reth_peer_count = match self
            .node_ctx
            .reth_node_adapter
            .network
            .get_all_peers()
            .await
        {
            Ok(peers) => peers.len().to_string(),
            Err(err) => format!("error({err:#})"),
        };

        let reth_tip = match self
            .node_ctx
            .reth_node_adapter
            .reth_node
            .eth_api()
            .block_by_number(BlockNumberOrTag::Latest, false)
            .await
        {
            Ok(Some(block)) => format!("{}@{}", block.header.number, block.header.hash),
            Ok(None) => "none".to_string(),
            Err(err) => format!("error({err:#})"),
        };

        let canonical_tip = canonical_tip_height
            .zip(canonical_tip_hash)
            .map(|(height, block_hash)| format!("{}@{}", height, block_hash))
            .unwrap_or_else(|| "none".to_string());

        let block_index_tip = block_index_height
            .zip(block_index_hash)
            .map(|(height, block_hash)| format!("{}@{}", height, block_hash))
            .unwrap_or_else(|| "none".to_string());

        format!(
            "node={:?} canonical_tip={} canonical_len={} not_onchain={} max_diff={}@{} index_tip={} index_submit_chunks={} index_publish_chunks={} peer_list={} reth_peers={} reth_tip={} gossip_tx={} gossip_rx={}",
            self.name,
            canonical_tip,
            canonical_chain_len,
            not_onchain_count,
            max_diff_height,
            max_diff_hash,
            block_index_tip,
            block_index_submit_total_chunks,
            block_index_publish_total_chunks,
            known_peers,
            reth_peer_count,
            reth_tip,
            gossip_broadcast,
            gossip_reception,
        )
    }

    pub async fn sync_state_snapshot(&self) -> String {
        self.diag_wait_state().await
    }

    /// Mine 2x price adjustment interval blocks to move public pricing off genesis EMA.
    pub async fn mine_two_ema_intervals(&self, price_adjustment_interval: u64) -> eyre::Result<()> {
        self.mine_blocks((price_adjustment_interval * 2) as usize)
            .await
    }

    /// Mine until the tip is in the last quarter of the pricing interval
    /// and return the current tip header when the condition is met.
    pub async fn ema_mine_until_tip_in_last_quarter(
        &self,
        price_adjustment_interval: u64,
    ) -> eyre::Result<IrysBlockHeader> {
        loop {
            let current_tip_height = self.get_canonical_chain_height().await;
            if tip_in_last_quarter_of_ema_interval(current_tip_height, price_adjustment_interval) {
                return self.get_block_by_height(current_tip_height).await;
            }
            self.mine_block().await?;
        }
    }

    /// Mine until the tip is NOT in the last quarter of the pricing interval
    /// and return the current tip header when the condition is met.
    pub async fn ema_mine_until_tip_not_in_last_quarter(
        &self,
        price_adjustment_interval: u64,
    ) -> eyre::Result<IrysBlockHeader> {
        loop {
            let current_tip_height = self.get_canonical_chain_height().await;
            if !tip_in_last_quarter_of_ema_interval(current_tip_height, price_adjustment_interval) {
                return self.get_block_by_height(current_tip_height).await;
            }
            self.mine_block().await?;
        }
    }
    /// Waits for the provided future to resolve, and if it doesn't after `timeout_duration`,
    /// mines a single block on this node and waits again.
    /// Designed for use with calls that expect to be able to send and confirm a tx in a single future.
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn future_or_mine_on_timeout<F, T>(
        &self,
        future: F,
        timeout_duration: Duration,
    ) -> eyre::Result<T>
    where
        F: Future<Output = T>,
    {
        tokio::pin!(future);
        loop {
            let race = select(future.as_mut(), Box::pin(sleep(timeout_duration))).await;
            match race {
                // provided future finished
                futures::future::Either::Left((res, _)) => return Ok(res),
                // we need another block
                futures::future::Either::Right(_) => {
                    info!("deployment timed out, creating new block..")
                }
            };
            // Mine a single block (with payload) on this node and continue waiting
            let _ = self.mine_block_with_payload().await?;
        }
    }

    pub fn testing_peer(&self) -> NodeConfig {
        let node_config = &self.node_ctx.config.node_config;
        // Initialize the peer with a random signer, copying the genesis config
        let peer_signer = IrysSigner::random_signer(&node_config.consensus_config());
        self.testing_peer_with_signer(&peer_signer)
    }

    pub fn testing_peer_with_signer(&self, peer_signer: &IrysSigner) -> NodeConfig {
        use irys_types::{PeerAddress, RethPeerInfo};

        let node_config = &self.node_ctx.config.node_config;

        if !matches!(node_config.node_mode, NodeMode::Genesis) {
            panic!("Can only create a peer from a genesis config");
        }

        let mut peer_config = node_config.clone();
        peer_config.mining_key = peer_signer.signer.clone();
        peer_config.reward_address = peer_signer.address();

        // Set peer mode and expected genesis hash via consensus config
        peer_config.node_mode = NodeMode::Miner;
        peer_config.consensus.get_mut().expected_genesis_hash = Some(self.node_ctx.genesis_hash);

        // Make sure this peer does port randomization instead of copying the genesis ports
        peer_config.http.bind_port = 0;
        peer_config.http.public_port = 0;
        peer_config.gossip.bind_port = 0;
        peer_config.gossip.public_port = 0;

        // Make sure to mark this config as a peer (already set above with consensus hash)
        peer_config.sync_mode = SyncMode::Full;

        // Add the genesis node details as a trusted peer
        peer_config.trusted_peers = vec![
            (PeerAddress {
                api: format!(
                    "{}:{}",
                    node_config.http.public_ip(&node_config.network_defaults),
                    node_config.http.public_port
                )
                .parse()
                .expect("valid SocketAddr expected"),
                gossip: format!(
                    "{}:{}",
                    node_config.gossip.public_ip(&node_config.network_defaults),
                    node_config.gossip.public_port
                )
                .parse()
                .expect("valid SocketAddr expected"),
                execution: RethPeerInfo::default(),
            }),
        ];
        peer_config
    }

    /// Create a new peer config with partition assignments
    /// This will start the peer node and wait for the peer to sync the commitment block
    /// It will mine all the blocks necessary to reach the next epoch round.
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn testing_peer_with_assignments(
        &self,
        peer_signer: &IrysSigner,
    ) -> eyre::Result<Self> {
        // Create a new peer config using the provided signer
        let peer_config = self.testing_peer_with_signer(peer_signer);

        self.testing_peer_with_assignments_and_name(peer_config, "PEER")
            .await
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn testing_peer_with_assignments_and_name(
        &self,
        config: NodeConfig,
        name: &'static str,
    ) -> eyre::Result<Self> {
        let seconds_to_wait = 20;
        let peer_address = config.miner_address();

        // Start the peer node
        let peer_node = IrysNodeTest::new(config).start_with_name(name).await;

        // Post stake + pledge commitments to establish validator status
        let stake_tx = peer_node.post_stake_commitment(None).await?;
        let pledge_tx = peer_node.post_pledge_commitment(None).await?;

        // Wait for commitment transactions to show up in this node's mempool
        self.wait_for_mempool(stake_tx.id(), seconds_to_wait)
            .await
            .expect("stake tx to be in mempool");
        self.wait_for_mempool(pledge_tx.id(), seconds_to_wait)
            .await
            .expect("pledge tx to be in mempool");

        // Get height before mining the commitment block
        let height_before_commitment = self.get_canonical_chain_height().await;

        // Mine a block to get the commitments included
        self.mine_block()
            .await
            .expect("to mine block with commitments");

        // Wait for peer to sync the commitment block
        peer_node
            .wait_for_block_at_height(height_before_commitment + 1, seconds_to_wait)
            .await
            .expect("peer to sync commitment block");

        // Get epoch configuration to calculate when next epoch round occurs
        let num_blocks_in_epoch = self.node_ctx.config.consensus.epoch.num_blocks_in_epoch;
        let current_height_after_commitment = self.get_canonical_chain_height().await;

        // Calculate how many blocks we need to mine to reach the next epoch
        let blocks_until_next_epoch =
            num_blocks_in_epoch - (current_height_after_commitment % num_blocks_in_epoch);

        // Mine blocks until we reach the next epoch round
        for _ in 0..blocks_until_next_epoch {
            let height_before_mining = self.get_canonical_chain_height().await;

            self.mine_block()
                .await
                .expect("to mine block towards next epoch");

            // Wait for peer to sync after each block to prevent race conditions
            peer_node
                .wait_for_block_at_height(height_before_mining + 1, seconds_to_wait)
                .await
                .expect("peer to sync to current height");
        }

        let final_height = self.get_canonical_chain_height().await;

        // Wait for the peer to receive & process the epoch block
        peer_node
            .wait_for_block_at_height(final_height, seconds_to_wait)
            .await
            .expect("peer to sync to epoch height");
        self.wait_for_block_at_height(final_height, seconds_to_wait)
            .await
            .unwrap();

        // Wait for packing to complete on the peer (this indicates partition assignments are active)
        peer_node.wait_for_packing(seconds_to_wait).await;

        // Verify that partition assignments were created
        let peer_assignments = peer_node.get_partition_assignments(peer_address);

        // Ensure at least one partition has been assigned
        assert!(
            !peer_assignments.is_empty(),
            "Peer should have at least one partition assignment"
        );

        Ok(peer_node)
    }

    /// Posts a stake and a pledge from each already-running `peer` and waits for
    /// them to reach this (genesis) node's mempool. Returns the commitment ids.
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn post_stake_and_pledge_commitments(
        &self,
        peers: &[&Self],
        seconds_to_wait: usize,
    ) -> eyre::Result<Vec<H256>> {
        let mut commitment_ids = Vec::with_capacity(peers.len() * 2);
        for peer in peers {
            let stake_tx = peer.post_stake_commitment(None).await?;
            let pledge_tx = peer.post_pledge_commitment(None).await?;
            self.wait_for_mempool(stake_tx.id(), seconds_to_wait)
                .await?;
            self.wait_for_mempool(pledge_tx.id(), seconds_to_wait)
                .await?;
            commitment_ids.push(stake_tx.id());
            commitment_ids.push(pledge_tx.id());
        }
        Ok(commitment_ids)
    }

    /// Stakes and pledges one partition for each already-running `peer`, then
    /// mines on this (genesis) node until every commitment is included and on to
    /// the epoch that assigns those partitions.
    /// An epoch block applies the parent commitment snapshot only, so a pledge
    /// included in an epoch block is assigned at the following epoch. Mining
    /// always continues to the epoch boundary strictly after the last inclusion
    /// height. Peers can produce blocks validators accept once they own a
    /// partition. Returns the assigning epoch height. Every node has reached
    /// that height on return.
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn stake_and_pledge_peers(
        &self,
        peers: &[&Self],
        seconds_to_wait: usize,
    ) -> eyre::Result<u64> {
        let mut pending: HashSet<H256> = self
            .post_stake_and_pledge_commitments(peers, seconds_to_wait)
            .await?
            .into_iter()
            .collect();

        // Block space or ordering may defer a commitment past the next block.
        let max_blocks_to_include = 8;
        let mut inclusion = self.mine_block().await?;
        let mut mined = 1;
        loop {
            for id in inclusion.commitment_tx_ids() {
                pending.remove(id);
            }
            if pending.is_empty() {
                break;
            }
            eyre::ensure!(
                mined < max_blocks_to_include,
                "commitments {pending:?} were not included"
            );
            inclusion = self.mine_block().await?;
            mined += 1;
        }
        let num_blocks_in_epoch = self.node_ctx.config.consensus.epoch.num_blocks_in_epoch;
        let blocks_until_assigning_epoch =
            num_blocks_in_epoch - (inclusion.height % num_blocks_in_epoch);
        for _ in 0..blocks_until_assigning_epoch {
            self.mine_block().await?;
        }
        let epoch_height = self.get_canonical_chain_height().await;
        eyre::ensure!(
            epoch_height > inclusion.height && epoch_height % num_blocks_in_epoch == 0,
            "assigning epoch {epoch_height} must follow inclusion height {}",
            inclusion.height
        );

        for peer in peers {
            peer.wait_until_height(epoch_height, seconds_to_wait)
                .await?;
            let address = peer.node_ctx.config.node_config.miner_address();
            eyre::ensure!(
                !self.get_partition_assignments(address).is_empty(),
                "peer {address} has no partition on the genesis view at epoch {epoch_height}"
            );
            eyre::ensure!(
                !peer.get_partition_assignments(address).is_empty(),
                "peer {address} has no partition on its own view at epoch {epoch_height}"
            );
        }
        Ok(epoch_height)
    }

    /// get block height in block index
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_until_block_index_height(
        &self,
        target_height: u64,
        max_seconds: usize,
    ) -> eyre::Result<()> {
        self.ensure_vdf_running_for_sync("wait_until_block_index_height");
        let mut retries = 0;
        let max_retries = coverage_adjusted_timeout(max_seconds);
        while self.node_ctx.block_index_guard.read().latest_height() < target_height
            && retries < max_retries
        {
            sleep(Duration::from_secs(1)).await;
            retries += 1;
        }
        if retries == max_retries {
            Err(eyre::eyre!(
                "Failed to reach target index height of {} after {} retries",
                target_height,
                retries
            ))
        } else {
            info!(
                "got block at height: {} after {} seconds and {} retries",
                target_height, max_seconds, &retries
            );
            Ok(())
        }
    }

    /// Polls block-index block-bounds lookup until the requested chunk offset
    /// is resolvable for the given ledger, or times out.
    #[diag_slow(state = format!(
        "ledger={:?} chunk_offset={} {}",
        ledger,
        u64::from(chunk_offset),
        self.diag_wait_state().await
    ))]
    pub async fn wait_until_block_bounds_available(
        &self,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
        max_seconds: usize,
    ) -> eyre::Result<()> {
        self.ensure_vdf_running_for_sync("wait_until_block_bounds_available");
        let max_seconds = coverage_adjusted_timeout(max_seconds);
        let chunk_offset_u64: u64 = chunk_offset.into();
        let mut last_error = "none".to_string();

        for attempt in 1..=max_seconds {
            let lookup = self
                .node_ctx
                .block_index_guard
                .read()
                .get_block_bounds(ledger, LedgerChunkOffset::from(chunk_offset_u64));

            match lookup {
                Ok(bounds) => {
                    info!(
                        "block bounds available for {:?} offset {} after {} attempt(s): [{}, {}) at height {}",
                        ledger,
                        chunk_offset_u64,
                        attempt,
                        bounds.start_chunk_offset,
                        bounds.end_chunk_offset,
                        bounds.height
                    );
                    return Ok(());
                }
                Err(err) => {
                    last_error = format!("{err:#}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }

        let state = self.diag_wait_state().await;
        Err(eyre::eyre!(
            "Failed waiting for block bounds for ledger {:?} offset {} after {} seconds; last_error={}; state: {}",
            ledger,
            chunk_offset_u64,
            max_seconds,
            last_error,
            state
        ))
    }

    /// Polls `get_block_by_height_from_index` (which checks BOTH the index
    /// entry AND the DB header) until it succeeds or the timeout expires.
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_block_in_index(
        &self,
        height: u64,
        include_chunk: bool,
        max_seconds: usize,
    ) -> eyre::Result<IrysBlockHeader> {
        self.ensure_vdf_running_for_sync("wait_for_block_in_index");
        let max_seconds = coverage_adjusted_timeout(max_seconds);
        for _attempt in 1..=max_seconds {
            if let Ok(block) = self.get_block_by_height_from_index(height, include_chunk) {
                return Ok(block);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(eyre::eyre!(
            "block at height {} not found in index after {}s",
            height,
            max_seconds
        ))
    }

    /// Like [`wait_for_block_in_index`] but only waits for the block to
    /// appear — does not fetch the chunk or return the header.
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_block_in_index_height(
        &self,
        height: u64,
        max_seconds: usize,
    ) -> eyre::Result<()> {
        self.wait_for_block_in_index(height, false, max_seconds)
            .await?;
        Ok(())
    }

    /// Returns a future that resolves once no [`BlockStateUpdated`] events
    /// arrive for `idle` duration, bounded by `deadline`.
    ///
    /// **Call this before the action that produces events** so the
    /// subscription captures everything. Perform the action, then `.await`
    /// the returned future.
    ///
    /// ```ignore
    /// let idle = node.wait_until_block_events_idle(
    ///     Duration::from_millis(500),
    ///     Duration::from_secs(10),
    /// );
    /// genesis.gossip_block_to_peers(&block)?;
    /// idle.await;
    /// ```
    pub fn wait_until_block_events_idle(
        &self,
        idle: Duration,
        deadline: Duration,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>> {
        let mut rx = self
            .node_ctx
            .service_senders
            .subscribe_block_state_updates();
        Box::pin(async move {
            let deadline = tokio::time::Instant::now() + deadline;
            irys_actors::services::wait_until_broadcast_idle(&mut rx, idle, deadline).await;
        })
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_packing(&self, seconds_to_wait: usize) {
        self.ensure_vdf_running_for_sync("wait_for_packing");
        let seconds_to_wait = coverage_adjusted_timeout(seconds_to_wait);
        self.node_ctx
            .packing_waiter
            .wait_for_idle(Some(Duration::from_secs(seconds_to_wait as u64)))
            .await
            .expect("for packing to complete in the wait period");
    }

    pub fn start_mining(&self) {
        if self.node_ctx.start_mining().is_err() {
            panic!("Expected to start mining")
        }
    }

    pub fn stop_mining(&self) {
        if self.node_ctx.stop_mining().is_err() {
            panic!("Expected to stop mining")
        }
    }

    #[must_use]
    pub async fn start_public_api(
        &self,
    ) -> impl Service<Request, Response = ServiceResponse<BoxBody>, Error = Error> + use<> {
        let api_state = self.node_ctx.get_api_state();

        actix_web::test::init_service(
            App::new()
                // Remove the logger middleware
                .app_data(actix_web::web::Data::new(api_state))
                .service(routes()),
        )
        .await
    }

    pub async fn start_mock_gossip_server(
        &self,
    ) -> impl Service<Request, Response = ServiceResponse<BoxBody>, Error = Error> + use<> {
        let gossip_server = self.node_ctx.get_gossip_server();

        actix_web::test::init_service(
            App::new()
                // Remove the logger middleware
                .app_data(actix_web::web::Data::new(gossip_server))
                .service(GossipServer::<
                    MempoolServiceFacadeImpl,
                    BlockDiscoveryFacadeImpl,
                >::routes()),
        )
        .await
    }

    #[tracing::instrument(level = "trace", skip_all)]
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_until_height(
        &self,
        target_height: u64,
        max_seconds: usize,
    ) -> eyre::Result<H256> {
        self.ensure_vdf_running_for_sync("wait_until_height");
        let mut retries = 0;
        let max_retries = coverage_adjusted_timeout(max_seconds);

        loop {
            let canonical_chain = get_canonical_chain(self.node_ctx.block_tree_guard.clone())
                .await
                .unwrap();
            let latest_block = canonical_chain.0.last().unwrap();

            if latest_block.height() >= target_height {
                // Get the specific block at target height, not the latest
                if let Some(target_block) = canonical_chain
                    .0
                    .iter()
                    .find(|b| b.height() == target_height)
                {
                    info!(
                        "reached height {} after {} retries",
                        target_height, &retries
                    );
                    return Ok(target_block.block_hash());
                } else {
                    return Err(eyre::eyre!(
                        "Block at height {} not found in canonical chain",
                        target_height
                    ));
                }
            }

            eyre::ensure!(
                retries < max_retries,
                "Failed to reach target height {} after {} retries",
                target_height,
                retries
            );

            sleep(Duration::from_secs(1)).await;
            retries += 1;
        }
    }

    /// Wait for a canonical block at `target_height` using a hybrid strategy:
    /// short-interval canonical polling plus BlockStateUpdated subscription.
    #[tracing::instrument(level = "trace", skip_all)]
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_block_at_height(
        &self,
        target_height: u64,
        max_seconds: usize,
    ) -> eyre::Result<H256> {
        self.ensure_vdf_running_for_sync("wait_for_block_at_height");
        let max_seconds = coverage_adjusted_timeout(max_seconds);
        // Subscribe to block state updates
        let mut block_state_rx = self
            .node_ctx
            .service_senders
            .subscribe_block_state_updates();

        // Set timeout
        let timeout = Duration::from_secs(max_seconds as u64);
        let deadline = Instant::now() + timeout;

        // Hybrid wait strategy: poll canonical chain plus event stream.
        // Relying only on events is brittle because a target-height event can arrive
        // before the block becomes canonical, and no later event may be emitted.
        loop {
            let canonical_chain =
                get_canonical_chain(self.node_ctx.block_tree_guard.clone()).await?;
            if let Some(block) = canonical_chain
                .0
                .iter()
                .find(|b| b.height() == target_height)
            {
                // wait for the EVM Block - there is a subtle delay between the Irys canonical chain updating and Reth processing the FCU.
                if self
                    .get_evm_block_by_hash(block.header().evm_block_hash)
                    .is_ok()
                {
                    info!("Canonical block at height {} is available", target_height);
                    return Ok(block.block_hash());
                }
            }

            // Check timeout
            if Instant::now() > deadline {
                let state = self.diag_wait_state().await;
                return Err(eyre::eyre!(
                    "Timeout waiting for block at height {} after {} seconds; state: {}",
                    target_height,
                    max_seconds,
                    state
                ));
            }

            // Wait briefly for block-state updates so we can re-check canonical
            // state even if no further events arrive.
            let now = Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            let wait_slice = remaining.min(Duration::from_secs(1));

            match tokio::time::timeout(wait_slice, block_state_rx.recv()).await {
                Ok(Ok(event)) => {
                    if event.height >= target_height && !event.discarded {
                        info!(
                            "Observed block_state update at/above target height: event_height={} target_height={} block_hash={}",
                            event.height, target_height, event.block_hash
                        );
                    }
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped))) => {
                    warn!("block_state receiver lagged; skipped {skipped} events, re-polling");
                }
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    return Err(eyre::eyre!("Block state channel closed"));
                }
                // No event in this short slice, loop and poll canonical state again.
                Err(_) => {}
            }
        }
    }

    #[diag_slow(state = format!(
        "target_step={} {}",
        target_step,
        self.diag_wait_state().await
    ))]
    pub async fn wait_for_vdf_step(
        &self,
        target_step: u64,
        max_seconds: usize,
    ) -> eyre::Result<()> {
        self.ensure_vdf_running_for_sync("wait_for_vdf_step");
        let max_seconds = coverage_adjusted_timeout(max_seconds);
        let deadline = Instant::now() + Duration::from_secs(max_seconds as u64);
        loop {
            let current_step = self.node_ctx.vdf_steps_guard.current_step();
            if current_step >= target_step {
                info!("VDF step {} reached target {}", current_step, target_step);
                return Ok(());
            }

            if Instant::now() > deadline {
                let state = self.diag_wait_state().await;
                return Err(eyre::eyre!(
                    "Timeout waiting for vdf step >= {} after {} seconds (current_step={}); state: {}",
                    target_step,
                    max_seconds,
                    current_step,
                    state
                ));
            }

            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_until_height_confirmed(
        &self,
        target_height: u64,
        max_seconds: usize,
    ) -> eyre::Result<H256> {
        self.ensure_vdf_running_for_sync("wait_until_height_confirmed");
        let mut retries = 0;
        let max_retries = coverage_adjusted_timeout(max_seconds);

        loop {
            let canonical_chain = get_canonical_chain(self.node_ctx.block_tree_guard.clone())
                .await
                .unwrap();
            let latest_block = canonical_chain.0.last().unwrap();

            let latest_height = latest_block.height();
            let not_onchain_count = canonical_chain.1 as u64;
            if (latest_height - not_onchain_count) >= target_height {
                info!(
                    "reached height {} after {} retries",
                    target_height, &retries
                );

                return Ok(latest_block.block_hash());
            }

            if retries >= max_retries {
                return Err(eyre::eyre!(
                    "Failed to reach target confirmed height {} after {} retries",
                    target_height,
                    retries
                ));
            }

            sleep(Duration::from_secs(1)).await;
            retries += 1;
        }
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_chunk<T, B>(
        &self,
        app: &T,
        ledger: DataLedger,
        offset: i32,
        seconds: usize,
    ) -> eyre::Result<()>
    where
        T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
        B: MessageBody,
    {
        let seconds = coverage_adjusted_timeout(seconds);
        let delay = Duration::from_secs(1);
        for attempt in 1..=seconds {
            if let Some(_packed_chunk) =
                get_chunk(&app, ledger, LedgerChunkOffset::from(offset)).await
            {
                info!("chunk found {} attempts", attempt);
                return Ok(());
            }
            sleep(delay).await;
        }

        Err(eyre::eyre!(
            "Failed waiting for chunk to arrive. Waited {} seconds",
            seconds,
        ))
    }

    pub fn get_storage_module_intervals(
        &self,
        ledger: DataLedger,
        slot_index: usize,
        chunk_type: ChunkType,
    ) -> Vec<Interval<PartitionChunkOffset>> {
        let sms = self.node_ctx.storage_modules_guard.read();
        for sm in sms.iter() {
            let Some(pa) = sm.partition_assignment() else {
                continue;
            };
            if pa.ledger_id == Some(ledger.into()) && pa.slot_index == Some(slot_index) {
                return sm.get_intervals(chunk_type);
            }
        }
        Vec::new()
    }

    /// check number of chunks in the CachedChunks table
    /// return Ok(()) once it matches the expected value
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_chunk_cache_count(
        &self,
        expected_value: u64,
        timeout_secs: usize,
    ) -> eyre::Result<()> {
        let timeout_secs = coverage_adjusted_timeout(timeout_secs);
        const CHECKS_PER_SECOND: usize = 10;
        let delay = Duration::from_millis(1000 / CHECKS_PER_SECOND as u64);
        let max_attempts = timeout_secs * CHECKS_PER_SECOND;

        for _ in 0..max_attempts {
            let chunk_cache_count = self
                .node_ctx
                .db
                .view_cache_eyre(|tx| {
                    get_cache_size::<CachedChunks, _>(
                        tx.inner(),
                        self.node_ctx.config.consensus.chunk_size,
                    )
                })?
                .0;

            if chunk_cache_count == expected_value {
                return Ok(());
            }

            tokio::time::sleep(delay).await;
        }

        Err(eyre::eyre!(
            "Timed out after {} seconds waiting for chunk_cache_count == {}",
            timeout_secs,
            expected_value
        ))
    }

    /// mine blocks until the txs are found in the block index, i.e. mdbx
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_migrated_txs(
        &self,
        mut unconfirmed_txs: Vec<DataTransactionHeader>,
        seconds: usize,
    ) -> eyre::Result<()> {
        let seconds = coverage_adjusted_timeout(seconds);
        let delay = Duration::from_secs(1);
        for attempt in 1..=seconds {
            if unconfirmed_txs.is_empty() {
                return Ok(());
            }

            // Check all remaining transactions
            let ro_tx = self
                .node_ctx
                .db
                .as_ref()
                .tx()
                .map_err(|e| {
                    tracing::error!("Failed to create mdbx transaction: {}", e);
                })
                .unwrap();
            let mut found_ids: HashSet<IrysTransactionId> = HashSet::new();
            for tx in unconfirmed_txs.iter() {
                if let Ok(Some(header)) = tx_header_by_txid(&ro_tx, &tx.id) {
                    // the proofs may be added to the tx during promotion
                    // and so we cant do a direct comparison
                    // we can however check some key fields are equal
                    assert_eq!(tx.id, header.id);
                    assert_eq!(tx.anchor, header.anchor);
                    tracing::info!(
                        "Transaction {:?} was retrieved ok after {} attempts",
                        tx.id,
                        attempt
                    );
                    found_ids.insert(tx.id);
                }
            }
            drop(ro_tx);

            // Remove all found transactions
            if !found_ids.is_empty() {
                unconfirmed_txs.retain(|t| !found_ids.contains(&t.id));
            }

            if !unconfirmed_txs.is_empty() {
                self.mine_block().await?;
                sleep(delay).await;
            }
        }
        Err(eyre::eyre!(
            "Failed waiting for migrated txs. Waited {} seconds",
            seconds,
        ))
    }

    /// wait for data tx to be in mempool and it's IngressProofs to be in database
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_ingress_proofs(
        &self,
        unconfirmed_promotions: Vec<H256>,
        seconds: usize,
    ) -> eyre::Result<()> {
        self.wait_for_ingress_proofs_inner(unconfirmed_promotions, seconds, true, 1)
            .await
    }

    /// wait for data tx to be in mempool and its IngressProofs to be in database. does this without mining new blocks.
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_ingress_proofs_no_mining(
        &self,
        unconfirmed_promotions: Vec<H256>,
        seconds: usize,
    ) -> eyre::Result<()> {
        self.wait_for_ingress_proofs_inner(unconfirmed_promotions, seconds, false, 1)
            .await
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_multiple_ingress_proofs_no_mining(
        &self,
        unconfirmed_promotions: Vec<H256>,
        num_proofs: usize,
        seconds: usize,
    ) -> eyre::Result<()> {
        self.wait_for_ingress_proofs_inner(unconfirmed_promotions, seconds, false, num_proofs)
            .await
    }

    /// wait for data tx to be in mempool and it's IngressProofs to be in database
    async fn wait_for_ingress_proofs_inner(
        &self,
        mut unconfirmed_promotions: Vec<H256>,
        seconds: usize,
        mine_blocks: bool,
        num_proofs: usize,
    ) -> eyre::Result<()> {
        let seconds = coverage_adjusted_timeout(seconds);
        let deadline = Instant::now() + Duration::from_secs(seconds as u64);
        tracing::info!(
            "waiting up to {} seconds for unconfirmed_promotions: {:?}",
            seconds,
            unconfirmed_promotions
        );
        let mut last_have: usize;
        let mut last_header_found: bool;
        let mut last_request_error: Option<(H256, String)> = None;
        let api_client = self.get_api_client();
        'wait: loop {
            // Do we have any unconfirmed promotions?
            if unconfirmed_promotions.is_empty() {
                // if not return as we are done
                return Ok(());
            }

            // Snapshot ingress proofs from the cache DB into a map by data_commitment.
            // IngressProofs lives in the cache env after the V3->V4 split, so
            // we open a read transaction against the cache env explicitly.
            let ingress_proofs_by_tx = self
                .node_ctx
                .db
                .view_cache(|tx| walk_all::<IngressProofs, _>(tx.inner()))
                .map_err(|e| eyre::eyre!("cache view_cache failed: {e}"))?
                .map_err(|e| eyre::eyre!("walk_all<IngressProofs> failed: {e}"))?
                .into_iter()
                .fold(
                    HashMap::new(),
                    |mut map: HashMap<_, Vec<_>>, (data_commitment, proof)| {
                        map.entry(data_commitment).or_default().push(proof);
                        map
                    },
                );

            // Retrieve the transaction headers for all pending txids in a single batch
            let to_check: Vec<H256> = unconfirmed_promotions.clone();
            let headers = irys_actors::mempool_guard::get_data_txs_best_effort(
                &self.node_ctx.mempool_guard,
                &to_check,
                &self.node_ctx.db,
            )
            .await;

            // Track which txids have met the required number of proofs
            let mut to_remove: HashSet<H256> = HashSet::new();
            let mut request_timed_out = false;
            last_have = 0;
            last_header_found = false;

            for (idx, maybe_header) in headers.iter().enumerate() {
                let Some(tx_header) = maybe_header else {
                    continue;
                };
                last_header_found = true;
                let data_commitment =
                    tx_header.data_commitment(&self.node_ctx.config.data_tree_geometry());
                let tx_id = to_check[idx];
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    request_timed_out = true;
                    break;
                };
                let status = match tokio::time::timeout(
                    remaining,
                    api_client.get_ingress_status(self.get_peer_addr(), tx_id),
                )
                .await
                {
                    Ok(Ok(status)) => status,
                    Ok(Err(error)) => {
                        last_request_error = Some((tx_id, error.to_string()));
                        continue;
                    }
                    Err(error) => {
                        last_request_error = Some((tx_id, error.to_string()));
                        request_timed_out = true;
                        break;
                    }
                };
                let n = status
                    .as_ref()
                    .and_then(|status| status.coverage.as_ref())
                    .map(|coverage| {
                        usize::try_from(coverage.lowest_chunk_coverage).unwrap_or(usize::MAX)
                    })
                    .unwrap_or(0);
                last_have = n;
                if ingress_status_satisfies_wait(status.as_ref(), num_proofs) {
                    if let Some(tx_proofs) = ingress_proofs_by_tx.get(&tx_header.id) {
                        for ingress_proof in tx_proofs.iter() {
                            assert_eq!(
                                ingress_proof
                                    .proof
                                    .data_commitment(&self.node_ctx.config.data_tree_geometry())?,
                                data_commitment
                            );
                            tracing::info!(
                                "proof {} signer: {}",
                                ingress_proof
                                    .proof
                                    .id(&self.node_ctx.config.data_tree_geometry()),
                                ingress_proof.address
                            );
                        }
                    }
                    to_remove.insert(to_check[idx]);
                }
            }

            // Remove satisfied txids and early-exit if none remain
            if !to_remove.is_empty() {
                remove_satisfied_ingress_waits(&mut unconfirmed_promotions, &to_remove);
            }
            if unconfirmed_promotions.is_empty() {
                return Ok(());
            }
            if request_timed_out {
                break 'wait;
            }
            if mine_blocks {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break 'wait;
                };
                match tokio::time::timeout(remaining, self.mine_block()).await {
                    Ok(result) => {
                        result?;
                    }
                    Err(_) => {
                        self.stop_test_mining()?;
                        break 'wait;
                    }
                }
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                break;
            };
            sleep(Duration::from_secs(1).min(remaining)).await;

            if last_have == 0 && !last_header_found {
                tracing::debug!(
                    want = num_proofs,
                    "ingress-proof wait: tx header not in mempool/db yet"
                );
            }
        }

        let last_error = last_request_error.map_or_else(
            || "none".to_string(),
            |(tx_id, error)| format!("tx {tx_id}: {error}"),
        );
        Err(eyre::eyre!(
            "Failed waiting for {num_proofs} ingress proof coverage (have {last_have}, header_found={last_header_found}, pending_tx_ids={unconfirmed_promotions:?}, last_request_error={last_error}). Waited {seconds} seconds"
        ))
    }

    pub fn get_block_index_height(&self) -> u64 {
        self.node_ctx.block_index_guard.read().latest_height()
    }

    pub async fn get_canonical_chain_height(&self) -> u64 {
        get_canonical_chain(self.node_ctx.block_tree_guard.clone())
            .await
            .unwrap()
            .0
            .last()
            .unwrap()
            .height()
    }

    pub fn get_max_difficulty_block(&self) -> IrysBlockHeader {
        let block = self
            .node_ctx
            .block_tree_guard
            .read()
            .get_max_cumulative_difficulty_block()
            .1;
        self.node_ctx
            .block_tree_guard
            .read()
            .get_block(&block)
            .unwrap()
            .clone()
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    async fn wait_for_reorg_subscribed(
        &self,
        mut reorg_rx: tokio::sync::broadcast::Receiver<ReorgEvent>,
        seconds_to_wait: usize,
        start_tip: H256,
    ) -> eyre::Result<ReorgEvent> {
        let timeout_duration = Duration::from_secs(seconds_to_wait as u64);
        match tokio::time::timeout(timeout_duration, reorg_rx.recv()).await {
            Ok(Ok(reorg_event)) => {
                info!(
                    "Reorg detected: {} blocks in old fork, {} in new fork, fork at height {}, new tip: {}",
                    reorg_event.old_fork.len(),
                    reorg_event.new_fork.len(),
                    reorg_event.fork_parent.height,
                    reorg_event.new_tip
                );
                Ok(reorg_event)
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped))) => Err(eyre::eyre!(
                "Reorg broadcast receiver lagged and skipped {} events",
                skipped
            )),
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                Err(eyre::eyre!("Reorg broadcast channel closed"))
            }
            Err(_) => {
                let current_tip = self.get_max_difficulty_block().block_hash;
                let state = self.diag_wait_state().await;
                Err(eyre::eyre!(
                    "Timeout: No reorg event received within {} seconds (start_tip={}, current_tip={}). State: {}",
                    seconds_to_wait,
                    start_tip,
                    current_tip,
                    state
                ))
            }
        }
    }

    /// Returns a future that resolves when a reorg is detected.
    ///
    /// Subscribes to the reorg broadcast channel and waits up to `seconds_to_wait` for the ReorgEvent.
    /// The future can be created before triggering operations that might cause a reorg.
    ///
    /// # Returns
    /// * `Ok(ReorgEvent)` - Details about the reorg (orphaned blocks, new chain, fork point)
    /// * `Err` - On timeout or channel closure
    ///
    /// # Example
    /// ```ignore
    /// let reorg_future = node.wait_for_reorg(30);
    /// peer.mine_competing_block().await?;
    /// let reorg = reorg_future.await?;
    /// ```
    #[instrument(skip_all)]
    pub fn wait_for_reorg(
        &self,
        seconds_to_wait: usize,
    ) -> impl Future<Output = eyre::Result<ReorgEvent>> + '_ {
        self.ensure_vdf_running_for_sync("wait_for_reorg");
        // Subscribe immediately so callers can safely await later without missing events.
        let reorg_rx = self.node_ctx.service_senders.subscribe_reorgs();
        let start_tip = self.get_max_difficulty_block().block_hash;
        self.wait_for_reorg_subscribed(reorg_rx, seconds_to_wait, start_tip)
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn mine_block(&self) -> eyre::Result<IrysBlockHeader> {
        let height = self.get_max_difficulty_block().height;
        self.mine_blocks(1).await?;
        let hash = self.wait_for_block_at_height(height + 1, 10).await?;
        let block = self.get_block_by_hash(&hash)?;
        Ok(block)
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn mine_blocks(&self, num_blocks: usize) -> eyre::Result<()> {
        self.node_ctx
            .service_senders
            .block_producer
            .send_traced(BlockProducerCommand::SetTestBlocksRemaining(Some(
                num_blocks as u64,
            )))
            .unwrap();
        let height = self.get_max_difficulty_block().height;
        self.node_ctx.start_mining()?;
        let wait_result = self
            .wait_for_block_at_height(height + num_blocks as u64, 60 * num_blocks)
            .await;
        let stop_mining_result = self.stop_test_mining();
        wait_result?;
        stop_mining_result
    }

    fn stop_test_mining(&self) -> eyre::Result<()> {
        // Stop mining immediately after reaching the correct height or timing out.
        let stop_mining_result = self.node_ctx.stop_mining();
        // Keep the test mining guard active at Some(0) to avoid a queued SolutionFound
        // being accepted after stop_mining but before the guard is reset. The next call
        // to mine_blocks() will override this with Some(n).
        self.node_ctx
            .service_senders
            .block_producer
            .send_traced(BlockProducerCommand::SetTestBlocksRemaining(Some(0)))
            .unwrap();
        stop_mining_result
    }

    pub async fn mine_blocks_without_gossip(&self, num_blocks: usize) -> eyre::Result<()> {
        self.with_gossip_disabled(self.mine_blocks(num_blocks))
            .await
    }

    pub async fn mine_block_with_payload(
        &self,
    ) -> eyre::Result<(Arc<IrysBlockHeader>, EthBuiltPayload, BlockTransactions)> {
        // Ensure exactly one block is allowed even if a previous call set the guard to Some(0)
        self.node_ctx
            .service_senders
            .block_producer
            .send_traced(BlockProducerCommand::SetTestBlocksRemaining(Some(1)))
            .unwrap();

        let poa_solution = solution_context(&self.node_ctx).await?;
        let (response_tx, response_rx) = tokio::sync::oneshot::channel();
        self.node_ctx
            .service_senders
            .block_producer
            .send_traced(BlockProducerCommand::SolutionFound {
                solution: poa_solution,
                response: response_tx,
            })
            .unwrap();
        let res = response_rx.await?;
        let maybe = res?;
        // Reset the guard to Some(0) to avoid unintended mining beyond this call
        self.node_ctx
            .service_senders
            .block_producer
            .send_traced(BlockProducerCommand::SetTestBlocksRemaining(Some(0)))
            .unwrap();
        let (sealed_block, eth_payload) = maybe.ok_or_eyre("block not returned")?;
        Ok((
            sealed_block.header().clone(),
            eth_payload,
            BlockTransactions::clone(sealed_block.transactions()),
        ))
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn mine_block_without_gossip(
        &self,
    ) -> eyre::Result<(Arc<IrysBlockHeader>, EthBuiltPayload, BlockTransactions)> {
        self.with_gossip_disabled(self.mine_block_with_payload())
            .await
    }

    pub async fn mine_block_and_wait_for_validation(
        &self,
    ) -> eyre::Result<(
        Arc<IrysBlockHeader>,
        EthBuiltPayload,
        BlockTransactions,
        BlockValidationOutcome,
    )> {
        let event_rx = self
            .node_ctx
            .service_senders
            .subscribe_block_state_updates();
        let (block, reth_payload, block_transactions) = self.mine_block_with_payload().await?;
        let block_hash = &block.block_hash;
        let res = read_block_from_state(&self.node_ctx, block_hash, event_rx).await;
        Ok((block, reth_payload, block_transactions, res))
    }

    /// Mine blocks until the next epoch boundary is reached.
    /// Returns the number of blocks mined and the final height.
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn mine_until_next_epoch(&self) -> eyre::Result<(usize, u64)> {
        let num_blocks_in_epoch = self.node_ctx.config.consensus.epoch.num_blocks_in_epoch;
        let current_height = self.get_canonical_chain_height().await;

        // Calculate how many blocks we need to mine to reach the next epoch
        let blocks_until_next_epoch = num_blocks_in_epoch - (current_height % num_blocks_in_epoch);

        info!(
            "Mining {} blocks to reach next epoch (current height: {}, epoch size: {})",
            blocks_until_next_epoch, current_height, num_blocks_in_epoch
        );

        // Mine blocks until we reach the next epoch boundary
        for i in 0..blocks_until_next_epoch {
            self.mine_block().await?;
            info!("Mined block {} of {}", i + 1, blocks_until_next_epoch);
        }

        let final_height = self.get_canonical_chain_height().await;
        Ok((blocks_until_next_epoch as usize, final_height))
    }

    pub fn get_commitment_snapshot_status(
        &self,
        commitment_tx: &CommitmentTransaction,
    ) -> CommitmentSnapshotStatus {
        let commitment_snapshot = self
            .node_ctx
            .block_tree_guard
            .read()
            .canonical_commitment_snapshot();

        let epoch_snapshot = self
            .node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot();
        commitment_snapshot.get_commitment_status(commitment_tx, &epoch_snapshot)
    }

    /// wait for specific block to be available via block tree guard
    ///   i.e. in the case of a fork, check a specific block has been gossiped between peers,
    ///        even though it may not become part of the canonical chain.
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_block(
        &self,
        hash: &H256,
        seconds_to_wait: usize,
    ) -> eyre::Result<IrysBlockHeader> {
        self.ensure_vdf_running_for_sync("wait_for_block");
        let seconds_to_wait = coverage_adjusted_timeout(seconds_to_wait);
        let retries_per_second = 50;
        let max_retries = seconds_to_wait * retries_per_second;
        let mut retries = 0;

        for _ in 0..max_retries {
            if let Ok(block) = self.get_block_by_hash(hash) {
                info!("block found in block tree after {} retries", &retries);
                return Ok(block);
            }

            sleep(Duration::from_millis((1000 / retries_per_second) as u64)).await;
            retries += 1;
        }

        Err(eyre::eyre!(
            "Failed to locate block in block tree after {} retries",
            retries
        ))
    }

    #[diag_slow(state = format!(
        "txid={} ledger={:?} {}",
        txid,
        ledger,
        self.diag_wait_state().await
    ))]
    pub async fn wait_for_block_containing_tx(
        &self,
        txid: H256,
        ledger: DataLedger,
        max_seconds: usize,
    ) -> eyre::Result<IrysBlockHeader> {
        self.ensure_vdf_running_for_sync("wait_for_block_containing_tx");
        let max_seconds = coverage_adjusted_timeout(max_seconds);
        for attempt in 1..=max_seconds {
            let canonical_chain =
                get_canonical_chain(self.node_ctx.block_tree_guard.clone()).await?;
            for entry in canonical_chain.0.iter().rev() {
                let block_hash = entry.block_hash();
                if let Ok(block) = self.get_block_by_hash(&block_hash)
                    && block.data_ledgers[ledger].tx_ids.0.contains(&txid)
                {
                    tracing::info!(
                        "found block containing tx {} on {} after {} attempt(s)",
                        txid,
                        self.name.clone().unwrap_or_else(|| "genesis".to_string()),
                        attempt
                    );
                    return Ok(block);
                }
            }
            tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        }

        Err(eyre::eyre!(
            "block containing tx {} not found on {} after {} seconds",
            txid,
            self.name.clone().unwrap_or_else(|| "genesis".to_string()),
            max_seconds
        ))
    }

    pub fn get_evm_block_by_hash(
        &self,
        hash: alloy_core::primitives::B256,
    ) -> eyre::Result<reth_ethereum_primitives::Block> {
        use reth::providers::BlockReader as _;

        self.node_ctx
            .reth_handle
            .provider
            .block_by_hash(hash)?
            .ok_or_eyre("Got None")
    }

    // kept for future work so we can query EVM info from nodes remotely (via HTTP)
    pub async fn get_evm_block_by_hash2(
        &self,
        hash: alloy_core::primitives::B256,
    ) -> eyre::Result<alloy_rpc_types_eth::Block> {
        let client = self
            .node_ctx
            .reth_node_adapter
            .rpc_server_handle()
            .http_client()
            .ok_or_eyre("Unable to get RPC client")?;
        use alloy_primitives::Bytes;
        use alloy_rpc_types_eth::{Block, Header, Receipt, Transaction, TransactionRequest};
        reth::rpc::api::EthApiClient::<TransactionRequest, Transaction, Block, Receipt, Header, Bytes>::block_by_hash(
            &client, hash, true,
        )
        .await?
        .ok_or_eyre("Got None")
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_evm_block(
        &self,
        hash: alloy_core::primitives::BlockHash,
        seconds_to_wait: usize,
    ) -> eyre::Result<reth_ethereum_primitives::Block> {
        self.ensure_vdf_running_for_sync("wait_for_evm_block");
        let seconds_to_wait = coverage_adjusted_timeout(seconds_to_wait);
        let retries_per_second = 50;
        let max_retries = seconds_to_wait * retries_per_second;
        for retry in 0..max_retries {
            if let Ok(block) = self.get_evm_block_by_hash(hash) {
                info!(
                    "block found in {:?} reth after {} retries",
                    &self.name, &retry
                );
                return Ok(block);
            }
            sleep(Duration::from_millis((1000 / retries_per_second) as u64)).await;
        }

        Err(eyre::eyre!(
            "Failed to locate block in {:?} reth after {} retries",
            &self.name,
            max_retries
        ))
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn assert_evm_block_absent(
        &self,
        hash: alloy_core::primitives::BlockHash,
        seconds_to_wait: usize,
    ) -> eyre::Result<()> {
        let seconds_to_wait = coverage_adjusted_timeout(seconds_to_wait);
        let retries_per_second = 50;
        let max_retries = seconds_to_wait * retries_per_second;
        for retry in 0..max_retries {
            if self.get_evm_block_by_hash(hash).is_ok() {
                let state = self.diag_wait_state().await;
                return Err(eyre::eyre!(
                    "Block {} unexpectedly appeared in {:?} reth after {} retries. State: {}",
                    hash,
                    &self.name,
                    retry,
                    state
                ));
            }
            sleep(Duration::from_millis((1000 / retries_per_second) as u64)).await;
        }
        Ok(())
    }

    async fn evm_tx_wait_diag_state(&self, hash: &alloy_core::primitives::B256) -> String {
        let state = self.diag_wait_state().await;
        format!("tx={} {}", hash, state)
    }

    #[diag_slow(interval = 2, state = self.evm_tx_wait_diag_state(hash).await)]
    pub async fn wait_for_evm_tx(
        &self,
        hash: &alloy_core::primitives::B256,
        seconds_to_wait: usize,
    ) -> eyre::Result<alloy_rpc_types_eth::Transaction> {
        self.ensure_vdf_running_for_sync("wait_for_evm_tx");
        let seconds_to_wait = coverage_adjusted_timeout(seconds_to_wait);
        use alloy_primitives::Bytes;
        use alloy_rpc_types_eth::{Block, Header, Receipt, Transaction, TransactionRequest};
        let retries_per_second = 50;
        let max_retries = seconds_to_wait * retries_per_second;

        // wait until the tx shows up
        let rpc = self
            .node_ctx
            .reth_node_adapter
            .rpc_server_handle()
            .http_client()
            .ok_or_eyre("Unable to get RPC client")?;
        let mut last_rpc_error: Option<String> = None;

        for retry in 0..max_retries {
            match reth::rpc::api::EthApiClient::<
                TransactionRequest,
                Transaction,
                Block,
                Receipt,
                Header,
                Bytes,
            >::transaction_by_hash(&rpc, *hash)
            .await
            {
                Ok(Some(tx)) => {
                    info!(
                        "tx {} found in {:?} reth after {} retries",
                        &hash, &self.name, &retry
                    );
                    return Ok(tx);
                }
                Ok(None) => {}
                Err(err) => {
                    let err_msg = format!("{err:#}");
                    if retry % retries_per_second == 0 {
                        tracing::warn!(
                            "failed to query tx {} in {:?} reth at retry {}: {}",
                            hash,
                            self.name,
                            retry,
                            err_msg
                        );
                    }
                    last_rpc_error = Some(err_msg);
                }
            }
            sleep(Duration::from_millis((1000 / retries_per_second) as u64)).await;
        }

        let final_state = self.evm_tx_wait_diag_state(hash).await;
        Err(eyre::eyre!(
            "Failed to locate tx {} in {:?} reth after {} retries. Last RPC error: {}. Final state: {}",
            &hash,
            &self.name,
            max_retries,
            last_rpc_error.unwrap_or_else(|| "none".to_string()),
            final_state
        ))
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_reth_marker(
        &self,
        tag: BlockNumberOrTag,
        expected_hash: EvmBlockHash,
        seconds_to_wait: u64,
    ) -> eyre::Result<EvmBlockHash> {
        self.ensure_vdf_running_for_sync("wait_for_reth_marker");
        let seconds_to_wait = coverage_adjusted_timeout(seconds_to_wait);
        let deadline = Instant::now() + Duration::from_secs(seconds_to_wait);
        let mut attempt: u32 = 0;

        loop {
            if Instant::now() >= deadline {
                return Err(eyre::eyre!(
                    "Reth {:?} block did not reach expected hash {:?} within {}s",
                    tag,
                    expected_hash,
                    seconds_to_wait
                ));
            }

            let eth_api = self.node_ctx.reth_node_adapter.eth_api();
            match eth_api.block_by_number(tag, false).await {
                Ok(Some(block)) if block.header.hash == expected_hash => {
                    return Ok(block.header.hash);
                }
                Ok(Some(block)) => {
                    tracing::error!(
                        custom.target = "test.reth",
                        custom.tag = ?tag,
                        custom.expected = %expected_hash,
                        custom.actual = %block.header.hash,
                        custom.attempt = attempt,
                        "reth tag mismatch while waiting"
                    );
                }
                Ok(None) => {}
                Err(err) => {
                    tracing::warn!("error polling reth {:?} block: {:?}", tag, err);
                }
            }

            sleep(Duration::from_millis(100)).await;
            attempt = attempt.saturating_add(1);
        }
    }

    /// wait for tx to appear in the mempool or be found in the database
    #[diag_slow(state = self.diag_wait_state().await)]
    #[tracing::instrument(level = "trace", skip_all, fields(tx_id), err)]
    pub async fn wait_for_mempool(
        &self,
        tx_id: IrysTransactionId,
        seconds_to_wait: usize,
    ) -> eyre::Result<()> {
        let mempool_service = self.node_ctx.service_senders.mempool.clone();
        let mut retries = 0;
        let max_retries = coverage_adjusted_timeout(seconds_to_wait);

        for _ in 0..max_retries {
            let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
            mempool_service.send_traced(MempoolServiceMessage::DataTxExists(tx_id, oneshot_tx))?;

            //if transaction exists
            if oneshot_rx
                .await
                .expect("to process ChunkIngressMessage")
                .expect("boolean response to transaction existence")
                .is_known_and_valid()
            {
                break;
            }

            sleep(Duration::from_secs(1)).await;
            retries += 1;
        }

        if retries == max_retries {
            tracing::error!("failed to locate tx");
            Err(eyre::eyre!(
                "Failed to locate tx in mempool after {} retries",
                retries
            ))
        } else {
            info!("transaction found in mempool after {} retries", &retries);
            Ok(())
        }
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_mempool_commitment_txs(
        &self,
        tx_ids: Vec<H256>,
        seconds_to_wait: usize,
    ) -> eyre::Result<()> {
        let seconds_to_wait = coverage_adjusted_timeout(seconds_to_wait);
        let max_retries = seconds_to_wait * 5; // 200ms per retry
        let mut tx_ids: HashSet<H256> = tx_ids.clone().into_iter().collect();

        for retry in 0..max_retries {
            let to_fetch = tx_ids.iter().copied().collect_vec();
            debug!("Fetching {:?}", &to_fetch);
            let fetched = self
                .node_ctx
                .mempool_guard
                .get_commitment_txs(&to_fetch)
                .await
                .expect("mempool lookup should not be contended in tests");

            for found in fetched.keys() {
                debug!("Fetched tx {} from mempool in {} retries", &found, &retry);
                tx_ids.remove(found);
            }

            if tx_ids.is_empty() {
                debug!("Fetched all txs from mempool in {} retries", &retry);
                return Ok(());
            }
            sleep(Duration::from_millis(200)).await;
        }
        eyre::bail!(
            "Unable to get txs {:?} from the mempool",
            &tx_ids.iter().collect_vec()
        )
    }

    // waits until mempool
    // all filters are AND conditions (e.g., submit_txs=1, publish_txs=1 requires both).
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_for_mempool_best_txs_shape(
        &self,
        submit_txs: usize,
        publish_txs: usize,
        commitment_txs: usize,
        seconds_to_wait: u32,
    ) -> eyre::Result<(
        Vec<DataTransactionHeader>,
        PublishLedgerWithTxs,
        Vec<CommitmentTransaction>,
    )> {
        use reth::providers::BlockReader as _;

        let mut retries = 0;
        let max_retries = coverage_adjusted_timeout(seconds_to_wait);
        debug!(
            "Waiting for {} submit, {} publish and {} commitment",
            &submit_txs, &publish_txs, &commitment_txs
        );
        let mut prev = (0, 0, 0);
        let expected = (submit_txs, publish_txs, commitment_txs);
        for _ in 0..max_retries {
            let canonical_tip = self.get_canonical_chain().last().unwrap().header().clone();
            // The block tree moves its tip before Reth applies the fork-choice update, and
            // tx selection reads balances at the tip's EVM block. Until Reth has made that
            // block canonical, the mempool view is not ready.
            if self
                .node_ctx
                .reth_handle
                .provider
                .block_by_hash(canonical_tip.evm_block_hash)?
                .is_none()
            {
                tokio::time::sleep(Duration::from_secs(1)).await;
                retries += 1;
                continue;
            }
            let txs: MempoolTxs = self.get_best_mempool_tx(canonical_tip.block_hash).await?;
            let MempoolTxs {
                commitment_tx,
                submit_tx,
                publish_tx,
                ..
            } = txs.clone();
            prev = (submit_tx.len(), publish_tx.txs.len(), commitment_tx.len());

            if prev == expected {
                info!("mempool state valid after {} retries", &retries);
                return Ok((submit_tx, publish_tx, commitment_tx));
            }
            debug!("got {:?} expected {:?} - txs: {:?}", &prev, expected, &txs);

            tokio::time::sleep(Duration::from_secs(1)).await;
            retries += 1;
        }
        Err(eyre::eyre!(
            "Failed to validate mempool state after {} retries (state (submit, publish, commitment) {:?}, expected: {:?})",
            retries,
            &prev,
            &expected
        ))
    }

    // Get the best txs from the mempool, based off the account state at the parent Irys block
    pub async fn get_best_mempool_tx(
        &self,
        parent_block_hash: BlockHash,
    ) -> eyre::Result<MempoolTxs> {
        // Simulate production's current_timestamp() which returns max(now, parent + 1s).
        // Use parent_timestamp + 1s for determinism, matching production semantics.
        let new_block_timestamp = {
            let tree = self.node_ctx.block_tree_guard.read();
            let parent_secs = tree
                .get_block(&parent_block_hash)
                .expect("parent block should exist in block tree")
                .timestamp_secs();
            irys_types::UnixTimestamp::from_secs(parent_secs.as_secs() + 1)
        };
        // Mirror production (block_producer::fetch_best_mempool_txs): the publish
        // -candidate expiry filter (NC-0042 §4b) resolves expiry per candidate
        // from the block index + parent epoch snapshot inside the tx selector.
        let ctx = irys_actors::tx_selector::TxSelectionContext {
            block_tree: &self.node_ctx.block_tree_guard,
            db: &self.node_ctx.db,
            reth_adapter: &self.node_ctx.reth_node_adapter,
            config: &self.node_ctx.config,
            mempool_state: self.node_ctx.mempool_guard.atomic_state(),
            chunk_ingress_state: &self.node_ctx.chunk_ingress_state,
            block_index: &self.node_ctx.block_producer_inner.block_index,
            mempool_guard: &self.node_ctx.mempool_guard,
        };
        irys_actors::tx_selector::select_best_txs(parent_block_hash, new_block_timestamp, &ctx)
            .await
            .map_err(Into::into)
    }

    // get account reth balance at specific block
    pub async fn get_balance(&self, address: IrysAddress, evm_block_hash: FixedBytes<32>) -> U256 {
        let block = Some(BlockId::Hash(RpcBlockHash {
            block_hash: evm_block_hash,
            require_canonical: Some(false),
        }));
        self.node_ctx
            .reth_node_adapter
            .get_balance_irys(address, block)
            .await
            .expect("balance read")
    }

    /// Get the price for storing data via the price API endpoint
    pub async fn get_data_price(
        &self,
        ledger: DataLedger,
        data_size: u64,
    ) -> eyre::Result<PriceInfo> {
        let client = self.get_api_client();
        client
            .get_data_price(self.get_peer_addr(), ledger, data_size)
            .await
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn post_publish_data_tx(
        &self,
        account: &IrysSigner,
        data: Vec<u8>,
    ) -> Result<DataTransaction, AddTxError> {
        // Get data size before moving data
        let data_size = data.len() as u64;

        // Query the price endpoint to get required fees for Publish ledger
        let price_info = self
            .get_data_price(DataLedger::Publish, data_size)
            .await
            .map_err(AddTxError::CreateTx)?;

        // Create transaction with proper fees using the new publish method
        let tx = account
            .create_publish_transaction(
                data,
                self.get_anchor().await.map_err(AddTxError::CreateTx)?, // anchor
                price_info.perm_fee.into(),
                price_info.term_fee.into(),
            )
            .map_err(AddTxError::CreateTx)?;

        let tx = account.sign_transaction(tx).map_err(AddTxError::CreateTx)?;

        let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        let response = self.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::IngestDataTxFromApi(tx.header.clone(), oneshot_tx),
        );
        if let Err(e) = response {
            tracing::error!("channel closed, unable to send to mempool: {:?}", e);
        }

        match oneshot_rx.await {
            Ok(Ok(())) => Ok(tx),
            Ok(Err(tx_error)) => Err(AddTxError::TxIngress(tx_error)),
            Err(e) => Err(AddTxError::Mailbox(e)),
        }
    }

    pub async fn create_signed_data_tx(
        &self,
        account: &IrysSigner,
        data: Vec<u8>,
    ) -> Result<DataTransaction, AddTxError> {
        // Get data size before moving data
        let data_size = data.len() as u64;

        // Query the price endpoint to get required fees for Publish ledger
        let price_info = self
            .get_data_price(DataLedger::Publish, data_size)
            .await
            .map_err(AddTxError::CreateTx)?;

        // Create transaction with proper fees
        let tx = account
            .create_publish_transaction(
                data,
                self.get_anchor().await.map_err(AddTxError::CreateTx)?, // anchor
                price_info.perm_fee.into(),
                price_info.term_fee.into(),
            )
            .map_err(AddTxError::CreateTx)?;

        account.sign_transaction(tx).map_err(AddTxError::CreateTx)
    }

    /// read storage tx from mbdx i.e. block index
    pub fn get_tx_header(&self, tx_id: &H256) -> eyre::Result<DataTransactionHeader> {
        match self
            .node_ctx
            .db
            .view_eyre(|tx| tx_header_by_txid(tx, tx_id))
        {
            Ok(Some(tx_header)) => Ok(tx_header),
            Ok(None) => Err(eyre::eyre!("No tx header found for txid {:?}", tx_id)),
            Err(e) => Err(eyre::eyre!("Failed to collect tx header: {}", e)),
        }
    }

    pub async fn get_is_promoted(&self, tx_id: &H256) -> eyre::Result<bool> {
        // The DB carries `promoted_height` only once the promoting (Publish)
        // block has migrated. A confirmed-but-unmigrated promotion lives only in
        // the live mempool, so consult it whenever the DB doesn't already show
        // the tx as promoted (row absent, or present from the Submit migration
        // with `promoted_height = None`).
        let db_header = self
            .node_ctx
            .db
            .view_eyre(|tx| tx_header_by_txid(tx, tx_id))
            .map_err(|e| eyre::eyre!("Failed to collect tx header: {}", e))?;

        if db_header
            .as_ref()
            .is_some_and(|h| h.promoted_height().is_some())
        {
            return Ok(true);
        }

        if let Some(meta) = self.node_ctx.mempool_guard.get_tx_metadata(tx_id).await {
            return Ok(meta.promoted_height().is_some());
        }

        // Not promoted in the mempool. Known (DB row exists) → not promoted;
        // entirely unknown → error.
        if db_header.is_some() {
            Ok(false)
        } else {
            Err(eyre::eyre!("No tx header found for txid {:?}", tx_id))
        }
    }

    /// Polls [`Self::get_is_promoted`] until the tx reports promoted. The mempool applies a
    /// block's promotions when it processes `BlockConfirmed`, which runs behind block production —
    /// an instant read straight after `mine_block` races that update.
    pub async fn wait_for_promotion(&self, tx_id: &H256, max_seconds: usize) -> eyre::Result<()> {
        let max_seconds = coverage_adjusted_timeout(max_seconds);
        for _ in 0..max_seconds {
            if self.get_is_promoted(tx_id).await? {
                return Ok(());
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(eyre::eyre!(
            "tx {tx_id} not promoted to Publish after {max_seconds}s"
        ))
    }

    /// read storage tx from mempool (with DB fallback)
    pub async fn get_storage_tx_header_from_mempool(
        &self,
        tx_id: &H256,
    ) -> eyre::Result<DataTransactionHeader> {
        let results = irys_actors::mempool_guard::get_data_txs_best_effort(
            &self.node_ctx.mempool_guard,
            &[*tx_id],
            &self.node_ctx.db,
        )
        .await;
        results
            .into_iter()
            .next()
            .flatten()
            .ok_or_else(|| eyre::eyre!("No tx header found for txid {:?}", tx_id))
    }

    /// Read a storage tx directly from the in-memory mempool without DB fallback or metadata overlay.
    pub async fn get_storage_tx_header_from_raw_mempool(
        &self,
        tx_id: &H256,
    ) -> eyre::Result<DataTransactionHeader> {
        self.node_ctx
            .mempool_guard
            .atomic_state()
            .batch_valid_submit_ledger_tx_cloned(&[*tx_id])
            .await
            .into_iter()
            .next()
            .flatten()
            .ok_or_else(|| eyre::eyre!("No raw mempool tx header found for txid {:?}", tx_id))
    }

    /// Polls the mempool until the transaction's `included_height` is set.
    /// The mempool updates `included_height` asynchronously after `BlockConfirmed`.
    pub async fn wait_for_tx_included(
        &self,
        tx_id: &H256,
        max_seconds: usize,
    ) -> eyre::Result<DataTransactionHeader> {
        self.ensure_vdf_running_for_sync("wait_for_tx_included");
        let max_seconds = coverage_adjusted_timeout(max_seconds);
        for _ in 0..(max_seconds * 10) {
            match self.get_storage_tx_header_from_mempool(tx_id).await {
                Ok(header) if header.metadata().included_height.is_some() => {
                    return Ok(header);
                }
                Ok(_) => {}  // included_height not set yet, keep polling
                Err(_) => {} // tx not yet visible in mempool, keep polling
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Err(eyre::eyre!(
            "included_height not set for tx {} after {} seconds",
            tx_id,
            max_seconds
        ))
    }

    /// Poll the raw mempool until both included and promoted heights match the expected block height.
    pub async fn wait_for_tx_confirmed_in_raw_mempool(
        &self,
        tx_id: &H256,
        expected_height: u64,
        max_seconds: usize,
    ) -> eyre::Result<DataTransactionHeader> {
        self.ensure_vdf_running_for_sync("wait_for_tx_confirmed_in_raw_mempool");
        let max_seconds = coverage_adjusted_timeout(max_seconds);
        for _ in 0..(max_seconds * 10) {
            match self.get_storage_tx_header_from_raw_mempool(tx_id).await {
                Ok(header)
                    if header.metadata().included_height == Some(expected_height)
                        && header.promoted_height() == Some(expected_height) =>
                {
                    return Ok(header);
                }
                Ok(_) => {}
                Err(_) => {}
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        Err(eyre::eyre!(
            "raw mempool metadata not updated for tx {} after {} seconds (expected included/promoted height {})",
            tx_id,
            max_seconds,
            expected_height
        ))
    }

    /// read commitment tx from mempool
    pub async fn get_commitment_tx_from_mempool(
        &self,
        tx_id: &H256,
    ) -> eyre::Result<CommitmentTransaction> {
        let fetched = self
            .node_ctx
            .mempool_guard
            .get_commitment_txs(&[*tx_id])
            .await
            .map_err(|e| eyre::eyre!("mempool commitment lookup failed: {e}"))?;
        fetched
            .get(tx_id)
            .cloned()
            .ok_or_else(|| eyre::eyre!("No tx header found for txid {:?}", tx_id))
    }

    pub fn get_block_by_height_from_index(
        &self,
        height: u64,
        include_chunk: bool,
    ) -> eyre::Result<IrysBlockHeader> {
        let block = self
            .node_ctx
            .block_index_guard
            .read()
            .get_item(height)
            .ok_or_else(|| eyre::eyre!("Block at height {} not found", height))?;
        self.node_ctx
            .db
            .view_eyre(|tx| {
                irys_database::block_header_by_hash(tx, &block.block_hash, include_chunk)
            })?
            .ok_or_else(|| eyre::eyre!("Block at height {} not found", height))
    }

    pub async fn get_block_by_height(&self, height: u64) -> eyre::Result<IrysBlockHeader> {
        get_canonical_chain(self.node_ctx.block_tree_guard.clone())
            .await
            .unwrap()
            .0
            .iter()
            .find(|e| e.height() == height)
            .and_then(|e| {
                self.node_ctx
                    .block_tree_guard
                    .read()
                    .get_block(&e.block_hash())
                    .cloned()
            })
            .ok_or_else(|| eyre::eyre!("Block at height {} not found", height))
    }

    pub async fn get_blocks(
        &self,
        start_height: u64,
        end_height: u64,
    ) -> eyre::Result<Vec<IrysBlockHeader>> {
        let mut blocks = Vec::new();
        for height in start_height..=end_height {
            blocks.push(self.get_block_by_height(height).await?);
        }
        Ok(blocks)
    }

    pub fn gossip_block_to_peers(&self, block_header: &Arc<IrysBlockHeader>) -> eyre::Result<()> {
        self.node_ctx
            .service_senders
            .gossip_broadcast
            .send_traced(GossipBroadcastMessageV2::from(Arc::clone(block_header)))?;

        Ok(())
    }

    pub fn gossip_eth_block_to_peers(
        &self,
        block: &reth::primitives::SealedBlock<reth_ethereum_primitives::Block>,
    ) -> eyre::Result<()> {
        self.node_ctx
            .service_senders
            .gossip_broadcast
            .send_traced(GossipBroadcastMessageV2::from((block).clone()))?;

        Ok(())
    }

    /// reads block header from database
    pub fn get_block_by_hash_on_chain(
        &self,
        hash: &H256,
        include_chunk: bool,
    ) -> eyre::Result<IrysBlockHeader> {
        match &self
            .node_ctx
            .db
            .view_eyre(|tx| irys_database::block_header_by_hash(tx, hash, include_chunk))?
        {
            Some(db_irys_block) => Ok(db_irys_block.clone()),
            None => Err(eyre::eyre!("Block with hash {} not found", hash)),
        }
    }

    /// get block from block tree guard
    pub fn get_block_by_hash(&self, hash: &H256) -> eyre::Result<IrysBlockHeader> {
        self.node_ctx
            .block_tree_guard
            .read()
            .get_block(hash)
            .cloned()
            .ok_or_else(|| eyre::eyre!("Block with hash {} not found", hash))
    }

    #[diag_slow(state = "stop".to_string())]
    pub async fn stop(self) -> IrysNodeTest<()> {
        let pre_stop_state = self.diag_wait_state().await;
        info!("Stopping node with state: {}", pre_stop_state);
        let consensus_db = Arc::clone(self.node_ctx.db.consensus());
        let cache_db = Arc::clone(self.node_ctx.db.cache());
        // Internal timeouts in stop() now handle hung subsystems, so no outer timeout needed.
        self.node_ctx
            .stop(irys_types::ShutdownReason::ServiceCompleted("test".into()))
            .await;
        info!("Node subsystem stop completed");
        // Drain DB refs here after runtime teardown because this wrapper owns the
        // remaining test runtime tasks that may still hold DatabaseProvider clones.
        if let Some(rt) = self.runtime.into_inner() {
            info!("Stopping dedicated test runtime");
            tokio::task::spawn_blocking(move || drop(rt))
                .await
                .expect("runtime shutdown should not panic");
            info!("Dedicated test runtime stopped");
        }
        debug!(
            consensus_refs = Arc::strong_count(&consensus_db),
            cache_refs = Arc::strong_count(&cache_db),
            "Waiting for DB references to drain"
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        while Arc::strong_count(&consensus_db) > 1 || Arc::strong_count(&cache_db) > 1 {
            if Instant::now() > deadline {
                warn!(
                    consensus_refs = Arc::strong_count(&consensus_db),
                    cache_refs = Arc::strong_count(&cache_db),
                    "DB still has outstanding references after 5s, proceeding"
                );
                break;
            }
            sleep(Duration::from_millis(10)).await;
        }
        info!(
            consensus_refs = Arc::strong_count(&consensus_db),
            cache_refs = Arc::strong_count(&cache_db),
            "Node test stop completed"
        );
        let cfg = self.cfg;
        IrysNodeTest {
            node_ctx: (),
            cfg,
            temp_dir: self.temp_dir,
            name: self.name,
            restart_http_ports: self.restart_http_ports,
            restart_gossip_ports: self.restart_gossip_ports,
            restart_reth_ports: self.restart_reth_ports,
            runtime: RuntimeGuard::none(),
            time_mode_override: self.time_mode_override,
            held_listeners: self.held_listeners,
        }
    }

    /// Sends only the Irys block header directly to a specific peer, bypassing gossip.
    ///
    /// Important:
    /// - This does NOT transfer:
    ///   - Any data chunks for those transactions
    ///   - The EVM execution payload for this block
    /// - In contrast, `send_full_block`:
    ///   - Optionally transfers chunks (when the peer has full ingress-proof validation enabled)
    ///   - Pushes the EVM execution payload into the peer's cache before delivering the header
    ///
    /// When to use:
    /// - Prefer `send_block_to_peer` when you only need to deliver the header and do not require
    ///   proof/chunk verification during validation (e.g., full ingress-proof validation is disabled),
    ///   or when the receiver already has all required chunks/payloads.
    /// - If `enable_full_ingress_proof_validation` is true on the receiving node and the block's
    ///   Publish ledger contains transactions with proofs, use `send_full_block` (or pre-ingest chunks)
    ///   so validation can verify proofs against actual chunk bytes.
    ///
    /// Execution payload note:
    /// - `send_full_block` requires that the sender has the EVM execution payload available locally
    ///   (otherwise it will panic). For blocks produced "without gossip," prefer:
    ///   - Using `send_block_to_peer` for the header; and, if needed,
    ///   - Pushing the EVM payload to the peer separately (e.g., gossiping the EVM block) before
    ///     attempting a full transfer.
    pub async fn send_block_to_peer(
        &self,
        peer: &Self,
        sealed_block: Arc<SealedBlock>,
    ) -> eyre::Result<()> {
        match BlockDiscoveryFacadeImpl::new(peer.node_ctx.service_senders.block_discovery.clone())
            .handle_block(Arc::clone(&sealed_block), false)
            .await
        {
            Ok(_) => Ok(()),
            Err(res) => {
                tracing::error!(
                    "Sent block to peer. Block {:?} ({}) failed pre-validation: {:?}",
                    &sealed_block.header().block_hash.0,
                    &sealed_block.header().height,
                    res
                );
                Err(eyre!(
                    "Sent block to peer. Block {:?} ({}) failed pre-validation: {:?}",
                    &sealed_block.header().block_hash.0,
                    &sealed_block.header().height,
                    res
                ))
            }
        }
    }

    /// Sends a full block to the provided peer bypassing the gossip network.
    ///
    /// This method is useful in tests where gossip is disabled. It delivers all
    /// transaction headers contained in the block as well as the block header and execution payload
    /// itself directly to the peer's actors/services.
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn send_full_block(
        &self,
        peer: &Self,
        irys_block_header: &IrysBlockHeader,
        eth_payload: EthBuiltPayload,
        block_transactions: BlockTransactions,
    ) -> eyre::Result<()> {
        // Ingest data txs into peer's mempool
        for (ledger, txs) in block_transactions.data_txs.iter() {
            for tx_header in txs {
                let (tx, rx) = tokio::sync::oneshot::channel();
                peer.node_ctx
                    .service_senders
                    .mempool
                    .send_traced(MempoolServiceMessage::IngestDataTxFromGossip(
                        tx_header.clone(),
                        tx,
                    ))
                    .map_err(|_| eyre::eyre!("failed to send mempool message"))?;
                // Ignore possible ingestion errors in tests
                let _ = rx.await?;

                // Before sending the header, only transfer chunks if full validation is enabled
                // and this is the Publish ledger
                if *ledger == DataLedger::Publish
                    && peer
                        .node_ctx
                        .config
                        .node_config
                        .consensus_config()
                        .enable_full_ingress_proof_validation
                {
                    // Transfer chunks for this tx to the peer so block validation can verify proofs
                    let chunk_size = self
                        .node_ctx
                        .config
                        .node_config
                        .consensus_config()
                        .chunk_size;
                    let expected_chunks = tx_header.data_size.div_ceil(chunk_size);
                    for i in 0..expected_chunks {
                        // Read chunk directly from sender's DB cache by data_commitment + tx-relative offset
                        let tx_chunk_offset = irys_types::TxChunkOffset::from(i as u32);
                        let cached = self.node_ctx.db.view_cache_eyre(|tx| {
                            irys_database::cached_chunk_by_chunk_offset(
                                tx,
                                tx_header
                                    .data_commitment(&self.node_ctx.config.data_tree_geometry()),
                                tx_chunk_offset,
                            )
                        })?;
                        if let Some((_meta, cached_chunk)) = cached
                            && let Some(bytes) = cached_chunk.chunk
                        {
                            let unpacked = irys_types::UnpackedChunk {
                                data_root: tx_header.data_root,
                                data_size: tx_header.data_size,
                                data_path: irys_types::Base64(cached_chunk.data_path.0.clone()),
                                bytes,
                                tx_offset: tx_chunk_offset,
                            };
                            let verify_data_commitment = unpacked
                                .data_commitment(&peer.node_ctx.config.data_tree_geometry());
                            let verify_tx_offset = unpacked.tx_offset;

                            let (ctx, crx) = tokio::sync::oneshot::channel();
                            peer.node_ctx
                                .service_senders
                                .chunk_ingress
                                .send_traced(irys_actors::ChunkIngressMessage::IngestChunk(
                                    unpacked,
                                    Some(ctx),
                                    None,
                                    irys_actors::ChunkIngressSource::Sent,
                                ))
                                .expect("failed to send chunk to chunk_ingress");
                            crx.await
                                .expect("chunk_ingress oneshot dropped")
                                .expect("chunk ingress failed");

                            // Verify the chunk is present on the peer DB (small retry loop)
                            {
                                let mut attempts = 0_usize;
                                loop {
                                    let got = peer.node_ctx.db.view_cache_eyre(|tx| {
                                        irys_database::cached_chunk_by_chunk_offset(
                                            tx,
                                            verify_data_commitment,
                                            verify_tx_offset,
                                        )
                                    })?;
                                    if got.is_some() || attempts >= 5 {
                                        break;
                                    }
                                    attempts += 1;
                                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Ingest commitment txs into peer's mempool
        for commitment_tx in block_transactions.get_ledger_system_txs(SystemLedger::Commitment) {
            tracing::error!("{}", commitment_tx.id());

            let (tx, rx) = tokio::sync::oneshot::channel();
            peer.node_ctx
                .service_senders
                .mempool
                .send_traced(MempoolServiceMessage::IngestCommitmentTxFromGossip(
                    commitment_tx.clone(),
                    tx,
                ))
                .map_err(|_| eyre::eyre!("failed to send mempool message"))?;
            if let Err(e) = rx.await {
                tracing::error!(
                    "Error sending message IngestCommitmentTxFromGossip to mempool: {e:?}"
                );
            }
        }

        // IMPORTANT: Add execution payload to cache BEFORE sending block header
        // This prevents a race condition where validation starts before the payload is available
        peer.node_ctx
            .block_pool
            .add_execution_payload_to_cache(eth_payload.block().clone())
            .await
            .expect("payload body matches its header");

        let sealed_block = build_sealed_block(irys_block_header.clone(), &block_transactions)?;

        // Deliver block header (this triggers validation)
        BlockDiscoveryFacadeImpl::new(peer.node_ctx.service_senders.block_discovery.clone())
            .handle_block(sealed_block, false)
            .await
            .map_err(|e| eyre::eyre!("{e:?}"))?;

        Ok(())
    }

    pub async fn post_data_tx_without_gossip(
        &self,
        anchor: H256,
        data: Vec<u8>,
        signer: &IrysSigner,
    ) -> DataTransaction {
        self.with_gossip_disabled(self.post_data_tx(anchor, data, signer))
            .await
    }

    pub async fn post_data_tx(
        &self,
        anchor: H256,
        data: Vec<u8>,
        signer: &IrysSigner,
    ) -> DataTransaction {
        // Get data size before moving data
        let data_size = data.len() as u64;

        // Query the price endpoint to get required fees
        let price_info = self
            .get_data_price(DataLedger::Publish, data_size)
            .await
            .expect("Failed to get price");

        let tx = signer
            .create_publish_transaction(
                data,
                anchor,
                price_info.perm_fee.into(),
                price_info.term_fee.into(),
            )
            .expect("Expect to create a storage transaction from the data");
        let tx = signer
            .sign_transaction(tx)
            .expect("to sign the storage transaction");

        let client = reqwest::Client::new();
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        let url = format!("{}/v1/tx", api_uri);
        let response = client
            .post(&url)
            .json(&tx.header)
            .send()
            .await
            .expect("client post failed");

        let status = response.status();
        if status != 200 {
            // Read the response body
            let body_str = response
                .text()
                .await
                .unwrap_or_else(|_| String::from("<failed to read body>"));

            panic!(
                "Response status: {} - {}\nRequest Body: {}",
                status,
                body_str,
                serde_json::to_string_pretty(&tx.header).unwrap(),
            );
        } else {
            info!(
                "Response status: {}\n{}",
                status,
                serde_json::to_string_pretty(&tx).unwrap()
            );
        }
        tx
    }

    pub async fn post_data_tx_raw(&self, tx: &DataTransactionHeader) {
        let client = reqwest::Client::new();
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        let url = format!("{}/v1/tx", api_uri);
        let response = client
            .post(&url)
            .json(&tx)
            .send()
            .await
            .expect("client post failed");

        let status = response.status();
        if status != 200 {
            // Read the response body
            let body_str = response
                .text()
                .await
                .unwrap_or_else(|_| String::from("<failed to read body>"));

            panic!(
                "Response status: {} - {}\nRequest Body: {}",
                status,
                body_str,
                serde_json::to_string_pretty(&tx).unwrap(),
            );
        } else {
            info!(
                "Response status: {}\n{}",
                status,
                serde_json::to_string_pretty(&tx).unwrap()
            );
        }
    }

    pub async fn post_chunk_32b_with_status(
        &self,
        tx: &DataTransaction,
        chunk_index: usize,
        chunks: &[[u8; 32]],
    ) -> (reqwest::StatusCode, String) {
        let chunk = UnpackedChunk {
            data_root: tx.header.data_root,
            data_size: tx.header.data_size,
            data_path: tx
                .chunk_proof(TxChunkOffset::from(u32::try_from(chunk_index).unwrap()))
                .unwrap(),
            bytes: Base64(chunks[chunk_index].to_vec()),
            tx_offset: TxChunkOffset::from(chunk_index as u32),
        };

        let client = reqwest::Client::new();
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        let url = format!("{}/v1/chunk", api_uri);
        let response = client
            .post(&url)
            .json(&chunk)
            .send()
            .await
            .expect("client post failed");

        (response.status(), response.text().await.unwrap())
    }

    pub async fn post_chunk_32b(
        &self,
        tx: &DataTransaction,
        chunk_index: usize,
        chunks: &[[u8; 32]],
    ) {
        let (status, _body) = self
            .post_chunk_32b_with_status(tx, chunk_index, chunks)
            .await;

        debug!("chunk_index: {:?}", chunk_index);
        assert_eq!(status, reqwest::StatusCode::OK);
        let offset = TxChunkOffset::from(u32::try_from(chunk_index).expect("chunk index fits u32"));
        self.wait_until_chunk_accepted(tx.header.data_root, tx.header.data_size, offset, 10)
            .await
            .expect("chunk accepted after POST /v1/chunk 200");
    }

    pub async fn wait_until_chunk_accepted(
        &self,
        data_root: irys_types::DataRoot,
        data_size: u64,
        tx_offset: TxChunkOffset,
        timeout_secs: usize,
    ) -> eyre::Result<()> {
        let data_commitment = irys_types::data_tree::data_commitment(
            &self.node_ctx.config.data_tree_geometry(),
            data_root,
            data_size,
        );
        let timeout_secs = coverage_adjusted_timeout(timeout_secs);
        let delay = Duration::from_millis(50);
        let max_attempts = timeout_secs.saturating_mul(20);
        for _ in 0..max_attempts {
            if self
                .node_ctx
                .chunk_ingress_state
                .pending_contains(data_commitment, tx_offset)
                .await
            {
                return Ok(());
            }
            let cached = self.node_ctx.db.view_cache_eyre(|tx| {
                cached_chunk_by_chunk_offset(tx, data_commitment, tx_offset)
            })?;
            if cached.is_some() {
                return Ok(());
            }
            for ledger in [DataLedger::Publish, DataLedger::Submit] {
                if self
                    .node_ctx
                    .chunk_provider
                    .get_chunk_by_commitment(ledger, data_commitment, tx_offset)?
                    .is_some()
                {
                    return Ok(());
                }
            }
            tokio::time::sleep(delay).await;
        }
        Err(eyre!(
            "timed out after {timeout_secs}s waiting for chunk data_root={data_root} offset={tx_offset} to be cached, packed, or parked"
        ))
    }

    pub async fn wait_for_http_chunk_idle(&self, timeout_secs: usize) -> eyre::Result<()> {
        let timeout_secs = coverage_adjusted_timeout(timeout_secs);
        let delay = Duration::from_millis(50);
        let max_attempts = timeout_secs.saturating_mul(20);
        let admission_max = self.node_ctx.config.mempool.max_http_chunk_admission;
        let waiters_max = self.node_ctx.config.mempool.max_http_chunk_waiters;
        for _ in 0..max_attempts {
            if self.node_ctx.http_chunk_admission.available_permits() == admission_max
                && self.node_ctx.http_chunk_waiters.available_permits() == waiters_max
            {
                return Ok(());
            }
            tokio::time::sleep(delay).await;
        }
        Err(eyre!(
            "timed out after {timeout_secs}s waiting for HTTP chunk admission to go idle (admission available={} waiters available={} of {admission_max}/{waiters_max})",
            self.node_ctx.http_chunk_admission.available_permits(),
            self.node_ctx.http_chunk_waiters.available_permits(),
        ))
    }

    pub async fn get_chunk(
        &self,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
    ) -> Option<PackedChunk> {
        let client = reqwest::Client::new();
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        let url = format!(
            "{}/v1/chunk/ledger/{}/{}",
            api_uri, ledger as usize, chunk_offset
        );

        let response = client.get(&url).send().await;
        info!("{:#?}", response);

        if let Ok(resp) = response {
            // Only attempt to parse JSON if we got a successful HTTP status
            if resp.status().is_success()
                && let Ok(packed_chunk) = resp.json::<PackedChunk>().await
            {
                return Some(packed_chunk);
            }
        }
        None
    }

    pub async fn wait_for_chunk_in_storage(
        &self,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
        max_seconds: usize,
    ) -> eyre::Result<PackedChunk> {
        let max_seconds = coverage_adjusted_timeout(max_seconds);
        for _attempt in 1..=max_seconds {
            if let Some(chunk) = self.get_chunk(ledger, chunk_offset).await {
                return Ok(chunk);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        Err(eyre::eyre!(
            "Chunk not found in storage after {}s: {} ledger chunk_offset: {}",
            max_seconds,
            ledger,
            chunk_offset,
        ))
    }

    pub async fn wait_for_chunk_http(
        &self,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
        timeout_secs: usize,
    ) -> eyre::Result<PackedChunk> {
        self.wait_for_chunk_in_storage(ledger, chunk_offset, timeout_secs)
            .await
    }

    pub async fn verify_migrated_chunk_32b(
        &self,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
        expected_bytes: &[u8; 32],
        expected_data_size: u64,
    ) {
        let packed_chunk = self
            .wait_for_chunk_in_storage(ledger, chunk_offset, 10)
            .await
            .unwrap_or_else(|e| {
                panic!(
                    "Chunk not found after 10s! {} ledger chunk_offset: {}: {e}",
                    ledger, chunk_offset
                )
            });

        let unpacked_chunk = unpack(
            &packed_chunk,
            self.node_ctx.config.consensus.chunk_size as usize,
            self.node_ctx.config.consensus.chain_id,
        )
        .expect("stored chunk fits the entropy buffer");
        if unpacked_chunk.bytes.0 != expected_bytes {
            println!(
                "ledger_chunk_offset: {}\nfound: {:?}\nexpected: {:?}",
                chunk_offset, unpacked_chunk.bytes.0, expected_bytes
            )
        }
        assert_eq!(unpacked_chunk.bytes.0, expected_bytes);

        assert_eq!(unpacked_chunk.data_size, expected_data_size);
    }

    pub async fn verify_chunk_not_present(
        &self,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
    ) {
        assert!(
            self.get_chunk(ledger, chunk_offset).await.is_none(),
            "Expected no chunk at {} ledger chunk_offset: {}, but found one",
            ledger,
            chunk_offset
        );
    }

    pub fn get_api_client(&self) -> IrysApiClient {
        IrysApiClient::new(self.node_ctx.config.node_config.max_peer_response_bytes)
    }

    pub fn get_gossip_client(&self) -> GossipClient {
        GossipClient::new(
            Duration::from_secs(5),
            self.node_ctx.config.node_config.miner_address(),
            self.node_ctx.config.peer_id(),
            &self.node_ctx.config.consensus,
            tokio::runtime::Handle::current(),
            self.node_ctx.config.node_config.max_peer_response_bytes,
        )
    }

    pub fn get_peer_addr(&self) -> SocketAddr {
        self.node_ctx.config.node_config.peer_address().api
    }

    pub fn get_gossip_addr(&self) -> SocketAddr {
        self.node_ctx.config.node_config.peer_address().gossip
    }

    // Build a signed HandshakeRequest describing this node (V1 version for compatibility)
    pub fn build_handshake_request(&self) -> HandshakeRequest {
        let mut handshake = HandshakeRequest {
            chain_id: self.node_ctx.config.consensus.chain_id,
            address: self.node_ctx.config.node_config.peer_address(),
            mining_address: self.node_ctx.config.node_config.reward_address,
            ..HandshakeRequest::default()
        };
        self.node_ctx
            .config
            .irys_signer()
            .sign_p2p_handshake_v1(&mut handshake)
            .expect("sign p2p handshake");
        handshake
    }

    // Build a signed HandshakeRequestV2 describing this node
    pub fn build_handshake_request_v2(&self) -> HandshakeRequestV2 {
        let mut handshake = HandshakeRequestV2 {
            chain_id: self.node_ctx.config.consensus.chain_id,
            address: self.node_ctx.config.node_config.peer_address(),
            mining_address: self.node_ctx.config.node_config.reward_address,
            peer_id: self.node_ctx.config.peer_id(),
            consensus_config_hash: self.node_ctx.config.consensus.keccak256_hash(),
            ..HandshakeRequestV2::default()
        };
        self.node_ctx
            .config
            .irys_signer()
            .sign_p2p_handshake_v2(&mut handshake)
            .expect("sign p2p handshake v2");
        handshake
    }

    // Announce this node to another node via gossip handshake
    pub async fn announce_to(&self, dst: &Self) -> eyre::Result<()> {
        let protocol_version = ProtocolVersion::current();
        match protocol_version {
            ProtocolVersion::V1 => {
                let vr = self.build_handshake_request();
                self.get_gossip_client()
                    .post_handshake_v1(dst.get_gossip_addr(), vr)
                    .await?;
            }
            ProtocolVersion::V2 => {
                let vr = self.build_handshake_request_v2();
                self.get_gossip_client()
                    .post_handshake_v2(dst.get_gossip_addr(), vr)
                    .await?;
            }
        }
        Ok(())
    }

    // Announce both ways between two nodes
    pub async fn announce_between(a: &Self, b: &Self) -> eyre::Result<()> {
        a.announce_to(b).await?;
        b.announce_to(a).await?;
        Ok(())
    }

    // Announce full mesh among a list of nodes
    pub async fn announce_mesh(nodes: &[&Self]) -> eyre::Result<()> {
        for i in 0..nodes.len() {
            for j in (i + 1)..nodes.len() {
                Self::announce_between(nodes[i], nodes[j]).await?;
            }
        }
        Ok(())
    }

    // Wait until this node's peer list includes the target peer address
    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn wait_until_sees_peer(
        &self,
        target: &PeerAddress,
        max_attempts: usize,
    ) -> eyre::Result<()> {
        let max_attempts = coverage_adjusted_timeout(max_attempts);
        for _ in 0..max_attempts {
            tokio::time::sleep(Duration::from_millis(100)).await;

            let client = reqwest::Client::new();
            let api_uri = self.node_ctx.config.node_config.local_api_url();
            let url = format!("{}/v1/peer-list", api_uri);

            if let Ok(resp) = client.get(&url).send().await
                && let Ok(list) = resp.json::<Vec<PeerAddress>>().await
                && list.contains(target)
            {
                return Ok(());
            }
        }
        eyre::bail!(
            "peer {:?} not visible after {} attempts",
            target,
            max_attempts
        )
    }

    pub async fn upload_chunks(&self, tx: &DataTransaction) -> eyre::Result<()> {
        let client = self.get_api_client();
        client.upload_chunks(self.get_peer_addr(), tx).await
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn post_commitment_tx(
        &self,
        commitment_tx: &CommitmentTransaction,
    ) -> eyre::Result<()> {
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        self.post_commitment_tx_request(&api_uri, commitment_tx)
            .await
    }

    /// Helper to post an UpdateRewardAddress commitment transaction.
    pub async fn post_update_reward_address(
        &self,
        signer: &IrysSigner,
        new_reward_address: IrysAddress,
    ) -> eyre::Result<CommitmentTransaction> {
        self.post_update_reward_address_with_fee(
            signer,
            new_reward_address,
            self.node_ctx.config.consensus.mempool.commitment_fee,
        )
        .await
    }

    /// Helper to post an UpdateRewardAddress commitment transaction with a custom fee.
    pub async fn post_update_reward_address_with_fee(
        &self,
        signer: &IrysSigner,
        new_reward_address: IrysAddress,
        fee: u64,
    ) -> eyre::Result<CommitmentTransaction> {
        let consensus = &self.node_ctx.config.consensus;
        let anchor = self.get_anchor().await.expect("anchor should be available");

        let mut update_tx = CommitmentTransaction::V2(CommitmentV2WithMetadata {
            tx: CommitmentTransactionV2 {
                commitment_type: CommitmentTypeV2::UpdateRewardAddress { new_reward_address },
                anchor,
                fee,
                value: U256::zero(),
                ..CommitmentTransactionV2::new(consensus)
            },
            metadata: Default::default(),
        });

        signer.sign_commitment(&mut update_tx)?;
        tracing::info!("Generated update_reward_address_tx.id: {}", update_tx.id());

        self.post_commitment_tx(&update_tx).await?;

        Ok(update_tx)
    }

    pub async fn get_stake_price(&self) -> eyre::Result<CommitmentPriceInfo> {
        let client = reqwest::Client::new();
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        let url = format!("{}/v1/price/commitment/stake", api_uri);

        let response = client
            .get(&url)
            .send()
            .await
            .map_err(|e| eyre::eyre!("Failed to get stake price: {}", e))?;

        let price_info: CommitmentPriceInfo = response
            .json()
            .await
            .map_err(|e| eyre::eyre!("Failed to parse stake price response: {}", e))?;

        Ok(price_info)
    }

    pub async fn get_pledge_price(
        &self,
        user_address: IrysAddress,
    ) -> eyre::Result<CommitmentPriceInfo> {
        let client = reqwest::Client::new();
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        let url = format!("{}/v1/price/commitment/pledge/{}", api_uri, user_address);

        let response = client
            .get(&url)
            .send()
            .await
            .map_err(|e| eyre::eyre!("Failed to get pledge price: {}", e))?;

        let price_info: CommitmentPriceInfo = response
            .json()
            .await
            .map_err(|e| eyre::eyre!("Failed to parse pledge price response: {}", e))?;

        Ok(price_info)
    }

    pub async fn ingest_ingress_proof(&self, ingress_proof: IngressProof) -> eyre::Result<bool> {
        let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        self.node_ctx.service_senders.chunk_ingress.send_traced(
            irys_actors::ChunkIngressMessage::IngestIngressProof(ingress_proof, oneshot_tx),
        )?;

        Ok(oneshot_rx.await??)
    }

    pub async fn post_commitment_tx_raw_without_gossip(
        &self,
        commitment_tx: &CommitmentTransaction,
    ) -> eyre::Result<()> {
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        self.with_gossip_disabled(self.post_commitment_tx_request(&api_uri, commitment_tx))
            .await
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn ingest_data_tx(&self, data_tx: DataTransactionHeader) -> Result<(), AddTxError> {
        let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        let result = self.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::IngestDataTxFromApi(data_tx, oneshot_tx),
        );
        if let Err(e) = result {
            tracing::error!("channel closed, unable to send to mempool: {:?}", e);
        }

        match oneshot_rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(tx_error)) => Err(AddTxError::TxIngress(tx_error)),
            Err(e) => Err(AddTxError::Mailbox(e)),
        }
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn ingest_commitment_tx(
        &self,
        commitment_tx: CommitmentTransaction,
    ) -> Result<(), AddTxError> {
        let (oneshot_tx, oneshot_rx) = tokio::sync::oneshot::channel();
        let result = self.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::IngestCommitmentTxFromApi(commitment_tx, oneshot_tx),
        );
        if let Err(e) = result {
            tracing::error!("channel closed, unable to send to mempool: {:?}", e);
        }

        match oneshot_rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(tx_error)) => Err(AddTxError::TxIngress(tx_error)),
            Err(e) => Err(AddTxError::Mailbox(e)),
        }
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn post_pledge_commitment(
        &self,
        anchor: Option<H256>,
    ) -> eyre::Result<CommitmentTransaction> {
        self.post_pledge_commitment_signed_by(&self.cfg.signer(), anchor)
            .await
    }

    /// Posts a pledge signed by `signer` (not necessarily this node's miner) to
    /// this node's API. Gossip follows the node's current gossip setting.
    pub async fn post_pledge_commitment_signed_by(
        &self,
        signer: &IrysSigner,
        anchor: Option<H256>,
    ) -> eyre::Result<CommitmentTransaction> {
        let config = &self.node_ctx.config.consensus;
        let anchor = match anchor {
            Some(anchor) => anchor,
            None => self.get_anchor().await?,
        };
        let mut pledge_tx = CommitmentTransaction::new_pledge(
            config,
            anchor,
            self.node_ctx.mempool_pledge_provider.as_ref(),
            signer.address(),
        )
        .await;

        signer.sign_commitment(&mut pledge_tx).unwrap();
        info!("Generated pledge_tx.id: {}", pledge_tx.id());

        // Submit pledge commitment via API
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        self.post_commitment_tx_request(&api_uri, &pledge_tx)
            .await?;

        Ok(pledge_tx)
    }

    pub async fn post_pledge_commitment_with_signer(
        &self,
        signer: &IrysSigner,
    ) -> CommitmentTransaction {
        let consensus = &self.node_ctx.config.consensus;
        let anchor = self
            .get_anchor()
            .await
            .expect("failed to get anchor for pledge commitment");

        let mut pledge_tx = CommitmentTransaction::new_pledge(
            consensus,
            anchor,
            self.node_ctx.mempool_pledge_provider.as_ref(),
            signer.address(),
        )
        .await;
        signer.sign_commitment(&mut pledge_tx).unwrap();
        info!("Generated pledge_tx.id: {}", pledge_tx.id());

        // Submit pledge commitment via API
        self.post_commitment_tx(&pledge_tx)
            .await
            .expect("posted commitment tx");

        pledge_tx
    }

    pub async fn post_pledge_commitment_without_gossip(
        &self,
        anchor: Option<H256>,
    ) -> eyre::Result<CommitmentTransaction> {
        self.with_gossip_disabled(self.post_pledge_commitment(anchor))
            .await
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn get_anchor(&self) -> eyre::Result<H256> {
        self.get_api_client().get_anchor(self.get_peer_addr()).await
    }

    #[diag_slow(state = self.diag_wait_state().await)]
    pub async fn post_stake_commitment(
        &self,
        anchor: Option<H256>,
    ) -> eyre::Result<CommitmentTransaction> {
        self.post_stake_commitment_signed_by(&self.cfg.signer(), anchor)
            .await
    }

    /// Posts a stake signed by `signer` (not necessarily this node's miner) to
    /// this node's API. Gossip follows the node's current gossip setting.
    pub async fn post_stake_commitment_signed_by(
        &self,
        signer: &IrysSigner,
        anchor: Option<H256>,
    ) -> eyre::Result<CommitmentTransaction> {
        let config = &self.node_ctx.config.consensus;
        let anchor = match anchor {
            Some(anchor) => anchor,
            None => self.get_anchor().await?,
        };
        let mut stake_tx = CommitmentTransaction::new_stake(config, anchor);
        signer.sign_commitment(&mut stake_tx).unwrap();
        info!("Generated stake_tx.id: {}", stake_tx.id());

        // Submit stake commitment via public API
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        self.post_commitment_tx_request(&api_uri, &stake_tx)
            .await
            .expect("posted commitment tx");

        Ok(stake_tx)
    }

    pub async fn post_stake_commitment_with_signer(
        &self,
        signer: &IrysSigner,
    ) -> eyre::Result<CommitmentTransaction> {
        let config = &self.node_ctx.config.consensus;
        let anchor = self.get_anchor().await?;
        let mut stake_tx = CommitmentTransaction::new_stake(config, anchor);
        signer.sign_commitment(&mut stake_tx).unwrap();
        info!("Generated stake_tx.id: {}", stake_tx.id());

        // Submit stake commitment via public API
        let api_uri = self.node_ctx.config.node_config.local_api_url();
        self.post_commitment_tx_request(&api_uri, &stake_tx)
            .await
            .expect("posted commitment tx");

        Ok(stake_tx)
    }

    pub async fn post_stake_commitment_without_gossip(
        &self,
        anchor: Option<H256>,
    ) -> eyre::Result<CommitmentTransaction> {
        self.with_gossip_disabled(self.post_stake_commitment(anchor))
            .await
    }

    pub fn get_partition_assignments(
        &self,
        miner_address: IrysAddress,
    ) -> Vec<PartitionAssignment> {
        let epoch_snapshot = self
            .node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot();

        epoch_snapshot.get_partition_assignments(miner_address)
    }

    async fn post_commitment_tx_request(
        &self,
        api_uri: &str,
        commitment_tx: &CommitmentTransaction,
    ) -> eyre::Result<()> {
        info!("Posting Commitment TX: {}", commitment_tx.id());

        let client = reqwest::Client::new();
        let url = format!("{}/v1/commitment-tx", api_uri);
        let result = client.post(&url).json(commitment_tx).send().await;

        let response = match result {
            Ok(r) => r,
            Err(e) => {
                error!("Failed to post commitment transaction: {e}");
                return Err(eyre::eyre!(
                    "Failed to post commitment transaction {}: {e}",
                    &commitment_tx.id()
                ));
            }
        };

        let status = response.status();
        if status != 200 {
            // Read the response body for logging
            let body_str = match response.text().await {
                Ok(text) => text,
                Err(e) => {
                    error!("Failed to read error response body: {e}");
                    String::new()
                }
            };

            error!(
                "Response status: {} - {}\nRequest Body: {}",
                status,
                body_str,
                serde_json::to_string_pretty(&commitment_tx).unwrap(),
            );
            Err(eyre::eyre!(
                "Posted commitment transaction {} but got HTTP response code: {:?}",
                &commitment_tx.id(),
                status
            ))
        } else {
            info!(
                "Response status: {}\n{}",
                status,
                serde_json::to_string_pretty(&commitment_tx).unwrap()
            );
            Ok(())
        }
    }

    // disconnect all Reth peers from network
    // return Vec<PeerInfo>> as it was prior to disconnect
    pub async fn disconnect_all_reth_peers(&self) -> eyre::Result<Vec<PeerInfo>> {
        let ctx = self.node_ctx.reth_node_adapter.clone();

        let all_peers_prior = ctx.network.get_all_peers().await?;
        for peer in all_peers_prior.iter() {
            ctx.network.disconnect_peer(peer.remote_id);
        }

        while !ctx.network.get_all_peers().await?.is_empty() {
            sleep(Duration::from_millis(100)).await;
        }

        let all_peers_after = ctx.network.get_all_peers().await?;
        assert!(
            all_peers_after.is_empty(),
            "the peer should be completely disconnected",
        );

        Ok(all_peers_prior)
    }

    // Reconnect Reth peers passed to fn
    pub fn reconnect_all_reth_peers(&self, peers: &Vec<PeerInfo>) {
        for peer in peers {
            self.node_ctx
                .reth_node_adapter
                .network
                .connect_peer(peer.remote_id, peer.remote_addr);
        }
    }

    // enable node to gossip until disabled
    pub fn gossip_enable(&self) {
        self.ensure_vdf_running_for_sync("gossip_enable");
        self.node_ctx.sync_state.set_gossip_reception_enabled(true);
        self.node_ctx.sync_state.set_gossip_broadcast_enabled(true);
    }

    // disable node ability to gossip until enabled
    pub fn gossip_disable(&self) {
        self.node_ctx.sync_state.set_gossip_reception_enabled(false);
        self.node_ctx.sync_state.set_gossip_broadcast_enabled(false);
    }

    /// Execute the provided future with gossip temporarily disabled.
    async fn with_gossip_disabled<F>(&self, fut: F) -> F::Output
    where
        F: std::future::Future,
    {
        // save state so we can set back to it
        let was_broadcast_enabled = self.node_ctx.sync_state.is_gossip_broadcast_enabled();
        let was_reception_enabled = self.node_ctx.sync_state.is_gossip_reception_enabled();

        self.gossip_disable();
        let res = fut.await;

        // return to original state
        self.node_ctx
            .sync_state
            .set_gossip_broadcast_enabled(was_broadcast_enabled);
        self.node_ctx
            .sync_state
            .set_gossip_reception_enabled(was_reception_enabled);

        res
    }

    /// Get the full canonical chain as BlockTreeEntry items
    pub fn get_canonical_chain(&self) -> Vec<BlockTreeEntry> {
        self.node_ctx
            .block_tree_guard
            .read()
            .get_canonical_chain()
            .0
    }

    /// Get the EMA snapshot for a given block hash
    pub fn get_ema_snapshot(&self, block_hash: &H256) -> Option<Arc<EmaSnapshot>> {
        self.node_ctx
            .block_tree_guard
            .read()
            .get_ema_snapshot(block_hash)
    }

    pub fn get_canonical_epoch_snapshot(&self) -> Arc<EpochSnapshot> {
        self.node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot()
    }

    /// Mine blocks until a condition is met
    #[tracing::instrument(level = "trace", skip_all)]
    pub async fn mine_until_condition<F>(
        &self,
        mut condition: F,
        blocks_per_batch: usize,
        max_blocks: usize,
        max_seconds: usize,
    ) -> eyre::Result<usize>
    where
        F: FnMut(&[IrysBlockHeader]) -> bool,
    {
        let mut total_blocks_mined = 0;

        while total_blocks_mined < max_blocks {
            // Mine a batch of blocks
            self.mine_blocks(blocks_per_batch).await?;
            total_blocks_mined += blocks_per_batch;

            // Wait for blocks to be indexed
            self.wait_until_height(total_blocks_mined as u64, max_seconds)
                .await?;

            // Get all blocks mined so far
            let blocks = self.get_blocks(0, total_blocks_mined as u64).await?;

            // Check if condition is met
            if condition(&blocks) {
                return Ok(total_blocks_mined);
            }
        }

        Err(eyre::eyre!(
            "Condition not met after mining {} blocks",
            total_blocks_mined
        ))
    }

    /// Get all blocks that contain VDF resets
    pub async fn get_blocks_with_vdf_resets(
        &self,
        start_height: u64,
        end_height: u64,
    ) -> eyre::Result<Vec<IrysBlockHeader>> {
        let blocks = self.get_blocks(start_height, end_height).await?;
        let reset_frequency = self.node_ctx.config.vdf.reset_frequency;

        Ok(blocks
            .into_iter()
            .filter(|block| {
                block
                    .vdf_limiter_info
                    .reset_step(reset_frequency as u64)
                    .is_some()
            })
            .collect())
    }

    /// Verify that blocks match between two nodes
    pub async fn verify_blocks_match(
        &self,
        other: &Self,
        start_height: u64,
        end_height: u64,
    ) -> eyre::Result<()> {
        let self_blocks = self.get_blocks(start_height, end_height).await?;
        let other_blocks = other.get_blocks(start_height, end_height).await?;

        for (index, (self_block, other_block)) in
            self_blocks.iter().zip_eq(other_blocks.iter()).enumerate()
        {
            // Compare full headers for completeness and clarity
            eyre::ensure!(
                self_block == other_block,
                "Block mismatch at index {} (height {}): block hashes {:?} vs {:?}",
                index,
                self_block.height,
                self_block.block_hash,
                other_block.block_hash
            );
        }

        Ok(())
    }

    pub fn chunk_bytes_gen(
        count: u64,
        chunk_size: usize,
        seed: u64,
    ) -> impl Iterator<Item = eyre::Result<ChunkBytes>> {
        chunk_bytes_gen(count, chunk_size, seed)
    }

    pub async fn gossip_commitment_to_node(
        &self,
        commitment: &CommitmentTransaction,
    ) -> eyre::Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::IngestCommitmentTxFromGossip(commitment.clone(), resp_tx),
        )?;

        resp_rx.await??;
        Ok(())
    }

    pub async fn gossip_data_tx_to_node(&self, tx: &DataTransactionHeader) -> eyre::Result<()> {
        let (resp_tx, resp_rx) = oneshot::channel();
        self.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::IngestDataTxFromGossip(tx.clone(), resp_tx),
        )?;

        resp_rx.await??;
        Ok(())
    }
}

fn ingress_status_satisfies_wait(
    status: Option<&routes::tx::IngressStatus>,
    required_coverage: usize,
) -> bool {
    status.is_some_and(|status| {
        status.promotion_height.is_some()
            || status.coverage.as_ref().is_some_and(|coverage| {
                usize::try_from(coverage.lowest_chunk_coverage).unwrap_or(usize::MAX)
                    >= required_coverage
            })
    })
}

fn remove_satisfied_ingress_waits(pending: &mut Vec<H256>, satisfied: &HashSet<H256>) {
    pending.retain(|tx_id| !satisfied.contains(tx_id));
}

pub async fn solution_context(node_ctx: &IrysNodeCtx) -> Result<SolutionContext, eyre::Error> {
    let prev_block = max_difficulty_block(node_ctx)?;

    // Validators require the PoA partition to be assigned to the miner on the
    // parent's epoch snapshot. Prefer a capacity partition, whose chunks are
    // always entropy.
    let miner_address = node_ctx.config.node_config.miner_address();
    let partition_hash = {
        let epoch_snapshot = node_ctx
            .block_tree_guard
            .read()
            .get_epoch_snapshot(&prev_block.block_hash)
            .ok_or_else(|| eyre!("Parent epoch snapshot not found in block tree"))?;
        let assignments = &epoch_snapshot.partition_assignments;
        assignments
            .capacity_partitions
            .values()
            .chain(assignments.data_partitions.values())
            .find(|pa| pa.miner_address == miner_address)
            .map(|pa| pa.partition_hash)
            .ok_or_else(|| eyre!("Miner {miner_address} has no assigned partition to mine"))?
    };
    solution_context_for_partition(node_ctx, partition_hash).await
}

/// Mines the entropy chunks of `partition_hash` on the max-difficulty block.
/// Unlike [`solution_context`], it does not require the parent epoch snapshot to
/// assign `partition_hash` to the miner.
pub async fn solution_context_for_partition(
    node_ctx: &IrysNodeCtx,
    partition_hash: H256,
) -> Result<SolutionContext, eyre::Error> {
    let miner_address = node_ctx.config.node_config.miner_address();
    solution_context_for_miner_partition(node_ctx, miner_address, partition_hash).await
}

/// Like [`solution_context_for_partition`], with the entropy packed for
/// `miner_address` instead of the node's own key.
pub async fn solution_context_for_miner_partition(
    node_ctx: &IrysNodeCtx,
    miner_address: IrysAddress,
    partition_hash: H256,
) -> Result<SolutionContext, eyre::Error> {
    let prev_block = max_difficulty_block(node_ctx)?;
    // The producer checks the recall range against the parent's epoch geometry.
    // Capacity bytes must use that snapshot's assignment packing: validation
    // recomputes with it, and Fission does not copy the legacy iteration count.
    let epoch_snapshot = node_ctx
        .block_tree_guard
        .read()
        .get_epoch_snapshot(&prev_block.block_hash)
        .ok_or_else(|| eyre!("Parent epoch snapshot not found in block tree"))?;
    let geometry = epoch_snapshot.geometry();
    let entropy_packing_iterations = epoch_snapshot
        .partition_assignments
        .get_assignment(partition_hash)
        .map(|assignment| assignment.packing.iterations())
        .unwrap_or_else(|| {
            irys_types::partition_packing::PartitionPacking::legacy(&node_ctx.config.consensus)
                .iterations()
        });
    let vdf_steps_guard = node_ctx.vdf_steps_guard.clone();
    let was_vdf_enabled = node_ctx.vdf_controller.is_enabled();
    if !was_vdf_enabled {
        node_ctx.start_vdf();
    }
    let poa_solution = capacity_chunk_solution(
        miner_address,
        partition_hash,
        vdf_steps_guard.clone(),
        &node_ctx.config,
        geometry,
        prev_block.diff,
        prev_block.vdf_limiter_info.next_seed,
        entropy_packing_iterations,
    )
    .await;
    if !was_vdf_enabled {
        node_ctx.stop_vdf();
    }
    Ok(poa_solution)
}

// Parent block directly from the in-memory block tree
fn max_difficulty_block(node_ctx: &IrysNodeCtx) -> eyre::Result<IrysBlockHeader> {
    let read = node_ctx.block_tree_guard.read();
    let parent_hash = read.get_max_cumulative_difficulty_block().1;
    read.get_block(&parent_hash)
        .cloned()
        .ok_or_else(|| eyre!("Parent block header not found in block tree"))
}

/// Evil producer that substitutes a fixed set of commitment txs as the sole
/// contents of the commitment ledger, bypassing normal mempool selection.
/// Shared by tests that need to force-include a specific commitment (or the
/// same commitment more than once) regardless of what the mempool would
/// otherwise select.
pub struct InjectCommitmentsStrategy {
    pub prod: irys_actors::ProductionStrategy,
    pub txs: Vec<irys_types::CommitmentTransaction>,
}

#[irys_actors::async_trait::async_trait]
impl irys_actors::block_producer::BlockProdStrategy for InjectCommitmentsStrategy {
    fn inner(&self) -> &irys_actors::BlockProducerInner {
        &self.prod.inner
    }

    async fn get_mempool_txs(
        &self,
        prev_block_header: &irys_types::IrysBlockHeader,
        block_timestamp: irys_types::UnixTimestampMs,
    ) -> Result<
        irys_actors::block_producer::MempoolTxsBundle,
        irys_actors::tx_selector::TxSelectorError,
    > {
        // Start from a correctly-populated bundle (right epoch snapshot / fees),
        // then substitute the target commitments as the sole commitment txs.
        let mut bundle = self
            .prod
            .get_mempool_txs(prev_block_header, block_timestamp)
            .await?;
        bundle.commitment_txs = self.txs.clone();
        bundle.commitment_txs_to_bill = self.txs.clone();
        Ok(bundle)
    }
}

/// Outcome of block validation for testing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BlockValidationOutcome {
    /// Block was validated and stored with the given chain state.
    StoredOnNode(ChainState),
    /// Block was discarded with validation error details.
    Discarded(irys_actors::block_validation::ValidationError),
    /// Harness observed the block disappear from the block tree without
    /// receiving a corresponding `BlockStateUpdated { discarded: true }`
    /// event. This is a property of the test harness's event-observation
    /// loop, NOT a validation outcome — the block may have been discarded
    /// for any reason that didn't traverse the event broadcaster.
    NoDiscardEventObserved,
    /// Harness exhausted its polling budget without seeing the block reach
    /// a terminal state. Again, not a validation outcome — a harness
    /// timeout. Tests that hit this should diagnose why the block stalled.
    HarnessTimeout,
    /// The harness's broadcast receiver lagged and dropped events. The
    /// matching `BlockStateUpdated` for this block may have been among
    /// the missed events, so the outcome is unknown. Surfacing this
    /// distinct variant (instead of falling through to
    /// `NoDiscardEventObserved`) lets tests detect channel overflow and
    /// diagnose flakiness instead of silently treating lag as a
    /// no-event-observed result. See the broadcast channel docs for
    /// `RecvError::Lagged`.
    ReceiverLagged { missed: u64 },
}

pub fn assert_validation_error(
    outcome: BlockValidationOutcome,
    error_matcher: impl Fn(&block_validation::ValidationError) -> bool,
    context: &str,
) {
    match outcome {
        BlockValidationOutcome::Discarded(ref err) if error_matcher(err) => {}
        other => panic!("{} - expected validation error, got: {:?}", context, other),
    }
}

/// Assert the LCA contract that `find_reorg_split` upholds on a [`ReorgEvent`]:
/// `fork_parent` is the common parent of both divergent suffixes, so its hash is
/// the `previous_block_hash` of each fork's first block and its height is one
/// below them. A reorg always diverges on both sides, so empty forks are a
/// contract violation that fails the assertion rather than being skipped.
pub fn assert_reorg_event_lca_contract(reorg_event: &ReorgEvent) {
    assert!(
        !reorg_event.old_fork.is_empty() && !reorg_event.new_fork.is_empty(),
        "a reorg must produce non-empty old_fork and new_fork",
    );
    let first_old = reorg_event.old_fork.first().expect("old_fork non-empty");
    let first_new = reorg_event.new_fork.first().expect("new_fork non-empty");
    assert_eq!(
        reorg_event.fork_parent.block_hash,
        first_old.header().previous_block_hash,
        "fork_parent must be the previous_block_hash of old_fork[0]",
    );
    assert_eq!(
        reorg_event.fork_parent.block_hash,
        first_new.header().previous_block_hash,
        "fork_parent must be the previous_block_hash of new_fork[0]",
    );
    assert_eq!(
        reorg_event.fork_parent.height + 1,
        first_old.header().height,
        "fork_parent must be one height below old_fork[0]",
    );
    assert_eq!(
        reorg_event.fork_parent.height + 1,
        first_new.header().height,
        "fork_parent must be one height below new_fork[0]",
    );
}

/// Sets the EMA price adjustment interval for both rule sets: the base
/// `EmaConfig::price_adjustment_interval` (which also sizes the two-interval
/// bootstrap) and, when Delta is configured, `Delta::ema_price_adjustment_interval`,
/// which replaces the base interval once Delta is active.
pub fn set_ema_price_adjustment_interval(consensus: &mut ConsensusConfig, interval: u64) {
    consensus.ema.price_adjustment_interval = interval;
    if let Some(delta) = consensus.hardforks.delta.as_mut() {
        delta.ema_price_adjustment_interval = interval;
    }
}

// The reward helpers below are test oracles. They compute expected values from
// the reward curve and the Delta config directly, without calling
// `irys_actors::block_reward`, so a bug there cannot cancel out in a test.

/// Tokens the block at `height` emits: the reward-curve amount over its fixed
/// block interval, whoever receives it. The genesis block emits nothing.
pub fn expected_block_emission(
    node: &IrysNodeTest<IrysNodeCtx>,
    height: u64,
) -> eyre::Result<U256> {
    let Some(parent_height) = height.checked_sub(1) else {
        return Ok(U256::zero());
    };
    let block_time = node
        .node_ctx
        .config
        .consensus
        .difficulty_adjustment
        .block_time;
    let from = u128::from(parent_height) * u128::from(block_time);
    Ok(node
        .node_ctx
        .reward_curve
        .reward_between(from, from + u128::from(block_time))?
        .amount)
}

/// `(miner, treasury)` parts of `block`'s emission. From Delta (at the
/// block's own timestamp) a capacity PoA block pays the miner
/// `Delta::capacity_chunk_reward_percent` of the emission, rounded down, and
/// the treasury the rest. Otherwise the miner gets all of it.
pub fn expected_block_reward_split(
    node: &IrysNodeTest<IrysNodeCtx>,
    block: &IrysBlockHeader,
) -> eyre::Result<(U256, U256)> {
    let emission = expected_block_emission(node, block.height)?;
    let delta = node
        .node_ctx
        .config
        .consensus
        .hardforks
        .delta
        .as_ref()
        .filter(|delta| block.timestamp_secs() >= delta.activation_timestamp);
    match delta {
        Some(delta) if !block.poa.is_data_poa() => {
            let miner = emission
                .checked_mul(delta.capacity_chunk_reward_percent.amount)
                .ok_or_else(|| eyre::eyre!("miner part overflows"))?
                / irys_types::storage_pricing::PRECISION_SCALE;
            Ok((miner, emission - miner))
        }
        _ => Ok((emission, U256::zero())),
    }
}

/// The part of `block`'s emission that goes to the treasury rather than the
/// miner (see `expected_block_reward_split`). Non-zero only for a capacity
/// PoA block from Delta. The genesis block carries no reward.
pub fn block_reward_treasury_share(
    node: &IrysNodeTest<IrysNodeCtx>,
    block: &IrysBlockHeader,
) -> eyre::Result<U256> {
    Ok(expected_block_reward_split(node, block)?.1)
}

/// Waits until the supply state is ready and has counted every block up to
/// `height`. Migration writes the block index before it updates the supply
/// state, so a wait on the index height alone can read a stale supply state.
pub async fn wait_supply_height(
    node: &IrysNodeTest<IrysNodeCtx>,
    height: u64,
) -> eyre::Result<irys_domain::SupplyStateData> {
    let supply_state = node
        .node_ctx
        .supply_state_guard
        .clone()
        .ok_or_else(|| eyre::eyre!("supply state not set"))?;
    let mut waited = 0;
    while !supply_state.is_ready() || supply_state.get().height < height {
        eyre::ensure!(waited < 300, "supply state did not reach height {height}");
        tokio::time::sleep(Duration::from_millis(100)).await;
        waited += 1;
    }
    Ok(supply_state.get())
}

#[diag_slow(state = format!("block_hash={}", block_hash))]
pub async fn read_block_from_state(
    node_ctx: &IrysNodeCtx,
    block_hash: &H256,
    mut event_receiver: tokio::sync::broadcast::Receiver<BlockStateUpdated>,
) -> BlockValidationOutcome {
    let mut was_validation_scheduled = false;

    // Poll for up to 50 seconds (500 iterations * 100ms)
    for _ in 0..500 {
        // Drain ready events explicitly so we can distinguish "no events
        // pending" from "channel lagged past our slow polling cadence".
        // The prior `while let Ok(..)` loop collapsed `Lagged` into the
        // same exit as `Empty`, which silently lost the discard event
        // when the channel overflowed.
        loop {
            match event_receiver.try_recv() {
                Ok(event) => {
                    if let Some(outcome) = discard_outcome_for(&event, block_hash) {
                        return outcome;
                    }
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Closed) => break,
                Err(tokio::sync::broadcast::error::TryRecvError::Lagged(missed)) => {
                    // Re-poll block state BEFORE surfacing `ReceiverLagged`.
                    // Under concurrent test load the broadcast channel can
                    // overflow for reasons completely unrelated to
                    // `block_hash` (a different block produced a burst of
                    // events); returning eagerly here would turn a
                    // successful validation into a phantom `ReceiverLagged`
                    // failure. So we consult `block_tree_guard`: if it
                    // already shows a terminal state for our block, the
                    // discard event we "missed" was for someone else and
                    // the validation outcome is recoverable. Only fall
                    // through to `ReceiverLagged` when re-poll cannot
                    // produce a definitive outcome either.
                    let polled = {
                        let read = node_ctx.block_tree_guard.read();
                        read.get_block_and_status(block_hash)
                            .into_iter()
                            .map(|(_, state)| *state)
                            .next()
                    };
                    match polled {
                        // Terminal in-tree state — block survived
                        // validation. The lag was unrelated to us.
                        Some(chain_state)
                            if !matches!(
                                chain_state,
                                ChainState::NotOnchain(BlockState::ValidationScheduled)
                                    | ChainState::Validated(BlockState::ValidationScheduled)
                            ) =>
                        {
                            return BlockValidationOutcome::StoredOnNode(chain_state);
                        }
                        // Block missing AND we'd previously seen it
                        // scheduled — same recovery shape as the outer
                        // poll: it was discarded, and its event may still
                        // be in flight.
                        None if was_validation_scheduled => {
                            return wait_for_discard_event(
                                &mut event_receiver,
                                block_hash,
                                Some(missed),
                            )
                            .await;
                        }
                        // Re-poll is non-definitive (still scheduled, or
                        // unknown without prior scheduled sighting). The
                        // discard event for `block_hash` truly may have
                        // been among the missed messages — surface as
                        // distinct so the test can diagnose the lag
                        // instead of chasing a phantom failure.
                        _ => return BlockValidationOutcome::ReceiverLagged { missed },
                    }
                }
            }
        }

        let result = {
            let read = node_ctx.block_tree_guard.read();
            let mut result = read
                .get_block_and_status(block_hash)
                .into_iter()
                .map(|(_, state)| *state);
            result.next()
        };

        let Some(chain_state) = result else {
            // If we previously saw "validation scheduled" and now block status
            // is None, the block was discarded. Its event can trail the
            // removal, so wait for it; without it the harness can't surface
            // the underlying ValidationError and `assert_validation_error`
            // treats the synthetic outcome as a panic (correct: no event = no
            // assertion possible).
            if was_validation_scheduled {
                return wait_for_discard_event(&mut event_receiver, block_hash, None).await;
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
            continue;
        };
        match chain_state {
            ChainState::NotOnchain(BlockState::ValidationScheduled)
            | ChainState::Validated(BlockState::ValidationScheduled) => {
                was_validation_scheduled = true;
                tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
            }
            _ => return BlockValidationOutcome::StoredOnNode(chain_state),
        }
    }
    BlockValidationOutcome::HarnessTimeout
}

/// Returns the outcome if `event` is the discard of `block_hash`.
///
/// `Invalid` carries consensus rejections (peer's block is bad);
/// `InternalFailure` carries local/runtime issues including cancel reasons
/// like ParentMissing that route as internal. Both surface to tests via
/// `BlockValidationOutcome::Discarded(error)` so `assert_validation_error`
/// works on either.
fn discard_outcome_for(
    event: &BlockStateUpdated,
    block_hash: &H256,
) -> Option<BlockValidationOutcome> {
    if event.block_hash != *block_hash || !event.discarded {
        return None;
    }
    match &event.validation_result {
        irys_actors::block_tree_service::ValidationResult::Invalid(rejection) => {
            Some(BlockValidationOutcome::Discarded(rejection.err().clone()))
        }
        irys_actors::block_tree_service::ValidationResult::InternalFailure(internal) => {
            Some(BlockValidationOutcome::Discarded(internal.err().clone()))
        }
        irys_actors::block_tree_service::ValidationResult::Valid => None,
    }
}

/// Waits for the discard event of a block that has left the block tree.
///
/// The block tree removes a discarded block from its cache before it
/// broadcasts the matching `BlockStateUpdated`, so the block can be gone
/// while its event is still in flight. Returns `NoDiscardEventObserved` only
/// if no such event arrives before the timeout (e.g. the block was removed by
/// a parent's discard, which emits no event for the child), and
/// `ReceiverLagged` if the receiver dropped events, which can include it.
/// `missed_before_wait` is a lag the caller already consumed. A lag during
/// the wait does not end it: the event can still be in the retained
/// messages. The timeout reports the total missed count.
async fn wait_for_discard_event(
    event_receiver: &mut tokio::sync::broadcast::Receiver<BlockStateUpdated>,
    block_hash: &H256,
    missed_before_wait: Option<u64>,
) -> BlockValidationOutcome {
    use tokio::sync::broadcast::error::RecvError;

    let mut missed_total = missed_before_wait;
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_secs(coverage_adjusted_timeout(5));
    loop {
        match tokio::time::timeout_at(deadline, event_receiver.recv()).await {
            Ok(Ok(event)) => {
                if let Some(outcome) = discard_outcome_for(&event, block_hash) {
                    return outcome;
                }
            }
            Ok(Err(RecvError::Lagged(missed))) => {
                missed_total = Some(missed_total.unwrap_or(0) + missed);
            }
            Ok(Err(RecvError::Closed)) => {
                panic!("block event channel closed while waiting for the discard of {block_hash}")
            }
            Err(_) => {
                return missed_total
                    .map_or(BlockValidationOutcome::NoDiscardEventObserved, |missed| {
                        BlockValidationOutcome::ReceiverLagged { missed }
                    });
            }
        }
    }
}

/// Wait for a [`BlockStateUpdated`] event matching `predicate`, with a timeout.
///
/// Consumes events from the broadcast receiver until one matches or the deadline
/// is reached.  Reuses the *same* receiver across calls so callers that iterate
/// over multiple blocks can share one subscription.
#[diag_slow(state = format!("timeout_secs={}", timeout_secs))]
pub async fn wait_for_block_event(
    rx: &mut tokio::sync::broadcast::Receiver<BlockStateUpdated>,
    timeout_secs: u64,
    predicate: impl Fn(&BlockStateUpdated) -> bool,
) -> eyre::Result<BlockStateUpdated> {
    let timeout_secs = coverage_adjusted_timeout(timeout_secs);
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(timeout_secs);
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Ok(event)) if predicate(&event) => return Ok(event),
            Ok(Ok(_)) => continue,
            Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped))) => {
                tracing::warn!("block_event receiver lagged; skipped {skipped} events, continuing");
                continue;
            }
            Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                return Err(eyre!(
                    "broadcast channel closed while waiting for block event"
                ));
            }
            Err(_) => {
                return Err(eyre!(
                    "timed out after {timeout_secs}s waiting for block event"
                ));
            }
        }
    }
}

/// Helper function for testing chunk uploads. Posts a single chunk of transaction data
/// to the /v1/chunk endpoint and verifies successful response.
pub async fn post_chunk<T, B>(
    app: &T,
    tx: &DataTransaction,
    chunk_index: usize,
    chunks: &[[u8; 32]],
) where
    T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
{
    let chunk = UnpackedChunk {
        data_root: tx.header.data_root,
        data_size: tx.header.data_size,
        data_path: tx
            .chunk_proof(TxChunkOffset::from(u32::try_from(chunk_index).unwrap()))
            .unwrap(),
        bytes: Base64(chunks[chunk_index].to_vec()),
        tx_offset: TxChunkOffset::from(chunk_index as u32),
    };

    let resp = test::call_service(
        app,
        test::TestRequest::post()
            .uri("/v1/chunk")
            .set_json(&chunk)
            .to_request(),
    )
    .await;

    assert_eq!(resp.status(), StatusCode::OK);
}

/// Posts a storage transaction to the node via HTTP POST request using the actix-web test framework.
///
/// This function submits the transaction header to the `/v1/tx` endpoint and verifies
/// that the response has a successful HTTP 200 status code. The response body is logged
/// for debugging purposes.
///
/// # Arguments
/// * `app` - The actix-web service to test against
/// * `tx` - The Irys transaction to submit (only the header is sent)
///
/// # Panics
/// Panics if the response status is not HTTP 200 OK.
pub async fn post_data_tx<T, B>(app: &T, tx: &DataTransaction)
where
    T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody + Unpin,
{
    let req = TestRequest::post()
        .uri("/v1/tx")
        .set_json(tx.header.clone())
        .to_request();

    let resp = call_service(&app, req).await;
    let status = resp.status();
    let body = test::read_body(resp).await;
    debug!("Response body: {:#?}", body);
    assert_eq!(status, StatusCode::OK);
}

#[deprecated]
pub async fn post_commitment_tx<T, B>(app: &T, tx: &CommitmentTransaction)
where
    T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody + Unpin,
{
    let req = TestRequest::post()
        .uri("/v1/commitment-tx")
        .set_json(tx.clone())
        .to_request();

    let resp = call_service(&app, req).await;
    let status = resp.status();
    let body = test::read_body(resp).await;
    debug!("Response body: {:#?}", body);
    assert_eq!(status, StatusCode::OK);
}

pub fn new_stake_tx(
    anchor: &H256,
    signer: &IrysSigner,
    config: &ConsensusConfig,
) -> CommitmentTransaction {
    let mut stake_tx = CommitmentTransaction::new_stake(config, *anchor);
    signer.sign_commitment(&mut stake_tx).unwrap();
    stake_tx
}

pub async fn new_pledge_tx<P: irys_types::transaction::PledgeDataProvider>(
    anchor: &H256,
    signer: &IrysSigner,
    config: &ConsensusConfig,
    pledge_provider: &P,
) -> CommitmentTransaction {
    let mut pledge_tx =
        CommitmentTransaction::new_pledge(config, *anchor, pledge_provider, signer.address()).await;
    signer.sign_commitment(&mut pledge_tx).unwrap();
    pledge_tx
}

/// Retrieves a ledger chunk via HTTP GET request using the actix-web test framework.
///
/// # Arguments
/// * `app` - The actix-web service
/// * `ledger` - Target ledger
/// * `chunk_offset` - Ledger relative chunk offset
///
/// Returns `Some(PackedChunk)` if found (HTTP 200), `None` otherwise.
pub async fn get_chunk<T, B>(
    app: &T,
    ledger: DataLedger,
    chunk_offset: LedgerChunkOffset,
) -> Option<PackedChunk>
where
    T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody,
{
    let req = test::TestRequest::get()
        .uri(&format!(
            "/v1/chunk/ledger/{}/{}",
            ledger as usize, chunk_offset
        ))
        .to_request();

    let res = test::call_service(&app, req).await;

    if res.status() == StatusCode::OK {
        let packed_chunk: PackedChunk = test::read_body_json(res).await;
        Some(packed_chunk)
    } else {
        None
    }
}

/// Finds and returns the block header containing a given transaction ID.
/// Takes a transaction ID, ledger type, and database connection.
/// Returns None if the transaction isn't found in any block.
pub fn get_block_containing_tx(
    txid: H256,
    ledger: DataLedger,
    db: &DatabaseProvider,
) -> Option<IrysBlockHeader> {
    let read_tx = db
        .tx()
        .map_err(|e| {
            error!("Failed to create transaction: {}", e);
        })
        .ok()?;

    let mut read_cursor = read_tx
        .new_cursor::<IrysBlockHeaders>()
        .map_err(|e| {
            error!("Failed to create cursor: {}", e);
        })
        .ok()?;

    let walker = read_cursor
        .walk(None)
        .map_err(|e| {
            error!("Failed to create walker: {}", e);
        })
        .ok()?;

    let block_headers = walker
        .collect::<Result<HashMap<_, _>, _>>()
        .map_err(|e| {
            error!("Failed to collect results: {}", e);
        })
        .ok()?;

    // Loop through all the blocks and find the one that contains the txid.
    for (hash, row) in &block_headers {
        let Ok(block_header) = row.clone().into_value(*hash) else {
            return None;
        };
        if block_header.data_ledgers[ledger].tx_ids.0.contains(&txid) {
            return Some(block_header);
        }
    }

    None
}

/// Polls `get_block_containing_tx` until the block header appears in `IrysBlockHeaders`.
/// The table is populated asynchronously after block migration, so a direct read
/// may return `None` even though the block has already been mined.
#[diag_slow(state = format!("txid={} ledger={:?}", txid, ledger))]
pub async fn wait_for_block_containing_tx(
    txid: H256,
    ledger: DataLedger,
    db: &DatabaseProvider,
    max_seconds: usize,
) -> eyre::Result<IrysBlockHeader> {
    let max_seconds = coverage_adjusted_timeout(max_seconds);
    for attempt in 1..=max_seconds {
        if let Some(block) = get_block_containing_tx(txid, ledger, db) {
            tracing::info!(
                "found block containing tx {} after {} attempt(s)",
                txid,
                attempt
            );
            return Ok(block);
        }
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
    }
    Err(eyre::eyre!(
        "block containing tx {} not found in IrysBlockHeaders after {} seconds",
        txid,
        max_seconds
    ))
}

/// Verifies that a published chunk matches its expected content.
/// Gets a chunk from storage, unpacks it, and compares against expected bytes.
/// Panics if the chunk is not found or content doesn't match expectations.
pub async fn verify_published_chunk<T, B>(
    app: &T,
    chunk_offset: LedgerChunkOffset,
    expected_bytes: &[u8; 32],
    config: &Config,
) where
    T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody,
{
    if let Some(packed_chunk) = get_chunk(&app, DataLedger::Publish, chunk_offset).await {
        let unpacked_chunk = unpack(
            &packed_chunk,
            config.consensus.chunk_size as usize,
            config.consensus.chain_id,
        )
        .expect("stored chunk fits the entropy buffer");
        if unpacked_chunk.bytes.0 != expected_bytes {
            println!(
                "ledger_chunk_offset: {}\nfound: {:?}\nexpected: {:?}",
                chunk_offset, unpacked_chunk.bytes.0, expected_bytes
            )
        }
        assert_eq!(unpacked_chunk.bytes.0, expected_bytes);
    } else {
        panic!(
            "Chunk not found! Publish ledger chunk_offset: {}",
            chunk_offset
        );
    }
}

pub async fn gossip_commitment_to_node(
    node: &IrysNodeTest<irys_chain::IrysNodeCtx>,
    commitment: &CommitmentTransaction,
) -> eyre::Result<()> {
    let (resp_tx, resp_rx) = oneshot::channel();
    node.node_ctx.service_senders.mempool.send_traced(
        MempoolServiceMessage::IngestCommitmentTxFromGossip(commitment.clone(), resp_tx),
    )?;

    resp_rx.await??;
    Ok(())
}

pub async fn gossip_data_tx_to_node(
    node: &IrysNodeTest<irys_chain::IrysNodeCtx>,
    tx: &DataTransactionHeader,
) -> eyre::Result<()> {
    let (resp_tx, resp_rx) = oneshot::channel();
    node.node_ctx.service_senders.mempool.send_traced(
        MempoolServiceMessage::IngestDataTxFromGossip(tx.clone(), resp_tx),
    )?;

    resp_rx.await??;
    Ok(())
}

/// Helper function to construct a SealedBlock from a header and transactions.
/// This centralizes the BlockBody construction and SealedBlock::new validation
/// for consistent usage across tests.
pub fn build_sealed_block(
    header: IrysBlockHeader,
    txs: &BlockTransactions,
) -> eyre::Result<Arc<SealedBlock>> {
    let block_body = BlockBody {
        block_hash: header.block_hash,
        data_transactions: txs.all_data_txs().cloned().collect(),
        commitment_transactions: txs.all_system_txs().cloned().collect(),
    };
    Ok(Arc::new(SealedBlock::new(
        header,
        block_body,
        irys_types::ConsensusConfig::testing().chain_id,
    )?))
}

#[cfg(test)]
mod time_mode_tests {
    use super::{
        TimeMode, ingress_status_satisfies_wait, remove_satisfied_ingress_waits, resolve_time_mode,
    };
    use std::collections::HashSet;

    #[test]
    fn completed_ingress_wait_is_removed_before_timeout_report() {
        let completed = irys_types::H256::repeat_byte(1);
        let timed_out = irys_types::H256::repeat_byte(2);
        let mut pending = vec![completed, timed_out];

        remove_satisfied_ingress_waits(&mut pending, &HashSet::from([completed]));

        assert_eq!(pending, vec![timed_out]);
    }

    #[test]
    fn promoted_status_satisfies_an_ingress_proof_wait() {
        let status = irys_api_server::routes::tx::IngressStatus {
            tx_id: irys_types::H256::random(),
            data_root: irys_types::DataRoot::default(),
            as_of_block_height: 7,
            as_of_block_hash: irys_types::H256::random(),
            promotion_height: Some(7),
            proofs: None,
            requirements: None,
            remaining: None,
            proof_requirements_met: None,
            coverage: None,
        };

        assert!(ingress_status_satisfies_wait(Some(&status), 1));
    }

    #[test]
    fn override_wins_over_default() {
        let (mode, reason) = resolve_time_mode(Some(TimeMode::Accelerated));
        assert_eq!(mode, TimeMode::Accelerated);
        assert!(reason.contains("per-test"));
    }

    #[test]
    fn default_is_random_and_logged() {
        if std::env::var("IRYS_TEST_TIME").is_ok() {
            return; // env pin overrides the random default
        }
        let (mode, reason) = resolve_time_mode(None);
        assert!(matches!(mode, TimeMode::Real | TimeMode::Accelerated));
        assert!(reason.contains("accel_p=") && reason.contains("roll="));
    }
}
