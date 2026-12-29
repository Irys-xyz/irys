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
use irys_types::{IrysAddress, IrysPeerId};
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
        self.guard.iter_peers()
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

    #[cfg(any(test, feature = "test-utils"))]
    pub fn from_peers(
        peers: Vec<PeerListItem>,
        peer_network: PeerNetworkSender,
        config: &Config,
        peer_events: broadcast::Sender<PeerEvent>,
    ) -> Result<Self, PeerNetworkError> {
        let inner = PeerListDataInner::new(peers, peer_network, config, peer_events)?;
        Ok(Self(Arc::new(RwLock::new(inner))))
    }

    pub fn add_or_update_peer(&self, peer: PeerListItem, is_staked: bool) -> bool {
        self.write().add_or_update_peer(peer, is_staked)
    }

    /// Get a peer by their peer_id (V2)
    pub fn peer_by_id(&self, peer_id: &IrysPeerId) -> Option<PeerListItem> {
        self.read().get_peer(peer_id).cloned()
    }

    /// Increase peer score by mining address (looks up peer_id via mapping)
    pub fn increase_peer_score(&self, mining_addr: &IrysAddress, reason: ScoreIncreaseReason) {
        let mut inner = self.write();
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
        self.write().increase_score(peer_id, reason);
    }

    /// Decrease peer score by mining address (looks up peer_id via mapping)
    pub fn decrease_peer_score(&self, mining_addr: &IrysAddress, reason: ScoreDecreaseReason) {
        let mut inner = self.write();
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
        self.write().decrease_peer_score(peer_id, reason);
    }

    pub fn set_is_online(&self, mining_addr: &IrysAddress, is_online: bool) {
        let mut inner = self.write();
        // Look up peer_id from mining address
        let Some(&peer_id) = inner.miner_addr_to_peer_id_map.get(mining_addr) else {
            return; // Peer not found
        };
        inner.set_is_online(&peer_id, is_online);
    }

    /// Set peer's online status by peer_id directly (for iteration-based callers)
    pub fn set_is_online_by_peer_id(&self, peer_id: &IrysPeerId, is_online: bool) {
        let mut inner = self.write();
        inner.set_is_online(peer_id, is_online);
    }

    /// Get a peer from any cache (persistent or purgatory) by peer_id
    pub fn get_peer(&self, peer_id: &IrysPeerId) -> Option<PeerListItem> {
        self.peer_by_id(peer_id)
    }

    /// Addresses we advertise (`GET /v1/peer-list`, handshake `peers`).
    /// One socket triple per `peer_id`; low-score peers are omitted.
    pub fn all_known_peers(&self) -> Vec<PeerAddress> {
        self.read().advertised_addresses()
    }

    /// `peer_id`s that must be deleted from the peer-list table on the next flush.
    pub fn take_pending_db_removals(&self) -> HashSet<IrysPeerId> {
        std::mem::take(&mut self.write().pending_db_removals)
    }

    /// Persistent rows and the peer-list deletes for one flush.
    ///
    /// Both come from the same write lock. Score promotion uses that lock
    /// to cancel a delete, so it cannot cancel one this call is about to take.
    pub fn snapshot_persistable_and_take_removals(
        &self,
    ) -> (Vec<(IrysPeerId, PeerListItem)>, HashSet<IrysPeerId>) {
        let mut inner = self.write();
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
        AllPeersReadGuard::new(self.read())
    }

    #[cfg(any(test, feature = "test-utils"))]
    /// Get only persistable peers (for database storage)
    pub fn persistable_peers(&self) -> HashMap<IrysPeerId, PeerListItem> {
        self.read().persistent_peers_cache.clone()
    }

    /// Get persistable peers with their mining addresses (for database storage)
    /// Returns tuples of (IrysPeerId, PeerListItem) from the persistent_peers_cache.
    pub fn persistable_peers_with_mining_addr(&self) -> Vec<(IrysPeerId, PeerListItem)> {
        self.read()
            .persistent_peers_cache
            .iter()
            .map(|(peer_id, peer)| (*peer_id, peer.clone()))
            .collect()
    }

    #[cfg(any(test, feature = "test-utils"))]
    pub fn temporary_peers(&self) -> LruCache<IrysPeerId, PeerListItem> {
        self.read().unstaked_peer_purgatory.clone()
    }

    /// Subscribe to peer lifecycle/activity events.
    pub fn subscribe_to_peer_events(&self) -> broadcast::Receiver<PeerEvent> {
        self.read().peer_events.subscribe()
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
            self.read()
                .iter_peers()
                .filter(|(_, peer)| peer.is_active())
                .count()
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
        PeerListDataInner::sorted_by_score_desc(guard.iter_peers().filter(|(_, peer)| {
            guard.is_trusted_peer_address(&peer.address.api, &peer.address.gossip)
        }))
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
        let eligible = guard
            .persistent_peers_cache
            .iter()
            .chain(
                guard
                    .unstaked_peer_purgatory
                    .iter()
                    .filter(|(_, peer)| peer.reputation_score.is_reputable()),
            )
            .filter(|(peer_id, peer)| {
                let exclude = exclude_peers
                    .as_ref()
                    .is_some_and(|excluded| excluded.contains(peer_id));
                !exclude && peer.is_active()
            });

        let mut peers = PeerListDataInner::sorted_by_score_desc(eligible);
        if let Some(truncate) = limit {
            peers.truncate(truncate);
        }
        peers
    }

    /// The peer's latest health probe answered `GossipDisabled`.
    /// The peer stays online and eligible for pulls, at a lower rank.
    pub fn mark_not_gossiping(&self, peer_id: &IrysPeerId) {
        self.write().not_gossiping.insert(*peer_id);
    }

    /// The peer is serving again: a `Healthy` probe, or an accepted pull.
    pub fn clear_not_gossiping(&self, peer_id: &IrysPeerId) {
        self.write().not_gossiping.remove(peer_id);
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
        PeerListDataInner::sorted_by_score_desc(guard.iter_peers())
    }

    /// Peers worth re-probing. Keyed on `is_active`, not reputation alone:
    /// that misses well-scored peers that are merely offline, and returns
    /// nothing at all when scoring is disabled.
    pub fn inactive_peers(&self) -> Vec<(IrysPeerId, PeerListItem)> {
        self.read()
            .iter_peers()
            .filter(|(_, peer)| !peer.is_active())
            .map(|(peer_id, peer)| (*peer_id, peer.clone()))
            .collect()
    }

    pub fn peer_by_gossip_address(&self, address: SocketAddr) -> Option<PeerListItem> {
        let binding = self.read();
        let peer_id = binding.gossip_addr_to_peer_id_map.get(&address.ip())?;
        binding.get_peer(peer_id).cloned()
    }

    pub fn peer_by_mining_address(&self, mining_address: &IrysAddress) -> Option<PeerListItem> {
        let binding = self.read();
        let peer_id = binding.miner_addr_to_peer_id_map.get(mining_address)?;
        binding.get_peer(peer_id).cloned()
    }

    pub fn peer_by_api_address(&self, address: SocketAddr) -> Option<PeerListItem> {
        let binding = self.read();
        let peer_id = binding.api_addr_to_peer_id_map.get(&address)?;
        binding.get_peer(peer_id).cloned()
    }

    /// Evict a peer (identified by its API address) from the in-memory cache.
    /// Lookups this peer owns are cleared. A mining address that another peer
    /// still uses is rebound to that peer. Returns the removed peer if it was
    /// present. Used when a handshake is rejected on network-membership grounds
    /// (e.g. a `chain_id` mismatch): the gossip data plane (`check_peer_v*`)
    /// trusts cache membership, so a peer we can no longer peer with must be
    /// removed from the cache, not merely left un-handshaked.
    pub fn remove_peer_by_api_address(&self, api_address: &SocketAddr) -> Option<PeerListItem> {
        self.write().remove_peer_by_api_address(api_address)
    }

    /// Remove a peer by `api_address` only if its stored `address.gossip` matches
    /// `expected_gossip_address`. Prevents a spoofed `(victim_api, attacker_gossip)`
    /// peer entry from triggering eviction of a legitimate cached peer.
    pub fn remove_peer_by_api_address_if_gossip_matches(
        &self,
        api_address: &SocketAddr,
        expected_gossip_address: &SocketAddr,
    ) -> Option<PeerListItem> {
        self.write()
            .remove_peer_by_api_address_if_gossip_matches(api_address, expected_gossip_address)
    }

    pub fn is_a_trusted_peer(&self, miner_address: IrysAddress, source_ip: IpAddr) -> bool {
        let binding = self.read();

        // Look up peer_id from miner address, then check both caches
        let Some(peer_id) = binding.miner_addr_to_peer_id_map.get(&miner_address) else {
            return false;
        };
        let Some(peer) = binding.get_peer(peer_id) else {
            return false;
        };

        source_ip == peer.address.gossip.ip()
            && binding.is_trusted_peer_address(&peer.address.api, &peer.address.gossip)
    }

    pub async fn request_payload_from_the_network(
        &self,
        evm_payload_hash: B256,
        use_trusted_peers_only: bool,
    ) -> Result<(), PeerNetworkError> {
        let sender = self.read().peer_network_service_sender.clone();
        sender
            .request_payload_to_be_gossiped_from_network(evm_payload_hash, use_trusted_peers_only)
            .await
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, PeerListDataInner> {
        self.0.read().expect("PeerListDataInner lock poisoned")
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, PeerListDataInner> {
        self.0.write().expect("PeerListDataInner lock poisoned")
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
        self.write().peer_whitelist.extend(peer_addresses);
    }

    /// Check if an `(api, gossip)` address pair matches a configured trusted peer
    pub fn is_trusted_peer(&self, api_address: &SocketAddr, gossip_address: &SocketAddr) -> bool {
        self.read()
            .is_trusted_peer_address(api_address, gossip_address)
    }

    /// Check if `api_address` belongs to a configured trusted peer, but
    /// `gossip_address` does not match that trusted peer's configured gossip address.
    pub fn has_mismatched_trusted_api(
        &self,
        api_address: &SocketAddr,
        gossip_address: &SocketAddr,
    ) -> bool {
        self.read()
            .has_mismatched_trusted_api(api_address, gossip_address)
    }

    /// Check if `gossip_address` belongs to a configured trusted peer, but
    /// `api_address` does not match that trusted peer's configured API address.
    pub fn has_mismatched_trusted_gossip(
        &self,
        api_address: &SocketAddr,
        gossip_address: &SocketAddr,
    ) -> bool {
        self.read()
            .has_mismatched_trusted_gossip(api_address, gossip_address)
    }

    /// Check if `peer_id` already exists in the peer caches under a different
    /// `mining_address` that the incoming peer is not allowed to overwrite.
    ///
    /// - A verified handshake from the exact same `(api, gossip)` socket as the
    ///   existing entry is always allowed so a host can rotate its mining key or
    ///   self-heal a stale persisted `mining_address`.
    /// - From any different `(api, gossip)` socket:
    ///   - Persistent entries (`persistent_peers_cache`) can never be overwritten
    ///     by a different `mining_address`.
    ///   - Purgatory entries (`unstaked_peer_purgatory`) cannot be overwritten by
    ///     an unstaked peer with a different `mining_address`, nor can an unstaked
    ///     trusted peer be overwritten by any different `mining_address`.
    ///   - An authenticated `is_staked == true` peer may supersede a non-trusted
    ///     unstaked purgatory entry (preventing unstaked squatting lockouts).
    pub fn has_mining_address_mismatch(
        &self,
        peer_id: &IrysPeerId,
        mining_address: &IrysAddress,
        peer_address: &PeerAddress,
        is_staked: bool,
    ) -> bool {
        self.read()
            .has_mining_address_mismatch(peer_id, mining_address, peer_address, is_staked)
    }

    /// Record handshake-observed software version / consensus config hash.
    pub fn observe_handshake(
        &self,
        api_address: SocketAddr,
        software_version: Option<semver::Version>,
        consensus_config_hash: Option<irys_types::H256>,
    ) {
        self.write()
            .observe_handshake(api_address, software_version, consensus_config_hash);
    }

    /// Initiate a handshake with a peer by its API address. If force is set to true, the networking
    /// service will attempt to handshake even if the previous handshake was successful.
    pub fn initiate_handshake(
        &self,
        api_address: SocketAddr,
        gossip_address: SocketAddr,
        force: bool,
    ) {
        self.read()
            .initiate_handshake(api_address, gossip_address, force);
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

        let self_peer_id = config.peer_id();
        let self_peer_addr = config.node_config.peer_address();
        let self_api_addr = self_peer_addr.api;
        let self_gossip_addr = self_peer_addr.gossip;

        // One row per process: the generated `peer_id` is the identity, and the
        // gossip listen socket is unique per process (two nodes cannot bind it).
        // A V1 leftover (`peer_id == mining_address`) can sit next to a V2 row
        // for the same process after upgrade; the flush path only inserts, so
        // the leftover key survives restart unless we drop it here and stage it
        // for delete. Do not collapse on mining address — observers never stake
        // and two processes can share a copied mining key.
        let mut by_gossip: HashMap<SocketAddr, PeerListItem> = HashMap::new();
        for mut peer_list_item in peers {
            if peer_list_item.peer_id == self_peer_id {
                warn!(
                    peer_id = %peer_list_item.peer_id,
                    mining_address = %peer_list_item.mining_address,
                    gossip_addr = %peer_list_item.address.gossip,
                    api_addr = %peer_list_item.address.api,
                    "Pruning poisoned peer list entry matching local peer_id on startup"
                );
                peer_list.pending_db_removals.insert(peer_list_item.peer_id);
                continue;
            }
            if self_api_addr.port() != 0 && peer_list_item.address.api == self_api_addr {
                warn!(
                    peer_id = %peer_list_item.peer_id,
                    mining_address = %peer_list_item.mining_address,
                    gossip_addr = %peer_list_item.address.gossip,
                    api_addr = %peer_list_item.address.api,
                    "Pruning poisoned peer list entry matching local API address on startup"
                );
                peer_list.pending_db_removals.insert(peer_list_item.peer_id);
                continue;
            }
            if self_gossip_addr.port() != 0 && peer_list_item.address.gossip == self_gossip_addr {
                warn!(
                    peer_id = %peer_list_item.peer_id,
                    mining_address = %peer_list_item.mining_address,
                    gossip_addr = %peer_list_item.address.gossip,
                    api_addr = %peer_list_item.address.api,
                    "Pruning poisoned peer list entry matching local gossip address on startup"
                );
                peer_list.pending_db_removals.insert(peer_list_item.peer_id);
                continue;
            }
            if peer_list.has_mismatched_trusted_api(
                &peer_list_item.address.api,
                &peer_list_item.address.gossip,
            ) || peer_list.has_mismatched_trusted_gossip(
                &peer_list_item.address.api,
                &peer_list_item.address.gossip,
            ) {
                warn!(
                    peer_id = %peer_list_item.peer_id,
                    mining_address = %peer_list_item.mining_address,
                    gossip_addr = %peer_list_item.address.gossip,
                    api_addr = %peer_list_item.address.api,
                    "Pruning poisoned peer list entry with mismatched trusted (api, gossip) address pair on startup"
                );
                peer_list.pending_db_removals.insert(peer_list_item.peer_id);
                continue;
            }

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
                .persistent_peers_cache
                .insert(peer_id, peer_list_item);
        }

        peer_list.warn_on_startup_trusted_peer_issues();

        Ok(peer_list)
    }

    fn warn_on_startup_trusted_peer_issues(&self) {
        if self.trusted_peers_api_to_gossip_addresses.is_empty() {
            return;
        }

        let self_addr = self.config.node_config.peer_address();
        let self_api_addr = self_addr.api;
        let self_gossip_addr = self_addr.gossip;

        for (&configured_api, &configured_gossip) in &self.trusted_peers_api_to_gossip_addresses {
            if (self_api_addr.port() != 0 && configured_api == self_api_addr)
                || (self_gossip_addr.port() != 0 && configured_gossip == self_gossip_addr)
            {
                continue;
            }

            let exact_match = self.persistent_peers_cache.values().any(|peer| {
                peer.address.api == configured_api && peer.address.gossip == configured_gossip
            });
            if exact_match {
                continue;
            }

            if self.persistent_peers_cache.is_empty() {
                tracing::info!(
                    configured_api = %configured_api,
                    configured_gossip = %configured_gossip,
                    "Configured trusted peer not yet in empty persisted peer list on startup; will rely on initial handshake"
                );
                continue;
            }

            if let Some(mismatched) = self.persistent_peers_cache.values().find(|peer| {
                peer.address.gossip == configured_gossip
                    || peer.address.api.ip() == configured_api.ip()
                    || peer.address.gossip.ip() == configured_gossip.ip()
            }) {
                warn!(
                    configured_api = %configured_api,
                    configured_gossip = %configured_gossip,
                    persisted_api = %mismatched.address.api,
                    persisted_gossip = %mismatched.address.gossip,
                    peer_id = %mismatched.peer_id,
                    "Configured trusted peer has an address mismatch against persisted peer list on startup; exact (api, gossip) match is required"
                );
            } else {
                warn!(
                    configured_api = %configured_api,
                    configured_gossip = %configured_gossip,
                    "Configured trusted peer not found in persisted peer list on startup; will rely on initial handshake"
                );
            }
        }
    }

    fn get_peer(&self, peer_id: &IrysPeerId) -> Option<&PeerListItem> {
        self.persistent_peers_cache
            .get(peer_id)
            .or_else(|| self.unstaked_peer_purgatory.peek(peer_id))
    }

    fn get_peer_mut(&mut self, peer_id: &IrysPeerId) -> Option<&mut PeerListItem> {
        if let Some(peer) = self.persistent_peers_cache.get_mut(peer_id) {
            Some(peer)
        } else {
            self.unstaked_peer_purgatory.get_mut(peer_id)
        }
    }

    fn iter_peers(
        &self,
    ) -> Chain<
        std::collections::hash_map::Iter<'_, IrysPeerId, PeerListItem>,
        lru::Iter<'_, IrysPeerId, PeerListItem>,
    > {
        self.persistent_peers_cache
            .iter()
            .chain(self.unstaked_peer_purgatory.iter())
    }

    fn sorted_by_score_desc<'a>(
        iter: impl Iterator<Item = (&'a IrysPeerId, &'a PeerListItem)>,
    ) -> Vec<(IrysPeerId, PeerListItem)> {
        let mut peers: Vec<(IrysPeerId, PeerListItem)> =
            iter.map(|(id, peer)| (*id, peer.clone())).collect();
        peers.sort_by_key(|(_, peer)| peer.reputation_score.get());
        peers.reverse();
        peers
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
        if let Some(peer) = self.get_peer_mut(&peer_id) {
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
        if let Some(peer) = self.get_peer_mut(&peer_id) {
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

    fn is_trusted_peer_address(
        &self,
        api_address: &SocketAddr,
        gossip_address: &SocketAddr,
    ) -> bool {
        self.trusted_peers_api_to_gossip_addresses
            .get(api_address)
            .is_some_and(|expected_gossip| expected_gossip == gossip_address)
    }

    fn has_mismatched_trusted_api(
        &self,
        api_address: &SocketAddr,
        gossip_address: &SocketAddr,
    ) -> bool {
        self.trusted_peers_api_to_gossip_addresses
            .get(api_address)
            .is_some_and(|expected_gossip| expected_gossip != gossip_address)
    }

    fn has_mismatched_trusted_gossip(
        &self,
        api_address: &SocketAddr,
        gossip_address: &SocketAddr,
    ) -> bool {
        if self.is_trusted_peer_address(api_address, gossip_address) {
            return false;
        }
        self.trusted_peers_api_to_gossip_addresses
            .iter()
            .any(|(expected_api, expected_gossip)| {
                expected_gossip == gossip_address && expected_api != api_address
            })
    }

    fn has_mining_address_mismatch(
        &self,
        peer_id: &IrysPeerId,
        mining_address: &IrysAddress,
        peer_address: &PeerAddress,
        is_staked: bool,
    ) -> bool {
        let same_socket = |existing: &PeerListItem| {
            existing.address.api == peer_address.api
                && existing.address.gossip == peer_address.gossip
        };
        if let Some(existing) = self.persistent_peers_cache.get(peer_id)
            && existing.mining_address != *mining_address
            && !same_socket(existing)
        {
            return true;
        }
        if let Some(existing) = self.unstaked_peer_purgatory.peek(peer_id)
            && existing.mining_address != *mining_address
            && !same_socket(existing)
            && (!is_staked
                || self.is_trusted_peer_address(&existing.address.api, &existing.address.gossip))
        {
            return true;
        }
        false
    }

    pub fn add_or_update_peer(&mut self, mut peer: PeerListItem, is_staked: bool) -> bool {
        // At this point, peer should already have peer_id and mining_address set
        let peer_id = peer.peer_id;
        let mining_addr = peer.mining_address;

        if peer_id == self.config.peer_id() {
            warn!(
                peer_id = %peer_id,
                mining_address = %mining_addr,
                gossip_addr = %peer.address.gossip,
                "Refusing to add or update peer with local node's peer_id"
            );
            return false;
        }
        let self_peer_addr = self.config.node_config.peer_address();
        let self_api_addr = self_peer_addr.api;
        if self_api_addr.port() != 0 && peer.address.api == self_api_addr {
            warn!(
                peer_id = %peer_id,
                mining_address = %mining_addr,
                api_addr = %peer.address.api,
                gossip_addr = %peer.address.gossip,
                "Refusing to add or update peer with local node's API address"
            );
            return false;
        }
        let self_gossip_addr = self_peer_addr.gossip;
        if self_gossip_addr.port() != 0 && peer.address.gossip == self_gossip_addr {
            warn!(
                peer_id = %peer_id,
                mining_address = %mining_addr,
                api_addr = %peer.address.api,
                gossip_addr = %peer.address.gossip,
                "Refusing to add or update peer with local node's gossip address"
            );
            return false;
        }
        if self.has_mismatched_trusted_api(&peer.address.api, &peer.address.gossip)
            || self.has_mismatched_trusted_gossip(&peer.address.api, &peer.address.gossip)
        {
            warn!(
                peer_id = %peer_id,
                mining_address = %mining_addr,
                api_addr = %peer.address.api,
                gossip_addr = %peer.address.gossip,
                "Refusing to add or update peer with mismatched trusted (api, gossip) address pair"
            );
            return false;
        }
        if self.has_mining_address_mismatch(&peer_id, &mining_addr, &peer.address, is_staked) {
            warn!(
                peer_id = %peer_id,
                incoming_mining_address = %mining_addr,
                incoming_gossip = %peer.address.gossip,
                is_staked,
                "Refusing to overwrite cached peer entry with mismatched mining address"
            );
            return false;
        }

        // If scoring is disabled, set all peer scores to max, the same as in the constructor
        if !self.config.node_config.p2p_gossip.enable_scoring {
            peer.reputation_score.set_to_max();
        }

        // A first insert is not a score change. Rescan only when a row that
        // was already cached crosses the activity threshold. A regenerated
        // id has no row yet. The row that shares its gossip socket is that
        // peer. Read its activity before the update replaces the score.
        let prior_activity = self
            .get_peer(&peer_id)
            .or_else(|| {
                let old_id = self.find_peer_id_sharing_gossip(peer.address.gossip, peer_id)?;
                self.get_peer(&old_id)
            })
            .map(PeerListItem::is_active);

        let is_updated = self.add_or_update_peer_internal(peer.clone(), is_staked);
        self.apply_pending_handshake(peer.address.api);

        if let Some(now_peer) = self.get_peer(&peer_id).cloned() {
            let now_active = now_peer.is_active();
            if prior_activity.is_some_and(|active| active != now_active) {
                self.reselect_mining_address_lookup(now_peer.mining_address);
            }
            if !prior_activity.unwrap_or(false) && now_active {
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
            if let Some(updated_peer) = self.get_peer(&peer_id).cloned() {
                self.emit_peer_event(PeerEvent::PeerUpdated {
                    mining_addr,
                    peer: updated_peer,
                });
            }
        }

        true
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
        let transition = self.get_peer_mut(peer_id).map(|peer| {
            let was_active = peer.is_active();
            peer.is_online = is_online;
            let now_active = peer.is_active();
            (was_active, now_active, peer.mining_address, peer.clone())
        });
        if let Some((was_active, now_active, mining_addr, peer)) = transition
            && was_active != now_active
        {
            self.reselect_mining_address_lookup(mining_addr);
            let event = if now_active {
                PeerEvent::BecameActive { mining_addr, peer }
            } else {
                PeerEvent::BecameInactive { mining_addr, peer }
            };
            self.emit_peer_event(event);
        }
    }

    pub fn increase_score(&mut self, peer_id: &IrysPeerId, reason: ScoreIncreaseReason) {
        if !self.config.node_config.p2p_gossip.enable_scoring {
            return;
        }

        let in_persistent = self.persistent_peers_cache.contains_key(peer_id);
        let is_demoted = self.demoted_until_stake.contains(peer_id);
        let Some(peer) = self.get_peer_mut(peer_id) else {
            return;
        };
        let was_active = peer.is_active();
        match reason {
            ScoreIncreaseReason::Online
            | ScoreIncreaseReason::DataRequest
            | ScoreIncreaseReason::TimelyResponse => {
                peer.reputation_score.increase_online();
            }
        }
        let now_active = peer.is_active();
        let should_promote =
            !in_persistent && peer.reputation_score.is_persistable() && !is_demoted;
        let peer_clone = (should_promote || (!was_active && now_active)).then(|| peer.clone());

        if should_promote && let Some(promoted) = peer_clone.clone() {
            debug!(
                "Unstaked peer {:?} has reached persistence threshold, promoting to persistent cache",
                peer_id
            );
            // Move from purgatory to persistent cache. A delete staged
            // while this id was away must not erase the row flush stores.
            self.pending_db_removals.remove(peer_id);
            self.unstaked_peer_purgatory.pop(peer_id);
            self.persistent_peers_cache.insert(*peer_id, promoted);
        }

        if !was_active
            && now_active
            && let Some(peer) = peer_clone
        {
            let mining_addr = peer.mining_address;
            self.reselect_mining_address_lookup(mining_addr);
            self.emit_peer_event(PeerEvent::BecameActive { mining_addr, peer });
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

    fn remove_peer_by_api_address_if_gossip_matches(
        &mut self,
        api_address: &SocketAddr,
        expected_gossip_address: &SocketAddr,
    ) -> Option<PeerListItem> {
        let peer_id = *self.api_addr_to_peer_id_map.get(api_address)?;
        let matches_gossip = self
            .get_peer(&peer_id)
            .is_some_and(|peer| peer.address.gossip == *expected_gossip_address);
        if !matches_gossip {
            warn!(
                api_addr = %api_address,
                expected_gossip = %expected_gossip_address,
                peer_id = %peer_id,
                "Refusing to evict peer by API address: stored gossip address does not match rejecting endpoint"
            );
            return None;
        }
        self.remove_peer_by_api_address(api_address)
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

    fn update_peer_in_cache(&mut self, peer: PeerListItem) -> bool {
        let peer_id = peer.peer_id;
        let mining_addr = peer.mining_address;
        let Some(existing) = self.get_peer_mut(&peer_id) else {
            warn!(?peer_id, "Peer missing from both caches during update");
            return false;
        };
        let old_mining_addr = existing.mining_address;
        let old_address = existing.address;
        let refresh_address =
            old_address != peer.address || existing.last_seen + HANDSHAKE_COOLDOWN < peer.last_seen;
        existing.last_seen = peer.last_seen;
        existing.reputation_score = peer.reputation_score;
        existing.protocol_version = peer.protocol_version;
        existing.mining_address = mining_addr;
        existing.address = peer.address;
        existing.merge_handshake_meta(&peer);
        let updated = refresh_address.then(|| existing.clone());

        // Reselect only after the cached row carries the new key and score.
        if old_mining_addr != mining_addr {
            self.update_mining_address_mappings(peer_id, old_mining_addr, mining_addr);
        }
        if let Some(updated) = updated {
            self.update_address_mappings(mining_addr, peer_id, old_address, peer.address);
            self.emit_peer_event(PeerEvent::PeerUpdated {
                mining_addr,
                peer: updated,
            });
        }
        refresh_address || old_mining_addr != mining_addr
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
        self.not_gossiping.remove(&peer_id);
        self.demoted_until_stake.remove(&peer_id);
    }

    fn find_peer_id_sharing_gossip(
        &self,
        gossip: SocketAddr,
        except: IrysPeerId,
    ) -> Option<IrysPeerId> {
        self.iter_peers()
            .find(|(id, peer)| **id != except && peer.address.gossip == gossip)
            .map(|(id, _)| *id)
    }

    /// Drop extra cache entries that share this process's gossip socket.
    /// Does not emit `PeerRemoved`: the peer is still present under `keep`.
    fn evict_duplicate_identities(&mut self, gossip: SocketAddr, keep: IrysPeerId) {
        let extras: Vec<IrysPeerId> = self
            .iter_peers()
            .filter(|(id, peer)| peer.address.gossip == gossip && **id != keep)
            .map(|(id, _)| *id)
            .collect();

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

            if let Some(old_mining_addr) = old_mining_addr
                && self.miner_addr_to_peer_id_map.get(&old_mining_addr) == Some(&old_peer_id)
            {
                self.miner_addr_to_peer_id_map
                    .insert(old_mining_addr, peer_id);
            }
            if let Some(peer_item) = self.get_peer(&peer_id) {
                let gossip_ip = peer_item.address.gossip.ip();
                let api = peer_item.address.api;
                self.gossip_addr_to_peer_id_map.insert(gossip_ip, peer_id);
                self.api_addr_to_peer_id_map.insert(api, peer_id);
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
            .get_peer(&peer_id)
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
            (_, true, _) | (false, false, true) => self.update_peer_in_cache(peer),

            // New peer: insert into persistent cache if staked, else purgatory
            (is_persistent, false, false) => {
                debug!(
                    "Adding {} peer {:?} ({:?})",
                    if is_persistent { "staked" } else { "unstaked" },
                    mining_addr,
                    peer_address
                );
                self.add_peer_to_cache(
                    mining_addr,
                    peer_id,
                    peer,
                    peer_address,
                    gossip_addr,
                    is_persistent,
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
                    let old_address = purgatory_peer.address;
                    let old_mining_addr = purgatory_peer.mining_address;
                    let mining_address_changed = old_mining_addr != mining_addr;
                    let address_changed = old_address != peer_address;

                    if mining_address_changed && address_changed {
                        // A staked peer is superseding a non-trusted unstaked squatter
                        // that held this peer_id in purgatory: unlink the squatter's
                        // lookup entries (including not_gossiping / demoted_until_stake /
                        // pending_handshake) and insert the staked peer cleanly.
                        self.unlink_peer_lookups(peer_id, &purgatory_peer);
                        self.add_peer_to_cache(
                            mining_addr,
                            peer_id,
                            peer,
                            peer_address,
                            gossip_addr,
                            true,
                        );
                        return true;
                    }

                    // Update the peer data with new information
                    let mut updated_peer = purgatory_peer;
                    updated_peer.last_seen = peer.last_seen;
                    updated_peer.reputation_score = peer.reputation_score;
                    updated_peer.protocol_version = peer.protocol_version;
                    updated_peer.merge_handshake_meta(&peer);

                    if mining_address_changed {
                        updated_peer.mining_address = mining_addr;
                    }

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
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::{
        H256, NodeConfig, PeerAddress, PeerListItem, PeerScore, ProtocolVersion, RethPeerInfo,
    };
    use rstest::rstest;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use std::time::{SystemTime, UNIX_EPOCH};
    use tokio::sync::mpsc;

    /// Creates a test peer with separate mining_addr and peer_id.
    fn create_test_peer(id: u8) -> (IrysAddress, IrysPeerId, PeerListItem) {
        let mining_addr = IrysAddress::from([id; 20]);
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
            protocol_version: ProtocolVersion::default(),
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
        PeerList::from_peers(Vec::new(), create_mock_sender(), &config, peer_events)
            .expect("test peer list")
    }

    fn default_peer_list() -> PeerList {
        create_test_peer_list(Config::new_with_random_peer_id(NodeConfig::testing()))
    }

    fn list_from_loaded_peers(peers: Vec<PeerListItem>) -> PeerList {
        let (events, _) = broadcast::channel::<PeerEvent>(100);
        PeerList::from_peers(
            peers,
            create_mock_sender(),
            &Config::new_with_random_peer_id(NodeConfig::testing()),
            events,
        )
        .expect("peer list")
    }

    fn mining_lookup(peer_list: &PeerList, mining_addr: IrysAddress) -> Option<IrysPeerId> {
        peer_list
            .peer_by_mining_address(&mining_addr)
            .map(|peer| peer.peer_id)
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

    fn filler_unstaked_peer(index: u16) -> PeerListItem {
        let mut peer_id_bytes = [0xA5; 20];
        peer_id_bytes[18] = (index >> 8) as u8;
        peer_id_bytes[19] = index as u8;
        let mut mining_bytes = [0x5A; 20];
        mining_bytes[18] = (index >> 8) as u8;
        mining_bytes[19] = index as u8;
        PeerListItem {
            peer_id: IrysPeerId::from(peer_id_bytes),
            mining_address: IrysAddress::from(mining_bytes),
            address: PeerAddress {
                gossip: SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::new(10, (index >> 8) as u8, index as u8, 1)),
                    8000,
                ),
                api: SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::new(10, (index >> 8) as u8, index as u8, 2)),
                    9000,
                ),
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

    /// The row copy and the delete take share one write lock. `try_write`
    /// between them is `WouldBlock`. A free lock lets promotion cancel the
    /// delete, so splitting the two reads fails this test.
    #[test]
    fn snapshot_holds_the_write_lock_between_the_row_copy_and_the_delete_take() {
        let peer_list = default_peer_list();
        let (_, peer_id, peer) = create_test_peer(7);
        peer_list.add_or_update_peer(peer, false);
        assert!(peer_list.temporary_peers().contains(&peer_id));
        assert!(!peer_list.persistable_peers().contains_key(&peer_id));
        peer_list
            .0
            .write()
            .expect("peer list lock")
            .pending_db_removals
            .insert(peer_id);

        let saw_block = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = Arc::clone(&saw_block);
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
        assert!(saw_block.load(std::sync::atomic::Ordering::SeqCst));
        assert!(removals.contains(&peer_id), "{removals:?}");
        assert!(peers.iter().all(|(id, _)| *id != peer_id));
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

        #[derive(Debug)]
        struct RawPeerRow;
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

    /// Offline peers remain probeable via `inactive_peers` regardless of score
    /// or whether scoring is enabled; healthy peers are excluded.
    #[rstest]
    #[case::scoring_enabled(true)]
    #[case::scoring_disabled(false)]
    fn inactive_peers_includes_offline_reputable_peers(#[case] enable_scoring: bool) {
        let mut node_config = NodeConfig::testing();
        node_config.p2p_gossip.enable_scoring = enable_scoring;
        let peer_list = create_test_peer_list(Config::new_with_random_peer_id(node_config));

        let (_, offline_id, mut offline) = create_test_peer(1);
        offline.reputation_score = PeerScore::new(PeerScore::MAX);
        offline.is_online = false;
        peer_list.add_or_update_peer(offline, true);

        let (_, healthy_id, healthy) = create_test_peer(2);
        peer_list.add_or_update_peer(healthy, true);

        let inactive: Vec<_> = peer_list
            .inactive_peers()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(inactive, vec![offline_id]);
        assert!(!inactive.contains(&healthy_id));
    }

    /// Evicting a staked peer by its API address must clear it from every
    /// lookup path so the gossip data plane (`check_peer_v*`) stops trusting it.
    #[test]
    fn remove_peer_by_api_address_clears_all_lookups() {
        let peer_list = default_peer_list();
        let (mining_addr, peer_id, peer) = create_test_peer(1);
        let api = peer.address.api;
        peer_list.add_or_update_peer(peer.clone(), true);
        let mut events = peer_list.subscribe_to_peer_events();

        assert!(peer_list.peer_by_api_address(api).is_some());
        assert!(
            peer_list
                .peer_by_gossip_address(peer.address.gossip)
                .is_some()
        );
        assert!(peer_list.get_peer(&peer_id).is_some());
        assert!(peer_list.peer_by_mining_address(&mining_addr).is_some());
        assert_eq!(peer_list.peer_count(), 1);

        assert_eq!(
            peer_list
                .remove_peer_by_api_address(&api)
                .map(|p| p.peer_id),
            Some(peer_id)
        );
        assert!(peer_list.peer_by_api_address(api).is_none());
        assert!(peer_list.get_peer(&peer_id).is_none());
        assert!(peer_list.peer_by_mining_address(&mining_addr).is_none());
        assert!(!peer_list.all_known_peers().contains(&peer.address));
        assert!(
            peer_list
                .peer_by_gossip_address(peer.address.gossip)
                .is_none()
        );
        assert_eq!(peer_list.peer_count(), 0);

        match events.try_recv() {
            Ok(PeerEvent::PeerRemoved { peer: removed, .. }) => {
                assert_eq!(removed.peer_id, peer_id)
            }
            other => panic!("expected PeerRemoved, got {other:?}"),
        }
    }

    mod peer_list_scoring_tests {
        use super::*;

        #[rstest]
        #[case(ScoreDecreaseReason::BogusData("test".into()), 45)]
        #[case(ScoreDecreaseReason::Offline("test".into()), 47)]
        #[case(ScoreDecreaseReason::SlowResponse, 49)]
        // NetworkError is -1 (distinct from Offline -3) because a timeout
        // against an overloaded-but-honest peer is not deliberate unreachability.
        #[case(ScoreDecreaseReason::NetworkError("test".into()), 49)]
        fn test_decrease_peer_score_persistent_cache(
            #[case] reason: ScoreDecreaseReason,
            #[case] expected_score: u16,
        ) {
            let peer_list = default_peer_list();
            let (_, peer_id, peer) = create_test_peer(1);
            peer_list.add_or_update_peer(peer, true);
            peer_list.decrease_peer_score_by_peer_id(&peer_id, reason);
            assert_eq!(
                peer_list.get_peer(&peer_id).unwrap().reputation_score.get(),
                expected_score
            );
        }

        #[rstest]
        #[case(ScoreIncreaseReason::Online, 51)]
        #[case(ScoreIncreaseReason::DataRequest, 51)]
        #[case(ScoreIncreaseReason::TimelyResponse, 51)]
        fn test_increase_peer_score(
            #[case] reason: ScoreIncreaseReason,
            #[case] expected_score: u16,
        ) {
            let peer_list = default_peer_list();
            let (_, peer_id, peer) = create_test_peer(1);
            peer_list.add_or_update_peer(peer, true);
            peer_list.increase_peer_score_by_peer_id(&peer_id, reason);
            assert_eq!(
                peer_list.get_peer(&peer_id).unwrap().reputation_score.get(),
                expected_score
            );
        }

        #[test]
        fn persistent_scoring_cumulative_thresholds_and_advertising() {
            let peer_list = default_peer_list();

            // 1. Cumulative penalties: 50 - 5 - 3 - 1 - 1 = 40.
            let (_, p1_id, p1) = create_test_peer(1);
            peer_list.add_or_update_peer(p1, true);
            for (reason, expected) in [
                (ScoreDecreaseReason::BogusData("b".into()), 45),
                (ScoreDecreaseReason::Offline("o".into()), 42),
                (ScoreDecreaseReason::SlowResponse, 41),
                (ScoreDecreaseReason::NetworkError("n".into()), 40),
            ] {
                peer_list.decrease_peer_score_by_peer_id(&p1_id, reason);
                assert_eq!(
                    peer_list.get_peer(&p1_id).unwrap().reputation_score.get(),
                    expected
                );
            }

            // 2. Dropping below ACTIVE_THRESHOLD unlists from advertised peers;
            //    recovering back to ACTIVE_THRESHOLD re-advertises the peer.
            let (_, p2_id, mut p2) = create_test_peer(2);
            p2.reputation_score = PeerScore::new(14);
            peer_list.add_or_update_peer(p2.clone(), true);
            assert!(peer_list.all_known_peers().contains(&p2.address));

            peer_list.decrease_peer_score_by_peer_id(
                &p2_id,
                ScoreDecreaseReason::BogusData("bogus".into()),
            );
            let dropped = peer_list.get_peer(&p2_id).unwrap();
            assert_eq!(dropped.reputation_score.get(), 9);
            assert!(!dropped.reputation_score.is_reputable());
            assert!(!peer_list.all_known_peers().contains(&p2.address));

            peer_list.increase_peer_score_by_peer_id(&p2_id, ScoreIncreaseReason::Online);
            let recovered = peer_list.get_peer(&p2_id).unwrap();
            assert_eq!(
                recovered.reputation_score.get(),
                PeerScore::ACTIVE_THRESHOLD
            );
            assert!(recovered.reputation_score.is_reputable());
            assert!(peer_list.all_known_peers().contains(&p2.address));
        }

        /// Unstaked purgatory peers are evicted once Offline/BogusData crosses
        /// ACTIVE_THRESHOLD, while transient NetworkError signals neither
        /// decrement reputation nor trigger eviction.
        #[test]
        fn purgatory_scoring_eviction_and_network_error_immunity() {
            let peer_list = default_peer_list();

            // 1. Offline (-3) × 14: 50 -> 8 (< 10) evicts from purgatory & known peers.
            let (_, off_id, off_peer) = create_test_peer(1);
            peer_list.add_or_update_peer(off_peer.clone(), false);
            for _ in 0..14 {
                peer_list.decrease_peer_score_by_peer_id(
                    &off_id,
                    ScoreDecreaseReason::Offline("offline".into()),
                );
            }
            assert!(peer_list.get_peer(&off_id).is_none());
            assert!(!peer_list.all_known_peers().contains(&off_peer.address));

            // 2. BogusData (-5) × 8 leaves score=10 (still active); 9th evicts.
            let (_, bogus_id, bogus_peer) = create_test_peer(2);
            peer_list.add_or_update_peer(bogus_peer, false);
            for _ in 0..8 {
                peer_list.decrease_peer_score_by_peer_id(
                    &bogus_id,
                    ScoreDecreaseReason::BogusData("bogus".into()),
                );
            }
            assert_eq!(
                peer_list
                    .get_peer(&bogus_id)
                    .unwrap()
                    .reputation_score
                    .get(),
                PeerScore::ACTIVE_THRESHOLD
            );
            peer_list.decrease_peer_score_by_peer_id(
                &bogus_id,
                ScoreDecreaseReason::BogusData("bogus".into()),
            );
            assert!(peer_list.get_peer(&bogus_id).is_none());

            // 3. Honest-overload regression: 1,000 NetworkErrors leave score & presence intact.
            let (_, net_id, net_peer) = create_test_peer(3);
            peer_list.add_or_update_peer(net_peer, false);
            for _ in 0..1_000 {
                peer_list.decrease_peer_score_by_peer_id(
                    &net_id,
                    ScoreDecreaseReason::NetworkError("transient".into()),
                );
            }
            assert_eq!(
                peer_list
                    .get_peer(&net_id)
                    .expect("purgatory peer must survive network errors")
                    .reputation_score
                    .get(),
                50
            );
        }
    }

    #[test]
    fn test_all_methods_treat_staked_unstaked_peers_equally_except_persistable() {
        let peer_list = default_peer_list();
        let (staked_mining, staked_id, staked) = create_test_peer(1);
        let (unstaked_mining, unstaked_id, unstaked) = create_test_peer(2);
        peer_list.add_or_update_peer(staked.clone(), true);
        peer_list.add_or_update_peer(unstaked.clone(), false);

        // Only staked peer is persistable.
        let persistable = peer_list.persistable_peers();
        assert!(persistable.contains_key(&staked_id));
        assert!(!persistable.contains_key(&unstaked_id));

        // All other read/lookup paths include both staked and unstaked peers.
        let all: HashSet<_> = peer_list.all_peers().iter().map(|(id, _)| *id).collect();
        assert!(all.contains(&staked_id) && all.contains(&unstaked_id));
        assert!(
            peer_list.get_peer(&staked_id).is_some() && peer_list.get_peer(&unstaked_id).is_some()
        );
        assert!(
            peer_list.contains_api_address(&staked.address.api)
                && peer_list.contains_api_address(&unstaked.address.api)
        );
        assert!(
            peer_list
                .peer_by_gossip_address(staked.address.gossip)
                .is_some()
                && peer_list
                    .peer_by_gossip_address(unstaked.address.gossip)
                    .is_some()
        );
        assert!(
            peer_list.peer_by_mining_address(&staked_mining).is_some()
                && peer_list.peer_by_mining_address(&unstaked_mining).is_some()
        );
        assert_eq!(peer_list.peer_count(), 2);

        let top: HashSet<_> = peer_list
            .top_active_peers(None, None)
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(top, HashSet::from([staked_id, unstaked_id]));

        {
            let mut inner = peer_list.0.write().unwrap();
            inner
                .trusted_peers_api_to_gossip_addresses
                .insert(staked.address.api, staked.address.gossip);
            inner
                .trusted_peers_api_to_gossip_addresses
                .insert(unstaked.address.api, unstaked.address.gossip);
        }
        let trusted: HashSet<_> = peer_list
            .all_trusted_peers()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert_eq!(trusted, HashSet::from([staked_id, unstaked_id]));
        let trusted_addrs = peer_list.trusted_peer_api_to_gossip_addresses();
        assert!(
            trusted_addrs.contains_key(&staked.address.api)
                && trusted_addrs.contains_key(&unstaked.address.api)
        );
        assert!(peer_list.is_a_trusted_peer(staked_mining, staked.address.gossip.ip()));
        assert!(peer_list.is_a_trusted_peer(unstaked_mining, unstaked.address.gossip.ip()));

        let known = peer_list.all_known_peers();
        assert!(known.contains(&staked.address) && known.contains(&unstaked.address));

        // Inactive peers include both staked and unstaked low-score peers.
        let (_, inact_staked_id, mut inact_staked) = create_test_peer(3);
        let (_, inact_unstaked_id, mut inact_unstaked) = create_test_peer(4);
        inact_staked.reputation_score = PeerScore::new(PeerScore::ACTIVE_THRESHOLD - 1);
        inact_unstaked.reputation_score = PeerScore::new(PeerScore::ACTIVE_THRESHOLD - 1);
        peer_list.add_or_update_peer(inact_staked, true);
        peer_list.add_or_update_peer(inact_unstaked, false);
        let inactive: HashSet<_> = peer_list
            .inactive_peers()
            .into_iter()
            .map(|(id, _)| id)
            .collect();
        assert!(inactive.contains(&inact_staked_id) && inactive.contains(&inact_unstaked_id));
    }

    #[test]
    fn protocol_version_and_handshake_metadata_survive_purgatory_and_promotion() {
        let peer_list = default_peer_list();

        // 1. Staked peer V2 visibility across all lookup paths.
        let (mining1, id1, mut p1) = create_test_peer(1);
        p1.protocol_version = ProtocolVersion::V2;
        peer_list.add_or_update_peer(p1.clone(), true);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining1)
                .unwrap()
                .protocol_version,
            ProtocolVersion::V2
        );
        assert_eq!(
            peer_list
                .peer_by_gossip_address(p1.address.gossip)
                .unwrap()
                .protocol_version,
            ProtocolVersion::V2
        );
        assert_eq!(
            peer_list
                .peer_by_api_address(p1.address.api)
                .unwrap()
                .protocol_version,
            ProtocolVersion::V2
        );
        assert_eq!(
            peer_list
                .all_peers_sorted_by_score()
                .iter()
                .find(|(pid, _)| pid == &id1)
                .unwrap()
                .1
                .protocol_version,
            ProtocolVersion::V2
        );

        // 2. Unstaked peer refresh in purgatory preserves V2.
        let (mining2, _, mut p2) = create_test_peer(2);
        p2.protocol_version = ProtocolVersion::V2;
        peer_list.add_or_update_peer(p2.clone(), false);
        p2.last_seen += HANDSHAKE_COOLDOWN + 1;
        peer_list.add_or_update_peer(p2, false);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining2)
                .unwrap()
                .protocol_version,
            ProtocolVersion::V2
        );

        // 3. Promotion from purgatory preserves V2, updates software_version,
        //    consensus_config_hash, and mining_address, and moves to persistent.
        let (_, promo_id, mut promo) = create_test_peer(3);
        promo.protocol_version = ProtocolVersion::V2;
        promo.software_version = Some("4.0.5+irys-rs".parse().unwrap());
        promo.consensus_config_hash = None;
        peer_list.add_or_update_peer(promo.clone(), false);

        promo.last_seen += HANDSHAKE_COOLDOWN + 1;
        promo.software_version = Some("4.0.6+irys-rs".parse().unwrap());
        promo.consensus_config_hash = Some(H256::from([7; 32]));
        let new_mining = IrysAddress::from([9_u8; 20]);
        promo.mining_address = new_mining;
        peer_list.add_or_update_peer(promo, true);

        let stored = peer_list.peer_by_id(&promo_id).unwrap();
        assert_eq!(stored.mining_address, new_mining);
        assert_eq!(mining_lookup(&peer_list, new_mining), Some(promo_id));
        assert_eq!(stored.protocol_version, ProtocolVersion::V2);
        assert_eq!(stored.software_version_string(), "4.0.6+irys-rs");
        assert_eq!(stored.consensus_config_hash, Some(H256::from([7; 32])));
        assert!(peer_list.persistable_peers().contains_key(&promo_id));
    }

    #[tokio::test]
    async fn wait_for_active_peers_fast_path_events_timeouts_and_recount() {
        // 1. Timeout with 0 peers.
        let empty = default_peer_list();
        assert_eq!(
            empty
                .wait_for_active_peers(1, Duration::from_millis(80))
                .await,
            0
        );

        // 2. Event-driven satisfaction counting both unstaked and staked peers,
        //    followed by immediate fast-path return.
        let peer_list = default_peer_list();
        let waiter = peer_list.clone();
        let handle = tokio::spawn(async move {
            waiter
                .wait_for_active_peers(2, Duration::from_secs(2))
                .await
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (addr_a, _, peer_a) = create_test_peer(1);
        peer_list.add_or_update_peer(peer_a, false); // unstaked counts as active
        tokio::time::sleep(Duration::from_millis(30)).await;
        let (_, _, peer_b) = create_test_peer(2);
        peer_list.add_or_update_peer(peer_b, true); // staked
        assert!(handle.await.expect("waiter task") >= 2);

        let start = std::time::Instant::now();
        let fast = peer_list
            .wait_for_active_peers(2, Duration::from_secs(5))
            .await;
        assert!(fast >= 2);
        assert!(start.elapsed() < Duration::from_millis(100));

        // 3. Partial timeout + recount when peer A goes offline mid-wait.
        let waiter = peer_list.clone();
        let started = std::time::Instant::now();
        let handle = tokio::spawn(async move {
            waiter
                .wait_for_active_peers(3, Duration::from_millis(180))
                .await
        });
        tokio::time::sleep(Duration::from_millis(40)).await;
        peer_list.set_is_online(&addr_a, false);
        let remaining = handle.await.expect("recount waiter");
        assert_eq!(remaining, 1, "BecameInactive must drop peer A from count");
        assert!(started.elapsed() >= Duration::from_millis(170));
    }

    /// Mining-key updates on persistent & purgatory rows, demotion on unstaked
    /// key change (and cancellation upon later staking), and same-key socket moves.
    #[test]
    fn mining_key_changes_and_socket_moves_preserve_persistence_rules() {
        let peer_list = default_peer_list();

        // 1. Staked mining-key change keeps row persistent and updates lookup.
        let (old_m1, id1, p1) = create_test_peer(1);
        peer_list.add_or_update_peer(p1.clone(), true);
        let new_m1 = IrysAddress::from([9_u8; 20]);
        let mut p1_upd = p1;
        p1_upd.mining_address = new_m1;
        peer_list.add_or_update_peer(p1_upd, true);
        assert_eq!(peer_list.peer_by_id(&id1).unwrap().mining_address, new_m1);
        assert_eq!(mining_lookup(&peer_list, new_m1), Some(id1));
        assert!(peer_list.peer_by_mining_address(&old_m1).is_none());
        assert_eq!(
            peer_list
                .persistable_peers()
                .get(&id1)
                .map(|p| p.mining_address),
            Some(new_m1)
        );

        // 2. Unstaked mining-key change on a persistent row demotes it to purgatory
        //    and stages a DB removal; staking the new key restores persistence and
        //    cancels the staged delete.
        let (old_m2, id2, p2) = create_test_peer(2);
        peer_list.add_or_update_peer(p2.clone(), true);
        let unstaked_m2 = IrysAddress::from([8_u8; 20]);
        let mut p2_upd = p2;
        p2_upd.mining_address = unstaked_m2;
        peer_list.add_or_update_peer(p2_upd.clone(), false);
        assert_eq!(
            peer_list.peer_by_id(&id2).unwrap().mining_address,
            unstaked_m2
        );
        assert!(peer_list.temporary_peers().contains(&id2));
        assert!(!peer_list.persistable_peers().contains_key(&id2));
        assert!(
            peer_list
                .persistable_peers()
                .values()
                .all(|p| p.mining_address != unstaked_m2)
        );
        assert!(peer_list.peer_by_mining_address(&old_m2).is_none());
        assert_eq!(mining_lookup(&peer_list, unstaked_m2), Some(id2));
        assert!(peer_list.read().pending_db_removals.contains(&id2));

        peer_list.add_or_update_peer(p2_upd, true);
        assert!(!peer_list.temporary_peers().contains(&id2));
        assert_eq!(
            peer_list
                .persistable_peers()
                .get(&id2)
                .map(|p| p.mining_address),
            Some(unstaked_m2)
        );
        assert!(!peer_list.read().pending_db_removals.contains(&id2));

        // 3. Same mining key + socket move stays persistent even with is_staked=false.
        let (m3, id3, p3) = create_test_peer(3);
        let old_api3 = p3.address.api;
        peer_list.add_or_update_peer(p3.clone(), true);
        let mut p3_moved = p3;
        p3_moved.address.gossip.set_port(18_009);
        p3_moved.address.api.set_port(18_080);
        p3_moved.last_seen = p3_moved.last_seen.saturating_add(HANDSHAKE_COOLDOWN + 1);
        peer_list.add_or_update_peer(p3_moved.clone(), false);
        let stored3 = peer_list.peer_by_id(&id3).unwrap();
        assert_eq!(
            (
                stored3.mining_address,
                stored3.address.gossip.port(),
                stored3.address.api.port()
            ),
            (m3, 18_009, 18_080)
        );
        assert!(peer_list.persistable_peers().contains_key(&id3));
        assert!(!peer_list.temporary_peers().contains(&id3));
        assert!(peer_list.peer_by_api_address(old_api3).is_none());
        assert_eq!(
            peer_list
                .peer_by_api_address(p3_moved.address.api)
                .map(|p| p.peer_id),
            Some(id3)
        );
        assert!(!peer_list.read().pending_db_removals.contains(&id3));

        // 4. Purgatory peer mining-key update stays in purgatory and updates lookup.
        let (old_m4, id4, p4) = create_test_peer(4);
        peer_list.add_or_update_peer(p4.clone(), false);
        let new_m4 = IrysAddress::from([7_u8; 20]);
        let mut p4_upd = p4;
        p4_upd.mining_address = new_m4;
        peer_list.add_or_update_peer(p4_upd, false);
        assert_eq!(peer_list.peer_by_id(&id4).unwrap().mining_address, new_m4);
        assert_eq!(mining_lookup(&peer_list, new_m4), Some(id4));
        assert!(peer_list.peer_by_mining_address(&old_m4).is_none());
        assert!(peer_list.temporary_peers().contains(&id4));
    }

    /// A staked mining-key change updates the persistent row in place and does
    /// not evict the LRU purgatory peer; an unstaked key change still does.
    #[test]
    fn staked_key_change_does_not_evict_a_purgatory_peer() {
        let peer_list = default_peer_list();
        let oldest = filler_unstaked_peer(0);
        let (oldest_id, oldest_mining, oldest_api) =
            (oldest.peer_id, oldest.mining_address, oldest.address.api);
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
            Some(oldest_id)
        );

        let (_, rotating_id, mut rotating) = create_test_peer(1);
        peer_list.add_or_update_peer(rotating.clone(), true);
        let new_mining = IrysAddress::from([9_u8; 20]);
        rotating.mining_address = new_mining;
        peer_list.add_or_update_peer(rotating, true);

        assert!(peer_list.peer_by_id(&oldest_id).is_some());
        assert_eq!(mining_lookup(&peer_list, oldest_mining), Some(oldest_id));
        assert_eq!(
            peer_list.peer_by_api_address(oldest_api).map(|p| p.peer_id),
            Some(oldest_id)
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

        let (_, demoted_id, mut demoted) = create_test_peer(2);
        peer_list.add_or_update_peer(demoted.clone(), true);
        demoted.mining_address = IrysAddress::from([8_u8; 20]);
        peer_list.add_or_update_peer(demoted, false);
        assert!(peer_list.peer_by_id(&oldest_id).is_none());
        assert!(peer_list.temporary_peers().contains(&demoted_id));
    }

    /// Changing a peer's mining address preserves or rebinds a shared lookup
    /// regardless of whether the changing peer owned the lookup or whether the
    /// remaining peer lives in persistent cache or purgatory.
    #[rstest]
    #[case::non_owner_changes_persistent(false, true)]
    #[case::owner_changes_remaining_persistent(true, true)]
    #[case::owner_changes_remaining_purgatory(true, false)]
    fn shared_mining_address_change_preserves_or_rebinds_lookup(
        #[case] change_owner: bool,
        #[case] remaining_is_staked: bool,
    ) {
        let peer_list = default_peer_list();
        let (shared, p1_id, p1) = create_test_peer(1);
        let (_, p2_id, mut p2) = create_test_peer(2);
        p2.mining_address = shared;

        peer_list.add_or_update_peer(p1.clone(), remaining_is_staked);
        peer_list.add_or_update_peer(p2.clone(), true);
        assert_eq!(mining_lookup(&peer_list, shared), Some(p2_id));

        let new_mining = IrysAddress::from([9_u8; 20]);
        let (mut changing, changing_id, remaining_id) = if change_owner {
            (p2, p2_id, p1_id)
        } else {
            (p1, p1_id, p2_id)
        };
        changing.mining_address = new_mining;
        peer_list.add_or_update_peer(changing, true);

        assert_eq!(mining_lookup(&peer_list, shared), Some(remaining_id));
        assert_eq!(mining_lookup(&peer_list, new_mining), Some(changing_id));
    }

    /// Evicting one of two peers sharing a mining address (via purgatory score
    /// eviction or API-address removal) leaves the lookup on the surviving peer.
    #[rstest]
    #[case::score_removes_owner(true, true)]
    #[case::score_removes_non_owner(true, false)]
    #[case::api_removes_owner(false, true)]
    #[case::api_removes_non_owner(false, false)]
    fn eviction_keeps_a_shared_mining_lookup(#[case] via_score: bool, #[case] remove_owner: bool) {
        let peer_list = default_peer_list();
        let (mining, owner_id, mut owner) = create_test_peer(1);
        let (_, other_id, mut other) = create_test_peer(2);
        other.mining_address = mining;
        let near_eviction = PeerScore::new(PeerScore::ACTIVE_THRESHOLD + 2);
        owner.reputation_score = near_eviction;
        other.reputation_score = near_eviction;

        peer_list.add_or_update_peer(other.clone(), false);
        peer_list.add_or_update_peer(owner.clone(), false);
        assert_eq!(mining_lookup(&peer_list, mining), Some(owner_id));

        let (removed, expected_id) = if remove_owner {
            (&owner, other_id)
        } else {
            (&other, owner_id)
        };
        if via_score {
            peer_list.decrease_peer_score_by_peer_id(
                &removed.peer_id,
                ScoreDecreaseReason::Offline("offline".into()),
            );
            assert!(peer_list.peer_by_id(&removed.peer_id).is_none());
        } else {
            assert_eq!(
                peer_list
                    .remove_peer_by_api_address(&removed.address.api)
                    .map(|p| p.peer_id),
                Some(removed.peer_id)
            );
        }
        assert_eq!(mining_lookup(&peer_list, mining), Some(expected_id));
    }

    /// Shared mining-address lookup prefers active peers over newer offline
    /// ones, reselects on activity threshold crossings (score, handshake,
    /// online toggle, or regenerated peer_id), and does not rescan inside the
    /// active band.
    #[test]
    fn shared_mining_lookup_follows_activity_transitions() {
        let below = PeerScore::new(PeerScore::ACTIVE_THRESHOLD - 1);

        // 1. Active wins over newer offline; disconnecting active falls back to offline.
        {
            let pl = default_peer_list();
            let (mining, active_id, mut active) = create_test_peer(1);
            let (_, offline_id, mut offline) = create_test_peer(2);
            let (_, owner_id, mut owner) = create_test_peer(3);
            offline.mining_address = mining;
            owner.mining_address = mining;
            active.last_seen = 1_000;
            offline.last_seen = 2_000;
            offline.is_online = false;
            owner.last_seen = 3_000;
            pl.add_or_update_peer(active, false);
            pl.add_or_update_peer(offline, false);
            pl.add_or_update_peer(owner.clone(), false);
            assert_eq!(mining_lookup(&pl, mining), Some(owner_id));
            pl.remove_peer_by_api_address(&owner.address.api);
            assert_eq!(mining_lookup(&pl, mining), Some(active_id));
            pl.set_is_online_by_peer_id(&active_id, false);
            assert_eq!(mining_lookup(&pl, mining), Some(offline_id));
        }

        // 2. Score drop below active emits BecameInactive and moves lookup to B;
        //    score step staying inside active band does NOT rescan.
        {
            let pl = default_peer_list();
            let (mining, a_id, mut a) = create_test_peer(1);
            let (_, b_id, mut b) = create_test_peer(2);
            b.mining_address = mining;
            a.last_seen = 1_000;
            b.last_seen = 5_000;
            a.reputation_score = PeerScore::new(PeerScore::ACTIVE_THRESHOLD + 5);
            pl.add_or_update_peer(b, true);
            pl.add_or_update_peer(a.clone(), true);
            assert_eq!(mining_lookup(&pl, mining), Some(a_id));

            // Inside active band: SlowResponse (15 -> 14) and handshake (14 -> 14) keep A.
            pl.decrease_peer_score_by_peer_id(&a_id, ScoreDecreaseReason::SlowResponse);
            assert_eq!(mining_lookup(&pl, mining), Some(a_id));
            let mut refreshed = a;
            refreshed.reputation_score = PeerScore::new(PeerScore::ACTIVE_THRESHOLD + 4);
            pl.add_or_update_peer(refreshed, true);
            assert_eq!(mining_lookup(&pl, mining), Some(a_id));

            // Drop below active (14 - 5 = 9 < 10): emits BecameInactive and moves to B.
            let mut events = pl.subscribe_to_peer_events();
            while events.try_recv().is_ok() {}
            pl.decrease_peer_score_by_peer_id(&a_id, ScoreDecreaseReason::BogusData("b".into()));
            assert_eq!(mining_lookup(&pl, mining), Some(b_id));
            match events.try_recv() {
                Ok(PeerEvent::BecameInactive { peer, .. }) => assert_eq!(peer.peer_id, a_id),
                other => panic!("expected BecameInactive for A, got {other:?}"),
            }
        }

        // 3. Score rise above active selects only active peer in both persistent & purgatory.
        for is_staked in [true, false] {
            let pl = default_peer_list();
            let (mining, a_id, mut a) = create_test_peer(1);
            let (_, b_id, mut b) = create_test_peer(2);
            b.mining_address = mining;
            a.last_seen = 3_000;
            b.last_seen = 1_000;
            a.reputation_score = below;
            b.reputation_score = below;
            pl.add_or_update_peer(b, is_staked);
            pl.add_or_update_peer(a, is_staked);
            assert_eq!(mining_lookup(&pl, mining), Some(a_id));
            pl.increase_peer_score_by_peer_id(&b_id, ScoreIncreaseReason::Online);
            if !is_staked {
                assert!(pl.temporary_peers().contains(&b_id));
            }
            assert_eq!(mining_lookup(&pl, mining), Some(b_id));
        }

        // 4. Handshake score drop & rise across active threshold reselect lookup.
        {
            let pl = default_peer_list();
            let (mining, a_id, mut a) = create_test_peer(1);
            let (_, b_id, mut b) = create_test_peer(2);
            b.mining_address = mining;
            pl.add_or_update_peer(b.clone(), true);
            pl.add_or_update_peer(a.clone(), true);
            assert_eq!(mining_lookup(&pl, mining), Some(a_id));

            a.reputation_score = below;
            pl.add_or_update_peer(a.clone(), true);
            assert_eq!(mining_lookup(&pl, mining), Some(b_id));

            b.reputation_score = below;
            pl.add_or_update_peer(b, true);
            a.reputation_score = PeerScore::new(PeerScore::INITIAL);
            pl.add_or_update_peer(a, true);
            assert_eq!(mining_lookup(&pl, mining), Some(a_id));
        }

        // 5. Regenerated peer_id on same socket crossing above active reselects lookup.
        {
            let pl = default_peer_list();
            let (mining, a_id, mut a) = create_test_peer(1);
            let (_, b_id, mut b) = create_test_peer(2);
            b.mining_address = mining;
            a.last_seen = 3_000;
            b.last_seen = 1_000;
            a.reputation_score = below;
            b.reputation_score = below;
            assert_ne!(a.address.gossip, b.address.gossip);
            pl.add_or_update_peer(b.clone(), true);
            pl.add_or_update_peer(a, true);
            assert_eq!(mining_lookup(&pl, mining), Some(a_id));

            let new_id = IrysPeerId::from([0xB7; 20]);
            let gossip = b.address.gossip;
            b.peer_id = new_id;
            b.reputation_score = PeerScore::new(PeerScore::INITIAL);
            b.last_seen = 4_000;
            pl.add_or_update_peer(b, true);
            assert_eq!(
                pl.peer_by_id(&new_id).map(|p| p.address.gossip),
                Some(gossip)
            );
            assert!(pl.peer_by_id(&b_id).is_none());
            assert_eq!(mining_lookup(&pl, mining), Some(new_id));
        }
    }

    /// Offline key rotation (both in-place staked and via stake promotion from
    /// purgatory) never displaces an active lookup owner, but does select the
    /// rotating peer when it is the sole row at the destination key.
    #[rstest]
    #[case::already_staked(true)]
    #[case::promoted_from_purgatory(false)]
    fn offline_key_rotation_respects_active_lookup_and_sole_destination(
        #[case] initially_staked: bool,
    ) {
        // 1. Destination has active peer A: offline B must not displace A.
        {
            let pl = default_peer_list();
            let (mining_m, a_id, a) = create_test_peer(1);
            let (mining_n, b_id, mut b) = create_test_peer(2);
            b.is_online = false;
            pl.add_or_update_peer(a, true);
            pl.add_or_update_peer(b.clone(), initially_staked);
            b.mining_address = mining_m;
            pl.add_or_update_peer(b, true);

            assert!(pl.persistable_peers().contains_key(&b_id));
            assert_eq!(mining_lookup(&pl, mining_m), Some(a_id));
            assert_eq!(mining_lookup(&pl, mining_n), None);
            assert_eq!(
                pl.peer_by_id(&b_id).map(|p| p.mining_address),
                Some(mining_m)
            );
        }

        // 2. Destination has no other peer: offline B is selected.
        {
            let pl = default_peer_list();
            let (mining_n, b_id, mut b) = create_test_peer(2);
            let mining_m = IrysAddress::from([9_u8; 20]);
            b.is_online = false;
            pl.add_or_update_peer(b.clone(), initially_staked);
            b.mining_address = mining_m;
            pl.add_or_update_peer(b, true);

            assert!(pl.persistable_peers().contains_key(&b_id));
            assert_eq!(mining_lookup(&pl, mining_m), Some(b_id));
            assert_eq!(mining_lookup(&pl, mining_n), None);
        }
    }

    /// Purgatory is full and the lookup owner is the LRU peer. Eviction goes
    /// through `unlink_peer_lookups` and must rebind the lookup.
    #[test]
    fn lru_eviction_rebinds_a_shared_mining_lookup() {
        let peer_list = default_peer_list();
        let (mining_addr, owner_id, owner) = create_test_peer(1);
        let (_, remaining_id, mut remaining) = create_test_peer(2);
        remaining.mining_address = mining_addr;

        peer_list.add_or_update_peer(remaining.clone(), false);
        peer_list.add_or_update_peer(owner, false);
        peer_list.add_or_update_peer(remaining, false);
        assert_eq!(mining_lookup(&peer_list, mining_addr), Some(owner_id));

        let fillers = UNSTAKED_PEER_PURGATORY_CAPACITY - 2;
        for index in 0..fillers {
            peer_list.add_or_update_peer(filler_unstaked_peer(index as u16), false);
        }
        assert_eq!(
            peer_list
                .read()
                .unstaked_peer_purgatory
                .peek_lru()
                .map(|(id, _)| *id),
            Some(owner_id)
        );

        peer_list.add_or_update_peer(filler_unstaked_peer(fillers as u16), false);
        assert!(peer_list.peer_by_id(&owner_id).is_none());
        assert_eq!(mining_lookup(&peer_list, mining_addr), Some(remaining_id));
    }

    /// `kept_is_staked` is the cache of the id the handshake names.
    /// `dropped_is_staked` is the cache of the row that already uses that gossip socket.
    #[rstest]
    #[case::both_persistent(true, true)]
    #[case::both_in_purgatory(false, false)]
    #[case::persistent_row_onto_a_purgatory_id(false, true)]
    #[case::purgatory_row_onto_a_persistent_id(true, false)]
    fn peer_id_migration_does_not_overwrite_an_existing_row(
        #[case] kept_is_staked: bool,
        #[case] dropped_is_staked: bool,
    ) {
        let peer_list = default_peer_list();
        let (kept_mining, kept_id, mut kept) = create_test_peer(1);
        let (dropped_mining, dropped_id, mut dropped) = create_test_peer(2);
        kept.last_seen = 1_000;
        dropped.last_seen = 1_000;

        peer_list.add_or_update_peer(kept.clone(), kept_is_staked);
        peer_list.add_or_update_peer(dropped.clone(), dropped_is_staked);

        // Same peer_id + mining_address moving onto another row's gossip socket
        // evicts the stale duplicate row without migrating onto `kept_id`.
        let mut handshake = kept;
        handshake.address.gossip = dropped.address.gossip;
        handshake.last_seen = 2_000;
        peer_list.add_or_update_peer(handshake, kept_is_staked);

        {
            let inner = peer_list.read();
            let in_persistent = inner.persistent_peers_cache.contains_key(&kept_id);
            let in_purgatory = inner.unstaked_peer_purgatory.contains(&kept_id);
            assert!(in_persistent ^ in_purgatory);
            assert_eq!(in_persistent, kept_is_staked);
            assert!(
                !inner.persistent_peers_cache.contains_key(&dropped_id)
                    && !inner.unstaked_peer_purgatory.contains(&dropped_id)
            );
        }

        assert!(peer_list.peer_by_mining_address(&dropped_mining).is_none());
        assert_eq!(mining_lookup(&peer_list, kept_mining), Some(kept_id));
        assert_eq!(
            peer_list.peer_by_id(&kept_id).map(|p| p.mining_address),
            Some(kept_mining)
        );
        assert_eq!(
            peer_list.peer_by_id(&kept_id).map(|p| p.address.gossip),
            Some(dropped.address.gossip)
        );
        assert!(peer_list.peer_by_id(&dropped_id).is_none());

        let pending = peer_list.take_pending_db_removals();
        assert!(pending.contains(&dropped_id));
        assert!(!pending.contains(&kept_id));
    }

    #[test]
    fn pending_handshake_observations_apply_on_insert_and_survive_unowned_eviction() {
        let peer_list = default_peer_list();

        // 1. Observation before insert does not invent a peer; applies on insert.
        let (_, id1, p1) = create_test_peer(1);
        peer_list.observe_handshake(
            p1.address.api,
            Some("4.0.6+irys-rs.6cbc03b".parse().unwrap()),
            Some(H256::from([9; 32])),
        );
        assert!(peer_list.peer_by_id(&id1).is_none());
        peer_list.add_or_update_peer(p1, true);
        let stored = peer_list.peer_by_id(&id1).unwrap();
        assert_eq!(stored.software_version_string(), "4.0.6+irys-rs.6cbc03b");
        assert_eq!(stored.consensus_config_hash, Some(H256::from([9; 32])));

        // 2. Evicting a stale peer that no longer owns its API lookup must not
        //    discard a pending handshake observation for the next peer on that API.
        let (_, stale_id, mut stale) = create_test_peer(2);
        let (_, _, mut api_owner) = create_test_peer(3);
        let (_, next_id, mut next) = create_test_peer(4);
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

    #[test]
    fn not_gossiping_starts_empty_and_is_not_persisted() {
        let peer_list = default_peer_list();
        let (_, peer_id, peer) = create_test_peer(1);
        assert!(!peer_list.is_not_gossiping(&peer_id));

        peer_list.add_or_update_peer(peer, true);
        peer_list.mark_not_gossiping(&peer_id);
        assert!(peer_list.is_not_gossiping(&peer_id));

        let stored: Vec<_> = peer_list.persistable_peers().into_values().collect();
        let reloaded = list_from_loaded_peers(stored);
        assert!(reloaded.peer_by_id(&peer_id).is_some());
        assert!(!reloaded.is_not_gossiping(&peer_id));
    }

    /// V1->V2 identity migration, peer_id regeneration updating inner field &
    /// all indices, duplicate DB load collapsing, API port update, and
    /// returning persistent peer cancelling staged DB deletion.
    #[test]
    fn v1_v2_identity_migration_duplicate_load_and_returning_peer() {
        // 1. Regenerated peer_id on same socket re-keys entry and updates inner peer_id.
        {
            let pl = default_peer_list();
            let (mining, old_id, peer) = create_test_peer(1);
            let addr = peer.address;
            pl.add_or_update_peer(peer.clone(), true);
            let new_id = IrysPeerId::from([99_u8; 20]);
            let mut updated = peer;
            updated.peer_id = new_id;
            pl.add_or_update_peer(updated, true);

            let stored = pl.peer_by_id(&new_id).expect("reachable by new peer_id");
            assert!(pl.peer_by_id(&old_id).is_none());
            assert_eq!((stored.peer_id, stored.mining_address), (new_id, mining));
            let inner = pl.read();
            assert_eq!(inner.miner_addr_to_peer_id_map.get(&mining), Some(&new_id));
            assert_eq!(
                inner.gossip_addr_to_peer_id_map.get(&addr.gossip.ip()),
                Some(&new_id)
            );
            assert_eq!(inner.api_addr_to_peer_id_map.get(&addr.api), Some(&new_id));
        }

        // 2. DB load collapses V1 + V2 rows for same gossip socket and stages V1 delete;
        //    a later V2 handshake keeps a single row.
        {
            let mining = IrysAddress::from([0x4A; 20]);
            let v1_id = IrysPeerId::from(mining);
            let v2_id = IrysPeerId::from([0xB2; 20]);
            let pl = list_from_loaded_peers(vec![
                mainnet_shaped_peer(mining, v1_id, 80, 1_000),
                mainnet_shaped_peer(mining, v2_id, 8080, 2_000),
            ]);
            assert_eq!(pl.peer_count(), 1);
            assert_eq!(advertised_api_ports(&pl), vec![8080]);
            assert!(pl.peer_by_id(&v1_id).is_none());
            assert_eq!(
                pl.peer_by_id(&v2_id).map(|p| p.address.api.port()),
                Some(8080)
            );
            assert_eq!(pl.take_pending_db_removals(), HashSet::from([v1_id]));

            pl.add_or_update_peer(mainnet_shaped_peer(mining, v2_id, 8080, 3_000), true);
            assert_eq!((pl.peer_count(), pl.all_peers().iter().count()), (1, 1));
        }

        // 3. Handshake API port update and V1 -> V2 live migration.
        {
            let pl = default_peer_list();
            let mining = IrysAddress::from([0x11; 20]);
            let v1_id = IrysPeerId::from(mining);
            let v2_id = IrysPeerId::from([0x44; 20]);
            pl.add_or_update_peer(mainnet_shaped_peer(mining, v1_id, 80, 1_000), true);
            pl.add_or_update_peer(mainnet_shaped_peer(mining, v1_id, 8080, 1_500), true);
            assert_eq!(
                (pl.peer_count(), advertised_api_ports(&pl)),
                (1, vec![8080])
            );
            assert_eq!(pl.peer_by_id(&v1_id).unwrap().address.gossip.port(), 9009);

            pl.add_or_update_peer(mainnet_shaped_peer(mining, v2_id, 8081, 2_000), true);
            assert_eq!(
                (pl.peer_count(), advertised_api_ports(&pl)),
                (1, vec![8081])
            );
            assert!(pl.peer_by_id(&v1_id).is_none());
            assert_eq!(mining_lookup(&pl, mining), Some(v2_id));
            assert!(pl.take_pending_db_removals().contains(&v1_id));
        }

        // 4. A persistent peer evicted by socket collision that returns before
        //    flush cancels its staged DB deletion.
        {
            let pl = default_peer_list();
            let (_, returning_id, mut returning) = create_test_peer(1);
            let (_, other_id, mut other) = create_test_peer(2);
            pl.add_or_update_peer(returning.clone(), true);
            pl.add_or_update_peer(other.clone(), true);

            other.address.gossip = returning.address.gossip;
            pl.add_or_update_peer(other, true);
            assert!(pl.peer_by_id(&returning_id).is_none());

            returning.address.gossip.set_port(7_777);
            pl.add_or_update_peer(returning, true);
            let pending = pl.take_pending_db_removals();
            assert!(!pending.contains(&returning_id) && !pending.contains(&other_id));
        }
    }

    /// Two distinct processes on the same IP (different gossip ports) stay two
    /// rows whether they are distinct miners or observers sharing a mining key.
    #[rstest]
    #[case::two_miners_same_ip(true)]
    #[case::observers_shared_mining_key(false)]
    fn distinct_gossip_ports_on_same_ip_stay_two_rows(#[case] distinct_miners: bool) {
        let peer_list = default_peer_list();
        let key_a = IrysAddress::from([0x01; 20]);
        let key_b = if distinct_miners {
            IrysAddress::from([0x02; 20])
        } else {
            key_a
        };
        let id_a = IrysPeerId::from([0xA1; 20]);
        let id_b = IrysPeerId::from([0xB2; 20]);

        peer_list.add_or_update_peer(
            mainnet_shaped_peer(key_a, id_a, 8080, 1_000),
            distinct_miners,
        );
        let mut other = mainnet_shaped_peer(key_b, id_b, 8081, 1_000);
        other.address.gossip.set_port(9010);
        peer_list.add_or_update_peer(other, distinct_miners);

        assert_eq!(peer_list.peer_count(), 2);
        assert!(peer_list.peer_by_id(&id_a).is_some() && peer_list.peer_by_id(&id_b).is_some());
        assert_eq!(advertised_api_ports(&peer_list), vec![8080, 8081]);
    }

    #[test]
    fn trusted_peer_checks_require_exact_api_and_gossip_pair() {
        let trusted_api: SocketAddr = "157.180.51.67:8080".parse().unwrap();
        let trusted_gossip: SocketAddr = "157.180.51.67:8081".parse().unwrap();
        let attacker_gossip: SocketAddr = "117.55.199.66:15433".parse().unwrap();

        let mut node_config = NodeConfig::testing();
        node_config.trusted_peers = vec![PeerAddress {
            api: trusted_api,
            gossip: trusted_gossip,
            execution: RethPeerInfo::default(),
        }];
        let config = Config::new_with_random_peer_id(node_config);
        let (events, _) = broadcast::channel(100);
        let peer_list =
            PeerList::from_peers(vec![], create_mock_sender(), &config, events).unwrap();

        // Legitimate staked trusted peer with exact (api, gossip) match
        let (trusted_miner, trusted_peer_id, mut trusted_peer) = create_test_peer(10);
        trusted_peer.address.api = trusted_api;
        trusted_peer.address.gossip = trusted_gossip;
        peer_list.add_or_update_peer(trusted_peer, true);

        // Unstaked peer configured in trusted_peers (purgatory) with exact (api, gossip) match
        // MUST still be included in all_trusted_peers (trusted peers don't depend on stake state).
        let unstaked_api: SocketAddr = "157.180.51.68:8080".parse().unwrap();
        let unstaked_gossip: SocketAddr = "157.180.51.68:8081".parse().unwrap();
        {
            let mut inner = peer_list.0.write().unwrap();
            inner
                .trusted_peers_api_to_gossip_addresses
                .insert(unstaked_api, unstaked_gossip);
        }
        let (unstaked_miner, unstaked_peer_id, mut unstaked_peer) = create_test_peer(11);
        unstaked_peer.address.api = unstaked_api;
        unstaked_peer.address.gossip = unstaked_gossip;
        peer_list.add_or_update_peer(unstaked_peer, false);

        // Simulate poisoned entries already sitting in persistent_peers_cache and unstaked_peer_purgatory
        // with a trusted API address but attacker's gossip address.
        let (attacker_miner, attacker_peer_id, mut attacker_peer) = create_test_peer(12);
        attacker_peer.address.api = trusted_api;
        attacker_peer.address.gossip = attacker_gossip;
        let (_attacker2_miner, attacker2_peer_id, mut attacker2_peer) = create_test_peer(13);
        attacker2_peer.address.api = unstaked_api;
        attacker2_peer.address.gossip = attacker_gossip;
        {
            let mut inner = peer_list.0.write().unwrap();
            inner
                .persistent_peers_cache
                .insert(attacker_peer_id, attacker_peer);
            inner
                .miner_addr_to_peer_id_map
                .insert(attacker_miner, attacker_peer_id);
            inner
                .unstaked_peer_purgatory
                .put(attacker2_peer_id, attacker2_peer);
        }

        // is_trusted_peer requires exact (api, gossip) pair
        assert!(peer_list.is_trusted_peer(&trusted_api, &trusted_gossip));
        assert!(!peer_list.is_trusted_peer(&trusted_api, &attacker_gossip));
        assert!(peer_list.has_mismatched_trusted_api(&trusted_api, &attacker_gossip));
        assert!(!peer_list.has_mismatched_trusted_api(&trusted_api, &trusted_gossip));

        // all_trusted_peers includes both staked and unstaked exact-match trusted peers,
        // and excludes spoofed entries from both persistent cache and purgatory.
        let all_trusted = peer_list.all_trusted_peers();
        assert_eq!(all_trusted.len(), 2);
        assert!(all_trusted.iter().any(|(id, _)| *id == trusted_peer_id));
        assert!(all_trusted.iter().any(|(id, _)| *id == unstaked_peer_id));
        assert!(!all_trusted.iter().any(|(id, _)| *id == attacker_peer_id));
        assert!(!all_trusted.iter().any(|(id, _)| *id == attacker2_peer_id));

        // is_a_trusted_peer accepts real trusted peers (staked & unstaked) from their gossip IP and rejects spoofed peer
        assert!(peer_list.is_a_trusted_peer(trusted_miner, trusted_gossip.ip()));
        assert!(peer_list.is_a_trusted_peer(unstaked_miner, unstaked_gossip.ip()));
        assert!(!peer_list.is_a_trusted_peer(trusted_miner, attacker_gossip.ip()));
        assert!(!peer_list.is_a_trusted_peer(attacker_miner, attacker_gossip.ip()));
    }

    #[test]
    fn add_or_update_peer_rejects_self_peer_id_self_api_and_spoofed_trusted_api() {
        let trusted_api: SocketAddr = "157.180.51.67:8080".parse().unwrap();
        let trusted_gossip: SocketAddr = "157.180.51.67:8081".parse().unwrap();

        let mut node_config = NodeConfig::testing();
        node_config.http.public_port = 8080;
        node_config.trusted_peers = vec![PeerAddress {
            api: trusted_api,
            gossip: trusted_gossip,
            execution: RethPeerInfo::default(),
        }];
        let config = Config::new_with_random_peer_id(node_config);
        let self_peer_id = config.peer_id();
        let self_api = config.node_config.peer_address().api;

        let (events, _) = broadcast::channel(100);
        let peer_list =
            PeerList::from_peers(vec![], create_mock_sender(), &config, events).unwrap();

        // 1. Self peer_id hijack attempt
        let (_, _, mut self_id_peer) = create_test_peer(20);
        self_id_peer.peer_id = self_peer_id;
        peer_list.add_or_update_peer(self_id_peer, false);
        assert_eq!(peer_list.peer_count(), 0);
        assert!(peer_list.get_peer(&self_peer_id).is_none());

        // 2. Self API address hijack attempt
        let (_, self_api_peer_id, mut self_api_peer) = create_test_peer(21);
        self_api_peer.address.api = self_api;
        peer_list.add_or_update_peer(self_api_peer, false);
        assert_eq!(peer_list.peer_count(), 0);
        assert!(peer_list.get_peer(&self_api_peer_id).is_none());

        // 3. Spoofed trusted API with mismatched gossip address
        let (_, spoofed_peer_id, mut spoofed_peer) = create_test_peer(22);
        spoofed_peer.address.api = trusted_api;
        spoofed_peer.address.gossip = "117.55.199.66:15433".parse().unwrap();
        peer_list.add_or_update_peer(spoofed_peer, false);
        assert_eq!(peer_list.peer_count(), 0);
        assert!(peer_list.get_peer(&spoofed_peer_id).is_none());
    }

    #[test]
    fn persistent_peer_cannot_be_overwritten_by_different_mining_address() {
        let peer_list = default_peer_list();

        // Legitimate staked peer in persistent_peers_cache
        let (victim_miner, victim_peer_id, victim_peer) = create_test_peer(30);
        let victim_address = victim_peer.address;
        peer_list.add_or_update_peer(victim_peer, true);

        // Attacker first establishes a purgatory entry from its own gossip socket
        let (attacker_miner, attacker_peer_id, attacker_peer) = create_test_peer(31);
        let attacker_address = attacker_peer.address;
        peer_list.add_or_update_peer(attacker_peer, false);

        // Attacker now sends a handshake claiming victim's peer_id with attacker's mining_address
        let mut hijack_attempt = PeerListItem {
            peer_id: victim_peer_id,
            mining_address: attacker_miner,
            address: attacker_address,
            reputation_score: PeerScore::new(PeerScore::MAX),
            is_online: true,
            last_seen: 9_999_999,
            protocol_version: ProtocolVersion::V2,
            ..Default::default()
        };
        peer_list.add_or_update_peer(hijack_attempt.clone(), false);

        // Also test when attacker claims to be staked
        hijack_attempt.last_seen += HANDSHAKE_COOLDOWN + 1;
        peer_list.add_or_update_peer(hijack_attempt, true);

        // Victim's persistent entry and lookup mappings must remain completely intact
        let stored_victim = peer_list.get_peer(&victim_peer_id).unwrap();
        assert_eq!(stored_victim.mining_address, victim_miner);
        assert_eq!(stored_victim.address, victim_address);
        assert_eq!(
            peer_list
                .peer_by_gossip_address(victim_address.gossip)
                .unwrap()
                .peer_id,
            victim_peer_id
        );
        assert_eq!(
            peer_list
                .peer_by_api_address(victim_address.api)
                .unwrap()
                .peer_id,
            victim_peer_id
        );
        // Attacker's purgatory entry must not have been mutated/migrated to victim_peer_id either
        assert_eq!(
            peer_list
                .peer_by_gossip_address(attacker_address.gossip)
                .unwrap()
                .peer_id,
            attacker_peer_id
        );
    }

    #[test]
    fn startup_prunes_poisoned_mdbx_entries_and_stages_db_deletes() {
        use irys_database::{DatabaseProviderTestExt as _, insert_peer_list_item};
        use irys_testing_utils::utils::TempDirBuilder;

        let trusted_api: SocketAddr = "157.180.51.67:8080".parse().unwrap();
        let trusted_gossip: SocketAddr = "157.180.51.67:8081".parse().unwrap();

        let tmp_dir = TempDirBuilder::new()
            .prefix("peer_list_startup_prune")
            .build();
        let db = DatabaseProvider::for_testing(
            &tmp_dir.path().join("db"),
            &tmp_dir.path().join("cache"),
        )
        .unwrap();

        let mut node_config = NodeConfig::testing();
        node_config.http.public_port = 8080;
        node_config.trusted_peers = vec![PeerAddress {
            api: trusted_api,
            gossip: trusted_gossip,
            execution: RethPeerInfo::default(),
        }];
        let config = Config::new_with_random_peer_id(node_config);
        let self_peer_id = config.peer_id();
        let self_api = config.node_config.peer_address().api;

        // 1. Poisoned self-peer_id row (the exact mainnet node-1 / node-4 attack artifact)
        let (_, _, mut poisoned_self_id) = create_test_peer(40);
        poisoned_self_id.peer_id = self_peer_id;
        poisoned_self_id.address.api = trusted_api;
        poisoned_self_id.address.gossip = "117.55.199.66:15433".parse().unwrap();

        // 2. Poisoned row with distinct peer_id but spoofed trusted API + wrong gossip
        let (_, poisoned_trusted_id, mut poisoned_trusted) = create_test_peer(41);
        poisoned_trusted.address.api = trusted_api;
        poisoned_trusted.address.gossip = "117.55.199.67:15433".parse().unwrap();

        // 3. Poisoned row claiming local node's API address
        let (_, poisoned_self_api_id, mut poisoned_self_api) = create_test_peer(42);
        poisoned_self_api.address.api = self_api;

        // 4. Legitimate trusted peer row
        let (_, legitimate_trusted_id, mut legitimate_trusted) = create_test_peer(43);
        legitimate_trusted.address.api = trusted_api;
        legitimate_trusted.address.gossip = trusted_gossip;

        // 5. Legitimate regular peer row
        let (_, legitimate_regular_id, legitimate_regular) = create_test_peer(44);

        let write_tx = db.tx_mut().unwrap();
        insert_peer_list_item(&write_tx, &self_peer_id, &poisoned_self_id).unwrap();
        insert_peer_list_item(&write_tx, &poisoned_trusted_id, &poisoned_trusted).unwrap();
        insert_peer_list_item(&write_tx, &poisoned_self_api_id, &poisoned_self_api).unwrap();
        insert_peer_list_item(&write_tx, &legitimate_trusted_id, &legitimate_trusted).unwrap();
        insert_peer_list_item(&write_tx, &legitimate_regular_id, &legitimate_regular).unwrap();
        write_tx.commit().unwrap();

        let peer_events = broadcast::channel::<PeerEvent>(100).0;
        let peer_list = PeerList::new(&config, &db, create_mock_sender(), peer_events).unwrap();

        // Only the two legitimate peers remain in memory
        assert_eq!(peer_list.peer_count(), 2);
        assert!(peer_list.get_peer(&legitimate_trusted_id).is_some());
        assert!(peer_list.get_peer(&legitimate_regular_id).is_some());
        assert!(peer_list.get_peer(&self_peer_id).is_none());
        assert!(peer_list.get_peer(&poisoned_trusted_id).is_none());
        assert!(peer_list.get_peer(&poisoned_self_api_id).is_none());

        // All three poisoned peer_ids are staged for MDBX deletion on next flush
        let pending_removals = peer_list.take_pending_db_removals();
        assert!(pending_removals.contains(&self_peer_id));
        assert!(pending_removals.contains(&poisoned_trusted_id));
        assert!(pending_removals.contains(&poisoned_self_api_id));
        assert!(!pending_removals.contains(&legitimate_trusted_id));
        assert!(!pending_removals.contains(&legitimate_regular_id));
    }

    #[test]
    fn purgatory_peer_id_protected_from_hijack_and_staked_supersedes_squatter() {
        let trusted_api: SocketAddr = "157.180.51.67:8080".parse().unwrap();
        let trusted_gossip: SocketAddr = "157.180.51.67:8081".parse().unwrap();

        let mut node_config = NodeConfig::testing();
        node_config.trusted_peers = vec![PeerAddress {
            api: trusted_api,
            gossip: trusted_gossip,
            execution: RethPeerInfo::default(),
        }];
        let config = Config::new_with_random_peer_id(node_config);
        let (events, _) = broadcast::channel(100);
        let peer_list =
            PeerList::from_peers(vec![], create_mock_sender(), &config, events).unwrap();

        // 1. Unstaked trusted peer in purgatory cannot be hijacked by unstaked or staked attacker
        let (trusted_miner, trusted_peer_id, mut trusted_peer) = create_test_peer(50);
        trusted_peer.address.api = trusted_api;
        trusted_peer.address.gossip = trusted_gossip;
        peer_list.add_or_update_peer(trusted_peer, false);

        let (_atk_miner, _, mut hijack) = create_test_peer(51);
        hijack.peer_id = trusted_peer_id;
        peer_list.add_or_update_peer(hijack.clone(), false);
        peer_list.add_or_update_peer(hijack, true);

        let stored = peer_list.peer_by_id(&trusted_peer_id).unwrap();
        assert_eq!(stored.mining_address, trusted_miner);
        assert_eq!(stored.address.api, trusted_api);
        assert_eq!(stored.address.gossip, trusted_gossip);

        // 2. Non-trusted unstaked squatter in purgatory CANNOT be overwritten by another unstaked peer,
        //    but CAN be superseded by an authenticated staked peer claiming that peer_id.
        let (squatter_miner, contested_peer_id, squatter) = create_test_peer(52);
        let squatter_api = squatter.address.api;
        peer_list.add_or_update_peer(squatter, false);

        let (_other_unstaked, _, mut other_hijack) = create_test_peer(53);
        other_hijack.peer_id = contested_peer_id;
        peer_list.add_or_update_peer(other_hijack, false);
        assert_eq!(
            peer_list
                .peer_by_id(&contested_peer_id)
                .unwrap()
                .mining_address,
            squatter_miner
        );

        let (real_staked_miner, _, mut real_staked) = create_test_peer(54);
        real_staked.peer_id = contested_peer_id;
        let real_staked_api = real_staked.address.api;
        peer_list.add_or_update_peer(real_staked, true);

        let superseded = peer_list.peer_by_id(&contested_peer_id).unwrap();
        assert_eq!(superseded.mining_address, real_staked_miner);
        assert_eq!(superseded.address.api, real_staked_api);
        assert!(peer_list.peer_by_api_address(squatter_api).is_none());
        assert!(
            peer_list
                .persistable_peers()
                .contains_key(&contested_peer_id)
        );
    }

    #[test]
    fn same_socket_handshake_heals_stale_mining_address_without_clobbering_other_peer() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (events, _) = broadcast::channel(100);
        let peer_list =
            PeerList::from_peers(vec![], create_mock_sender(), &config, events).unwrap();

        // Seed node-2 with miner_2, and node-4 with a stale/corrupted mining_address == miner_2
        let (miner_2, peer_id_2, node_2) = create_test_peer(60);
        let (real_miner_4, peer_id_4, mut stale_node_4) = create_test_peer(61);
        let addr_4 = stale_node_4.address;
        stale_node_4.mining_address = miner_2;

        peer_list.add_or_update_peer(node_2, true);
        {
            let mut inner = peer_list.0.write().unwrap();
            inner.persistent_peers_cache.insert(peer_id_4, stale_node_4);
            inner
                .gossip_addr_to_peer_id_map
                .insert(addr_4.gossip.ip(), peer_id_4);
            inner.api_addr_to_peer_id_map.insert(addr_4.api, peer_id_4);
        }

        // Off-host attacker claiming peer_id_4 with a different address is still rejected
        let (attacker_miner, _, mut attacker) = create_test_peer(62);
        attacker.peer_id = peer_id_4;
        assert!(peer_list.has_mining_address_mismatch(
            &peer_id_4,
            &attacker_miner,
            &attacker.address,
            true,
        ));
        peer_list.add_or_update_peer(attacker, true);
        assert_eq!(
            peer_list.peer_by_id(&peer_id_4).unwrap().mining_address,
            miner_2
        );

        // Real node-4 handshaking from the exact same (api, gossip) socket heals its mining_address
        let (_, _, mut real_node_4) = create_test_peer(61);
        real_node_4.mining_address = real_miner_4;
        assert!(!peer_list.has_mining_address_mismatch(
            &peer_id_4,
            &real_miner_4,
            &real_node_4.address,
            true,
        ));
        peer_list.add_or_update_peer(real_node_4, true);

        let healed = peer_list.peer_by_id(&peer_id_4).unwrap();
        assert_eq!(healed.mining_address, real_miner_4);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&real_miner_4)
                .unwrap()
                .peer_id,
            peer_id_4
        );
        // node-2's miner_2 lookup must remain intact
        assert_eq!(
            peer_list.peer_by_mining_address(&miner_2).unwrap().peer_id,
            peer_id_2
        );
    }

    #[test]
    fn shared_trusted_gossip_address_does_not_block_configured_trusted_peer() {
        let shared_gossip = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 50)), 9001);
        let api_1 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 51)), 8080);
        let api_2 = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 52)), 8080);
        let unconfigured_api = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 99)), 8080);

        let mut node_config = NodeConfig::testing();
        node_config.trusted_peers = vec![
            PeerAddress {
                api: api_1,
                gossip: shared_gossip,
                execution: Default::default(),
            },
            PeerAddress {
                api: api_2,
                gossip: shared_gossip,
                execution: Default::default(),
            },
        ];
        let config = Config::new_with_random_peer_id(node_config);
        let (events, _) = broadcast::channel(100);
        let peer_list =
            PeerList::from_peers(vec![], create_mock_sender(), &config, events).unwrap();

        assert!(!peer_list.has_mismatched_trusted_gossip(&api_1, &shared_gossip));
        assert!(!peer_list.has_mismatched_trusted_gossip(&api_2, &shared_gossip));
        assert!(peer_list.has_mismatched_trusted_gossip(&unconfigured_api, &shared_gossip));

        let (_, peer_id_1, mut trusted_peer_1) = create_test_peer(70);
        trusted_peer_1.address.api = api_1;
        trusted_peer_1.address.gossip = shared_gossip;
        assert!(peer_list.add_or_update_peer(trusted_peer_1, true));
        assert!(peer_list.peer_by_id(&peer_id_1).is_some());

        let (_, spoof_id, mut spoof_peer) = create_test_peer(71);
        spoof_peer.address.api = unconfigured_api;
        spoof_peer.address.gossip = shared_gossip;
        assert!(!peer_list.add_or_update_peer(spoof_peer, true));
        assert!(peer_list.peer_by_id(&spoof_id).is_none());
    }

    #[test]
    fn add_or_update_peer_returns_false_on_mining_address_mismatch_refusal() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (events, _) = broadcast::channel(100);
        let peer_list =
            PeerList::from_peers(vec![], create_mock_sender(), &config, events).unwrap();

        let (orig_miner, peer_id, orig_peer) = create_test_peer(72);
        assert!(peer_list.add_or_update_peer(orig_peer, true));

        let (_, _, mut colliding_peer) = create_test_peer(73);
        colliding_peer.peer_id = peer_id;
        assert!(!peer_list.add_or_update_peer(colliding_peer, true));
        assert_eq!(
            peer_list.peer_by_id(&peer_id).unwrap().mining_address,
            orig_miner
        );
    }
}
