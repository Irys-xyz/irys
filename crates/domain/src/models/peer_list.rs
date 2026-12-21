use crate::models::PeerEvent;
use alloy_core::primitives::B256;
use irys_database::DatabaseProvider;
use irys_database::reth_db::Database as _;
use irys_database::reth_db::DatabaseError;
use irys_database::reth_db::cursor::DbCursorRO as _;
use irys_database::reth_db::transaction::DbTx as _;
use irys_database::tables::PeerListItems;
use irys_types::{
    Config, PeerAddress, PeerFilterMode, PeerListItem, PeerNetworkError, PeerNetworkSender,
};
use irys_types::{IrysAddress, IrysPeerId, ProtocolVersion};
use lru::LruCache;
use std::collections::{HashMap, HashSet};
use std::iter::Chain;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, RwLock, RwLockReadGuard};
use std::time::Duration;
use tokio::sync::broadcast;
use tracing::{debug, error, info, warn};

const UNSTAKED_PEER_PURGATORY_CAPACITY: usize = 500;
const PENDING_HANDSHAKE_CAPACITY: usize = 1024;

/// One-shot hook. A cloned peer-list value does not keep it, so a copy
/// cannot run the same hook again.
#[cfg(feature = "test-utils")]
#[derive(Default)]
struct BetweenSnapshotReads(std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>);

#[cfg(feature = "test-utils")]
impl Clone for BetweenSnapshotReads {
    fn clone(&self) -> Self {
        Self(std::sync::Mutex::new(None))
    }
}

#[cfg(feature = "test-utils")]
impl std::fmt::Debug for BetweenSnapshotReads {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("BetweenSnapshotReads")
    }
}

pub(crate) const MILLISECONDS_IN_SECOND: u64 = 1000;
pub(crate) const HANDSHAKE_COOLDOWN: u64 = MILLISECONDS_IN_SECOND * 5;

#[derive(Clone, Debug)]
pub enum ScoreDecreaseReason {
    BogusData(String),
    Offline(String),
    NetworkError(String),
    SlowResponse,
}

#[derive(Clone, Debug, Copy)]
pub enum ScoreIncreaseReason {
    Online,
    DataRequest,
    TimelyResponse,
}

#[derive(Debug, Clone)]
pub struct PeerListDataInner {
    /// Primary index by peer_id
    persistent_peers_cache: HashMap<IrysPeerId, PeerListItem>,
    unstaked_peer_purgatory: LruCache<IrysPeerId, PeerListItem>,

    /// Mapping to find peer_id from miner_address (for v1 compatibility)
    miner_addr_to_peer_id_map: HashMap<IrysAddress, IrysPeerId>,
    /// Reverse mapping to find miner_address from peer_id (for database storage and events)
    peer_id_to_miner_addr_map: HashMap<IrysPeerId, IrysAddress>,

    /// IP-based lookups for PeerId
    gossip_addr_to_peer_id_map: HashMap<IpAddr, IrysPeerId>,
    api_addr_to_peer_id_map: HashMap<SocketAddr, IrysPeerId>,

    /// Old `peer_id` rows left behind by V1→V2 migration or a duplicate load.
    /// `PeerNetworkService::flush` is the sole DB writer and drains this set.
    pending_db_removals: HashSet<IrysPeerId>,
    /// Persistent rows demoted by a mining-key change. Score promotion does
    /// not restore them. Only a staked key does. Not stored: flush already
    /// deletes the old row, and a restart does not reload it.
    demoted_until_stake: HashSet<IrysPeerId>,
    /// Latest health probe answered `GossipDisabled`. Not stored on the peer
    /// row. A new list starts empty. A `Healthy` probe or an accepted pull
    /// removes the id. Pull selection ranks these peers after peers that gossip.
    not_gossiping: HashSet<IrysPeerId>,
    trusted_peers_api_to_gossip_addresses: HashMap<SocketAddr, SocketAddr>,
    /// Outbound handshake has no mining address, so observations wait here
    /// until `add_or_update_peer` can insert a real `PeerListItem`.
    pending_handshake: LruCache<SocketAddr, (Option<semver::Version>, Option<irys_types::H256>)>,
    /// Whitelist of allowed peer API addresses based on peer filter mode
    peer_whitelist: HashSet<SocketAddr>,
    peer_network_service_sender: PeerNetworkSender,
    /// Broadcast channel for peer lifecycle/activity events
    peer_events: broadcast::Sender<PeerEvent>,
    config: Config,
    /// Runs after the persistable rows are copied and before the deletes
    /// are taken, while that write lock is held.
    #[cfg(feature = "test-utils")]
    between_snapshot_reads: BetweenSnapshotReads,
}

/// Iterator for all peers (persistent + purgatory) for gossip purposes
pub struct AllPeersReadGuard<'a> {
    guard: RwLockReadGuard<'a, PeerListDataInner>,
}

impl<'a> AllPeersReadGuard<'a> {
    fn new(guard: RwLockReadGuard<'a, PeerListDataInner>) -> Self {
        Self { guard }
    }

    pub fn iter(
        &'a self,
    ) -> Chain<
        std::collections::hash_map::Iter<'a, IrysPeerId, PeerListItem>,
        lru::Iter<'a, IrysPeerId, PeerListItem>,
    > {
        self.guard
            .persistent_peers_cache
            .iter()
            .chain(self.guard.unstaked_peer_purgatory.iter())
    }
}

#[derive(Clone, Debug)]
pub struct PeerList(Arc<RwLock<PeerListDataInner>>);

impl PeerList {
    pub fn new(
        config: &Config,
        db: &DatabaseProvider,
        peer_service_sender: PeerNetworkSender,
        peer_events: broadcast::Sender<PeerEvent>,
    ) -> Result<Self, PeerNetworkError> {
        let read_tx = db.tx().map_err(PeerNetworkError::from)?;
        let mut read_cursor = read_tx
            .cursor_read::<PeerListItems>()
            .map_err(PeerNetworkError::from)?;
        let walker = read_cursor.walk(None).map_err(PeerNetworkError::from)?;

        // The peer table is a local cache that is rediscovered from the network,
        // so one malformed row must not stop startup.
        let mut compact_peers = Vec::new();
        for row in walker {
            match row {
                Ok((peer_id, compact_item)) => compact_peers.push((peer_id, compact_item)),
                Err(DatabaseError::Decode) => {
                    warn!(
                        "Skipping a peer list row that does not decode; the peer can be rediscovered"
                    );
                }
                Err(err) => return Err(PeerNetworkError::from(err)),
            }
        }

        let peers: Vec<PeerListItem> = compact_peers
            .into_iter()
            .map(|(peer_id, compact_item)| {
                // Convert from PeerListItemInner (database format) to PeerListItem (application format)
                let inner: irys_types::PeerListItemInner = compact_item.into();
                PeerListItem::from_inner(inner, peer_id)
            })
            .collect();
        let inner = PeerListDataInner::new(peers, peer_service_sender, config, peer_events)?;
        Ok(Self(Arc::new(RwLock::new(inner))))
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn test_mock() -> Result<Self, PeerNetworkError> {
        let (sender, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let inner = PeerListDataInner::new(
            vec![],
            PeerNetworkSender::new(sender),
            &Config::new_with_random_peer_id(irys_types::NodeConfig::testing()),
            broadcast::channel::<PeerEvent>(100).0,
        )?;
        Ok(Self(Arc::new(RwLock::new(inner))))
    }

    pub fn from_peers(
        peers: Vec<PeerListItem>,
        peer_network: PeerNetworkSender,
        config: &Config,
        peer_events: broadcast::Sender<PeerEvent>,
    ) -> Result<Self, PeerNetworkError> {
        let inner = PeerListDataInner::new(peers, peer_network, config, peer_events)?;
        Ok(Self(Arc::new(RwLock::new(inner))))
    }

    pub fn add_or_update_peer(&self, peer: PeerListItem, is_staked: bool) {
        let mut inner = self.0.write().expect("PeerListDataInner lock poisoned");
        inner.add_or_update_peer(peer, is_staked);
    }

    /// Get a peer by their peer_id (V2)
    pub fn peer_by_id(&self, peer_id: &IrysPeerId) -> Option<PeerListItem> {
        let inner = self.read();
        inner
            .persistent_peers_cache
            .get(peer_id)
            .or_else(|| inner.unstaked_peer_purgatory.peek(peer_id))
            .cloned()
    }

    /// Increase peer score by mining address (looks up peer_id via mapping)
    pub fn increase_peer_score(&self, mining_addr: &IrysAddress, reason: ScoreIncreaseReason) {
        let mut inner = self.0.write().expect("PeerListDataInner lock poisoned");
        if let Some(&peer_id) = inner.miner_addr_to_peer_id_map.get(mining_addr) {
            inner.increase_score(&peer_id, reason);
        }
    }

    /// Increase peer score by peer_id directly (for iteration-based callers)
    pub fn increase_peer_score_by_peer_id(
        &self,
        peer_id: &IrysPeerId,
        reason: ScoreIncreaseReason,
    ) {
        let mut inner = self.0.write().expect("PeerListDataInner lock poisoned");
        inner.increase_score(peer_id, reason);
    }

    /// Decrease peer score by mining address (looks up peer_id via mapping)
    pub fn decrease_peer_score(&self, mining_addr: &IrysAddress, reason: ScoreDecreaseReason) {
        let mut inner = self.0.write().expect("PeerListDataInner lock poisoned");
        if let Some(&peer_id) = inner.miner_addr_to_peer_id_map.get(mining_addr) {
            inner.decrease_peer_score(&peer_id, reason);
        }
    }

    /// Decrease peer score by peer_id directly (for iteration-based callers)
    pub fn decrease_peer_score_by_peer_id(
        &self,
        peer_id: &IrysPeerId,
        reason: ScoreDecreaseReason,
    ) {
        let mut inner = self.0.write().expect("PeerListDataInner lock poisoned");
        inner.decrease_peer_score(peer_id, reason);
    }

    pub fn set_is_online(&self, mining_addr: &IrysAddress, is_online: bool) {
        let mut inner = self.0.write().expect("PeerListDataInner lock poisoned");
        // Look up peer_id from mining address
        let Some(&peer_id) = inner.miner_addr_to_peer_id_map.get(mining_addr) else {
            return; // Peer not found
        };
        inner.set_is_online(&peer_id, is_online);
    }

    /// Set peer's online status by peer_id directly (for iteration-based callers)
    pub fn set_is_online_by_peer_id(&self, peer_id: &IrysPeerId, is_online: bool) {
        let mut inner = self.0.write().expect("PeerListDataInner lock poisoned");
        inner.set_is_online(peer_id, is_online);
    }

    /// Get a peer from any cache (persistent or purgatory) by peer_id
    pub fn get_peer(&self, peer_id: &IrysPeerId) -> Option<PeerListItem> {
        let inner = self.read();
        inner
            .persistent_peers_cache
            .get(peer_id)
            .or_else(|| inner.unstaked_peer_purgatory.peek(peer_id))
            .cloned()
    }

    /// Addresses we advertise (`GET /v1/peer-list`, handshake `peers`).
    /// One socket triple per `peer_id`; low-score peers are omitted.
    pub fn all_known_peers(&self) -> Vec<PeerAddress> {
        self.read().advertised_addresses()
    }

    /// `peer_id`s that must be deleted from the peer-list table on the next flush.
    pub fn take_pending_db_removals(&self) -> HashSet<IrysPeerId> {
        let mut inner = self.0.write().expect("PeerListDataInner lock poisoned");
        std::mem::take(&mut inner.pending_db_removals)
    }

    /// Persistent rows and the peer-list deletes for one flush.
    ///
    /// Both come from the same write lock. Score promotion uses that lock
    /// to cancel a delete, so it cannot cancel one this call is about to take.
    pub fn snapshot_persistable_and_take_removals(
        &self,
    ) -> (Vec<(IrysPeerId, PeerListItem)>, HashSet<IrysPeerId>) {
        let mut inner = self.0.write().expect("PeerListDataInner lock poisoned");
        let peers = inner
            .persistent_peers_cache
            .iter()
            .map(|(peer_id, peer)| (*peer_id, peer.clone()))
            .collect();
        // The hook sits between the two reads and runs while this write
        // lock is held. A promotion from the hook cannot take the lock.
        #[cfg(feature = "test-utils")]
        {
            let hook = inner
                .between_snapshot_reads
                .0
                .lock()
                .expect("between-snapshot hook")
                .take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let removals = std::mem::take(&mut inner.pending_db_removals);
        (peers, removals)
    }

    /// Install the hook [`Self::snapshot_persistable_and_take_removals`] runs
    /// between its two reads. The hook must not wait on the peer-list write
    /// lock: this thread already holds it.
    #[cfg(feature = "test-utils")]
    pub fn test_set_between_snapshot_reads(&self, hook: impl FnOnce() + Send + 'static) {
        let inner = self.0.write().expect("PeerListDataInner lock poisoned");
        *inner
            .between_snapshot_reads
            .0
            .lock()
            .expect("between-snapshot hook") = Some(Box::new(hook));
    }

    /// `true` when `peer_id` is staged for deletion on the next flush.
    #[cfg(feature = "test-utils")]
    pub fn test_has_pending_db_removal(&self, peer_id: &IrysPeerId) -> bool {
        self.read().pending_db_removals.contains(peer_id)
    }

    /// `true` when `try_write` is [`std::sync::TryLockError::WouldBlock`].
    /// A poisoned lock panics. A free lock drops the guard and returns `false`.
    #[cfg(feature = "test-utils")]
    pub fn test_try_write_would_block(&self) -> bool {
        match self.0.try_write() {
            Err(std::sync::TryLockError::WouldBlock) => true,
            Ok(_guard) => false,
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("peer list lock poisoned"),
        }
    }

    /// Get all peers (persistent + purgatory) for gossip purposes
    pub fn all_peers(&self) -> AllPeersReadGuard<'_> {
        let guard = self.read();
        AllPeersReadGuard::new(guard)
    }

    /// Get only persistable peers (for database storage)
    pub fn persistable_peers(&self) -> HashMap<IrysPeerId, PeerListItem> {
        let guard = self.read();
        guard.persistent_peers_cache.clone()
    }

    /// Get persistable peers with their mining addresses (for database storage)
    /// Returns tuples of (IrysPeerId, PeerListItem) from the persistent_peers_cache.
    pub fn persistable_peers_with_mining_addr(&self) -> Vec<(IrysPeerId, PeerListItem)> {
        let guard = self.read();
        guard
            .persistent_peers_cache
            .iter()
            .map(|(peer_id, peer)| (*peer_id, peer.clone()))
            .collect()
    }

    pub fn temporary_peers(&self) -> LruCache<IrysPeerId, PeerListItem> {
        self.read().unstaked_peer_purgatory.clone()
    }

    /// Subscribe to peer lifecycle/activity events.
    pub fn subscribe_to_peer_events(&self) -> broadcast::Receiver<PeerEvent> {
        let guard = self.read();
        guard.peer_events.subscribe()
    }

    pub fn contains_api_address(&self, api_address: &SocketAddr) -> bool {
        self.read()
            .api_addr_to_peer_id_map
            .contains_key(api_address)
    }

    /// Wait until at least `min_count` peers are active+online, or `timeout` elapses.
    ///
    /// Returns the count of active+online peers when the wait ends. If the count is
    /// `>= min_count` the wait was satisfied; if it is less, the timeout fired and
    /// the caller is expected to proceed best-effort.
    pub async fn wait_for_active_peers(&self, min_count: usize, timeout: Duration) -> usize {
        let count_active = || -> usize {
            let bindings = self.read();
            let persistent = bindings
                .persistent_peers_cache
                .values()
                .filter(|peer| peer.is_active())
                .count();
            let purgatory = bindings
                .unstaked_peer_purgatory
                .iter()
                .map(|(_, v)| v)
                .filter(|peer| peer.is_active())
                .count();
            persistent + purgatory
        };

        // Fast path: already satisfied
        let initial = count_active();
        if initial >= min_count {
            return initial;
        }

        // Slow path: subscribe and recount on every event wakeup. Recounting (rather
        // than tracking deltas) ensures BecameInactive transitions correctly drop
        // the count.
        let mut rx = self.subscribe_to_peer_events();
        let deadline = tokio::time::Instant::now() + timeout;

        loop {
            let current = count_active();
            if current >= min_count {
                return current;
            }

            match tokio::time::timeout_at(deadline, rx.recv()).await {
                Ok(Ok(_)) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => continue,
                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed)) => {
                    warn!("peer events channel closed while waiting for active peers");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                    rx = self.subscribe_to_peer_events();
                }
                // Deadline elapsed: return whatever the current count is.
                Err(_) => return count_active(),
            }
        }
    }

    pub fn all_trusted_peers(&self) -> Vec<(IrysPeerId, PeerListItem)> {
        let guard = self.read();

        let mut peers: Vec<(IrysPeerId, PeerListItem)> = Vec::new();

        // Add peers from persistent cache
        peers.extend(
            guard
                .persistent_peers_cache
                .iter()
                .map(|(key, value)| (*key, value.clone())),
        );

        // Add peers from purgatory
        peers.extend(
            guard
                .unstaked_peer_purgatory
                .iter()
                .map(|(key, value)| (*key, value.clone())),
        );

        peers.retain(|(_peer_id, peer)| {
            guard
                .trusted_peers_api_to_gossip_addresses
                .contains_key(&peer.address.api)
        });

        peers.sort_by_key(|(_address, peer)| peer.reputation_score.get());
        peers.reverse();

        peers
    }

    pub fn online_trusted_peers(&self) -> Vec<(IrysPeerId, PeerListItem)> {
        let mut trusted_peers = self.all_trusted_peers();
        trusted_peers.retain(|(_peer_id, peer)| peer.is_online);
        trusted_peers
    }

    pub fn trusted_peer_api_to_gossip_addresses(&self) -> HashMap<SocketAddr, SocketAddr> {
        self.read().trusted_peers_api_to_gossip_addresses.clone()
    }

    pub fn top_active_peers(
        &self,
        limit: Option<usize>,
        exclude_peers: Option<HashSet<IrysPeerId>>,
    ) -> Vec<(IrysPeerId, PeerListItem)> {
        let guard = self.read();

        // Create a chained iterator that combines both peer sources
        let persistent_peers = guard
            .persistent_peers_cache
            .iter()
            .map(|(key, value)| (*key, value.clone()));

        let purgatory_peers = guard
            .unstaked_peer_purgatory
            .iter()
            .filter(|(_, peer)| peer.reputation_score.is_reputable())
            .map(|(key, value)| (*key, value.clone()));

        // Chain iterators and apply all filters in one pass
        let filtered_peers = persistent_peers
            .chain(purgatory_peers)
            .filter(|(peer_id, peer)| {
                let exclude = exclude_peers
                    .as_ref()
                    .is_some_and(|excluded| excluded.contains(peer_id));
                !exclude && peer.is_active()
            });

        let mut peers: Vec<(IrysPeerId, PeerListItem)> = filtered_peers.collect();

        peers.sort_by_key(|(_address, peer)| peer.reputation_score.get());
        peers.reverse();

        if let Some(truncate) = limit {
            peers.truncate(truncate);
        }

        peers
    }

    /// The peer's latest health probe answered `GossipDisabled`.
    /// The peer stays online and eligible for pulls, at a lower rank.
    pub fn mark_not_gossiping(&self, peer_id: &IrysPeerId) {
        self.0
            .write()
            .expect("PeerListDataInner lock poisoned")
            .not_gossiping
            .insert(*peer_id);
    }

    /// The peer is serving again: a `Healthy` probe, or an accepted pull.
    pub fn clear_not_gossiping(&self, peer_id: &IrysPeerId) {
        self.0
            .write()
            .expect("PeerListDataInner lock poisoned")
            .not_gossiping
            .remove(peer_id);
    }

    pub fn is_not_gossiping(&self, peer_id: &IrysPeerId) -> bool {
        self.read().not_gossiping.contains(peer_id)
    }

    /// Peers whose latest health probe answered `GossipDisabled`.
    pub fn not_gossiping(&self) -> HashSet<IrysPeerId> {
        self.read().not_gossiping.clone()
    }

    pub fn all_peers_sorted_by_score(&self) -> Vec<(IrysPeerId, PeerListItem)> {
        let guard = self.read();

        // Create a chained iterator that combines both peer sources
        let persistent_peers = guard
            .persistent_peers_cache
            .iter()
            .map(|(key, value)| (*key, value.clone()));

        let purgatory_peers = guard
            .unstaked_peer_purgatory
            .iter()
            .map(|(key, value)| (*key, value.clone()));

        let all_peers = persistent_peers.chain(purgatory_peers);
        let mut peers: Vec<(IrysPeerId, PeerListItem)> = all_peers.collect();

        peers.sort_by_key(|(_address, peer)| peer.reputation_score.get());
        peers.reverse();

        peers
    }

    /// Peers worth re-probing. Keyed on `is_active`, not reputation alone:
    /// that misses well-scored peers that are merely offline, and returns
    /// nothing at all when scoring is disabled.
    pub fn inactive_peers(&self) -> Vec<(IrysPeerId, PeerListItem)> {
        let guard = self.read();
        let mut inactive = Vec::new();

        // Add inactive peers from main cache
        inactive.extend(
            guard
                .persistent_peers_cache
                .iter()
                .filter(|(_peer_id, peer)| !peer.is_active())
                .map(|(peer_id, peer)| (*peer_id, peer.clone())),
        );

        // Add inactive peers from purgatory
        inactive.extend(
            guard
                .unstaked_peer_purgatory
                .iter()
                .filter(|(_peer_id, peer)| !peer.is_active())
                .map(|(peer_id, peer)| (*peer_id, peer.clone())),
        );

        inactive
    }

    pub fn peer_by_gossip_address(&self, address: SocketAddr) -> Option<PeerListItem> {
        let binding = self.read();
        let peer_id = binding
            .gossip_addr_to_peer_id_map
            .get(&address.ip())
            .copied()?;
        binding
            .persistent_peers_cache
            .get(&peer_id)
            .or_else(|| binding.unstaked_peer_purgatory.peek(&peer_id))
            .cloned()
    }

    pub fn peer_by_mining_address(&self, mining_address: &IrysAddress) -> Option<PeerListItem> {
        let binding = self.read();
        // Use the miner_address -> peer_id mapping
        let peer_id = binding.miner_addr_to_peer_id_map.get(mining_address)?;
        binding
            .persistent_peers_cache
            .get(peer_id)
            .or_else(|| binding.unstaked_peer_purgatory.peek(peer_id))
            .cloned()
    }

    /// Get mining address for a peer by their peer_id (reverse lookup)
    pub fn mining_address_by_peer_id(&self, peer_id: &IrysPeerId) -> Option<IrysAddress> {
        let binding = self.read();
        binding.peer_id_to_miner_addr_map.get(peer_id).copied()
    }

    pub fn peer_by_api_address(&self, address: SocketAddr) -> Option<PeerListItem> {
        let binding = self.read();
        let peer_id = binding.api_addr_to_peer_id_map.get(&address).copied()?;
        binding
            .persistent_peers_cache
            .get(&peer_id)
            .or_else(|| binding.unstaked_peer_purgatory.peek(&peer_id))
            .cloned()
    }

    /// Evict a peer (identified by its API address) from the in-memory cache.
    /// Lookups this peer owns are cleared. A mining address that another peer
    /// still uses is rebound to that peer. Returns the removed peer if it was
    /// present. Used when a handshake is rejected on network-membership grounds
    /// (e.g. a `chain_id` mismatch): the gossip data plane (`check_peer_v*`)
    /// trusts cache membership, so a peer we can no longer peer with must be
    /// removed from the cache, not merely left un-handshaked.
    pub fn remove_peer_by_api_address(&self, api_address: &SocketAddr) -> Option<PeerListItem> {
        let mut guard = self.0.write().expect("PeerListDataInner lock poisoned");
        guard.remove_peer_by_api_address(api_address)
    }

    pub fn get_trusted_peer_gossip_address(&self, api_address: SocketAddr) -> Option<SocketAddr> {
        let binding = self.read();
        binding
            .config
            .node_config
            .trusted_peers
            .iter()
            .find(|p| p.api == api_address)
            .map(|p| p.gossip)
    }

    pub fn is_a_trusted_peer(&self, miner_address: IrysAddress, source_ip: IpAddr) -> bool {
        let binding = self.read();

        // Look up peer_id from miner address, then check caches
        let peer_id = match binding.miner_addr_to_peer_id_map.get(&miner_address) {
            Some(id) => *id,
            None => return false,
        };

        // Check both persistent cache and purgatory
        let peer = binding
            .persistent_peers_cache
            .get(&peer_id)
            .or_else(|| binding.unstaked_peer_purgatory.peek(&peer_id));

        let Some(peer) = peer else {
            return false;
        };
        let peer_api_ip = peer.address.api.ip();
        let peer_gossip_ip = peer.address.gossip.ip();

        let ip_matches_cached_ip = source_ip == peer_gossip_ip;
        let ip_is_in_a_trusted_list = binding
            .trusted_peers_api_to_gossip_addresses
            .iter()
            .any(|(api, _gossip)| api.ip() == peer_api_ip);

        ip_matches_cached_ip && ip_is_in_a_trusted_list
    }

    pub async fn request_payload_from_the_network(
        &self,
        evm_payload_hash: B256,
        use_trusted_peers_only: bool,
    ) -> Result<(), PeerNetworkError> {
        let sender = {
            self.0
                .read()
                .expect("PeerListDataInner lock poisoned")
                .peer_network_service_sender
                .clone()
        };
        sender
            .request_payload_to_be_gossiped_from_network(evm_payload_hash, use_trusted_peers_only)
            .await
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, PeerListDataInner> {
        self.0.read().expect("PeerListDataInner lock poisoned")
    }

    pub fn peer_count(&self) -> usize {
        let guard = self.read();
        guard.persistent_peers_cache.len() + guard.unstaked_peer_purgatory.len()
    }

    /// Check if a peer API address is allowed based on the peer filter mode
    pub fn is_peer_allowed(&self, api_address: &SocketAddr) -> bool {
        let guard = self.read();
        // If whitelist is empty, all peers are allowed (unrestricted mode)
        guard.peer_whitelist.is_empty() || guard.peer_whitelist.contains(api_address)
    }

    /// Add peers to the whitelist (used for TrustedAndHandshake mode)
    pub fn add_peers_to_whitelist(&self, peer_addresses: Vec<SocketAddr>) {
        let mut guard = self.0.write().expect("PeerListDataInner lock poisoned");
        for address in peer_addresses {
            guard.peer_whitelist.insert(address);
        }
    }

    /// Check if an API address is a trusted peer
    pub fn is_trusted_peer(&self, api_address: &SocketAddr) -> bool {
        let guard = self.read();
        guard
            .trusted_peers_api_to_gossip_addresses
            .contains_key(api_address)
    }

    /// Record handshake-observed software version / consensus config hash.
    pub fn observe_handshake(
        &self,
        api_address: SocketAddr,
        software_version: Option<semver::Version>,
        consensus_config_hash: Option<irys_types::H256>,
    ) {
        let mut inner = self.0.write().expect("PeerListDataInner lock poisoned");
        inner.observe_handshake(api_address, software_version, consensus_config_hash);
    }

    /// Initiate a handshake with a peer by its API address. If force is set to true, the networking
    /// service will attempt to handshake even if the previous handshake was successful.
    pub fn initiate_handshake(
        &self,
        api_address: SocketAddr,
        gossip_address: SocketAddr,
        force: bool,
    ) {
        let guard = self.read();
        guard.initiate_handshake(api_address, gossip_address, force);
    }
}

impl PeerListDataInner {
    pub fn new(
        peers: Vec<PeerListItem>,
        peer_network_sender: PeerNetworkSender,
        config: &Config,
        peer_events: broadcast::Sender<PeerEvent>,
    ) -> Result<Self, PeerNetworkError> {
        let trusted_peers_api_to_gossip_addresses: HashMap<SocketAddr, SocketAddr> = config
            .node_config
            .trusted_peers
            .iter()
            .map(|p| (p.api, p.gossip))
            .collect();

        // Initialize whitelist based on peer filter mode
        let peer_api_ip_whitelist = match config.node_config.peer_filter_mode {
            PeerFilterMode::Unrestricted => HashSet::new(), // No restrictions
            PeerFilterMode::TrustedOnly | PeerFilterMode::TrustedAndHandshake => {
                let mut ip_whitelist: HashSet<SocketAddr> = trusted_peers_api_to_gossip_addresses
                    .keys()
                    .copied()
                    .collect();
                ip_whitelist.extend(config.node_config.initial_whitelist.clone());
                ip_whitelist
            }
        };

        let mut peer_list = Self {
            persistent_peers_cache: HashMap::new(),
            unstaked_peer_purgatory: LruCache::new(
                std::num::NonZeroUsize::new(UNSTAKED_PEER_PURGATORY_CAPACITY)
                    .expect("Expected to be able to create an LRU cache"),
            ),
            miner_addr_to_peer_id_map: HashMap::new(),
            peer_id_to_miner_addr_map: HashMap::new(),
            gossip_addr_to_peer_id_map: HashMap::new(),
            api_addr_to_peer_id_map: HashMap::new(),
            pending_db_removals: HashSet::new(),
            demoted_until_stake: HashSet::new(),
            not_gossiping: HashSet::new(),
            pending_handshake: LruCache::new(
                std::num::NonZeroUsize::new(PENDING_HANDSHAKE_CAPACITY)
                    .expect("PENDING_HANDSHAKE_CAPACITY > 0"),
            ),
            trusted_peers_api_to_gossip_addresses,
            peer_whitelist: peer_api_ip_whitelist,
            peer_network_service_sender: peer_network_sender,
            peer_events,
            config: config.clone(),
            #[cfg(feature = "test-utils")]
            between_snapshot_reads: BetweenSnapshotReads::default(),
        };

        // One row per process: the generated `peer_id` is the identity, and the
        // gossip listen socket is unique per process (two nodes cannot bind it).
        // A V1 leftover (`peer_id == mining_address`) can sit next to a V2 row
        // for the same process after upgrade; the flush path only inserts, so
        // the leftover key survives restart unless we drop it here and stage it
        // for delete. Do not collapse on mining address — observers never stake
        // and two processes can share a copied mining key.
        let mut by_gossip: HashMap<SocketAddr, PeerListItem> = HashMap::new();
        for mut peer_list_item in peers {
            if !config.node_config.p2p_gossip.enable_scoring {
                peer_list_item.reputation_score.set_to_max();
            }

            let gossip = peer_list_item.address.gossip;
            match by_gossip.remove(&gossip) {
                None => {
                    by_gossip.insert(gossip, peer_list_item);
                }
                Some(existing) => {
                    let (keep, drop) = Self::prefer_canonical_item(existing, peer_list_item);
                    if drop.peer_id != keep.peer_id {
                        peer_list.pending_db_removals.insert(drop.peer_id);
                    }
                    by_gossip.insert(keep.address.gossip, keep);
                }
            }
        }

        for peer_list_item in by_gossip.into_values() {
            let peer_id = peer_list_item.peer_id;
            let mining_address = peer_list_item.mining_address;
            let address = peer_list_item.address;

            peer_list
                .gossip_addr_to_peer_id_map
                .insert(peer_list_item.address.gossip.ip(), peer_id);
            peer_list
                .api_addr_to_peer_id_map
                .insert(address.api, peer_id);
            peer_list
                .miner_addr_to_peer_id_map
                .insert(mining_address, peer_id);
            peer_list
                .peer_id_to_miner_addr_map
                .insert(peer_id, mining_address);
            peer_list
                .persistent_peers_cache
                .insert(peer_id, peer_list_item);
        }

        Ok(peer_list)
    }

    fn observe_handshake(
        &mut self,
        api_address: SocketAddr,
        software_version: Option<semver::Version>,
        consensus_config_hash: Option<irys_types::H256>,
    ) {
        let Some(peer_id) = self.api_addr_to_peer_id_map.get(&api_address).copied() else {
            self.pending_handshake
                .put(api_address, (software_version, consensus_config_hash));
            return;
        };
        let peer = if let Some(peer) = self.persistent_peers_cache.get_mut(&peer_id) {
            Some(peer)
        } else {
            self.unstaked_peer_purgatory.get_mut(&peer_id)
        };
        if let Some(peer) = peer {
            peer.merge_handshake_observed(software_version, consensus_config_hash);
            self.pending_handshake.pop(&api_address);
        }
    }

    fn apply_pending_handshake(&mut self, api_address: SocketAddr) {
        let Some((software_version, consensus_config_hash)) =
            self.pending_handshake.pop(&api_address)
        else {
            return;
        };
        let Some(peer_id) = self.api_addr_to_peer_id_map.get(&api_address).copied() else {
            debug!(
                "Dropped pending handshake observation for {api_address}: peer not in address map"
            );
            return;
        };
        let peer = if let Some(peer) = self.persistent_peers_cache.get_mut(&peer_id) {
            Some(peer)
        } else {
            self.unstaked_peer_purgatory.get_mut(&peer_id)
        };
        if let Some(peer) = peer {
            peer.merge_handshake_observed(software_version, consensus_config_hash);
        } else {
            debug!(
                "Dropped pending handshake observation for {api_address}: peer {peer_id:?} not in cache"
            );
        }
    }

    /// Helper to emit a peer event to the event bus
    fn emit_peer_event(&self, event: PeerEvent) {
        if let Err(e) = self.peer_events.send(event) {
            tracing::debug!(
                custom.error = ?e,
                "Failed to broadcast peer event"
            );
        }
    }

    pub fn add_or_update_peer(&mut self, mut peer: PeerListItem, is_staked: bool) {
        // If scoring is disabled, set all peer scores to max, the same as in the constructor
        if !self.config.node_config.p2p_gossip.enable_scoring {
            peer.reputation_score.set_to_max();
        }

        // At this point, peer should already have peer_id and mining_address set
        let peer_id = peer.peer_id;
        let mining_addr = peer.mining_address;

        // A first insert is not a score change. Rescan only when a row that
        // was already cached crosses the activity threshold. A regenerated
        // id has no row yet. The row that shares its gossip socket is that
        // peer. Read its activity before the update replaces the score.
        let mut was_present = self.persistent_peers_cache.contains_key(&peer_id)
            || self.unstaked_peer_purgatory.contains(&peer_id);
        let mut was_active = self
            .persistent_peers_cache
            .get(&peer_id)
            .map(PeerListItem::is_active)
            .or_else(|| {
                self.unstaked_peer_purgatory
                    .peek(&peer_id)
                    .map(PeerListItem::is_active)
            })
            .unwrap_or(false);
        if !was_present
            && let Some(old_id) = self.find_peer_id_sharing_gossip(peer.address.gossip, peer_id)
            && let Some(prior_active) = self
                .persistent_peers_cache
                .get(&old_id)
                .map(PeerListItem::is_active)
                .or_else(|| {
                    self.unstaked_peer_purgatory
                        .peek(&old_id)
                        .map(PeerListItem::is_active)
                })
        {
            was_present = true;
            was_active = prior_active;
        }

        let is_updated = self.add_or_update_peer_internal(peer.clone(), is_staked);
        self.apply_pending_handshake(peer.address.api);

        // Determine a new active state
        let now_peer = self
            .persistent_peers_cache
            .get(&peer_id)
            .cloned()
            .or_else(|| self.unstaked_peer_purgatory.peek(&peer_id).cloned());

        if let Some(now_peer) = now_peer {
            let now_active = now_peer.is_active();
            if was_present && was_active != now_active {
                self.reselect_mining_address_lookup(now_peer.mining_address);
            }
            if !was_active && now_active {
                self.emit_peer_event(PeerEvent::BecameActive {
                    mining_addr,
                    peer: now_peer,
                });
            }
        }

        if is_updated {
            debug!(
                "Sending PeerUpdated message to the service for persistent peer {:?}",
                mining_addr
            );
            // Notify the peer list service that a peer was updated
            if let Err(e) = self
                .peer_network_service_sender
                .announce_yourself_to_peer(peer)
            {
                error!("Failed to send peer updated message: {:?}", e);
            }
            // Emit a generic PeerUpdated for other subscribers
            if let Some(updated_peer) = self
                .persistent_peers_cache
                .get(&peer_id)
                .cloned()
                .or_else(|| self.unstaked_peer_purgatory.peek(&peer_id).cloned())
            {
                self.emit_peer_event(PeerEvent::PeerUpdated {
                    mining_addr,
                    peer: updated_peer,
                });
            }
        }
    }

    pub fn initiate_handshake(
        &self,
        api_address: SocketAddr,
        gossip_address: SocketAddr,
        force: bool,
    ) {
        if let Err(send_error) =
            self.peer_network_service_sender
                .initiate_handshake(api_address, gossip_address, force)
        {
            error!("Failed to send a force announce message: {:?}", send_error);
        }
    }

    fn set_is_online(&mut self, peer_id: &IrysPeerId, is_online: bool) {
        let mut became_active: Option<irys_types::PeerListItem> = None;
        let mut became_inactive: Option<irys_types::PeerListItem> = None;
        let mut changed_mining: Option<IrysAddress> = None;
        if let Some(peer) = self.persistent_peers_cache.get_mut(peer_id) {
            let was_active = peer.is_active();
            peer.is_online = is_online;
            let now_active = peer.is_active();
            if was_active != now_active {
                changed_mining = Some(peer.mining_address);
            }
            if !was_active && now_active {
                became_active = Some(peer.clone());
            }
            if was_active && !now_active {
                became_inactive = Some(peer.clone());
            }
        } else if let Some(peer) = self.unstaked_peer_purgatory.get_mut(peer_id) {
            let was_active = peer.is_active();
            peer.is_online = is_online;
            let now_active = peer.is_active();
            if was_active != now_active {
                changed_mining = Some(peer.mining_address);
            }
            if !was_active && now_active {
                became_active = Some(peer.clone());
            }
            if was_active && !now_active {
                became_inactive = Some(peer.clone());
            }
        }
        if let Some(mining_addr) = changed_mining {
            self.reselect_mining_address_lookup(mining_addr);
        }
        if let Some(peer) = became_active {
            let mining_addr = peer.mining_address;
            self.emit_peer_event(PeerEvent::BecameActive { mining_addr, peer });
        }
        if let Some(peer) = became_inactive {
            let mining_addr = peer.mining_address;
            self.emit_peer_event(PeerEvent::BecameInactive { mining_addr, peer });
        }
    }

    pub fn increase_score(&mut self, peer_id: &IrysPeerId, reason: ScoreIncreaseReason) {
        if !self.config.node_config.p2p_gossip.enable_scoring {
            return;
        }

        if self.persistent_peers_cache.contains_key(peer_id) {
            let became_active = {
                let peer = self
                    .persistent_peers_cache
                    .get_mut(peer_id)
                    .expect("peer is in the persistent cache");
                let was_active = peer.is_active();
                match reason {
                    ScoreIncreaseReason::Online => {
                        peer.reputation_score.increase_online();
                    }
                    ScoreIncreaseReason::DataRequest => {
                        peer.reputation_score.increase_online();
                    }
                    ScoreIncreaseReason::TimelyResponse => {
                        peer.reputation_score.increase_online();
                    }
                }
                let now_active = peer.is_active();
                (!was_active && now_active).then(|| peer.clone())
            };
            if let Some(peer) = became_active {
                let mining_addr = peer.mining_address;
                self.reselect_mining_address_lookup(mining_addr);
                self.emit_peer_event(PeerEvent::BecameActive { mining_addr, peer });
            }
        } else if let Some(peer) = self.unstaked_peer_purgatory.get_mut(peer_id) {
            // Update score in purgatory
            let was_active = peer.is_active();
            match reason {
                ScoreIncreaseReason::Online => {
                    peer.reputation_score.increase_online();
                }
                ScoreIncreaseReason::DataRequest => {
                    peer.reputation_score.increase_online();
                }
                ScoreIncreaseReason::TimelyResponse => {
                    peer.reputation_score.increase_online();
                }
            }

            if peer.reputation_score.is_persistable() && !self.demoted_until_stake.contains(peer_id)
            {
                debug!(
                    "Unstaked peer {:?} has reached persistence threshold, promoting to persistent cache",
                    peer_id
                );
                // Move from purgatory to persistent cache. A delete staged
                // while this id was away must not erase the row flush stores.
                let peer_clone = peer.clone();
                self.pending_db_removals.remove(peer_id);
                self.unstaked_peer_purgatory.pop(peer_id);
                self.persistent_peers_cache.insert(*peer_id, peer_clone);
            }

            // Check post-state (may be in persistent now)
            let now_peer = self
                .persistent_peers_cache
                .get(peer_id)
                .cloned()
                .or_else(|| self.unstaked_peer_purgatory.peek(peer_id).cloned());
            if let Some(now_peer) = now_peer {
                let now_active = now_peer.is_active();
                if !was_active && now_active {
                    let mining_addr = now_peer.mining_address;
                    self.reselect_mining_address_lookup(mining_addr);
                    self.emit_peer_event(PeerEvent::BecameActive {
                        mining_addr,
                        peer: now_peer,
                    });
                }
            }
        }
    }

    pub fn decrease_peer_score(&mut self, peer_id: &IrysPeerId, reason: ScoreDecreaseReason) {
        if !self.config.node_config.p2p_gossip.enable_scoring {
            warn!(
                "Would've decreased score for peer {:?}, reason: {:?}",
                peer_id, reason
            );
            return;
        }
        warn!(
            "Decreasing score for peer {:?}, reason: {:?}",
            peer_id, reason
        );

        // Check the persistent cache first
        if let Some(peer_item) = self.persistent_peers_cache.get_mut(peer_id) {
            let was_active = peer_item.is_active();
            match reason {
                ScoreDecreaseReason::BogusData(message) => {
                    peer_item.reputation_score.decrease_bogus_data(&message);
                }
                ScoreDecreaseReason::Offline(message) => {
                    peer_item.reputation_score.decrease_offline(&message);
                }
                ScoreDecreaseReason::SlowResponse => {
                    peer_item.reputation_score.decrease_slow();
                }
                ScoreDecreaseReason::NetworkError(message) => {
                    peer_item.reputation_score.decrease_network_error(&message);
                }
            }

            // Don't propagate inactive peers. `all_known_peers` projects from
            // `is_reputable()`, so dropping below the threshold unlists the
            // address without deleting the cached item.
            if !peer_item.reputation_score.is_reputable() {
                warn!(
                    "Peer's {:?} score dropped below an active threshold, excluding from advertised peer list",
                    peer_id
                );
            }
            let now_active = peer_item.is_active();
            let became_inactive = (was_active && !now_active).then(|| {
                warn!("Peer {:?} became inactive", peer_id);
                (peer_item.mining_address, peer_item.clone())
            });
            if let Some((mining_addr, peer_clone)) = became_inactive {
                self.reselect_mining_address_lookup(mining_addr);
                self.emit_peer_event(PeerEvent::BecameInactive {
                    mining_addr,
                    peer: peer_clone,
                });
            }
        } else {
            let should_evict =
                if let Some(peer_item) = self.unstaked_peer_purgatory.get_mut(peer_id) {
                    match reason {
                        ScoreDecreaseReason::BogusData(message) => {
                            peer_item.reputation_score.decrease_bogus_data(&message);
                        }
                        ScoreDecreaseReason::Offline(message) => {
                            peer_item.reputation_score.decrease_offline(&message);
                        }
                        ScoreDecreaseReason::SlowResponse => {
                            peer_item.reputation_score.decrease_slow();
                        }
                        // Transient network errors should not drive purgatory
                        // eviction. An unstaked peer reachable now can become
                        // unreachable for seconds at a time during honest
                        // overload. Keep the peer in purgatory and let the
                        // next successful request re-confirm liveness instead
                        // of eroding the reputation toward eviction.
                        ScoreDecreaseReason::NetworkError(message) => {
                            debug!(
                                ?peer_id,
                                ?message,
                                "Network error on unstaked purgatory peer ignored \
                                 (no reputation decrement)"
                            );
                        }
                    }
                    !peer_item.reputation_score.is_reputable()
                } else {
                    false
                };

            if should_evict && let Some(peer) = self.unstaked_peer_purgatory.pop(peer_id) {
                let mining_addr = peer.mining_address;
                self.unlink_peer_lookups(*peer_id, &peer);
                debug!("Removed unstaked peer {:?} from all caches", peer_id);
                self.emit_peer_event(PeerEvent::PeerRemoved { mining_addr, peer });
            }
        }
    }

    /// Remove a peer from the persistent cache or purgatory. Lookups this peer
    /// owns are cleared. A mining address that another peer still uses is
    /// rebound to that peer. Emits `PeerRemoved`. Returns the removed peer if
    /// it was present.
    fn remove_peer_by_api_address(&mut self, api_address: &SocketAddr) -> Option<PeerListItem> {
        let peer_id = *self.api_addr_to_peer_id_map.get(api_address)?;
        let peer = self
            .persistent_peers_cache
            .remove(&peer_id)
            .or_else(|| self.unstaked_peer_purgatory.pop(&peer_id))?;
        let mining_addr = peer.mining_address;
        self.unlink_peer_lookups(peer_id, &peer);
        debug!(
            "Evicted peer {:?} (api {:?}) from all caches",
            peer_id, api_address
        );
        self.emit_peer_event(PeerEvent::PeerRemoved {
            mining_addr,
            peer: peer.clone(),
        });
        Some(peer)
    }

    /// Helper method to update a peer in any cache (persistent or purgatory)
    fn update_peer_in_cache<F>(
        &mut self,
        mining_addr: IrysAddress,
        peer_id: IrysPeerId,
        peer: PeerListItem,
        peer_address: PeerAddress,
        cache_getter: F,
        address_updater: fn(&mut Self, IrysAddress, IrysPeerId, PeerAddress, ProtocolVersion),
        cache_name: &str,
    ) -> bool
    where
        F: FnOnce(&mut Self) -> Option<&mut PeerListItem>,
    {
        let Some(existing_peer) = cache_getter(self) else {
            warn!(
                "Peer {:?} is not found in the {} cache, which shouldn't happen",
                mining_addr, cache_name
            );
            return false;
        };

        let (handshake_cooldown_expired, old_mining_addr, old_address) = {
            let handshake_cooldown_expired =
                existing_peer.last_seen + HANDSHAKE_COOLDOWN < peer.last_seen;
            let old_mining_addr = existing_peer.mining_address;
            let old_address = existing_peer.address;
            existing_peer.last_seen = peer.last_seen;
            existing_peer.reputation_score = peer.reputation_score;
            existing_peer.protocol_version = peer.protocol_version;
            existing_peer.mining_address = mining_addr;
            existing_peer.merge_handshake_meta(&peer);
            (handshake_cooldown_expired, old_mining_addr, old_address)
        };

        let mining_address_changed = old_mining_addr != mining_addr;
        if mining_address_changed {
            self.update_mining_address_mappings(peer_id, old_mining_addr, mining_addr);
        }

        if old_address != peer_address {
            debug!(
                "Peer address mismatch, updating from {:?} to {:?}",
                old_address, peer_address
            );
            address_updater(
                self,
                mining_addr,
                peer_id,
                peer_address,
                peer.protocol_version,
            );
            if let Some(updated_peer) = self
                .persistent_peers_cache
                .get(&peer_id)
                .cloned()
                .or_else(|| self.unstaked_peer_purgatory.peek(&peer_id).cloned())
            {
                self.emit_peer_event(PeerEvent::PeerUpdated {
                    mining_addr,
                    peer: updated_peer,
                });
            }
            true
        } else if handshake_cooldown_expired {
            debug!(
                "Peer address {} is the same, but the handshake cooldown has expired, so we need to re-handshake",
                peer_address.gossip.ip()
            );
            address_updater(
                self,
                mining_addr,
                peer_id,
                peer_address,
                peer.protocol_version,
            );
            if let Some(updated_peer) = self
                .persistent_peers_cache
                .get(&peer_id)
                .cloned()
                .or_else(|| self.unstaked_peer_purgatory.peek(&peer_id).cloned())
            {
                self.emit_peer_event(PeerEvent::PeerUpdated {
                    mining_addr,
                    peer: updated_peer,
                });
            }
            true
        } else if mining_address_changed {
            true
        } else {
            debug!(
                "Peer {:?} ({}) address is the same, no update needed",
                mining_addr,
                peer_address.gossip.ip()
            );
            false
        }
    }

    /// Helper method to update a peer in the persistent cache
    fn update_peer_in_persistent_cache(
        &mut self,
        mining_addr: IrysAddress,
        peer_id: IrysPeerId,
        peer: PeerListItem,
        peer_address: PeerAddress,
    ) -> bool {
        self.update_peer_in_cache(
            mining_addr,
            peer_id,
            peer,
            peer_address,
            |slf| slf.persistent_peers_cache.get_mut(&peer_id),
            Self::update_peer_address,
            "persistent",
        )
    }

    /// Helper method to update a peer in the purgatory cache
    fn update_peer_in_purgatory_cache(
        &mut self,
        mining_addr: IrysAddress,
        peer_id: IrysPeerId,
        peer: PeerListItem,
        peer_address: PeerAddress,
    ) -> bool {
        self.update_peer_in_cache(
            mining_addr,
            peer_id,
            peer,
            peer_address,
            |slf| slf.unstaked_peer_purgatory.get_mut(&peer_id),
            Self::update_peer_address_purgatory,
            "purgatory",
        )
    }

    /// Helper method to add a peer to a cache with address mappings
    fn add_peer_to_cache(
        &mut self,
        mining_addr: IrysAddress,
        peer_id: IrysPeerId,
        peer: PeerListItem,
        peer_address: PeerAddress,
        gossip_addr: SocketAddr,
        is_persistent: bool,
    ) {
        if is_persistent {
            self.persistent_peers_cache.insert(peer_id, peer);
        } else if let Some((evicted_id, evicted)) = self.unstaked_peer_purgatory.push(peer_id, peer)
            && evicted_id != peer_id
        {
            self.unlink_peer_lookups(evicted_id, &evicted);
        }

        self.gossip_addr_to_peer_id_map
            .insert(gossip_addr.ip(), peer_id);
        self.api_addr_to_peer_id_map
            .insert(peer_address.api, peer_id);
        self.miner_addr_to_peer_id_map.insert(mining_addr, peer_id);
        self.peer_id_to_miner_addr_map.insert(peer_id, mining_addr);
    }

    /// Helper method to update address mappings
    fn update_address_mappings(
        &mut self,
        _mining_addr: IrysAddress,
        peer_id: IrysPeerId,
        old_address: PeerAddress,
        new_address: PeerAddress,
    ) {
        self.gossip_addr_to_peer_id_map
            .remove(&old_address.gossip.ip());
        self.gossip_addr_to_peer_id_map
            .insert(new_address.gossip.ip(), peer_id);
        self.api_addr_to_peer_id_map.remove(&old_address.api);
        self.api_addr_to_peer_id_map
            .insert(new_address.api, peer_id);
        self.pending_handshake.pop(&old_address.api);
    }

    fn update_mining_address_mappings(
        &mut self,
        peer_id: IrysPeerId,
        old_mining_addr: IrysAddress,
        new_mining_addr: IrysAddress,
    ) {
        info!(
            peer_id = %peer_id,
            old_mining_address = %old_mining_addr,
            new_mining_address = %new_mining_addr,
            "Peer changed mining address"
        );

        // The handshake signature proves the new mining key only. It does not
        // prove ownership of the peer id. The row is already in its final
        // cache under the new key, so the same active-first rule applies.
        // An offline rotation cannot replace a peer that can serve. The
        // rotating peer is still selected when it is the only row at that key.
        self.release_mining_address_lookup(peer_id, old_mining_addr);
        self.peer_id_to_miner_addr_map
            .insert(peer_id, new_mining_addr);
        self.assign_mining_address_lookup(new_mining_addr, None);
    }

    fn advertised_addresses(&self) -> Vec<PeerAddress> {
        self.persistent_peers_cache
            .values()
            .chain(self.unstaked_peer_purgatory.iter().map(|(_, peer)| peer))
            .filter(|peer| peer.reputation_score.is_reputable())
            .map(|peer| peer.address)
            .collect()
    }

    /// V1 handshakes set `peer_id` to the mining address. A later V2 handshake
    /// from the same process uses the generated gossip id.
    fn is_v1_identity(peer: &PeerListItem) -> bool {
        peer.peer_id == IrysPeerId::from(peer.mining_address)
    }

    fn prefer_canonical_item(a: PeerListItem, b: PeerListItem) -> (PeerListItem, PeerListItem) {
        let a_v1 = Self::is_v1_identity(&a);
        let b_v1 = Self::is_v1_identity(&b);
        match (a_v1, b_v1) {
            (true, false) => (b, a),
            (false, true) => (a, b),
            _ if b.last_seen > a.last_seen => (b, a),
            _ => (a, b),
        }
    }

    /// Drop `peer_id`'s claim on the lookup for `mining_addr`. The caller has
    /// already removed the peer or is changing its address.
    fn release_mining_address_lookup(&mut self, peer_id: IrysPeerId, mining_addr: IrysAddress) {
        if self.miner_addr_to_peer_id_map.get(&mining_addr) == Some(&peer_id) {
            // A mining address is not unique. Prefer a peer that can serve.
            self.assign_mining_address_lookup(mining_addr, Some(peer_id));
        }
    }

    /// The lookup follows reachability. An activity change can make a different
    /// row the one data sync should use.
    fn reselect_mining_address_lookup(&mut self, mining_addr: IrysAddress) {
        if self.miner_addr_to_peer_id_map.contains_key(&mining_addr) {
            self.assign_mining_address_lookup(mining_addr, None);
        }
    }

    fn assign_mining_address_lookup(&mut self, mining_addr: IrysAddress, skip: Option<IrysPeerId>) {
        match self.peer_for_mining_address(mining_addr, skip) {
            Some(peer_id) => {
                self.miner_addr_to_peer_id_map.insert(mining_addr, peer_id);
            }
            None => {
                self.miner_addr_to_peer_id_map.remove(&mining_addr);
            }
        }
    }

    /// Active, then most recently seen, then peer id. The id makes the order total.
    fn peer_for_mining_address(
        &self,
        mining_addr: IrysAddress,
        skip: Option<IrysPeerId>,
    ) -> Option<IrysPeerId> {
        self.persistent_peers_cache
            .iter()
            .chain(self.unstaked_peer_purgatory.iter())
            .filter(|(id, peer)| skip != Some(**id) && peer.mining_address == mining_addr)
            .max_by_key(|(id, peer)| (peer.is_active(), peer.last_seen, *id))
            .map(|(id, _)| *id)
    }

    fn unlink_peer_lookups(&mut self, peer_id: IrysPeerId, peer: &PeerListItem) {
        if self
            .gossip_addr_to_peer_id_map
            .get(&peer.address.gossip.ip())
            == Some(&peer_id)
        {
            self.gossip_addr_to_peer_id_map
                .remove(&peer.address.gossip.ip());
        }
        if self.api_addr_to_peer_id_map.get(&peer.address.api) == Some(&peer_id) {
            self.api_addr_to_peer_id_map.remove(&peer.address.api);
            self.pending_handshake.pop(&peer.address.api);
        }
        self.release_mining_address_lookup(peer_id, peer.mining_address);
        self.peer_id_to_miner_addr_map.remove(&peer_id);
        self.not_gossiping.remove(&peer_id);
        self.demoted_until_stake.remove(&peer_id);
    }

    fn find_peer_id_sharing_gossip(
        &self,
        gossip: SocketAddr,
        except: IrysPeerId,
    ) -> Option<IrysPeerId> {
        for (id, peer) in &self.persistent_peers_cache {
            if *id != except && peer.address.gossip == gossip {
                return Some(*id);
            }
        }
        for (id, peer) in self.unstaked_peer_purgatory.iter() {
            if *id != except && peer.address.gossip == gossip {
                return Some(*id);
            }
        }
        None
    }

    /// Drop extra cache entries that share this process's gossip socket.
    /// Does not emit `PeerRemoved`: the peer is still present under `keep`.
    fn evict_duplicate_identities(&mut self, gossip: SocketAddr, keep: IrysPeerId) {
        let mut extras = Vec::new();
        for (id, peer) in &self.persistent_peers_cache {
            if peer.address.gossip == gossip && *id != keep {
                extras.push(*id);
            }
        }
        for (id, peer) in self.unstaked_peer_purgatory.iter() {
            if peer.address.gossip == gossip && *id != keep {
                extras.push(*id);
            }
        }

        for extra_id in extras {
            let extra = self
                .persistent_peers_cache
                .remove(&extra_id)
                .or_else(|| self.unstaked_peer_purgatory.pop(&extra_id));
            if let Some(extra) = extra {
                debug!(
                    gossip_addr = %gossip,
                    dropped_peer_id = ?extra_id,
                    kept_peer_id = ?keep,
                    "Dropping duplicate peer identity for the same gossip socket"
                );
                self.unlink_peer_lookups(extra_id, &extra);
                self.pending_db_removals.insert(extra_id);
            }
        }
    }

    /// Add or update a peer in the appropriate cache based on staking status and current location.
    /// Returns true if the peer was added or needs re-handshaking, false if no update needed.
    fn add_or_update_peer_internal(&mut self, peer: PeerListItem, is_staked: bool) -> bool {
        let gossip_addr = peer.address.gossip;
        let peer_address = peer.address;

        // Identity is `peer_id` (generated at first start). Mining address is
        // the chain key and is not unique: observers never stake, and two
        // processes can copy the same mining key. Same gossip listen socket
        // means the same process (V1 leftover or a regenerated `peer_key.bin`).
        let peer_id = peer.peer_id;
        let mining_addr = peer.mining_address;

        // Migrate only when `peer_id` has no row: a move onto an existing row
        // leaves its lookups stale, or puts the id in both caches. Otherwise
        // `evict_duplicate_identities` drops the other row and the update below
        // refreshes the existing one.
        if let Some(old_peer_id) = self.find_peer_id_sharing_gossip(gossip_addr, peer_id)
            && !self.persistent_peers_cache.contains_key(&peer_id)
            && !self.unstaked_peer_purgatory.contains(&peer_id)
        {
            debug!(
                "Peer {:?} changed peer_id from {:?} to {:?}, migrating entry",
                mining_addr, old_peer_id, peer_id
            );

            // Remove old entry, sync the inner peer_id field, then re-insert under
            // the new key. Without the field update, server.rs:check_peer_v2 keeps
            // reading the stale field and rejects every V2 gossip request.
            let old_mining_addr =
                if let Some(mut old_peer) = self.persistent_peers_cache.remove(&old_peer_id) {
                    let old_mining_addr = old_peer.mining_address;
                    old_peer.peer_id = peer_id;
                    self.persistent_peers_cache.insert(peer_id, old_peer);
                    Some(old_mining_addr)
                } else if let Some(mut old_peer) = self.unstaked_peer_purgatory.pop(&old_peer_id) {
                    let old_mining_addr = old_peer.mining_address;
                    old_peer.peer_id = peer_id;
                    self.unstaked_peer_purgatory.put(peer_id, old_peer);
                    Some(old_mining_addr)
                } else {
                    None
                };

            if let Some(old_mining_addr) = old_mining_addr {
                if self.miner_addr_to_peer_id_map.get(&old_mining_addr) == Some(&old_peer_id) {
                    self.miner_addr_to_peer_id_map
                        .insert(old_mining_addr, peer_id);
                }
                self.peer_id_to_miner_addr_map.remove(&old_peer_id);
                self.peer_id_to_miner_addr_map
                    .insert(peer_id, old_mining_addr);
            }
            if let Some(peer_item) = self
                .persistent_peers_cache
                .get(&peer_id)
                .or_else(|| self.unstaked_peer_purgatory.peek(&peer_id))
            {
                self.gossip_addr_to_peer_id_map
                    .insert(peer_item.address.gossip.ip(), peer_id);
                self.api_addr_to_peer_id_map
                    .insert(peer_item.address.api, peer_id);
            }
            // Flush only inserts current keys; the old row stays on disk unless
            // we stage it. A delete already staged for the destination stays
            // until the row that lands there is persistent. The cache decision
            // below cancels it then.
            self.pending_db_removals.insert(old_peer_id);
            // The demotion follows the row, not the id it left behind.
            if self.demoted_until_stake.remove(&old_peer_id) {
                self.demoted_until_stake.insert(peer_id);
            }
        }

        self.evict_duplicate_identities(gossip_addr, peer_id);

        let mut in_persistent = self.persistent_peers_cache.contains_key(&peer_id);
        let mut in_purgatory = self.unstaked_peer_purgatory.contains(&peer_id);
        let was_persistent = in_persistent;
        let mining_address_changed = self
            .persistent_peers_cache
            .get(&peer_id)
            .or_else(|| self.unstaked_peer_purgatory.peek(&peer_id))
            .is_some_and(|existing| existing.mining_address != mining_addr);

        // The handshake does not prove the peer id. An unstaked mining-key
        // change drops persistent status. A staked key stays in this cache:
        // a push through purgatory would evict another row and then pop this
        // one back. The demoted row returns only through a later stake.
        // Score promotion does not restore it. A same-key update keeps its cache.
        if mining_address_changed && was_persistent && !is_staked {
            if let Some(existing) = self.persistent_peers_cache.remove(&peer_id)
                && let Some((evicted_id, evicted)) =
                    self.unstaked_peer_purgatory.push(peer_id, existing)
                && evicted_id != peer_id
            {
                self.unlink_peer_lookups(evicted_id, &evicted);
            }
            in_persistent = false;
            in_purgatory = self.unstaked_peer_purgatory.contains(&peer_id);
        }

        if is_staked {
            self.demoted_until_stake.remove(&peer_id);
        }
        if mining_address_changed {
            if is_staked {
                // Staking the new key stores the row again. Cancel a delete
                // staged for the previous persistent row.
                self.pending_db_removals.remove(&peer_id);
            } else if was_persistent {
                self.pending_db_removals.insert(peer_id);
                self.demoted_until_stake.insert(peer_id);
            }
        } else if is_staked || was_persistent {
            // A removal staged earlier must not delete the row of a peer that is back.
            self.pending_db_removals.remove(&peer_id);
        }

        match (is_staked, in_persistent, in_purgatory) {
            // Case 1: Update peer in persistent cache (both staked and unstaked peers)
            (_, true, _) => {
                let peer_type = if is_staked { "staked" } else { "unstaked" };
                debug!(
                    "Updating {} peer {:?} ({}) in persistent cache",
                    peer_type,
                    mining_addr,
                    peer_address.gossip.ip()
                );
                self.update_peer_in_persistent_cache(mining_addr, peer_id, peer, peer_address)
            }

            // Case 2: is_staked is false and peer is in purgatory - update purgatory
            (false, false, true) => {
                debug!(
                    "Updating unstaked peer {:?} ({}) in purgatory",
                    mining_addr,
                    peer_address.gossip.ip()
                );
                self.update_peer_in_purgatory_cache(mining_addr, peer_id, peer, peer_address)
            }

            // Case 3: is_staked is true and peer is not in both caches - add to persistent cache
            (true, false, false) => {
                debug!("Adding staked peer {:?} to persistent cache", mining_addr);
                self.add_peer_to_cache(mining_addr, peer_id, peer, peer_address, gossip_addr, true);
                debug!(
                    "Peer {:?} added to the peer list with address {:?}",
                    mining_addr, peer_address
                );
                true
            }

            // Case 4: is_staked is false, and peer is not in both caches - add to purgatory
            (false, false, false) => {
                debug!("Adding unstaked peer {:?} to purgatory", mining_addr);
                self.add_peer_to_cache(
                    mining_addr,
                    peer_id,
                    peer,
                    peer_address,
                    gossip_addr,
                    false,
                );
                debug!(
                    "Unstaked peer {:?} added to purgatory with address {:?}",
                    mining_addr, peer_address
                );
                true
            }

            // Case 5: is_staked is true and peer exists in purgatory - move from purgatory to persistent cache
            (true, false, true) => {
                debug!(
                    "Moving staked peer {:?} from purgatory to persistent cache",
                    mining_addr
                );
                if let Some(purgatory_peer) = self.unstaked_peer_purgatory.pop(&peer_id) {
                    // Update the peer data with new information
                    let mut updated_peer = purgatory_peer;
                    let old_address = updated_peer.address;
                    updated_peer.last_seen = peer.last_seen;
                    updated_peer.reputation_score = peer.reputation_score;
                    updated_peer.protocol_version = peer.protocol_version;
                    updated_peer.merge_handshake_meta(&peer);

                    let old_mining_addr = updated_peer.mining_address;
                    let mining_address_changed = old_mining_addr != mining_addr;
                    if mining_address_changed {
                        updated_peer.mining_address = mining_addr;
                    }

                    let address_changed = old_address != peer_address;
                    if address_changed {
                        updated_peer.address = peer_address;
                    }

                    // The destination lookup reads this cache. Insert first.
                    self.persistent_peers_cache.insert(peer_id, updated_peer);
                    if mining_address_changed {
                        self.update_mining_address_mappings(peer_id, old_mining_addr, mining_addr);
                    }
                    if address_changed {
                        self.update_address_mappings(
                            mining_addr,
                            peer_id,
                            old_address,
                            peer_address,
                        );
                    }
                    debug!(
                        "Peer {:?} ({}) moved from purgatory to persistent cache",
                        mining_addr,
                        peer_address.gossip.ip()
                    );
                    true
                } else {
                    warn!(
                        "Peer {:?} ({}) is not found in purgatory cache, which shouldn't happen",
                        mining_addr,
                        peer_address.gossip.ip()
                    );
                    false
                }
            }
        }
    }

    fn update_peer_address_purgatory(
        &mut self,
        mining_addr: IrysAddress,
        peer_id: IrysPeerId,
        new_address: PeerAddress,
        new_protocol_version: ProtocolVersion,
    ) {
        if let Some(peer) = self.unstaked_peer_purgatory.get_mut(&peer_id) {
            let old_address = peer.address;
            peer.address = new_address;
            peer.protocol_version = new_protocol_version;
            self.update_address_mappings(mining_addr, peer_id, old_address, new_address);
        }
    }

    fn update_peer_address(
        &mut self,
        mining_addr: IrysAddress,
        peer_id: IrysPeerId,
        new_address: PeerAddress,
        new_protocol_version: ProtocolVersion,
    ) {
        if let Some(peer) = self.persistent_peers_cache.get_mut(&peer_id) {
            let old_address = peer.address;
            peer.address = new_address;
            peer.protocol_version = new_protocol_version;
            self.update_address_mappings(mining_addr, peer_id, old_address, new_address);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::{
        H256, NodeConfig, PeerAddress, PeerListItem, PeerScore, ProtocolVersion, RethPeerInfo,
    };
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::sync::mpsc;

    /// Creates a test peer with separate mining_addr and peer_id.
    /// Returns (mining_addr, peer_id, peer) tuple.
    fn create_test_peer(id: u8) -> (IrysAddress, IrysPeerId, PeerListItem) {
        let mining_addr = IrysAddress::from([id; 20]);
        // Generate a different peer_id to ensure we don't rely on peer_id == mining_addr
        let peer_id = IrysPeerId::from([id.wrapping_add(100); 20]);
        let peer_address = PeerAddress {
            gossip: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, id)), 8000 + id as u16),
            api: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, id)), 9000 + id as u16),
            execution: RethPeerInfo::default(),
        };
        let peer = PeerListItem {
            peer_id,
            mining_address: mining_addr,
            address: peer_address,
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            response_time: 100,
            is_online: true,
            last_seen: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_secs(),
            protocol_version: irys_types::ProtocolVersion::default(),
            ..Default::default()
        };
        (mining_addr, peer_id, peer)
    }

    fn create_mock_sender() -> PeerNetworkSender {
        let (tx, _rx) = mpsc::unbounded_channel();
        PeerNetworkSender::new(tx)
    }

    fn create_test_peer_list(config: Config) -> PeerList {
        let (peer_events, _rx) = broadcast::channel(100);
        let peer_list_data = PeerListDataInner {
            persistent_peers_cache: HashMap::new(),
            unstaked_peer_purgatory: LruCache::new(
                std::num::NonZeroUsize::new(UNSTAKED_PEER_PURGATORY_CAPACITY).unwrap(),
            ),
            pending_db_removals: HashSet::new(),
            demoted_until_stake: HashSet::new(),
            not_gossiping: HashSet::new(),
            pending_handshake: LruCache::new(
                std::num::NonZeroUsize::new(PENDING_HANDSHAKE_CAPACITY)
                    .expect("PENDING_HANDSHAKE_CAPACITY > 0"),
            ),
            gossip_addr_to_peer_id_map: HashMap::new(),
            api_addr_to_peer_id_map: HashMap::new(),
            miner_addr_to_peer_id_map: HashMap::new(),
            peer_id_to_miner_addr_map: HashMap::new(),
            trusted_peers_api_to_gossip_addresses: HashMap::new(),
            peer_whitelist: HashSet::new(),
            peer_network_service_sender: create_mock_sender(),
            peer_events,
            config,
            #[cfg(feature = "test-utils")]
            between_snapshot_reads: BetweenSnapshotReads::default(),
        };
        PeerList(Arc::new(RwLock::new(peer_list_data)))
    }

    /// The row copy and the delete take share one write lock. `try_write`
    /// between them is `WouldBlock`. A free lock lets promotion cancel the
    /// delete, so splitting the two reads fails this test.
    #[test]
    fn snapshot_holds_the_write_lock_between_the_row_copy_and_the_delete_take() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (_mining, peer_id, peer) = create_test_peer(7);
        peer_list.add_or_update_peer(peer, false);
        assert!(peer_list.temporary_peers().contains(&peer_id));
        assert!(!peer_list.persistable_peers().contains_key(&peer_id));
        peer_list
            .0
            .write()
            .expect("peer list lock")
            .pending_db_removals
            .insert(peer_id);

        let saw_block = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = std::sync::Arc::clone(&saw_block);
        let list = peer_list.clone();
        peer_list.test_set_between_snapshot_reads(move || match list.0.try_write() {
            Err(std::sync::TryLockError::WouldBlock) => {
                flag.store(true, std::sync::atomic::Ordering::SeqCst);
            }
            Err(std::sync::TryLockError::Poisoned(_)) => panic!("peer list lock poisoned"),
            Ok(mut inner) => {
                for _ in 0..40 {
                    if inner.persistent_peers_cache.contains_key(&peer_id) {
                        break;
                    }
                    inner.increase_score(&peer_id, ScoreIncreaseReason::Online);
                }
            }
        });

        let (peers, removals) = peer_list.snapshot_persistable_and_take_removals();
        assert!(
            saw_block.load(std::sync::atomic::Ordering::SeqCst),
            "try_write between the row copy and the delete take must return WouldBlock"
        );
        assert!(
            removals.contains(&peer_id),
            "a free lock lets promotion cancel the delete: {removals:?}"
        );
        assert!(
            peers.iter().all(|(id, _)| *id != peer_id),
            "the copied rows must not include the purgatory peer"
        );
        assert!(peer_list.temporary_peers().contains(&peer_id));
        assert!(!peer_list.persistable_peers().contains_key(&peer_id));
    }

    /// A row that does not decode is a corrupted cache entry, not a startup
    /// blocker: the peer is rediscovered from the network.
    #[test]
    fn new_skips_a_peer_row_that_does_not_decode() {
        use irys_database::{DatabaseProviderTestExt as _, insert_peer_list_item};
        use irys_testing_utils::utils::TempDirBuilder;
        use reth_db::table::Table;
        use reth_db::transaction::DbTxMut as _;

        /// Same table as `PeerListItems`, but with a raw `Vec<u8>` value so a
        /// malformed row can be written directly.
        #[derive(Debug)]
        struct RawPeerRow {
            _private: std::marker::PhantomData<()>,
        }

        impl Table for RawPeerRow {
            const NAME: &'static str = "PeerListItems";
            const DUPSORT: bool = false;
            type Key = IrysPeerId;
            type Value = Vec<u8>;
        }

        let tmp_dir = TempDirBuilder::new()
            .prefix("peer_list_malformed_row")
            .build();
        let db = DatabaseProvider::for_testing(
            &tmp_dir.path().join("db"),
            &tmp_dir.path().join("cache"),
        )
        .unwrap();

        let (_, peer_id, peer) = create_test_peer(1);
        // The malformed key sorts before the valid one, so the walk must continue
        // past the decode error to find the valid peer.
        let bad_peer_id = IrysPeerId::from([0x00; 20]);
        assert!(bad_peer_id < peer_id);

        let write_tx = db.tx_mut().unwrap();
        insert_peer_list_item(&write_tx, &peer_id, &peer).unwrap();
        write_tx
            .put::<RawPeerRow>(bad_peer_id, vec![0_u8, 1_u8])
            .unwrap();
        write_tx.commit().unwrap();

        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let peer_events = broadcast::channel::<PeerEvent>(100).0;
        let peer_list = PeerList::new(&config, &db, create_mock_sender(), peer_events)
            .expect("startup must not fail on a malformed peer row");

        assert_eq!(peer_list.peer_count(), 1);
        assert!(peer_list.get_peer(&peer_id).is_some());
        assert!(peer_list.get_peer(&bad_peer_id).is_none());
    }

    /// Reputation alone stranded this peer: excluded from selection for being
    /// offline, and invisible to the check that would find it again.
    #[test]
    fn inactive_peers_includes_a_reputable_peer_that_is_offline() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));

        let (_, offline_peer_id, mut offline_peer) = create_test_peer(1);
        offline_peer.reputation_score = PeerScore::new(PeerScore::MAX);
        offline_peer.is_online = false;
        peer_list.add_or_update_peer(offline_peer, true);

        // The control: reputable *and* reachable, so it is in use and must not
        // be handed to the health check.
        let (_, healthy_peer_id, healthy_peer) = create_test_peer(2);
        peer_list.add_or_update_peer(healthy_peer, true);

        let inactive: Vec<_> = peer_list
            .inactive_peers()
            .into_iter()
            .map(|(peer_id, _)| peer_id)
            .collect();

        assert!(
            inactive.contains(&offline_peer_id),
            "a reputable but unreachable peer must still be probed"
        );
        assert!(
            !inactive.contains(&healthy_peer_id),
            "a usable peer must not be handed to the health check"
        );
    }

    /// Scoring disabled pins every score to MAX, which retires a
    /// reputation-only health check entirely.
    #[test]
    fn inactive_peers_still_finds_offline_peers_when_scoring_is_disabled() {
        let mut node_config = NodeConfig::testing();
        node_config.p2p_gossip.enable_scoring = false;
        let peer_list = create_test_peer_list(Config::new_with_random_peer_id(node_config));

        let (_, offline_peer_id, mut offline_peer) = create_test_peer(1);
        offline_peer.is_online = false;
        peer_list.add_or_update_peer(offline_peer, true);

        let inactive: Vec<_> = peer_list
            .inactive_peers()
            .into_iter()
            .map(|(peer_id, _)| peer_id)
            .collect();

        assert_eq!(
            inactive,
            vec![offline_peer_id],
            "an offline peer must be probeable with scoring disabled"
        );
    }

    /// Evicting a staked peer by its API address must clear it from every
    /// lookup path so the gossip data plane (`check_peer_v*`) stops trusting it.
    #[test]
    fn remove_peer_by_api_address_clears_all_lookups() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_addr, peer_id, peer) = create_test_peer(1);
        let api = peer.address.api;
        peer_list.add_or_update_peer(peer.clone(), true);
        // Subscribe after the add so the only event we observe is the removal.
        let mut events = peer_list.subscribe_to_peer_events();

        // Sanity: present via every lookup before eviction.
        assert!(peer_list.peer_by_api_address(api).is_some());
        assert!(
            peer_list
                .peer_by_gossip_address(peer.address.gossip)
                .is_some()
        );
        assert!(peer_list.get_peer(&peer_id).is_some());
        assert!(peer_list.peer_by_mining_address(&mining_addr).is_some());
        assert_eq!(peer_list.peer_count(), 1);

        let removed = peer_list.remove_peer_by_api_address(&api);

        assert_eq!(
            removed.map(|p| p.peer_id),
            Some(peer_id),
            "eviction should return the removed peer"
        );
        assert!(
            peer_list.peer_by_api_address(api).is_none(),
            "peer must be gone from the api-address index"
        );
        assert!(
            peer_list.get_peer(&peer_id).is_none(),
            "peer must be gone from the persistent cache"
        );
        assert!(
            peer_list.peer_by_mining_address(&mining_addr).is_none(),
            "peer must be gone from the mining-address index"
        );
        assert!(
            !peer_list.all_known_peers().contains(&peer.address),
            "peer must be gone from the known-peers cache"
        );
        assert!(
            peer_list
                .peer_by_gossip_address(peer.address.gossip)
                .is_none(),
            "peer must be gone from the gossip-address index"
        );
        assert_eq!(peer_list.peer_count(), 0);

        match events.try_recv() {
            Ok(PeerEvent::PeerRemoved {
                peer: removed_peer, ..
            }) => assert_eq!(
                removed_peer.peer_id, peer_id,
                "PeerRemoved must carry the evicted peer"
            ),
            other => panic!("expected a PeerRemoved event, got {other:?}"),
        }
    }

    mod peer_list_scoring_tests {
        use super::*;
        use irys_types::NodeConfig;
        use rstest::rstest;

        #[rstest]
        #[case(ScoreDecreaseReason::BogusData(String::from("test")), 45)]
        #[case(ScoreDecreaseReason::Offline(String::from("test")), 47)]
        #[case(ScoreDecreaseReason::SlowResponse, 49)]
        // NetworkError is -1 (distinct from Offline -3) because a network
        // timeout against an overloaded-but-honest peer is not the same
        // signal as a peer being deliberately unreachable.
        #[case(ScoreDecreaseReason::NetworkError(String::from("test")), 49)]
        fn test_decrease_peer_score_persistent_cache(
            #[case] reason: ScoreDecreaseReason,
            #[case] expected_score: u16,
        ) {
            let peer_list =
                create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
            let (_mining_addr, peer_id, peer) = create_test_peer(1);

            peer_list.add_or_update_peer(peer, true);

            peer_list.decrease_peer_score_by_peer_id(&peer_id, reason);
            let updated_peer = peer_list.get_peer(&peer_id).unwrap();
            assert_eq!(updated_peer.reputation_score.get(), expected_score);
        }

        #[test]
        fn test_multiple_decreases_cumulative() {
            let peer_list =
                create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
            let (_mining_addr, peer_id, peer) = create_test_peer(1);

            peer_list.add_or_update_peer(peer, true);

            peer_list.decrease_peer_score_by_peer_id(
                &peer_id,
                ScoreDecreaseReason::BogusData("bogus_data".into()),
            );
            assert_eq!(
                peer_list.get_peer(&peer_id).unwrap().reputation_score.get(),
                45
            );

            peer_list.decrease_peer_score_by_peer_id(
                &peer_id,
                ScoreDecreaseReason::Offline("offline".into()),
            );
            assert_eq!(
                peer_list.get_peer(&peer_id).unwrap().reputation_score.get(),
                42
            );

            peer_list.decrease_peer_score_by_peer_id(&peer_id, ScoreDecreaseReason::SlowResponse);
            assert_eq!(
                peer_list.get_peer(&peer_id).unwrap().reputation_score.get(),
                41
            );

            peer_list.decrease_peer_score_by_peer_id(
                &peer_id,
                ScoreDecreaseReason::NetworkError("network_error".into()),
            );
            // 41 - 1 = 40 (NetworkError penalty is -1, not -3)
            assert_eq!(
                peer_list.get_peer(&peer_id).unwrap().reputation_score.get(),
                40
            );
        }

        #[test]
        fn test_decrease_score_removes_inactive_from_known_peers() {
            let peer_list =
                create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
            let (_mining_addr, peer_id, mut peer) = create_test_peer(1);
            // BogusData penalty is 5, ACTIVE_THRESHOLD is 10: 14 - 5 = 9 < 10 (inactive)
            peer.reputation_score = PeerScore::new(14);

            peer_list.add_or_update_peer(peer.clone(), true);
            assert!(peer_list.all_known_peers().contains(&peer.address));

            peer_list.decrease_peer_score_by_peer_id(
                &peer_id,
                ScoreDecreaseReason::BogusData("bogus".into()),
            );
            let updated_peer = peer_list.get_peer(&peer_id);

            if let Some(p) = updated_peer
                && !p.reputation_score.is_reputable()
            {
                assert!(!peer_list.all_known_peers().contains(&peer.address));
            }
        }

        #[test]
        fn test_decrease_score_unstaked_peer_removal() {
            let peer_list =
                create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
            let (_mining_addr, peer_id, peer) = create_test_peer(1);

            peer_list.add_or_update_peer(peer.clone(), false);
            assert!(peer_list.get_peer(&peer_id).is_some());

            // Unstaked peers are evicted from purgatory only after the
            // reputation score crosses the active threshold so honest
            // overload doesn't churn unstaked peers. Offline decrements by 3;
            // INITIAL is 50; ACTIVE_THRESHOLD is 10; so (50 − 10) ÷ 3 = 14
            // decrements take the score to 8 (< 10).
            for _ in 0..14 {
                peer_list.decrease_peer_score_by_peer_id(
                    &peer_id,
                    ScoreDecreaseReason::Offline("offline".into()),
                );
            }
            assert!(peer_list.get_peer(&peer_id).is_none());
            assert!(!peer_list.all_known_peers().contains(&peer.address));
        }

        #[rstest]
        #[case(ScoreIncreaseReason::Online, 51)]
        #[case(ScoreIncreaseReason::DataRequest, 51)]
        #[case(ScoreIncreaseReason::TimelyResponse, 51)]
        fn test_increase_peer_score(
            #[case] reason: ScoreIncreaseReason,
            #[case] expected_score: u16,
        ) {
            let peer_list =
                create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
            let (_mining_addr, peer_id, peer) = create_test_peer(1);

            peer_list.add_or_update_peer(peer, true);

            peer_list.increase_peer_score_by_peer_id(&peer_id, reason);
            let updated_peer = peer_list.get_peer(&peer_id).unwrap();
            assert_eq!(updated_peer.reputation_score.get(), expected_score);
        }

        #[test]
        fn test_score_transitions_across_thresholds() {
            let peer_list =
                create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
            let (_mining_addr, peer_id, mut peer) = create_test_peer(1);

            // Start just above the threshold so Offline (-3) pushes below,
            // and Online (+1) pulls back to exactly the threshold.
            peer.reputation_score = PeerScore::new(PeerScore::ACTIVE_THRESHOLD + 2);
            peer_list.add_or_update_peer(peer, true);

            peer_list.decrease_peer_score_by_peer_id(
                &peer_id,
                ScoreDecreaseReason::Offline("offline".into()),
            );
            let updated_peer = peer_list.get_peer(&peer_id).unwrap();

            assert_eq!(
                updated_peer.reputation_score.get(),
                PeerScore::ACTIVE_THRESHOLD - 1
            );
            assert!(!updated_peer.reputation_score.is_reputable());

            peer_list.increase_peer_score_by_peer_id(&peer_id, ScoreIncreaseReason::Online);
            let final_peer = peer_list.get_peer(&peer_id).unwrap();
            assert_eq!(
                final_peer.reputation_score.get(),
                PeerScore::ACTIVE_THRESHOLD
            );
            assert!(final_peer.reputation_score.is_reputable());
        }

        #[test]
        fn test_unstaked_peer_operations() {
            let peer_list =
                create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
            let (_mining_addr, peer_id, mut peer) = create_test_peer(1);

            peer.reputation_score = PeerScore::new(50);
            peer_list.add_or_update_peer(peer, false);

            let initial_score = peer_list.get_peer(&peer_id).unwrap().reputation_score.get();
            assert_eq!(initial_score, 50);

            // BogusData decrements by 5; ACTIVE_THRESHOLD is 10. After 8
            // decrements the score is 50 − 40 = 10 (still active); 9
            // decrements take it to 5 (< 10), which trips the eviction gate.
            for _ in 0..9 {
                peer_list.decrease_peer_score_by_peer_id(
                    &peer_id,
                    ScoreDecreaseReason::BogusData("bogus".into()),
                );
            }

            let final_peer = peer_list.get_peer(&peer_id);
            assert!(
                final_peer.is_none(),
                "Unstaked peer should be removed once the reputation score \
                 crosses ACTIVE_THRESHOLD"
            );
        }

        /// Honest-overload regression: a transient network error against an
        /// unstaked purgatory peer must not drive eviction. Even a flood of
        /// `NetworkError` signals (the kind the divergence cascade produced)
        /// should leave the peer's score and presence intact.
        #[test]
        fn network_error_on_unstaked_purgatory_peer_does_not_decrement_or_evict() {
            let peer_list =
                create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
            let (_mining_addr, peer_id, mut peer) = create_test_peer(1);
            peer.reputation_score = PeerScore::new(50);
            peer_list.add_or_update_peer(peer, false);

            for _ in 0..1_000 {
                peer_list.decrease_peer_score_by_peer_id(
                    &peer_id,
                    ScoreDecreaseReason::NetworkError("transient".into()),
                );
            }

            let final_peer = peer_list
                .get_peer(&peer_id)
                .expect("purgatory peer must survive network errors");
            assert_eq!(
                final_peer.reputation_score.get(),
                50,
                "NetworkError must not decrement an unstaked purgatory peer's reputation"
            );
        }
    }

    #[tokio::test]
    async fn test_all_methods_treat_staked_unstaked_peers_equally_except_persistable() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));

        // Create test peers
        let (staked_mining_addr, staked_peer_id, staked_peer) = create_test_peer(1);
        let (unstaked_mining_addr, unstaked_peer_id, unstaked_peer) = create_test_peer(2);

        // Add peers with different staking status
        peer_list.add_or_update_peer(staked_peer.clone(), true);
        peer_list.add_or_update_peer(unstaked_peer.clone(), false);

        // Test 1: persistable_peers should only return staked peers
        let persistable = peer_list.persistable_peers();
        assert!(
            persistable.contains_key(&staked_peer_id),
            "Persistable peers should contain staked peer"
        );
        assert!(
            !persistable.contains_key(&unstaked_peer_id),
            "Persistable peers should NOT contain unstaked peer"
        );

        // Test 2: all_peers_for_gossip should return both staked and unstaked peers
        let gossip_peers_vec: Vec<_> = peer_list
            .all_peers()
            .iter()
            .map(|(a, p)| (*a, p.clone()))
            .collect();
        assert!(
            gossip_peers_vec
                .iter()
                .any(|(peer_id, _)| peer_id == &staked_peer_id),
            "Gossip peers should contain staked peer"
        );
        assert!(
            gossip_peers_vec
                .iter()
                .any(|(peer_id, _)| peer_id == &unstaked_peer_id),
            "Gossip peers should contain unstaked peer"
        );

        // Test 3: get_peer should return both staked and unstaked peers
        let staked_result = peer_list.get_peer(&staked_peer_id);
        let unstaked_result = peer_list.get_peer(&unstaked_peer_id);
        assert!(staked_result.is_some(), "get_peer should find staked peer");
        assert!(
            unstaked_result.is_some(),
            "get_peer should find an unstaked peer"
        );

        // Test 4: contains_api_address should work for both staked and unstaked peers
        let staked_api_found = peer_list.contains_api_address(&staked_peer.address.api);
        let unstaked_api_found = peer_list.contains_api_address(&unstaked_peer.address.api);
        assert!(
            staked_api_found,
            "contains_api_address should find staked peer API address"
        );
        assert!(
            unstaked_api_found,
            "contains_api_address should find unstaked peer API address"
        );

        // Test 5: peer_by_gossip_address should work for both staked and unstaked peers
        let staked_gossip_result = peer_list.peer_by_gossip_address(staked_peer.address.gossip);
        let unstaked_gossip_result = peer_list.peer_by_gossip_address(unstaked_peer.address.gossip);
        assert!(
            staked_gossip_result.is_some(),
            "peer_by_gossip_address should find staked peer"
        );
        assert!(
            unstaked_gossip_result.is_some(),
            "peer_by_gossip_address should find unstaked peer"
        );

        // Test 6: peer_by_mining_address should work for both staked and unstaked peers
        let staked_mining_result = peer_list.peer_by_mining_address(&staked_mining_addr);
        let unstaked_mining_result = peer_list.peer_by_mining_address(&unstaked_mining_addr);
        assert!(
            staked_mining_result.is_some(),
            "peer_by_mining_address should find staked peer"
        );
        assert!(
            unstaked_mining_result.is_some(),
            "peer_by_mining_address should find unstaked peer"
        );

        // Test 7: peer_count should include both staked and unstaked peers
        let total_count = peer_list.peer_count();
        assert_eq!(
            total_count, 2,
            "peer_count should include both staked and unstaked peers"
        );

        // Test 8: top_active_peers should include both staked and unstaked peers if they're active
        let top_peers = peer_list.top_active_peers(None, None);
        assert_eq!(
            top_peers.len(),
            2,
            "top_active_peers should include both staked and unstaked peers if they're active"
        );
        let contains_staked = top_peers
            .iter()
            .any(|(peer_id, _)| peer_id == &staked_peer_id);
        let contains_unstaked = top_peers
            .iter()
            .any(|(peer_id, _)| peer_id == &unstaked_peer_id);
        assert!(
            contains_staked,
            "top_active_peers should include staked peer if it's active"
        );
        assert!(
            contains_unstaked,
            "top_active_peers should include unstaked peer if it's active"
        );

        // Test 9: trusted_peers should return both staked and unstaked peers if they're in trusted list
        // First, we need to add the peers to the trusted list
        {
            let mut inner = peer_list.0.write().unwrap();
            inner
                .trusted_peers_api_to_gossip_addresses
                .insert(staked_peer.address.api, staked_peer.address.gossip);
            inner
                .trusted_peers_api_to_gossip_addresses
                .insert(unstaked_peer.address.api, unstaked_peer.address.gossip);
        }
        let trusted_peers = peer_list.all_trusted_peers();
        let trusted_contains_staked = trusted_peers
            .iter()
            .any(|(peer_id, _)| peer_id == &staked_peer_id);
        let trusted_contains_unstaked = trusted_peers
            .iter()
            .any(|(peer_id, _)| peer_id == &unstaked_peer_id);
        assert!(
            trusted_contains_staked,
            "trusted_peers should include a staked peer if it's in the trusted list"
        );
        assert!(
            trusted_contains_unstaked,
            "trusted_peers should include an unstaked peer if it's the trusted list"
        );

        // Test 10: trusted_peer_addresses should return both staked and unstaked peer addresses
        let trusted_addresses = peer_list.trusted_peer_api_to_gossip_addresses();
        assert!(
            trusted_addresses.contains_key(&staked_peer.address.api),
            "trusted_peer_addresses should contain staked peer API address"
        );
        assert!(
            trusted_addresses.contains_key(&unstaked_peer.address.api),
            "trusted_peer_addresses should contain unstaked peer API address"
        );

        // Test 11: inactive_peers should include both staked and unstaked peers if they're inactive
        // Create inactive peers
        let (_inactive_staked_mining_addr, inactive_staked_peer_id, mut inactive_staked_peer) =
            create_test_peer(3);
        let (_inactive_unstaked_mining_addr, inactive_unstaked_peer_id, mut inactive_unstaked_peer) =
            create_test_peer(4);
        inactive_staked_peer.reputation_score = PeerScore::new(PeerScore::ACTIVE_THRESHOLD - 1); // Below active threshold
        inactive_unstaked_peer.reputation_score = PeerScore::new(PeerScore::ACTIVE_THRESHOLD - 1); // Below active threshold
        peer_list.add_or_update_peer(inactive_staked_peer, true);
        peer_list.add_or_update_peer(inactive_unstaked_peer, false);

        let inactive_peers = peer_list.inactive_peers();
        let inactive_contains_staked = inactive_peers
            .iter()
            .any(|(peer_id, _)| peer_id == &inactive_staked_peer_id);
        let inactive_contains_unstaked = inactive_peers
            .iter()
            .any(|(peer_id, _)| peer_id == &inactive_unstaked_peer_id);
        assert!(
            inactive_contains_staked,
            "inactive_peers should include staked peer if it's inactive"
        );
        assert!(
            inactive_contains_unstaked,
            "inactive_peers should include unstaked peer if it's inactive"
        );

        // Test 12: is_a_trusted_peer should work for both staked and unstaked peers
        let staked_is_trusted =
            peer_list.is_a_trusted_peer(staked_mining_addr, staked_peer.address.gossip.ip());
        let unstaked_is_trusted =
            peer_list.is_a_trusted_peer(unstaked_mining_addr, unstaked_peer.address.gossip.ip());
        assert!(
            staked_is_trusted,
            "is_a_trusted_peer should return true for staked peer in trusted list"
        );
        assert!(
            unstaked_is_trusted,
            "is_a_trusted_peer should return true for unstaked peer in trusted list"
        );

        // Test 13: all_known_peers should include both staked and unstaked peers
        let known_peers = peer_list.all_known_peers();
        let known_contains_staked = known_peers.iter().any(|addr| addr == &staked_peer.address);
        let known_contains_unstaked = known_peers
            .iter()
            .any(|addr| addr == &unstaked_peer.address);
        assert!(
            known_contains_staked,
            "all_known_peers should include staked peer address"
        );
        assert!(
            known_contains_unstaked,
            "all_known_peers should include unstaked peer address (after fix)"
        );

        // // Test 14: request_block_from_the_network should work (async method)
        // let block_hash = BlockHash::default();
        // let block_request_result = peer_list
        //     .request_block_from_the_network(block_hash, false)
        //     .await;
        // // This will likely fail due to mock sender, but the method should handle both peer types equally
        // assert!(
        //     block_request_result.is_err(),
        //     "request_block_from_the_network should work with mock sender (expected to fail)"
        // );
        //
        // // Test 15: request_payload_from_the_network should work (async method)
        // let payload_hash = B256::default();
        // let payload_request_result = peer_list
        //     .request_payload_from_the_network(payload_hash, false)
        //     .await;
        // // This will likely fail due to mock sender, but the method should handle both peer types equally
        // assert!(
        //     payload_request_result.is_err(),
        //     "request_payload_from_the_network should work with mock sender (expected to fail)"
        // );
    }

    #[test]
    fn test_protocol_version_propagation() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));

        // Create a peer with protocol version V1
        let (mining_addr, peer_id, mut peer) = create_test_peer(1);
        peer.protocol_version = ProtocolVersion::V1;
        assert_eq!(peer.protocol_version, ProtocolVersion::V1);

        // Add peer to persistent cache (staked)
        peer_list.add_or_update_peer(peer.clone(), true);

        // Verify initial protocol version
        let retrieved = peer_list.peer_by_mining_address(&mining_addr).unwrap();
        assert_eq!(retrieved.protocol_version, ProtocolVersion::V1);

        // Update peer with new protocol version (V2)
        peer.protocol_version = ProtocolVersion::V2;
        peer.last_seen += HANDSHAKE_COOLDOWN + 1; // Ensure cooldown expired
        peer_list.add_or_update_peer(peer.clone(), true);

        // Verify protocol_version is updated via peer_by_mining_address
        let updated = peer_list.peer_by_mining_address(&mining_addr).unwrap();
        assert_eq!(
            updated.protocol_version,
            ProtocolVersion::V2,
            "protocol_version should be updated in persistent cache"
        );

        // Verify protocol_version is visible via peer_by_gossip_address
        let by_gossip = peer_list
            .peer_by_gossip_address(peer.address.gossip)
            .unwrap();
        assert_eq!(
            by_gossip.protocol_version,
            ProtocolVersion::V2,
            "protocol_version should be visible via peer_by_gossip_address"
        );

        // Verify protocol_version is visible via peer_by_api_address
        let by_api = peer_list.peer_by_api_address(peer.address.api).unwrap();
        assert_eq!(
            by_api.protocol_version,
            ProtocolVersion::V2,
            "protocol_version should be visible via peer_by_api_address"
        );

        // Verify protocol_version is visible in all_peers_sorted_by_score
        let all_peers = peer_list.all_peers_sorted_by_score();
        let found_peer = all_peers.iter().find(|(pid, _)| pid == &peer_id).unwrap();
        assert_eq!(
            found_peer.1.protocol_version,
            ProtocolVersion::V2,
            "protocol_version should be visible in all_peers_sorted_by_score"
        );

        // Test protocol_version propagation in purgatory (unstaked)
        let (unstaked_mining_addr, _unstaked_peer_id, mut unstaked_peer) = create_test_peer(2);
        unstaked_peer.protocol_version = ProtocolVersion::V1;
        assert_eq!(unstaked_peer.protocol_version, ProtocolVersion::V1);

        // Add to purgatory
        peer_list.add_or_update_peer(unstaked_peer.clone(), false);

        // Update protocol version for unstaked peer to V2
        unstaked_peer.protocol_version = ProtocolVersion::V2;
        unstaked_peer.last_seen += HANDSHAKE_COOLDOWN + 1;
        peer_list.add_or_update_peer(unstaked_peer, false);

        // Verify protocol_version updated in purgatory
        let unstaked_updated = peer_list
            .peer_by_mining_address(&unstaked_mining_addr)
            .unwrap();
        assert_eq!(
            unstaked_updated.protocol_version,
            ProtocolVersion::V2,
            "protocol_version should be updated in purgatory"
        );

        // Test promotion flow: move unstaked peer to persistent cache with protocol_version preserved
        let (promo_mining_addr, promo_peer_id, mut promo_peer) = create_test_peer(3);
        promo_peer.protocol_version = ProtocolVersion::V2;

        // Add to purgatory first
        peer_list.add_or_update_peer(promo_peer.clone(), false);
        let in_purgatory = peer_list
            .peer_by_mining_address(&promo_mining_addr)
            .unwrap();
        assert_eq!(in_purgatory.protocol_version, ProtocolVersion::V2);

        // Promote to persistent (staked)
        promo_peer.last_seen += HANDSHAKE_COOLDOWN + 1;
        peer_list.add_or_update_peer(promo_peer, true);

        // Verify protocol_version preserved after promotion
        let promoted = peer_list
            .peer_by_mining_address(&promo_mining_addr)
            .unwrap();
        assert_eq!(
            promoted.protocol_version,
            ProtocolVersion::V2,
            "protocol_version should be preserved during promotion from purgatory to persistent"
        );

        // Verify promoted peer is in persistent cache, not purgatory
        let persistable = peer_list.persistable_peers();
        assert!(
            persistable.contains_key(&promo_peer_id),
            "Promoted peer should be in persistent cache"
        );
    }

    #[tokio::test]
    async fn test_wait_for_active_peers_includes_both_staked_and_unstaked() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));

        // Create test peers with active reputation scores
        let (_staked_mining_addr, _staked_peer_id, mut staked_peer) = create_test_peer(1);
        let (_unstaked_mining_addr, _unstaked_peer_id, mut unstaked_peer) = create_test_peer(2);

        // Make sure peers have active reputation scores (above ACTIVE_THRESHOLD = 10)
        // Start with INITIAL = 50, so they should already be active
        staked_peer.reputation_score = PeerScore::new(80); // Well above active threshold
        unstaked_peer.reputation_score = PeerScore::new(80); // Well above active threshold

        // Test case 1: Only unstaked peer is active
        peer_list.add_or_update_peer(unstaked_peer, false);

        // The wait_for_active_peers should find the active unstaked peer
        // We'll test this by checking if there are active peers
        let active_peers_count = {
            let bindings = peer_list.read();
            let persistent_active = bindings
                .persistent_peers_cache
                .values()
                .filter(|peer| peer.is_active())
                .count();
            let purgatory_active = bindings
                .unstaked_peer_purgatory
                .iter()
                .map(|(_, v)| v)
                .filter(|peer| peer.is_active())
                .count();
            persistent_active + purgatory_active
        };

        assert!(
            active_peers_count > 0,
            "wait_for_active_peers should consider unstaked peers"
        );

        // Test case 2: Add staked peer and verify both are counted
        peer_list.add_or_update_peer(staked_peer, true);

        let active_peers_count_both = {
            let bindings = peer_list.read();
            let persistent_active = bindings
                .persistent_peers_cache
                .values()
                .filter(|peer| peer.is_active())
                .count();
            let purgatory_active = bindings
                .unstaked_peer_purgatory
                .iter()
                .map(|(_, v)| v)
                .filter(|peer| peer.is_active())
                .count();
            persistent_active + purgatory_active
        };

        assert_eq!(
            active_peers_count_both, 2,
            "Both staked and unstaked active peers should be counted"
        );
    }

    #[tokio::test]
    async fn wait_for_n_peers_returns_immediately_when_already_satisfied() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));

        let (_addr_a, _id_a, peer_a) = create_test_peer(1);
        let (_addr_b, _id_b, peer_b) = create_test_peer(2);
        peer_list.add_or_update_peer(peer_a, true);
        peer_list.add_or_update_peer(peer_b, true);

        // Both peers start with PeerScore::INITIAL = 50 which is >= PeerScore::ACTIVE_THRESHOLD
        // and is_online = true, so both are active+online.

        let start = std::time::Instant::now();
        let count = peer_list
            .wait_for_active_peers(2, Duration::from_secs(5))
            .await;
        let elapsed = start.elapsed();

        assert!(count >= 2, "expected at least 2 active peers, got {count}");
        assert!(
            elapsed < Duration::from_millis(100),
            "fast path should return ~immediately, took {:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn wait_for_n_peers_satisfied_via_events() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let waiter = peer_list.clone();

        let handle = tokio::spawn(async move {
            waiter
                .wait_for_active_peers(2, Duration::from_secs(2))
                .await
        });

        // Give the waiter time to enter the slow path
        tokio::time::sleep(Duration::from_millis(50)).await;

        let (_addr_a, _id_a, peer_a) = create_test_peer(1);
        peer_list.add_or_update_peer(peer_a, true);

        tokio::time::sleep(Duration::from_millis(50)).await;

        let (_addr_b, _id_b, peer_b) = create_test_peer(2);
        peer_list.add_or_update_peer(peer_b, true);

        let count = handle.await.expect("waiter task");
        assert!(
            count >= 2,
            "expected at least 2 after second peer added, got {count}"
        );
    }

    #[tokio::test]
    async fn wait_for_n_peers_timeout_partial() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));

        let (_addr, _id, peer) = create_test_peer(1);
        peer_list.add_or_update_peer(peer, true);

        let start = std::time::Instant::now();
        let count = peer_list
            .wait_for_active_peers(3, Duration::from_millis(200))
            .await;
        let elapsed = start.elapsed();

        assert_eq!(count, 1, "only one peer was added");
        assert!(
            elapsed >= Duration::from_millis(190),
            "should have waited near the full timeout, elapsed={:?}",
            elapsed
        );
    }

    #[tokio::test]
    async fn wait_for_n_peers_timeout_zero_peers() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));

        let count = peer_list
            .wait_for_active_peers(1, Duration::from_millis(200))
            .await;

        assert_eq!(count, 0, "no peers were added");
    }

    #[tokio::test]
    async fn wait_for_n_peers_recounts_when_peer_goes_offline() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));

        let (addr_a, _id_a, peer_a) = create_test_peer(1);
        let (_addr_b, _id_b, peer_b) = create_test_peer(2);
        peer_list.add_or_update_peer(peer_a, true);
        peer_list.add_or_update_peer(peer_b, true);

        let waiter = peer_list.clone();
        let handle = tokio::spawn(async move {
            // N=3 with only 2 peers online; we want the slow path so the offline
            // transition is observed via PeerEvent.
            waiter
                .wait_for_active_peers(3, Duration::from_millis(300))
                .await
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        // Flip peer A offline mid-wait. This emits PeerEvent::BecameInactive.
        peer_list.set_is_online(&addr_a, false);

        let count = handle.await.expect("waiter task");
        assert_eq!(
            count, 1,
            "BecameInactive should drop A from the count without satisfying the wait"
        );
    }

    #[test]
    fn peer_id_change_with_same_address_updates_inner_peer_id_field() {
        // Regression: when a peer regenerates its libp2p key (e.g. peer_key.bin
        // wiped by reset.yml), it re-handshakes with the same mining_address and
        // gossip/api address but a fresh peer_id. The cache must re-key the entry
        // AND update the inner PeerListItem.peer_id field — server.rs:check_peer_v2
        // reads that field to authorise V2 gossip and rejects with HandshakeRequired
        // on mismatch, so a stale field traps the cluster in a handshake loop.
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_addr, peer_id_old, peer) = create_test_peer(1);
        let peer_address = peer.address;

        peer_list.add_or_update_peer(peer.clone(), true);

        let peer_id_new = IrysPeerId::from([99_u8; 20]);
        let mut updated = peer;
        updated.peer_id = peer_id_new;
        peer_list.add_or_update_peer(updated, true);

        let stored = peer_list
            .peer_by_id(&peer_id_new)
            .expect("peer reachable by new peer_id");
        assert!(
            peer_list.peer_by_id(&peer_id_old).is_none(),
            "old peer_id must be evicted",
        );
        assert_eq!(
            stored.peer_id, peer_id_new,
            "inner peer_id field must match new peer_id",
        );
        assert_eq!(stored.mining_address, mining_addr);

        let inner = peer_list.read();
        assert_eq!(
            inner.miner_addr_to_peer_id_map.get(&mining_addr).copied(),
            Some(peer_id_new),
        );
        assert!(!inner.peer_id_to_miner_addr_map.contains_key(&peer_id_old));
        assert_eq!(
            inner.peer_id_to_miner_addr_map.get(&peer_id_new).copied(),
            Some(mining_addr),
        );
        assert_eq!(
            inner
                .gossip_addr_to_peer_id_map
                .get(&peer_address.gossip.ip())
                .copied(),
            Some(peer_id_new),
        );
        assert_eq!(
            inner
                .api_addr_to_peer_id_map
                .get(&peer_address.api)
                .copied(),
            Some(peer_id_new),
        );
    }

    #[test]
    fn persistent_peer_handshake_updates_mining_address() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (old_mining_addr, peer_id, peer) = create_test_peer(1);
        peer_list.add_or_update_peer(peer.clone(), true);

        let new_mining_addr = IrysAddress::from([9_u8; 20]);
        let mut updated = peer;
        updated.mining_address = new_mining_addr;
        peer_list.add_or_update_peer(updated, true);

        assert_eq!(
            peer_list.peer_by_id(&peer_id).unwrap().mining_address,
            new_mining_addr
        );
        assert_eq!(
            peer_list
                .peer_by_mining_address(&new_mining_addr)
                .map(|peer| peer.peer_id),
            Some(peer_id)
        );
        assert!(peer_list.peer_by_mining_address(&old_mining_addr).is_none());
        assert_eq!(
            peer_list
                .persistable_peers()
                .get(&peer_id)
                .map(|peer| peer.mining_address),
            Some(new_mining_addr),
            "the next database flush must persist the new mining address"
        );
        let inner = peer_list.read();
        assert_eq!(
            inner.peer_id_to_miner_addr_map.get(&peer_id),
            Some(&new_mining_addr)
        );
    }

    /// A later handshake uses a new mining key and the same peer id. The row
    /// stays, without the persistent status of the previous key, until that
    /// new key is staked.
    #[test]
    fn mining_key_change_on_an_existing_row_drops_persistent_status() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (old_mining_addr, peer_id, peer) = create_test_peer(1);
        peer_list.add_or_update_peer(peer.clone(), true);

        let new_mining_addr = IrysAddress::from([9_u8; 20]);
        let mut updated = peer;
        updated.mining_address = new_mining_addr;
        peer_list.add_or_update_peer(updated.clone(), false);

        let stored = peer_list.peer_by_id(&peer_id).expect("the row is kept");
        assert_eq!(stored.mining_address, new_mining_addr);
        assert!(
            peer_list.temporary_peers().contains(&peer_id),
            "the row is in the unstaked purgatory"
        );
        assert!(
            !peer_list.persistable_peers().contains_key(&peer_id),
            "the previous persistent status does not carry over"
        );
        assert!(peer_list.peer_by_mining_address(&old_mining_addr).is_none());
        assert_eq!(
            peer_list
                .peer_by_mining_address(&new_mining_addr)
                .map(|peer| peer.peer_id),
            Some(peer_id)
        );
        assert!(
            peer_list.read().pending_db_removals.contains(&peer_id),
            "the old persistent row is staged for deletion"
        );

        peer_list.add_or_update_peer(updated, true);

        assert!(
            !peer_list.temporary_peers().contains(&peer_id),
            "staking the new key leaves purgatory"
        );
        assert_eq!(
            peer_list
                .persistable_peers()
                .get(&peer_id)
                .map(|peer| peer.mining_address),
            Some(new_mining_addr),
            "the new key is stored on the same path as a new staked peer"
        );
        assert_eq!(
            peer_list
                .peer_by_mining_address(&new_mining_addr)
                .map(|peer| peer.peer_id),
            Some(peer_id)
        );
        assert!(
            !peer_list.read().pending_db_removals.contains(&peer_id),
            "the stake cancels the staged delete so flush keeps the row"
        );
    }

    /// A staked mining-key change updates the persistent row in place.
    /// It must not push the row through a full purgatory and drop the
    /// least recently used peer. An unstaked key change still takes that slot.
    #[test]
    fn staked_key_change_does_not_evict_a_purgatory_peer() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let oldest = filler_unstaked_peer(0);
        let oldest_id = oldest.peer_id;
        let oldest_mining = oldest.mining_address;
        let oldest_api = oldest.address.api;
        peer_list.add_or_update_peer(oldest, false);
        for index in 1..UNSTAKED_PEER_PURGATORY_CAPACITY {
            peer_list.add_or_update_peer(filler_unstaked_peer(index as u16), false);
        }
        assert_eq!(
            peer_list
                .read()
                .unstaked_peer_purgatory
                .peek_lru()
                .map(|(id, _)| *id),
            Some(oldest_id),
            "the first filler is the least recently used purgatory row"
        );

        let (_old_mining, rotating_id, rotating) = create_test_peer(1);
        peer_list.add_or_update_peer(rotating.clone(), true);
        let new_mining = IrysAddress::from([9_u8; 20]);
        let mut staked_update = rotating;
        staked_update.mining_address = new_mining;
        peer_list.add_or_update_peer(staked_update, true);

        assert!(
            peer_list.peer_by_id(&oldest_id).is_some(),
            "a staked key change must not evict the least recently used purgatory peer"
        );
        assert_eq!(
            peer_list
                .peer_by_mining_address(&oldest_mining)
                .map(|peer| peer.peer_id),
            Some(oldest_id),
            "the evicted peer's mining lookup must stay"
        );
        assert_eq!(
            peer_list
                .peer_by_api_address(oldest_api)
                .map(|peer| peer.peer_id),
            Some(oldest_id),
            "the evicted peer's API lookup must stay"
        );
        assert!(peer_list.persistable_peers().contains_key(&rotating_id));
        assert_eq!(
            peer_list.peer_by_id(&rotating_id).unwrap().mining_address,
            new_mining
        );
        assert_eq!(
            peer_list.read().unstaked_peer_purgatory.len(),
            UNSTAKED_PEER_PURGATORY_CAPACITY
        );

        let (_old_mining, demoted_id, demoted) = create_test_peer(2);
        peer_list.add_or_update_peer(demoted.clone(), true);
        let mut unstaked_update = demoted;
        unstaked_update.mining_address = IrysAddress::from([8_u8; 20]);
        peer_list.add_or_update_peer(unstaked_update, false);

        assert!(
            peer_list.peer_by_id(&oldest_id).is_none(),
            "an unstaked key change still evicts the least recently used purgatory peer"
        );
        assert!(peer_list.temporary_peers().contains(&demoted_id));
    }

    /// An existing persistent row receives a handshake for a mining key that
    /// is not staked. The row remains, and it is not persistent.
    #[test]
    fn unstaked_mining_key_on_a_persistent_row_is_not_persistent() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (old_mining_addr, peer_id, peer) = create_test_peer(1);
        peer_list.add_or_update_peer(peer.clone(), true);

        let unstaked_key = IrysAddress::from([8_u8; 20]);
        let mut updated = peer;
        updated.mining_address = unstaked_key;
        peer_list.add_or_update_peer(updated, false);

        assert_eq!(
            peer_list
                .peer_by_id(&peer_id)
                .map(|peer| peer.mining_address),
            Some(unstaked_key)
        );
        assert!(peer_list.temporary_peers().contains(&peer_id));
        assert!(
            !peer_list.persistable_peers().contains_key(&peer_id),
            "an unstaked key has no persistent row"
        );
        assert!(
            peer_list
                .persistable_peers()
                .values()
                .all(|peer| peer.mining_address != unstaked_key)
        );
        assert!(peer_list.peer_by_mining_address(&old_mining_addr).is_none());
        assert_eq!(
            peer_list
                .peer_by_mining_address(&unstaked_key)
                .map(|peer| peer.peer_id),
            Some(peer_id)
        );
        assert!(peer_list.read().pending_db_removals.contains(&peer_id));
    }

    /// The mining key is unchanged, so a socket move keeps the persistent row.
    #[test]
    fn same_mining_key_socket_move_stays_persistent() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_addr, peer_id, peer) = create_test_peer(1);
        let old_api = peer.address.api;
        peer_list.add_or_update_peer(peer.clone(), true);

        let mut moved = peer;
        moved.address.gossip.set_port(18_009);
        moved.address.api.set_port(18_080);
        moved.last_seen = moved.last_seen.saturating_add(HANDSHAKE_COOLDOWN + 1);
        peer_list.add_or_update_peer(moved.clone(), false);

        let stored = peer_list.peer_by_id(&peer_id).expect("the row is kept");
        assert_eq!(stored.mining_address, mining_addr);
        assert_eq!(stored.address.gossip.port(), 18_009);
        assert_eq!(stored.address.api.port(), 18_080);
        assert!(peer_list.persistable_peers().contains_key(&peer_id));
        assert!(!peer_list.temporary_peers().contains(&peer_id));
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id),
            Some(peer_id)
        );
        assert!(peer_list.peer_by_api_address(old_api).is_none());
        assert_eq!(
            peer_list
                .peer_by_api_address(moved.address.api)
                .map(|peer| peer.peer_id),
            Some(peer_id)
        );
        assert!(!peer_list.read().pending_db_removals.contains(&peer_id));
    }

    #[test]
    fn purgatory_peer_handshake_updates_mining_address() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (old_mining_addr, peer_id, peer) = create_test_peer(1);
        peer_list.add_or_update_peer(peer.clone(), false);

        let new_mining_addr = IrysAddress::from([9_u8; 20]);
        let mut updated = peer;
        updated.mining_address = new_mining_addr;
        peer_list.add_or_update_peer(updated, false);

        assert_eq!(
            peer_list.peer_by_id(&peer_id).unwrap().mining_address,
            new_mining_addr
        );
        assert_eq!(
            peer_list
                .peer_by_mining_address(&new_mining_addr)
                .map(|peer| peer.peer_id),
            Some(peer_id)
        );
        assert!(peer_list.peer_by_mining_address(&old_mining_addr).is_none());
        assert!(peer_list.temporary_peers().contains(&peer_id));
    }

    #[test]
    fn mining_address_change_preserves_another_peers_lookup() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (shared_mining_addr, peer_a_id, peer_a) = create_test_peer(1);
        let (_, peer_b_id, mut peer_b) = create_test_peer(2);
        peer_b.mining_address = shared_mining_addr;

        peer_list.add_or_update_peer(peer_a.clone(), true);
        peer_list.add_or_update_peer(peer_b, true);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&shared_mining_addr)
                .map(|peer| peer.peer_id),
            Some(peer_b_id)
        );

        let new_mining_addr = IrysAddress::from([9_u8; 20]);
        let mut updated_a = peer_a;
        updated_a.mining_address = new_mining_addr;
        peer_list.add_or_update_peer(updated_a, true);

        assert_eq!(
            peer_list
                .peer_by_mining_address(&shared_mining_addr)
                .map(|peer| peer.peer_id),
            Some(peer_b_id),
            "peer A must not remove peer B's shared-address lookup"
        );
        assert_eq!(
            peer_list
                .peer_by_mining_address(&new_mining_addr)
                .map(|peer| peer.peer_id),
            Some(peer_a_id)
        );
    }

    /// The peer that owns the shared address lookup changes its address. The
    /// lookup moves to the other peer that still uses the old address.
    #[rstest::rstest]
    #[case::remaining_peer_is_persistent(true)]
    #[case::remaining_peer_is_in_purgatory(false)]
    fn mining_address_change_rebinds_the_shared_lookup(#[case] remaining_is_staked: bool) {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (shared_mining_addr, remaining_peer_id, remaining_peer) = create_test_peer(1);
        let (_, changing_peer_id, mut changing_peer) = create_test_peer(2);
        changing_peer.mining_address = shared_mining_addr;

        peer_list.add_or_update_peer(remaining_peer, remaining_is_staked);
        peer_list.add_or_update_peer(changing_peer.clone(), true);
        let lookup = |mining_addr| {
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id)
        };
        assert_eq!(lookup(shared_mining_addr), Some(changing_peer_id));

        let new_mining_addr = IrysAddress::from([9_u8; 20]);
        changing_peer.mining_address = new_mining_addr;
        peer_list.add_or_update_peer(changing_peer, true);

        assert_eq!(lookup(shared_mining_addr), Some(remaining_peer_id));
        assert_eq!(lookup(new_mining_addr), Some(changing_peer_id));
    }

    #[test]
    fn promoting_unstaked_peer_keeps_handshake_version_and_hash() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (_addr, peer_id, mut peer) = create_test_peer(1);
        peer.protocol_version = ProtocolVersion::V1;
        peer.software_version = Some("4.0.5+irys-rs".parse().unwrap());
        peer.consensus_config_hash = None;
        peer_list.add_or_update_peer(peer.clone(), false);

        peer.protocol_version = ProtocolVersion::V2;
        peer.software_version = Some("4.0.6+irys-rs".parse().unwrap());
        peer.consensus_config_hash = Some(H256::from([7; 32]));
        let new_mining_addr = IrysAddress::from([9_u8; 20]);
        peer.mining_address = new_mining_addr;
        peer_list.add_or_update_peer(peer, true);

        let stored = peer_list.peer_by_id(&peer_id).unwrap();
        assert_eq!(stored.mining_address, new_mining_addr);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&new_mining_addr)
                .map(|peer| peer.peer_id),
            Some(peer_id)
        );
        assert_eq!(stored.protocol_version, ProtocolVersion::V2);
        assert_eq!(stored.software_version_string(), "4.0.6+irys-rs");
        assert_eq!(stored.consensus_config_hash, Some(H256::from([7; 32])));
    }

    #[test]
    fn outbound_handshake_observation_applies_when_peer_is_inserted() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (_addr, peer_id, peer) = create_test_peer(1);

        peer_list.observe_handshake(
            peer.address.api,
            Some("4.0.6+irys-rs.6cbc03b".parse().unwrap()),
            Some(H256::from([9; 32])),
        );
        assert!(
            peer_list.peer_by_id(&peer_id).is_none(),
            "observation must not invent a peer without mining address"
        );

        peer_list.add_or_update_peer(peer, true);
        let stored = peer_list.peer_by_id(&peer_id).unwrap();
        assert_eq!(stored.software_version_string(), "4.0.6+irys-rs.6cbc03b");
        assert_eq!(stored.consensus_config_hash, Some(H256::from([9; 32])));
    }

    #[test]
    fn not_gossiping_starts_empty_and_is_not_persisted() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (_addr, peer_id, peer) = create_test_peer(1);
        assert!(
            !peer_list.is_not_gossiping(&peer_id),
            "a fresh peer list starts empty"
        );

        peer_list.add_or_update_peer(peer, true);
        peer_list.mark_not_gossiping(&peer_id);
        assert!(peer_list.is_not_gossiping(&peer_id));

        let stored: Vec<_> = peer_list.persistable_peers().into_values().collect();
        let reloaded = list_from_loaded_peers(stored);
        assert!(
            reloaded.peer_by_id(&peer_id).is_some(),
            "the peer row reloads"
        );
        assert!(
            !reloaded.is_not_gossiping(&peer_id),
            "not_gossiping is memory only and does not reload with the peer row"
        );
    }

    fn list_from_loaded_peers(peers: Vec<PeerListItem>) -> PeerList {
        let (tx, _rx) = mpsc::unbounded_channel();
        let (events, _) = broadcast::channel::<PeerEvent>(100);
        PeerList::from_peers(
            peers,
            PeerNetworkSender::new(tx),
            &Config::new_with_random_peer_id(NodeConfig::testing()),
            events,
        )
        .expect("peer list")
    }

    /// Same host as the mainnet duplicate: one gossip socket, two API ports.
    fn mainnet_shaped_peer(
        mining: IrysAddress,
        peer_id: IrysPeerId,
        api_port: u16,
        last_seen: u64,
    ) -> PeerListItem {
        PeerListItem {
            peer_id,
            mining_address: mining,
            address: PeerAddress {
                gossip: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(89, 35, 53, 102)), 9009),
                api: SocketAddr::new(IpAddr::V4(Ipv4Addr::new(89, 35, 53, 102)), api_port),
                execution: RethPeerInfo {
                    peering_tcp_addr: SocketAddr::new(
                        IpAddr::V4(Ipv4Addr::new(89, 35, 53, 102)),
                        30303,
                    ),
                    ..RethPeerInfo::default()
                },
            },
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            response_time: 100,
            is_online: true,
            last_seen,
            protocol_version: ProtocolVersion::V2,
            ..Default::default()
        }
    }

    fn advertised_api_ports(peer_list: &PeerList) -> Vec<u16> {
        let mut ports: Vec<u16> = peer_list
            .all_known_peers()
            .into_iter()
            .map(|addr| addr.api.port())
            .collect();
        ports.sort_unstable();
        ports
    }

    #[test]
    fn db_load_collapses_v1_and_v2_same_miner_to_one_address() {
        let mining = IrysAddress::from([0x4A; 20]);
        let v1_id = IrysPeerId::from(mining);
        let v2_id = IrysPeerId::from([0xB2; 20]);
        let v1 = mainnet_shaped_peer(mining, v1_id, 80, 1_000);
        let v2 = mainnet_shaped_peer(mining, v2_id, 8080, 2_000);

        let peer_list = list_from_loaded_peers(vec![v1, v2]);

        assert_eq!(peer_list.peer_count(), 1, "one cached item per miner");
        assert_eq!(advertised_api_ports(&peer_list), vec![8080]);
        assert!(peer_list.peer_by_id(&v1_id).is_none());
        assert_eq!(
            peer_list.peer_by_id(&v2_id).map(|p| p.address.api.port()),
            Some(8080)
        );
        assert_eq!(
            peer_list.take_pending_db_removals(),
            std::iter::once(v1_id).collect()
        );
    }

    #[test]
    fn handshake_api_port_change_keeps_latest_socket() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let mining = IrysAddress::from([0x11; 20]);
        let peer_id = IrysPeerId::from([0x22; 20]);
        peer_list.add_or_update_peer(mainnet_shaped_peer(mining, peer_id, 80, 1_000), true);
        peer_list.add_or_update_peer(mainnet_shaped_peer(mining, peer_id, 8080, 2_000), true);

        assert_eq!(peer_list.peer_count(), 1);
        assert_eq!(advertised_api_ports(&peer_list), vec![8080]);
        let stored = peer_list.peer_by_id(&peer_id).unwrap();
        assert_eq!(stored.address.api.port(), 8080);
        assert_eq!(stored.address.gossip.port(), 9009);
    }

    #[test]
    fn v1_then_v2_handshake_migrates_and_drops_old_address() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let mining = IrysAddress::from([0x33; 20]);
        let v1_id = IrysPeerId::from(mining);
        let v2_id = IrysPeerId::from([0x44; 20]);
        peer_list.add_or_update_peer(mainnet_shaped_peer(mining, v1_id, 80, 1_000), true);
        peer_list.add_or_update_peer(mainnet_shaped_peer(mining, v2_id, 8080, 2_000), true);

        assert_eq!(peer_list.peer_count(), 1);
        assert_eq!(advertised_api_ports(&peer_list), vec![8080]);
        assert!(peer_list.peer_by_id(&v1_id).is_none());
        assert_eq!(
            peer_list.peer_by_mining_address(&mining).unwrap().peer_id,
            v2_id
        );
        assert!(
            peer_list.take_pending_db_removals().contains(&v1_id),
            "old peer_id must be staged so flush deletes the leftover DB row"
        );
    }

    /// Two unstaked peers share a mining address. The second insert owns the
    /// lookup. Eviction must leave that lookup pointing at a peer that still
    /// uses the address.
    #[rstest::rstest]
    #[case::removes_lookup_owner(true)]
    #[case::removes_peer_that_does_not_own_the_lookup(false)]
    fn purgatory_score_eviction_keeps_a_shared_mining_lookup(#[case] remove_owner: bool) {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_addr, owner_id, mut owner) = create_test_peer(1);
        let (_, other_id, mut other) = create_test_peer(2);
        other.mining_address = mining_addr;
        // One Offline step from here crosses ACTIVE_THRESHOLD and evicts.
        let near_eviction = PeerScore::new(PeerScore::ACTIVE_THRESHOLD + 2);
        owner.reputation_score = near_eviction;
        other.reputation_score = near_eviction;

        // The other peer is inserted first, so the owner holds the lookup.
        peer_list.add_or_update_peer(other, false);
        peer_list.add_or_update_peer(owner, false);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id),
            Some(owner_id)
        );

        let (removed_id, expected_id) = if remove_owner {
            (owner_id, other_id)
        } else {
            (other_id, owner_id)
        };
        peer_list.decrease_peer_score_by_peer_id(
            &removed_id,
            ScoreDecreaseReason::Offline("offline".into()),
        );

        assert!(peer_list.peer_by_id(&removed_id).is_none());
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id),
            Some(expected_id),
            "the mining-address lookup must find the peer that still uses it"
        );
    }

    #[rstest::rstest]
    #[case::removes_lookup_owner(true)]
    #[case::removes_peer_that_does_not_own_the_lookup(false)]
    fn remove_by_api_address_keeps_a_shared_mining_lookup(#[case] remove_owner: bool) {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_addr, owner_id, owner) = create_test_peer(1);
        let (_, other_id, mut other) = create_test_peer(2);
        other.mining_address = mining_addr;

        peer_list.add_or_update_peer(other.clone(), false);
        peer_list.add_or_update_peer(owner.clone(), false);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id),
            Some(owner_id)
        );

        let (removed, expected_id) = if remove_owner {
            (&owner, other_id)
        } else {
            (&other, owner_id)
        };
        let removed_id = peer_list
            .remove_peer_by_api_address(&removed.address.api)
            .map(|peer| peer.peer_id);
        assert_eq!(removed_id, Some(removed.peer_id));
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id),
            Some(expected_id),
            "the mining-address lookup must find the peer that still uses it"
        );
    }

    /// A live replica must stay reachable when a newer row is offline. After
    /// that live row disconnects, the lookup moves to the peer that remains.
    #[test]
    fn shared_mining_lookup_prefers_an_active_peer() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_addr, active_id, mut active) = create_test_peer(1);
        let (_, offline_id, mut offline) = create_test_peer(2);
        let (_, owner_id, mut owner) = create_test_peer(3);
        offline.mining_address = mining_addr;
        owner.mining_address = mining_addr;
        active.last_seen = 1_000;
        offline.last_seen = 2_000;
        offline.is_online = false;
        owner.last_seen = 3_000;

        peer_list.add_or_update_peer(active, false);
        peer_list.add_or_update_peer(offline, false);
        peer_list.add_or_update_peer(owner.clone(), false);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id),
            Some(owner_id)
        );

        peer_list.remove_peer_by_api_address(&owner.address.api);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id),
            Some(active_id),
            "an active peer must win the lookup over a newer offline peer"
        );

        peer_list.set_is_online_by_peer_id(&active_id, false);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id),
            Some(offline_id),
            "a disconnect of the selected peer must move the lookup"
        );
    }

    fn mining_lookup(peer_list: &PeerList, mining_addr: IrysAddress) -> Option<IrysPeerId> {
        peer_list
            .peer_by_mining_address(&mining_addr)
            .map(|peer| peer.peer_id)
    }

    /// B goes offline and returns. The lookup can sit on newer peer A. A's
    /// score then crosses below the active threshold. The lookup must move to B.
    #[test]
    fn score_drop_below_active_reselects_the_mining_lookup() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining, a_id, mut a) = create_test_peer(1);
        let (_, b_id, mut b) = create_test_peer(2);
        b.mining_address = mining;
        a.last_seen = 3_000;
        b.last_seen = 2_000;
        a.reputation_score = PeerScore::new(PeerScore::ACTIVE_THRESHOLD + 4);
        b.reputation_score = PeerScore::new(PeerScore::INITIAL);
        peer_list.add_or_update_peer(a, true);
        peer_list.add_or_update_peer(b, true);
        peer_list.set_is_online_by_peer_id(&b_id, false);
        peer_list.set_is_online_by_peer_id(&b_id, true);
        assert_eq!(mining_lookup(&peer_list, mining), Some(a_id));

        let mut events = peer_list.subscribe_to_peer_events();
        while events.try_recv().is_ok() {}
        peer_list
            .decrease_peer_score_by_peer_id(&a_id, ScoreDecreaseReason::BogusData("bogus".into()));

        assert_eq!(
            mining_lookup(&peer_list, mining),
            Some(b_id),
            "an inactive lookup owner must yield to the peer that can still serve"
        );
        match events.try_recv() {
            Ok(PeerEvent::BecameInactive { peer, .. }) => assert_eq!(peer.peer_id, a_id),
            other => panic!("expected BecameInactive for A, got {other:?}"),
        }
    }

    /// B is online but below the active threshold, and does not own the lookup.
    /// One score step makes B the only active peer. The lookup must follow B.
    #[test]
    fn score_rise_above_active_selects_the_only_active_peer() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining, a_id, mut a) = create_test_peer(1);
        let (_, b_id, mut b) = create_test_peer(2);
        b.mining_address = mining;
        a.last_seen = 3_000;
        b.last_seen = 1_000;
        let below = PeerScore::new(PeerScore::ACTIVE_THRESHOLD - 1);
        a.reputation_score = below;
        b.reputation_score = below;
        peer_list.add_or_update_peer(b, true);
        peer_list.add_or_update_peer(a, true);
        assert_eq!(mining_lookup(&peer_list, mining), Some(a_id));

        peer_list.increase_peer_score_by_peer_id(&b_id, ScoreIncreaseReason::Online);

        assert_eq!(
            mining_lookup(&peer_list, mining),
            Some(b_id),
            "the peer that became the only active row must own the lookup"
        );
    }

    /// Same rise, with both rows still in purgatory. Promotion is a later threshold.
    #[test]
    fn purgatory_score_rise_selects_the_only_active_peer() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining, a_id, mut a) = create_test_peer(1);
        let (_, b_id, mut b) = create_test_peer(2);
        b.mining_address = mining;
        a.last_seen = 3_000;
        b.last_seen = 1_000;
        let below = PeerScore::new(PeerScore::ACTIVE_THRESHOLD - 1);
        a.reputation_score = below;
        b.reputation_score = below;
        peer_list.add_or_update_peer(b, false);
        peer_list.add_or_update_peer(a, false);
        assert_eq!(mining_lookup(&peer_list, mining), Some(a_id));

        peer_list.increase_peer_score_by_peer_id(&b_id, ScoreIncreaseReason::Online);

        assert!(peer_list.temporary_peers().contains(&b_id));
        assert_eq!(
            mining_lookup(&peer_list, mining),
            Some(b_id),
            "a purgatory score rise must select the only active peer"
        );
    }

    /// A handshake replaces the cached score. Crossing below active moves the lookup.
    #[test]
    fn handshake_score_drop_below_active_reselects_the_mining_lookup() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining, a_id, a) = create_test_peer(1);
        let (_, b_id, mut b) = create_test_peer(2);
        b.mining_address = mining;
        peer_list.add_or_update_peer(b, true);
        peer_list.add_or_update_peer(a.clone(), true);
        assert_eq!(mining_lookup(&peer_list, mining), Some(a_id));

        let mut refreshed = a;
        refreshed.reputation_score = PeerScore::new(PeerScore::ACTIVE_THRESHOLD - 1);
        peer_list.add_or_update_peer(refreshed, true);

        assert_eq!(
            mining_lookup(&peer_list, mining),
            Some(b_id),
            "a handshake that drops the owner below active must move the lookup"
        );
    }

    /// A handshake replaces the cached score. Crossing above active selects that peer
    /// when it is the only one that can serve.
    #[test]
    fn handshake_score_rise_above_active_selects_the_only_active_peer() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining, a_id, mut a) = create_test_peer(1);
        let (_, b_id, mut b) = create_test_peer(2);
        b.mining_address = mining;
        let below = PeerScore::new(PeerScore::ACTIVE_THRESHOLD - 1);
        a.reputation_score = below;
        b.reputation_score = below;
        peer_list.add_or_update_peer(b.clone(), true);
        peer_list.add_or_update_peer(a, true);
        assert_eq!(mining_lookup(&peer_list, mining), Some(a_id));

        b.reputation_score = PeerScore::new(PeerScore::INITIAL);
        peer_list.add_or_update_peer(b, true);

        assert_eq!(
            mining_lookup(&peer_list, mining),
            Some(b_id),
            "a handshake that makes one peer active must select that peer"
        );
    }

    /// B reconnects on its own gossip socket with a new peer id. The migrated
    /// row was below the active threshold. The handshake score makes B the
    /// only active peer, so the lookup must leave A.
    #[test]
    fn regenerated_peer_id_on_the_same_socket_reselects_the_mining_lookup() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining, a_id, mut a) = create_test_peer(1);
        let (_, b_id, mut b) = create_test_peer(2);
        b.mining_address = mining;
        a.last_seen = 3_000;
        b.last_seen = 1_000;
        let below = PeerScore::new(PeerScore::ACTIVE_THRESHOLD - 1);
        a.reputation_score = below;
        b.reputation_score = below;
        assert_ne!(
            a.address.gossip, b.address.gossip,
            "the sockets must be distinct before the id changes"
        );
        peer_list.add_or_update_peer(b.clone(), true);
        peer_list.add_or_update_peer(a, true);
        assert_eq!(mining_lookup(&peer_list, mining), Some(a_id));

        let new_id = IrysPeerId::from([0xB7; 20]);
        let gossip = b.address.gossip;
        b.peer_id = new_id;
        b.reputation_score = PeerScore::new(PeerScore::INITIAL);
        b.last_seen = 4_000;
        peer_list.add_or_update_peer(b, true);

        assert_eq!(
            peer_list
                .peer_by_id(&new_id)
                .map(|peer| peer.address.gossip),
            Some(gossip),
            "the new id keeps the socket the old row used"
        );
        assert!(
            peer_list.peer_by_id(&b_id).is_none(),
            "the id the socket left behind is gone"
        );
        assert_eq!(
            mining_lookup(&peer_list, mining),
            Some(new_id),
            "the migrated peer is the only active row and must own the lookup"
        );
    }

    /// A score step that stays above the threshold must not rescan. The lookup
    /// can disagree with a fresh active-first pick, and it has to stay there.
    #[test]
    fn score_change_inside_the_active_band_keeps_the_mining_lookup() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining, a_id, mut a) = create_test_peer(1);
        let (_, _, mut b) = create_test_peer(2);
        b.mining_address = mining;
        a.last_seen = 1_000;
        b.last_seen = 5_000;
        peer_list.add_or_update_peer(b, true);
        peer_list.add_or_update_peer(a.clone(), true);
        assert_eq!(mining_lookup(&peer_list, mining), Some(a_id));

        peer_list.decrease_peer_score_by_peer_id(&a_id, ScoreDecreaseReason::SlowResponse);
        assert_eq!(
            mining_lookup(&peer_list, mining),
            Some(a_id),
            "a score step that stays active must not rescan the lookup"
        );

        let mut refreshed = a;
        refreshed.reputation_score = PeerScore::new(40);
        peer_list.add_or_update_peer(refreshed, true);
        assert_eq!(
            mining_lookup(&peer_list, mining),
            Some(a_id),
            "a handshake that stays active must not rescan the lookup"
        );
    }

    /// Offline B rotates its key onto active A's mining address. A still serves.
    #[test]
    fn offline_key_rotation_keeps_the_active_mining_lookup() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_m, a_id, a) = create_test_peer(1);
        let (mining_n, b_id, mut b) = create_test_peer(2);
        b.is_online = false;
        peer_list.add_or_update_peer(a, true);
        peer_list.add_or_update_peer(b.clone(), true);
        assert_eq!(mining_lookup(&peer_list, mining_m), Some(a_id));
        assert_eq!(mining_lookup(&peer_list, mining_n), Some(b_id));

        b.mining_address = mining_m;
        peer_list.add_or_update_peer(b, true);

        assert_eq!(
            mining_lookup(&peer_list, mining_m),
            Some(a_id),
            "an offline key rotation must not replace an active lookup"
        );
        assert_eq!(mining_lookup(&peer_list, mining_n), None);
        assert_eq!(
            peer_list.peer_by_id(&b_id).map(|peer| peer.mining_address),
            Some(mining_m)
        );
    }

    /// Offline B is the only peer at the destination. The lookup still resolves to B.
    #[test]
    fn offline_key_rotation_selects_the_only_peer_at_the_destination() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_n, b_id, mut b) = create_test_peer(2);
        let mining_m = IrysAddress::from([9_u8; 20]);
        b.is_online = false;
        peer_list.add_or_update_peer(b.clone(), true);

        b.mining_address = mining_m;
        peer_list.add_or_update_peer(b, true);

        assert_eq!(mining_lookup(&peer_list, mining_m), Some(b_id));
        assert_eq!(mining_lookup(&peer_list, mining_n), None);
    }

    /// A purgatory row is staked and rotates onto an active peer's key.
    #[test]
    fn stake_promotion_key_rotation_keeps_the_active_mining_lookup() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_m, a_id, a) = create_test_peer(1);
        let (mining_n, b_id, mut b) = create_test_peer(2);
        b.is_online = false;
        peer_list.add_or_update_peer(a, true);
        peer_list.add_or_update_peer(b.clone(), false);
        assert!(peer_list.temporary_peers().contains(&b_id));

        b.mining_address = mining_m;
        peer_list.add_or_update_peer(b, true);

        assert!(peer_list.persistable_peers().contains_key(&b_id));
        assert_eq!(
            mining_lookup(&peer_list, mining_m),
            Some(a_id),
            "staking an offline peer onto an active key must not replace that lookup"
        );
        assert_eq!(mining_lookup(&peer_list, mining_n), None);
    }

    /// The promoted row is the only peer at its new key, even while offline.
    #[test]
    fn stake_promotion_key_rotation_selects_the_only_peer() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_n, b_id, mut b) = create_test_peer(2);
        let mining_m = IrysAddress::from([9_u8; 20]);
        b.is_online = false;
        peer_list.add_or_update_peer(b.clone(), false);

        b.mining_address = mining_m;
        peer_list.add_or_update_peer(b, true);

        assert!(peer_list.persistable_peers().contains_key(&b_id));
        assert_eq!(mining_lookup(&peer_list, mining_m), Some(b_id));
        assert_eq!(mining_lookup(&peer_list, mining_n), None);
    }

    fn filler_unstaked_peer(index: u16) -> PeerListItem {
        let mut peer_id_bytes = [0xA5; 20];
        peer_id_bytes[18] = (index >> 8) as u8;
        peer_id_bytes[19] = index as u8;
        let mut mining_bytes = [0x5A; 20];
        mining_bytes[18] = (index >> 8) as u8;
        mining_bytes[19] = index as u8;
        let gossip = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, (index >> 8) as u8, index as u8, 1)),
            8000,
        );
        let api = SocketAddr::new(
            IpAddr::V4(Ipv4Addr::new(10, (index >> 8) as u8, index as u8, 2)),
            9000,
        );
        PeerListItem {
            peer_id: IrysPeerId::from(peer_id_bytes),
            mining_address: IrysAddress::from(mining_bytes),
            address: PeerAddress {
                gossip,
                api,
                execution: RethPeerInfo::default(),
            },
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            response_time: 100,
            is_online: true,
            last_seen: 1_000,
            protocol_version: ProtocolVersion::default(),
            ..Default::default()
        }
    }

    /// Purgatory is full and the lookup owner is the least recently used peer.
    /// Eviction goes through `unlink_peer_lookups` and must rebind the lookup.
    #[test]
    fn lru_eviction_rebinds_a_shared_mining_lookup() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (mining_addr, owner_id, owner) = create_test_peer(1);
        let (_, remaining_id, mut remaining) = create_test_peer(2);
        remaining.mining_address = mining_addr;

        peer_list.add_or_update_peer(remaining.clone(), false);
        peer_list.add_or_update_peer(owner, false);
        // Refresh the remaining peer so the owner becomes the LRU entry.
        peer_list.add_or_update_peer(remaining, false);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id),
            Some(owner_id)
        );

        let fillers_until_full = UNSTAKED_PEER_PURGATORY_CAPACITY - 2;
        for index in 0..fillers_until_full {
            peer_list.add_or_update_peer(filler_unstaked_peer(index as u16), false);
        }
        assert_eq!(
            peer_list
                .read()
                .unstaked_peer_purgatory
                .peek_lru()
                .map(|(id, _)| *id),
            Some(owner_id),
            "the lookup owner must be the least recently used purgatory entry"
        );

        peer_list.add_or_update_peer(filler_unstaked_peer(fillers_until_full as u16), false);

        assert!(peer_list.peer_by_id(&owner_id).is_none());
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining_addr)
                .map(|peer| peer.peer_id),
            Some(remaining_id),
            "LRU eviction must move the mining-address lookup to the remaining peer"
        );
    }

    /// `kept_is_staked` is the cache of the id the handshake names.
    /// `dropped_is_staked` is the cache of the row that already uses that gossip socket.
    #[rstest::rstest]
    #[case::both_persistent(true, true)]
    #[case::both_in_purgatory(false, false)]
    #[case::persistent_row_onto_a_purgatory_id(false, true)]
    #[case::purgatory_row_onto_a_persistent_id(true, false)]
    fn peer_id_migration_does_not_overwrite_an_existing_row(
        #[case] kept_is_staked: bool,
        #[case] dropped_is_staked: bool,
    ) {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (old_mining, kept_id, mut kept) = create_test_peer(1);
        let (dropped_mining, dropped_id, mut dropped) = create_test_peer(2);
        let new_mining = IrysAddress::from([9_u8; 20]);
        kept.last_seen = 1_000;
        dropped.last_seen = 1_000;

        peer_list.add_or_update_peer(kept.clone(), kept_is_staked);
        peer_list.add_or_update_peer(dropped.clone(), dropped_is_staked);

        let mut handshake = kept;
        handshake.mining_address = new_mining;
        handshake.address.gossip = dropped.address.gossip;
        handshake.last_seen = 2_000;
        peer_list.add_or_update_peer(handshake, kept_is_staked);

        let inner = peer_list.read();
        let in_persistent = inner.persistent_peers_cache.contains_key(&kept_id);
        let in_purgatory = inner.unstaked_peer_purgatory.contains(&kept_id);
        assert!(
            in_persistent ^ in_purgatory,
            "the kept id must be in exactly one cache (persistent={in_persistent}, purgatory={in_purgatory})"
        );
        assert_eq!(
            in_persistent, kept_is_staked,
            "the handshake must update the existing row in its current cache"
        );
        assert!(
            !inner.persistent_peers_cache.contains_key(&dropped_id)
                && !inner.unstaked_peer_purgatory.contains(&dropped_id),
            "the row that shared the gossip socket must be gone"
        );
        drop(inner);

        assert!(
            peer_list.peer_by_mining_address(&old_mining).is_none(),
            "the previous mining address of the kept id must not resolve"
        );
        assert!(
            peer_list.peer_by_mining_address(&dropped_mining).is_none(),
            "the dropped row's mining address must not resolve"
        );
        assert_eq!(
            peer_list
                .peer_by_mining_address(&new_mining)
                .map(|peer| peer.peer_id),
            Some(kept_id)
        );
        assert_eq!(
            peer_list
                .peer_by_id(&kept_id)
                .map(|peer| peer.mining_address),
            Some(new_mining)
        );
        assert!(peer_list.peer_by_id(&dropped_id).is_none());

        let pending = peer_list.take_pending_db_removals();
        assert!(
            pending.contains(&dropped_id),
            "the dropped id must be staged for database deletion"
        );
        assert!(
            !pending.contains(&kept_id),
            "the kept id must not be staged for database deletion"
        );
    }

    /// Evicting a peer that no longer owns its API lookup must not discard an
    /// observed handshake for the next peer on that API address.
    #[test]
    fn eviction_keeps_a_pending_handshake_for_an_unowned_api_address() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (_, stale_id, mut stale) = create_test_peer(1);
        let (_, _, mut api_owner) = create_test_peer(2);
        let (_, next_id, mut next) = create_test_peer(3);
        let shared_api = stale.address.api;
        api_owner.address.api = shared_api;
        next.address.api = shared_api;
        stale.reputation_score = PeerScore::new(PeerScore::ACTIVE_THRESHOLD + 2);

        peer_list.add_or_update_peer(stale, false);
        peer_list.add_or_update_peer(api_owner, false);
        peer_list.remove_peer_by_api_address(&shared_api);

        let version: semver::Version = "9.9.9".parse().unwrap();
        peer_list.observe_handshake(shared_api, Some(version.clone()), None);
        peer_list.decrease_peer_score_by_peer_id(
            &stale_id,
            ScoreDecreaseReason::Offline("offline".into()),
        );
        assert!(peer_list.peer_by_id(&stale_id).is_none());

        peer_list.add_or_update_peer(next, false);
        assert_eq!(
            peer_list.peer_by_id(&next_id).unwrap().software_version,
            Some(version)
        );
    }

    /// A peer that returns before the next flush must not be deleted from the database.
    #[test]
    fn returning_persistent_peer_is_not_staged_for_database_deletion() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (_, returning_id, mut returning) = create_test_peer(1);
        let (_, other_id, mut other) = create_test_peer(2);
        peer_list.add_or_update_peer(returning.clone(), true);
        peer_list.add_or_update_peer(other.clone(), true);

        other.address.gossip = returning.address.gossip;
        peer_list.add_or_update_peer(other, true);
        assert!(peer_list.peer_by_id(&returning_id).is_none());

        returning.address.gossip.set_port(7_777);
        peer_list.add_or_update_peer(returning, true);

        let pending = peer_list.take_pending_db_removals();
        assert!(!pending.contains(&returning_id));
        assert!(!pending.contains(&other_id));
    }

    #[test]
    fn two_miners_on_the_same_ip_both_appear() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let miner_a = IrysAddress::from([0x01; 20]);
        let miner_b = IrysAddress::from([0x02; 20]);
        peer_list.add_or_update_peer(
            mainnet_shaped_peer(miner_a, IrysPeerId::from([0xA1; 20]), 8080, 1_000),
            true,
        );
        let mut other = mainnet_shaped_peer(miner_b, IrysPeerId::from([0xB1; 20]), 8081, 1_000);
        other.address.gossip.set_port(9010);
        peer_list.add_or_update_peer(other, true);

        assert_eq!(peer_list.peer_count(), 2);
        let mut ports = advertised_api_ports(&peer_list);
        ports.sort_unstable();
        assert_eq!(ports, vec![8080, 8081]);
    }

    #[test]
    fn observers_sharing_a_mining_key_stay_two_rows() {
        // Observers never stake; they still have a config key. Two processes
        // that copied the same key must remain two peers — identity is peer_id
        // (and the gossip listen socket), not mining address.
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let shared_key = IrysAddress::from([0x0B; 20]);
        let observer_a = IrysPeerId::from([0xA1; 20]);
        let observer_b = IrysPeerId::from([0xB2; 20]);
        peer_list.add_or_update_peer(
            mainnet_shaped_peer(shared_key, observer_a, 8080, 1_000),
            false,
        );
        let mut other = mainnet_shaped_peer(shared_key, observer_b, 8081, 1_000);
        other.address.gossip.set_port(9010);
        peer_list.add_or_update_peer(other, false);

        assert_eq!(peer_list.peer_count(), 2);
        assert!(peer_list.peer_by_id(&observer_a).is_some());
        assert!(peer_list.peer_by_id(&observer_b).is_some());
        assert_eq!(advertised_api_ports(&peer_list), vec![8080, 8081]);
    }

    #[test]
    fn handshake_after_duplicate_load_keeps_one_row() {
        let mining = IrysAddress::from([0x55; 20]);
        let v1_id = IrysPeerId::from(mining);
        let v2_id = IrysPeerId::from([0x66; 20]);
        let peer_list = list_from_loaded_peers(vec![
            mainnet_shaped_peer(mining, v1_id, 80, 1_000),
            mainnet_shaped_peer(mining, v2_id, 8080, 1_500),
        ]);
        peer_list.add_or_update_peer(mainnet_shaped_peer(mining, v2_id, 8080, 3_000), true);

        assert_eq!(peer_list.peer_count(), 1);
        assert_eq!(advertised_api_ports(&peer_list), vec![8080]);
        assert_eq!(peer_list.all_peers().iter().count(), 1);
    }

    #[test]
    fn recovered_score_is_advertised_again() {
        let peer_list =
            create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()));
        let (_mining, peer_id, mut peer) = create_test_peer(1);
        peer.reputation_score = PeerScore::new(14);
        peer_list.add_or_update_peer(peer.clone(), true);
        assert!(peer_list.all_known_peers().contains(&peer.address));

        peer_list.decrease_peer_score_by_peer_id(
            &peer_id,
            ScoreDecreaseReason::BogusData("bogus".into()),
        );
        assert!(!peer_list.all_known_peers().contains(&peer.address));

        peer_list.increase_peer_score_by_peer_id(&peer_id, ScoreIncreaseReason::Online);
        assert!(
            peer_list.all_known_peers().contains(&peer.address),
            "a peer that recovers to the reputable threshold must be advertised again"
        );
    }
}
