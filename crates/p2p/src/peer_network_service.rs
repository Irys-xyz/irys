use crate::wire_types::{GossipResponse, RejectionReason};
use crate::{
    GossipClient, GossipError,
    gossip_client::{GossipClientError, PeerHealth},
};
use eyre::{Report, Result as EyreResult};
use futures::{StreamExt as _, future::BoxFuture, stream::FuturesUnordered};
use irys_database::DatabaseProvider;
use irys_database::db::IrysDatabaseExt as _;
use irys_database::reth_db::DatabaseError;
use irys_database::{delete_peer_list_item, insert_peer_list_item};
use irys_domain::{PeerEvent, PeerList, ScoreDecreaseReason, ScoreIncreaseReason};
use irys_types::v2::GossipDataRequestV2;
use irys_types::{
    AnnouncementFinishedMessage, Config, HandshakeMessage, HandshakeRequest, HandshakeRequestV2,
    IrysPeerId, NetworkConfigWithDefaults as _, PeerAddress, PeerFilterMode, PeerListItem,
    PeerNetworkError, PeerNetworkSender, PeerNetworkServiceMessage, PeerResponse, ProtocolVersion,
    RejectedResponse, RethPeerInfo, TokioServiceHandle, build_user_agent, get_version,
};
use irys_utils::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
use moka::sync::Cache;
use rand::prelude::SliceRandom as _;
use reth::tasks::shutdown::{Shutdown, signal};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::runtime::Handle;
use tokio::sync::Mutex;
use tokio::sync::{broadcast, mpsc::UnboundedReceiver};
use tokio::time::{MissedTickBehavior, interval, sleep};
use tracing::{Instrument as _, debug, error, info, instrument, warn};

const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
const INACTIVE_PEERS_HEALTH_CHECK_INTERVAL: Duration = Duration::from_secs(10);
/// Bounded rather than one task per peer: after a restart the inactive set is
/// the entire peer list.
const INACTIVE_PEERS_HEALTH_CHECK_CONCURRENCY: usize = 16;
/// Under [`INACTIVE_PEERS_HEALTH_CHECK_INTERVAL`] so passes cannot overlap. A
/// pass therefore covers a prefix; the sync service's hydration sweep is what
/// eventually reaches every peer.
const INACTIVE_PEERS_HEALTH_CHECK_BUDGET: Duration = Duration::from_secs(8);
const SUCCESSFUL_ANNOUNCEMENT_CACHE_TTL: Duration = Duration::from_secs(30);

fn send_message_and_log_error(sender: &PeerNetworkSender, message: PeerNetworkServiceMessage) {
    if let Err(error) = sender.send(message) {
        error!(
            "Failed to send message to peer network service: {:?}",
            error
        );
    }
}

/// Report the outcome of an announcement attempt for `api_address`.
///
/// `handle_announcement_finished` owns both the retry decision and the release
/// of the `currently_running_announcements` latch, so every terminal path of an
/// announcement must come through here.
fn report_announcement_finished(
    sender: &PeerNetworkSender,
    api_address: SocketAddr,
    gossip_address: SocketAddr,
    success: bool,
    retry: bool,
) {
    send_message_and_log_error(
        sender,
        PeerNetworkServiceMessage::AnnouncementFinished(AnnouncementFinishedMessage {
            peer_api_address: api_address,
            peer_gossip_address: gossip_address,
            success,
            retry,
        }),
    );
}
type RethPeerSender = Arc<dyn Fn(RethPeerInfo) -> BoxFuture<'static, ()> + Send + Sync>;
struct PeerNetworkService {
    shutdown: Shutdown,
    msg_rx: UnboundedReceiver<PeerNetworkServiceMessage>,
    inner: Arc<PeerNetworkServiceInner>,
    flush_interval: Duration,
}

struct PeerNetworkServiceInner {
    peer_list: PeerList,
    state: Mutex<PeerNetworkServiceState>,
    sender: PeerNetworkSender,
    runtime_handle: tokio::runtime::Handle,
}

struct PeerNetworkServiceState {
    db: DatabaseProvider,
    currently_running_announcements: HashSet<SocketAddr>,
    successful_announcements: Cache<SocketAddr, AnnouncementFinishedMessage>,
    failed_announcements: HashMap<SocketAddr, AnnouncementFinishedMessage>,
    /// Peers evicted on a chain/network mismatch, staged for deletion by the
    /// next `flush`. Routing the delete through `flush` (the sole peer-DB
    /// writer) keeps it from racing with the snapshot insert and resurrecting
    /// the peer.
    pending_db_removals: HashSet<IrysPeerId>,
    gossip_client: GossipClient,
    chain_id: u64,
    peer_address: PeerAddress,
    reth_peer_sender: RethPeerSender,
    config: Config,

    // Per-node handshake/backoff state
    handshake_failures: HashMap<SocketAddr, u32>,
    blocklist_until: HashMap<SocketAddr, std::time::Instant>,
    peers_limit: usize,
    handshake_semaphore: Arc<tokio::sync::Semaphore>,
}

struct HandshakeTask {
    api_address: SocketAddr,
    gossip_address: SocketAddr,
    inner: Arc<PeerNetworkServiceInner>,
    is_trusted_peer: bool,
    peer_filter_mode: PeerFilterMode,
    peer_list: PeerList,
    gossip_client: GossipClient,
    sender: PeerNetworkSender,
    semaphore: Arc<tokio::sync::Semaphore>,
    peers_limit: usize,
}
#[derive(Debug, Clone)]
pub enum PeerListServiceError {
    DatabaseNotConnected,
    Database(DatabaseError),
    PostVersionError(String),
    PeerHandshakeRejected(RejectedResponse),
    NoPeersAvailable,
    InternalSendError(String),
    FailedToRequestData(String),
}
impl From<DatabaseError> for PeerListServiceError {
    fn from(err: DatabaseError) -> Self {
        Self::Database(err)
    }
}

impl From<Report> for PeerListServiceError {
    fn from(err: Report) -> Self {
        Self::Database(DatabaseError::Other(err.to_string()))
    }
}
fn build_peer_address(config: &Config) -> PeerAddress {
    PeerAddress {
        gossip: format!(
            "{}:{}",
            config
                .node_config
                .gossip
                .public_ip(&config.node_config.network_defaults),
            config.node_config.gossip.public_port
        )
        .parse()
        .expect("valid SocketAddr expected"),
        api: format!(
            "{}:{}",
            config
                .node_config
                .http
                .public_ip(&config.node_config.network_defaults),
            config.node_config.http.public_port
        )
        .parse()
        .expect("valid SocketAddr expected"),
        execution: RethPeerInfo {
            peering_tcp_addr: format!(
                "{}:{}",
                config
                    .node_config
                    .reth
                    .network
                    .public_ip(&config.node_config.network_defaults),
                config.node_config.reth.network.public_port
            )
            .parse()
            .expect("valid SocketAddr expected"),
            peer_id: config.node_config.reth.network.peer_id,
        },
    }
}
impl PeerNetworkServiceState {
    fn create_handshake_request_v1(&self) -> HandshakeRequest {
        let mut handshake_request = HandshakeRequest {
            address: self.peer_address,
            chain_id: self.chain_id,
            protocol_version: ProtocolVersion::V1,
            user_agent: Some(build_user_agent("irys", &get_version().to_string())),
            ..HandshakeRequest::default()
        };
        self.config
            .irys_signer()
            .sign_p2p_handshake_v1(&mut handshake_request)
            .expect("Failed to sign handshake request");
        handshake_request
    }

    fn create_handshake_request_v2(&self) -> HandshakeRequestV2 {
        let peer_id = self.config.peer_id();
        let mut handshake_request = HandshakeRequestV2 {
            address: self.peer_address,
            chain_id: self.chain_id,
            peer_id,
            protocol_version: ProtocolVersion::V2,
            user_agent: Some(build_user_agent("irys", &get_version().to_string())),
            consensus_config_hash: self.config.consensus.keccak256_hash(),
            ..HandshakeRequestV2::default()
        };
        self.config
            .irys_signer()
            .sign_p2p_handshake_v2(&mut handshake_request)
            .expect("Failed to sign handshake request");
        handshake_request
    }
}

impl PeerNetworkServiceInner {
    fn new(
        db: DatabaseProvider,
        config: Config,
        reth_peer_sender: RethPeerSender,
        peer_list: PeerList,
        sender: PeerNetworkSender,
        runtime_handle: tokio::runtime::Handle,
        circuit_breaker: CircuitBreakerManager<IrysPeerId>,
    ) -> Self {
        let peer_address = build_peer_address(&config);
        let peers_limit = config.node_config.p2p_handshake.max_peers_per_response;
        let handshake_semaphore = Arc::new(tokio::sync::Semaphore::new(
            config.node_config.p2p_handshake.max_concurrent_handshakes,
        ));

        let state = PeerNetworkServiceState {
            db,
            currently_running_announcements: HashSet::new(),
            successful_announcements: Cache::builder()
                .time_to_live(SUCCESSFUL_ANNOUNCEMENT_CACHE_TTL)
                .build(),
            failed_announcements: HashMap::new(),
            pending_db_removals: HashSet::new(),
            gossip_client: GossipClient::with_circuit_breaker(
                Duration::from_secs(5),
                config.node_config.miner_address(),
                config.peer_id(),
                runtime_handle.clone(),
                config.node_config.max_peer_response_bytes,
                config.consensus.chunk_size,
                circuit_breaker,
            ),
            chain_id: config.consensus.chain_id,
            peer_address,
            reth_peer_sender,
            config,
            handshake_failures: HashMap::new(),
            blocklist_until: HashMap::new(),
            peers_limit,
            handshake_semaphore,
        };

        Self {
            peer_list,
            state: Mutex::new(state),
            sender,
            runtime_handle,
        }
    }

    async fn flush(&self) -> Result<(), PeerListServiceError> {
        // `flush` is the only writer of the peer DB. It stores the current
        // persistent peers and applies the staged deletes in one transaction.
        //
        // Take the snapshot and the removals under one state lock. Gossip
        // scoring does not take this lock, so the peer-list copy and its
        // deletes share one peer-list write lock. Eviction removes the peer
        // from the cache and then stages the delete, both under this lock.
        // An evicted peer is therefore never in the snapshot.
        //
        // Drop every removal whose id is in the snapshot. A failed flush
        // puts those ids back into the service set. A later promotion clears
        // only the peer-list set, so the id can name a live peer. Deleting
        // that id would drop the row while the peer stays in memory.
        //
        // Release the lock before the DB write. An eviction during that write
        // can store the peer for one more flush. The cache eviction already
        // applies, and the next flush deletes the row.
        let (db, persistable_peers, removals) = {
            let mut state = self.state.lock().await;
            let db = state.db.clone();
            let (persistable_peers, peer_list_removals) =
                self.peer_list.snapshot_persistable_and_take_removals();
            let mut removals = std::mem::take(&mut state.pending_db_removals);
            removals.extend(peer_list_removals);
            // `persistable_peers` is a `Vec`. Removals are few, so scan it.
            removals.retain(|peer_id| !persistable_peers.iter().any(|(id, _)| id == peer_id));
            (db, persistable_peers, removals)
        };

        let result = db
            .update_scoped(|tx| {
                for (peer_id, peer) in persistable_peers.iter() {
                    insert_peer_list_item(tx, peer_id, peer).map_err(PeerListServiceError::from)?;
                }
                for peer_id in &removals {
                    delete_peer_list_item(tx, peer_id).map_err(PeerListServiceError::from)?;
                }
                Ok::<(), PeerListServiceError>(())
            })
            .map_err(PeerListServiceError::Database)
            .and_then(|inner| inner);

        // A failed flush must not silently drop staged removals: re-stage them
        // (merge, so evictions staged during the lock-free write survive) for the
        // next flush to retry. Deletes are idempotent.
        if result.is_err() {
            self.state.lock().await.pending_db_removals.extend(removals);
        }
        result
    }

    fn increase_peer_score(&self, peer_id: &IrysPeerId, reason: ScoreIncreaseReason) {
        self.peer_list
            .increase_peer_score_by_peer_id(peer_id, reason);
    }

    fn decrease_peer_score(&self, peer_id: &IrysPeerId, reason: ScoreDecreaseReason) {
        self.peer_list
            .decrease_peer_score_by_peer_id(peer_id, reason);
    }

    async fn create_handshake_request_v1(&self) -> HandshakeRequest {
        let state = self.state.lock().await;
        state.create_handshake_request_v1()
    }

    async fn create_handshake_request_v2(&self) -> HandshakeRequestV2 {
        let state = self.state.lock().await;
        state.create_handshake_request_v2()
    }

    fn sender(&self) -> PeerNetworkSender {
        self.sender.clone()
    }

    fn peer_list(&self) -> PeerList {
        self.peer_list.clone()
    }
}
impl PeerNetworkService {
    fn new(
        shutdown: Shutdown,
        msg_rx: UnboundedReceiver<PeerNetworkServiceMessage>,
        inner: Arc<PeerNetworkServiceInner>,
        flush_interval: Duration,
    ) -> Self {
        Self {
            shutdown,
            msg_rx,
            inner,
            flush_interval,
        }
    }

    async fn start(mut self) -> EyreResult<()> {
        info!("starting peer network service");

        let sender = self.inner.sender();
        let peer_list = self.inner.peer_list();

        let trusted_peers = peer_list.trusted_peer_api_to_gossip_addresses();
        Self::trusted_peers_handshake_task(sender.clone(), trusted_peers);

        let initial_peers: HashMap<IrysPeerId, PeerListItem> = peer_list
            .all_peers()
            .iter()
            .map(|(peer_id, peer)| (*peer_id, peer.clone()))
            .collect();
        Self::spawn_announce_yourself_to_all_peers_task(initial_peers, sender.clone());

        let mut flush_interval = interval(self.flush_interval);
        flush_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut health_interval = interval(INACTIVE_PEERS_HEALTH_CHECK_INTERVAL);
        health_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                _ = &mut self.shutdown => {
                    info!("Shutdown signal received for peer network service");
                    break;
                }
                maybe_msg = self.msg_rx.recv() => {
                    match maybe_msg {
                        Some(msg) => self.handle_message(msg).await,
                        None => {
                            warn!("Peer network service channel closed");
                            break;
                        }
                    }
                }
                _ = flush_interval.tick() => {
                    if let Err(err) = self.inner.flush().await {
                        error!("Failed to flush the peer list to the database: {:?}", err);
                    }
                }
                _ = health_interval.tick() => {
                    self.run_inactive_peers_health_check().await;
                }
            }
        }

        Ok(())
    }

    async fn handle_message(&self, msg: PeerNetworkServiceMessage) {
        match msg {
            PeerNetworkServiceMessage::AnnounceYourselfToPeer(peer) => {
                self.handle_announce_peer(peer).await;
            }
            PeerNetworkServiceMessage::Handshake(handshake) => {
                self.handle_handshake_request(handshake).await;
            }
            PeerNetworkServiceMessage::AnnouncementFinished(result) => {
                self.handle_announcement_finished(result).await;
            }
            PeerNetworkServiceMessage::RequestDataFromNetwork {
                data_request,
                use_trusted_peers_only,
                response,
                retries,
            } => {
                self.handle_request_data_from_network(
                    data_request,
                    use_trusted_peers_only,
                    response,
                    retries,
                )
                .await;
            }
        }
    }

    async fn run_inactive_peers_health_check(&self) {
        let inactive_peers = self.inner.peer_list().inactive_peers();
        if inactive_peers.is_empty() {
            return;
        }

        let gossip_client = {
            let state = self.inner.state.lock().await;
            state.gossip_client.clone()
        };
        let sender_inner = self.inner.clone();
        let peer_list = self.inner.peer_list();
        let runtime_handle = sender_inner.runtime_handle.clone();

        // Spawned, not awaited: the caller is the service select loop, which
        // also dispatches peer messages and the DB flush.
        runtime_handle.spawn(async move {
            let probes =
                futures::stream::iter(inactive_peers.into_iter().map(|(peer_id, peer)| {
                    let client = gossip_client.clone();
                    let peer_list = peer_list.clone();
                    let inner_clone = sender_inner.clone();
                    async move {
                        match client
                            .check_health(&peer_id, peer.address, peer.protocol_version, &peer_list)
                            .await
                        {
                            Ok(PeerHealth::Healthy) => {
                                debug!("Peer {:?} is online", peer_id);
                                peer_list.set_is_online_by_peer_id(&peer_id, true);
                                inner_clone
                                    .increase_peer_score(&peer_id, ScoreIncreaseReason::Online);
                            }
                            Ok(PeerHealth::AnsweredNotServing) => {
                                // The peer answered. Stay online and do not
                                // raise the score. It is not serving gossip,
                                // is rate limiting, or needs a handshake.
                                debug!(
                                    "Peer {:?} answered but is not serving gossip, is rate limiting, or needs a handshake",
                                    peer_id
                                );
                                peer_list.set_is_online_by_peer_id(&peer_id, true);
                            }
                            Ok(PeerHealth::Unhealthy) => {
                                debug!("Peer {:?} is offline", peer_id);
                                peer_list.set_is_online_by_peer_id(&peer_id, false);
                                inner_clone.decrease_peer_score(
                                    &peer_id,
                                    ScoreDecreaseReason::Offline(
                                        "Health check reported the peer as unhealthy".to_string(),
                                    ),
                                );
                            }
                            Err(GossipClientError::HealthCheck(url, status)) => {
                                let message = format!(
                                    "Peer {:?} ({}) health check failed with status {}",
                                    peer_id, url, status
                                );
                                debug!("{message}");
                                peer_list.set_is_online_by_peer_id(&peer_id, false);
                                inner_clone.decrease_peer_score(
                                    &peer_id,
                                    ScoreDecreaseReason::NetworkError(message),
                                );
                            }
                            Err(err) => {
                                error!("Failed to check health of peer {:?}: {:?}", peer_id, err);
                            }
                        }
                    }
                    .instrument(tracing::info_span!("peer_health_check", %peer_id))
                }))
                .buffer_unordered(INACTIVE_PEERS_HEALTH_CHECK_CONCURRENCY);

            // Expiry drops the stream, cancelling anything still in flight —
            // bounded without an in-flight latch to leak.
            if tokio::time::timeout(
                INACTIVE_PEERS_HEALTH_CHECK_BUDGET,
                probes.for_each(|()| std::future::ready(())),
            )
            .await
            .is_err()
            {
                debug!(
                    "Inactive-peer health check hit its budget; the rest keep their current status"
                );
            }
        });
    }

    async fn handle_announce_peer(&self, peer: PeerListItem) {
        debug!("AnnounceYourselfToPeer message received: {:?}", peer);
        let peer_api_addr = peer.address.api;
        let peer_gossip_addr = peer.address.gossip;
        let reth_peer_info = peer.address.execution;

        let is_trusted_peer = self.inner.peer_list().is_trusted_peer(&peer_api_addr);
        let (
            gossip_client,
            peer_filter_mode,
            peer_list,
            sender,
            reth_peer_sender,
            peers_limit,
            inner,
        ) = {
            let state = self.inner.state.lock().await;
            (
                state.gossip_client.clone(),
                state.config.node_config.peer_filter_mode,
                self.inner.peer_list(),
                self.inner.sender(),
                state.reth_peer_sender.clone(),
                state.peers_limit,
                self.inner.clone(),
            )
        };

        self.inner
            .runtime_handle
            .spawn(Self::announce_yourself_to_address_task(
                gossip_client,
                peer_api_addr,
                peer_gossip_addr,
                inner,
                sender,
                is_trusted_peer,
                peer_filter_mode,
                peer_list,
                peers_limit,
            ));

        self.inner.runtime_handle.spawn(async move {
            (reth_peer_sender)(reth_peer_info).await;
        });
    }

    #[instrument(skip_all, fields(peer.api_address = ?handshake.api_address))]
    async fn handle_handshake_request(&self, handshake: HandshakeMessage) {
        let task = {
            let mut state = self.inner.state.lock().await;
            let api_address = handshake.api_address;
            let force_announce = handshake.force;

            if api_address == state.peer_address.api {
                debug!("Ignoring self address");
                return;
            }

            if !self.inner.peer_list().is_peer_allowed(&api_address) {
                debug!(
                    "Peer {:?} is not in whitelist, ignoring based on filter mode: {:?}",
                    api_address, state.config.node_config.peer_filter_mode
                );
                return;
            }

            if state.successful_announcements.contains_key(&api_address) && !force_announce {
                debug!("Already announced to peer {:?}", api_address);
                return;
            }

            let already_in_cache = self.inner.peer_list().contains_api_address(&api_address);
            let already_announcing = state.currently_running_announcements.contains(&api_address);

            debug!(
                peer.api_address = ?api_address,
                "Handshake request {:?}: already_in_cache={:?}, already_announcing={:?}, force={}",
                api_address, already_in_cache, already_announcing, force_announce
            );
            let needs_announce = force_announce || !already_announcing;

            debug!(
                "Handshake request {:?}: needs_announce={:?}",
                api_address, needs_announce
            );
            if !needs_announce {
                return;
            }

            if let Some(until) = state.blocklist_until.get(&api_address).copied()
                && std::time::Instant::now() < until
            {
                debug!(
                    "Peer {:?} is blacklisted until {:?}, skipping announce",
                    api_address, until
                );
                return;
            }

            debug!("Need to announce yourself to peer {:?}", api_address);
            state.currently_running_announcements.insert(api_address);

            let gossip_address = handshake.gossip_address;

            HandshakeTask {
                api_address,
                gossip_address,
                inner: self.inner.clone(),
                is_trusted_peer: self.inner.peer_list().is_trusted_peer(&api_address),
                peer_filter_mode: state.config.node_config.peer_filter_mode,
                peer_list: self.inner.peer_list(),
                gossip_client: state.gossip_client.clone(),
                sender: self.inner.sender(),
                semaphore: state.handshake_semaphore.clone(),
                peers_limit: state.peers_limit,
            }
        };

        self.spawn_handshake_task(task);
    }

    fn spawn_handshake_task(&self, task: HandshakeTask) {
        let semaphore = task.semaphore.clone();
        self.inner.runtime_handle.spawn(async move {
            let _permit = semaphore.acquire().await.expect("semaphore closed");
            Self::announce_yourself_to_address_task(
                task.gossip_client,
                task.api_address,
                task.gossip_address,
                task.inner,
                task.sender,
                task.is_trusted_peer,
                task.peer_filter_mode,
                task.peer_list,
                task.peers_limit,
            )
            .await;
        });
    }
    async fn handle_announcement_finished(&self, msg: AnnouncementFinishedMessage) {
        let (retry_backoff, api_address) = {
            let mut state = self.inner.state.lock().await;

            if !msg.success && msg.retry {
                state
                    .currently_running_announcements
                    .remove(&msg.peer_api_address);

                let attempts = {
                    let entry = state
                        .handshake_failures
                        .entry(msg.peer_api_address)
                        .or_insert(0);
                    *entry += 1;
                    *entry
                };

                if attempts >= state.config.node_config.p2p_handshake.max_retries {
                    let until = std::time::Instant::now()
                        + std::time::Duration::from_secs(
                            state.config.node_config.p2p_handshake.blocklist_ttl_secs,
                        );
                    state.blocklist_until.insert(msg.peer_api_address, until);
                    state.handshake_failures.remove(&msg.peer_api_address);
                    debug!(
                        "Peer {:?} blacklisted until {:?} after {} failures",
                        msg.peer_api_address, until, attempts
                    );
                    (None, msg.peer_api_address)
                } else {
                    let backoff_secs = (1_u64 << (attempts - 1))
                        .saturating_mul(state.config.node_config.p2p_handshake.backoff_base_secs)
                        .min(state.config.node_config.p2p_handshake.backoff_cap_secs);
                    let backoff = std::time::Duration::from_secs(backoff_secs);
                    debug!(
                        "Waiting for {:?} to try to announce yourself again (attempt {})",
                        backoff, attempts
                    );
                    (Some(backoff), msg.peer_api_address)
                }
            } else if !msg.success && !msg.retry {
                state.failed_announcements.insert(msg.peer_api_address, msg);
                state
                    .currently_running_announcements
                    .remove(&msg.peer_api_address);
                (None, msg.peer_api_address)
            } else {
                state
                    .successful_announcements
                    .insert(msg.peer_api_address, msg);
                state
                    .currently_running_announcements
                    .remove(&msg.peer_api_address);
                state.handshake_failures.remove(&msg.peer_api_address);
                state.blocklist_until.remove(&msg.peer_api_address);
                (None, msg.peer_api_address)
            }
        };

        if let Some(delay) = retry_backoff {
            let sender = self.inner.sender();
            self.inner.runtime_handle.spawn(async move {
                sleep(delay).await;
                send_message_and_log_error(
                    &sender,
                    PeerNetworkServiceMessage::Handshake(HandshakeMessage {
                        api_address,
                        gossip_address: msg.peer_gossip_address,
                        force: false,
                    }),
                );
            });
        }
    }
    async fn handle_request_data_from_network(
        &self,
        data_request: GossipDataRequestV2,
        use_trusted_peers_only: bool,
        response: tokio::sync::oneshot::Sender<Result<(), PeerNetworkError>>,
        retries: u8,
    ) {
        let (gossip_client, peer_list, sender, top_active_window, sample_size) = {
            let state = self.inner.state.lock().await;
            (
                state.gossip_client.clone(),
                self.inner.peer_list(),
                self.inner.sender(),
                state.config.node_config.p2p_pull.top_active_window,
                state.config.node_config.p2p_pull.sample_size,
            )
        };

        self.inner.runtime_handle.spawn(async move {
            let result = Self::request_data_from_network_task(
                gossip_client,
                peer_list,
                sender,
                data_request,
                use_trusted_peers_only,
                retries,
                top_active_window,
                sample_size,
            )
            .await;

            let send_result = match result {
                Ok(()) => response.send(Ok(())),
                Err(err) => response.send(Err(PeerNetworkError::OtherInternalError(format!(
                    "{:?}",
                    err
                )))),
            };

            if let Err(send_err) = send_result {
                error!(
                    "Failed to send response for network data request: {:?}",
                    send_err
                );
            }
        });
    }
    async fn request_data_from_network_task(
        gossip_client: GossipClient,
        peer_list: PeerList,
        sender: PeerNetworkSender,
        data_request: GossipDataRequestV2,
        use_trusted_peers_only: bool,
        retries: u8,
        top_active_window: usize,
        sample_size: usize,
    ) -> Result<(), PeerListServiceError> {
        let mut peers = if use_trusted_peers_only {
            peer_list.online_trusted_peers()
        } else {
            peer_list.top_active_peers(Some(top_active_window), None)
        };

        peers.shuffle(&mut rand::thread_rng());
        peers.truncate(sample_size);

        if peers.is_empty() {
            return Err(PeerListServiceError::NoPeersAvailable);
        }

        let mut last_error = None;
        let mut retryable_peers = peers.clone();

        for attempt in 1..=retries {
            if retryable_peers.is_empty() {
                break;
            }

            let current_round = retryable_peers.clone();
            let mut futs = FuturesUnordered::new();

            for peer in current_round {
                let gc = gossip_client.clone();
                let dr = data_request.clone();
                let pl = peer_list.clone();
                futs.push(async move {
                    let peer_id = peer.0;
                    let res = gc
                        .make_get_data_request_and_update_the_score(&peer, dr, &pl)
                        .await;
                    (peer_id, peer, res)
                });
            }

            let mut next_retryable = Vec::new();

            while let Some((peer_id, peer, result)) = futs.next().await {
                match result {
                    Ok(GossipResponse::Accepted(has)) => {
                        if has {
                            info!(
                                "Successfully requested {:?} from peer {}",
                                data_request, peer_id
                            );
                            return Ok(());
                        } else {
                            debug!("Peer {} doesn't have {:?}", peer_id, data_request);
                            next_retryable.push(peer);
                        }
                    }
                    Ok(GossipResponse::Rejected(reason)) => {
                        warn!(
                            "Peer {} rejected data request {:?}: {:?}",
                            peer_id, data_request, reason
                        );
                        match reason {
                            RejectionReason::HandshakeRequired(reason) => {
                                warn!(
                                    "Peer {} requires a handshake before requesting data: {:?}",
                                    peer_id, reason
                                );
                                last_error = Some(GossipError::PeerNetwork(
                                    PeerNetworkError::FailedToRequestData(
                                        "Peer requires a handshake".to_string(),
                                    ),
                                ));
                                send_message_and_log_error(
                                    &sender,
                                    PeerNetworkServiceMessage::Handshake(HandshakeMessage {
                                        api_address: peer.1.address.api,
                                        gossip_address: peer.1.address.gossip,
                                        force: true,
                                    }),
                                );
                            }
                            RejectionReason::GossipDisabled => {
                                last_error = Some(GossipError::PeerNetwork(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Peer {:?} has gossip disabled",
                                        peer_id
                                    )),
                                ));
                            }
                            RejectionReason::InvalidData => {
                                last_error = Some(GossipError::PeerNetwork(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Peer {:?} reported invalid data for request {:?}",
                                        peer_id, data_request
                                    )),
                                ));
                            }
                            RejectionReason::RateLimited => {
                                last_error = Some(GossipError::PeerNetwork(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Peer {:?} rate limited the request {:?}",
                                        peer_id, data_request
                                    )),
                                ));
                            }
                            RejectionReason::UnableToVerifyOrigin => {
                                last_error = Some(GossipError::PeerNetwork(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Peer {:?} unable to verify our origin of request {:?}",
                                        peer_id, data_request
                                    )),
                                ));
                            }
                            RejectionReason::InvalidCredentials
                            | RejectionReason::ProtocolMismatch
                            | RejectionReason::ChainIdMismatch => {
                                last_error = Some(GossipError::PeerNetwork(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Peer {:?} rejected data request {:?} with {:?}",
                                        peer_id, data_request, reason
                                    )),
                                ));
                            }
                            RejectionReason::UnsupportedProtocolVersion(unsupported_version) => {
                                last_error = Some(GossipError::PeerNetwork(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Peer {:?} has unsupported protocol version {}",
                                        peer_id, unsupported_version
                                    )),
                                ));
                            }
                            RejectionReason::UnsupportedFeature => {
                                last_error = Some(GossipError::PeerNetwork(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Peer {:?} does not support requested feature for {:?}",
                                        peer_id, data_request
                                    )),
                                ));
                            }
                        }
                    }
                    Err(err) => {
                        last_error = Some(err);
                        warn!(
                            "Failed to fetch {:?} from peer {:?} (attempt {}/{}): {:?}",
                            data_request,
                            peer_id,
                            attempt,
                            retries,
                            last_error.as_ref().unwrap()
                        );
                        next_retryable.push(peer);
                    }
                }
            }

            retryable_peers = next_retryable;

            if attempt != retries {
                sleep(Duration::from_millis(50)).await;
            }
        }

        Err(PeerListServiceError::FailedToRequestData(format!(
            "Failed to fetch {:?} after trying {} peers: {:?}",
            data_request, sample_size, last_error
        )))
    }
    fn trusted_peers_handshake_task(
        sender: PeerNetworkSender,
        trusted_peers_api_to_gossip_addresses: HashMap<SocketAddr, SocketAddr>,
    ) {
        for (api_address, gossip_address) in trusted_peers_api_to_gossip_addresses {
            send_message_and_log_error(
                &sender,
                PeerNetworkServiceMessage::Handshake(HandshakeMessage {
                    api_address,
                    gossip_address,
                    force: true,
                }),
            );
        }
    }

    fn spawn_announce_yourself_to_all_peers_task(
        known_peers: HashMap<IrysPeerId, PeerListItem>,
        sender: PeerNetworkSender,
    ) {
        for (_peer_id, peer) in known_peers {
            send_message_and_log_error(
                &sender,
                PeerNetworkServiceMessage::AnnounceYourselfToPeer(peer),
            );
        }
    }
    #[instrument(level = "info", skip_all, fields(%api_address, %gossip_address))]
    async fn announce_yourself_to_address_task(
        gossip_client: GossipClient,
        api_address: SocketAddr,
        gossip_address: SocketAddr,
        inner: Arc<PeerNetworkServiceInner>,
        sender: PeerNetworkSender,
        is_trusted_peer: bool,
        peer_filter_mode: PeerFilterMode,
        peer_list: PeerList,
        peers_limit: usize,
    ) {
        match Self::announce_yourself_to_address(
            gossip_client,
            api_address,
            gossip_address,
            inner,
            sender.clone(),
            is_trusted_peer,
            peer_filter_mode,
            peer_list,
            peers_limit,
        )
        .await
        {
            Ok(()) => {
                debug!("Successfully announced yourself to address {}", api_address);
            }
            Err(err) => {
                warn!(
                    "Failed to announce yourself to address {}: {:?}",
                    api_address, err
                );
            }
        }
    }

    async fn announce_yourself_to_address(
        gossip_client: GossipClient,
        api_address: SocketAddr,
        gossip_address: SocketAddr,
        inner: Arc<PeerNetworkServiceInner>,
        sender: PeerNetworkSender,
        is_trusted_peer: bool,
        peer_filter_mode: PeerFilterMode,
        peer_list: PeerList,
        peers_limit: usize,
    ) -> Result<(), PeerListServiceError> {
        // Every terminal path below must report through `AnnouncementFinished`.
        // `handle_announcement_finished` owns both the retry/backoff decision and
        // the `currently_running_announcements` release, so a path that returns
        // without reporting leaves the address latched as "announcement in
        // flight" for the rest of the process: `needs_announce` then stays false
        // and this peer is never announced to again. A peer that is merely
        // unreachable at startup would become permanently unreachable — and a
        // node whose public address changes between restarts depends on this
        // announcement to be reachable at all.
        let peer_protocol_versions = match gossip_client
            .get_protocol_versions(PeerAddress {
                gossip: gossip_address,
                ..Default::default()
            })
            .await
        {
            Ok(versions) => versions,
            Err(e) => {
                warn!(
                    "Failed to get protocol versions from gossip address {}: {}",
                    gossip_address, e
                );
                // Transport failure — the peer may simply be down or restarting,
                // so this is retryable and the backoff/blocklist ladder applies.
                report_announcement_finished(&sender, api_address, gossip_address, false, true);
                return Err(PeerListServiceError::PostVersionError(e.to_string()));
            }
        };

        let our_supported_versions = irys_types::ProtocolVersion::supported_versions_u32();

        // Find the intersection of supported versions
        let mut common_versions: Vec<u32> = peer_protocol_versions
            .iter()
            .filter(|v| our_supported_versions.contains(v))
            .copied()
            .collect();

        if common_versions.is_empty() {
            warn!(
                "Peer at {} has no compatible protocol versions. Peer supports: {:?}, We support: {:?}",
                gossip_address, peer_protocol_versions, our_supported_versions
            );
            // Not retryable: the peer's supported set is a property of its build,
            // not a transient condition. Report anyway so the in-flight latch is
            // released and a later forced handshake can proceed.
            report_announcement_finished(&sender, api_address, gossip_address, false, false);
            return Err(PeerListServiceError::PostVersionError(format!(
                "Peer {} has no compatible protocol versions",
                gossip_address
            )));
        }

        // Use the highest common version
        common_versions.sort_unstable();
        let negotiated_protocol_version = *common_versions.last().unwrap();

        debug!(
            "Negotiated protocol version {} with peer {} (peer supports: {:?}, we support: {:?})",
            negotiated_protocol_version,
            gossip_address,
            peer_protocol_versions,
            our_supported_versions
        );

        let protocol_version: irys_types::ProtocolVersion = match negotiated_protocol_version
            .try_into()
        {
            Ok(version) => version,
            Err(e) => {
                // A version we advertised but cannot map is a local inconsistency,
                // not a peer fault; retrying cannot change the outcome.
                report_announcement_finished(&sender, api_address, gossip_address, false, false);
                return Err(PeerListServiceError::PostVersionError(format!(
                    "negotiated unknown protocol version with {}: {}",
                    gossip_address, e
                )));
            }
        };

        // Create the appropriate handshake based on a negotiated version
        let peer_response_result = match protocol_version {
            ProtocolVersion::V1 => {
                let handshake_request = inner.create_handshake_request_v1().await;
                gossip_client
                    .post_handshake_v1(gossip_address, handshake_request)
                    .await
            }
            ProtocolVersion::V2 => {
                let handshake_request = inner.create_handshake_request_v2().await;
                gossip_client
                    .post_handshake_v2(gossip_address, handshake_request)
                    .await
            }
        }
        .map_err(|e| {
            warn!(
                "Failed to announce yourself to gossip address {}: {}",
                gossip_address, e
            );
            PeerListServiceError::PostVersionError(e.to_string())
        });

        // A transport-level Ok still carries either an Accepted or a Rejected
        // handshake; only an Accepted is a real success. Defer the
        // success/failure `AnnouncementFinished` notification to the match below
        // so a rejection (e.g. NetworkMismatch) is never recorded in
        // `successful_announcements`.
        let peer_response = match peer_response_result {
            Ok(peer_response) => peer_response,
            Err(error) => {
                debug!(
                    "Retrying to announce yourself to address {}: {:?}",
                    api_address, error
                );
                report_announcement_finished(&sender, api_address, gossip_address, false, true);
                return Err(error);
            }
        };

        match peer_response {
            PeerResponse::Accepted(mut accepted_peers) => {
                // An accepted handshake is the only real success.
                report_announcement_finished(&sender, api_address, gossip_address, true, false);

                let observed_hash = if protocol_version == ProtocolVersion::V1 {
                    None
                } else {
                    Some(accepted_peers.consensus_config_hash)
                };
                peer_list.observe_handshake(
                    api_address,
                    Some(accepted_peers.version.clone()),
                    observed_hash,
                );

                // The consensus-config hash is advisory: for V2
                // peers, log a mismatch but keep the accepted handshake. V1 peers
                // do not carry the hash and use zero as a compatibility value.
                if protocol_version != ProtocolVersion::V1 {
                    let our_hash = inner.state.lock().await.config.consensus.keccak256_hash();
                    if accepted_peers.consensus_config_hash != our_hash {
                        error!(
                            "Consensus config mismatch with peer at {}! ours={} theirs={}",
                            gossip_address, our_hash, accepted_peers.consensus_config_hash,
                        );
                    }
                }

                if is_trusted_peer && peer_filter_mode == PeerFilterMode::TrustedAndHandshake {
                    let peer_addresses: Vec<SocketAddr> =
                        accepted_peers.peers.iter().map(|p| p.api).collect();
                    debug!(
                        "Adding {} peers from trusted peer handshake to whitelist: {:?}",
                        peer_addresses.len(),
                        peer_addresses
                    );
                    peer_list.add_peers_to_whitelist(peer_addresses);
                }

                accepted_peers.peers.shuffle(&mut rand::thread_rng());
                let limit = peers_limit;
                if accepted_peers.peers.len() > limit {
                    accepted_peers.peers.truncate(limit);
                }
                for peer in accepted_peers.peers {
                    send_message_and_log_error(
                        &sender,
                        PeerNetworkServiceMessage::Handshake(HandshakeMessage {
                            api_address: peer.api,
                            gossip_address: peer.gossip,
                            force: false,
                        }),
                    );
                }
                Ok(())
            }
            PeerResponse::Rejected(rejected_response) => {
                // A rejection is a terminal failure, not a success: report it so
                // it is not cached in `successful_announcements` (which would
                // suppress future announce attempts as if it had succeeded).
                // retry=false because re-announcing won't change the peer's mind.
                report_announcement_finished(&sender, api_address, gossip_address, false, false);

                // A chain_id mismatch (mapped to NetworkMismatch) means the peer
                // is on a different network. The gossip data plane trusts cache
                // membership, not handshake outcome, so we must evict the peer
                // rather than leave it cached and trusted. The DB delete is
                // staged for `flush` (the sole peer-DB writer) so it cannot race
                // with the snapshot insert and resurrect the peer.
                //
                // Remove from the cache and stage the delete under the same state
                // lock `flush` takes, so flush never observes a half-applied
                // eviction (cache-removed but not staged, or vice versa).
                {
                    let mut state = inner.state.lock().await;
                    if let Some(peer_id) =
                        evict_peer_on_network_mismatch(&peer_list, api_address, &rejected_response)
                    {
                        state.pending_db_removals.insert(peer_id);
                    }
                }
                Err(PeerListServiceError::PeerHandshakeRejected(
                    rejected_response,
                ))
            }
        }
    }
}

/// On a terminal network-membership rejection (a `chain_id` mismatch is surfaced
/// as [`RejectionReason::NetworkMismatch`]), evict the peer from the in-memory
/// cache and return its id so the caller can stage it for deletion by `flush`.
/// The gossip data plane (`check_peer_v*`) trusts cache membership rather than
/// handshake outcome, so a peer we can no longer peer with must be removed from
/// the cache — not merely left un-handshaked. The DB delete is deferred to
/// `flush` (the sole peer-DB writer) so it cannot race with the snapshot insert
/// and resurrect the peer. Returns `None` for any other rejection reason.
fn evict_peer_on_network_mismatch(
    peer_list: &PeerList,
    api_address: SocketAddr,
    rejected: &RejectedResponse,
) -> Option<IrysPeerId> {
    if !matches!(
        rejected.reason,
        irys_types::version::RejectionReason::NetworkMismatch
    ) {
        return None;
    }
    let removed = peer_list.remove_peer_by_api_address(&api_address)?;
    warn!(
        "Evicted peer {} (mining {}) after its handshake was rejected with NetworkMismatch",
        api_address, removed.mining_address
    );
    Some(removed.peer_id)
}

pub fn spawn_peer_network_service(
    db: DatabaseProvider,
    config: &Config,
    reth_peer_sender: RethPeerSender,
    service_receiver: UnboundedReceiver<PeerNetworkServiceMessage>,
    service_sender: PeerNetworkSender,
    peer_events: broadcast::Sender<PeerEvent>,
    runtime_handle: Handle,
) -> (TokioServiceHandle, PeerList) {
    spawn_peer_network_service_with_client(
        db,
        config,
        reth_peer_sender,
        service_receiver,
        service_sender,
        peer_events,
        runtime_handle,
    )
}

/// Same as [`spawn_peer_network_service`], recording health outcomes on
/// `circuit_breaker`. The node passes the manager the pull client already
/// uses, so a health reply closes the breaker that gates pulls and pushes.
pub fn spawn_peer_network_service_with_circuit_breaker(
    db: DatabaseProvider,
    config: &Config,
    reth_peer_sender: RethPeerSender,
    service_receiver: UnboundedReceiver<PeerNetworkServiceMessage>,
    service_sender: PeerNetworkSender,
    peer_events: broadcast::Sender<PeerEvent>,
    runtime_handle: Handle,
    circuit_breaker: CircuitBreakerManager<IrysPeerId>,
) -> (TokioServiceHandle, PeerList) {
    spawn_peer_network_service_inner(
        db,
        config,
        reth_peer_sender,
        service_receiver,
        service_sender,
        peer_events,
        runtime_handle,
        circuit_breaker,
        FLUSH_INTERVAL,
    )
}

#[cfg(test)]
pub(crate) fn spawn_peer_network_service_with_flush_interval(
    db: DatabaseProvider,
    config: &Config,
    reth_peer_sender: RethPeerSender,
    service_receiver: UnboundedReceiver<PeerNetworkServiceMessage>,
    service_sender: PeerNetworkSender,
    peer_events: broadcast::Sender<PeerEvent>,
    runtime_handle: Handle,
    flush_interval: Duration,
) -> (TokioServiceHandle, PeerList) {
    spawn_peer_network_service_inner(
        db,
        config,
        reth_peer_sender,
        service_receiver,
        service_sender,
        peer_events,
        runtime_handle,
        CircuitBreakerManager::new(CircuitBreakerConfig::p2p_defaults()),
        flush_interval,
    )
}

fn spawn_peer_network_service_inner(
    db: DatabaseProvider,
    config: &Config,
    reth_peer_sender: RethPeerSender,
    service_receiver: UnboundedReceiver<PeerNetworkServiceMessage>,
    service_sender: PeerNetworkSender,
    peer_events: broadcast::Sender<PeerEvent>,
    runtime_handle: Handle,
    circuit_breaker: CircuitBreakerManager<IrysPeerId>,
    flush_interval: Duration,
) -> (TokioServiceHandle, PeerList) {
    let peer_list = PeerList::new(config, &db, service_sender.clone(), peer_events)
        .expect("Failed to load peer list data");

    let inner = Arc::new(PeerNetworkServiceInner::new(
        db,
        config.clone(),
        reth_peer_sender,
        peer_list.clone(),
        service_sender,
        runtime_handle.clone(),
        circuit_breaker,
    ));

    let (shutdown_tx, shutdown_rx) = signal();
    let service = PeerNetworkService::new(shutdown_rx, service_receiver, inner, flush_interval);

    let handle = runtime_handle.spawn(async move {
        if let Err(err) = service.start().await {
            error!("Peer network service terminated: {:?}", err);
        }
    });

    let service_handle = TokioServiceHandle {
        name: "peer_network_service".to_string(),
        handle,
        shutdown_signal: shutdown_tx,
    };

    (service_handle, peer_list)
}

pub(crate) fn spawn_peer_network_service_with_client(
    db: DatabaseProvider,
    config: &Config,
    reth_peer_sender: RethPeerSender,
    service_receiver: UnboundedReceiver<PeerNetworkServiceMessage>,
    service_sender: PeerNetworkSender,
    peer_events: broadcast::Sender<PeerEvent>,
    runtime_handle: Handle,
) -> (TokioServiceHandle, PeerList) {
    spawn_peer_network_service_with_circuit_breaker(
        db,
        config,
        reth_peer_sender,
        service_receiver,
        service_sender,
        peer_events,
        runtime_handle,
        CircuitBreakerManager::new(CircuitBreakerConfig::p2p_defaults()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::FutureExt as _;
    use irys_database::reth_db::Database as _;
    use irys_database::{DatabaseProviderTestExt as _, tables::PeerListItems, walk_all};
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::peer_list::PeerScore;
    use irys_types::{
        Config, IrysAddress, IrysPeerId, NodeConfig, PeerNetworkServiceMessage, RethPeerInfo,
    };
    use irys_utils::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
    use std::collections::{HashMap, HashSet};
    use std::io::{Read as _, Write as _};
    use std::net::{IpAddr, SocketAddr, TcpListener};
    use std::str::FromStr as _;
    use std::sync::Arc;
    use std::thread;
    use tokio::sync::Mutex as AsyncMutex;
    use tokio::test;
    use tokio::time::{Duration, sleep};

    fn create_test_peer(
        mining_addr: &str,
        gossip_port: u16,
        is_online: bool,
        custom_ip: Option<IpAddr>,
    ) -> (IrysAddress, PeerListItem) {
        let mining_addr = IrysAddress::from_str(mining_addr).expect("Invalid mining address");
        let ip = custom_ip.unwrap_or_else(|| IpAddr::from_str("127.0.0.1").expect("invalid ip"));
        let gossip_addr = SocketAddr::new(ip, gossip_port);
        let api_addr = SocketAddr::new(ip, gossip_port + 1);
        let peer_addr = PeerAddress {
            gossip: gossip_addr,
            api: api_addr,
            execution: RethPeerInfo::default(),
        };
        // Generate a different peer_id to ensure we don't rely on peer_id == mining_addr
        let peer_id = IrysPeerId::random();
        let peer = PeerListItem {
            peer_id,
            mining_address: mining_addr,
            address: peer_addr,
            reputation_score: PeerScore::new(50),
            response_time: 100,
            last_seen: 123,
            is_online,
            protocol_version: Default::default(),
            ..Default::default()
        };
        (mining_addr, peer)
    }

    fn open_db(
        path: &std::path::Path,
    ) -> (DatabaseProvider, irys_testing_utils::tempfile::TempDir) {
        let cache_dir = TempDirBuilder::new().build();
        let db = irys_database::DatabaseProvider::for_testing(path, cache_dir.path())
            .expect("open test database");
        (db, cache_dir)
    }

    struct TestHarness {
        config: Config,
        inner: Arc<PeerNetworkServiceInner>,
        service: PeerNetworkService,
        _cache_dir: irys_testing_utils::tempfile::TempDir,
    }

    impl TestHarness {
        fn new(temp_dir: &std::path::Path, config: Config) -> Self {
            Self::with_circuit_breaker(
                temp_dir,
                config,
                CircuitBreakerManager::new(CircuitBreakerConfig::p2p_defaults()),
            )
        }

        fn with_circuit_breaker(
            temp_dir: &std::path::Path,
            config: Config,
            circuit_breaker: CircuitBreakerManager<IrysPeerId>,
        ) -> Self {
            let (db, _cache_dir) = open_db(temp_dir);
            let (sender, receiver) = PeerNetworkSender::new_with_receiver();
            let reth_sender = { Arc::new(move |_info: RethPeerInfo| async move {}.boxed()) };
            let peer_list = PeerList::new(
                &config,
                &db,
                sender.clone(),
                broadcast::channel::<PeerEvent>(100).0,
            )
            .expect("peer list");
            let inner = Arc::new(PeerNetworkServiceInner::new(
                db,
                config.clone(),
                reth_sender,
                peer_list,
                sender,
                tokio::runtime::Handle::current(),
                circuit_breaker,
            ));
            let (_shutdown_tx, shutdown_rx) = signal();
            let service =
                PeerNetworkService::new(shutdown_rx, receiver, inner.clone(), FLUSH_INTERVAL);
            Self {
                config,
                inner,
                service,
                _cache_dir,
            }
        }

        fn peer_list(&self) -> PeerList {
            self.inner.peer_list()
        }
    }

    fn build_peer_list(config: &Config, db: &DatabaseProvider) -> PeerList {
        let (sender, _receiver) = PeerNetworkSender::new_with_receiver();
        PeerList::new(
            config,
            db,
            sender,
            tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
        )
        .expect("peer list")
    }

    #[test]
    async fn network_mismatch_rejection_evicts_from_cache_and_returns_id() {
        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache_dir) = open_db(temp_dir.path());
        let peer_list = build_peer_list(&config, &db);

        let (_mining, peer) = create_test_peer(
            "0x1234567890123456789012345678901234567890",
            8080,
            true,
            None,
        );
        let peer_id = peer.peer_id;
        let api = peer.address.api;
        peer_list.add_or_update_peer(peer, true);
        assert!(peer_list.peer_by_api_address(api).is_some());

        let rejected = RejectedResponse {
            reason: irys_types::version::RejectionReason::NetworkMismatch,
            message: None,
            retry_after: None,
        };
        let evicted = evict_peer_on_network_mismatch(&peer_list, api, &rejected);

        assert_eq!(
            evicted,
            Some(peer_id),
            "a chain/network-mismatch rejection should evict the peer and return its id for staged DB removal"
        );
        assert!(
            peer_list.peer_by_api_address(api).is_none(),
            "the peer should be removed from the cache"
        );
    }

    #[test]
    async fn non_network_rejection_retains_peer() {
        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache_dir) = open_db(temp_dir.path());
        let peer_list = build_peer_list(&config, &db);

        let (_mining, peer) = create_test_peer(
            "0x1234567890123456789012345678901234567890",
            8080,
            true,
            None,
        );
        let api = peer.address.api;
        peer_list.add_or_update_peer(peer, true);

        let rejected = RejectedResponse {
            reason: irys_types::version::RejectionReason::InternalError,
            message: None,
            retry_after: None,
        };
        let evicted = evict_peer_on_network_mismatch(&peer_list, api, &rejected);

        assert!(
            evicted.is_none(),
            "a non-network rejection must not evict the peer"
        );
        assert!(
            peer_list.peer_by_api_address(api).is_some(),
            "a non-network rejection must not evict the peer from the cache"
        );
    }

    #[test]
    async fn flush_deletes_pending_removals_without_resurrecting() {
        use irys_database::reth_db::transaction::DbTx as _;

        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);
        let peer_list = harness.peer_list();
        let db = harness.inner.state.lock().await.db.clone();

        let (_mining, peer) = create_test_peer(
            "0x1234567890123456789012345678901234567890",
            8080,
            true,
            None,
        );
        let peer_id = peer.peer_id;
        let api = peer.address.api;
        // Evict first, then stage the delete on the service set. The peer is
        // not in the snapshot, so flush must delete the row.
        peer_list.add_or_update_peer(peer.clone(), true);
        db.update_scoped(|tx| insert_peer_list_item(tx, &peer_id, &peer))
            .expect("db tx")
            .expect("insert peer");
        assert!(peer_list.remove_peer_by_api_address(&api).is_some());
        assert!(
            !peer_list.persistable_peers().contains_key(&peer_id),
            "an evicted peer is not in the snapshot"
        );
        harness
            .inner
            .state
            .lock()
            .await
            .pending_db_removals
            .insert(peer_id);

        harness.inner.flush().await.expect("flush");

        assert!(
            db.view_eyre(|tx| Ok(tx.get::<PeerListItems>(peer_id)?.is_none()))
                .unwrap(),
            "an evicted peer staged for removal must be deleted by flush"
        );
    }

    /// A failed flush puts the id back into the service removal set. Promotion
    /// clears only the peer-list set, so the peer can be live in the snapshot
    /// while that id is still staged. Flush must keep the row.
    #[test]
    async fn restaged_removal_keeps_the_row_of_a_peer_still_in_the_snapshot() {
        use irys_database::reth_db::transaction::DbTx as _;
        use irys_types::PeerListItemInner;

        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);
        let peer_list = harness.peer_list();
        let db = harness.inner.state.lock().await.db.clone();

        let (_mining, peer) = create_test_peer(
            "0x4444444444444444444444444444444444444444",
            8080,
            true,
            None,
        );
        let peer_id = peer.peer_id;
        let gossip = peer.address.gossip;
        peer_list.add_or_update_peer(peer.clone(), true);
        db.update_scoped(|tx| insert_peer_list_item(tx, &peer_id, &peer))
            .expect("db tx")
            .expect("insert peer");
        assert!(
            peer_list.persistable_peers().contains_key(&peer_id),
            "the peer is in the persistable snapshot"
        );
        // Same set a failed flush writes. Insert it directly.
        harness
            .inner
            .state
            .lock()
            .await
            .pending_db_removals
            .insert(peer_id);

        harness.inner.flush().await.expect("flush");

        let stored_gossip = db
            .view_eyre(|tx| {
                Ok(tx.get::<PeerListItems>(peer_id)?.map(|item| {
                    let inner: PeerListItemInner = item.into();
                    inner.address.gossip
                }))
            })
            .expect("read peer row");
        assert_eq!(
            stored_gossip,
            Some(gossip),
            "flush must keep the row of a live peer whose delete was only re-staged"
        );
    }

    /// A mining-key change drops the persistent row. Flush deletes it. Staking
    /// the new key writes that key back.
    #[test]
    async fn flush_replaces_a_persistent_row_when_the_mining_key_changes() {
        use irys_database::reth_db::transaction::DbTx as _;
        use irys_types::PeerListItemInner;

        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);
        let peer_list = harness.peer_list();
        let (old_mining, mut peer) = create_test_peer(
            "0x1111111111111111111111111111111111111111",
            8080,
            true,
            None,
        );
        let peer_id = peer.peer_id;
        peer_list.add_or_update_peer(peer.clone(), true);
        harness.inner.flush().await.expect("flush");

        let db = harness.inner.state.lock().await.db.clone();
        let stored_mining = || {
            db.view_eyre(|tx| {
                Ok(tx.get::<PeerListItems>(peer_id)?.map(|item| {
                    let inner: PeerListItemInner = item.into();
                    inner.mining_address
                }))
            })
            .expect("read peer row")
        };
        assert_eq!(stored_mining(), Some(Some(old_mining)));

        let new_mining = IrysAddress::from([9_u8; 20]);
        peer.mining_address = new_mining;
        peer_list.add_or_update_peer(peer.clone(), false);
        harness
            .inner
            .flush()
            .await
            .expect("flush after the key change");
        assert_eq!(
            stored_mining(),
            None,
            "flush deletes the persistent row while the new key is unstaked"
        );

        peer_list.add_or_update_peer(peer, true);
        harness.inner.flush().await.expect("flush after the stake");
        assert_eq!(
            stored_mining(),
            Some(Some(new_mining)),
            "flush stores the staked key"
        );
    }

    /// A demoted row stays out of the persistent cache until the new key is
    /// staked. Score bumps and a same-key refresh do not put it back.
    /// An ordinary unstaked peer still promotes; that path is
    /// `test_staked_unstaked_peer_flush_behavior`.
    #[test]
    async fn score_does_not_restore_a_demoted_row() {
        use irys_database::reth_db::transaction::DbTx as _;
        use irys_types::PeerListItemInner;

        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);
        let peer_list = harness.peer_list();
        let (_old_mining, mut peer) = create_test_peer(
            "0x1111111111111111111111111111111111111111",
            8080,
            true,
            None,
        );
        let peer_id = peer.peer_id;
        peer_list.add_or_update_peer(peer.clone(), true);
        harness.inner.flush().await.expect("flush");

        let new_mining = IrysAddress::from([9_u8; 20]);
        peer.mining_address = new_mining;
        peer_list.add_or_update_peer(peer.clone(), false);
        harness
            .inner
            .flush()
            .await
            .expect("flush deletes the old persistent row");

        peer_list.add_or_update_peer(peer.clone(), false);
        for _ in 0..30 {
            peer_list.increase_peer_score(&new_mining, ScoreIncreaseReason::Online);
        }

        assert!(
            peer_list.temporary_peers().contains(&peer_id),
            "score must not move a demoted row back to the persistent cache"
        );
        assert!(
            !peer_list.persistable_peers().contains_key(&peer_id),
            "a demoted row is stored again only when the new key is staked"
        );

        harness
            .inner
            .flush()
            .await
            .expect("flush after the score threshold");
        let db = harness.inner.state.lock().await.db.clone();
        let stored_mining = db
            .view_eyre(|tx| {
                Ok(tx.get::<PeerListItems>(peer_id)?.map(|item| {
                    let inner: PeerListItemInner = item.into();
                    inner.mining_address
                }))
            })
            .expect("read peer row");
        assert_eq!(
            stored_mining, None,
            "flush must not store the unstaked key after the score threshold"
        );

        let reloaded = build_peer_list(&harness.config, &db);
        assert!(
            reloaded.peer_by_id(&peer_id).is_none(),
            "restart must not load the demoted row as a peer"
        );

        peer_list.add_or_update_peer(peer, true);
        harness.inner.flush().await.expect("flush after the stake");
        let stored_after_stake = db
            .view_eyre(|tx| {
                Ok(tx.get::<PeerListItems>(peer_id)?.map(|item| {
                    let inner: PeerListItemInner = item.into();
                    inner.mining_address
                }))
            })
            .expect("read peer row after stake");
        assert_eq!(stored_after_stake, Some(Some(new_mining)));
    }

    /// A demoted row is staged for deletion. Moving that gossip socket to
    /// another peer id and back must leave the delete staged. Flush removes
    /// the old persistent key, and a restart must not load it.
    #[test]
    async fn peer_id_round_trip_keeps_a_demoted_row_deleted() {
        use irys_database::reth_db::transaction::DbTx as _;
        use irys_types::PeerListItemInner;

        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);
        let peer_list = harness.peer_list();
        let (_old_mining, mut peer) = create_test_peer(
            "0x1111111111111111111111111111111111111111",
            8080,
            true,
            None,
        );
        let peer_id = peer.peer_id;
        peer_list.add_or_update_peer(peer.clone(), true);
        harness.inner.flush().await.expect("flush");

        let new_mining = IrysAddress::from([9_u8; 20]);
        peer.mining_address = new_mining;
        peer_list.add_or_update_peer(peer.clone(), false);

        let mut other = peer.clone();
        other.peer_id = IrysPeerId::random();
        peer_list.add_or_update_peer(other, false);
        peer_list.add_or_update_peer(peer, false);

        harness
            .inner
            .flush()
            .await
            .expect("flush after the peer id round trip");
        let db = harness.inner.state.lock().await.db.clone();
        let stored_mining = db
            .view_eyre(|tx| {
                Ok(tx.get::<PeerListItems>(peer_id)?.map(|item| {
                    let inner: PeerListItemInner = item.into();
                    inner.mining_address
                }))
            })
            .expect("read peer row");
        assert_eq!(
            stored_mining, None,
            "flush must delete the old persistent key after a peer id round trip"
        );

        let reloaded = build_peer_list(&harness.config, &db);
        assert!(
            reloaded.peer_by_id(&peer_id).is_none(),
            "restart must not load the old persistent key"
        );
    }

    /// An ordinary unstaked peer changes id and changes back on one socket
    /// before flush. The returned id stays staged for deletion. Score
    /// promotion must cancel that delete, or flush removes the row it just
    /// earned and a restart loses it.
    #[test]
    async fn score_promotion_keeps_a_peer_id_that_round_tripped_before_flush() {
        use irys_database::reth_db::transaction::DbTx as _;
        use irys_types::PeerListItemInner;

        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);
        let peer_list = harness.peer_list();
        let (mining, peer) = create_test_peer(
            "0x2222222222222222222222222222222222222222",
            8080,
            true,
            None,
        );
        let returned_id = peer.peer_id;
        peer_list.add_or_update_peer(peer.clone(), false);

        let mut away = peer.clone();
        away.peer_id = IrysPeerId::random();
        peer_list.add_or_update_peer(away, false);
        peer_list.add_or_update_peer(peer, false);

        assert!(
            peer_list.temporary_peers().contains(&returned_id),
            "the round trip leaves the peer in purgatory"
        );
        assert!(
            !peer_list.persistable_peers().contains_key(&returned_id),
            "the peer is not persistent before the score threshold"
        );
        assert!(
            peer_list.test_has_pending_db_removal(&returned_id),
            "the round trip stages the returned id for deletion"
        );

        for _ in 0..40 {
            if peer_list.persistable_peers().contains_key(&returned_id) {
                break;
            }
            peer_list.increase_peer_score(&mining, ScoreIncreaseReason::Online);
        }
        assert!(
            peer_list.persistable_peers().contains_key(&returned_id),
            "score promotion moves the peer into the persistent cache"
        );
        assert!(
            !peer_list.test_has_pending_db_removal(&returned_id),
            "score promotion clears the staged delete before flush"
        );

        harness.inner.flush().await.expect("flush after promotion");
        let db = harness.inner.state.lock().await.db.clone();
        let stored_mining = db
            .view_eyre(|tx| {
                Ok(tx.get::<PeerListItems>(returned_id)?.map(|item| {
                    let inner: PeerListItemInner = item.into();
                    inner.mining_address
                }))
            })
            .expect("read peer row");
        assert_eq!(
            stored_mining,
            Some(Some(mining)),
            "flush must store the promoted peer"
        );

        let reloaded = build_peer_list(&harness.config, &db);
        assert_eq!(
            reloaded
                .peer_by_id(&returned_id)
                .map(|peer| peer.mining_address),
            Some(mining),
            "a restart must load the promoted peer"
        );
    }

    /// P is on disk. Its socket moves to Q, which stages a delete of P. P
    /// rejoins on another socket and stays in purgatory. Promotion before the
    /// snapshot stores P's new socket. Promotion between the row copy and the
    /// delete take must not cancel the delete: the disk keeps Q's socket and
    /// drops the old P row.
    #[test]
    async fn promotion_on_either_side_of_the_flush_snapshot_keeps_one_socket_row() {
        use irys_database::reth_db::transaction::DbTx as _;
        use irys_types::PeerListItemInner;

        fn promote(peer_list: &PeerList, peer_id: IrysPeerId) {
            for _ in 0..40 {
                if peer_list.persistable_peers().contains_key(&peer_id) {
                    return;
                }
                peer_list.increase_peer_score_by_peer_id(&peer_id, ScoreIncreaseReason::Online);
            }
        }

        fn stored_gossip(db: &DatabaseProvider, peer_id: IrysPeerId) -> Option<SocketAddr> {
            db.view_eyre(|tx| {
                Ok(tx.get::<PeerListItems>(peer_id)?.map(|item| {
                    let inner: PeerListItemInner = item.into();
                    inner.address.gossip
                }))
            })
            .expect("read peer row")
        }

        async fn stage() -> (
            TestHarness,
            irys_testing_utils::tempfile::TempDir,
            IrysPeerId,
            IrysPeerId,
            SocketAddr,
            SocketAddr,
        ) {
            let temp_dir = TempDirBuilder::new().build();
            let config = Config::new_with_random_peer_id(NodeConfig::testing());
            let harness = TestHarness::new(temp_dir.path(), config);
            let peer_list = harness.peer_list();
            let (_mining, peer) = create_test_peer(
                "0x3333333333333333333333333333333333333333",
                8080,
                true,
                None,
            );
            let old_id = peer.peer_id;
            let old_gossip = peer.address.gossip;
            peer_list.add_or_update_peer(peer.clone(), true);
            harness.inner.flush().await.expect("flush the original row");

            let mut moved = peer.clone();
            moved.peer_id = IrysPeerId::random();
            let new_id = moved.peer_id;
            peer_list.add_or_update_peer(moved, false);

            let mut rejoined = peer;
            rejoined.address.gossip.set_port(9090);
            rejoined.address.api.set_port(9091);
            let new_gossip = rejoined.address.gossip;
            peer_list.add_or_update_peer(rejoined, false);

            assert!(
                peer_list.temporary_peers().contains(&old_id),
                "the returning id stays in purgatory"
            );
            assert!(
                peer_list.persistable_peers().contains_key(&new_id),
                "the socket's new id is persistent"
            );
            assert!(
                !peer_list.persistable_peers().contains_key(&old_id),
                "the returning id is not in the snapshot yet"
            );
            (harness, temp_dir, old_id, new_id, old_gossip, new_gossip)
        }

        let (before, db_dir, old_id, new_id, old_gossip, new_gossip) = stage().await;
        promote(&before.peer_list(), old_id);
        before.inner.flush().await.expect("flush after promotion");
        // The harness still owns this environment. Drop it and keep the
        // directory, then open a new provider on the same path.
        drop(before);
        {
            let (db, _reopen_cache) = open_db(db_dir.path());
            assert_eq!(
                stored_gossip(&db, old_id),
                Some(new_gossip),
                "promotion before the snapshot stores the new socket"
            );
            assert_eq!(
                stored_gossip(&db, new_id),
                Some(old_gossip),
                "the id that took the socket stays on that socket"
            );
        }

        let (after, db_dir, old_id, new_id, old_gossip, _new_gossip) = stage().await;
        let config = after.config.clone();
        let peer_list = after.peer_list();
        let lock_held = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = std::sync::Arc::clone(&lock_held);
        let probe = peer_list.clone();
        peer_list.test_set_between_snapshot_reads(move || {
            // A free lock means this is not between the two snapshot reads.
            // Finish the promotion so a gap there cancels the staged delete.
            let blocked = probe.test_try_write_would_block();
            observed.store(blocked, std::sync::atomic::Ordering::SeqCst);
            if !blocked {
                promote(&probe, old_id);
            }
        });
        after
            .inner
            .flush()
            .await
            .expect("flush with a promotion between the snapshot reads");
        assert!(
            lock_held.load(std::sync::atomic::Ordering::SeqCst),
            "the snapshot write lock must block the promotion"
        );
        // Same as the first half: the live environment must be gone before
        // a second provider opens this path.
        drop(after);
        let (db, _reopen_cache) = open_db(db_dir.path());
        assert_eq!(
            stored_gossip(&db, old_id),
            None,
            "promotion after the snapshot must not keep the old socket row"
        );
        assert_eq!(
            stored_gossip(&db, new_id),
            Some(old_gossip),
            "the id that took the socket is still stored"
        );
        let reloaded = build_peer_list(&config, &db);
        assert!(
            reloaded.peer_by_id(&old_id).is_none(),
            "a restart must not load the old socket beside the new id"
        );
        assert_eq!(
            reloaded.peer_by_id(&new_id).map(|peer| peer.address.gossip),
            Some(old_gossip),
            "a restart loads one row for that socket"
        );
    }

    /// A demotion follows the row onto the new peer id. Raising that id's
    /// score must not put it back into the persistent cache.
    #[test]
    async fn stake_guard_follows_a_demoted_row_onto_its_new_peer_id() {
        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);
        let peer_list = harness.peer_list();
        let (_old_mining, mut peer) = create_test_peer(
            "0x1111111111111111111111111111111111111111",
            8080,
            true,
            None,
        );
        peer_list.add_or_update_peer(peer.clone(), true);
        harness.inner.flush().await.expect("flush");

        let new_mining = IrysAddress::from([9_u8; 20]);
        peer.mining_address = new_mining;
        peer_list.add_or_update_peer(peer.clone(), false);

        let mut moved = peer;
        moved.peer_id = IrysPeerId::random();
        let moved_id = moved.peer_id;
        peer_list.add_or_update_peer(moved, false);

        for _ in 0..40 {
            peer_list.increase_peer_score(&new_mining, ScoreIncreaseReason::Online);
        }

        assert!(
            peer_list.temporary_peers().contains(&moved_id),
            "the stake guard must keep the demoted row in purgatory after the id change"
        );
        assert!(
            !peer_list.persistable_peers().contains_key(&moved_id),
            "score must not restore a demoted row on its new peer id"
        );
    }

    #[test]
    async fn flush_deletes_v1_row_orphaned_when_loading_the_same_gossip_socket() {
        use irys_database::reth_db::transaction::DbTx as _;
        use irys_types::ProtocolVersion;
        use std::net::{Ipv4Addr, SocketAddrV4};
        use std::time::{SystemTime, UNIX_EPOCH};

        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache_dir) = open_db(temp_dir.path());
        let mining = IrysAddress::from([0x4A; 20]);
        let v1_id = IrysPeerId::from(mining);
        let v2_id = IrysPeerId::from([0xB2; 20]);
        let gossip = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(89, 35, 53, 102), 9009));
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;

        let make_item = |peer_id: IrysPeerId, api_port: u16, last_seen: u64| PeerListItem {
            peer_id,
            mining_address: mining,
            address: PeerAddress {
                gossip,
                api: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(89, 35, 53, 102), api_port)),
                execution: RethPeerInfo::default(),
            },
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            response_time: 0,
            last_seen,
            is_online: true,
            protocol_version: ProtocolVersion::V2,
            ..Default::default()
        };
        let v1 = make_item(v1_id, 80, now);
        let v2 = make_item(v2_id, 8080, now + 1);

        db.update_scoped(|tx| {
            insert_peer_list_item(tx, &v1_id, &v1)?;
            insert_peer_list_item(tx, &v2_id, &v2)?;
            Ok::<(), eyre::Report>(())
        })
        .expect("db tx")
        .expect("insert peers");
        drop(db);

        let harness = TestHarness::new(temp_dir.path(), config);
        assert_eq!(harness.peer_list().peer_count(), 1);
        assert!(harness.peer_list().peer_by_id(&v1_id).is_none());
        assert!(harness.peer_list().peer_by_id(&v2_id).is_some());

        harness.inner.flush().await.expect("flush");

        let db = harness.inner.state.lock().await.db.clone();
        assert!(
            db.view_eyre(|tx| Ok(tx.get::<PeerListItems>(v1_id)?.is_none()))
                .unwrap(),
            "the leftover V1 peer_id must be deleted so restart does not reload the duplicate"
        );
        assert!(
            db.view_eyre(|tx| Ok(tx.get::<PeerListItems>(v2_id)?.is_some()))
                .unwrap(),
            "the generated peer_id row must remain"
        );
    }

    #[test]
    async fn test_add_peer() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config: Config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache_dir) = open_db(temp_dir.path());
        let (sender, _receiver) = PeerNetworkSender::new_with_receiver();
        let peer_list = PeerList::new(
            &config,
            &db,
            sender,
            tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
        )
        .expect("peer list");
        let (_mining_addr, peer) = create_test_peer(
            "0x1234567890123456789012345678901234567890",
            8080,
            true,
            None,
        );
        peer_list.add_or_update_peer(peer.clone(), true);
        assert_eq!(
            peer_list
                .peer_by_gossip_address(peer.address.gossip)
                .expect("peer exists"),
            peer
        );
        assert!(peer_list.all_known_peers().contains(&peer.address));
    }

    #[test]
    async fn test_active_peers_request() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config: Config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache_dir) = open_db(temp_dir.path());
        let (sender, _receiver) = PeerNetworkSender::new_with_receiver();
        let peer_list = PeerList::new(
            &config,
            &db,
            sender,
            tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
        )
        .expect("peer list");
        let (_mining_addr1, mut peer1) = create_test_peer(
            "0x1111111111111111111111111111111111111111",
            8081,
            true,
            None,
        );
        let (_mining_addr2, mut peer2) = create_test_peer(
            "0x2222222222222222222222222222222222222222",
            8082,
            true,
            None,
        );
        let (_mining_addr3, peer3) = create_test_peer(
            "0x3333333333333333333333333333333333333333",
            8083,
            false,
            None,
        );
        peer1.reputation_score.increase_online();
        peer1.reputation_score.increase_online();
        peer2.reputation_score.increase_online();
        peer_list.add_or_update_peer(peer1.clone(), true);
        peer_list.add_or_update_peer(peer2.clone(), true);
        peer_list.add_or_update_peer(peer3, true);
        let active = peer_list.top_active_peers(Some(2), Some(HashSet::new()));
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].1, peer1);
        assert_eq!(active[1].1, peer2);
    }

    #[test]
    async fn test_initial_handshake_with_trusted_peers() {
        let (sender, mut receiver) = PeerNetworkSender::new_with_receiver();
        let peers: HashMap<SocketAddr, SocketAddr> = vec![
            (
                "127.0.0.1:25001".parse().unwrap(),
                "127.0.0.1:25001".parse().unwrap(),
            ),
            (
                "127.0.0.1:25002".parse().unwrap(),
                "127.0.0.1:25002".parse().unwrap(),
            ),
        ]
        .into_iter()
        .collect();
        PeerNetworkService::trusted_peers_handshake_task(sender, peers);
        let mut messages = Vec::new();
        while let Ok(msg) = receiver.try_recv() {
            messages.push(msg);
        }
        assert_eq!(messages.len(), 2);
        for msg in messages {
            match msg {
                PeerNetworkServiceMessage::Handshake(handshake) => assert!(handshake.force),
                other => panic!("unexpected message: {:?}", other),
            }
        }
    }

    #[test]
    async fn test_announce_yourself_to_all_peers() {
        let (sender, mut receiver) = PeerNetworkSender::new_with_receiver();
        let peer1 = create_test_peer(
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            9001,
            true,
            None,
        )
        .1;
        let peer2 = create_test_peer(
            "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            9002,
            true,
            None,
        )
        .1;
        let known_peers = HashMap::from([
            (
                IrysPeerId::from(IrysAddress::repeat_byte(0xAA)),
                peer1.clone(),
            ),
            (
                IrysPeerId::from(IrysAddress::repeat_byte(0xBB)),
                peer2.clone(),
            ),
        ]);
        PeerNetworkService::spawn_announce_yourself_to_all_peers_task(known_peers, sender);
        let mut api_addrs = Vec::new();
        while let Ok(message) = receiver.try_recv() {
            match message {
                PeerNetworkServiceMessage::AnnounceYourselfToPeer(peer) => {
                    api_addrs.push(peer.address.api);
                }
                other => panic!("unexpected message: {:?}", other),
            }
        }
        api_addrs.sort();
        let mut expected = vec![peer1.address.api, peer2.address.api];
        expected.sort();
        assert_eq!(api_addrs, expected);
    }

    /// Announce to `gossip_address` with the api address latched as in flight,
    /// and return the reported outcome plus whether the latch was released.
    async fn announce_and_release_latch(
        harness: &TestHarness,
        api_address: SocketAddr,
        gossip_address: SocketAddr,
    ) -> (AnnouncementFinishedMessage, bool) {
        let (sender, mut receiver) = PeerNetworkSender::new_with_receiver();
        let (gossip_client, peers_limit, peer_filter_mode) = {
            let mut state = harness.inner.state.lock().await;
            state.currently_running_announcements.insert(api_address);
            (
                state.gossip_client.clone(),
                state.peers_limit,
                state.config.node_config.peer_filter_mode,
            )
        };

        let result = PeerNetworkService::announce_yourself_to_address(
            gossip_client,
            api_address,
            gossip_address,
            Arc::clone(&harness.inner),
            sender,
            false,
            peer_filter_mode,
            harness.peer_list(),
            peers_limit,
        )
        .await;
        assert!(result.is_err(), "the announcement must fail");

        let reported = match receiver.try_recv() {
            Ok(PeerNetworkServiceMessage::AnnouncementFinished(msg)) => msg,
            other => panic!("expected an AnnouncementFinished report, got {:?}", other),
        };

        harness.service.handle_announcement_finished(reported).await;
        let released = !harness
            .inner
            .state
            .lock()
            .await
            .currently_running_announcements
            .contains(&api_address);
        (reported, released)
    }

    /// A peer that is merely down must stay announceable: the transport failure
    /// is reported as retryable, which releases the in-flight latch and counts
    /// an attempt on the backoff ladder. Without the report the address stays
    /// latched for the rest of the process and the peer is never retried.
    #[test]
    async fn unreachable_peer_announcement_releases_latch_and_counts_a_retry() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config: Config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);

        // Nothing is listening on this port, so fetching protocol versions
        // fails at the transport.
        let unreachable: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let (reported, released) =
            announce_and_release_latch(&harness, unreachable, unreachable).await;

        assert!(!reported.success);
        assert!(reported.retry, "a peer that is down is retryable");
        assert!(released, "the in-flight latch must be released");
        assert_eq!(
            harness
                .inner
                .state
                .lock()
                .await
                .handshake_failures
                .get(&unreachable)
                .copied(),
            Some(1),
            "the failure must count towards the backoff ladder"
        );
    }

    /// A peer with no protocol version in common is a permanent mismatch, not a
    /// transient one: the report must release the latch (so a later forced
    /// handshake can run) while asking for no retry.
    #[test]
    async fn incompatible_peer_announcement_releases_latch_without_retry() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config: Config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);

        let server = crate::tests::util::FakeGossipServer::new();
        server.set_protocol_versions(vec![u32::MAX]);
        let gossip_address = server.spawn();
        let api_address: SocketAddr = "127.0.0.1:2".parse().unwrap();

        let (reported, released) =
            announce_and_release_latch(&harness, api_address, gossip_address).await;

        assert!(!reported.success);
        assert!(!reported.retry, "a version mismatch cannot be retried away");
        assert!(released, "the in-flight latch must be released");
        assert!(
            harness
                .inner
                .state
                .lock()
                .await
                .failed_announcements
                .contains_key(&api_address),
            "the outcome must be recorded as failed, not successful"
        );
    }

    #[test]
    async fn test_handshake_blacklist_after_max_retries() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config: Config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);
        let target: SocketAddr = "127.0.0.1:18080".parse().unwrap();
        let max_retries = harness.config.node_config.p2p_handshake.max_retries;
        for _ in 0..max_retries {
            harness
                .service
                .handle_announcement_finished(AnnouncementFinishedMessage {
                    peer_api_address: target,
                    peer_gossip_address: target,
                    success: false,
                    retry: true,
                })
                .await;
        }
        let blocklisted = harness
            .inner
            .state
            .lock()
            .await
            .blocklist_until
            .contains_key(&target);
        assert!(blocklisted);
    }

    #[test]
    async fn test_periodic_flush() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config: Config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache_dir) = open_db(temp_dir.path());
        let (sender, receiver) = PeerNetworkSender::new_with_receiver();
        let reth_calls = Arc::new(AsyncMutex::new(Vec::new()));
        let reth_sender = {
            let reth_calls = reth_calls.clone();
            Arc::new(move |info: RethPeerInfo| {
                let reth_calls = reth_calls.clone();
                async move {
                    reth_calls.lock().await.push(info);
                }
                .boxed()
            })
        };
        let runtime_handle = tokio::runtime::Handle::current();
        let (service_handle, peer_list) = spawn_peer_network_service_with_flush_interval(
            db.clone(),
            &config,
            reth_sender,
            receiver,
            sender,
            tokio::sync::broadcast::channel::<PeerEvent>(100).0,
            runtime_handle,
            Duration::from_millis(20),
        );
        let (_addr, peer) = create_test_peer(
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            9100,
            true,
            None,
        );
        peer_list.add_or_update_peer(peer.clone(), true);
        sleep(Duration::from_millis(80)).await;
        let TokioServiceHandle {
            shutdown_signal,
            handle,
            ..
        } = service_handle;
        shutdown_signal.fire();
        let _ = handle.await;
        let read_tx = db.tx().expect("tx");
        let items = walk_all::<PeerListItems, _>(&read_tx).expect("walk");
        assert_eq!(items.len(), 1);
        // Convert from the database format back to PeerListItem
        let peer_id = items[0].0;
        let inner: irys_types::PeerListItemInner = items[0].1.clone().into();
        let peer_item = PeerListItem::from_inner(inner, peer_id);
        assert_eq!(peer_item.address.api, peer.address.api);
    }

    #[test]
    async fn test_load_from_database() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config: Config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache_dir) = open_db(temp_dir.path());
        let (sender, receiver) = PeerNetworkSender::new_with_receiver();
        let runtime_handle = tokio::runtime::Handle::current();
        let reth_sender = { Arc::new(move |_info: RethPeerInfo| async {}.boxed()) };
        let (service_handle, peer_list) = spawn_peer_network_service_with_flush_interval(
            db.clone(),
            &config,
            reth_sender.clone(),
            receiver,
            sender,
            tokio::sync::broadcast::channel::<PeerEvent>(100).0,
            runtime_handle.clone(),
            Duration::from_millis(20),
        );
        let (_addr1, peer1) = create_test_peer(
            "0x1111111111111111111111111111111111111111",
            9200,
            true,
            None,
        );
        let (_addr2, peer2) = create_test_peer(
            "0x2222222222222222222222222222222222222222",
            9202,
            true,
            None,
        );
        peer_list.add_or_update_peer(peer1.clone(), true);
        peer_list.add_or_update_peer(peer2.clone(), true);
        sleep(Duration::from_millis(80)).await;
        let TokioServiceHandle {
            shutdown_signal,
            handle,
            ..
        } = service_handle;
        shutdown_signal.fire();
        let _ = handle.await;
        let (sender2, receiver2) = PeerNetworkSender::new_with_receiver();
        let (new_handle, new_peer_list) = spawn_peer_network_service(
            db,
            &config,
            reth_sender,
            receiver2,
            sender2,
            tokio::sync::broadcast::channel::<PeerEvent>(100).0,
            runtime_handle,
        );
        assert!(
            new_peer_list
                .peer_by_gossip_address(peer1.address.gossip)
                .is_some()
        );
        assert!(
            new_peer_list
                .peer_by_gossip_address(peer2.address.gossip)
                .is_some()
        );
        let TokioServiceHandle {
            shutdown_signal,
            handle,
            ..
        } = new_handle;
        shutdown_signal.fire();
        let _ = handle.await;
    }

    #[test]
    async fn test_wait_for_active_peer() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config: Config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache_dir) = open_db(temp_dir.path());
        let (sender, _receiver) = PeerNetworkSender::new_with_receiver();
        let peer_list = PeerList::new(
            &config,
            &db,
            sender,
            tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
        )
        .expect("peer list");
        let wait_list = peer_list.clone();
        let wait_handle = tokio::spawn(async move {
            wait_list
                .wait_for_active_peers(1, Duration::from_secs(2))
                .await
        });
        sleep(Duration::from_millis(50)).await;
        let (_mining_addr, peer) = create_test_peer(
            "0x4444444444444444444444444444444444444444",
            9300,
            true,
            None,
        );
        peer_list.add_or_update_peer(peer.clone(), true);
        let count = wait_handle.await.expect("wait task");
        assert!(count >= 1, "expected at least 1 active peer, got {count}");
        let active = peer_list.top_active_peers(None, None);
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].1, peer);
    }

    #[test]
    async fn test_wait_for_active_peer_no_peers() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config: Config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache_dir) = open_db(temp_dir.path());
        let (sender, _receiver) = PeerNetworkSender::new_with_receiver();
        let peer_list = PeerList::new(
            &config,
            &db,
            sender,
            tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
        )
        .expect("peer list");
        let count = peer_list
            .wait_for_active_peers(1, Duration::from_millis(200))
            .await;
        assert_eq!(count, 0, "wait should return count=0 when no peers");
    }

    #[test]
    async fn test_staked_unstaked_peer_flush_behavior() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let mut node_config = NodeConfig::testing();
        node_config.trusted_peers = vec![];
        let config = Config::new_with_random_peer_id(node_config);
        let harness = TestHarness::new(temp_dir.path(), config);
        let (_staked_mining_addr, staked_peer) = create_test_peer(
            "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            9400,
            true,
            None,
        );
        let (unstaked_mining_addr, unstaked_peer) = create_test_peer(
            "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            9402,
            true,
            None,
        );
        let staked_peer_id = staked_peer.peer_id;
        let unstaked_peer_id = unstaked_peer.peer_id;
        harness
            .peer_list()
            .add_or_update_peer(staked_peer.clone(), true);
        harness
            .peer_list()
            .add_or_update_peer(unstaked_peer.clone(), false);
        harness.inner.flush().await.expect("flush");
        let persistable = harness.peer_list().persistable_peers();
        assert!(persistable.contains_key(&staked_peer_id));
        assert!(!persistable.contains_key(&unstaked_peer_id));
        for _ in 0..31 {
            harness
                .peer_list()
                .increase_peer_score(&unstaked_mining_addr, ScoreIncreaseReason::Online);
        }
        harness.inner.flush().await.expect("second flush");
        let persistable_after = harness.peer_list().persistable_peers();
        assert!(persistable_after.contains_key(&unstaked_peer_id));
    }

    #[test]
    async fn should_be_able_to_handshake_if_removed_from_purgatory() {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config: Config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache_dir) = open_db(temp_dir.path());
        let (sender, _receiver) = PeerNetworkSender::new_with_receiver();
        let peer_list = PeerList::new(
            &config,
            &db,
            sender,
            tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
        )
        .expect("peer list");
        let (mining_addr, peer) = create_test_peer(
            "0x9999999999999999999999999999999999999999",
            9500,
            true,
            None,
        );
        let peer_id = peer.peer_id;
        peer_list.add_or_update_peer(peer.clone(), false);
        assert!(peer_list.temporary_peers().contains(&peer_id));
        // Unstaked peers are evicted from purgatory only when their reputation
        // score crosses the active threshold (`PeerScore::ACTIVE_THRESHOLD`).
        // BogusData decrements by 5; INITIAL is 50; the threshold is 10; so
        // 9 decrements take the score from 50 → 5 (< 10). One decrement is
        // not enough — the previous "single signal evicts" policy let an
        // honest overload churn unstaked peers.
        for _ in 0..9 {
            peer_list
                .decrease_peer_score(&mining_addr, ScoreDecreaseReason::BogusData("test".into()));
        }
        assert!(!peer_list.temporary_peers().contains(&peer_id));
        peer_list.add_or_update_peer(peer, false);
        assert!(peer_list.temporary_peers().contains(&peer_id));
    }

    /// One HTTP response, then the socket closes. The path is ignored: the
    /// health client builds `/gossip/v2/health` itself.
    fn spawn_one_json_reply(body: String) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind health reply");
        let port = listener.local_addr().expect("local addr").port();
        let _join = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept health probe");
            let mut buffer = [0_u8; 4096];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            );
            let _ = stream.write_all(response.as_bytes());
        });
        port
    }

    /// GossipDisabled means the peer will not gossip to the rest of the
    /// network. The inactive-peer health check marks that peer online and
    /// its score is left unchanged.
    #[test]
    async fn inactive_health_check_keeps_gossip_disabled_peer_online_with_unchanged_score() {
        let body = serde_json::to_string(&GossipResponse::<()>::Rejected(
            RejectionReason::GossipDisabled,
        ))
        .expect("serialize GossipDisabled");
        let port = spawn_one_json_reply(body);

        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let harness = TestHarness::new(temp_dir.path(), config);

        let (_mining_addr, mut peer) = create_test_peer(
            "0xabcdefabcdefabcdefabcdefabcdefabcdefabcd",
            port,
            false,
            None,
        );
        peer.address.gossip = SocketAddr::new(IpAddr::from_str("127.0.0.1").expect("ip"), port);
        let peer_id = peer.peer_id;
        let score_before = peer.reputation_score.get();
        harness.peer_list().add_or_update_peer(peer, true);
        assert!(
            harness
                .peer_list()
                .inactive_peers()
                .iter()
                .any(|(id, _)| *id == peer_id),
            "an offline peer must be on the inactive-peer health path"
        );

        harness.service.run_inactive_peers_health_check().await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            let current = harness
                .peer_list()
                .get_peer(&peer_id)
                .expect("peer still listed");
            let score = current.reputation_score.get();
            if current.is_online || score != score_before || tokio::time::Instant::now() >= deadline
            {
                assert!(
                    current.is_online && score == score_before,
                    "peer online={} score={} (before {score_before}): GossipDisabled is reachable and must not change the score",
                    current.is_online,
                    score
                );
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    }

    /// The inactive-peer probe and the pull client share one breaker. A
    /// health reply that records success closes the breaker the pull
    /// client consults.
    #[test]
    async fn inactive_health_check_closes_the_pull_clients_breaker() {
        let body = serde_json::to_string(&GossipResponse::Accepted(true))
            .expect("serialize Accepted(true)");
        let port = spawn_one_json_reply(body);

        let breaker = CircuitBreakerManager::new(CircuitBreakerConfig::p2p_defaults());
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let pull_client = GossipClient::with_circuit_breaker(
            Duration::from_secs(5),
            config.node_config.miner_address(),
            config.peer_id(),
            tokio::runtime::Handle::current(),
            config.node_config.max_peer_response_bytes,
            config.consensus.chunk_size,
            breaker.clone(),
        );
        let harness = TestHarness::with_circuit_breaker(temp_dir.path(), config, breaker);

        let (_mining_addr, mut peer) = create_test_peer(
            "0x1111111111111111111111111111111111111111",
            port,
            false,
            None,
        );
        peer.address.gossip = SocketAddr::new(IpAddr::from_str("127.0.0.1").expect("ip"), port);
        let peer_id = peer.peer_id;
        harness.peer_list().add_or_update_peer(peer, true);
        assert!(
            harness
                .peer_list()
                .inactive_peers()
                .iter()
                .any(|(id, _)| *id == peer_id),
            "an offline peer must be on the inactive-peer health path"
        );

        for _ in 0..5 {
            pull_client.circuit_breaker().record_failure(&peer_id);
        }
        assert!(
            !pull_client.circuit_breaker().would_allow(&peer_id),
            "precondition: the pull breaker is open"
        );

        harness.service.run_inactive_peers_health_check().await;

        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        loop {
            let closed = pull_client.circuit_breaker().would_allow(&peer_id);
            if closed || tokio::time::Instant::now() >= deadline {
                assert!(
                    closed,
                    "the inactive-peer health check must close the pull client's breaker"
                );
                assert_eq!(pull_client.circuit_breaker().metrics().open_count, 0);
                break;
            }
            sleep(Duration::from_millis(20)).await;
        }
    }
}
