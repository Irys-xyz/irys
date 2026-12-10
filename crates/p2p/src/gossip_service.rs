// This rule is added here because otherwise clippy starts to throw warnings about using %
//  at random macro uses in this file for whatever reason. The second one is because
//  I have absolutely no idea how to name this module to satisfy this lint
#![allow(
    clippy::integer_division_remainder_used,
    clippy::module_name_repetitions,
    reason = "I don't know how to name it"
)]
use crate::block_pool::BlockPool;
use crate::block_status_provider::BlockStatusProvider;
use crate::gossip_data_handler::GossipDataHandler;
use crate::types::InternalGossipError;
use crate::{
    SyncChainServiceMessage,
    cache::GossipCache,
    gossip_client::GossipClient,
    server::GossipServer,
    types::{GossipError, GossipResult},
};
use actix_web::dev::{Server, ServerHandle};
use core::time::Duration;
use irys_actors::mempool_guard::MempoolReadGuard;
use irys_actors::services::ServiceSenders;
use irys_actors::{block_discovery::BlockDiscoveryFacade, mempool_service::MempoolFacade};
use irys_database::DatabaseProvider;
use irys_domain::chain_sync_state::ChainSyncState;
use irys_domain::execution_payload_cache::ExecutionPayloadCache;
use irys_domain::{BlockIndexReadGuard, BlockTreeReadGuard, PeerList};
use irys_types::Traced;
use irys_types::v2::{
    ChunkBroadcastMode, GossipBroadcastDataV2, GossipBroadcastMessageV2, GossipDataV2,
};
use irys_types::{Config, IrysAddress, IrysPeerId, P2PGossipConfig, ProtocolVersion};
use irys_utils::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
use reth_tasks::TaskExecutor;
use std::net::TcpListener;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc::{
    Receiver, Sender, UnboundedReceiver, UnboundedSender, channel, error::SendError,
};
use tracing::{Instrument as _, debug, info, instrument, warn};

type TaskExecutionResult = Result<(), tokio::task::JoinError>;

#[derive(Debug)]
pub struct ServiceHandleWithShutdownSignal {
    pub handle: tokio::task::JoinHandle<()>,
    pub shutdown_tx: Sender<()>,
    pub name: String,
}

impl ServiceHandleWithShutdownSignal {
    pub fn spawn<F, S, Fut>(name: S, task: F, task_executor: &TaskExecutor) -> Self
    where
        F: FnOnce(Receiver<()>) -> Fut + Send + 'static,
        S: Into<String>,
        Fut: core::future::Future<Output = ()> + Send + 'static,
    {
        let (shutdown_tx, shutdown_rx) = channel(1);
        let handle = task_executor.spawn_task(task(shutdown_rx));
        Self {
            handle,
            shutdown_tx,
            name: name.into(),
        }
    }

    /// Stops the task, joins it and returns the result
    ///
    /// # Errors
    ///
    /// If the task panics, an error is returned.
    #[tracing::instrument(level = "trace", skip_all, err)]
    pub async fn stop(mut self) -> Result<(), tokio::task::JoinError> {
        info!("Called stop on task \"{}\"", self.name);
        match self.shutdown_tx.send(()).await {
            Ok(()) => {
                debug!("Shutdown signal sent to task \"{}\"", self.name);
            }
            Err(SendError(())) => {
                warn!("Shutdown signal was already sent to task \"{}\"", self.name);
            }
        }

        self.wait_for_exit().await?;

        debug!("Task \"{}\" stopped", self.name);

        Ok(())
    }

    /// Waits for the task to exit or immediately returns if the task has already exited. To get
    ///  the execution result, call [`ServiceHandleWithShutdownSignal::stop`].
    ///
    /// # Errors
    ///
    /// If the task panics, an error is returned.
    #[tracing::instrument(level = "trace", skip_all, err)]
    pub async fn wait_for_exit(&mut self) -> Result<(), tokio::task::JoinError> {
        info!("Waiting for task \"{}\" to exit", self.name);
        let handle = &mut self.handle;
        handle.await
    }
}

#[derive(Debug)]
pub struct P2PService {
    cache: Arc<GossipCache>,
    broadcast_data_receiver: Option<UnboundedReceiver<Traced<GossipBroadcastMessageV2>>>,
    client: GossipClient,
    pub sync_state: ChainSyncState,
    gossip_cfg: P2PGossipConfig,
    runtime_handle: tokio::runtime::Handle,
    chunk_announce_state: Option<Arc<crate::chunk_announce::ChunkAnnounceState>>,
}

impl P2PService {
    /// Returns whether the gossip service is currently syncing
    pub fn is_syncing(&self) -> bool {
        self.sync_state.is_syncing()
    }

    /// Waits until the gossip service has completed syncing
    pub async fn wait_for_sync(&self) {
        self.sync_state.wait_for_sync().await
    }

    /// Create a new gossip service. To run the service, use the [`P2PService::run`] method.
    /// Also returns a channel to send trusted gossip data to the service. Trusted data should
    /// be sent by the internal components of the system only after complete validation.
    pub fn new(
        mining_address: IrysAddress,
        peer_id: IrysPeerId,
        broadcast_data_receiver: UnboundedReceiver<Traced<GossipBroadcastMessageV2>>,
        runtime_handle: tokio::runtime::Handle,
        max_peer_response_bytes: u64,
    ) -> Self {
        Self::with_circuit_breaker(
            mining_address,
            peer_id,
            broadcast_data_receiver,
            runtime_handle,
            max_peer_response_bytes,
            CircuitBreakerManager::new(CircuitBreakerConfig::p2p_defaults()),
        )
    }

    /// Same as [`Self::new`], recording outcomes on `circuit_breaker`.
    ///
    /// Clones of the manager share breaker state. The HTTP timeout stays the
    /// timeout of this client.
    pub fn with_circuit_breaker(
        mining_address: IrysAddress,
        peer_id: IrysPeerId,
        broadcast_data_receiver: UnboundedReceiver<Traced<GossipBroadcastMessageV2>>,
        runtime_handle: tokio::runtime::Handle,
        max_peer_response_bytes: u64,
        circuit_breaker: CircuitBreakerManager<IrysPeerId>,
    ) -> Self {
        let cache = Arc::new(GossipCache::new());

        let client_timeout = Duration::from_secs(5);
        let client = GossipClient::with_circuit_breaker(
            client_timeout,
            mining_address,
            peer_id,
            runtime_handle.clone(),
            max_peer_response_bytes,
            circuit_breaker,
        );

        Self {
            client,
            cache,
            broadcast_data_receiver: Some(broadcast_data_receiver),
            sync_state: ChainSyncState::new(true, false),
            gossip_cfg: P2PGossipConfig::default(),
            runtime_handle,
            chunk_announce_state: None,
        }
    }

    /// Replace the default announcement state, so tests can shorten limits.
    #[must_use]
    pub fn with_chunk_announce_state(
        mut self,
        state: Arc<crate::chunk_announce::ChunkAnnounceState>,
    ) -> Self {
        self.chunk_announce_state = Some(state);
        self
    }

    /// Spawns all gossip tasks and returns a handle to the service. The service will run until
    /// the stop method is called or the task is dropped.
    ///
    /// # Errors
    ///
    /// If the service fails to start, an error is returned. This can happen if the server fails to
    /// bind to the address or if any of the tasks fails to spawn.
    pub fn run<M, B>(
        mut self,
        mempool: M,
        block_discovery: B,
        task_executor: &TaskExecutor,
        peer_list: PeerList,
        db: DatabaseProvider,
        listener: TcpListener,
        block_status_provider: BlockStatusProvider,
        execution_payload_provider: ExecutionPayloadCache,
        config: Config,
        service_senders: ServiceSenders,
        chain_sync_tx: UnboundedSender<SyncChainServiceMessage>,
        mempool_guard: MempoolReadGuard,
        block_index: BlockIndexReadGuard,
        block_tree: BlockTreeReadGuard,
        started_at: Instant,
        shutdown_token: tokio_util::sync::CancellationToken,
    ) -> GossipResult<(
        Server,
        ServerHandle,
        ServiceHandleWithShutdownSignal,
        Arc<BlockPool<B, M>>,
        Arc<GossipDataHandler<M, B>>,
    )>
    where
        M: MempoolFacade,
        B: BlockDiscoveryFacade,
    {
        debug!("Starting the gossip service");

        let chunk_ingress =
            irys_actors::chunk_ingress_service::facade::ChunkIngressFacadeImpl::from(
                &service_senders,
            );

        let block_pool = BlockPool::new(
            db,
            block_discovery,
            mempool.clone(),
            chain_sync_tx,
            self.sync_state.clone(),
            block_status_provider,
            execution_payload_provider.clone(),
            service_senders,
            mempool_guard,
            self.runtime_handle.clone(),
        );

        let arc_pool = Arc::new(block_pool);

        let consensus_config_hash = config.consensus.keccak256_hash();
        let gossip_data_handler = Arc::new(GossipDataHandler {
            mempool,
            chunk_ingress,
            block_pool: Arc::clone(&arc_pool),
            cache: Arc::clone(&self.cache),
            gossip_client: self.client.clone(),
            peer_list: peer_list.clone(),
            sync_state: self.sync_state.clone(),
            execution_payload_cache: execution_payload_provider,
            data_request_tracker: crate::rate_limiting::DataRequestTracker::new(),
            block_body_semaphore: crate::gossip_data_handler::block_body_serve_semaphore(
                config
                    .node_config
                    .p2p_gossip
                    .max_concurrent_block_body_serves,
            ),
            failed_header_fetches: crate::gossip_data_handler::failed_header_fetch_cache(),
            header_fetch_semaphore: crate::gossip_data_handler::header_fetch_semaphore(),
            block_index,
            block_tree,
            config: config.clone(),
            started_at,
            consensus_config_hash,
            runtime_handle: self.runtime_handle.clone(),
            chunk_announce: match &self.chunk_announce_state {
                Some(state) => Arc::clone(state),
                None => {
                    let state = Arc::new(crate::chunk_announce::ChunkAnnounceState::new());
                    self.chunk_announce_state = Some(Arc::clone(&state));
                    state
                }
            },
        });
        let server = GossipServer::new(
            Arc::clone(&gossip_data_handler),
            peer_list.clone(),
            config.node_config.p2p_gossip.max_concurrent_gossip_chunks,
            config.node_config.gossip.actix_workers,
            shutdown_token,
        );

        let server = server.run(listener)?;
        let server_handle = server.handle();

        let mempool_data_receiver =
            self.broadcast_data_receiver
                .take()
                .ok_or(GossipError::Internal(
                    InternalGossipError::BroadcastReceiverShutdown,
                ))?;

        // Load gossip config from NodeConfig
        self.gossip_cfg = config.node_config.p2p_gossip;

        // Capture runtime_handle before moving self into Arc
        let runtime_handle = self.runtime_handle.clone();

        // Wrap the service in an Arc so we can spawn a detached broadcast per message
        let service_arc = Arc::new(self);

        let broadcast_task_handle = spawn_broadcast_task(
            mempool_data_receiver,
            Arc::clone(&service_arc),
            task_executor,
            peer_list,
            runtime_handle,
        );

        debug!("Started gossip service");

        Ok((
            server,
            server_handle,
            broadcast_task_handle,
            arc_pool,
            gossip_data_handler,
        ))
    }

    #[instrument(name = "broadcast_data", skip_all)]
    async fn broadcast_data(
        &self,
        broadcast_message: GossipBroadcastMessageV2,
        peer_list: &PeerList,
    ) -> GossipResult<()> {
        if let Some(state) = &self.chunk_announce_state {
            state.record_broadcast_attempt();
        }
        // Check if gossip broadcast is enabled
        if !self.sync_state.is_gossip_broadcast_enabled() {
            debug!("Gossip broadcast is disabled, skipping broadcast");
            return Ok(());
        }

        let message_type_and_id = broadcast_message.data_type_and_id();
        let GossipBroadcastMessageV2 {
            key,
            data,
            chunk_mode,
        } = broadcast_message;

        let (broadcast_data, effective_mode, announcement) = match data {
            GossipBroadcastDataV2::ChunkAnnouncement(ann) => {
                let announcement = self
                    .gossip_cfg
                    .chunk_announce
                    .then(|| crate::wire_types::ChunkAnnouncement::from(ann));
                (None, ChunkBroadcastMode::AnnounceOnly, announcement)
            }
            GossipBroadcastDataV2::Data(data) => {
                let broadcast_data = Arc::new(data);
                let announcement = if self.gossip_cfg.chunk_announce
                    && matches!(
                        chunk_mode,
                        ChunkBroadcastMode::Announce | ChunkBroadcastMode::AnnounceOnly
                    )
                    && let GossipDataV2::Chunk(chunk) = broadcast_data.as_ref()
                {
                    Some(crate::wire_types::ChunkAnnouncement::from(chunk.as_ref()))
                } else {
                    None
                };
                (Some(broadcast_data), chunk_mode, announcement)
            }
        };

        if effective_mode == ChunkBroadcastMode::AnnounceOnly && announcement.is_none() {
            debug!(
                "Announce-only broadcast with announcements disabled, sending nothing: {}",
                message_type_and_id
            );
            return Ok(());
        }

        // Pre-serialize once eagerly only when pushing full bodies to V2 peers.
        // `Announce` defers serialization into `LazyPreserialized` so the
        // ~350 KiB JSON chunk body is only allocated if a peer returns 404 or
        // is already remembered as lacking the announce route.
        // `AnnounceOnly` never pushes a body and skips serialization entirely.
        let eager_preserialized = match (&broadcast_data, effective_mode) {
            (Some(data), ChunkBroadcastMode::Push) => self.client.pre_serialize_for_broadcast(data),
            (Some(data), ChunkBroadcastMode::Announce) if announcement.is_none() => {
                self.client.pre_serialize_for_broadcast(data)
            }
            _ => None,
        };
        let lazy_preserialized = match (&broadcast_data, effective_mode) {
            (Some(data), ChunkBroadcastMode::Announce) if announcement.is_some() => Some(
                crate::gossip_client::LazyPreserialized::new(Arc::clone(data)),
            ),
            _ => None,
        };

        debug!("Broadcasting data to peers: {}", message_type_and_id);

        // Get all peers sorted by score, so we broadcast to the best ones first, but try to
        // reach to all peers eventually.
        // TODO: we need to make an algorithm that doesn't try to reach all peers every time,
        //  but rather a random subset of them. We should take n top peers, and add some
        //  randomly selected peers from the rest of the list.
        let mut peers = peer_list.all_peers_sorted_by_score();

        if peers.is_empty() {
            debug!(
                "Node {:?}: No peers to broadcast to",
                self.client.mining_address
            );
        }

        while !peers.is_empty() {
            // Remove peers that have seen the data since the last iteration
            let peers_that_seen_data = self.cache.peers_that_have_seen(&key)?;
            peers.retain(|(peer_id, _peer)| !peers_that_seen_data.contains(peer_id));

            if peers.is_empty() {
                debug!(
                    "Node {:?}: No peers left to broadcast to",
                    self.client.mining_address
                );
                break;
            }

            let n = std::cmp::min(self.gossip_cfg.broadcast_batch_size, peers.len());
            let selected_peers = peers.drain(0..n);

            debug!(
                "Node {:?}: Peers selected for the current broadcast step: {:?}",
                self.client.mining_address, selected_peers
            );
            // Send data to selected peers
            for (peer_miner_address, peer_entry) in selected_peers {
                let lacks_announce =
                    announcement.is_some() && self.client.peer_lacks_announce(&peer_miner_address);
                let delivery = chunk_delivery(
                    effective_mode,
                    announcement.is_some(),
                    peer_entry.protocol_version,
                    lacks_announce,
                );
                if delivery == ChunkDelivery::Skip {
                    continue;
                }
                if let (ChunkDelivery::Announce { fallback }, Some(announcement)) =
                    (delivery, announcement)
                {
                    let push_fallback = if fallback {
                        lazy_preserialized.clone()
                    } else {
                        None
                    };
                    self.client.send_chunk_announcement_detached(
                        (&peer_miner_address, &peer_entry),
                        announcement,
                        push_fallback,
                        peer_list,
                        Arc::clone(&self.cache),
                        key,
                    );
                    continue;
                }
                if peer_entry.protocol_version == ProtocolVersion::V2 {
                    let preserialized = eager_preserialized.clone().or_else(|| {
                        let lazy = lazy_preserialized.as_ref()?;
                        lazy.get_or_serialize(&self.client)
                    });
                    if let Some((route, body)) = preserialized {
                        self.client.send_preserialized_detached(
                            (&peer_miner_address, &peer_entry),
                            route,
                            body,
                            peer_list,
                            Arc::clone(&self.cache),
                            key,
                        );
                        continue;
                    }
                }
                if let Some(ref broadcast_data) = broadcast_data {
                    // V1 peers or preserialization failure: fall back to existing path
                    self.client.send_data_and_update_the_score_detached(
                        (&peer_miner_address, &peer_entry),
                        Arc::clone(broadcast_data),
                        peer_list,
                        Arc::clone(&self.cache),
                        key,
                    );
                }
            }

            if !peers.is_empty() {
                tokio::time::sleep(Duration::from_millis(
                    self.gossip_cfg.broadcast_batch_throttle_interval,
                ))
                .await;
            }
        }

        debug!("Node {:?}: Broadcast finished", self.client.mining_address);
        Ok(())
    }
}

/// How one peer receives a chunk broadcast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkDelivery {
    /// Send a `ChunkAnnouncement`. On a missing route, push the body only
    /// when `fallback` is set.
    Announce { fallback: bool },
    /// Push the full body: pre-serialised for V2, else the V1 path.
    Push,
    /// Send nothing.
    Skip,
}

/// Route for one peer. `announces` is whether an announcement was built,
/// which needs chunk data, `p2p_gossip.chunk_announce`, and an announcing
/// mode.
fn chunk_delivery(
    mode: ChunkBroadcastMode,
    announces: bool,
    version: ProtocolVersion,
    lacks_announce: bool,
) -> ChunkDelivery {
    let can_announce = announces && version == ProtocolVersion::V2 && !lacks_announce;
    match mode {
        ChunkBroadcastMode::AnnounceOnly if can_announce => {
            ChunkDelivery::Announce { fallback: false }
        }
        ChunkBroadcastMode::AnnounceOnly => ChunkDelivery::Skip,
        ChunkBroadcastMode::Announce if can_announce => ChunkDelivery::Announce { fallback: true },
        ChunkBroadcastMode::Announce | ChunkBroadcastMode::Push => ChunkDelivery::Push,
    }
}

fn spawn_broadcast_task(
    mut mempool_data_receiver: UnboundedReceiver<Traced<GossipBroadcastMessageV2>>,
    service: std::sync::Arc<P2PService>,
    task_executor: &TaskExecutor,
    peer_list: PeerList,
    runtime_handle: tokio::runtime::Handle,
) -> ServiceHandleWithShutdownSignal {
    ServiceHandleWithShutdownSignal::spawn(
        "gossip broadcast",
        move |mut shutdown_rx| async move {
            let peer_list = peer_list.clone();
            loop {
                tokio::select! {
                    maybe_data = mempool_data_receiver.recv() => {
                        match maybe_data {
                            Some(traced) => {
                                let (broadcast_message, parent_span) = traced.into_parts();
                                let span = tracing::info_span!(parent: &parent_span, "gossip_broadcast");
                                // For each incoming message, spawn a detached task so broadcasts don't block each other
                                let service = std::sync::Arc::clone(&service);
                                let peer_list = peer_list.clone(); // clone: shared across spawned tasks
                                runtime_handle.spawn(async move {
                                    if let Err(error) = service.broadcast_data(broadcast_message, &peer_list).await {
                                        warn!("Failed to broadcast data: {}", error);
                                    }
                                }.instrument(span));
                            },
                            None => break, // channel closed
                        }
                    },
                    _ = shutdown_rx.recv() => {
                        break;
                    }
                }
            }

            debug!("Broadcast task complete");
        },
        task_executor,
    )
}

pub fn spawn_p2p_server_watcher_task(
    server: Server,
    server_handle: ServerHandle,
    mut broadcast_task_handle: ServiceHandleWithShutdownSignal,
    chunk_announce: Arc<crate::chunk_announce::ChunkAnnounceState>,
    task_executor: &TaskExecutor,
) -> ServiceHandleWithShutdownSignal {
    let task_executor_clone = task_executor.clone();
    ServiceHandleWithShutdownSignal::spawn(
        "gossip main",
        move |mut task_shutdown_signal| async move {
            debug!("Starting gossip service watch thread");

            let tasks_shutdown_handle = task_executor_clone
                .spawn_critical_with_graceful_shutdown_signal(
                    "server shutdown task",
                    |graceful| async move {
                        let mut early_exit_result: Option<TaskExecutionResult> = None;
                        let mut graceful = std::pin::pin!(graceful);
                        // Hold the Reth graceful-shutdown guard for the whole drain:
                        // awaiting `graceful` yields it; cancelling the await leaves
                        // it inside the pinned `GracefulShutdown` until this task ends.
                        let _graceful_guard = tokio::select! {
                            guard = &mut graceful => Some(guard),
                            _ = task_shutdown_signal.recv() => {
                                debug!("Gossip service shutdown signal received");
                                None
                            }
                            broadcast_res = broadcast_task_handle.wait_for_exit() => {
                                warn!("Gossip broadcast exited because: {:?}", broadcast_res);
                                early_exit_result = Some(broadcast_res);
                                None
                            }
                        };

                        // Before the HTTP drain: the graceful stop can take
                        // the node's whole gossip stop budget.
                        info!(shutdown.phase = "chunk_fetch_stop", "Gossip shutdown phase");
                        chunk_announce.stop_fetches().await;

                        info!(
                            shutdown.phase = "server_stop_graceful",
                            "Gossip shutdown phase"
                        );
                        debug!("Sending stop signal to server handle...");
                        server_handle.stop(true).await;
                        debug!(
                            "Server handle stop signal sent, waiting for server to shut down..."
                        );

                        debug!("Shutting down gossip service tasks");
                        let mut errors: Vec<GossipError> = vec![];

                        debug!("Gossip listener stopped");

                        let mut handle_result = |res: TaskExecutionResult| match res {
                            Ok(()) => {}
                            Err(error) => errors.push(GossipError::Internal(
                                InternalGossipError::Unknown(error.to_string()),
                            )),
                        };

                        if let Some(res) = early_exit_result {
                            info!("Gossip broadcast already exited");
                            handle_result(res);
                        } else {
                            info!(shutdown.phase = "broadcast_stop", "Gossip shutdown phase");
                            info!("Stopping gossip broadcast");
                            handle_result(broadcast_task_handle.stop().await);
                        }

                        if errors.is_empty() {
                            info!("Gossip main task finished without errors");
                        } else {
                            warn!("Gossip main task finished with errors:");
                            for error in errors {
                                warn!("Error: {}", error);
                            }
                        };
                    },
                );

            info!(shutdown.phase = "server_join", "Gossip shutdown phase");
            match server.await {
                Ok(()) => {
                    info!("Gossip server stopped");
                }
                Err(error) => {
                    warn!("Gossip server shutdown error: {}", error);
                }
            };
            info!(
                shutdown.phase = "shutdown_task_join",
                "Gossip shutdown phase"
            );
            match tasks_shutdown_handle.await {
                Ok(()) => {}
                Err(error) => {
                    warn!("Gossip service shutdown error: {}", error);
                }
            };
        },
        task_executor,
    )
}

#[cfg(test)]
mod chunk_delivery_tests {
    use super::*;
    use rstest::rstest;

    #[rstest]
    #[case::push_mode(
        ChunkBroadcastMode::Push,
        false,
        ProtocolVersion::V2,
        false,
        ChunkDelivery::Push
    )]
    #[case::announce_new_peer(ChunkBroadcastMode::Announce, true, ProtocolVersion::V2, false, ChunkDelivery::Announce { fallback: true })]
    #[case::announce_remembered_404(
        ChunkBroadcastMode::Announce,
        true,
        ProtocolVersion::V2,
        true,
        ChunkDelivery::Push
    )]
    #[case::announce_v1_peer(
        ChunkBroadcastMode::Announce,
        true,
        ProtocolVersion::V1,
        false,
        ChunkDelivery::Push
    )]
    #[case::announce_disabled(
        ChunkBroadcastMode::Announce,
        false,
        ProtocolVersion::V2,
        false,
        ChunkDelivery::Push
    )]
    #[case::announce_only_new_peer(ChunkBroadcastMode::AnnounceOnly, true, ProtocolVersion::V2, false, ChunkDelivery::Announce { fallback: false })]
    #[case::announce_only_remembered_404(
        ChunkBroadcastMode::AnnounceOnly,
        true,
        ProtocolVersion::V2,
        true,
        ChunkDelivery::Skip
    )]
    #[case::announce_only_v1_peer(
        ChunkBroadcastMode::AnnounceOnly,
        true,
        ProtocolVersion::V1,
        false,
        ChunkDelivery::Skip
    )]
    #[case::announce_only_disabled(
        ChunkBroadcastMode::AnnounceOnly,
        false,
        ProtocolVersion::V2,
        false,
        ChunkDelivery::Skip
    )]
    fn chunk_delivery_picks_one_route_per_peer(
        #[case] mode: ChunkBroadcastMode,
        #[case] announces: bool,
        #[case] version: ProtocolVersion,
        #[case] lacks_announce: bool,
        #[case] expected: ChunkDelivery,
    ) {
        assert_eq!(
            chunk_delivery(mode, announces, version, lacks_announce),
            expected
        );
    }
}
