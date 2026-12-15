//! Receiver-side state for chunk announcements: which pushes are inside
//! `handle_chunk` now, which claims a fetch task owns, and the fetch tasks
//! themselves, so gossip shutdown can abort them. Whether this node
//! holds a chunk is a `CachedChunks` lookup done by the caller; this module
//! never asserts possession. The gossip seen-cache records what peers know
//! and is not used to decide whether to fetch.

use crate::wire_types::ChunkAnnouncement;
use dashmap::DashMap;
use dashmap::mapref::entry::Entry;
#[cfg(test)]
use irys_types::DataTreeRoot;
use irys_types::{ChunkKey, ChunkPathHash, IrysPeerId};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::error;

pub(crate) fn announcement_is_possible(announcement: &ChunkAnnouncement, chunk_size: u64) -> bool {
    announcement.data_size != 0
        && chunk_size != 0
        && u64::from(announcement.tx_offset.0) < announcement.data_size.div_ceil(chunk_size)
}

/// Caps and timings. `Default` is the production policy from the design.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkAnnounceLimits {
    pub max_claims: usize,
    pub max_per_peer: usize,
    pub max_sources: usize,
    /// Later announcers kept per claim; one takes the slot of a failed source.
    pub max_backlog: usize,
    pub max_concurrent_fetches: usize,
    pub max_concurrent_serves: usize,
    /// Concurrent chunk announcements allowed onto Actix's blocking pool.
    /// Sized generously because each check reads only the small index row,
    /// while still bounding blocking-pool queueing under bursts.
    pub max_concurrent_announces: usize,
    /// Fixed claim lifetime, including queue residence and local recovery.
    pub claim_ttl: Duration,
    /// Network budget after acquiring an active slot; the HTTP timeout may be shorter.
    pub fetch_timeout: Duration,
    /// Wait after local pressure, with no active slot or body retained.
    pub local_retry_delay: Duration,
    /// Waits before rounds 2 and 3. Round 1 waits `chunk_fetch_delay_ms`.
    pub later_round_delays: [Duration; 2],
    /// One ingest attempt. A timeout is not a cancellation.
    pub ingest_timeout: Duration,
    /// Sleeps between ingest retries on local `Overloaded`.
    pub overload_backoff: [Duration; 3],
    /// Poll interval while a push for the chunk is arriving.
    pub arriving_poll: Duration,
}

impl Default for ChunkAnnounceLimits {
    fn default() -> Self {
        Self {
            max_claims: 10_000,
            max_per_peer: 1_000,
            max_sources: 4,
            max_backlog: 12,
            max_concurrent_fetches: 32,
            max_concurrent_serves: 16,
            max_concurrent_announces: 128,
            claim_ttl: Duration::from_secs(300),
            fetch_timeout: Duration::from_secs(60),
            local_retry_delay: Duration::from_secs(8),
            later_round_delays: [Duration::from_secs(2), Duration::from_secs(8)],
            ingest_timeout: Duration::from_secs(10),
            overload_backoff: [
                Duration::from_millis(250),
                Duration::from_secs(1),
                Duration::from_secs(4),
            ],
            arriving_poll: Duration::from_millis(100),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkGossipStatsSnapshot {
    pub bodies_push: u64,
    pub bodies_fetch: u64,
    pub announcements_received: u64,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AnnounceDecision {
    /// The claim already has a fetch task; the announcer was kept as a
    /// source or in the backlog if there was room and it had budget.
    Joined,
    /// A new claim was created; the caller starts exactly one fetch task.
    StartFetch,
    /// A cap is reached. Answer RateLimited; nothing was allocated.
    OverCapacity,
}

/// Key for one announced chunk and proof.
/// Separate proofs use separate claims, so one response cannot satisfy another claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ClaimKey {
    chunk_key: ChunkKey,
    chunk_path_hash: ChunkPathHash,
}

#[derive(Debug, Default)]
struct Claim {
    /// Asked in order each round; at most `max_sources`.
    sources: Vec<IrysPeerId>,
    /// Later announcers, at most `max_backlog`; the front one takes the slot
    /// of a source that fails.
    backlog: VecDeque<IrysPeerId>,
}

#[derive(Debug)]
pub struct ChunkAnnounceState {
    limits: ChunkAnnounceLimits,
    geometry: irys_types::data_tree::Geometry,
    arriving: DashMap<ChunkKey, usize>,
    claims: DashMap<ClaimKey, Claim>,
    claim_count: AtomicUsize,
    per_peer: DashMap<IrysPeerId, usize>,
    bodies_push: AtomicU64,
    bodies_fetch: AtomicU64,
    announcements_received: AtomicU64,
    /// `broadcast_data` invocations, including skips when broadcast is off.
    broadcasts_attempted: AtomicU64,
    pub(crate) fetch_permits: Arc<Semaphore>,
    pub(crate) serve_permits: Arc<Semaphore>,
    pub(crate) announce_permits: Arc<Semaphore>,
    /// Fetch tasks for live claims. `None` once `stop_fetches` has run.
    fetch_tasks: Mutex<Option<JoinSet<()>>>,
}

impl ChunkAnnounceState {
    pub fn new(geometry: irys_types::data_tree::Geometry) -> Self {
        Self::with_limits(ChunkAnnounceLimits::default(), geometry)
    }

    pub fn with_limits(
        limits: ChunkAnnounceLimits,
        geometry: irys_types::data_tree::Geometry,
    ) -> Self {
        Self {
            limits,
            geometry,
            arriving: DashMap::new(),
            claims: DashMap::new(),
            claim_count: AtomicUsize::new(0),
            per_peer: DashMap::new(),
            bodies_push: AtomicU64::new(0),
            bodies_fetch: AtomicU64::new(0),
            announcements_received: AtomicU64::new(0),
            broadcasts_attempted: AtomicU64::new(0),
            fetch_permits: Arc::new(Semaphore::new(limits.max_concurrent_fetches)),
            serve_permits: Arc::new(Semaphore::new(limits.max_concurrent_serves)),
            announce_permits: Arc::new(Semaphore::new(limits.max_concurrent_announces)),
            fetch_tasks: Mutex::new(Some(JoinSet::new())),
        }
    }

    fn announcement_claim_key(&self, announcement: &ChunkAnnouncement) -> ClaimKey {
        let chunk_key = irys_types::data_tree::chunk_key(
            irys_types::data_tree::data_commitment(
                &self.geometry,
                announcement.data_tree_root,
                announcement.data_size,
            ),
            announcement.tx_offset,
        );
        ClaimKey {
            chunk_key,
            chunk_path_hash: announcement.chunk_path_hash,
        }
    }

    pub(crate) fn limits(&self) -> ChunkAnnounceLimits {
        self.limits
    }

    /// Decide what an announcement does. The caller has already checked
    /// that the chunk is not held.
    pub(crate) fn admit(
        &self,
        announcement: &ChunkAnnouncement,
        announcer: IrysPeerId,
    ) -> AnnounceDecision {
        // Lock order: a `claims` shard, then a `per_peer` shard. `finish`
        // releases the `claims` entry before touching `per_peer`, so the
        // reverse order never occurs.
        match self.claims.entry(self.announcement_claim_key(announcement)) {
            Entry::Occupied(mut entry) => {
                let claim = entry.get_mut();
                let known =
                    claim.sources.contains(&announcer) || claim.backlog.contains(&announcer);
                if known {
                    return AnnounceDecision::Joined;
                }
                if claim.sources.len() >= self.limits.max_sources
                    && claim.backlog.len() >= self.limits.max_backlog
                {
                    crate::metrics::record_chunk_announcement_capacity("claim");
                    return AnnounceDecision::OverCapacity;
                }
                if !self.try_reserve_peer(announcer) {
                    crate::metrics::record_chunk_announcement_capacity("peer");
                    return AnnounceDecision::OverCapacity;
                }
                if claim.sources.len() < self.limits.max_sources {
                    claim.sources.push(announcer);
                } else {
                    claim.backlog.push_back(announcer);
                }
                AnnounceDecision::Joined
            }
            Entry::Vacant(entry) => {
                if !self.try_reserve_claim() {
                    crate::metrics::record_chunk_announcement_capacity("global");
                    return AnnounceDecision::OverCapacity;
                }
                if !self.try_reserve_peer(announcer) {
                    self.claim_count.fetch_sub(1, Ordering::AcqRel);
                    crate::metrics::record_chunk_announcement_capacity("peer");
                    return AnnounceDecision::OverCapacity;
                }
                entry.insert(Claim {
                    sources: vec![announcer],
                    backlog: VecDeque::new(),
                });
                AnnounceDecision::StartFetch
            }
        }
    }

    fn try_reserve_claim(&self) -> bool {
        self.claim_count
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                (count < self.limits.max_claims).then_some(count + 1)
            })
            .is_ok()
    }

    fn try_reserve_peer(&self, peer: IrysPeerId) -> bool {
        let mut count = self.per_peer.entry(peer).or_insert(0);
        if *count >= self.limits.max_per_peer {
            return false;
        }
        *count += 1;
        true
    }

    fn release_peer(&self, peer: &IrysPeerId) {
        if let Entry::Occupied(mut entry) = self.per_peer.entry(*peer) {
            let count = entry.get_mut();
            *count = count.saturating_sub(1);
            if *count == 0 {
                entry.remove();
            }
        }
    }

    /// The claim's active sources, in slot order. Empty once the claim is gone.
    #[cfg(test)]
    pub(crate) fn sources(&self, announcement: &ChunkAnnouncement) -> Vec<IrysPeerId> {
        self.claims
            .get(&self.announcement_claim_key(announcement))
            // clone: the DashMap guard cannot leave this function
            .map(|claim| claim.sources.clone())
            .unwrap_or_default()
    }

    /// The claim's backlog, front first.
    #[cfg(test)]
    pub(crate) fn backlog(&self, announcement: &ChunkAnnouncement) -> Vec<IrysPeerId> {
        self.claims
            .get(&self.announcement_claim_key(announcement))
            .map(|claim| claim.backlog.iter().copied().collect())
            .unwrap_or_default()
    }

    /// The first active source not in `tried`. A source promoted from the
    /// backlog during a round is not in `tried`, so the same round asks it.
    pub(crate) fn next_source(
        &self,
        announcement: &ChunkAnnouncement,
        tried: &[IrysPeerId],
    ) -> Option<IrysPeerId> {
        self.claims
            .get(&self.announcement_claim_key(announcement))?
            .sources
            .iter()
            .find(|source| !tried.contains(source))
            .copied()
    }

    /// `source` had no usable body. The front backlog announcer takes its
    /// slot and `source`'s reservation is released. With an empty backlog
    /// `source` stays, because its failure may be transient.
    pub(crate) fn source_failed(&self, announcement: &ChunkAnnouncement, source: IrysPeerId) {
        let released = {
            let Some(mut claim) = self
                .claims
                .get_mut(&self.announcement_claim_key(announcement))
            else {
                return;
            };
            let Some(position) = claim.sources.iter().position(|slot| *slot == source) else {
                return;
            };
            let Some(next) = claim.backlog.pop_front() else {
                return;
            };
            if let Some(slot) = claim.sources.get_mut(position) {
                *slot = next;
            }
            source
        };
        // The claims guard is dropped above; per_peer is locked only after.
        self.release_peer(&released);
    }

    /// `source` answered `RateLimited`. Rotate it to the back of the backlog
    /// and promote the front backlog announcer into its active slot so a
    /// waiting announcer gets a turn this round, while keeping `source`'s
    /// reservation for later rounds. With an empty backlog `source` stays in
    /// place.
    pub(crate) fn source_rate_limited(&self, announcement: &ChunkAnnouncement, source: IrysPeerId) {
        let Some(mut claim) = self
            .claims
            .get_mut(&self.announcement_claim_key(announcement))
        else {
            return;
        };
        let Some(position) = claim.sources.iter().position(|slot| *slot == source) else {
            return;
        };
        let Some(next) = claim.backlog.pop_front() else {
            return;
        };
        if let Some(slot) = claim.sources.get_mut(position) {
            *slot = next;
        }
        claim.backlog.push_back(source);
    }

    /// Remove a claim and release every reservation it holds.
    pub(crate) fn finish(&self, announcement: &ChunkAnnouncement) {
        let removed = self
            .claims
            .remove(&self.announcement_claim_key(announcement));
        if let Some((_, claim)) = removed {
            self.claim_count.fetch_sub(1, Ordering::AcqRel);
            for peer in claim.sources.iter().chain(claim.backlog.iter()) {
                self.release_peer(peer);
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn claim_count(&self) -> usize {
        self.claim_count.load(Ordering::Acquire)
    }

    pub(crate) fn is_arriving(&self, chunk_key: &ChunkKey) -> bool {
        self.arriving.contains_key(chunk_key)
    }

    /// Count a push as inside `handle_chunk` until the guard drops.
    pub(crate) fn begin_arriving(&self, chunk_key: ChunkKey) -> ArrivingGuard<'_> {
        *self.arriving.entry(chunk_key).or_insert(0) += 1;
        ArrivingGuard {
            state: self,
            chunk_key,
        }
    }

    pub(crate) fn record_push_body(&self) {
        self.bodies_push.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_fetch_body(&self) {
        self.bodies_fetch.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_announcement(&self) {
        self.announcements_received.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn record_broadcast_attempt(&self) {
        self.broadcasts_attempted.fetch_add(1, Ordering::Relaxed);
    }

    pub fn broadcasts_attempted(&self) -> u64 {
        self.broadcasts_attempted.load(Ordering::Relaxed)
    }

    /// Per-node counters. Tests read these; the OTel counters are shared by
    /// every node in one process.
    pub fn stats(&self) -> ChunkGossipStatsSnapshot {
        ChunkGossipStatsSnapshot {
            bodies_push: self.bodies_push.load(Ordering::Relaxed),
            bodies_fetch: self.bodies_fetch.load(Ordering::Relaxed),
            announcements_received: self.announcements_received.load(Ordering::Relaxed),
        }
    }

    /// Run a claim's fetch task, owned so gossip shutdown can abort it.
    /// After `stop_fetches` the task is dropped unpolled, and its
    /// `ClaimGuard` releases the claim `admit` reserved.
    pub(crate) fn spawn_fetch<F>(&self, task: F, runtime: &tokio::runtime::Handle)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let mut guard = self
            .fetch_tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let Some(tasks) = guard.as_mut() else {
            return;
        };
        // A finished task stays in the set until it is joined.
        while let Some(result) = tasks.try_join_next() {
            if let Err(error) = result
                && error.is_panic()
            {
                error!(%error, "chunk fetch task panicked");
            }
        }
        tasks.spawn_on(task, runtime);
    }

    /// Refuse new fetch tasks, then abort the running ones and wait for
    /// each, so every claim they held is released on return.
    pub(crate) async fn stop_fetches(&self) {
        let tasks = self
            .fetch_tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(mut tasks) = tasks {
            tasks.shutdown().await;
        }
    }

    #[cfg(test)]
    pub(crate) fn fetch_task_count(&self) -> usize {
        self.fetch_tasks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .map_or(0, JoinSet::len)
    }
}

pub(crate) struct ArrivingGuard<'a> {
    state: &'a ChunkAnnounceState,
    chunk_key: ChunkKey,
}

impl Drop for ArrivingGuard<'_> {
    fn drop(&mut self) {
        if let Entry::Occupied(mut entry) = self.state.arriving.entry(self.chunk_key) {
            let count = entry.get_mut();
            *count = count.saturating_sub(1);
            if *count == 0 {
                entry.remove();
            }
        }
    }
}

/// Owned by a fetch task. Releases the claim on every exit, including
/// panic and cancellation by the task's deadline.
pub(crate) struct ClaimGuard {
    state: Arc<ChunkAnnounceState>,
    announcement: ChunkAnnouncement,
    deadline: tokio::time::Instant,
}

impl ClaimGuard {
    pub(crate) fn new(state: Arc<ChunkAnnounceState>, announcement: ChunkAnnouncement) -> Self {
        Self {
            deadline: tokio::time::Instant::now() + state.limits.claim_ttl,
            state,
            announcement,
        }
    }

    pub(crate) fn announcement(&self) -> &ChunkAnnouncement {
        &self.announcement
    }

    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.deadline
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        self.state.finish(&self.announcement);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_types::{H256, IrysAddress, TxChunkOffset};

    fn claim(data_tree_root: H256, tx_offset: u32) -> ChunkAnnouncement {
        ChunkAnnouncement {
            data_tree_root: DataTreeRoot(data_tree_root),
            data_size: 64,
            tx_offset: TxChunkOffset::from(tx_offset),
            chunk_path_hash: H256::repeat_byte(0xAA),
        }
    }

    fn peer(byte: u8) -> IrysPeerId {
        IrysPeerId::from(IrysAddress::repeat_byte(byte))
    }

    #[test]
    fn impossible_announcements_are_rejected() {
        let mut announcement = claim(H256::random(), 0);
        announcement.data_size = 0;
        assert!(!announcement_is_possible(&announcement, 32));

        announcement.data_size = 32;
        announcement.tx_offset = TxChunkOffset::from(1);
        assert!(!announcement_is_possible(&announcement, 32));

        announcement.tx_offset = TxChunkOffset::from(0);
        assert!(announcement_is_possible(&announcement, 32));
    }

    fn limits(max_claims: usize, max_per_peer: usize, max_sources: usize) -> ChunkAnnounceLimits {
        ChunkAnnounceLimits {
            max_claims,
            max_per_peer,
            max_sources,
            ..ChunkAnnounceLimits::default()
        }
    }

    fn state_with_limits(limits: ChunkAnnounceLimits) -> ChunkAnnounceState {
        ChunkAnnounceState::with_limits(limits, irys_types::data_tree::Geometry::TESTING)
    }

    fn state() -> ChunkAnnounceState {
        ChunkAnnounceState::new(irys_types::data_tree::Geometry::TESTING)
    }

    #[test]
    fn first_announcement_starts_fetch_and_later_ones_join() {
        let state = state_with_limits(limits(10, 10, 2));
        let announcement = claim(H256::random(), 0);
        assert_eq!(
            state.admit(&announcement, peer(1)),
            AnnounceDecision::StartFetch
        );
        assert_eq!(
            state.admit(&announcement, peer(2)),
            AnnounceDecision::Joined
        );
        assert_eq!(
            state.admit(&announcement, peer(3)),
            AnnounceDecision::Joined
        );
        assert_eq!(
            state.admit(&announcement, peer(1)),
            AnnounceDecision::Joined
        );
        assert_eq!(
            state.sources(&announcement),
            vec![peer(1), peer(2)],
            "deduplicated, capped at 2"
        );
        assert_eq!(
            state.backlog(&announcement),
            vec![peer(3)],
            "the third announcer waits in the backlog"
        );
    }

    #[test]
    fn full_claim_rejects_an_announcer_it_cannot_retain() {
        let state = state();
        let announcement = claim(H256::random(), 0);
        assert_eq!(
            state.admit(&announcement, peer(1)),
            AnnounceDecision::StartFetch
        );
        for byte in 2..=16 {
            assert_eq!(
                state.admit(&announcement, peer(byte)),
                AnnounceDecision::Joined
            );
        }
        assert_eq!(
            state.admit(&announcement, peer(17)),
            AnnounceDecision::OverCapacity
        );
        assert_eq!(state.sources(&announcement).len(), 4);
        assert_eq!(
            state.backlog(&announcement).len(),
            12,
            "only retained announcers join the claim"
        );
    }

    #[test]
    fn path_hashes_for_one_chunk_key_have_independent_claim_capacity() {
        let state = state_with_limits(ChunkAnnounceLimits {
            max_backlog: 1,
            ..limits(10, 10, 1)
        });
        let first = claim(H256::random(), 0);
        let second = ChunkAnnouncement {
            chunk_path_hash: H256::repeat_byte(0xBB),
            ..first
        };

        for byte in 1..=3 {
            state.admit(&first, peer(byte));
        }
        assert_eq!(state.sources(&first), vec![peer(1)]);
        assert_eq!(state.backlog(&first), vec![peer(2)]);

        assert_eq!(state.admit(&second, peer(4)), AnnounceDecision::StartFetch);
        assert_eq!(state.admit(&second, peer(5)), AnnounceDecision::Joined);
        assert_eq!(state.sources(&second), vec![peer(4)]);
        assert_eq!(state.backlog(&second), vec![peer(5)]);
        assert_eq!(state.claim_count(), 2);
    }

    #[test]
    fn a_failed_source_is_replaced_from_the_backlog() {
        let state = state_with_limits(ChunkAnnounceLimits {
            max_backlog: 2,
            ..limits(10, 1, 1)
        });
        let announcement = claim(H256::random(), 0);
        assert_eq!(
            state.admit(&announcement, peer(1)),
            AnnounceDecision::StartFetch
        );
        assert_eq!(
            state.admit(&announcement, peer(2)),
            AnnounceDecision::Joined
        );
        assert_eq!(state.next_source(&announcement, &[]), Some(peer(1)));
        state.source_failed(&announcement, peer(1));
        assert_eq!(state.sources(&announcement), vec![peer(2)]);
        assert!(state.backlog(&announcement).is_empty());
        assert_eq!(
            state.next_source(&announcement, &[peer(1)]),
            Some(peer(2)),
            "promoted source is tried in the same round"
        );
        // max_per_peer is 1, so this succeeds only if peer 1's reservation was released.
        assert_eq!(
            state.admit(&claim(H256::random(), 0), peer(1)),
            AnnounceDecision::StartFetch
        );
    }

    #[test]
    fn a_failed_source_stays_when_the_backlog_is_empty() {
        let state = state_with_limits(limits(10, 10, 2));
        let announcement = claim(H256::random(), 0);
        state.admit(&announcement, peer(1));
        state.source_failed(&announcement, peer(1));
        assert_eq!(
            state.sources(&announcement),
            vec![peer(1)],
            "kept for the next round"
        );
        assert_eq!(
            state.next_source(&announcement, &[peer(1)]),
            None,
            "already tried this round"
        );
    }

    #[test]
    fn a_rate_limited_source_rotates_to_backlog_and_keeps_reservation() {
        let state = state_with_limits(ChunkAnnounceLimits {
            max_backlog: 2,
            ..limits(10, 1, 1)
        });
        let announcement = claim(H256::random(), 0);
        assert_eq!(
            state.admit(&announcement, peer(1)),
            AnnounceDecision::StartFetch
        );
        assert_eq!(
            state.admit(&announcement, peer(2)),
            AnnounceDecision::Joined
        );
        assert_eq!(
            state.admit(&announcement, peer(3)),
            AnnounceDecision::Joined
        );
        assert_eq!(state.sources(&announcement), vec![peer(1)]);
        assert_eq!(state.backlog(&announcement), vec![peer(2), peer(3)]);

        state.source_rate_limited(&announcement, peer(1));
        assert_eq!(state.sources(&announcement), vec![peer(2)]);
        assert_eq!(state.backlog(&announcement), vec![peer(3), peer(1)]);
        assert_eq!(
            state.next_source(&announcement, &[peer(1)]),
            Some(peer(2)),
            "promoted backlog announcer is tried in the same round"
        );
        // max_per_peer is 1: peer 1 still holds its reservation on this claim.
        assert_eq!(
            state.admit(&claim(H256::random(), 0), peer(1)),
            AnnounceDecision::OverCapacity
        );

        // Rotating through every peer terminates the round once all are in `tried`.
        state.source_rate_limited(&announcement, peer(2));
        assert_eq!(
            state.next_source(&announcement, &[peer(1), peer(2)]),
            Some(peer(3))
        );
        state.source_rate_limited(&announcement, peer(3));
        assert_eq!(state.sources(&announcement), vec![peer(1)]);
        assert_eq!(
            state.next_source(&announcement, &[peer(1), peer(2), peer(3)]),
            None,
            "already-tried peer is not re-asked in the same round"
        );
        // Next round (`tried` empty) asks peer 1 again.
        assert_eq!(state.next_source(&announcement, &[]), Some(peer(1)));

        // With an empty backlog, `source_rate_limited` keeps the source in place.
        let solo_claim = claim(H256::random(), 0);
        let solo_state = state_with_limits(limits(10, 10, 1));
        solo_state.admit(&solo_claim, peer(9));
        solo_state.source_rate_limited(&solo_claim, peer(9));
        assert_eq!(solo_state.sources(&solo_claim), vec![peer(9)]);
        assert!(solo_state.backlog(&solo_claim).is_empty());
    }

    #[test]
    fn finish_releases_backlog_reservations() {
        let state = state_with_limits(limits(10, 1, 1));
        let announcement = claim(H256::random(), 0);
        state.admit(&announcement, peer(1));
        state.admit(&announcement, peer(2));
        state.finish(&announcement);
        assert_eq!(
            state.admit(&claim(H256::random(), 0), peer(2)),
            AnnounceDecision::StartFetch
        );
    }

    #[test]
    fn conflicting_identity_for_one_root_is_a_separate_claim() {
        let state = state_with_limits(limits(10, 10, 4));
        let root = H256::random();
        let wrong = claim(root, 7);
        let right = claim(root, 0);
        assert_eq!(state.admit(&wrong, peer(1)), AnnounceDecision::StartFetch);
        assert_eq!(state.admit(&right, peer(2)), AnnounceDecision::StartFetch);
        assert_eq!(state.sources(&wrong), vec![peer(1)]);
        assert_eq!(state.sources(&right), vec![peer(2)]);
        assert_eq!(state.claim_count(), 2);
    }

    #[test]
    fn different_sizes_of_one_root_are_separate_claims() {
        let state = state_with_limits(limits(10, 10, 4));
        let small = claim(H256::random(), 0);
        let large = ChunkAnnouncement {
            data_size: 96,
            ..small
        };

        assert_eq!(state.admit(&small, peer(1)), AnnounceDecision::StartFetch);
        assert_eq!(state.admit(&large, peer(2)), AnnounceDecision::StartFetch);
        assert_eq!(state.sources(&small), vec![peer(1)]);
        assert_eq!(state.sources(&large), vec![peer(2)]);
        assert_eq!(state.claim_count(), 2);
    }

    #[test]
    fn caps_reject_without_allocating() {
        let state = state_with_limits(limits(1, 10, 4));
        assert_eq!(
            state.admit(&claim(H256::random(), 0), peer(1)),
            AnnounceDecision::StartFetch
        );
        let over = claim(H256::random(), 0);
        assert_eq!(state.admit(&over, peer(2)), AnnounceDecision::OverCapacity);
        assert_eq!(state.claim_count(), 1);
        assert!(state.sources(&over).is_empty());

        let state = state_with_limits(limits(10, 1, 4));
        assert_eq!(
            state.admit(&claim(H256::random(), 0), peer(1)),
            AnnounceDecision::StartFetch
        );
        assert_eq!(
            state.admit(&claim(H256::random(), 0), peer(1)),
            AnnounceDecision::OverCapacity
        );
        assert_eq!(
            state.admit(&claim(H256::random(), 0), peer(2)),
            AnnounceDecision::StartFetch
        );
        assert_eq!(state.claim_count(), 2);
    }

    #[test]
    fn finish_releases_the_claim_and_its_reservations() {
        let state = state_with_limits(limits(1, 1, 4));
        let announcement = claim(H256::random(), 0);
        assert_eq!(
            state.admit(&announcement, peer(1)),
            AnnounceDecision::StartFetch
        );
        state.finish(&announcement);
        assert_eq!(state.claim_count(), 0);
        assert!(state.sources(&announcement).is_empty());
        assert_eq!(
            state.admit(&claim(H256::random(), 0), peer(1)),
            AnnounceDecision::StartFetch
        );
    }

    #[test]
    fn claim_guard_finishes_on_drop() {
        let state = std::sync::Arc::new(state_with_limits(limits(1, 1, 4)));
        let announcement = claim(H256::random(), 0);
        assert_eq!(
            state.admit(&announcement, peer(1)),
            AnnounceDecision::StartFetch
        );
        drop(ClaimGuard::new(std::sync::Arc::clone(&state), announcement));
        assert_eq!(state.claim_count(), 0);
    }

    #[test]
    fn arriving_is_reference_counted() {
        let state = state();
        let chunk_key = ChunkKey(H256::random());
        let first = state.begin_arriving(chunk_key);
        let second = state.begin_arriving(chunk_key);
        drop(first);
        assert!(
            state.is_arriving(&chunk_key),
            "one push still inside handle_chunk"
        );
        drop(second);
        assert!(!state.is_arriving(&chunk_key));
    }

    #[test]
    fn stats_snapshot_counts() {
        let state = state();
        state.record_push_body();
        state.record_fetch_body();
        state.record_fetch_body();
        state.record_announcement();
        assert_eq!(
            state.stats(),
            ChunkGossipStatsSnapshot {
                bodies_push: 1,
                bodies_fetch: 2,
                announcements_received: 1
            }
        );
    }

    /// Sets its flag when dropped, so a test can tell that a task's future
    /// was dropped.
    struct DropFlag(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn spawn_fetch_reaps_finished_tasks() {
        let state = state();
        let runtime = tokio::runtime::Handle::current();
        let finished = Arc::new(AtomicUsize::new(0));
        for _ in 0..3 {
            let finished = Arc::clone(&finished);
            state.spawn_fetch(
                async move {
                    finished.fetch_add(1, Ordering::SeqCst);
                },
                &runtime,
            );
        }
        while finished.load(Ordering::SeqCst) < 3 {
            tokio::task::yield_now().await;
        }

        state.spawn_fetch(std::future::pending(), &runtime);

        assert_eq!(state.fetch_task_count(), 1, "only the live task remains");
        state.stop_fetches().await;
    }

    #[tokio::test]
    async fn stop_fetches_aborts_and_joins_running_tasks() {
        let state = state();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = DropFlag(Arc::clone(&dropped));
        state.spawn_fetch(
            async move {
                let _flag = flag;
                std::future::pending::<()>().await;
            },
            &tokio::runtime::Handle::current(),
        );
        tokio::task::yield_now().await;

        state.stop_fetches().await;

        assert!(
            dropped.load(Ordering::SeqCst),
            "the running task was dropped"
        );
        assert_eq!(state.fetch_task_count(), 0);
    }

    #[tokio::test]
    async fn fetch_after_stop_is_dropped_unpolled() {
        let state = state();
        state.stop_fetches().await;
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let polled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = DropFlag(Arc::clone(&dropped));
        let was_polled = Arc::clone(&polled);

        state.spawn_fetch(
            async move {
                let _flag = flag;
                was_polled.store(true, Ordering::SeqCst);
            },
            &tokio::runtime::Handle::current(),
        );
        tokio::task::yield_now().await;

        assert!(
            dropped.load(Ordering::SeqCst),
            "the refused task was dropped"
        );
        assert!(!polled.load(Ordering::SeqCst), "the refused task never ran");
    }
}
