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
    AnnouncementFinishedMessage, Config, HandshakeMessage, HandshakeRequestV2, IrysPeerId,
    PeerAddress, PeerFilterMode, PeerListItem, PeerNetworkError, PeerNetworkSender,
    PeerNetworkServiceMessage, PeerResponse, ProtocolVersion, RejectedResponse, RethPeerInfo,
    TokioServiceHandle, build_user_agent, get_version,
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

fn send_handshake_message(
    sender: &PeerNetworkSender,
    api_address: SocketAddr,
    gossip_address: SocketAddr,
    force: bool,
) {
    send_message_and_log_error(
        sender,
        PeerNetworkServiceMessage::Handshake(HandshakeMessage {
            api_address,
            gossip_address,
            force,
        }),
    );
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

struct AnnounceTask {
    api_address: SocketAddr,
    gossip_address: SocketAddr,
    inner: Arc<PeerNetworkServiceInner>,
    sender: PeerNetworkSender,
    is_trusted_peer: bool,
    peer_filter_mode: PeerFilterMode,
    gossip_client: GossipClient,
    peers_limit: usize,
}
#[derive(Debug, Clone)]
pub enum PeerListServiceError {
    Database(DatabaseError),
    PostVersionError(String),
    PeerHandshakeRejected(RejectedResponse),
    NoPeersAvailable,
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
impl PeerNetworkServiceState {
    fn build_announce_task(
        &self,
        inner: &Arc<PeerNetworkServiceInner>,
        api_address: SocketAddr,
        gossip_address: SocketAddr,
    ) -> AnnounceTask {
        AnnounceTask {
            api_address,
            gossip_address,
            inner: Arc::clone(inner),
            sender: inner.sender(),
            is_trusted_peer: inner
                .peer_list
                .is_trusted_peer(&api_address, &gossip_address),
            peer_filter_mode: self.config.node_config.peer_filter_mode,
            gossip_client: self.gossip_client.clone(),
            peers_limit: self.peers_limit,
        }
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
        let peer_address = config.node_config.peer_address();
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
                &config.consensus,
                runtime_handle.clone(),
                config.node_config.max_peer_response_bytes,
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
                            .check_health(&peer_id, peer.address, &peer_list)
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

        let (task, reth_peer_sender) = {
            let state = self.inner.state.lock().await;
            (
                state.build_announce_task(&self.inner, peer_api_addr, peer_gossip_addr),
                state.reth_peer_sender.clone(),
            )
        };

        self.inner.runtime_handle.spawn(task.run());
        self.inner.runtime_handle.spawn(async move {
            (reth_peer_sender)(reth_peer_info).await;
        });
    }

    #[instrument(skip_all, fields(peer.api_address = ?handshake.api_address))]
    async fn handle_handshake_request(&self, handshake: HandshakeMessage) {
        let (task, semaphore) = {
            let mut state = self.inner.state.lock().await;
            let api_address = handshake.api_address;
            let gossip_address = handshake.gossip_address;
            let force_announce = handshake.force;

            if api_address == state.peer_address.api || gossip_address == state.peer_address.gossip
            {
                debug!("Ignoring self address");
                return;
            }

            if self
                .inner
                .peer_list()
                .has_mismatched_trusted_api(&api_address, &gossip_address)
                || self
                    .inner
                    .peer_list()
                    .has_mismatched_trusted_gossip(&api_address, &gossip_address)
            {
                warn!(
                    api_address = %api_address,
                    gossip_address = %gossip_address,
                    "Ignoring outbound handshake request with mismatched trusted (api, gossip) address pair"
                );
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

            (
                state.build_announce_task(&self.inner, api_address, handshake.gossip_address),
                state.handshake_semaphore.clone(),
            )
        };

        self.inner.runtime_handle.spawn(async move {
            let _permit = semaphore.acquire().await.expect("semaphore closed");
            task.run().await;
        });
    }
    async fn handle_announcement_finished(&self, msg: AnnouncementFinishedMessage) {
        let retry_backoff = {
            let mut state = self.inner.state.lock().await;
            state
                .currently_running_announcements
                .remove(&msg.peer_api_address);

            if !msg.success && msg.retry {
                let entry = state
                    .handshake_failures
                    .entry(msg.peer_api_address)
                    .or_insert(0);
                *entry += 1;
                let attempts = *entry;

                if attempts >= state.config.node_config.p2p_handshake.max_retries {
                    let until = std::time::Instant::now()
                        + Duration::from_secs(
                            state.config.node_config.p2p_handshake.blocklist_ttl_secs,
                        );
                    state.blocklist_until.insert(msg.peer_api_address, until);
                    state.handshake_failures.remove(&msg.peer_api_address);
                    debug!(
                        "Peer {:?} blacklisted until {:?} after {} failures",
                        msg.peer_api_address, until, attempts
                    );
                    None
                } else {
                    let backoff_secs = (1_u64 << (attempts - 1))
                        .saturating_mul(state.config.node_config.p2p_handshake.backoff_base_secs)
                        .min(state.config.node_config.p2p_handshake.backoff_cap_secs);
                    let backoff = Duration::from_secs(backoff_secs);
                    debug!(
                        "Waiting for {:?} to try to announce yourself again (attempt {})",
                        backoff, attempts
                    );
                    Some(backoff)
                }
            } else if !msg.success {
                state.failed_announcements.insert(msg.peer_api_address, msg);
                None
            } else {
                state
                    .successful_announcements
                    .insert(msg.peer_api_address, msg);
                state.handshake_failures.remove(&msg.peer_api_address);
                state.blocklist_until.remove(&msg.peer_api_address);
                None
            }
        };

        if let Some(delay) = retry_backoff {
            let sender = self.inner.sender();
            self.inner.runtime_handle.spawn(async move {
                sleep(delay).await;
                send_handshake_message(
                    &sender,
                    msg.peer_api_address,
                    msg.peer_gossip_address,
                    false,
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
                        let error_msg =
                            if let RejectionReason::HandshakeRequired(handshake_reason) = &reason {
                                warn!(
                                    "Peer {} requires a handshake before requesting data: {:?}",
                                    peer_id, handshake_reason
                                );
                                send_handshake_message(
                                    &sender,
                                    peer.1.address.api,
                                    peer.1.address.gossip,
                                    true,
                                );
                                "Peer requires a handshake".to_string()
                            } else {
                                let detail = crate::gossip_client::rejection_detail(&reason, "");
                                format!("Peer {peer_id:?} {detail} for request {data_request:?}")
                            };
                        last_error = Some(GossipError::PeerNetwork(
                            PeerNetworkError::FailedToRequestData(error_msg),
                        ));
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
            send_handshake_message(&sender, api_address, gossip_address, true);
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
}

impl AnnounceTask {
    #[instrument(level = "info", skip_all, fields(api_address = %self.api_address, gossip_address = %self.gossip_address))]
    async fn run(self) {
        let api_address = self.api_address;
        let gossip_address = self.gossip_address;
        let is_trusted_peer = self.is_trusted_peer;
        match self.execute().await {
            Ok(()) => {
                debug!("Successfully announced yourself to address {}", api_address);
            }
            Err(err) => {
                if is_trusted_peer {
                    warn!(
                        api_address = %api_address,
                        gossip_address = %gossip_address,
                        error = ?err,
                        "Failed to handshake with configured trusted peer (check reachability and trusted_peers api/gossip config)"
                    );
                } else {
                    warn!(
                        "Failed to announce yourself to address {}: {:?}",
                        api_address, err
                    );
                }
            }
        }
    }

    async fn execute(self) -> Result<(), PeerListServiceError> {
        let Self {
            api_address,
            gossip_address,
            inner,
            sender,
            is_trusted_peer,
            peer_filter_mode,
            gossip_client,
            peers_limit,
        } = self;
        let peer_list = inner.peer_list();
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
        let required_version = irys_types::ProtocolVersion::current() as u32;

        if !peer_protocol_versions.contains(&required_version) {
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

        debug!(
            "Negotiated protocol version {} with peer {} (peer supports: {:?}, we support: {:?})",
            required_version, gossip_address, peer_protocol_versions, our_supported_versions
        );

        let handshake_request = inner.create_handshake_request_v2().await;
        let peer_response_result = gossip_client
            .post_handshake_v2(gossip_address, handshake_request)
            .await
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

                peer_list.observe_handshake(
                    api_address,
                    Some(accepted_peers.version.clone()),
                    Some(accepted_peers.consensus_config_hash),
                );

                // The consensus-config hash is advisory: log a mismatch but keep the accepted handshake.
                let our_hash = inner.state.lock().await.config.consensus.keccak256_hash();
                if accepted_peers.consensus_config_hash != our_hash {
                    error!(
                        "Consensus config mismatch with peer at {}! ours={} theirs={}",
                        gossip_address, our_hash, accepted_peers.consensus_config_hash,
                    );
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
                    if peer_list.has_mismatched_trusted_api(&peer.api, &peer.gossip)
                        || peer_list.has_mismatched_trusted_gossip(&peer.api, &peer.gossip)
                    {
                        warn!(
                            api_address = %peer.api,
                            gossip_address = %peer.gossip,
                            "Skipping advertised peer with mismatched trusted (api, gossip) address pair"
                        );
                        continue;
                    }
                    send_handshake_message(&sender, peer.api, peer.gossip, false);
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
                    if let Some(peer_id) = evict_peer_on_network_mismatch(
                        &peer_list,
                        api_address,
                        gossip_address,
                        &rejected_response,
                    ) {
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
    gossip_address: SocketAddr,
    rejected: &RejectedResponse,
) -> Option<IrysPeerId> {
    if !matches!(
        rejected.reason,
        irys_types::version::RejectionReason::NetworkMismatch
    ) {
        return None;
    }
    let removed =
        peer_list.remove_peer_by_api_address_if_gossip_matches(&api_address, &gossip_address)?;
    warn!(
        "Evicted peer {} (gossip {}, mining {}) after its handshake was rejected with NetworkMismatch",
        api_address, gossip_address, removed.mining_address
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
    use irys_database::reth_db::{Database as _, transaction::DbTx as _};
    use irys_database::{DatabaseProviderTestExt as _, tables::PeerListItems, walk_all};
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::peer_list::PeerScore;
    use irys_types::{
        Config, IrysAddress, IrysPeerId, NodeConfig, PeerListItemInner, PeerNetworkServiceMessage,
        RethPeerInfo,
    };
    use irys_utils::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
    use rstest::rstest;
    use std::collections::{HashMap, HashSet};
    use std::io::{Read as _, Write as _};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use tokio::time::{Duration, sleep};

    fn create_test_peer(
        addr_byte: u8,
        gossip_port: u16,
        is_online: bool,
    ) -> (IrysAddress, PeerListItem) {
        let mining_addr = IrysAddress::repeat_byte(addr_byte);
        let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
        let peer = PeerListItem {
            // Distinct peer_id so tests never rely on peer_id == mining_addr.
            peer_id: IrysPeerId::random(),
            mining_address: mining_addr,
            address: PeerAddress {
                gossip: SocketAddr::new(ip, gossip_port),
                api: SocketAddr::new(ip, gossip_port + 1),
                execution: RethPeerInfo::default(),
            },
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
        let db = DatabaseProvider::for_testing(path, cache_dir.path()).expect("open test db");
        (db, cache_dir)
    }

    fn build_peer_list(config: &Config, db: &DatabaseProvider) -> PeerList {
        let (sender, _receiver) = PeerNetworkSender::new_with_receiver();
        PeerList::new(config, db, sender, broadcast::channel::<PeerEvent>(100).0)
            .expect("peer list")
    }

    fn stored_peer(db: &DatabaseProvider, peer_id: IrysPeerId) -> Option<PeerListItemInner> {
        db.view_eyre(|tx| Ok(tx.get::<PeerListItems>(peer_id)?.map(Into::into)))
            .expect("read peer row")
    }

    fn promote_by_score(peer_list: &PeerList, peer_id: IrysPeerId) {
        for _ in 0..40 {
            if peer_list.persistable_peers().contains_key(&peer_id) {
                return;
            }
            peer_list.increase_peer_score_by_peer_id(&peer_id, ScoreIncreaseReason::Online);
        }
    }

    struct TestHarness {
        config: Config,
        inner: Arc<PeerNetworkServiceInner>,
        service: PeerNetworkService,
        _temp_dir: Option<irys_testing_utils::tempfile::TempDir>,
        _cache_dir: irys_testing_utils::tempfile::TempDir,
    }

    impl TestHarness {
        fn testing() -> Self {
            Self::with_config(Config::new_with_random_peer_id(NodeConfig::testing()))
        }

        fn with_config(config: Config) -> Self {
            let temp_dir = TempDirBuilder::new().build();
            let mut h = Self::at_path(
                temp_dir.path(),
                config,
                CircuitBreakerManager::new(CircuitBreakerConfig::p2p_defaults()),
            );
            h._temp_dir = Some(temp_dir);
            h
        }

        fn at_path(
            path: &std::path::Path,
            config: Config,
            circuit_breaker: CircuitBreakerManager<IrysPeerId>,
        ) -> Self {
            let (db, _cache_dir) = open_db(path);
            let (sender, receiver) = PeerNetworkSender::new_with_receiver();
            let reth_sender: RethPeerSender = Arc::new(|_| async {}.boxed());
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
                Handle::current(),
                circuit_breaker,
            ));
            let (_shutdown_tx, shutdown_rx) = signal();
            let service =
                PeerNetworkService::new(shutdown_rx, receiver, inner.clone(), FLUSH_INTERVAL);
            Self {
                config,
                inner,
                service,
                _temp_dir: None,
                _cache_dir,
            }
        }

        fn peer_list(&self) -> PeerList {
            self.inner.peer_list()
        }

        async fn db(&self) -> DatabaseProvider {
            self.inner.state.lock().await.db.clone()
        }

        async fn flush(&self) {
            self.inner.flush().await.expect("flush");
        }
    }

    #[rstest]
    #[case::network_mismatch_evicts(irys_types::version::RejectionReason::NetworkMismatch, true)]
    #[case::internal_error_retains(irys_types::version::RejectionReason::InternalError, false)]
    #[tokio::test]
    async fn evict_peer_on_network_mismatch_only(
        #[case] reason: irys_types::version::RejectionReason,
        #[case] expect_evicted: bool,
    ) {
        let harness = TestHarness::testing();
        let peer_list = harness.peer_list();
        let (_, peer) = create_test_peer(0x12, 8080, true);
        let (peer_id, api, gossip) = (peer.peer_id, peer.address.api, peer.address.gossip);
        peer_list.add_or_update_peer(peer, true);

        let rejected = RejectedResponse {
            reason,
            message: None,
            retry_after: None,
        };
        // A spoofed endpoint claiming the victim's API address with a different gossip
        // socket must NOT evict the legitimate peer.
        let spoofed_gossip: SocketAddr = "117.55.199.66:15433".parse().unwrap();
        assert!(
            evict_peer_on_network_mismatch(&peer_list, api, spoofed_gossip, &rejected).is_none(),
            "a NetworkMismatch from a different gossip address must not evict the cached peer"
        );
        assert!(peer_list.peer_by_api_address(api).is_some());

        let evicted = evict_peer_on_network_mismatch(&peer_list, api, gossip, &rejected);
        assert_eq!(evicted, expect_evicted.then_some(peer_id));
        assert_eq!(peer_list.peer_by_api_address(api).is_none(), expect_evicted);
    }

    #[tokio::test]
    async fn flush_pending_db_removals_deletes_evicted_and_keeps_live_snapshot() {
        let harness = TestHarness::testing();
        let peer_list = harness.peer_list();
        let db = harness.db().await;

        // 1. Evicted peer staged for deletion is removed from DB by flush.
        let (_, evicted) = create_test_peer(0x12, 8080, true);
        let (evicted_id, evicted_api) = (evicted.peer_id, evicted.address.api);
        peer_list.add_or_update_peer(evicted.clone(), true);
        db.update_scoped(|tx| insert_peer_list_item(tx, &evicted_id, &evicted))
            .unwrap()
            .unwrap();
        assert!(peer_list.remove_peer_by_api_address(&evicted_api).is_some());
        assert!(!peer_list.persistable_peers().contains_key(&evicted_id));
        harness
            .inner
            .state
            .lock()
            .await
            .pending_db_removals
            .insert(evicted_id);

        // 2. Live peer whose id was re-staged (as after a failed flush) keeps its DB row.
        let (_, live) = create_test_peer(0x44, 8090, true);
        let (live_id, live_gossip) = (live.peer_id, live.address.gossip);
        peer_list.add_or_update_peer(live.clone(), true);
        db.update_scoped(|tx| insert_peer_list_item(tx, &live_id, &live))
            .unwrap()
            .unwrap();
        assert!(peer_list.persistable_peers().contains_key(&live_id));
        harness
            .inner
            .state
            .lock()
            .await
            .pending_db_removals
            .insert(live_id);

        harness.flush().await;
        assert!(
            stored_peer(&db, evicted_id).is_none(),
            "evicted peer deleted"
        );
        assert_eq!(
            stored_peer(&db, live_id).map(|i| i.address.gossip),
            Some(live_gossip),
            "live peer kept despite re-staged removal"
        );
    }

    /// Demoted mining-key lifecycle: flush deletes old persistent row; score bumps
    /// and same-key refreshes never restore it; restart does not reload it; staking
    /// the new key persists it again.
    #[tokio::test]
    async fn demoted_mining_key_stays_unpersisted_until_restaked() {
        let harness = TestHarness::testing();
        let peer_list = harness.peer_list();
        let db = harness.db().await;
        let (old_mining, mut peer) = create_test_peer(0x11, 8080, true);
        let peer_id = peer.peer_id;

        peer_list.add_or_update_peer(peer.clone(), true);
        harness.flush().await;
        assert_eq!(
            stored_peer(&db, peer_id).and_then(|i| i.mining_address),
            Some(old_mining)
        );

        let new_mining = IrysAddress::from([9_u8; 20]);
        peer.mining_address = new_mining;
        peer_list.add_or_update_peer(peer.clone(), false);
        harness.flush().await;
        assert!(stored_peer(&db, peer_id).is_none());

        // Refresh + 30 score increases must not restore a demoted row.
        peer_list.add_or_update_peer(peer.clone(), false);
        for _ in 0..30 {
            peer_list.increase_peer_score(&new_mining, ScoreIncreaseReason::Online);
        }
        assert!(peer_list.temporary_peers().contains(&peer_id));
        assert!(!peer_list.persistable_peers().contains_key(&peer_id));
        harness.flush().await;
        assert!(stored_peer(&db, peer_id).is_none());
        assert!(
            build_peer_list(&harness.config, &db)
                .peer_by_id(&peer_id)
                .is_none()
        );

        // Staking the new key writes it back to DB.
        peer_list.add_or_update_peer(peer, true);
        harness.flush().await;
        assert_eq!(
            stored_peer(&db, peer_id).and_then(|i| i.mining_address),
            Some(new_mining)
        );
    }

    /// Demoted peer-id transitions: (1) moving a socket to another id and back
    /// keeps the old persistent row deleted across flush & restart; (2) moving
    /// onto a new peer_id carries the stake guard so score bumps cannot promote it.
    #[tokio::test]
    async fn demoted_peer_id_transitions_preserve_deletion_and_stake_guard() {
        // 1. Peer-id round trip on same socket keeps delete staged.
        let harness = TestHarness::testing();
        let peer_list = harness.peer_list();
        let db = harness.db().await;
        let (_, mut peer) = create_test_peer(0x11, 8080, true);
        let peer_id = peer.peer_id;
        peer_list.add_or_update_peer(peer.clone(), true);
        harness.flush().await;

        peer.mining_address = IrysAddress::from([9_u8; 20]);
        peer_list.add_or_update_peer(peer.clone(), false);
        let mut other = peer.clone();
        other.peer_id = IrysPeerId::random();
        peer_list.add_or_update_peer(other, false);
        peer_list.add_or_update_peer(peer, false);

        harness.flush().await;
        assert!(stored_peer(&db, peer_id).is_none());
        assert!(
            build_peer_list(&harness.config, &db)
                .peer_by_id(&peer_id)
                .is_none()
        );

        // 2. Stake guard follows a demoted row onto its new peer_id.
        let harness2 = TestHarness::testing();
        let peer_list2 = harness2.peer_list();
        let (_, mut peer2) = create_test_peer(0x11, 8080, true);
        peer_list2.add_or_update_peer(peer2.clone(), true);
        harness2.flush().await;

        let new_mining = IrysAddress::from([9_u8; 20]);
        peer2.mining_address = new_mining;
        peer_list2.add_or_update_peer(peer2.clone(), false);
        let mut moved = peer2;
        moved.peer_id = IrysPeerId::random();
        let moved_id = moved.peer_id;
        peer_list2.add_or_update_peer(moved, false);
        for _ in 0..40 {
            peer_list2.increase_peer_score(&new_mining, ScoreIncreaseReason::Online);
        }
        assert!(peer_list2.temporary_peers().contains(&moved_id));
        assert!(!peer_list2.persistable_peers().contains_key(&moved_id));
    }

    #[tokio::test]
    async fn score_promotion_keeps_a_peer_id_that_round_tripped_before_flush() {
        let harness = TestHarness::testing();
        let peer_list = harness.peer_list();
        let db = harness.db().await;
        let (mining, peer) = create_test_peer(0x22, 8080, true);
        let returned_id = peer.peer_id;
        peer_list.add_or_update_peer(peer.clone(), false);

        let mut away = peer.clone();
        away.peer_id = IrysPeerId::random();
        peer_list.add_or_update_peer(away, false);
        peer_list.add_or_update_peer(peer, false);

        assert!(peer_list.temporary_peers().contains(&returned_id));
        assert!(!peer_list.persistable_peers().contains_key(&returned_id));
        assert!(peer_list.test_has_pending_db_removal(&returned_id));

        promote_by_score(&peer_list, returned_id);
        assert!(peer_list.persistable_peers().contains_key(&returned_id));
        assert!(!peer_list.test_has_pending_db_removal(&returned_id));

        harness.flush().await;
        assert_eq!(
            stored_peer(&db, returned_id).and_then(|i| i.mining_address),
            Some(mining)
        );
        assert_eq!(
            build_peer_list(&harness.config, &db)
                .peer_by_id(&returned_id)
                .map(|p| p.mining_address),
            Some(mining)
        );
    }

    /// Promotion before snapshot stores P's new socket; promotion between the
    /// snapshot row copy and delete take is blocked by the write lock, so the
    /// old P row is dropped and Q keeps the original socket.
    #[tokio::test]
    async fn promotion_on_either_side_of_the_flush_snapshot_keeps_one_socket_row() {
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
            let harness = TestHarness::at_path(
                temp_dir.path(),
                config,
                CircuitBreakerManager::new(CircuitBreakerConfig::p2p_defaults()),
            );
            let peer_list = harness.peer_list();
            let (_, peer) = create_test_peer(0x33, 8080, true);
            let (old_id, old_gossip) = (peer.peer_id, peer.address.gossip);
            peer_list.add_or_update_peer(peer.clone(), true);
            harness.flush().await;

            let mut moved = peer.clone();
            moved.peer_id = IrysPeerId::random();
            let new_id = moved.peer_id;
            peer_list.add_or_update_peer(moved, false);

            let mut rejoined = peer;
            rejoined.address.gossip.set_port(9090);
            rejoined.address.api.set_port(9091);
            let new_gossip = rejoined.address.gossip;
            peer_list.add_or_update_peer(rejoined, false);

            assert!(peer_list.temporary_peers().contains(&old_id));
            assert!(peer_list.persistable_peers().contains_key(&new_id));
            assert!(!peer_list.persistable_peers().contains_key(&old_id));
            (harness, temp_dir, old_id, new_id, old_gossip, new_gossip)
        }

        let (before, db_dir, old_id, new_id, old_gossip, new_gossip) = stage().await;
        promote_by_score(&before.peer_list(), old_id);
        before.flush().await;
        drop(before);
        {
            let (db, _cache) = open_db(db_dir.path());
            assert_eq!(
                stored_peer(&db, old_id).map(|i| i.address.gossip),
                Some(new_gossip)
            );
            assert_eq!(
                stored_peer(&db, new_id).map(|i| i.address.gossip),
                Some(old_gossip)
            );
        }

        let (after, db_dir, old_id, new_id, old_gossip, _) = stage().await;
        let config = after.config.clone();
        let peer_list = after.peer_list();
        let lock_held = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&lock_held);
        let probe = peer_list.clone();
        peer_list.test_set_between_snapshot_reads(move || {
            let blocked = probe.test_try_write_would_block();
            observed.store(blocked, Ordering::SeqCst);
            if !blocked {
                promote_by_score(&probe, old_id);
            }
        });
        after.flush().await;
        assert!(lock_held.load(Ordering::SeqCst));
        drop(after);
        let (db, _cache) = open_db(db_dir.path());
        assert!(stored_peer(&db, old_id).is_none());
        assert_eq!(
            stored_peer(&db, new_id).map(|i| i.address.gossip),
            Some(old_gossip)
        );
        let reloaded = build_peer_list(&config, &db);
        assert!(reloaded.peer_by_id(&old_id).is_none());
        assert_eq!(
            reloaded.peer_by_id(&new_id).map(|p| p.address.gossip),
            Some(old_gossip)
        );
    }

    #[tokio::test]
    async fn flush_deletes_v1_row_orphaned_when_loading_the_same_gossip_socket() {
        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache) = open_db(temp_dir.path());
        let mining = IrysAddress::from([0x4A; 20]);
        let (v1_id, v2_id) = (IrysPeerId::from(mining), IrysPeerId::from([0xB2; 20]));
        let ip = Ipv4Addr::new(89, 35, 53, 102);
        let gossip = SocketAddr::V4(SocketAddrV4::new(ip, 9009));
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let make_item = |peer_id, api_port, last_seen| PeerListItem {
            peer_id,
            mining_address: mining,
            address: PeerAddress {
                gossip,
                api: SocketAddr::V4(SocketAddrV4::new(ip, api_port)),
                execution: RethPeerInfo::default(),
            },
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            last_seen,
            is_online: true,
            protocol_version: ProtocolVersion::V2,
            ..Default::default()
        };
        db.update_scoped(|tx| {
            insert_peer_list_item(tx, &v1_id, &make_item(v1_id, 80, now))?;
            insert_peer_list_item(tx, &v2_id, &make_item(v2_id, 8080, now + 1))?;
            Ok::<(), eyre::Report>(())
        })
        .unwrap()
        .unwrap();
        drop(db);

        let harness = TestHarness::at_path(
            temp_dir.path(),
            config,
            CircuitBreakerManager::new(CircuitBreakerConfig::p2p_defaults()),
        );
        assert_eq!(harness.peer_list().peer_count(), 1);
        assert!(harness.peer_list().peer_by_id(&v1_id).is_none());
        assert!(harness.peer_list().peer_by_id(&v2_id).is_some());

        harness.flush().await;
        let db = harness.db().await;
        assert!(stored_peer(&db, v1_id).is_none());
        assert!(stored_peer(&db, v2_id).is_some());
    }

    #[tokio::test]
    async fn peer_list_crud_ordering_promotion_purgatory_and_wait() {
        let mut node_config = NodeConfig::testing();
        node_config.trusted_peers = vec![];
        let harness = TestHarness::with_config(Config::new_with_random_peer_id(node_config));
        let peer_list = harness.peer_list();

        // Wait returns 0 when empty, then wakes up when a peer is added.
        assert_eq!(
            peer_list
                .wait_for_active_peers(1, Duration::from_millis(100))
                .await,
            0
        );
        let wait_list = peer_list.clone();
        let wait_handle = tokio::spawn(async move {
            wait_list
                .wait_for_active_peers(1, Duration::from_secs(2))
                .await
        });
        sleep(Duration::from_millis(30)).await;

        let (_, mut p1) = create_test_peer(0x11, 8081, true);
        let (_, mut p2) = create_test_peer(0x22, 8082, true);
        let (_, p3) = create_test_peer(0x33, 8083, false);
        p1.reputation_score.increase_online();
        p1.reputation_score.increase_online();
        p2.reputation_score.increase_online();
        peer_list.add_or_update_peer(p1.clone(), true);
        assert!(wait_handle.await.unwrap() >= 1);
        assert_eq!(
            peer_list.peer_by_gossip_address(p1.address.gossip),
            Some(p1.clone())
        );
        assert!(peer_list.all_known_peers().contains(&p1.address));

        peer_list.add_or_update_peer(p2.clone(), true);
        peer_list.add_or_update_peer(p3, true);
        let active = peer_list.top_active_peers(Some(2), Some(HashSet::new()));
        assert_eq!((active.len(), &active[0].1, &active[1].1), (2, &p1, &p2));

        // Staked vs unstaked flush & score promotion.
        let (unstaked_mining, unstaked) = create_test_peer(0xBB, 9402, true);
        let unstaked_id = unstaked.peer_id;
        peer_list.add_or_update_peer(unstaked, false);
        harness.flush().await;
        assert!(peer_list.persistable_peers().contains_key(&p1.peer_id));
        assert!(!peer_list.persistable_peers().contains_key(&unstaked_id));
        for _ in 0..31 {
            peer_list.increase_peer_score(&unstaked_mining, ScoreIncreaseReason::Online);
        }
        harness.flush().await;
        assert!(peer_list.persistable_peers().contains_key(&unstaked_id));

        // Purgatory eviction requires crossing ACTIVE_THRESHOLD (9 BogusData decrements: 50 -> 5 < 10)
        // and re-handshake can re-add the peer.
        let (purg_mining, purg_peer) = create_test_peer(0x99, 9500, true);
        let purg_id = purg_peer.peer_id;
        peer_list.add_or_update_peer(purg_peer.clone(), false);
        assert!(peer_list.temporary_peers().contains(&purg_id));
        for _ in 0..9 {
            peer_list
                .decrease_peer_score(&purg_mining, ScoreDecreaseReason::BogusData("test".into()));
        }
        assert!(!peer_list.temporary_peers().contains(&purg_id));
        peer_list.add_or_update_peer(purg_peer, false);
        assert!(peer_list.temporary_peers().contains(&purg_id));
    }

    #[tokio::test]
    async fn startup_tasks_and_announcement_failure_latch_retry_blocklist() {
        // 1. Trusted-peer handshake task emits forced Handshake messages.
        let (sender, mut rx) = PeerNetworkSender::new_with_receiver();
        let a1: SocketAddr = "127.0.0.1:25001".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:25002".parse().unwrap();
        PeerNetworkService::trusted_peers_handshake_task(
            sender,
            HashMap::from([(a1, a1), (a2, a2)]),
        );
        let mut count = 0;
        while let Ok(msg) = rx.try_recv() {
            assert!(matches!(msg, PeerNetworkServiceMessage::Handshake(h) if h.force));
            count += 1;
        }
        assert_eq!(count, 2);

        // 2. Announce-all task emits AnnounceYourselfToPeer for every known peer.
        let (sender, mut rx) = PeerNetworkSender::new_with_receiver();
        let (_, p1) = create_test_peer(0xAA, 9001, true);
        let (_, p2) = create_test_peer(0xBB, 9002, true);
        PeerNetworkService::spawn_announce_yourself_to_all_peers_task(
            HashMap::from([(p1.peer_id, p1.clone()), (p2.peer_id, p2.clone())]),
            sender,
        );
        let mut apis = Vec::new();
        while let Ok(PeerNetworkServiceMessage::AnnounceYourselfToPeer(p)) = rx.try_recv() {
            apis.push(p.address.api);
        }
        apis.sort();
        let mut expected = vec![p1.address.api, p2.address.api];
        expected.sort();
        assert_eq!(apis, expected);

        // 3. Announcement failure paths release the in-flight latch and apply retry / blocklist rules.
        let harness = TestHarness::testing();
        let run_failed_announce = |api_address: SocketAddr, gossip_address: SocketAddr| {
            let inner = Arc::clone(&harness.inner);
            async move {
                let (sender, mut rx) = PeerNetworkSender::new_with_receiver();
                let mut task = {
                    let mut st = inner.state.lock().await;
                    st.currently_running_announcements.insert(api_address);
                    st.build_announce_task(&inner, api_address, gossip_address)
                };
                task.sender = sender;
                assert!(task.execute().await.is_err());
                match rx.try_recv() {
                    Ok(PeerNetworkServiceMessage::AnnouncementFinished(msg)) => msg,
                    other => panic!("expected AnnouncementFinished, got {other:?}"),
                }
            }
        };

        // Unreachable peer -> retry=true, latch released, failure count == 1.
        let unreachable: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let msg = run_failed_announce(unreachable, unreachable).await;
        assert!(!msg.success && msg.retry);
        harness.service.handle_announcement_finished(msg).await;
        {
            let st = harness.inner.state.lock().await;
            assert!(!st.currently_running_announcements.contains(&unreachable));
            assert_eq!(st.handshake_failures.get(&unreachable).copied(), Some(1));
        }

        // Incompatible protocol version -> retry=false, latch released, recorded in failed_announcements.
        let server = crate::tests::util::FakeGossipServer::new();
        server.set_protocol_versions(vec![u32::MAX]);
        let api_incompat: SocketAddr = "127.0.0.1:2".parse().unwrap();
        let msg = run_failed_announce(api_incompat, server.spawn()).await;
        assert!(!msg.success && !msg.retry);
        harness.service.handle_announcement_finished(msg).await;
        {
            let st = harness.inner.state.lock().await;
            assert!(!st.currently_running_announcements.contains(&api_incompat));
            assert!(st.failed_announcements.contains_key(&api_incompat));
        }

        // Reaching max_retries blocklists the peer.
        let target: SocketAddr = "127.0.0.1:18080".parse().unwrap();
        for _ in 0..harness.config.node_config.p2p_handshake.max_retries {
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
        assert!(
            harness
                .inner
                .state
                .lock()
                .await
                .blocklist_until
                .contains_key(&target)
        );
    }

    #[tokio::test]
    async fn periodic_flush_persists_and_reloads_on_restart() {
        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (db, _cache) = open_db(temp_dir.path());
        let (sender, receiver) = PeerNetworkSender::new_with_receiver();
        let reth_sender: RethPeerSender = Arc::new(|_| async {}.boxed());
        let (handle1, peer_list) = spawn_peer_network_service_with_flush_interval(
            db.clone(),
            &config,
            reth_sender.clone(),
            receiver,
            sender,
            broadcast::channel::<PeerEvent>(100).0,
            Handle::current(),
            Duration::from_millis(20),
        );
        let (_, peer1) = create_test_peer(0x11, 9200, true);
        let (_, peer2) = create_test_peer(0x22, 9202, true);
        peer_list.add_or_update_peer(peer1.clone(), true);
        peer_list.add_or_update_peer(peer2.clone(), true);
        sleep(Duration::from_millis(80)).await;
        handle1.shutdown_signal.fire();
        let _ = handle1.handle.await;

        let items = walk_all::<PeerListItems, _>(&db.tx().unwrap()).unwrap();
        assert_eq!(items.len(), 2);

        let (sender2, receiver2) = PeerNetworkSender::new_with_receiver();
        let (handle2, reloaded) = spawn_peer_network_service(
            db,
            &config,
            reth_sender,
            receiver2,
            sender2,
            broadcast::channel::<PeerEvent>(100).0,
            Handle::current(),
        );
        assert!(
            reloaded
                .peer_by_gossip_address(peer1.address.gossip)
                .is_some()
        );
        assert!(
            reloaded
                .peer_by_gossip_address(peer2.address.gossip)
                .is_some()
        );
        handle2.shutdown_signal.fire();
        let _ = handle2.handle.await;
    }

    fn spawn_one_json_reply(body: String) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind health reply");
        let port = listener.local_addr().expect("local addr").port();
        let _ = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept health probe");
            let mut buffer = [0_u8; 4096];
            let _ = stream.read(&mut buffer);
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            );
            let _ = stream.write_all(response.as_bytes());
        });
        port
    }

    /// Inactive-peer health check: (1) GossipDisabled marks the peer online with
    /// unchanged score; (2) Accepted(true) closes the shared pull-client breaker.
    #[tokio::test]
    async fn inactive_health_check_gossip_disabled_and_shared_circuit_breaker() {
        async fn wait_until(mut check: impl FnMut() -> bool) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
            while !check() && tokio::time::Instant::now() < deadline {
                sleep(Duration::from_millis(20)).await;
            }
            assert!(check(), "condition not met before deadline");
        }

        // 1. GossipDisabled -> online, unchanged score.
        let port = spawn_one_json_reply(
            serde_json::to_string(&GossipResponse::<()>::Rejected(
                RejectionReason::GossipDisabled,
            ))
            .unwrap(),
        );
        let harness = TestHarness::testing();
        let (_, peer) = create_test_peer(0xAB, port, false);
        let (peer_id, score_before) = (peer.peer_id, peer.reputation_score.get());
        harness.peer_list().add_or_update_peer(peer, true);
        assert!(
            harness
                .peer_list()
                .inactive_peers()
                .iter()
                .any(|(id, _)| *id == peer_id)
        );
        harness.service.run_inactive_peers_health_check().await;
        wait_until(|| {
            let cur = harness.peer_list().get_peer(&peer_id).unwrap();
            cur.is_online && cur.reputation_score.get() == score_before
        })
        .await;

        // 2. Accepted(true) closes the shared pull-client circuit breaker.
        let port =
            spawn_one_json_reply(serde_json::to_string(&GossipResponse::Accepted(true)).unwrap());
        let breaker = CircuitBreakerManager::new(CircuitBreakerConfig::p2p_defaults());
        let temp_dir = TempDirBuilder::new().build();
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let pull_client = GossipClient::with_circuit_breaker(
            Duration::from_secs(5),
            config.node_config.miner_address(),
            config.peer_id(),
            &config.consensus,
            Handle::current(),
            config.node_config.max_peer_response_bytes,
            breaker.clone(),
        );
        let harness = TestHarness::at_path(temp_dir.path(), config, breaker);
        let (_, peer) = create_test_peer(0x11, port, false);
        let peer_id = peer.peer_id;
        harness.peer_list().add_or_update_peer(peer, true);
        for _ in 0..5 {
            pull_client.circuit_breaker().record_failure(&peer_id);
        }
        assert!(!pull_client.circuit_breaker().would_allow(&peer_id));
        harness.service.run_inactive_peers_health_check().await;
        wait_until(|| pull_client.circuit_breaker().would_allow(&peer_id)).await;
        assert_eq!(pull_client.circuit_breaker().metrics().open_count, 0);
    }
}
