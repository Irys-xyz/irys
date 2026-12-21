use crate::{
    GossipClient, GossipError, GossipResult,
    block_pool::BlockPool,
    cache::GossipCache,
    metrics::{
        record_gossip_chunk_processing_duration, record_gossip_chunk_received,
        record_gossip_inbound_error,
    },
    rate_limiting::{DataRequestTracker, RequestCheckResult},
    types::{AdvisoryGossipError, InternalGossipError, InvalidDataError},
};
use core::net::SocketAddr;
use irys_actors::block_discovery::{
    build_block_body_for_processed_block_header, get_commitment_tx_in_parallel,
    get_data_tx_in_parallel,
};
use irys_actors::block_validation::block_header_fields_are_canonical;
use irys_actors::{
    ChunkIngressSource, IngressProofError, MempoolFacade, block_discovery::BlockDiscoveryFacade,
    chunk_ingress_service::facade::ChunkIngressFacadeImpl,
};
use irys_database::db::DatabaseProviderCacheExt as _;
#[cfg(test)]
use irys_database::tables::CachedChunks;
use irys_domain::chain_sync_state::ChainSyncState;
use irys_domain::{
    BlockIndexReadGuard, BlockTreeReadGuard, ExecutionPayloadCache, PeerList, ScoreDecreaseReason,
};
use irys_types::v2::{GossipDataRequestV2, GossipDataV2};
use irys_types::{BlockBody, ChunkKey, Config, H256, IrysAddress, IrysPeerId, PeerNetworkError};
use irys_types::{
    BlockHash, CommitmentTransaction, DataTransactionHeader, EvmBlockHash, GossipCacheKey,
    GossipRequestV2, IngressProof, IrysBlockHeader, PeerListItem, SealedBlock, UnpackedChunk,
};
use irys_utils::ElapsedMs as _;
use reth::builder::Block as _;
use reth_ethereum_primitives::Block;
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{Instrument as _, debug, error, warn};

const HEADER_AND_BODY_RETRIES: usize = 3;

/// A failed header fetch for a pushed body is not repeated for this long. Short, so a
/// block that peers did not have yet is fetched on a later push.
const FAILED_HEADER_FETCH_TTL: Duration = Duration::from_secs(5);
/// Upper bound on the number of remembered failed header fetches.
const FAILED_HEADER_FETCH_CAPACITY: u64 = 10_000;
/// Header fetches for pushed bodies above this number wait for a permit.
const MAX_CONCURRENT_HEADER_FETCHES: usize = 16;

/// Unknown and repeated data ledger ids are rejected before a body pull.
/// The check reads ledger ids only. Transaction id lists stay in the header.
fn data_ledger_ids_are_known(header: &IrysBlockHeader) -> eyre::Result<()> {
    let known = irys_types::DataLedger::ALL.len();
    if header.data_ledgers.len() > known {
        eyre::bail!(
            "Malformed block {:?}: {} data ledgers",
            header.block_hash,
            header.data_ledgers.len(),
        );
    }
    let mut seen = Vec::with_capacity(known);
    for ledger in &header.data_ledgers {
        let id = irys_types::DataLedger::try_from(ledger.ledger_id).map_err(|_| {
            eyre::eyre!(
                "Malformed block {:?}: unknown data ledger id {}",
                header.block_hash,
                ledger.ledger_id
            )
        })?;
        if seen.contains(&ledger.ledger_id) {
            eyre::bail!(
                "Malformed block {:?}: duplicate {:?} data ledger",
                header.block_hash,
                id,
            );
        }
        seen.push(ledger.ledger_id);
    }
    Ok(())
}

/// The chunk an announcement names: its commitment and chunk index.
fn announced_chunk_key(
    claim: &crate::wire_types::ChunkAnnouncement,
    geometry: &irys_types::data_tree::Geometry,
) -> ChunkKey {
    irys_types::data_tree::chunk_key(
        irys_types::data_tree::data_commitment(geometry, claim.data_root, claim.data_size),
        claim.tx_offset,
    )
}

/// Spreads concurrent receivers' initial fetch delay across `[0.5x, 1.5x]` of
/// `base` so peers that receive the same announcement simultaneously do not
/// stampede the announcer's serve permits. A zero delay stays zero so fast
/// deterministic tests remain immediate.
fn jittered_fetch_delay(base: Duration) -> Duration {
    use rand::Rng as _;
    if base.is_zero() {
        return Duration::ZERO;
    }
    let base_ms = u64::try_from(base.as_millis()).unwrap_or(u64::MAX);
    let half_ms = base_ms / 2;
    let max_ms = base_ms.saturating_add(half_ms);
    Duration::from_millis(rand::thread_rng().gen_range(half_ms..=max_ms))
}

/// A fetched body answers a claim when it names the same chunk and proof.
/// The tree root, data size, and chunk index define the chunk identity.
/// The proof hash binds the response to the announced proof.
fn body_matches_claim(body: &UnpackedChunk, claim: &crate::wire_types::ChunkAnnouncement) -> bool {
    body.data_root == claim.data_root
        && body.data_size == claim.data_size
        && body.tx_offset == claim.tx_offset
        && body.chunk_path_hash() == claim.chunk_path_hash
}

enum SourceOutcome {
    /// Ingress accepted the body or the row already exists: the claim is complete.
    Complete,
    /// The source had no usable body; a backlog announcer may take its slot.
    Failed,
    /// The source answered `RateLimited`: rotate it to the back of the backlog
    /// so a waiting announcer gets a turn this round while keeping the busy
    /// source eligible for later rounds.
    RateLimited,
    /// Ingress rejected the valid body and no row exists; the source is not
    /// necessarily at fault. Try the next source.
    NextSource,
    /// Local pressure must not consume a source round or rotate announcers.
    RetryLocal,
    /// `fetch_permits` is closed. Shutdown does not close it: it aborts
    /// the task through `ChunkAnnounceState::stop_fetches`.
    Stopped,
}

enum FetchedIngest {
    /// Ingress accepted the body, whether or not it wrote a cache row.
    Accepted,
    /// Ingress rejected the body or another writer held it; check for the row.
    Settled,
    /// Retryable local failure; retain the claim after releasing active resources.
    RetryLocal,
}

/// Decide whether the outer body-pull retry should continue after an error.
/// `NoPeersAvailable` means no candidate is reachable right now; the CB
/// cooldown is 30s, so retrying within milliseconds is pure overhead.
fn should_continue_outer_retry(err: &PeerNetworkError) -> bool {
    !matches!(err, PeerNetworkError::NoPeersAvailable)
}

/// Variant of [`should_continue_outer_retry`] for header retries, where the
/// inner returns `GossipError` (wrapping `PeerNetworkError`) rather than
/// `PeerNetworkError` directly.
fn should_continue_header_outer_retry(err: &GossipError) -> bool {
    !matches!(
        err,
        GossipError::PeerNetwork(PeerNetworkError::NoPeersAvailable)
    )
}

/// Builds a human-readable summary from a list of failed peer attempts.
fn format_failure_summary(
    operation: &str,
    failed_attempts: &[(Option<IrysPeerId>, GossipError)],
) -> String {
    if failed_attempts.is_empty() {
        return format!("Failed to pull {}", operation);
    }
    let entries: Vec<String> = failed_attempts
        .iter()
        .map(|(source, err)| match source {
            Some(peer_id) => format!("[Peer {}: {}]", peer_id, err),
            None => format!("[Unknown peer: {}]", err),
        })
        .collect();
    format!(
        "Failed to pull {} after {} attempts: {}",
        operation,
        failed_attempts.len(),
        entries.join(", ")
    )
}

pub(crate) fn block_body_serve_semaphore(limit: usize) -> Arc<tokio::sync::Semaphore> {
    let permits = if limit == 0 {
        warn!("max_concurrent_block_body_serves is 0, treating as unlimited");
        tokio::sync::Semaphore::MAX_PERMITS
    } else {
        limit
    };
    Arc::new(tokio::sync::Semaphore::new(permits))
}

pub(crate) fn failed_header_fetch_cache() -> moka::sync::Cache<BlockHash, ()> {
    moka::sync::Cache::builder()
        .time_to_live(FAILED_HEADER_FETCH_TTL)
        .max_capacity(FAILED_HEADER_FETCH_CAPACITY)
        .build()
}

pub(crate) fn header_fetch_semaphore() -> Arc<tokio::sync::Semaphore> {
    Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_HEADER_FETCHES))
}

/// Handles data received by the `GossipServer`
#[derive(Debug)]
pub struct GossipDataHandler<TMempoolFacade, TBlockDiscovery>
where
    TMempoolFacade: MempoolFacade,
    TBlockDiscovery: BlockDiscoveryFacade,
{
    pub mempool: TMempoolFacade,
    pub chunk_ingress: ChunkIngressFacadeImpl,
    pub chunk_announce: Arc<crate::chunk_announce::ChunkAnnounceState>,
    pub block_pool: Arc<BlockPool<TBlockDiscovery, TMempoolFacade>>,
    pub(crate) cache: Arc<GossipCache>,
    pub gossip_client: GossipClient,
    pub peer_list: PeerList,
    pub sync_state: ChainSyncState,
    pub execution_payload_cache: ExecutionPayloadCache,
    pub data_request_tracker: DataRequestTracker,
    pub(crate) block_body_semaphore: Arc<tokio::sync::Semaphore>,
    /// Hashes whose header fetch for a pushed body failed recently.
    pub(crate) failed_header_fetches: moka::sync::Cache<BlockHash, ()>,
    pub(crate) header_fetch_semaphore: Arc<tokio::sync::Semaphore>,
    pub block_index: BlockIndexReadGuard,
    pub block_tree: BlockTreeReadGuard,
    pub config: Config,
    pub started_at: Instant,
    /// Precomputed hash of the consensus config to avoid recomputing on every handshake
    pub consensus_config_hash: H256,
    pub runtime_handle: tokio::runtime::Handle,
}

impl<M, B> Clone for GossipDataHandler<M, B>
where
    M: MempoolFacade,
    B: BlockDiscoveryFacade,
{
    fn clone(&self) -> Self {
        Self {
            mempool: self.mempool.clone(),
            chunk_ingress: self.chunk_ingress.clone(),
            chunk_announce: Arc::clone(&self.chunk_announce),
            block_pool: self.block_pool.clone(),
            cache: Arc::clone(&self.cache),
            gossip_client: self.gossip_client.clone(),
            peer_list: self.peer_list.clone(),
            sync_state: self.sync_state.clone(),
            execution_payload_cache: self.execution_payload_cache.clone(),
            data_request_tracker: DataRequestTracker::new(),
            block_body_semaphore: Arc::clone(&self.block_body_semaphore),
            failed_header_fetches: self.failed_header_fetches.clone(),
            header_fetch_semaphore: Arc::clone(&self.header_fetch_semaphore),
            block_index: self.block_index.clone(),
            block_tree: self.block_tree.clone(),
            config: self.config.clone(),
            started_at: self.started_at,
            consensus_config_hash: self.consensus_config_hash,
            runtime_handle: self.runtime_handle.clone(),
        }
    }
}

impl<M, B> GossipDataHandler<M, B>
where
    M: MempoolFacade,
    B: BlockDiscoveryFacade,
{
    #[tracing::instrument(level = "info", skip_all, err)]
    pub(crate) async fn handle_chunk(
        &self,
        chunk_request: GossipRequestV2<UnpackedChunk>,
    ) -> GossipResult<()> {
        let start = Instant::now();
        let source_peer_id = chunk_request.peer_id;
        let chunk = chunk_request.data;
        let chunk_size = chunk.bytes.0.len() as u64;
        let chunk_key = chunk.chunk_key(&self.config.data_tree_geometry());

        record_gossip_chunk_received(chunk_size);

        // Ingress returns `Ok` for a parked body and for a recent-key hit.
        // Either `Ok` records the sender as holding the chunk.
        if let Err(error) =
            irys_types::validate_unpacked_chunk(&chunk, &self.config.data_tree_geometry())
        {
            debug!(%error, "rejecting a chunk push that does not prove itself");
            record_gossip_inbound_error("invalid_data", false);
            return Err(GossipError::InvalidData(
                InvalidDataError::ChunkInvalidProof,
            ));
        }

        let _arriving = self.chunk_announce.begin_arriving(chunk_key);
        self.chunk_announce.record_push_body();
        crate::metrics::record_chunk_body_received("push");

        match self
            .chunk_ingress
            .handle_chunk_ingress(chunk, ChunkIngressSource::Sent)
            .await
        {
            Ok(()) => {
                // Record processing duration on success
                record_gossip_chunk_processing_duration(start.elapsed_ms());

                // Success. Mempool will send the tx data to the internal mempool,
                //  but we still need to update the cache with the source address.
                self.cache
                    .record_seen(source_peer_id, GossipCacheKey::Chunk(chunk_key))
            }
            Err(error) => {
                record_gossip_inbound_error(error.error_type(), error.is_advisory());
                // The conversion lives on `impl From<ChunkIngressError> for
                // GossipError` (types.rs) so the Advisory(Overloaded) ->
                // RateLimited mapping is testable in isolation and shared
                // with any future caller.
                Err(error.into())
            }
        }
    }

    /// Verified possession means that a `CachedChunks` row exists.
    /// Ingress writes the row only after the v2 proof opens the commitment.
    /// It also checks the body length and chunk index against the claimed size.
    /// Ingress commits the row before it replies.
    /// A database error counts as not held, so the caller fetches the chunk.
    #[cfg(test)]
    pub(crate) fn chunk_is_held(&self, chunk_key: &ChunkKey) -> bool {
        match self
            .block_pool
            .db
            .view_cache_eyre(|tx| Ok(tx.get::<CachedChunks>(*chunk_key)?.is_some()))
        {
            Ok(held) => held,
            Err(error) => {
                warn!(%error, chunk.key = %chunk_key, "chunk cache lookup failed");
                false
            }
        }
    }

    /// Metadata-first possession check for `(data_commitment, tx_offset, chunk_key)`.
    /// Avoids decoding the 256 KiB chunk body when the small index row matches,
    /// falling back to `CachedChunks` only on an index miss.
    fn chunk_coords_are_held(
        &self,
        data_commitment: irys_types::DataCommitment,
        tx_offset: irys_types::TxChunkOffset,
        chunk_key: &ChunkKey,
    ) -> bool {
        match self.block_pool.db.view_cache_eyre(|tx| {
            irys_database::cached_chunk_is_held(tx, data_commitment, tx_offset, chunk_key)
        }) {
            Ok(held) => held,
            Err(error) => {
                warn!(%error, chunk.key = %chunk_key, "chunk cache lookup failed");
                false
            }
        }
    }

    pub(crate) fn announcement_is_held(
        &self,
        announcement: &crate::wire_types::ChunkAnnouncement,
    ) -> bool {
        let geometry = self.config.data_tree_geometry();
        let data_commitment = irys_types::data_tree::data_commitment(
            &geometry,
            announcement.data_root,
            announcement.data_size,
        );
        let chunk_key = irys_types::data_tree::chunk_key(data_commitment, announcement.tx_offset);
        self.chunk_coords_are_held(data_commitment, announcement.tx_offset, &chunk_key)
    }

    /// "I have this chunk" from an authenticated peer, holding an announce
    /// concurrency permit for the lifetime of the blocking job.
    pub(crate) fn handle_chunk_announcement_with_permit(
        self: &Arc<Self>,
        announcer: IrysPeerId,
        announcement: crate::wire_types::ChunkAnnouncement,
        _permit: tokio::sync::OwnedSemaphorePermit,
    ) -> GossipResult<()> {
        self.handle_chunk_announcement(announcer, announcement)
    }

    /// "I have this chunk" from an authenticated peer (design, receiving an
    /// announcement, steps 2-5).
    pub(crate) fn handle_chunk_announcement(
        self: &Arc<Self>,
        announcer: IrysPeerId,
        announcement: crate::wire_types::ChunkAnnouncement,
    ) -> GossipResult<()> {
        use crate::chunk_announce::AnnounceDecision;
        self.chunk_announce.record_announcement();
        let chunk_size = self.config.consensus.chunk_size;
        if !crate::chunk_announce::announcement_is_possible(&announcement, chunk_size) {
            crate::metrics::record_chunk_announcement_received("invalid");
            let error = if announcement.data_size == 0 {
                InvalidDataError::ChunkInvalidDataSize
            } else {
                InvalidDataError::ChunkInvalidOffset(format!(
                    "tx_offset {} exceeds the chunk count for data_size {}",
                    announcement.tx_offset, announcement.data_size
                ))
            };
            return Err(GossipError::InvalidData(error));
        }
        let chunk_key = announced_chunk_key(&announcement, &self.config.data_tree_geometry());
        let key = GossipCacheKey::Chunk(chunk_key);
        if self.announcement_is_held(&announcement) {
            crate::metrics::record_chunk_announcement_received("held");
            return self.cache.record_seen(announcer, key);
        }
        let decision = self.chunk_announce.admit(&announcement, announcer);
        crate::metrics::record_chunk_announcement_received(match decision {
            AnnounceDecision::Joined => "joined",
            AnnounceDecision::StartFetch => "fetch",
            AnnounceDecision::OverCapacity => "over_capacity",
        });
        if decision == AnnounceDecision::OverCapacity {
            return Err(GossipError::RateLimited);
        }
        if decision == AnnounceDecision::StartFetch {
            self.chunk_announce.spawn_fetch(
                self.chunk_fetch_task(announcement).in_current_span(),
                &self.runtime_handle,
            );
        }
        self.cache.record_seen(announcer, key)
    }

    /// The fetch task for a claim `admit` just created. The guard is built
    /// here, not in the task body, so a task dropped before its first poll
    /// still releases the claim.
    pub(crate) fn chunk_fetch_task(
        self: &Arc<Self>,
        announcement: crate::wire_types::ChunkAnnouncement,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let claim =
            crate::chunk_announce::ClaimGuard::new(Arc::clone(&self.chunk_announce), announcement);
        Arc::clone(self).run_chunk_fetch(claim)
    }

    /// One fetch task per claim (design, "The fetch task").
    async fn run_chunk_fetch(self: Arc<Self>, guard: crate::chunk_announce::ClaimGuard) {
        let claim = *guard.announcement();
        let chunk_key = announced_chunk_key(&claim, &self.config.data_tree_geometry());
        let limits = self.chunk_announce.limits();
        let initial_delay = jittered_fetch_delay(Duration::from_millis(
            self.config.node_config.p2p_gossip.chunk_fetch_delay_ms,
        ));
        let delays = [
            initial_delay,
            limits.later_round_delays[0],
            limits.later_round_delays[1],
        ];
        match tokio::time::timeout_at(guard.deadline(), self.fetch_rounds(&claim, delays)).await {
            Ok(true) => {}
            Ok(false) => {
                crate::metrics::record_gossip_pull_failure("chunk", "exhausted");
                warn!(
                    chunk.key = %chunk_key,
                    "announced chunk could not be fetched from any source"
                );
            }
            Err(_elapsed) => {
                crate::metrics::record_gossip_pull_failure("chunk", "deadline");
                warn!(chunk.key = %chunk_key, "announced chunk claim expired");
            }
        }
    }

    /// `true` once the claim is complete, either through ingress or an existing row.
    async fn fetch_rounds(
        &self,
        claim: &crate::wire_types::ChunkAnnouncement,
        delays: [Duration; 3],
    ) -> bool {
        let chunk_key = announced_chunk_key(claim, &self.config.data_tree_geometry());
        let poll = self.chunk_announce.limits().arriving_poll;
        for delay in delays {
            tokio::time::sleep(delay).await;
            // A push in flight may still fail; keep the claim and wait.
            while self.chunk_announce.is_arriving(&chunk_key) {
                tokio::time::sleep(poll).await;
            }
            if self.announcement_is_held(claim) {
                return true;
            }
            // Local pressure preserves the source; the fixed claim lifetime bounds recovery.
            let mut tried = Vec::new();
            while let Some(source) = self.chunk_announce.next_source(claim, &tried) {
                match self.fetch_from_source(claim, source).await {
                    SourceOutcome::Complete => return true,
                    SourceOutcome::Failed => self.chunk_announce.source_failed(claim, source),
                    SourceOutcome::RateLimited => {
                        self.chunk_announce.source_rate_limited(claim, source);
                    }
                    SourceOutcome::NextSource => {}
                    SourceOutcome::RetryLocal => {
                        let _phase = crate::metrics::ChunkFetchPhase::start("cooldown");
                        tokio::time::sleep(self.chunk_announce.limits().local_retry_delay).await;
                        continue;
                    }
                    SourceOutcome::Stopped => return false,
                }
                tried.push(source);
            }
        }
        self.announcement_is_held(claim)
    }

    async fn fetch_from_source(
        &self,
        claim: &crate::wire_types::ChunkAnnouncement,
        source: IrysPeerId,
    ) -> SourceOutcome {
        let geometry = self.config.data_tree_geometry();
        let chunk_key = announced_chunk_key(claim, &geometry);
        if self.announcement_is_held(claim) {
            return SourceOutcome::Complete;
        }
        let Some(peer) = self.peer_list.peer_by_id(&source) else {
            return SourceOutcome::Failed;
        };
        // Held for the transfer and the ingest only, never across a round's sleep.
        let permit = {
            let _phase = crate::metrics::ChunkFetchPhase::start("queue");
            Arc::clone(&self.chunk_announce.fetch_permits)
                .acquire_owned()
                .await
        };
        let Ok(_permit) = permit else {
            return SourceOutcome::Stopped;
        };
        // A push or another source may have committed the row during the wait.
        if self.announcement_is_held(claim) {
            return SourceOutcome::Complete;
        }
        let fetched = {
            let _phase = crate::metrics::ChunkFetchPhase::start("network");
            self.gossip_client
                .fetch_chunk(
                    &source,
                    &peer.address.gossip,
                    claim,
                    &self.peer_list,
                    self.chunk_announce.limits().fetch_timeout,
                )
                .await
        };
        let body = match fetched {
            Ok(Some(body)) => body,
            // Transient serve-permit saturation on the remote peer: rotate to
            // the back of the backlog so waiting announcers get tried in this
            // round while keeping this source eligible for later rounds.
            Err(GossipError::RateLimited) => {
                debug!(
                    peer = ?source,
                    chunk.key = %chunk_key,
                    "chunk fetch source rate limited; rotating to backlog for next round"
                );
                return SourceOutcome::RateLimited;
            }
            Ok(None) | Err(_) => return SourceOutcome::Failed,
        };
        if !body_matches_claim(&body, claim)
            || irys_types::validate_unpacked_chunk(&body, &geometry).is_err()
        {
            self.peer_list.decrease_peer_score_by_peer_id(
                &source,
                ScoreDecreaseReason::BogusData("invalid chunk fetch response".to_string()),
            );
            return SourceOutcome::Failed;
        }
        let ingest = {
            let _phase = crate::metrics::ChunkFetchPhase::start("ingest");
            self.ingest_fetched_chunk(body).await
        };
        if matches!(&ingest, FetchedIngest::Accepted) || self.announcement_is_held(claim) {
            self.chunk_announce.record_fetch_body();
            crate::metrics::record_chunk_body_received("fetch");
            if let Err(error) = self
                .cache
                .record_seen(source, GossipCacheKey::Chunk(chunk_key))
            {
                warn!(%error, "failed to record fetched chunk source");
            }
            return SourceOutcome::Complete;
        }
        match ingest {
            FetchedIngest::RetryLocal => SourceOutcome::RetryLocal,
            // `Accepted` returned above; this arm only keeps the match total.
            FetchedIngest::Settled | FetchedIngest::Accepted => SourceOutcome::NextSource,
        }
    }

    /// Ingest a validated body, retrying only `Overloaded` with the same body.
    /// A partial write returns to the outer local retry.
    /// A timeout does not cancel the write: ingress may still commit it.
    ///
    /// The body is ingested as [`ChunkIngressSource::Sent`]: an announcement
    /// replaces a gossip push of the same chunk, so the chunk parks for a
    /// header that has not arrived yet, as a pushed chunk does.
    async fn ingest_fetched_chunk(&self, chunk: UnpackedChunk) -> FetchedIngest {
        use irys_actors::chunk_ingress_service::{AdvisoryChunkIngressError, ChunkIngressError};
        let limits = self.chunk_announce.limits();
        let attempts = limits.overload_backoff.len() + 1;
        let geometry = self.config.data_tree_geometry();
        let data_commitment = chunk.data_commitment(&geometry);
        let chunk_key = chunk.chunk_key(&geometry);
        for attempt in 0..attempts {
            if self.chunk_coords_are_held(data_commitment, chunk.tx_offset, &chunk_key) {
                return FetchedIngest::Settled;
            }
            let reply = tokio::time::timeout(
                limits.ingest_timeout,
                // clone: an Overloaded retry submits this same body again
                self.chunk_ingress
                    .handle_chunk_ingress(chunk.clone(), ChunkIngressSource::Sent),
            )
            .await;
            match reply {
                Ok(Err(ChunkIngressError::Advisory(AdvisoryChunkIngressError::PartialWrite))) => {
                    crate::metrics::record_chunk_local_retry("partial_write");
                    return FetchedIngest::RetryLocal;
                }
                Ok(Err(ChunkIngressError::Advisory(AdvisoryChunkIngressError::Overloaded))) => {
                    let Some(backoff) = limits.overload_backoff.get(attempt) else {
                        crate::metrics::record_chunk_local_retry("overloaded");
                        return FetchedIngest::RetryLocal;
                    };
                    tokio::time::sleep(*backoff).await;
                }
                Ok(Ok(())) => return FetchedIngest::Accepted,
                Ok(Err(error)) => {
                    debug!(?error, "fetched chunk rejected by ingress");
                    return FetchedIngest::Settled;
                }
                Err(_elapsed) => {
                    crate::metrics::record_chunk_local_retry("ingest_timeout");
                    return FetchedIngest::RetryLocal;
                }
            }
        }
        FetchedIngest::RetryLocal
    }

    /// Serve an announced chunk from the local chunk cache under the commitment
    /// named by the announcement. A reclaimed body is `None`.
    pub(crate) fn handle_chunk_fetch_with_permit(
        &self,
        request: &crate::wire_types::ChunkAnnouncement,
        _permit: tokio::sync::OwnedSemaphorePermit,
    ) -> GossipResult<Option<UnpackedChunk>> {
        let chunk_size = self.config.consensus.chunk_size;
        if !crate::chunk_announce::announcement_is_possible(request, chunk_size) {
            return Ok(None);
        }
        let geometry = self.config.data_tree_geometry();
        let data_commitment =
            irys_types::data_tree::data_commitment(&geometry, request.data_root, request.data_size);
        let cached = self
            .block_pool
            .db
            .view_cache_eyre(|tx| {
                irys_database::cached_unpacked_chunk(
                    tx,
                    data_commitment,
                    request.tx_offset,
                    &geometry,
                )
            })
            .map_err(|error| {
                GossipError::Internal(InternalGossipError::Database(error.to_string()))
            })?;
        Ok(cached.filter(|chunk| {
            if chunk.chunk_path_hash() != request.chunk_path_hash {
                return false;
            }
            // A stored body that does not open its commitment must not be
            // served: the fetcher would score it BogusData.
            match irys_types::validate_unpacked_chunk(chunk, &geometry) {
                Ok(()) => true,
                Err(error) => {
                    debug!(%error, "not serving a cached chunk that does not prove itself");
                    false
                }
            }
        }))
    }

    async fn handle_mempool_tx<F, FutKnown, FutIngest, EKnown, EIngest>(
        &self,
        label: &str,
        source_peer_id: IrysPeerId,
        source_miner_address: IrysAddress,
        tx_id: H256,
        is_known: FutKnown,
        ingest: F,
    ) -> GossipResult<()>
    where
        FutKnown: std::future::Future<Output = Result<irys_types::TxKnownStatus, EKnown>>,
        EKnown: std::fmt::Debug,
        F: FnOnce() -> FutIngest,
        FutIngest: std::future::Future<Output = Result<(), EIngest>>,
        GossipError: From<EIngest>,
    {
        debug!(
            "Node {}: Gossip {} received from peer {}: {:?}",
            self.gossip_client.mining_address, label, source_miner_address, tx_id
        );

        if self.cache.seen_transaction_from_any_peer(&tx_id)? {
            debug!(
                "Node {}: {} {} is already recorded in the cache, skipping",
                self.gossip_client.mining_address, label, tx_id
            );
            return Ok(());
        }

        if is_known
            .await
            .map_err(|e| {
                GossipError::Internal(InternalGossipError::Unknown(format!(
                    "is_known_transaction() errored: {:?}",
                    e
                )))
            })?
            .is_known()
        {
            debug!(
                "Node {}: {} has already been handled, skipping",
                self.gossip_client.mining_address, label
            );
            return Ok(());
        }

        match ingest().await.map_err(GossipError::from) {
            Ok(()) | Err(GossipError::TransactionIsAlreadyHandled) => {
                debug!("{label} sent to mempool");
                // Only record as seen after successful validation
                self.cache
                    .record_seen(source_peer_id, GossipCacheKey::Transaction(tx_id))?;
                Ok(())
            }
            Err(error) => {
                error!("Error when sending {label} to mempool: {error}");
                Err(error)
            }
        }
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub(crate) async fn handle_transaction(
        &self,
        transaction_request: GossipRequestV2<DataTransactionHeader>,
    ) -> GossipResult<()> {
        let tx = transaction_request.data;
        let tx_id = tx.id;
        self.handle_mempool_tx(
            "transaction",
            transaction_request.peer_id,
            transaction_request.miner_address,
            tx_id,
            self.mempool.is_known_data_transaction(tx_id),
            || self.mempool.handle_data_transaction_ingress_gossip(tx),
        )
        .await
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub(crate) async fn handle_ingress_proof(
        &self,
        proof_request: GossipRequestV2<IngressProof>,
    ) -> GossipResult<()> {
        let source_peer_id = proof_request.peer_id;
        let source_miner_address = proof_request.miner_address;
        debug!(
            "Node {}: Gossip ingress_proof received from peer {}: {:?}",
            self.gossip_client.mining_address,
            source_miner_address,
            proof_request.data.ingress_root
        );

        let proof = proof_request.data;
        // The sender keys the proof the same way (`GossipCacheKey::ingress_proof`).
        let proof_id = proof.id(&self.config.data_tree_geometry());

        let already_seen = self.cache.seen_ingress_proof_from_any_peer(&proof_id)?;

        if already_seen {
            debug!(
                "Node {}: Ingress Proof {} is already recorded in the cache, skipping",
                self.gossip_client.mining_address, proof_id
            );
            return Ok(());
        }

        // TODO: Check to see if this proof is in the DB LRU Cache

        match self.chunk_ingress.handle_ingest_ingress_proof(proof).await {
            Ok(true) => {
                debug!("Ingress Proof sent to chunk ingress");
                self.cache
                    .record_seen(source_peer_id, GossipCacheKey::IngressProof(proof_id))?;
                Ok(())
            }
            Ok(false) => {
                debug!("Ingress proof has a retryable chunk-ingress outcome");
                Ok(())
            }
            Err(error) => {
                if matches!(error, IngressProofError::InvalidSignature) {
                    self.cache
                        .record_seen(source_peer_id, GossipCacheKey::IngressProof(proof_id))?;
                }
                let error = GossipError::from(error);
                error!(
                    "Error when sending ingress proof to chunk ingress: {}",
                    error
                );
                Err(error)
            }
        }
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub(crate) async fn handle_commitment_tx(
        &self,
        transaction_request: GossipRequestV2<CommitmentTransaction>,
    ) -> GossipResult<()> {
        let tx = transaction_request.data;
        let tx_id = tx.id();
        self.handle_mempool_tx(
            "commitment transaction",
            transaction_request.peer_id,
            transaction_request.miner_address,
            tx_id,
            self.mempool.is_known_commitment_transaction(tx_id),
            || {
                self.mempool
                    .handle_commitment_transaction_ingress_gossip(tx)
            },
        )
        .await
    }

    fn resolve_pulled_header(
        &self,
        op_name: &str,
        block_hash: BlockHash,
        pull_result: Result<(IrysPeerId, Arc<IrysBlockHeader>), PeerNetworkError>,
    ) -> GossipResult<(IrysPeerId, PeerListItem, Arc<IrysBlockHeader>)> {
        let (source_peer_id, header) = match pull_result {
            Ok(result) => result,
            Err(e) => {
                self.sync_state
                    .record_data_pull_error(format!("{op_name} failed for {block_hash}: {e:?}"));
                return Err(e.into());
            }
        };

        let Some(peer_info) = self.peer_list.get_peer(&source_peer_id) else {
            // This shouldn't happen, but we still should have a safeguard just in case
            let error_msg = format!(
                "Peer with peer_id {} is not found in the peer list, which should never happen, as we just fetched the data from that peer (block {})",
                source_peer_id, block_hash
            );
            error!("Sync task: {}", error_msg);
            self.sync_state.record_data_pull_error(error_msg.clone());
            return Err(GossipError::InvalidPeer(error_msg));
        };

        Ok((source_peer_id, peer_info, header))
    }

    /// Pulls a block from the network and sends it to the BlockPool for processing
    #[tracing::instrument(level = "trace", skip_all, err)]
    pub async fn pull_and_process_block(
        &self,
        block_hash: BlockHash,
        use_trusted_peers_only: bool,
    ) -> GossipResult<()> {
        debug!("Pulling block {} from the network", block_hash);
        let pull = self
            .gossip_client
            .pull_block_header_from_network(block_hash, use_trusted_peers_only, &self.peer_list)
            .await;
        let (source_peer_id, peer_info, irys_block) =
            self.resolve_pulled_header("pull_block_header_from_network", block_hash, pull)?;

        debug!(
            "Pulled block {} from peer {}, sending for processing",
            block_hash, source_peer_id
        );
        self.continue_authenticated_block_header(
            source_peer_id,
            peer_info.mining_address,
            irys_block,
            peer_info.address.gossip,
        )
        .in_current_span()
        .await
    }

    /// Pulls a block from a specific peer and sends it to the BlockPool for processing
    #[tracing::instrument(level = "trace", skip_all, err)]
    pub async fn pull_and_process_block_from_peer(
        &self,
        block_hash: BlockHash,
        peer: &(irys_types::IrysPeerId, PeerListItem),
    ) -> GossipResult<()> {
        let pull = self
            .gossip_client
            .pull_block_header_from_peer(block_hash, peer, &self.peer_list)
            .await;
        let (source_peer_id, peer_info, irys_block) =
            self.resolve_pulled_header("pull_block_header_from_peer", block_hash, pull)?;
        self.continue_authenticated_block_header(
            source_peer_id,
            peer_info.mining_address,
            irys_block,
            peer_info.address.gossip,
        )
        .in_current_span()
        .await
    }

    /// Seen is the broadcast-exclusion set. Skip only when the block is
    /// already here and making progress: processing, recently processed, or
    /// in the tree.
    ///
    /// A parked cache entry is not skipped. The caller falls through to the
    /// signature check and `dedup_and_maybe_emit_reprocess`, which re-emits
    /// `AttemptReprocessingBlock` once the per-block cooldown has elapsed.
    /// A hash that is seen but not stored still needs a pull.
    async fn skip_seen_block(&self, block_hash: &BlockHash) -> GossipResult<bool> {
        if self.block_pool.is_block_requested(block_hash).await {
            return Ok(false);
        }
        if !self.cache.seen_block_from_any_peer(block_hash)? {
            return Ok(false);
        }
        // Parked means the body is cached and nothing is moving it forward.
        // Skipping here holds the block for the seen TTL.
        if self.block_pool.is_block_parked(block_hash).await {
            return Ok(false);
        }
        Ok(self.block_pool.is_block_known_locally(block_hash).await)
    }

    fn ensure_header_fetch_not_recently_failed(&self, block_hash: &BlockHash) -> GossipResult<()> {
        if self.failed_header_fetches.contains_key(block_hash) {
            return Err(GossipError::Advisory(
                AdvisoryGossipError::HeaderFetchRecentlyFailed(*block_hash),
            ));
        }
        Ok(())
    }

    /// Returns `true` when the node is syncing and the block is ahead of the
    /// allowed sync range (`sync_target + 1`).
    fn is_block_above_sync_range(&self, block_hash: BlockHash, height: u64) -> bool {
        let sync_target = self.sync_state.sync_target_height();
        if self.sync_state.is_syncing() && height > (sync_target + 1) as u64 {
            debug!(
                "Node {}: Block {} height {} is out of the sync range (target: {}, highest processed: {}), skipping",
                self.gossip_client.mining_address,
                block_hash,
                height,
                &sync_target,
                &self.sync_state.highest_processed_block()
            );
            return true;
        }
        false
    }

    /// Dedup against a block the pool has already seen. Also re-emits
    /// `AttemptReprocessingBlock` for a parked block whose cooldown has elapsed.
    /// `skip_seen_block` does not swallow a parked entry, so a re-gossip or a
    /// sync pull reaches this helper; the cooldown bounds the retry rate.
    async fn is_block_already_processed(&self, header: &IrysBlockHeader) -> bool {
        let already_processed = self
            .block_pool
            .dedup_and_maybe_emit_reprocess(&header.block_hash, header.height)
            .await;

        if already_processed {
            debug!(
                "Node {}: Block {} height {} has already been processed, skipping",
                self.gossip_client.mining_address, header.block_hash, header.height
            );
        } else {
            debug!(
                "Node {}: Block {} height {} has not been processed yet, starting processing",
                self.gossip_client.mining_address, header.block_hash, header.height
            );
        }
        already_processed
    }

    #[tracing::instrument(skip_all, fields(block.hash = ?block_header.block_hash))]
    pub(crate) async fn handle_block_header(
        &self,
        source_peer_id: IrysPeerId,
        source_miner_address: IrysAddress,
        block_header: Arc<IrysBlockHeader>,
        data_source_ip: SocketAddr,
    ) -> GossipResult<()> {
        self.continue_block_header(
            source_peer_id,
            source_miner_address,
            block_header,
            data_source_ip,
            true,
        )
        .await
    }

    /// A sync pull already authenticated this header (canonical fields,
    /// admission bounds, and signature via `ensure_authentic_block_header`).
    /// Sync range, dedup, and ledger ids still run here.
    async fn continue_authenticated_block_header(
        &self,
        source_peer_id: IrysPeerId,
        source_miner_address: IrysAddress,
        block_header: Arc<IrysBlockHeader>,
        data_source_ip: SocketAddr,
    ) -> GossipResult<()> {
        self.continue_block_header(
            source_peer_id,
            source_miner_address,
            block_header,
            data_source_ip,
            false,
        )
        .await
    }

    async fn continue_block_header(
        &self,
        source_peer_id: IrysPeerId,
        source_miner_address: IrysAddress,
        block_header: Arc<IrysBlockHeader>,
        data_source_ip: SocketAddr,
        check_signature: bool,
    ) -> GossipResult<()> {
        let block_hash = block_header.block_hash;
        if block_header.poa.chunk.is_none() && block_header.poa_chunk_required() {
            error!("received a block without a POA chunk");
        }
        debug!(
            "Node {}: Gossip block received from peer {}: {} height: {}",
            self.gossip_client.mining_address,
            source_miner_address,
            block_hash,
            block_header.height
        );

        if self.is_block_above_sync_range(block_hash, block_header.height) {
            return Ok(());
        }

        if self.skip_seen_block(&block_hash).await? {
            debug!(
                "Node {}: Block {} height {} seen, not requested, and already known locally, skipping",
                self.gossip_client.mining_address, block_header.block_hash, block_header.height
            );
            return Ok(());
        }

        // Canonical fields and the data-ledger shape are known from the parsed
        // header. Check them before the commitment hash and the signature
        // recovery. Full validation still applies after this handler accepts
        // the header. Sync pulls already ran this via
        // `GossipClient::ensure_authentic_block_header`.
        if check_signature && let Err(error) = block_header_fields_are_canonical(&block_header) {
            warn!(
                "Node: {}: Block {} has non-canonical header fields: {}",
                self.gossip_client.mining_address, block_header.block_hash, error
            );
            self.peer_list.decrease_peer_score_by_peer_id(
                &source_peer_id,
                ScoreDecreaseReason::BogusData("Non-canonical block header fields".into()),
            );
            return Err(GossipError::InvalidData(InvalidDataError::InvalidBlock(
                error.to_string(),
            )));
        }

        // The body pull reads the header's data ledgers, so a header with an
        // unknown or repeated ledger id is rejected before any pull starts.
        // Ledger ids are read by reference. Transaction id lists are not copied
        // before the version 2 admission bounds.
        if let Err(err) = data_ledger_ids_are_known(&block_header) {
            warn!(
                "Node: {}: Block {} has invalid data ledgers: {}",
                self.gossip_client.mining_address, block_header.block_hash, err
            );
            self.peer_list.decrease_peer_score_by_peer_id(
                &source_peer_id,
                ScoreDecreaseReason::BogusData("Invalid block data ledgers".into()),
            );
            return Err(GossipError::InvalidData(InvalidDataError::InvalidBlock(
                err.to_string(),
            )));
        }

        // Admission bounds are the same limits full validation enforces. A
        // failure here is not an invalid signature. Sync pulls already ran
        // this via `GossipClient::ensure_authentic_block_header`.
        if check_signature
            && let Err(error) = block_header.check_v2_admission_bounds(&self.config.consensus)
        {
            warn!(
                "Node: {}: Block {} is outside a version 2 admission bound: {}",
                self.gossip_client.mining_address, block_header.block_hash, error
            );
            self.peer_list.decrease_peer_score_by_peer_id(
                &source_peer_id,
                ScoreDecreaseReason::BogusData(
                    "Version 2 header outside an admission bound".into(),
                ),
            );
            return Err(GossipError::InvalidData(InvalidDataError::InvalidBlock(
                error.to_string(),
            )));
        }

        // Version 2 signs commitments to the PoA chunk through `chunk_hash` and
        // `solution_hash`. This check binds the supplied chunk to `chunk_hash`.
        // A sync pull already ran it on the reply.
        if check_signature && !block_header.is_signature_and_poa_chunk_valid(&self.config.consensus)
        {
            warn!(
                "Node: {}: Block {} has an invalid signature or PoA chunk",
                self.gossip_client.mining_address, block_header.block_hash
            );

            debug!(
                target = "invalid_block_header_json",
                "Invalid block: {:#}",
                &serde_json::to_string(&block_header).unwrap_or_else(|e| format!(
                    // fallback to debug printing the header
                    "error serializing block header: {}\n{:#}",
                    e, block_header
                ))
            );

            self.peer_list.decrease_peer_score_by_peer_id(
                &source_peer_id,
                ScoreDecreaseReason::BogusData("Invalid block signature or PoA chunk".into()),
            );

            return Err(GossipError::InvalidData(
                InvalidDataError::InvalidBlockSignature,
            ));
        }

        // Record block in cache
        self.cache
            .record_seen(source_peer_id, GossipCacheKey::Block(block_hash))?;

        if self.is_block_already_processed(&block_header).await {
            return Ok(());
        }

        // In trusted sync mode, this flag serves two purposes:
        // 1. Restricts peer selection for fetching block bodies to trusted peers only
        // 2. Disables computational heavy block validation during processing
        let skip_block_validation = self.should_skip_block_validation(
            block_header.height,
            source_miner_address,
            data_source_ip.ip(),
        );

        let use_trusted_peers_only = skip_block_validation;
        let skip_validation_for_fast_track = skip_block_validation;

        // Duplicate pulls are accepted. The block pool's dedup stops a second process_block.
        let sealed_block = self
            .pull_block_body(&block_header, use_trusted_peers_only, source_peer_id)
            .await?;

        self.block_pool
            .process_block(Arc::new(sealed_block), skip_validation_for_fast_track)
            .await?;
        Ok(())
    }

    pub async fn handle_block_body(
        &self,
        block_body_request: GossipRequestV2<BlockBody>,
        data_source_ip: SocketAddr,
    ) -> GossipResult<()> {
        let source_peer_id = block_body_request.peer_id;
        let source_miner_address = block_body_request.miner_address;
        let block_body = block_body_request.data;
        let block_hash = block_body.block_hash;

        debug!(
            "Node {}: Gossip block body received from peer {}: {}",
            self.gossip_client.mining_address, source_miner_address, block_hash
        );

        if self.skip_seen_block(&block_hash).await? {
            debug!(
                "Node {}: Block {} seen, not requested, and already known locally, skipping",
                self.gossip_client.mining_address, block_hash
            );
            return Ok(());
        }

        let maybe_header = self.block_pool.get_block_header(&block_hash).await?;

        let block_header = match maybe_header {
            Some(header) => header,
            None => {
                // A hash that failed recently does not wait for a permit.
                self.ensure_header_fetch_not_recently_failed(&block_hash)?;
                let _permit = self
                    .header_fetch_semaphore
                    .acquire()
                    .await
                    .map_err(|e| GossipError::unknown(&e))?;
                // Rechecked after the permit: pushes queued behind a failed fetch of the
                // same hash do not repeat it, and a header that arrived while waiting
                // is used instead of fetched.
                self.ensure_header_fetch_not_recently_failed(&block_hash)?;
                match self.block_pool.get_block_header(&block_hash).await? {
                    Some(header) => header,
                    None => {
                        // When syncing from a trusted peer, we MUST only fetch from trusted peers —
                        // this is a hard security invariant.
                        let fetched = self
                            .fetch_header_with_retries(
                                block_hash,
                                self.sync_state.is_syncing_from_a_trusted_peer(),
                            )
                            .await;
                        if fetched.is_err() {
                            self.failed_header_fetches.insert(block_hash, ());
                        }
                        fetched?
                    }
                }
            }
        };

        if self.is_block_above_sync_range(block_hash, block_header.height) {
            return Ok(());
        }

        if self.is_block_already_processed(&block_header).await {
            return Ok(());
        }

        let skip_block_validation = self.should_skip_block_validation(
            block_header.height,
            source_miner_address,
            data_source_ip.ip(),
        );

        let sealed_block = SealedBlock::new(
            Arc::clone(&block_header),
            block_body,
            self.config.consensus.chain_id,
        )
        .map_err(|e| {
            self.peer_list.decrease_peer_score_by_peer_id(
                &source_peer_id,
                ScoreDecreaseReason::BogusData(format!("{e:?}")),
            );
            GossipError::Internal(InternalGossipError::Unknown(format!(
                "Failed to create SealedBlock: {:?}",
                e
            )))
        })?;

        // Record block in cache only after header/body validation succeeds,
        // so invalid bodies don't poison the duplicate gate.
        self.cache
            .record_seen(source_peer_id, GossipCacheKey::Block(block_hash))?;

        self.block_pool
            .process_block(Arc::new(sealed_block), skip_block_validation)
            .await?;
        Ok(())
    }

    pub async fn pull_block_header(
        &self,
        block_hash: BlockHash,
        use_trusted_peers_only: bool,
    ) -> GossipResult<(IrysPeerId, Arc<IrysBlockHeader>)> {
        debug!(
            "Fetching block header for block {} from the network",
            block_hash
        );

        let pull = self
            .gossip_client
            .pull_block_header_from_network(block_hash, use_trusted_peers_only, &self.peer_list)
            .await;
        let (source_peer_id, _peer_info, irys_block_header) =
            self.resolve_pulled_header("pull_block_header_from_network", block_hash, pull)?;

        debug!(
            "Fetched block header for block {} from peer {}",
            block_hash, source_peer_id
        );

        Ok((source_peer_id, irys_block_header))
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub async fn pull_and_add_execution_payload_to_cache(
        &self,
        evm_block_hash: EvmBlockHash,
        use_trusted_peers_only: bool,
    ) -> GossipResult<()> {
        // The pulled payload is requested: it goes to the requested tier of
        // the cache, and a copy already marked as seen is not skipped.
        self.execution_payload_cache
            .mark_payload_as_requested(evm_block_hash)
            .await;
        let mut last_err = None;
        for attempt in 1..=3 {
            match self
                .gossip_client
                .pull_payload_from_network(evm_block_hash, use_trusted_peers_only, &self.peer_list)
                .await
            {
                Ok((source_peer_id, execution_payload)) => {
                    // Get miner_address from the peer item
                    let miner_address = match self.peer_list.get_peer(&source_peer_id) {
                        Some(peer) => peer.mining_address,
                        None => {
                            last_err = Some(GossipError::InvalidPeer(format!(
                                "Peer not found for peer_id {:?}",
                                source_peer_id
                            )));
                            if attempt < 3 {
                                continue;
                            }
                            return Err(last_err.unwrap());
                        }
                    };
                    if let Err(e) = self
                        .handle_execution_payload(GossipRequestV2 {
                            peer_id: source_peer_id,
                            miner_address,
                            data: execution_payload,
                        })
                        .await
                    {
                        last_err = Some(e);
                        continue;
                    }
                    return Ok(());
                }
                Err(e) => {
                    last_err = Some(GossipError::from(e));
                    if attempt < 3 {
                        continue;
                    }
                }
            }
        }
        let err = last_err.expect("Error must be set after 3 attempts");
        self.sync_state.record_data_pull_error(format!(
            "pull_payload_from_network failed for {}: {:?}",
            evm_block_hash, err
        ));
        Err(err)
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub(crate) async fn handle_execution_payload(
        &self,
        execution_payload_request: GossipRequestV2<Block>,
    ) -> GossipResult<()> {
        let source_peer_id = execution_payload_request.peer_id;
        let evm_block = execution_payload_request.data;

        // Basic validation: ensure the block can be sealed (structure validation)
        let sealed_block = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            evm_block.seal_slow()
        })) {
            Ok(sealed) => sealed,
            Err(_) => {
                return Err(GossipError::InvalidData(
                    InvalidDataError::ExecutionPayloadInvalidStructure,
                ));
            }
        };

        let evm_block_hash = sealed_block.hash();
        let payload_already_seen_before = self
            .cache
            .seen_execution_payload_from_any_peer(&evm_block_hash)?;
        let expecting_payload = self
            .execution_payload_cache
            .is_waiting_for_payload(&evm_block_hash)
            .await;

        if payload_already_seen_before && !expecting_payload {
            debug!(
                "Node {}: Execution payload for EVM block {:?} already seen, and no service requested it to be fetched again, skipping",
                self.gossip_client.mining_address, evm_block_hash
            );
            return Ok(());
        }

        // Additional validation: verify block structure is valid
        let header = sealed_block.header();
        if header.number == 0 && !header.parent_hash.is_zero() {
            return Err(GossipError::InvalidData(
                InvalidDataError::ExecutionPayloadInvalidStructure,
            ));
        }

        // The cache rejects a body that does not match the header. Such a
        // copy is not recorded as seen, so a correct copy with the same hash
        // is still accepted.
        self.execution_payload_cache
            .add_payload_to_cache(sealed_block)
            .await
            .map_err(|err| {
                GossipError::InvalidData(InvalidDataError::ExecutionPayloadBodyMismatch(
                    err.to_string(),
                ))
            })?;

        // Only record as seen after validation and successful cache addition
        self.cache.record_seen(
            source_peer_id,
            GossipCacheKey::ExecutionPayload(evm_block_hash),
        )?;

        debug!(
            "Node {}: Execution payload for EVM block {:?} have been added to the cache",
            self.gossip_client.mining_address, evm_block_hash
        );

        Ok(())
    }

    async fn admit_and_resolve_data_request(
        &self,
        request: &GossipRequestV2<GossipDataRequestV2>,
        duplicate_request_window: Duration,
        label: &str,
    ) -> GossipResult<(Option<GossipDataV2>, RequestCheckResult)> {
        // Check rate limiting and score cap
        let check_result = self
            .data_request_tracker
            .check_request(&request.peer_id, duplicate_request_window);

        if !check_result.should_serve() {
            debug!(
                "Node {}: Rate limiting peer {:?} for {}",
                self.gossip_client.mining_address, request.miner_address, label
            );
            return Err(GossipError::RateLimited);
        }

        let _permit = self.acquire_block_body_permit(&request.data)?;
        let resolved = self
            .resolve_data_request(&request.data, request.miner_address)
            .await?;
        Ok((resolved, check_result))
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub(crate) async fn handle_get_data(
        &self,
        peer_info: &PeerListItem,
        request: GossipRequestV2<GossipDataRequestV2>,
        duplicate_request_window: Duration,
    ) -> GossipResult<bool> {
        let (resolved, check_result) = self
            .admit_and_resolve_data_request(&request, duplicate_request_window, "data request")
            .await?;
        match resolved {
            Some(data) => {
                self.send_gossip_data((&request.peer_id, peer_info), Arc::new(data), &check_result);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Synchronous PullData path used by `handle_pull_data`.
    /// Consults the rate limiter before resolving so PullData honours the same
    /// `RateLimited` contract as the gossip POST path; without this gate,
    /// PullData would be unthrottled even though the HTTP layer advertises
    /// `RejectionReason::RateLimited`.
    #[tracing::instrument(level = "trace", skip_all, err)]
    pub(crate) async fn handle_get_data_sync(
        &self,
        request: GossipRequestV2<GossipDataRequestV2>,
        duplicate_request_window: Duration,
    ) -> GossipResult<Option<GossipDataV2>> {
        let (resolved, _check_result) = self
            .admit_and_resolve_data_request(&request, duplicate_request_window, "pull-data request")
            .await?;
        Ok(resolved)
    }

    pub(crate) fn acquire_block_body_permit(
        &self,
        request: &GossipDataRequestV2,
    ) -> GossipResult<Option<tokio::sync::OwnedSemaphorePermit>> {
        if !matches!(request, GossipDataRequestV2::BlockBody(_)) {
            return Ok(None);
        }
        Arc::clone(&self.block_body_semaphore)
            .try_acquire_owned()
            .map(Some)
            .map_err(|_| GossipError::RateLimited)
    }

    /// Resolves a data request by looking up the requested item locally.
    /// Returns `Some(data)` if found, `None` if the item is not available.
    async fn resolve_data_request(
        &self,
        request: &GossipDataRequestV2,
        requester_address: IrysAddress,
    ) -> GossipResult<Option<GossipDataV2>> {
        match request {
            GossipDataRequestV2::BlockHeader(block_hash) => {
                let maybe_block = self.block_pool.get_block_header(block_hash).await?;
                if let Some(block) = &maybe_block
                    && !block.is_signature_and_poa_chunk_valid(&self.config.consensus)
                {
                    error!(
                        block.hash = ?block.block_hash,
                        "Block pool returned an inauthentic full header"
                    );
                    return Ok(None);
                }
                Ok(maybe_block.map(GossipDataV2::BlockHeader))
            }
            GossipDataRequestV2::BlockBody(block_hash) => {
                debug!(
                    "Node {}: handling block body request for block {:?}",
                    self.gossip_client.mining_address, block_hash
                );
                let maybe_block_body = get_block_body(
                    block_hash,
                    &self.block_pool,
                    &self.mempool,
                    &self.block_tree,
                )
                .await?;
                Ok(maybe_block_body.map(|body| GossipDataV2::BlockBody(Arc::clone(&body))))
            }
            GossipDataRequestV2::ExecutionPayload(evm_block_hash) => {
                debug!(
                    "Node {}: Handling execution payload request for block {:?}",
                    self.gossip_client.mining_address, evm_block_hash
                );
                let maybe_evm_block = self
                    .execution_payload_cache
                    .get_locally_stored_evm_block(evm_block_hash)
                    .await;
                Ok(maybe_evm_block.map(GossipDataV2::ExecutionPayload))
            }
            GossipDataRequestV2::Transaction(tx_id) => {
                debug!(
                    "Node {}: Handling transaction request for tx {:?}",
                    self.gossip_client.mining_address, tx_id
                );

                let vec = vec![*tx_id];
                let mempool_guard = &self.block_pool.mempool_guard;
                let db = &self.block_pool.db;

                // Try commitment txs first
                match get_commitment_tx_in_parallel(&vec, mempool_guard, db).await {
                    Ok(mut result) => {
                        if let Some(tx) = result.pop() {
                            return Ok(Some(GossipDataV2::CommitmentTransaction(tx)));
                        }
                    }
                    Err(e) => {
                        warn!(
                            "Node {}: Failed to retrieve commitment tx {} for peer {}: {}",
                            self.gossip_client.mining_address, tx_id, requester_address, e
                        );
                    }
                }

                // Try data txs
                match get_data_tx_in_parallel(vec, mempool_guard, db).await {
                    Ok(mut result) => {
                        if let Some(tx) = result.pop() {
                            return Ok(Some(GossipDataV2::Transaction(tx)));
                        }
                    }
                    Err(e) => {
                        warn!(
                            "Node {}: Failed to retrieve data tx {} for peer {}: {}",
                            self.gossip_client.mining_address, tx_id, requester_address, e
                        );
                    }
                }

                Ok(None)
            }
            // Generic gossip pulls do not serve chunk bodies.
            // The dedicated chunk-fetch route applies its own limits and proof claim.
            GossipDataRequestV2::Chunk(_chunk_key) => Ok(None),
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    pub(crate) async fn handle_get_stake_and_pledge_whitelist(
        &self,
    ) -> GossipResult<Vec<IrysAddress>> {
        let whitelist = self
            .mempool
            .get_stake_and_pledge_whitelist()
            .await
            .map_err(|e| {
                GossipError::Internal(InternalGossipError::Unknown(format!(
                    "get_stake_and_pledge_whitelist() errored: {}",
                    e
                )))
            })?;
        Ok(whitelist.into_iter().collect())
    }

    #[tracing::instrument(level = "trace", skip_all, err)]
    pub(crate) async fn pull_and_process_stake_and_pledge_whitelist(&self) -> GossipResult<()> {
        let allowed_miner_addresses = self
            .gossip_client
            .clone()
            .stake_and_pledge_whitelist(&self.peer_list)
            .await?;

        self.mempool
            .update_stake_and_pledge_whitelist(HashSet::from_iter(
                allowed_miner_addresses.into_iter(),
            ))
            .await
            .map_err(|e| {
                GossipError::Internal(InternalGossipError::Unknown(format!(
                    "get_stake_and_pledge_whitelist() errored: {}",
                    e
                )))
            })
    }

    fn send_gossip_data(
        &self,
        peer: (&IrysPeerId, &PeerListItem),
        data: Arc<GossipDataV2>,
        check_result: &RequestCheckResult,
    ) {
        if check_result.should_update_score() {
            self.gossip_client
                .send_data_and_update_score_for_request(peer, data, &self.peer_list);
        } else {
            self.gossip_client
                .send_data_without_score_update(peer, data);
        }
    }

    fn should_skip_block_validation(
        &self,
        block_height: u64,
        source_miner_address: IrysAddress,
        data_source_ip: std::net::IpAddr,
    ) -> bool {
        self.sync_state.is_syncing_from_a_trusted_peer()
            && self
                .sync_state
                .is_in_trusted_sync_range(block_height as usize)
            && self
                .peer_list
                .is_a_trusted_peer(source_miner_address, data_source_ip)
    }

    /// Fetches a block header from the network with retries.
    ///
    /// The client already rejects a header whose signature or PoA chunk does not
    /// check. This function checks the canonical fields of a header the client accepted.
    async fn fetch_header_with_retries(
        &self,
        block_hash: BlockHash,
        use_trusted_peers_only: bool,
    ) -> GossipResult<Arc<IrysBlockHeader>> {
        let mut fetched_header = None;
        let mut failed_attempts: Vec<(Option<IrysPeerId>, GossipError)> = Vec::new();

        for attempt in 1..=HEADER_AND_BODY_RETRIES {
            match self
                .pull_block_header(block_hash, use_trusted_peers_only)
                .await
            {
                Ok((source_peer_id, header)) => {
                    if let Err(error) = block_header_fields_are_canonical(&header) {
                        warn!(
                            "Node: {}: Block {} fetched from {} has non-canonical header fields: {} (attempt {}/{})",
                            self.gossip_client.mining_address,
                            header.block_hash,
                            source_peer_id,
                            error,
                            attempt,
                            HEADER_AND_BODY_RETRIES
                        );
                        self.peer_list.decrease_peer_score_by_peer_id(
                            &source_peer_id,
                            ScoreDecreaseReason::BogusData(
                                "Non-canonical block header fields".into(),
                            ),
                        );
                        failed_attempts.push((
                            Some(source_peer_id),
                            GossipError::InvalidData(InvalidDataError::InvalidBlock(
                                error.to_string(),
                            )),
                        ));
                        continue;
                    }
                    fetched_header = Some(header);
                    break;
                }
                Err(e) => {
                    let should_retry = should_continue_header_outer_retry(&e);
                    debug!(
                        "Node {}: Failed to pull block header for {} (attempt {}/{}): {}",
                        self.gossip_client.mining_address,
                        block_hash,
                        attempt,
                        HEADER_AND_BODY_RETRIES,
                        e
                    );
                    failed_attempts.push((None, e));
                    if !should_retry {
                        debug!(
                            "Node {}: short-circuiting outer header retry for block {} (no peers available)",
                            self.gossip_client.mining_address, block_hash
                        );
                        break;
                    }
                }
            }
        }

        match fetched_header {
            Some(h) => Ok(h),
            None => {
                let failure_summary = format_failure_summary("block header", &failed_attempts);
                Err(GossipError::Internal(InternalGossipError::Unknown(
                    failure_summary,
                )))
            }
        }
    }

    pub async fn pull_block_body(
        &self,
        header: &Arc<IrysBlockHeader>,
        use_trusted_peers_only: bool,
        source_peer_id: IrysPeerId,
    ) -> GossipResult<SealedBlock> {
        // Try fetching from the source peer first (the peer that sent us the header)
        if let Some(body) = self
            .try_fetch_body_from_source(header, source_peer_id)
            .await
        {
            return Ok(body);
        }

        debug!(
            "Fetching block body for block {} height {} from the network",
            header.block_hash, header.height
        );

        self.fetch_block_body_from_network_with_retries(header, use_trusted_peers_only)
            .await
    }

    /// Attempts to fetch the block body from the peer that originally sent us the header.
    /// Returns `Some(sealed_block)` on success, `None` on any failure.
    async fn try_fetch_body_from_source(
        &self,
        header: &Arc<IrysBlockHeader>,
        source_peer_id: IrysPeerId,
    ) -> Option<SealedBlock> {
        let block_hash = header.block_hash;
        let source_peer_item = self.peer_list.get_peer(&source_peer_id)?;

        debug!(
            "Trying to fetch block body for block {} height {} from source peer {}",
            block_hash, header.height, source_peer_id
        );
        let source_peer = (source_peer_id, source_peer_item);
        match self
            .gossip_client
            .pull_block_body_from_peer(header, &source_peer, &self.peer_list)
            .await
        {
            Ok((_peer_id, sealed_block)) => {
                debug!(
                    "Fetched block body for block {} height {} from source peer {}",
                    block_hash, header.height, source_peer_id
                );
                return Some(sealed_block);
            }
            Err(PeerNetworkError::InvalidBlockBody { peer_id, reason }) => {
                warn!(
                    "Source peer {} served invalid block body for block {} height {}: {}",
                    peer_id, block_hash, header.height, reason
                );
                self.peer_list.decrease_peer_score_by_peer_id(
                    &peer_id,
                    ScoreDecreaseReason::BogusData(reason),
                );
            }
            Err(e) => {
                debug!(
                    "Failed to fetch block body from source peer {} for block {} height {}: {}",
                    source_peer_id, block_hash, header.height, e
                );
            }
        }

        None
    }

    /// Fetches a block body from the network with retries, validating tx IDs on each attempt.
    async fn fetch_block_body_from_network_with_retries(
        &self,
        header: &Arc<IrysBlockHeader>,
        use_trusted_peers_only: bool,
    ) -> GossipResult<SealedBlock> {
        let block_hash = header.block_hash;
        let mut failed_attempts: Vec<(Option<IrysPeerId>, GossipError)> = Vec::new();

        for attempt in 1..=HEADER_AND_BODY_RETRIES {
            match self
                .gossip_client
                .pull_block_body_from_network(
                    Arc::clone(header),
                    use_trusted_peers_only,
                    &self.peer_list,
                )
                .await
            {
                Ok((body_source_peer, sealed_block)) => {
                    debug!(
                        "Fetched block body for block {} height {} from peer {:?}",
                        block_hash, header.height, body_source_peer
                    );
                    return Ok(sealed_block);
                }
                Err(PeerNetworkError::InvalidBlockBody { peer_id, reason }) => {
                    warn!(
                        "Node {}: Peer {} served invalid block body for block {} height {} (attempt {}/{}): {}",
                        self.gossip_client.mining_address,
                        peer_id,
                        block_hash,
                        header.height,
                        attempt,
                        HEADER_AND_BODY_RETRIES,
                        reason
                    );
                    self.peer_list.decrease_peer_score_by_peer_id(
                        &peer_id,
                        ScoreDecreaseReason::BogusData(reason.clone()),
                    );
                    let error = GossipError::Internal(InternalGossipError::Unknown(reason));
                    failed_attempts.push((Some(peer_id), error));
                }
                Err(e) => {
                    let should_retry = should_continue_outer_retry(&e);
                    let error = GossipError::from(e);
                    debug!(
                        "Node {}: Failed to pull block body for {} height {} (attempt {}/{}): {}",
                        self.gossip_client.mining_address,
                        block_hash,
                        header.height,
                        attempt,
                        HEADER_AND_BODY_RETRIES,
                        error
                    );
                    failed_attempts.push((None, error));
                    if !should_retry {
                        debug!(
                            "Node {}: short-circuiting outer body-pull retry for block {} (no peers available)",
                            self.gossip_client.mining_address, block_hash
                        );
                        break;
                    }
                }
            }
        }

        let failure_summary = format_failure_summary("block body", &failed_attempts);
        Err(GossipError::Internal(InternalGossipError::Unknown(
            failure_summary,
        )))
    }
}

async fn get_block_body<M: MempoolFacade, B: BlockDiscoveryFacade>(
    block_hash: &BlockHash,
    block_pool: &BlockPool<B, M>,
    mempool: &M,
    block_tree: &BlockTreeReadGuard,
) -> GossipResult<Option<Arc<BlockBody>>> {
    // Check the pool caches (in-flight + recently-processed)
    if let Some(block_body) = block_pool.get_cached_block_body(block_hash).await {
        return Ok(Some(block_body));
    }

    // Check the block tree (code block to drop the guard)
    {
        let from_tree = block_tree.read().get_sealed_block(block_hash);
        if let Some(sealed) = from_tree {
            return Ok(Some(Arc::new(sealed.to_block_body())));
        }
    }

    // Expensive path: reconstruct from mempool/DB
    let maybe_block_header = block_pool.get_block_header(block_hash).await?;
    if let Some(block_header) = &maybe_block_header {
        let mempool_guard = mempool.get_internal_read_guard().await.map_err(|err| {
            GossipError::Internal(InternalGossipError::Unknown(format!(
                "Mempool unavailable to build block body for block {}: {}",
                block_hash, err
            )))
        })?;
        let block_body = build_block_body_for_processed_block_header(
            block_header,
            &mempool_guard,
            &block_pool.db,
        )
        .await
        .map_err(|err| {
            error!(
                "Error building block body for block {:?}: {:?}",
                block_hash, err
            );
            GossipError::Internal(InternalGossipError::Unknown(format!(
                "Error building block body for block {}: {}",
                block_hash, err
            )))
        })?;
        debug!("Successfully built block body for block {:?}", block_hash);
        Ok(Some(Arc::new(block_body)))
    } else {
        warn!(
            "Didn't find the block header to build the block body for the block {:?}",
            block_hash
        );
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SyncChainServiceMessage;
    use crate::block_pool::BlockRemovalReason;
    use crate::tests::util::{
        BlockDiscoveryStub, FakeGossipServer, MempoolStub, data_handler_stub_with_sync,
        peer_list_item,
    };
    use crate::types::GossipResponse;
    use irys_actors::ChunkIngressMessage;
    use irys_database::{DatabaseProvider, DatabaseProviderTestExt as _};
    use irys_domain::PeerList;
    use irys_domain::chain_sync_state::ChainSyncState;
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_testing_utils::tempfile::TempDir;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::ingress::{IngressProof, IngressProofV2};
    use irys_types::v2::GossipDataV2;
    use irys_types::{
        Base64, BlockBody, Config, DataRoot, H256, H256List, IrysAddress, IrysBlockHeader,
        IrysPeerId, IrysSignature, NodeConfig, PeerAddress, PeerNetworkError, PeerScore,
        SealedBlock, Signature, TxChunkOffset, hash_sha256,
    };
    use irys_utils::circuit_breaker::CircuitBreakerConfig;
    use reth::primitives::proofs::calculate_ommers_root;
    use reth::primitives::{Header, SignedTransaction as _};
    use reth::revm::primitives::B256;
    use reth_ethereum_primitives::{BlockBody as EvmBlockBody, TransactionSigned};
    use rstest::rstest;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;
    use tokio::sync::mpsc::UnboundedReceiver;

    type TestHandler = GossipDataHandler<MempoolStub, BlockDiscoveryStub>;

    const WINDOW: Duration = Duration::from_secs(10);

    struct TestEnv {
        _dir: TempDir,
        peer_list: PeerList,
        handler: Arc<TestHandler>,
        sync_rx: UnboundedReceiver<SyncChainServiceMessage>,
    }

    impl TestEnv {
        fn new() -> Self {
            Self::with_config(|_| {})
        }

        fn with_config(configure: impl FnOnce(&mut NodeConfig)) -> Self {
            let dir = TempDirBuilder::new().with_tracing().build();
            let mut nc = NodeConfig::testing();
            nc.base_directory = dir.path().to_path_buf();
            configure(&mut nc);
            let config = Config::new_with_random_peer_id(nc);
            let db = DatabaseProvider::for_testing(
                &config.node_config.base_directory,
                &config.node_config.irys_cache_data_dir(),
            )
            .unwrap();
            let peer_list = PeerList::test_mock().unwrap();
            let (handler, sync_rx) = data_handler_stub_with_sync(
                &config,
                &peer_list,
                db,
                ChainSyncState::new(false, false),
            );
            Self {
                _dir: dir,
                peer_list,
                handler,
                sync_rx,
            }
        }

        fn add_peer(&self, byte: u8, addr: SocketAddr, online: bool) -> IrysPeerId {
            let peer = peer_list_item(byte, addr, online, PeerScore::INITIAL);
            let id = peer.peer_id;
            self.peer_list.add_or_update_peer(peer, true);
            id
        }

        async fn send_header(
            &self,
            byte: u8,
            header: Arc<IrysBlockHeader>,
            addr: SocketAddr,
        ) -> GossipResult<()> {
            let miner = IrysAddress::repeat_byte(byte);
            self.handler
                .handle_block_header(IrysPeerId::from(miner), miner, header, addr)
                .await
        }

        fn set_header_sem(&mut self, permits: usize) {
            Arc::get_mut(&mut self.handler)
                .unwrap()
                .header_fetch_semaphore = Arc::new(tokio::sync::Semaphore::new(permits));
        }

        fn peer_score(&self, pid: &IrysPeerId) -> u16 {
            self.peer_list.get_peer(pid).unwrap().reputation_score.get()
        }
    }

    fn loaded_wait(base_secs: u64) -> Duration {
        let scale = if std::env::var_os("LLVM_PROFILE_FILE").is_some() {
            3
        } else {
            1
        };
        Duration::from_secs(base_secs.saturating_mul(scale))
    }

    fn dummy_addr() -> SocketAddr {
        SocketAddr::from(([127, 0, 0, 1], 9))
    }

    fn counting_pull_server(
        f: impl Fn(GossipDataRequestV2) -> GossipResponse<Option<GossipDataV2>> + Send + Sync + 'static,
    ) -> (SocketAddr, Arc<AtomicUsize>) {
        let pulls = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&pulls);
        let srv = FakeGossipServer::new();
        srv.set_on_pull_data_request(move |req| {
            hits.fetch_add(1, Ordering::SeqCst);
            f(req)
        });
        (srv.spawn(), pulls)
    }

    fn gated_body_server(
        header: Option<Arc<IrysBlockHeader>>,
    ) -> (
        SocketAddr,
        std::sync::mpsc::SyncSender<()>,
        Arc<AtomicUsize>,
    ) {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let gate = Arc::new(std::sync::Mutex::new(Some(rx)));
        let pulls = Arc::new(AtomicUsize::new(0));
        let p_cb = Arc::clone(&pulls);
        let srv = FakeGossipServer::new();
        srv.set_on_pull_data_request(move |req| {
            if !matches!(req, GossipDataRequestV2::BlockBody(_)) {
                return GossipResponse::Accepted(None);
            }
            if p_cb.fetch_add(1, Ordering::SeqCst) == 0
                && let Some(rx) = gate.lock().unwrap().take()
            {
                let _ = rx.recv_timeout(loaded_wait(90));
            }
            header
                .as_ref()
                .map_or(GossipResponse::Accepted(None), |h| body_for(h))
        });
        (srv.spawn(), tx, pulls)
    }

    fn header_server(
        header: &Arc<IrysBlockHeader>,
        available: Arc<AtomicBool>,
    ) -> (SocketAddr, Arc<AtomicUsize>) {
        let pulls = Arc::new(AtomicUsize::new(0));
        let (hits, served) = (Arc::clone(&pulls), Arc::clone(header));
        let srv = FakeGossipServer::new();
        srv.set_on_pull_data_request(move |req| match req {
            GossipDataRequestV2::BlockHeader(h) if h == served.block_hash => {
                hits.fetch_add(1, Ordering::SeqCst);
                if available.load(Ordering::SeqCst) {
                    GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&served))))
                } else {
                    GossipResponse::Accepted(None)
                }
            }
            _ => GossipResponse::Accepted(None),
        });
        (srv.spawn(), pulls)
    }

    fn orphan_header() -> Arc<IrysBlockHeader> {
        let mut h = irys_testing_utils::new_mock_signed_header();
        h.height = 1;
        h.previous_block_hash = H256::random();
        h.test_sign();
        Arc::new(h)
    }

    fn signed_orphan(config: &Config) -> Arc<IrysBlockHeader> {
        Arc::new(
            crate::BlockStatusProvider::produce_mock_chain(1, None, &config.consensus)
                .pop()
                .unwrap(),
        )
    }

    fn signed_v2_header() -> IrysBlockHeader {
        let mut h = match irys_testing_utils::new_mock_signed_header() {
            IrysBlockHeader::V1(inner) => IrysBlockHeader::V2(inner),
            IrysBlockHeader::V2(_) => unreachable!(),
        };
        h.height = 1;
        h.previous_block_hash = H256::random();
        let chunk = vec![0xA5; 32];
        h.chunk_hash = H256::from(hash_sha256(&chunk));
        h.poa.chunk = Some(Base64(chunk));
        h.test_sign();
        h
    }

    fn seal(h: &Arc<IrysBlockHeader>) -> Arc<SealedBlock> {
        Arc::new(
            SealedBlock::new(
                Arc::clone(h),
                BlockBody {
                    block_hash: h.block_hash,
                    ..Default::default()
                },
                irys_types::ConsensusConfig::testing().chain_id,
            )
            .unwrap(),
        )
    }

    fn body_for(h: &IrysBlockHeader) -> GossipResponse<Option<GossipDataV2>> {
        GossipResponse::Accepted(Some(GossipDataV2::BlockBody(Arc::new(BlockBody {
            block_hash: h.block_hash,
            data_transactions: vec![],
            commitment_transactions: vec![],
        }))))
    }

    fn pushed_body(block_hash: BlockHash, byte: u8) -> GossipRequestV2<BlockBody> {
        let miner = IrysAddress::repeat_byte(byte);
        GossipRequestV2 {
            peer_id: IrysPeerId::from(miner),
            miner_address: miner,
            data: BlockBody {
                block_hash,
                data_transactions: vec![],
                commitment_transactions: vec![],
            },
        }
    }

    fn record_block_seen(h: &TestHandler, hash: BlockHash) {
        h.cache
            .record_seen(
                IrysPeerId::from(IrysAddress::repeat_byte(0x11)),
                GossipCacheKey::Block(hash),
            )
            .unwrap();
    }

    fn assert_reprocess_for(msg: SyncChainServiceMessage, expected: BlockHash) {
        assert!(
            matches!(msg, SyncChainServiceMessage::AttemptReprocessingBlock(h) if h == expected),
            "{msg:?}"
        );
    }

    #[test]
    fn pure_helper_invariants() {
        let body = UnpackedChunk {
            data_root: DataRoot(H256::repeat_byte(0x11)),
            data_size: 64,
            data_path: Base64(vec![1, 2, 3]),
            bytes: Base64(vec![4; 32]),
            tx_offset: TxChunkOffset::from(1),
        };
        let claim = crate::wire_types::ChunkAnnouncement::from(&body);
        let geom = irys_types::data_tree::Geometry::TESTING;
        assert!(body_matches_claim(&body, &claim));
        assert_eq!(announced_chunk_key(&claim, &geom), body.chunk_key(&geom));
        for mismatch in [
            crate::wire_types::ChunkAnnouncement {
                data_root: DataRoot(H256::repeat_byte(0x22)),
                ..claim
            },
            crate::wire_types::ChunkAnnouncement {
                data_size: claim.data_size - 1,
                ..claim
            },
            crate::wire_types::ChunkAnnouncement {
                tx_offset: TxChunkOffset::from(0),
                ..claim
            },
            crate::wire_types::ChunkAnnouncement {
                chunk_path_hash: H256::repeat_byte(0xFF),
                ..claim
            },
        ] {
            assert!(!body_matches_claim(&body, &mismatch));
        }

        assert_eq!(jittered_fetch_delay(Duration::ZERO), Duration::ZERO);
        for _ in 0..100 {
            let d = jittered_fetch_delay(Duration::from_millis(500));
            assert!(d >= Duration::from_millis(250) && d <= Duration::from_millis(750));
        }

        assert!(!should_continue_outer_retry(
            &PeerNetworkError::NoPeersAvailable
        ));
        assert!(should_continue_outer_retry(
            &PeerNetworkError::FailedToRequestData("transient".into())
        ));
        assert!(!should_continue_header_outer_retry(
            &GossipError::PeerNetwork(PeerNetworkError::NoPeersAvailable)
        ));
        assert!(should_continue_header_outer_retry(&GossipError::Network(
            "transient".into()
        )));
        assert_eq!(
            block_body_serve_semaphore(0).available_permits(),
            tokio::sync::Semaphore::MAX_PERMITS
        );
    }

    fn cap_peer() -> PeerListItem {
        let miner = IrysAddress::repeat_byte(9);
        let addr: SocketAddr = "127.0.0.1:1".parse().unwrap();
        PeerListItem {
            peer_id: IrysPeerId::from(miner),
            mining_address: miner,
            reputation_score: PeerScore::new(100),
            address: PeerAddress {
                gossip: addr,
                api: addr,
                execution: Default::default(),
            },
            is_online: true,
            ..Default::default()
        }
    }

    fn data_req(data: GossipDataRequestV2) -> GossipRequestV2<GossipDataRequestV2> {
        let miner = IrysAddress::repeat_byte(9);
        GossipRequestV2 {
            peer_id: IrysPeerId::from(miner),
            miner_address: miner,
            data,
        }
    }

    #[tokio::test]
    async fn block_body_serve_cap_permit_lifecycle() {
        let env = TestEnv::with_config(|c| c.p2p_gossip.max_concurrent_block_body_serves = 1);
        let peer = cap_peer();
        let body_req = || data_req(GossipDataRequestV2::BlockBody(BlockHash::repeat_byte(0xAB)));
        let tx_req = || data_req(GossipDataRequestV2::Transaction(H256::repeat_byte(0x22)));

        let held = env
            .handler
            .block_body_semaphore
            .clone()
            .try_acquire_owned()
            .unwrap();
        assert!(matches!(
            env.handler.handle_get_data_sync(body_req(), WINDOW).await,
            Err(GossipError::RateLimited)
        ));
        assert!(matches!(
            env.handler.handle_get_data(&peer, body_req(), WINDOW).await,
            Err(GossipError::RateLimited)
        ));
        assert!(
            env.handler
                .handle_get_data_sync(tx_req(), WINDOW)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            !env.handler
                .handle_get_data(&peer, tx_req(), WINDOW)
                .await
                .unwrap()
        );
        assert_eq!(env.handler.block_body_semaphore.available_permits(), 0);

        drop(held);
        assert!(
            env.handler
                .handle_get_data_sync(body_req(), WINDOW)
                .await
                .unwrap()
                .is_none()
        );
        assert_eq!(env.handler.block_body_semaphore.available_permits(), 1);

        let r = body_req();
        let res: GossipResult<()> = async {
            let _p = env.handler.acquire_block_body_permit(&r.data)?;
            Err(GossipError::Internal(InternalGossipError::Unknown(
                "boom".into(),
            )))
        }
        .await;
        assert!(matches!(res, Err(GossipError::Internal(_))));
        assert_eq!(env.handler.block_body_semaphore.available_permits(), 1);

        let h = Arc::clone(&env.handler);
        let (tx, rx) = tokio::sync::oneshot::channel();
        let task = tokio::spawn(async move {
            let _p = h
                .acquire_block_body_permit(&body_req().data)
                .unwrap()
                .unwrap();
            tx.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        rx.await.unwrap();
        assert_eq!(env.handler.block_body_semaphore.available_permits(), 0);
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(env.handler.block_body_semaphore.available_permits(), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn admitted_body_serve_holds_the_permit_until_resolve_finishes() {
        let env = TestEnv::with_config(|c| c.p2p_gossip.max_concurrent_block_body_serves = 1);
        let body_req = || data_req(GossipDataRequestV2::BlockBody(BlockHash::repeat_byte(0xAB)));
        let tree = env.handler.block_tree.clone();
        let ((l_tx, l_rx), (r_tx, r_rx)) = (std::sync::mpsc::channel(), std::sync::mpsc::channel());
        let locker = std::thread::spawn(move || {
            let _g = tree.write();
            l_tx.send(()).unwrap();
            let _ = r_rx.recv();
        });
        l_rx.recv().unwrap();

        let h = Arc::clone(&env.handler);
        let in_flight =
            tokio::spawn(async move { h.handle_get_data_sync(body_req(), WINDOW).await });
        tokio::time::timeout(Duration::from_secs(5), async {
            while env.handler.block_body_semaphore.available_permits() != 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();

        assert!(matches!(
            env.handler
                .handle_get_data(&cap_peer(), body_req(), WINDOW)
                .await,
            Err(GossipError::RateLimited)
        ));
        let cloned = env.handler.as_ref().clone();
        assert!(matches!(
            cloned.handle_get_data_sync(body_req(), WINDOW).await,
            Err(GossipError::RateLimited)
        ));

        r_tx.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_secs(5), in_flight)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .is_none()
        );
        assert_eq!(env.handler.block_body_semaphore.available_permits(), 1);
        locker.join().unwrap();
    }

    #[rstest]
    #[case::changed_v2_poa_chunk(true, 0x63)]
    #[case::missing_v2_poa_chunk(false, 0x64)]
    #[tokio::test]
    async fn invalid_v2_poa_chunk_does_not_block_honest_header(
        #[case] mutate_chunk: bool,
        #[case] byte: u8,
    ) {
        let env = TestEnv::new();
        let honest = signed_v2_header();
        let mut invalid = honest.clone();
        invalid.poa.chunk = mutate_chunk.then(|| Base64(vec![0x5A; 32]));
        assert!(
            invalid.is_signature_valid(irys_types::ConsensusConfig::testing().chain_id)
                && !invalid.is_signature_and_poa_chunk_valid(&env.handler.config.consensus)
        );

        let (addr, pulls) = counting_pull_server(|_| GossipResponse::Accepted(None));
        let pid = env.add_peer(byte, addr, true);

        let rej = env.send_header(byte, Arc::new(invalid), addr).await;
        assert!(matches!(
            rej,
            Err(GossipError::InvalidData(
                InvalidDataError::InvalidBlockSignature
            ))
        ));
        assert!(
            !env.handler
                .cache
                .seen_block_from_any_peer(&honest.block_hash)
                .unwrap()
        );
        assert!(
            !env.handler
                .block_pool
                .contains_block(&honest.block_hash)
                .await
        );
        assert_eq!(pulls.load(Ordering::SeqCst), 0);
        assert!(env.peer_score(&pid) < PeerScore::INITIAL);

        let _ = env.send_header(byte, Arc::new(honest), addr).await;
        assert!(pulls.load(Ordering::SeqCst) > 0);
    }

    #[tokio::test]
    async fn header_authenticity_serving_v1_ledgers_and_non_canonical_twin() {
        let env = TestEnv::new();
        let (addr, pulls) = counting_pull_server(|_| GossipResponse::Accepted(None));
        env.add_peer(0x61, addr, true);

        // 1. Stored inauthentic V2 header is not served
        let mut bad_v2 = signed_v2_header();
        bad_v2.poa.chunk = Some(Base64(vec![0x5A; 32]));
        let bad_v2 = Arc::new(bad_v2);
        env.handler
            .block_pool
            .test_insert_block_into_cache(seal(&bad_v2), false)
            .await;
        assert!(
            env.handler
                .block_pool
                .get_block_header(&bad_v2.block_hash)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            env.handler
                .resolve_data_request(
                    &GossipDataRequestV2::BlockHeader(bad_v2.block_hash),
                    IrysAddress::repeat_byte(0x66)
                )
                .await
                .unwrap()
                .is_none()
        );

        // 2. Invalid data ledgers (unknown & duplicate) rejected before body pull
        for ledger_ids in [vec![99_u32], vec![0, 0]] {
            let mut h = irys_testing_utils::new_mock_signed_header();
            h.height = 1;
            h.previous_block_hash = H256::random();
            h.data_ledgers = ledger_ids
                .into_iter()
                .map(|ledger_id| irys_types::DataTransactionLedger {
                    ledger_id,
                    ..Default::default()
                })
                .collect();
            h.test_sign();
            assert!(matches!(
                env.send_header(0x61, Arc::new(h), addr).await,
                Err(GossipError::InvalidData(_))
            ));
            assert_eq!(pulls.load(Ordering::SeqCst), 0);
        }

        // 3. Non-canonical twin does not poison seen cache or block honest copy
        let mut honest = irys_testing_utils::new_mock_signed_header();
        honest.height = 1;
        honest.previous_block_hash = H256::random();
        honest.poa.ledger_id = Some(irys_types::DataLedger::Publish.into());
        honest.poa.tx_path = Some(Base64(vec![1, 2, 3]));
        honest.poa.data_path = Some(Base64(vec![4, 5, 6]));
        honest.test_sign();
        let mut twin = honest.clone();
        twin.poa.ledger_id = None;
        assert!(twin.is_signature_valid(irys_types::ConsensusConfig::testing().chain_id));
        assert!(matches!(
            env.send_header(0x61, Arc::new(twin), addr).await,
            Err(GossipError::InvalidData(_))
        ));
        assert!(
            !env.handler
                .cache
                .seen_block_from_any_peer(&honest.block_hash)
                .unwrap()
                && pulls.load(Ordering::SeqCst) == 0
        );
        let _ = env.send_header(0x61, Arc::new(honest), addr).await;
        let after_twin = pulls.load(Ordering::SeqCst);
        assert!(after_twin > 0);

        // 4. V1 header authenticity still uses signature
        let mut v1 = irys_testing_utils::new_mock_signed_header();
        v1.height = 1;
        v1.previous_block_hash = H256::random();
        v1.poa.chunk = Some(Base64(vec![0x11; 32]));
        v1.chunk_hash = H256::repeat_byte(0x22);
        v1.test_sign();
        assert!(matches!(v1, IrysBlockHeader::V1(_)));
        assert_eq!(
            v1.is_signature_and_poa_chunk_valid(&env.handler.config.consensus),
            v1.is_signature_valid(irys_types::ConsensusConfig::testing().chain_id)
        );
        let _ = env.send_header(0x61, Arc::new(v1), addr).await;
        assert!(pulls.load(Ordering::SeqCst) > after_twin);
    }

    #[tokio::test]
    async fn failed_body_pull_recovery_and_open_breaker_source_pull() {
        let env = TestEnv::new();
        let header = orphan_header();
        let hash = header.block_hash;

        let (addr_a, _) = counting_pull_server(|_| GossipResponse::Accepted(None));
        env.add_peer(0x41, addr_a, true);
        assert!(
            env.send_header(0x41, Arc::clone(&header), addr_a)
                .await
                .is_err()
        );
        assert!(!env.handler.block_pool.contains_block(&hash).await);

        let served = Arc::clone(&header);
        let (addr_b, b_pulls) = counting_pull_server(move |_| body_for(&served));
        env.add_peer(0x42, addr_b, true);
        env.send_header(0x42, Arc::clone(&header), addr_b)
            .await
            .unwrap();
        assert_eq!(b_pulls.load(Ordering::SeqCst), 1);
        assert!(env.handler.block_pool.contains_block(&hash).await);

        let (addr_c, c_pulls) = counting_pull_server(|_| GossipResponse::Accepted(None));
        env.add_peer(0x43, addr_c, true);
        env.send_header(0x43, header, addr_c).await.unwrap();
        assert_eq!(c_pulls.load(Ordering::SeqCst), 0);

        // Open breaker still admits source-peer body pull, closes breaker, marks online
        let mut env2 = TestEnv::new();
        let u = Arc::get_mut(&mut env2.handler).unwrap();
        u.gossip_client = GossipClient::with_circuit_breaker_config(
            Duration::from_secs(5),
            u.gossip_client.mining_address,
            u.gossip_client.peer_id,
            &irys_types::ConsensusConfig::testing(),
            CircuitBreakerConfig::p2p_defaults(),
            tokio::runtime::Handle::current(),
            irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
        );
        let h2 = orphan_header();
        let served2 = Arc::clone(&h2);
        let (addr, pulls) = counting_pull_server(move |_| body_for(&served2));
        let pid = env2.add_peer(0x51, addr, false);
        for _ in 0..5 {
            env2.handler
                .gossip_client
                .circuit_breaker()
                .record_failure(&pid);
        }
        assert!(
            !env2
                .handler
                .gossip_client
                .circuit_breaker()
                .would_allow(&pid)
        );
        env2.send_header(0x51, h2, addr).await.unwrap();
        assert!(pulls.load(Ordering::SeqCst) >= 1);
        let m = env2.handler.gossip_client.circuit_breaker().metrics();
        assert_eq!((m.open_count, m.half_open_count), (0, 0));
        assert!(env2.peer_list.get_peer(&pid).unwrap().is_online);
    }

    #[tokio::test]
    async fn body_posted_during_in_flight_pull_and_concurrent_header_arrivals() {
        // 1. Body POSTed during in-flight pull is still processed
        {
            let env = TestEnv::new();
            let header = orphan_header();
            let (addr_a, rel_a, a_pulls) = gated_body_server(None);
            let pid_a = env.add_peer(0x91, addr_a, true);
            let (addr_h, _) = header_server(&header, Arc::new(AtomicBool::new(true)));
            env.add_peer(0x92, addr_h, true);

            let (h1, hdr1) = (Arc::clone(&env.handler), Arc::clone(&header));
            let first = tokio::spawn(async move {
                h1.handle_block_header(pid_a, IrysAddress::repeat_byte(0x91), hdr1, addr_a)
                    .await
            });
            let t0 = tokio::time::Instant::now();
            while a_pulls.load(Ordering::SeqCst) == 0 {
                assert!(!first.is_finished() && t0.elapsed() < loaded_wait(30));
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::timeout(
                loaded_wait(30),
                env.handler
                    .handle_block_body(pushed_body(header.block_hash, 0x92), addr_h),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(
                env.handler
                    .block_pool
                    .contains_block(&header.block_hash)
                    .await
            );
            rel_a.send(()).unwrap();
            let _ = tokio::time::timeout(loaded_wait(30), first)
                .await
                .unwrap()
                .unwrap();
        }

        // 2. Concurrent header arrivals both pull; pool processes once; 3rd arrival skips
        {
            let env = TestEnv::new();
            let header = orphan_header();
            let (addr_a, rel_a, a_pulls) = gated_body_server(Some(Arc::clone(&header)));
            let (addr_b, rel_b, b_pulls) = gated_body_server(Some(Arc::clone(&header)));
            let (pid_a, pid_b) = (
                env.add_peer(0xB1, addr_a, true),
                env.add_peer(0xB2, addr_b, true),
            );

            let spawn_arr = |pid, byte, addr| {
                let (h, hdr) = (Arc::clone(&env.handler), Arc::clone(&header));
                tokio::spawn(async move {
                    h.handle_block_header(pid, IrysAddress::repeat_byte(byte), hdr, addr)
                        .await
                })
            };
            let (arr_a, arr_b) = (
                spawn_arr(pid_a, 0xB1, addr_a),
                spawn_arr(pid_b, 0xB2, addr_b),
            );
            let t0 = tokio::time::Instant::now();
            while a_pulls.load(Ordering::SeqCst) == 0 || b_pulls.load(Ordering::SeqCst) == 0 {
                assert!(
                    !(arr_a.is_finished() && a_pulls.load(Ordering::SeqCst) == 0)
                        && !(arr_b.is_finished() && b_pulls.load(Ordering::SeqCst) == 0)
                        && t0.elapsed() < loaded_wait(30)
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            rel_a.send(()).unwrap();
            rel_b.send(()).unwrap();
            let (ra, rb) = (
                tokio::time::timeout(loaded_wait(30), arr_a)
                    .await
                    .unwrap()
                    .unwrap(),
                tokio::time::timeout(loaded_wait(30), arr_b)
                    .await
                    .unwrap()
                    .unwrap(),
            );
            assert!(
                (ra.is_ok() || rb.is_ok())
                    && env
                        .handler
                        .block_pool
                        .contains_block(&header.block_hash)
                        .await
            );

            let (addr_c, c_pulls) = counting_pull_server(|_| GossipResponse::Accepted(None));
            env.add_peer(0xB3, addr_c, true);
            tokio::time::timeout(loaded_wait(30), env.send_header(0xB3, header, addr_c))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(c_pulls.load(Ordering::SeqCst), 0);
        }
    }

    #[tokio::test]
    async fn failed_header_fetch_ttl_permit_gating_and_dedup() {
        // 1. Suppressed within TTL, processed once available after TTL
        let ttl = Duration::from_millis(80);
        let mut env = TestEnv::new();
        Arc::get_mut(&mut env.handler)
            .unwrap()
            .failed_header_fetches = moka::sync::Cache::builder().time_to_live(ttl).build();
        let header = orphan_header();
        let available = Arc::new(AtomicBool::new(false));
        let (addr, pulls) = header_server(&header, Arc::clone(&available));
        env.add_peer(0xC1, addr, true);
        assert!(
            env.handler
                .handle_block_body(pushed_body(header.block_hash, 0xC1), addr)
                .await
                .is_err()
        );
        let after_first = pulls.load(Ordering::SeqCst);
        assert!(after_first > 0);
        available.store(true, Ordering::SeqCst);
        assert!(
            env.handler
                .handle_block_body(pushed_body(header.block_hash, 0xC1), addr)
                .await
                .is_err()
        );
        assert_eq!(pulls.load(Ordering::SeqCst), after_first);
        assert!(
            !env.handler
                .block_pool
                .contains_block(&header.block_hash)
                .await
        );
        tokio::time::sleep(ttl + Duration::from_millis(30)).await;
        env.handler
            .handle_block_body(pushed_body(header.block_hash, 0xC1), addr)
            .await
            .unwrap();
        assert!(
            pulls.load(Ordering::SeqCst) > after_first
                && env
                    .handler
                    .block_pool
                    .contains_block(&header.block_hash)
                    .await
        );

        // 2. Recently failed hash skips permit wait with Advisory::HeaderFetchRecentlyFailed
        let mut env2 = TestEnv::new();
        env2.set_header_sem(0);
        let hash = orphan_header().block_hash;
        env2.handler.failed_header_fetches.insert(hash, ());
        let res = tokio::time::timeout(
            loaded_wait(5),
            env2.handler
                .handle_block_body(pushed_body(hash, 0xC5), dummy_addr()),
        )
        .await
        .unwrap();
        assert!(
            matches!(res, Err(GossipError::Advisory(AdvisoryGossipError::HeaderFetchRecentlyFailed(h))) if h == hash)
        );

        // 3. Queued pushes behind 1-permit semaphore reuse first failed fetch
        let mut env3 = TestEnv::new();
        env3.set_header_sem(1);
        let h3 = orphan_header();
        let (addr3, pulls3) = header_server(&h3, Arc::new(AtomicBool::new(false)));
        env3.add_peer(0xC3, addr3, true);
        let tasks = (0..4).map(|_| {
            let (h, bh) = (Arc::clone(&env3.handler), h3.block_hash);
            tokio::spawn(async move { h.handle_block_body(pushed_body(bh, 0xC3), addr3).await })
        });
        for r in futures::future::join_all(tasks).await {
            assert!(r.unwrap().is_err());
        }
        let ref_env = TestEnv::new();
        let (addr_ref, pulls_ref) = header_server(&h3, Arc::new(AtomicBool::new(false)));
        ref_env.add_peer(0xC4, addr_ref, true);
        let _ = ref_env
            .handler
            .handle_block_body(pushed_body(h3.block_hash, 0xC4), addr_ref)
            .await;
        assert_eq!(
            pulls3.load(Ordering::SeqCst),
            pulls_ref.load(Ordering::SeqCst)
        );

        // 4. Header arriving during permit wait is used without fetching
        let mut env4 = TestEnv::new();
        env4.set_header_sem(1);
        let h4 = orphan_header();
        let (hp, served) = (Arc::new(AtomicUsize::new(0)), Arc::clone(&h4));
        let hp_cb = Arc::clone(&hp);
        let srv = FakeGossipServer::new();
        srv.set_on_pull_data_request(move |req| match req {
            GossipDataRequestV2::BlockHeader(h) if h == served.block_hash => {
                hp_cb.fetch_add(1, Ordering::SeqCst);
                GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&served))))
            }
            GossipDataRequestV2::BlockBody(h) if h == served.block_hash => body_for(&served),
            _ => GossipResponse::Accepted(None),
        });
        let addr4 = srv.spawn();
        env4.add_peer(0xC6, addr4, true);
        let held = Arc::clone(&env4.handler.header_fetch_semaphore)
            .acquire_owned()
            .await
            .unwrap();
        let (h, bh) = (Arc::clone(&env4.handler), h4.block_hash);
        let waiting =
            tokio::spawn(async move { h.handle_block_body(pushed_body(bh, 0xC6), addr4).await });
        tokio::time::sleep(Duration::from_millis(200)).await;
        env4.send_header(0xC6, h4, addr4).await.unwrap();
        let before = hp.load(Ordering::SeqCst);
        drop(held);
        let _ = tokio::time::timeout(loaded_wait(30), waiting)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(hp.load(Ordering::SeqCst), before);
    }

    #[tokio::test(start_paused = true)]
    async fn seen_block_skip_and_parked_regossip_cooldown() {
        let mut env = TestEnv::new();

        // Parked block regossip: suppressed at 9s, emits reprocess at 11s
        let parked = signed_orphan(&env.handler.config);
        let ph = parked.block_hash;
        env.handler
            .block_pool
            .test_insert_block_into_cache(seal(&parked), false)
            .await;
        assert!(
            env.handler
                .block_pool
                .dedup_and_maybe_emit_reprocess(&ph, parked.height)
                .await
        );
        assert_reprocess_for(env.sync_rx.try_recv().unwrap(), ph);
        record_block_seen(&env.handler, ph);

        tokio::time::advance(Duration::from_secs(9)).await;
        env.send_header(0x21, Arc::clone(&parked), dummy_addr())
            .await
            .unwrap();
        assert!(env.sync_rx.try_recv().is_err());

        tokio::time::advance(Duration::from_secs(2)).await;
        env.send_header(0x22, parked, dummy_addr()).await.unwrap();
        assert_reprocess_for(env.sync_rx.try_recv().unwrap(), ph);

        // Processing & recently processed blocks seen again -> skipped with 0 pulls & no reprocess
        let (addr, pulls) = counting_pull_server(|_| GossipResponse::Accepted(None));
        env.add_peer(0x71, addr, true);
        for remove_as_processed in [false, true] {
            let hdr = signed_orphan(&env.handler.config);
            env.handler
                .block_pool
                .test_insert_block_into_cache(seal(&hdr), true)
                .await;
            if remove_as_processed {
                env.handler
                    .block_pool
                    .remove_block_from_cache(
                        &hdr.block_hash,
                        BlockRemovalReason::SuccessfullyProcessed,
                    )
                    .await;
                assert!(
                    !env.handler.block_pool.contains_block(&hdr.block_hash).await
                        && env
                            .handler
                            .block_pool
                            .is_block_known_locally(&hdr.block_hash)
                            .await
                );
            }
            record_block_seen(&env.handler, hdr.block_hash);
            assert!(env.handler.skip_seen_block(&hdr.block_hash).await.unwrap());
            env.send_header(0x71, hdr, addr).await.unwrap();
            assert!(env.sync_rx.try_recv().is_err() && pulls.load(Ordering::SeqCst) == 0);
        }
    }

    #[tokio::test]
    async fn sync_pull_of_parked_block_emits_reprocess() {
        let mut env = TestEnv::new();
        let header = signed_orphan(&env.handler.config);
        env.handler
            .block_pool
            .test_insert_block_into_cache(seal(&header), false)
            .await;
        record_block_seen(&env.handler, header.block_hash);
        let (addr, _) = header_server(&header, Arc::new(AtomicBool::new(true)));
        env.add_peer(0x61, addr, true);
        env.handler
            .pull_and_process_block(header.block_hash, false)
            .await
            .unwrap();
        assert_reprocess_for(env.sync_rx.try_recv().unwrap(), header.block_hash);
    }

    fn payload_req(block: Block) -> GossipRequestV2<Block> {
        let miner = IrysAddress::repeat_byte(0x33);
        GossipRequestV2 {
            peer_id: IrysPeerId::from(miner),
            miner_address: miner,
            data: block,
        }
    }

    fn matching_and_mismatched_blocks() -> (Block, Block) {
        let ommers = vec![Header::default()];
        let header = Header {
            number: 1,
            ommers_hash: calculate_ommers_root(&ommers),
            ..Default::default()
        };
        (
            Block {
                header: header.clone(),
                body: EvmBlockBody {
                    ommers,
                    ..Default::default()
                },
            },
            Block {
                header,
                body: EvmBlockBody::default(),
            },
        )
    }

    fn block_with_tx() -> Block {
        let tx: TransactionSigned = serde_json::from_str(
            r#"{"hash":"0x018b2331d461a4aeedf6a1f9cc37463377578244e6a35216057a8370714e798f","nonce":"0x1","to":"0x5fbdb2315678afecb367f032d93f642f64180aa3","value":"0x0","gasPrice":"0x3a29f0f8","gas":"0x1c9c380","maxFeePerGas":"0xba43b7400","maxPriorityFeePerGas":"0x5f5e100","input":"0xd09de08a","r":"0xd309309a59a49021281cb6bb41d164c96eab4e50f0c1bd24c03ca336e7bc2bb7","s":"0x28a7f089143d0a1355ebeb2a1b9f0e5ad9eca4303021c1400d61bc23c9ac5319","v":"0x0","yParity":"0x0","chainId":"0x7a69","accessList":[],"type":"0x2"}"#,
        )
        .unwrap();
        assert_eq!(*tx.tx_hash(), tx.recalculate_hash());
        Block::from_transactions(
            Header {
                number: 1,
                ..Default::default()
            },
            [tx],
        )
    }

    fn with_modified_tx_hash(block: &Block) -> Block {
        let mut json = serde_json::to_value(block).unwrap();
        json["body"]["transactions"][0]["hash"] =
            serde_json::to_value(B256::repeat_byte(0x77)).unwrap();
        serde_json::from_value(json).unwrap()
    }

    #[tokio::test]
    async fn execution_payload_push_pull_validation_early_gossip_and_fallback() {
        let env = TestEnv::new();
        let (matching, mismatched) = matching_and_mismatched_blocks();
        let evm_hash = matching.hash_slow();
        assert_eq!(mismatched.hash_slow(), evm_hash);

        // Push validation: mismatched rejected without marking seen; matching accepted & served to waiter
        assert!(matches!(
            env.handler
                .handle_execution_payload(payload_req(mismatched.clone()))
                .await,
            Err(GossipError::InvalidData(
                InvalidDataError::ExecutionPayloadBodyMismatch(_)
            ))
        ));
        assert!(
            !env.handler
                .execution_payload_cache
                .is_payload_in_cache(&evm_hash)
                .await
        );
        assert!(
            !env.handler
                .cache
                .seen_execution_payload_from_any_peer(&evm_hash)
                .unwrap()
        );

        env.handler
            .handle_execution_payload(payload_req(matching.clone()))
            .await
            .unwrap();
        let served = tokio::time::timeout(
            Duration::from_secs(5),
            env.handler
                .execution_payload_cache
                .wait_for_sealed_block(&evm_hash, false),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(served.into_block(), matching);
        assert!(
            env.handler
                .cache
                .seen_execution_payload_from_any_peer(&evm_hash)
                .unwrap()
        );

        // Modified tx hash rejected; valid tx block & empty block accepted
        let tx_block = block_with_tx();
        let bad_tx = with_modified_tx_hash(&tx_block);
        assert_eq!(bad_tx.hash_slow(), tx_block.hash_slow());
        assert_ne!(
            bad_tx.body.transactions[0].tx_hash(),
            tx_block.body.transactions[0].tx_hash()
        );
        assert!(matches!(
            env.handler
                .handle_execution_payload(payload_req(bad_tx.clone()))
                .await,
            Err(GossipError::InvalidData(
                InvalidDataError::ExecutionPayloadBodyMismatch(_)
            ))
        ));
        env.handler
            .handle_execution_payload(payload_req(tx_block.clone()))
            .await
            .unwrap();
        assert!(
            env.handler
                .execution_payload_cache
                .is_payload_in_cache(&tx_block.hash_slow())
                .await
        );

        let empty = Block {
            header: Header {
                number: 2,
                ..Default::default()
            },
            body: EvmBlockBody::default(),
        };
        let empty_hash = empty.hash_slow();
        env.handler
            .handle_execution_payload(payload_req(empty))
            .await
            .unwrap();
        assert!(
            env.handler
                .execution_payload_cache
                .is_payload_in_cache(&empty_hash)
                .await
        );

        // Network pull: bad tx hash & mismatched ommer body fail and penalize peer
        for (byte, hash, bad) in [
            (0x43_u8, tx_block.hash_slow(), bad_tx),
            (0x41, evm_hash, mismatched.clone()),
        ] {
            let e = TestEnv::new();
            let (addr, _) = counting_pull_server(move |_| {
                GossipResponse::Accepted(Some(GossipDataV2::ExecutionPayload(bad.clone())))
            });
            let pid = e.add_peer(byte, addr, true);
            assert!(matches!(
                e.handler
                    .pull_and_add_execution_payload_to_cache(hash, false)
                    .await,
                Err(GossipError::PeerNetwork(
                    PeerNetworkError::FailedToRequestData(_)
                ))
            ));
            assert!(
                !e.handler
                    .execution_payload_cache
                    .is_payload_in_cache(&hash)
                    .await
                    && e.peer_score(&pid) < PeerScore::INITIAL
            );
        }

        // Network pull: mismatched peer penalized, falls back to honest peer
        let e = TestEnv::new();
        let (bad_addr, _) = counting_pull_server(move |_| {
            GossipResponse::Accepted(Some(GossipDataV2::ExecutionPayload(mismatched.clone())))
        });
        let bad_pid = e.add_peer(0x41, bad_addr, true);
        let (reqs, served) = (Arc::new(AtomicUsize::new(0)), matching.clone());
        let (good_addr, _) = counting_pull_server(move |_| {
            if reqs.fetch_add(1, Ordering::SeqCst) == 0 {
                GossipResponse::Accepted(None)
            } else {
                GossipResponse::Accepted(Some(GossipDataV2::ExecutionPayload(served.clone())))
            }
        });
        e.add_peer(0x42, good_addr, true);
        e.handler
            .pull_and_add_execution_payload_to_cache(evm_hash, false)
            .await
            .unwrap();
        assert_eq!(
            e.handler
                .execution_payload_cache
                .get_sealed_block_from_cache(&evm_hash)
                .await
                .unwrap()
                .into_block(),
            matching
        );
        assert!(e.peer_score(&bad_pid) < PeerScore::INITIAL);
    }

    #[rstest]
    #[case::over_limit_ok_false(true, 7)]
    #[case::unstaked_address_err(false, 9)]
    #[tokio::test]
    async fn ingress_proof_retryable_rejections_are_not_marked_seen(
        #[case] ok_false: bool,
        #[case] byte: u8,
    ) {
        let mut env = TestEnv::new();
        let (senders, mut receivers) = irys_actors::test_helpers::build_test_service_senders();
        Arc::get_mut(&mut env.handler).unwrap().chunk_ingress =
            irys_actors::chunk_ingress_service::facade::ChunkIngressFacadeImpl::from(&senders);

        let (attempts, allow_second) = (
            Arc::new(AtomicUsize::new(0)),
            Arc::new(AtomicBool::new(false)),
        );
        let (a_cb, allow_cb) = (Arc::clone(&attempts), Arc::clone(&allow_second));
        tokio::spawn(async move {
            while let Some(msg) = receivers.chunk_ingress.recv().await {
                if let ChunkIngressMessage::IngestIngressProof(_, reply) = msg.into_parts().0 {
                    let n = a_cb.fetch_add(1, Ordering::SeqCst);
                    let res = if ok_false {
                        Ok(n > 0)
                    } else if allow_cb.load(Ordering::SeqCst) {
                        Ok(true)
                    } else {
                        Err(IngressProofError::UnstakedAddress)
                    };
                    reply.send(res).unwrap();
                }
            }
        });

        let mut sig = [0_u8; 64];
        sig[0] = 1;
        let proof = IngressProof::V2(IngressProofV2 {
            signature: IrysSignature::new(Signature::from_bytes_and_parity(&sig, false)),
            tx_id: H256::random(),
            data_root: DataRoot(H256::random()),
            data_size: 1,
            chunk_start: 0,
            chunk_end: 1,
            ingress_root: irys_types::IngressRoot(H256::random()),
            chain_id: env.handler.config.consensus.chain_id,
            anchor: H256::random(),
        });
        let proof_id = proof.id(&env.handler.config.data_tree_geometry());
        let req = || GossipRequestV2 {
            peer_id: IrysPeerId::from(IrysAddress::repeat_byte(byte)),
            miner_address: IrysAddress::repeat_byte(byte + 1),
            data: proof.clone(),
        };

        assert_eq!(
            env.handler.handle_ingress_proof(req()).await.is_ok(),
            ok_false
        );
        assert!(
            !env.handler
                .cache
                .seen_ingress_proof_from_any_peer(&proof_id)
                .unwrap()
        );

        allow_second.store(true, Ordering::SeqCst);
        env.handler.handle_ingress_proof(req()).await.unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
        assert!(
            env.handler
                .cache
                .seen_ingress_proof_from_any_peer(&proof_id)
                .unwrap()
        );
    }

    fn test_handler() -> (TempDir, PeerList, Arc<TestHandler>) {
        let env = TestEnv::new();
        (env._dir, env.peer_list, env.handler)
    }

    fn signed_v2_capacity_header() -> IrysBlockHeader {
        let header = irys_testing_utils::new_mock_signed_header();
        let mut header = match header {
            IrysBlockHeader::V1(inner) => IrysBlockHeader::V2(inner),
            IrysBlockHeader::V2(_) => unreachable!("the mock helper returns version 1"),
        };
        header.height = 1;
        header.previous_block_hash = H256::random();
        header.vdf_limiter_info.global_step_number = 1;
        header.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
        header.poa.ledger_id = None;
        header.poa.tx_path = None;
        header.poa.data_path = None;
        header.poa.chunk = None;
        header.test_sign();
        header
    }

    #[tokio::test]
    async fn v2_capacity_header_without_a_chunk_reaches_the_body_pull() {
        let (_dir, peer_list, handler) = test_handler();
        let header = signed_v2_capacity_header();
        assert!(header.poa.chunk.is_none());
        assert!(header.is_signature_and_poa_chunk_valid(&handler.config.consensus));
        let pulls = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&pulls);
        let server = FakeGossipServer::new();
        server.set_on_pull_data_request(move |_| {
            hits.fetch_add(1, Ordering::SeqCst);
            GossipResponse::Accepted(None)
        });
        let addr = server.spawn();
        let peer = peer_list_item(0x65, addr, true, PeerScore::INITIAL);
        let peer_id = peer.peer_id;
        peer_list.add_or_update_peer(peer, true);

        let _ = handler
            .handle_block_header(
                peer_id,
                IrysAddress::repeat_byte(0x65),
                Arc::new(header),
                addr,
            )
            .await;
        assert!(
            pulls.load(Ordering::SeqCst) > 0,
            "a chunk-less version 2 capacity header must reach the body pull"
        );
    }

    #[tokio::test]
    async fn v2_capacity_header_with_a_chunk_is_rejected_before_the_body_pull() {
        let (_dir, peer_list, handler) = test_handler();
        let mut header = signed_v2_capacity_header();
        header.poa.chunk = Some(Base64(vec![0xA5; 32]));
        assert!(header.is_signature_valid(handler.config.consensus.chain_id));
        let pulls = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&pulls);
        let server = FakeGossipServer::new();
        server.set_on_pull_data_request(move |_| {
            hits.fetch_add(1, Ordering::SeqCst);
            GossipResponse::Accepted(None)
        });
        let addr = server.spawn();
        let peer = peer_list_item(0x66, addr, true, PeerScore::INITIAL);
        let peer_id = peer.peer_id;
        peer_list.add_or_update_peer(peer, true);

        let rejected = handler
            .handle_block_header(
                peer_id,
                IrysAddress::repeat_byte(0x66),
                Arc::new(header),
                addr,
            )
            .await;
        assert!(
            matches!(
                &rejected,
                Err(GossipError::InvalidData(InvalidDataError::InvalidBlock(message)))
                    if message.contains("must not carry a chunk")
            ),
            "{rejected:?}"
        );
        assert_eq!(pulls.load(Ordering::SeqCst), 0);
    }

    /// signature-first order reports an invalid signature and hashes the header.
    #[tokio::test]
    async fn non_canonical_v2_header_is_rejected_before_the_signature() {
        let (_dir, peer_list, handler) = test_handler();
        let mut header = signed_v2_header();
        header.poa.ledger_id = Some(irys_types::DataLedger::Publish.into());
        header.poa.tx_path = Some(Base64(vec![]));
        irys_types::reset_mining_hash_count();

        let pulls = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&pulls);
        let server = FakeGossipServer::new();
        server.set_on_pull_data_request(move |_| {
            hits.fetch_add(1, Ordering::SeqCst);
            GossipResponse::Accepted(None)
        });
        let addr = server.spawn();
        let peer = peer_list_item(0x67, addr, true, PeerScore::INITIAL);
        let peer_id = peer.peer_id;
        peer_list.add_or_update_peer(peer, true);

        let result = handler
            .handle_block_header(
                peer_id,
                IrysAddress::repeat_byte(0x67),
                Arc::new(header),
                addr,
            )
            .await;

        let Err(GossipError::InvalidData(InvalidDataError::InvalidBlock(message))) = result else {
            panic!("expected the canonical PoA error, got {result:?}");
        };
        assert!(
            message.contains("PoA must carry tx_path and data_path both non-empty, or neither"),
            "expected the canonical PoA error, got {message}"
        );
        assert_eq!(
            irys_types::mining_hash_count(),
            0,
            "the canonical check must not hash the header"
        );
        assert_eq!(pulls.load(Ordering::SeqCst), 0, "no body pull may start");
    }

    /// A version 2 header outside an admission bound is refused as that bound,
    /// not as an invalid signature.
    #[tokio::test]
    async fn v2_admission_bound_is_not_reported_as_a_bad_signature() {
        let (_dir, peer_list, handler) = test_handler();
        let mut header = signed_v2_header();
        header.poa.ledger_id = Some(irys_types::DataLedger::Publish.into());
        header.poa.tx_path = Some(Base64(vec![0x11; irys_types::max_tx_path_len() + 1]));
        header.poa.data_path = Some(Base64(vec![0x22; 16]));
        irys_types::reset_mining_hash_count();

        let result = handler
            .handle_block_header(
                IrysPeerId::from(IrysAddress::repeat_byte(0x69)),
                IrysAddress::repeat_byte(0x69),
                Arc::new(header),
                dummy_addr(),
            )
            .await;

        let Err(GossipError::InvalidData(InvalidDataError::InvalidBlock(message))) = result else {
            panic!("expected the admission bound, got {result:?}");
        };
        assert!(
            message.contains("transaction path"),
            "expected the admission bound, got {message}"
        );
        assert_eq!(irys_types::mining_hash_count(), 0);
        let _ = peer_list;
    }

    /// An unknown data ledger id is refused before the signature check. The
    /// stored signature does not match this header, so a signature-first order
    /// reports an invalid signature.
    #[tokio::test]
    async fn invalid_v2_data_ledgers_are_rejected_before_the_signature() {
        let (_dir, peer_list, handler) = test_handler();
        let mut header = signed_v2_header();
        header.data_ledgers = vec![irys_types::DataTransactionLedger {
            ledger_id: 99,
            ..Default::default()
        }];
        irys_types::reset_mining_hash_count();

        let pulls = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&pulls);
        let server = FakeGossipServer::new();
        server.set_on_pull_data_request(move |_| {
            hits.fetch_add(1, Ordering::SeqCst);
            GossipResponse::Accepted(None)
        });
        let addr = server.spawn();
        let peer = peer_list_item(0x68, addr, true, PeerScore::INITIAL);
        let peer_id = peer.peer_id;
        peer_list.add_or_update_peer(peer, true);

        let result = handler
            .handle_block_header(
                peer_id,
                IrysAddress::repeat_byte(0x68),
                Arc::new(header),
                addr,
            )
            .await;

        let Err(GossipError::InvalidData(InvalidDataError::InvalidBlock(message))) = result else {
            panic!("expected the ledger error, got {result:?}");
        };
        assert!(
            message.contains("unknown data ledger id 99"),
            "expected the ledger error, got {message}"
        );
        assert_eq!(
            irys_types::mining_hash_count(),
            0,
            "the ledger check must not hash the header"
        );
        assert_eq!(pulls.load(Ordering::SeqCst), 0, "no body pull may start");
    }
}

#[cfg(test)]
mod test_fixtures {
    use super::*;
    use crate::SyncChainServiceMessage;
    use crate::tests::util::data_handler_stub_with_sync;
    use irys_database::DatabaseProvider;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_domain::PeerList;
    use irys_domain::chain_sync_state::ChainSyncState;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{Config, NodeConfig};
    use std::sync::Arc;
    use tokio::sync::mpsc::UnboundedReceiver;

    pub(super) type TestHandler =
        GossipDataHandler<crate::tests::util::MempoolStub, crate::tests::util::BlockDiscoveryStub>;

    pub(super) fn test_handler_with(
        configure: impl FnOnce(&mut NodeConfig),
    ) -> (
        irys_testing_utils::tempfile::TempDir,
        PeerList,
        Arc<TestHandler>,
        UnboundedReceiver<SyncChainServiceMessage>,
    ) {
        let dir = TempDirBuilder::new().with_tracing().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = dir.path().to_path_buf();
        configure(&mut node_config);
        let config = Config::new_with_random_peer_id(node_config);
        let db = DatabaseProvider::for_testing(
            &config.node_config.base_directory,
            &config.node_config.irys_cache_data_dir(),
        )
        .expect("open test db");
        let peer_list = PeerList::test_mock().expect("peer list");
        let (handler, sync_rx) =
            data_handler_stub_with_sync(&config, &peer_list, db, ChainSyncState::new(false, false));
        (dir, peer_list, handler, sync_rx)
    }

    pub(super) fn test_handler() -> (
        irys_testing_utils::tempfile::TempDir,
        PeerList,
        Arc<TestHandler>,
    ) {
        let (dir, peer_list, handler, _sync_rx) = test_handler_with(|_| {});
        (dir, peer_list, handler)
    }
}

#[cfg(test)]
mod proof_list_admission_order_tests {
    use super::test_fixtures::{TestHandler, test_handler, test_handler_with as base_handler_with};
    use super::*;
    use crate::tests::util::{FakeGossipServer, peer_list_item};
    use crate::types::GossipResponse;
    use irys_domain::PeerList;
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_types::ingress::BlockIngressProof;
    use irys_types::v2::GossipDataV2;
    use irys_types::{
        DataLedger, H256, H256List, IngressProof, IngressProofsList, IrysAddress, IrysBlockHeader,
        PeerNetworkError, PeerScore, ingress_proof_group_hash_count,
        reset_ingress_proof_group_hash_count,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Groups in a list the guard accepts. Push and both pull paths hash each
    /// group once.
    const WELL_FORMED_GROUPS: u64 = 2;

    #[derive(Clone, Copy, Debug)]
    enum Arrival {
        Push,
        Pull,
        PeerPull,
    }

    #[derive(Clone, Copy, Debug)]
    enum MalformedList {
        ExtraEmptyGroup,
        MissingGroup,
        EmptyMiddle,
    }

    fn test_handler_with(
        configure: impl FnOnce(&mut irys_types::ConsensusConfig),
    ) -> (
        irys_testing_utils::tempfile::TempDir,
        PeerList,
        Arc<TestHandler>,
    ) {
        let (dir, peer_list, handler, _sync_rx) =
            base_handler_with(|node_config| configure(node_config.consensus.get_mut()));
        (dir, peer_list, handler)
    }

    fn one_proof() -> BlockIngressProof {
        IngressProof::default().to_block_proof()
    }

    fn signed_header(tx_count: u64, groups: Vec<Vec<BlockIngressProof>>) -> IrysBlockHeader {
        let header = irys_testing_utils::new_mock_signed_header();
        let mut header = match header {
            IrysBlockHeader::V1(inner) => IrysBlockHeader::V2(inner),
            IrysBlockHeader::V2(_) => panic!("the mock helper returns version 1"),
        };
        header.height = 1;
        header.previous_block_hash = H256::random();
        header.vdf_limiter_info.global_step_number = 1;
        header.vdf_limiter_info.steps = H256List(vec![H256::zero()]);
        // Capacity form: the proof-list checks do not use a PoA chunk.
        header.poa.ledger_id = None;
        header.poa.tx_path = None;
        header.poa.data_path = None;
        header.poa.chunk = None;
        header.data_ledgers[DataLedger::Publish].tx_ids =
            H256List((1..=tx_count).map(H256::from_low_u64_be).collect());
        header.data_ledgers[DataLedger::Publish].proofs = Some(IngressProofsList(groups));
        header.test_sign();
        header
    }

    fn malformed_header(shape: MalformedList) -> IrysBlockHeader {
        let proof = one_proof();
        match shape {
            MalformedList::ExtraEmptyGroup => signed_header(1, vec![vec![proof], vec![]]),
            MalformedList::MissingGroup => signed_header(2, vec![vec![proof]]),
            MalformedList::EmptyMiddle => {
                signed_header(3, vec![vec![proof.clone()], vec![], vec![proof]])
            }
        }
    }

    fn well_formed_header() -> IrysBlockHeader {
        let proof = one_proof();
        signed_header(WELL_FORMED_GROUPS, vec![vec![proof.clone()], vec![proof]])
    }

    async fn admit(
        handler: &TestHandler,
        peer_list: &PeerList,
        header: IrysBlockHeader,
        arrival: Arrival,
    ) -> (GossipResult<()>, usize) {
        let header = Arc::new(header);
        let block_hash = header.block_hash;
        let bodies = Arc::new(AtomicUsize::new(0));
        let bodies_for_server = Arc::clone(&bodies);
        let served = Arc::clone(&header);
        let server = FakeGossipServer::new();
        server.set_on_pull_data_request(move |request| match request {
            GossipDataRequestV2::BlockHeader(requested) if requested == served.block_hash => {
                GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&served))))
            }
            GossipDataRequestV2::BlockBody(_) => {
                bodies_for_server.fetch_add(1, Ordering::SeqCst);
                GossipResponse::Accepted(None)
            }
            _ => GossipResponse::Accepted(None),
        });
        let addr = server.spawn();
        let peer = peer_list_item(0x91, addr, true, PeerScore::INITIAL);
        let peer_id = peer.peer_id;
        peer_list.add_or_update_peer(peer.clone(), true);

        // Signing hashed the groups. Count only the admission that follows.
        reset_ingress_proof_group_hash_count();
        let result = match arrival {
            Arrival::Push => {
                handler
                    .handle_block_header(peer_id, IrysAddress::repeat_byte(0x91), header, addr)
                    .await
            }
            Arrival::Pull => handler.pull_and_process_block(block_hash, false).await,
            Arrival::PeerPull => {
                handler
                    .pull_and_process_block_from_peer(block_hash, &(peer_id, peer))
                    .await
            }
        };
        (result, bodies.load(Ordering::SeqCst))
    }

    #[rstest::rstest]
    #[case::extra_empty_group_push(MalformedList::ExtraEmptyGroup, Arrival::Push)]
    #[case::extra_empty_group_pull(MalformedList::ExtraEmptyGroup, Arrival::Pull)]
    #[case::missing_group_push(MalformedList::MissingGroup, Arrival::Push)]
    #[case::missing_group_pull(MalformedList::MissingGroup, Arrival::Pull)]
    #[case::empty_middle_push(MalformedList::EmptyMiddle, Arrival::Push)]
    #[case::empty_middle_pull(MalformedList::EmptyMiddle, Arrival::Pull)]
    #[tokio::test(flavor = "current_thread")]
    async fn malformed_proof_list_is_refused_before_any_group_is_hashed(
        #[case] shape: MalformedList,
        #[case] arrival: Arrival,
    ) {
        let (_dir, peer_list, handler) = test_handler();
        let header = malformed_header(shape);
        assert!(
            header.is_signature_valid(handler.config.consensus.chain_id),
            "the signature covers this list, so the signature check would hash it"
        );

        let (result, body_requests) = admit(&handler, &peer_list, header, arrival).await;

        match arrival {
            Arrival::Push => assert!(
                matches!(
                    result,
                    Err(GossipError::InvalidData(InvalidDataError::InvalidBlock(ref message)))
                        if message.contains("publish proofs")
                ),
                "push must reject the list before the body pull, got {result:?}"
            ),
            Arrival::Pull | Arrival::PeerPull => assert!(
                matches!(
                    result,
                    Err(GossipError::PeerNetwork(PeerNetworkError::FailedToRequestData(ref message)))
                        if message.contains("publish proofs")
                ),
                "pull must reject the list before the body pull, got {result:?}"
            ),
        }
        assert_eq!(
            ingress_proof_group_hash_count(),
            0,
            "a malformed list must not hash a group"
        );
        assert_eq!(body_requests, 0, "a malformed list must not request a body");
    }

    /// `fetch_header_with_retries` does not check the header again. The client
    /// already did.
    #[tokio::test(flavor = "current_thread")]
    async fn fetched_header_is_authenticated_once() {
        let (_dir, peer_list, handler) = test_handler();
        let header = Arc::new(well_formed_header());
        let block_hash = header.block_hash;
        let served = Arc::clone(&header);
        let server = FakeGossipServer::new();
        server.set_on_pull_data_request(move |request| match request {
            GossipDataRequestV2::BlockHeader(requested) if requested == served.block_hash => {
                GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&served))))
            }
            _ => GossipResponse::Accepted(None),
        });
        let addr = server.spawn();
        let peer = peer_list_item(0x92, addr, true, PeerScore::INITIAL);
        peer_list.add_or_update_peer(peer, true);

        reset_ingress_proof_group_hash_count();
        let fetched = handler
            .fetch_header_with_retries(block_hash, false)
            .await
            .expect("the authentic header is fetched");
        assert_eq!(fetched.block_hash, block_hash);
        assert_eq!(
            ingress_proof_group_hash_count(),
            WELL_FORMED_GROUPS,
            "the client check is the only header check"
        );
    }

    fn proof_capped_handler() -> (
        irys_testing_utils::tempfile::TempDir,
        PeerList,
        Arc<TestHandler>,
    ) {
        test_handler_with(|consensus| {
            consensus.hardforks.frontier.max_ingress_proofs_per_tx = 2;
            consensus.hardforks.frontier.max_ingress_proofs_per_block = 4;
            consensus
                .hardforks
                .frontier
                .max_ingress_proofs_per_signer_per_tx = 2;
            // Above the proof cases, so only the proof caps decide.
            consensus.mempool.max_publish_txs_per_block = 10;
        })
    }

    /// The configured caps, on push and on pull. The exact header is admitted.
    /// One proof past either cap hashes nothing and requests no body.
    #[rstest::rstest]
    #[case::exact_push(Arrival::Push, &[2_usize, 2], true)]
    #[case::exact_pull(Arrival::Pull, &[2_usize, 2], true)]
    #[case::exact_peer_pull(Arrival::PeerPull, &[2_usize, 2], true)]
    #[case::group_over_push(Arrival::Push, &[3_usize], false)]
    #[case::group_over_pull(Arrival::Pull, &[3_usize], false)]
    #[case::group_over_peer_pull(Arrival::PeerPull, &[3_usize], false)]
    #[case::total_over_push(Arrival::Push, &[2_usize, 2, 1], false)]
    #[case::total_over_pull(Arrival::Pull, &[2_usize, 2, 1], false)]
    #[case::total_over_peer_pull(Arrival::PeerPull, &[2_usize, 2, 1], false)]
    #[tokio::test(flavor = "current_thread")]
    async fn proof_caps_bind_admission_before_any_group_is_hashed(
        #[case] arrival: Arrival,
        #[case] group_sizes: &[usize],
        #[case] admitted: bool,
    ) {
        let (_dir, peer_list, handler) = proof_capped_handler();
        let header = signed_header(
            u64::try_from(group_sizes.len()).unwrap(),
            group_sizes
                .iter()
                .map(|size| vec![one_proof(); *size])
                .collect(),
        );
        assert!(
            header.is_signature_valid(handler.config.consensus.chain_id),
            "the signature is valid, so only the proof caps can reject"
        );

        let (result, body_requests) = admit(&handler, &peer_list, header, arrival).await;

        if admitted {
            let hashes = u64::try_from(group_sizes.len()).expect("group count");
            assert_eq!(
                ingress_proof_group_hash_count(),
                hashes,
                "admission hashed a different number of groups: {result:?}"
            );
            assert!(
                body_requests > 0,
                "a header at the caps must request the body, got {result:?}"
            );
            return;
        }

        match arrival {
            Arrival::Push => assert!(
                matches!(
                    result,
                    Err(GossipError::InvalidData(InvalidDataError::InvalidBlock(ref message)))
                        if message.contains("publish proofs")
                ),
                "push must reject the list before the body pull, got {result:?}"
            ),
            Arrival::Pull => assert!(
                matches!(
                    result,
                    Err(GossipError::PeerNetwork(PeerNetworkError::FailedToRequestData(ref message)))
                        if message.contains("publish proofs")
                ),
                "pull must reject the list before the body pull, got {result:?}"
            ),
            Arrival::PeerPull => assert!(
                matches!(
                    result,
                    Err(GossipError::PeerNetwork(PeerNetworkError::UnexpectedData(ref message)))
                        if message.contains("publish proofs")
                ),
                "a peer pull must reject the list before the body pull, got {result:?}"
            ),
        }
        assert_eq!(ingress_proof_group_hash_count(), 0);
        assert_eq!(
            body_requests, 0,
            "an over-limit list must not request a body"
        );
    }

    /// Valid ledger ids and too many publish transactions. The rejection does
    /// not build the transaction-id map.
    #[tokio::test(flavor = "current_thread")]
    async fn over_limit_publish_ids_do_not_build_the_tx_id_map() {
        let (_dir, peer_list, handler) = test_handler_with(|consensus| {
            consensus.mempool.max_publish_txs_per_block = 1;
        });
        let header = signed_header(2, vec![vec![one_proof()], vec![one_proof()]]);
        assert_eq!(
            header.data_ledgers[0].ledger_id,
            DataLedger::Publish.get_id()
        );
        assert_eq!(
            header.data_ledgers[1].ledger_id,
            DataLedger::Submit.get_id()
        );
        irys_types::reset_data_ledger_tx_id_map_count();

        let (result, body_requests) = admit(&handler, &peer_list, header, Arrival::Push).await;

        assert!(
            matches!(
                result,
                Err(GossipError::InvalidData(InvalidDataError::InvalidBlock(ref message)))
                    if message.contains("publish transactions")
            ),
            "the publish cap must reject the header, got {result:?}"
        );
        assert_eq!(irys_types::data_ledger_tx_id_map_count(), 0);
        assert_eq!(body_requests, 0);
    }
}
