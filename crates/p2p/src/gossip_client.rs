#![allow(
    clippy::module_name_repetitions,
    reason = "I have no idea how to name this module to satisfy this lint"
)]
use crate::GossipCache;
use crate::metrics::record_gossip_outbound_error;
use crate::types::{GossipError, GossipResult, GossipRoutes};
use crate::wire_types::{self, GossipResponse, RejectionReason};
use core::time::Duration;
use dashmap::DashMap;
use futures::StreamExt as _;
use irys_actors::block_validation::block_header_fields_are_canonical;
use irys_domain::execution_payload_cache::validate_payload_body;
use irys_domain::{PeerList, ScoreDecreaseReason, ScoreIncreaseReason};
use irys_types::v2::{GossipDataRequestV2, GossipDataV2};
use irys_types::{
    BlockBody, BlockHash, BlockIndexItem, BlockIndexQuery, ConsensusConfig, DATA_REQUEST_RETRIES,
    GossipCacheKey, H256, HandshakeRequest, HandshakeRequestV2, HandshakeResponseV1,
    HandshakeResponseV2, IrysAddress, IrysBlockHeader, IrysPeerId, IrysTransactionCommon as _,
    IrysTransactionResponse, NodeInfo, PeerAddress, PeerListItem, PeerNetworkError, PeerResponse,
    ProtocolVersion, SealedBlock, UnpackedChunk,
};
use irys_utils::circuit_breaker::{CircuitBreakerConfig, CircuitBreakerManager};
use opentelemetry::propagation::Injector;
use rand::prelude::SliceRandom as _;
use reqwest::{Client, StatusCode};
use reth::builder::Block as _;
use reth::revm::primitives::B256;
use reth_ethereum_primitives::Block;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tracing::{Instrument as _, debug, error, instrument, warn};

/// Maximum number of protocol versions a peer can advertise to prevent DDoS attacks
const MAX_PROTOCOL_VERSIONS: usize = 20;

/// Extra attempts after a push is rate-limited. The chunk stays unseen, so a
/// later broadcast can still offer it once these are spent.
const PUSH_BACKPRESSURE_RETRIES: u32 = 3;
/// First wait between rate-limited push attempts. Later waits double.
const PUSH_BACKPRESSURE_BACKOFF: Duration = Duration::from_millis(250);

/// How long a 404 on `chunk_announce` marks a peer as an old version.
const ANNOUNCE_UNSUPPORTED_TTL: Duration = Duration::from_secs(600);

fn push_response_accepted<T>(result: &GossipResult<GossipResponse<T>>) -> bool {
    matches!(result, Ok(GossipResponse::Accepted(_)))
}

fn push_response_rate_limited<T>(result: &GossipResult<GossipResponse<T>>) -> bool {
    matches!(
        result,
        Ok(GossipResponse::Rejected(RejectionReason::RateLimited)) | Err(GossipError::RateLimited)
    )
}

/// Borrowing analog of [`wire_types::GossipRequestV2`] for zero-clone serialization.
#[derive(Serialize)]
struct GossipRequestV2Ref<'a, T> {
    peer_id: IrysPeerId,
    miner_address: IrysAddress,
    data: &'a T,
}

/// Lazily pre-serializes a `GossipDataV2` payload at most once across all peer
/// tasks in a broadcast. Used by `ChunkBroadcastMode::Announce` so the ~350 KiB
/// JSON chunk body is only allocated if a peer actually lacks the announce route
/// (404) or is already remembered as lacking it.
#[derive(Clone, Debug)]
pub(crate) struct LazyPreserialized {
    data: Arc<GossipDataV2>,
    cached: Arc<std::sync::OnceLock<Option<(GossipRoutes, bytes::Bytes)>>>,
}

impl LazyPreserialized {
    pub(crate) fn new(data: Arc<GossipDataV2>) -> Self {
        Self {
            data,
            cached: Arc::new(std::sync::OnceLock::new()),
        }
    }

    pub(crate) fn get_or_serialize(
        &self,
        client: &GossipClient,
    ) -> Option<(GossipRoutes, bytes::Bytes)> {
        self.cached
            .get_or_init(|| client.pre_serialize_for_broadcast(&self.data))
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn from_preserialized(route: GossipRoutes, body: bytes::Bytes) -> Self {
        let cached = std::sync::OnceLock::new();
        let _ = cached.set(Some((route, body)));
        Self {
            data: Arc::new(GossipDataV2::Chunk(Arc::new(
                irys_types::UnpackedChunk::default(),
            ))),
            cached: Arc::new(cached),
        }
    }

    #[cfg(test)]
    pub(crate) fn is_serialized(&self) -> bool {
        self.cached.get().is_some()
    }
}

/// Builds the base gossip URL for a given peer address and protocol version,
/// e.g. `http://<addr>/gossip` for V1 or `http://<addr>/gossip/v2` for V2.
fn gossip_base_url(addr: &SocketAddr, version: ProtocolVersion) -> String {
    match version {
        ProtocolVersion::V1 => format!("http://{}/gossip", addr),
        ProtocolVersion::V2 => format!("http://{}/gossip/v2", addr),
    }
}

/// Decide whether a failed peer should be re-queued for the next inner round.
/// `CircuitBreakerOpen` is never re-queued — CB state cannot change inside
/// one `pull_data_from_network` call (cooldown 30s, inter-round delay 100ms).
pub(crate) fn should_requeue_peer_after_error(err: &GossipError) -> bool {
    !matches!(err, GossipError::CircuitBreakerOpen(_))
}

/// Map a [`GossipDataRequestV2`] to a stable `kind` label for telemetry.
fn pull_kind_label(req: &GossipDataRequestV2) -> &'static str {
    match req {
        GossipDataRequestV2::BlockHeader(_) => "header",
        GossipDataRequestV2::BlockBody(_) => "body",
        GossipDataRequestV2::ExecutionPayload(_) => "payload",
        GossipDataRequestV2::Chunk(_) => "chunk",
        GossipDataRequestV2::Transaction(_) => "transaction",
    }
}

/// Map a [`RejectionReason`] to a stable `reason` label for the pull-failure metric.
/// Used at the rejection arms in `pull_data_from_network` where every variant is
/// otherwise wrapped in `PeerNetworkError::FailedToRequestData(...)` and would
/// collapse to a single label under [`pull_failure_reason`].
fn pull_rejection_reason(reason: &RejectionReason) -> &'static str {
    match reason {
        RejectionReason::HandshakeRequired(_) => "handshake_required",
        RejectionReason::GossipDisabled => "gossip_disabled",
        RejectionReason::InvalidData => "invalid_data",
        RejectionReason::RateLimited => "rate_limited",
        RejectionReason::UnableToVerifyOrigin => "unable_to_verify_origin",
        RejectionReason::InvalidCredentials => "invalid_credentials",
        RejectionReason::ProtocolMismatch => "protocol_mismatch",
        RejectionReason::UnsupportedProtocolVersion(_) => "unsupported_protocol_version",
        RejectionReason::UnsupportedFeature => "unsupported_feature",
        RejectionReason::ChainIdMismatch => "chain_id_mismatch",
    }
}

/// Map a [`GossipError`] to a stable `reason` label for the pull-failure metric.
/// Gives finer resolution than [`gossip_error_type`] by unpacking the wrapped
/// [`PeerNetworkError`] variants we care about for pull diagnostics.
fn pull_failure_reason(err: &GossipError) -> &'static str {
    match err {
        GossipError::CircuitBreakerOpen(_) => "circuit_breaker_open",
        GossipError::Network(_) => "network",
        GossipError::InvalidPeer(_) => "invalid_peer",
        GossipError::Cache(_) => "cache",
        GossipError::Internal(_) => "internal",
        GossipError::InvalidData(_) => "invalid_data",
        GossipError::BlockPool(_) => "block_pool",
        GossipError::TransactionIsAlreadyHandled => "already_handled",
        GossipError::CommitmentValidation(_) => "commitment_validation",
        GossipError::PeerNetwork(inner) => match inner {
            PeerNetworkError::NoPeersAvailable => "no_peers_available",
            PeerNetworkError::FailedToRequestData(_) => "failed_to_request_data",
            PeerNetworkError::UnexpectedData(_) => "unexpected_data",
            PeerNetworkError::InvalidBlockBody { .. } => "invalid_block_body",
            PeerNetworkError::Database(_)
            | PeerNetworkError::InternalSendError(_)
            | PeerNetworkError::OtherInternalError(_) => "peer_network_other",
        },
        GossipError::RateLimited => "rate_limited",
        GossipError::Advisory(_) => "advisory",
    }
}

/// Format a per-peer error breakdown into a deterministic multi-line summary.
/// Iteration is by `IrysPeerId` key order (`BTreeMap`), so the output is stable
/// across runs — required for log readability and snapshot tests.
pub(crate) fn format_pull_failure_summary(
    data_request: &str,
    errors_by_peer: &BTreeMap<IrysPeerId, GossipError>,
) -> String {
    let summary = errors_by_peer
        .iter()
        .map(|(p, e)| format!("  {p}: {e}"))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Failed to pull {} after trying {} peers:\n{}",
        data_request,
        errors_by_peer.len(),
        summary,
    )
}

struct HeaderInjector<'a>(&'a mut reqwest::header::HeaderMap);

impl Injector for HeaderInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let Ok(name) = reqwest::header::HeaderName::from_bytes(key.as_bytes())
            && let Ok(val) = reqwest::header::HeaderValue::from_str(&value)
        {
            self.0.insert(name, val);
        }
    }
}

fn inject_trace_context(headers: &mut reqwest::header::HeaderMap) {
    let cx = tracing_opentelemetry::OpenTelemetrySpanExt::context(&tracing::Span::current());
    opentelemetry::global::get_text_map_propagator(|propagator| {
        propagator.inject_context(&cx, &mut HeaderInjector(headers));
    });
}

fn traced_headers() -> reqwest::header::HeaderMap {
    let mut headers = reqwest::header::HeaderMap::new();
    inject_trace_context(&mut headers);
    headers
}

/// Response time threshold for fast responses (deserving extra reward)
const FAST_RESPONSE_THRESHOLD: Duration = Duration::from_millis(500);

/// Response time threshold for normal responses (standard reward)
const NORMAL_RESPONSE_THRESHOLD: Duration = Duration::from_secs(2);

/// Timeout to wait for handshake completion before retrying
const HANDSHAKE_WAIT_TIMEOUT: Duration = Duration::from_millis(1000);

/// Concurrent health probes per `hydrate_peers_online_status` pass.
///
/// Bounded rather than unbounded: the pass covers the whole peer list, and one
/// socket per known peer is a burst this node has no reason to create.
const HYDRATE_HEALTH_CHECK_CONCURRENCY: usize = 16;

/// Wall-clock budget for one `hydrate_peers_online_status` pass.
///
/// Sized above the 5s per-request timeout its callers construct the client with,
/// so a full round of concurrent probes can time out normally and still be
/// recorded; the budget is the backstop for a pass that would otherwise outlast
/// the caller's own cadence, not the per-peer timeout.
const HYDRATE_PASS_BUDGET: Duration = Duration::from_secs(10);

/// Skip a pass if the last one finished less than this ago. Set to the pass
/// budget: below it, a fresh sweep would finish no more current than the flags
/// already held. The periodic sync check hydrates and then, if it finds us
/// behind, starts a sync task that would otherwise hydrate straight afterwards.
const HYDRATE_MIN_INTERVAL: Duration = HYDRATE_PASS_BUDGET;

/// Control flow outcome for `handle_peer_pull_response`.
#[derive(Debug)]
enum PeerPullOutcome<T> {
    Ok((IrysPeerId, T)),
    Err(PeerNetworkError),
    RetryAfterHandshake,
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum GossipClientError {
    #[error("Get request to {0} failed with reason {1}")]
    GetRequest(String, String),
    #[error("Health check to {0} failed with status code {1}")]
    HealthCheck(String, reqwest::StatusCode),
    #[error("Failed to get json response payload from {0} with reason {1}")]
    GetJsonResponsePayload(String, String),
    /// The peer applied backpressure. Distinct from a transport failure: the
    /// peer is up and talking to us, it is just asking us to come back later,
    /// so the caller should back off rather than treat it as a fault.
    #[error("Peer {0} rate limited the request")]
    RateLimited(String),
}

#[derive(Debug, Clone)]
pub struct GossipClient {
    pub mining_address: IrysAddress,
    pub peer_id: IrysPeerId,
    /// Chain id for block signatures, and chunk size for a pulled PoA chunk.
    /// One config value keeps those two `u64`s from being swapped.
    /// Shared by clones. A detached send must not copy the genesis allocation.
    consensus: Arc<ConsensusConfig>,
    client: Client,
    max_peer_response_bytes: u64,
    circuit_breaker: CircuitBreakerManager<IrysPeerId>,
    runtime_handle: tokio::runtime::Handle,
    /// Where the next `hydrate_peers_online_status` pass starts in the peer
    /// list. Shared by every clone of this client, since the passes it paces
    /// are the same passes.
    hydrate_cursor: Arc<AtomicUsize>,
    /// Held for the duration of a hydration pass; carries when the last one
    /// finished. Serialises passes and backs the freshness skip.
    hydrate_pass: Arc<tokio::sync::Mutex<Option<std::time::Instant>>>,
    /// Peers whose `chunk_announce` route 404'd, until [`ANNOUNCE_UNSUPPORTED_TTL`].
    announce_unsupported: Arc<DashMap<IrysPeerId, std::time::Instant>>,
    /// Base backoff for rate-limited push/announce retries.
    push_backpressure_backoff: Duration,
}

/// What a `/gossip/health` probe learned about a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerHealth {
    /// Answered and serving gossip.
    Healthy,
    /// Answered; stay online; do not raise the score.
    ///
    /// `GossipDisabled` will not gossip onward and still serves pulls.
    /// `RateLimited` and `HandshakeRequired` are the same verdict.
    AnsweredNotServing,
    /// Answered and will not serve us, or reported itself not healthy.
    Unhealthy,
}

fn gossip_error_type(err: &GossipError) -> &'static str {
    match err {
        GossipError::Network(_) => "network",
        GossipError::InvalidPeer(_) => "invalid_peer",
        GossipError::Cache(_) => "cache",
        GossipError::Internal(_) => "internal",
        GossipError::InvalidData(_) => "invalid_data",
        GossipError::BlockPool(_) => "block_pool",
        GossipError::TransactionIsAlreadyHandled => "already_handled",
        GossipError::CommitmentValidation(_) => "commitment_validation",
        GossipError::PeerNetwork(_) => "peer_network",
        GossipError::RateLimited => "rate_limited",
        GossipError::Advisory(_) => "advisory",
        GossipError::CircuitBreakerOpen(_) => "circuit_breaker_open",
    }
}

/// Result of offering a chunk announcement to one peer.
#[derive(Debug)]
pub(crate) enum AnnounceOutcome {
    /// The peer answered (accepted, rejected) or the transport failed.
    Answered(GossipResult<GossipResponse<()>>),
    /// HTTP 404: the peer predates chunk announcements; push the body.
    RouteMissing,
}

/// An accepted pull payload that actually carried the requested data.
/// `None` answered and has no body. A get-data `bool` stays a delivery
/// either way: `false` means "I do not have it" on that older route, and
/// this fix does not change that route.
trait PullDelivery {
    fn is_delivery(&self) -> bool;
}

impl<T> PullDelivery for Option<T> {
    fn is_delivery(&self) -> bool {
        self.is_some()
    }
}

impl PullDelivery for bool {
    fn is_delivery(&self) -> bool {
        matches!(self, true | false)
    }
}

impl PullDelivery for () {
    fn is_delivery(&self) -> bool {
        matches!(self, ())
    }
}

impl GossipClient {
    pub const CURRENT_PROTOCOL_VERSION: u32 = ProtocolVersion::current() as u32;

    #[must_use]
    pub fn new(
        timeout: Duration,
        mining_address: IrysAddress,
        peer_id: IrysPeerId,
        consensus: &ConsensusConfig,
        runtime_handle: tokio::runtime::Handle,
        max_peer_response_bytes: u64,
    ) -> Self {
        Self::with_circuit_breaker_config(
            timeout,
            mining_address,
            peer_id,
            consensus,
            CircuitBreakerConfig::p2p_defaults(),
            runtime_handle,
            max_peer_response_bytes,
        )
    }

    #[must_use]
    pub fn with_circuit_breaker_config(
        timeout: Duration,
        mining_address: IrysAddress,
        peer_id: IrysPeerId,
        consensus: &ConsensusConfig,
        circuit_config: CircuitBreakerConfig,
        runtime_handle: tokio::runtime::Handle,
        max_peer_response_bytes: u64,
    ) -> Self {
        let circuit_breaker = CircuitBreakerManager::new(circuit_config);
        Self::with_circuit_breaker(
            timeout,
            mining_address,
            peer_id,
            consensus,
            runtime_handle,
            max_peer_response_bytes,
            circuit_breaker,
        )
    }

    /// Build a client on an existing breaker manager.
    ///
    /// Clones of the manager share breaker state. The node gives this manager
    /// to both gossip clients so a health reply closes the breaker that gates
    /// pulls and pushes. The HTTP timeout stays on this client.
    #[must_use]
    pub(crate) fn with_circuit_breaker(
        timeout: Duration,
        mining_address: IrysAddress,
        peer_id: IrysPeerId,
        consensus: &ConsensusConfig,
        runtime_handle: tokio::runtime::Handle,
        max_peer_response_bytes: u64,
        circuit_breaker: CircuitBreakerManager<IrysPeerId>,
    ) -> Self {
        Self {
            mining_address,
            peer_id,
            consensus: Arc::new(consensus.clone()),
            client: Client::builder()
                .timeout(timeout)
                .build()
                .expect("Failed to create reqwest client"),
            max_peer_response_bytes,
            circuit_breaker,
            runtime_handle,
            hydrate_cursor: Arc::new(AtomicUsize::new(0)),
            hydrate_pass: Arc::new(tokio::sync::Mutex::new(None)),
            announce_unsupported: Arc::default(),
            push_backpressure_backoff: PUSH_BACKPRESSURE_BACKOFF,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_push_backpressure_backoff(mut self, backoff: Duration) -> Self {
        self.push_backpressure_backoff = backoff;
        self
    }

    pub fn internal_client(&self) -> &Client {
        &self.client
    }

    async fn read_capped_bytes(&self, mut response: reqwest::Response) -> Result<Vec<u8>, String> {
        let cap = self.max_peer_response_bytes;
        if let Some(len) = response.content_length()
            && len > cap
        {
            return Err(format!(
                "peer response Content-Length {len} exceeds cap of {cap} bytes"
            ));
        }
        let mut buf = Vec::new();
        let mut total = 0_u64;
        loop {
            let next = response.chunk().await.map_err(|err| err.to_string())?;
            let Some(chunk) = next else {
                break;
            };
            let chunk_len = u64::try_from(chunk.len())
                .map_err(|_| "peer response chunk length does not fit in u64".to_string())?;
            total = irys_types::accumulate_response_bytes(total, chunk_len, cap)
                .map_err(|_| format!("peer response exceeds cap of {cap} bytes"))?;
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }

    /// Get circuit breaker metrics for monitoring
    pub fn circuit_breaker_metrics(
        &self,
    ) -> irys_utils::circuit_breaker::CircuitBreakerMetrics<IrysPeerId> {
        self.circuit_breaker.metrics()
    }

    /// Cleanup stale circuit breakers that haven't been accessed recently
    pub fn cleanup_stale_circuit_breakers(&self) {
        self.circuit_breaker.cleanup_stale();
    }

    fn check_circuit_breaker(&self, peer: &IrysPeerId) -> GossipResult<()> {
        if self.circuit_breaker.is_available(peer) {
            return Ok(());
        }
        tracing::debug!(peer.id = ?peer, "circuit breaker open, skipping request");
        Err(GossipError::CircuitBreakerOpen(*peer))
    }

    /// Admit one pull. `probe` grants a half-open trial even when the open
    /// cooldown has not elapsed. The source-peer body pull and the
    /// announced-chunk fetch are that probe: an authenticated header or
    /// announcement proves the peer can reach us, and this dial is the proof
    /// that we can reach them. Network fan-out passes `false`.
    fn admit_pull(&self, peer: &IrysPeerId, probe: bool) -> GossipResult<()> {
        let allowed = if probe {
            self.circuit_breaker.begin_probe(peer)
        } else {
            self.circuit_breaker.is_available(peer)
        };
        if allowed {
            return Ok(());
        }
        tracing::debug!(peer.id = ?peer, probe, "circuit breaker open, skipping request");
        Err(GossipError::CircuitBreakerOpen(*peer))
    }

    #[cfg(test)]
    pub(crate) fn circuit_breaker(&self) -> &CircuitBreakerManager<IrysPeerId> {
        &self.circuit_breaker
    }

    /// Request a specific data to be gossiped. Returns true if the peer has the data,
    /// and false if it doesn't.
    pub async fn make_get_data_request_and_update_the_score(
        &self,
        peer: &(IrysPeerId, PeerListItem),
        requested_data: GossipDataRequestV2,
        peer_list: &PeerList,
    ) -> GossipResult<GossipResponse<bool>> {
        self.check_circuit_breaker(&peer.0)?;

        let start_time = std::time::Instant::now();

        let res = if peer.1.protocol_version == irys_types::ProtocolVersion::V1 {
            if let GossipDataRequestV2::BlockBody(_) = requested_data {
                return Ok(GossipResponse::Rejected(
                    RejectionReason::UnsupportedFeature,
                ));
            }

            if let Some(req_v1) = requested_data.to_v1() {
                let wire_req: wire_types::GossipDataRequestV1 = req_v1.into();
                self.send_data_internal(
                    &peer.1.address.gossip,
                    GossipRoutes::GetData,
                    &wire_req,
                    ProtocolVersion::V1,
                )
                .await
            } else {
                Ok(GossipResponse::Rejected(
                    RejectionReason::UnsupportedFeature,
                ))
            }
        } else {
            let wire_req: wire_types::GossipDataRequestV2 = requested_data.into();
            self.send_data_internal(
                &peer.1.address.gossip,
                GossipRoutes::GetData,
                &wire_req,
                ProtocolVersion::V2,
            )
            .await
        };

        let response_time = start_time.elapsed();
        Self::handle_data_retrieval_score(
            peer_list,
            &res,
            &peer.0,
            response_time,
            &self.circuit_breaker,
        );
        res
    }

    async fn pull_block_body_from_v1_peer(
        &self,
        peer: &(IrysPeerId, PeerListItem),
        header: &IrysBlockHeader,
        peer_list: &PeerList,
    ) -> GossipResult<GossipResponse<Option<GossipDataV2>>> {
        let commitment_tx_ids = header.commitment_tx_ids();
        let Ok(data_tx_ids_map) = header.get_data_ledger_tx_ids() else {
            return Ok(GossipResponse::Rejected(RejectionReason::InvalidData));
        };
        let data_tx_ids: Vec<H256> = data_tx_ids_map.values().flatten().copied().collect();

        let mut commitment_transactions = Vec::new();
        let mut data_transactions = Vec::new();

        // Pull commitment transactions. The outer body pull already
        // admitted this peer. Another trial here would burn the window
        // on the transactions inside one body.
        for &tx_id in commitment_tx_ids {
            match self
                .pull_admitted_transaction_from_peer(tx_id, peer, peer_list)
                .await
            {
                Ok((_, IrysTransactionResponse::Commitment(tx))) => {
                    commitment_transactions.push(tx)
                }
                Ok((_, IrysTransactionResponse::Storage(_))) => {
                    return Ok(GossipResponse::Rejected(RejectionReason::InvalidData));
                }
                Err(err) => {
                    debug!("Failed to pull commitment tx {}: {:?}", tx_id, err);
                    return Ok(GossipResponse::Accepted(None));
                }
            }
        }

        // Pull data transactions. Same as the commitment loop: do not
        // admit the peer again.
        for tx_id in data_tx_ids {
            match self
                .pull_admitted_transaction_from_peer(tx_id, peer, peer_list)
                .await
            {
                Ok((_, IrysTransactionResponse::Storage(tx))) => data_transactions.push(tx),
                Ok((_, IrysTransactionResponse::Commitment(_))) => {
                    return Ok(GossipResponse::Rejected(RejectionReason::InvalidData));
                }
                Err(err) => {
                    debug!("Failed to pull data tx {}: {:?}", tx_id, err);
                    return Ok(GossipResponse::Accepted(None));
                }
            }
        }

        let block_body = BlockBody {
            block_hash: header.block_hash,
            data_transactions,
            commitment_transactions,
        };

        Ok(GossipResponse::Accepted(Some(GossipDataV2::BlockBody(
            Arc::new(block_body),
        ))))
    }

    /// Request specific data from the peer. Returns the data right away if the peer has it
    /// and updates the peer's score based on the result.
    async fn pull_primitive_data_and_update_the_score(
        &self,
        peer: &(IrysPeerId, PeerListItem),
        requested_data: GossipDataRequestV2,
        peer_list: &PeerList,
    ) -> GossipResult<GossipResponse<Option<GossipDataV2>>> {
        self.admit_pull(&peer.0, false)?;
        self.fetch_primitive_and_score(peer, requested_data, peer_list)
            .await
    }

    /// The pull itself. The caller has already admitted the peer, so this
    /// must not take another trial for the same request.
    async fn fetch_primitive_and_score(
        &self,
        peer: &(IrysPeerId, PeerListItem),
        requested_data: GossipDataRequestV2,
        peer_list: &PeerList,
    ) -> GossipResult<GossipResponse<Option<GossipDataV2>>> {
        let start_time = std::time::Instant::now();

        let res: GossipResult<GossipResponse<Option<GossipDataV2>>> =
            if peer.1.protocol_version == irys_types::ProtocolVersion::V1 {
                // BlockBody does not exist in V1 - reject early for safety
                if matches!(requested_data, GossipDataRequestV2::BlockBody(_)) {
                    return Ok(GossipResponse::Rejected(
                        RejectionReason::UnsupportedFeature,
                    ));
                }
                if let Some(req_v1) = requested_data.to_v1() {
                    let wire_req: wire_types::GossipDataRequestV1 = req_v1.into();
                    let res_v1: GossipResult<GossipResponse<Option<wire_types::GossipDataV1>>> =
                        self.send_data_internal(
                            &peer.1.address.gossip,
                            GossipRoutes::PullData,
                            &wire_req,
                            ProtocolVersion::V1,
                        )
                        .await;

                    res_v1.map(|response| match response {
                        GossipResponse::Accepted(maybe_data) => {
                            GossipResponse::Accepted(maybe_data.map(|wire| {
                                let canonical: irys_types::v1::GossipDataV1 = wire.into();
                                GossipDataV2::from(canonical)
                            }))
                        }
                        GossipResponse::Rejected(reason) => GossipResponse::Rejected(reason),
                    })
                } else {
                    Ok(GossipResponse::Rejected(
                        RejectionReason::UnsupportedFeature,
                    ))
                }
            } else {
                let wire_req: wire_types::GossipDataRequestV2 = requested_data.into();
                let res: GossipResult<GossipResponse<Option<wire_types::GossipDataV2>>> = self
                    .send_data_internal(
                        &peer.1.address.gossip,
                        GossipRoutes::PullData,
                        &wire_req,
                        ProtocolVersion::V2,
                    )
                    .await;
                res.map(|response| match response {
                    GossipResponse::Accepted(maybe_data) => {
                        GossipResponse::Accepted(maybe_data.map(Into::into))
                    }
                    GossipResponse::Rejected(reason) => GossipResponse::Rejected(reason),
                })
            };

        let response_time = start_time.elapsed();
        Self::handle_data_retrieval_score(
            peer_list,
            &res,
            &peer.0,
            response_time,
            &self.circuit_breaker,
        );

        res
    }

    /// Request specific data from the peer. Returns the data right away if the peer has it
    /// and updates the peer's score based on the result.
    async fn pull_data_and_update_the_score(
        &self,
        peer: &(IrysPeerId, PeerListItem),
        requested_data: GossipDataRequestV2,
        fallback_header: Option<&IrysBlockHeader>,
        peer_list: &PeerList,
        probe: bool,
    ) -> GossipResult<GossipResponse<Option<GossipDataV2>>> {
        self.admit_pull(&peer.0, probe)?;

        if peer.1.protocol_version == irys_types::ProtocolVersion::V1
            && let GossipDataRequestV2::BlockBody(_block_hash) = requested_data
        {
            let header = fallback_header
                .expect("BlockBody request must have fallback header for v1 peer compatibility");
            return self
                .pull_block_body_from_v1_peer(peer, header, peer_list)
                .await;
        }
        self.fetch_primitive_and_score(peer, requested_data, peer_list)
            .await
    }

    pub async fn get_info(&self, peer: PeerAddress) -> Result<NodeInfo, GossipClientError> {
        let url = format!(
            "{}{}",
            gossip_base_url(&peer.gossip, ProtocolVersion::V1),
            GossipRoutes::Info
        );
        let headers = traced_headers();
        let response = self
            .internal_client()
            .get(&url)
            .headers(headers)
            .send()
            .await;

        match response {
            Ok(resp) => {
                if !resp.status().is_success() {
                    Err(GossipClientError::GetRequest(
                        peer.gossip.to_string(),
                        resp.status().to_string(),
                    ))
                } else {
                    match self.read_capped_bytes(resp).await.and_then(|bytes| {
                        serde_json::from_slice::<GossipResponse<wire_types::NodeInfoV1>>(&bytes)
                            .map_err(|error| error.to_string())
                    }) {
                        Ok(GossipResponse::Accepted(wire_info)) => Ok(wire_info.into()),
                        Ok(GossipResponse::Rejected(reason)) => Err(GossipClientError::GetRequest(
                            peer.gossip.to_string(),
                            format!("Request rejected: {:?}", reason),
                        )),
                        Err(e) => Err(GossipClientError::GetJsonResponsePayload(
                            peer.gossip.to_string(),
                            e,
                        )),
                    }
                }
            }
            Err(e) => Err(GossipClientError::GetRequest(
                peer.gossip.to_string(),
                e.to_string(),
            )),
        }
    }

    pub async fn get_peer_list(
        &self,
        peer: SocketAddr,
    ) -> Result<Vec<PeerAddress>, GossipClientError> {
        let url = format!(
            "{}{}",
            gossip_base_url(&peer, ProtocolVersion::V1),
            GossipRoutes::PeerList
        );
        let headers = traced_headers();
        let response = self
            .internal_client()
            .get(&url)
            .headers(headers)
            .send()
            .await
            .map_err(|error| GossipClientError::GetRequest(peer.to_string(), error.to_string()))?;

        if !response.status().is_success() {
            return Err(GossipClientError::GetRequest(
                peer.to_string(),
                response.status().to_string(),
            ));
        }

        let bytes = self
            .read_capped_bytes(response)
            .await
            .map_err(|error| GossipClientError::GetJsonResponsePayload(peer.to_string(), error))?;
        let response: GossipResponse<Vec<PeerAddress>> =
            serde_json::from_slice(&bytes).map_err(|error| {
                GossipClientError::GetJsonResponsePayload(peer.to_string(), error.to_string())
            })?;

        match response {
            GossipResponse::Accepted(peers) => Ok(peers),
            GossipResponse::Rejected(reason) => Err(GossipClientError::GetRequest(
                peer.to_string(),
                format!("Request rejected: {:?}", reason),
            )),
        }
    }

    pub async fn post_handshake_v1(
        &self,
        peer: SocketAddr,
        version: HandshakeRequest,
    ) -> Result<PeerResponse, GossipClientError> {
        // V1 uses /version endpoint
        let url = format!(
            "{}{}",
            gossip_base_url(&peer, ProtocolVersion::V1),
            GossipRoutes::Version
        );
        debug!("Posting V1 handshake to {}: {:?}", url, version);
        let wire_req: wire_types::HandshakeRequestV1 = version.into();
        let headers = traced_headers();
        let response = self
            .internal_client()
            .post(&url)
            .headers(headers)
            .json(&wire_req)
            .send()
            .await
            .map_err(|error| GossipClientError::GetRequest(peer.to_string(), error.to_string()))?;

        if !response.status().is_success() {
            return Err(GossipClientError::GetRequest(
                peer.to_string(),
                response.status().to_string(),
            ));
        }

        let bytes = self
            .read_capped_bytes(response)
            .await
            .map_err(|error| GossipClientError::GetJsonResponsePayload(peer.to_string(), error))?;
        let response: GossipResponse<wire_types::HandshakeResponseV1> =
            serde_json::from_slice(&bytes).map_err(|error| {
                GossipClientError::GetJsonResponsePayload(peer.to_string(), error.to_string())
            })?;

        match response {
            GossipResponse::Accepted(v1_wire) => {
                let v1_response: HandshakeResponseV1 = v1_wire.into();
                // Convert V1 response to V2 format for internal compatibility
                let v2_response = HandshakeResponseV2 {
                    version: v1_response.version,
                    protocol_version: v1_response.protocol_version,
                    peers: v1_response.peers,
                    timestamp: v1_response.timestamp,
                    message: v1_response.message,
                    consensus_config_hash: H256::zero(), // V1 doesn't have consensus hash
                };
                Ok(PeerResponse::Accepted(v2_response))
            }
            GossipResponse::Rejected(reason) => match reason {
                RejectionReason::InvalidCredentials => Ok(PeerResponse::Rejected(
                    irys_types::version::RejectedResponse {
                        reason: irys_types::version::RejectionReason::InvalidCredentials,
                        message: Some("Invalid credentials provided".to_string()),
                        retry_after: None,
                    },
                )),
                RejectionReason::ProtocolMismatch => Ok(PeerResponse::Rejected(
                    irys_types::version::RejectedResponse {
                        reason: irys_types::version::RejectionReason::ProtocolMismatch,
                        message: Some("Protocol mismatch".to_string()),
                        retry_after: None,
                    },
                )),
                // A chain-ID mismatch is terminal: the peer is on a different
                // network and retrying won't help. Surface it as a rejection
                // (not a retryable request error) so we stop announcing to it.
                RejectionReason::ChainIdMismatch => Ok(PeerResponse::Rejected(
                    irys_types::version::RejectedResponse {
                        reason: irys_types::version::RejectionReason::NetworkMismatch,
                        message: Some(
                            "Chain ID mismatch — peer is on a different network".to_string(),
                        ),
                        retry_after: None,
                    },
                )),
                // Backpressure, not a fault: the peer is up and asking us to
                // come back later, so the caller backs off and retries rather
                // than recording an unexplained request failure.
                RejectionReason::RateLimited => {
                    Err(GossipClientError::RateLimited(peer.to_string()))
                }
                RejectionReason::HandshakeRequired(_)
                | RejectionReason::GossipDisabled
                | RejectionReason::InvalidData
                | RejectionReason::UnableToVerifyOrigin
                | RejectionReason::UnsupportedProtocolVersion(_)
                | RejectionReason::UnsupportedFeature => Err(GossipClientError::GetRequest(
                    peer.to_string(),
                    format!("Unexpected rejection reason: {:?}", reason),
                )),
            },
        }
    }

    pub async fn post_handshake_v2(
        &self,
        peer: SocketAddr,
        version: HandshakeRequestV2,
    ) -> Result<PeerResponse, GossipClientError> {
        // V2 uses /v2/handshake endpoint
        let url = format!(
            "{}{}",
            gossip_base_url(&peer, ProtocolVersion::V2),
            GossipRoutes::Handshake
        );
        debug!("Posting V2 handshake to {}: {:?}", url, version);
        let wire_req: wire_types::HandshakeRequestV2 = version.into();
        let headers = traced_headers();
        let response = self
            .internal_client()
            .post(&url)
            .headers(headers)
            .json(&wire_req)
            .send()
            .await
            .map_err(|error| GossipClientError::GetRequest(peer.to_string(), error.to_string()))?;

        if !response.status().is_success() {
            return Err(GossipClientError::GetRequest(
                peer.to_string(),
                response.status().to_string(),
            ));
        }

        let bytes = self
            .read_capped_bytes(response)
            .await
            .map_err(|error| GossipClientError::GetJsonResponsePayload(peer.to_string(), error))?;
        let response: GossipResponse<wire_types::HandshakeResponseV2> =
            serde_json::from_slice(&bytes).map_err(|error| {
                GossipClientError::GetJsonResponsePayload(peer.to_string(), error.to_string())
            })?;

        match response {
            GossipResponse::Accepted(wire_response) => {
                let version_response: HandshakeResponseV2 = wire_response.into();
                Ok(PeerResponse::Accepted(version_response))
            }
            GossipResponse::Rejected(reason) => match reason {
                RejectionReason::InvalidCredentials => Ok(PeerResponse::Rejected(
                    irys_types::version::RejectedResponse {
                        reason: irys_types::version::RejectionReason::InvalidCredentials,
                        message: Some("Invalid credentials provided".to_string()),
                        retry_after: None,
                    },
                )),
                RejectionReason::ProtocolMismatch => Ok(PeerResponse::Rejected(
                    irys_types::version::RejectedResponse {
                        reason: irys_types::version::RejectionReason::ProtocolMismatch,
                        message: Some("Protocol mismatch".to_string()),
                        retry_after: None,
                    },
                )),
                // A chain-ID mismatch is terminal: the peer is on a different
                // network and retrying won't help. Surface it as a rejection
                // (not a retryable request error) so we stop announcing to it.
                RejectionReason::ChainIdMismatch => Ok(PeerResponse::Rejected(
                    irys_types::version::RejectedResponse {
                        reason: irys_types::version::RejectionReason::NetworkMismatch,
                        message: Some(
                            "Chain ID mismatch — peer is on a different network".to_string(),
                        ),
                        retry_after: None,
                    },
                )),
                // Backpressure, not a fault: the peer is up and asking us to
                // come back later, so the caller backs off and retries rather
                // than recording an unexplained request failure.
                RejectionReason::RateLimited => {
                    Err(GossipClientError::RateLimited(peer.to_string()))
                }
                RejectionReason::HandshakeRequired(_)
                | RejectionReason::GossipDisabled
                | RejectionReason::InvalidData
                | RejectionReason::UnableToVerifyOrigin
                | RejectionReason::UnsupportedProtocolVersion(_)
                | RejectionReason::UnsupportedFeature => Err(GossipClientError::GetRequest(
                    peer.to_string(),
                    format!("Unexpected rejection reason: {:?}", reason),
                )),
            },
        }
    }

    pub async fn get_block_index(
        &self,
        peer: PeerAddress,
        query: BlockIndexQuery,
    ) -> Result<Vec<BlockIndexItem>, GossipClientError> {
        let url = format!(
            "{}{}",
            gossip_base_url(&peer.gossip, ProtocolVersion::V1),
            GossipRoutes::BlockIndex
        );
        let headers = traced_headers();
        let response = self
            .internal_client()
            .get(&url)
            .headers(headers)
            .query(&query)
            .send()
            .await;

        match response {
            Ok(resp) => {
                if !resp.status().is_success() {
                    Err(GossipClientError::GetRequest(
                        peer.gossip.to_string(),
                        resp.status().to_string(),
                    ))
                } else {
                    match self.read_capped_bytes(resp).await.and_then(|bytes| {
                        serde_json::from_slice::<GossipResponse<Vec<wire_types::BlockIndexItemV1>>>(
                            &bytes,
                        )
                        .map_err(|error| error.to_string())
                    }) {
                        Ok(GossipResponse::Accepted(wire_items)) => {
                            Ok(wire_items.into_iter().map(Into::into).collect())
                        }
                        Ok(GossipResponse::Rejected(reason)) => Err(GossipClientError::GetRequest(
                            peer.gossip.to_string(),
                            format!("Request rejected: {:?}", reason),
                        )),
                        Err(e) => Err(GossipClientError::GetJsonResponsePayload(
                            peer.gossip.to_string(),
                            e,
                        )),
                    }
                }
            }
            Err(e) => Err(GossipClientError::GetRequest(
                peer.gossip.to_string(),
                e.to_string(),
            )),
        }
    }

    pub async fn get_protocol_versions(
        &self,
        peer: PeerAddress,
    ) -> Result<Vec<u32>, GossipClientError> {
        let url = format!(
            "http://{}/gossip{}",
            peer.gossip,
            GossipRoutes::ProtocolVersion
        );
        let headers = traced_headers();
        let response = self
            .internal_client()
            .get(&url)
            .headers(headers)
            .send()
            .await
            .map_err(|error| {
                GossipClientError::GetRequest(peer.gossip.to_string(), error.to_string())
            })?;

        if !response.status().is_success() {
            // Very old V1 peers don't have the protocol versions endpoint.
            // If we get a non-500 error (e.g., 404 Not Found), assume it's an old V1 peer.
            if !response.status().is_server_error() {
                debug!(
                    "Peer {} doesn't have protocol versions endpoint, assuming V1",
                    peer.gossip
                );
                return Ok(vec![1]);
            }

            return Err(GossipClientError::GetRequest(
                peer.gossip.to_string(),
                response.status().to_string(),
            ));
        }

        // Tolerate both shapes for v1 backwards-compat:
        //   * `[1, 2]`  — current shape (array of supported versions)
        //   * `1`       — older v1 peers' `/protocol_version` endpoint, which
        //     returns the single u32 it understands. Rather than 404'ing on
        //     the route, those peers serve `Ok(1)`, so the path above (which
        //     looks at HTTP status) never fires for them.
        #[derive(serde::Deserialize)]
        #[serde(untagged)]
        enum ProtocolVersionsRepr {
            Many(Vec<u32>),
            Single(u32),
        }
        let bytes = self.read_capped_bytes(response).await.map_err(|error| {
            GossipClientError::GetJsonResponsePayload(peer.gossip.to_string(), error)
        })?;
        let parsed: ProtocolVersionsRepr = serde_json::from_slice(&bytes).map_err(|error| {
            GossipClientError::GetJsonResponsePayload(peer.gossip.to_string(), error.to_string())
        })?;
        let versions = match parsed {
            ProtocolVersionsRepr::Many(v) => v,
            ProtocolVersionsRepr::Single(v) => vec![v],
        };

        // Reject peers advertising too many versions to prevent DDoS attacks
        if versions.len() > MAX_PROTOCOL_VERSIONS {
            return Err(GossipClientError::GetRequest(
                peer.gossip.to_string(),
                format!(
                    "Peer returned {} protocol versions, exceeding maximum of {}",
                    versions.len(),
                    MAX_PROTOCOL_VERSIONS
                ),
            ));
        }

        Ok(versions)
    }

    /// Probe a peer's `/gossip/health` endpoint.
    ///
    /// The outcome distinguishes "serving us" from "answered but refusing us",
    /// because the two deserve different reputation treatment: a peer that
    /// declines until we re-handshake is alive and worth keeping enumerable,
    /// but it is not earning credit while it turns our probes away.
    #[instrument(level = "trace", skip(self, peer_list), fields(%peer_id))]
    pub async fn check_health(
        &self,
        peer_id: &IrysPeerId,
        peer: PeerAddress,
        protocol_version: ProtocolVersion,
        peer_list: &PeerList,
    ) -> Result<PeerHealth, GossipClientError> {
        // Do not consult the breaker. This GET is the recovery probe. The
        // inactive-peer loop and the hydrate pass already bound how often it runs.
        let url = format!(
            "{}{}",
            gossip_base_url(&peer.gossip, protocol_version),
            GossipRoutes::Health
        );
        let peer_addr_str = peer.gossip.to_string();

        let headers = traced_headers();
        let response = match self
            .internal_client()
            .get(&url)
            .headers(headers)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(error) => {
                tracing::debug!(
                    peer.id = ?peer_id,
                    error = %error,
                    "health check request failed, recording circuit breaker failure"
                );
                self.circuit_breaker.record_failure(peer_id);
                return Err(GossipClientError::GetRequest(
                    peer_addr_str,
                    error.to_string(),
                ));
            }
        };

        if !response.status().is_success() {
            self.circuit_breaker.record_failure(peer_id);
            return Err(GossipClientError::HealthCheck(
                peer_addr_str,
                response.status(),
            ));
        }

        let response: GossipResponse<bool> = match self.read_capped_bytes(response).await {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(parsed) => parsed,
                Err(error) => {
                    self.circuit_breaker.record_failure(peer_id);
                    return Err(GossipClientError::GetJsonResponsePayload(
                        peer_addr_str,
                        error.to_string(),
                    ));
                }
            },
            Err(error) => {
                self.circuit_breaker.record_failure(peer_id);
                return Err(GossipClientError::GetJsonResponsePayload(
                    peer_addr_str,
                    error,
                ));
            }
        };

        match response {
            GossipResponse::Accepted(is_gossip_enabled) => {
                if is_gossip_enabled {
                    self.circuit_breaker.record_success(peer_id);
                    // Serving again. Both the inactive-peer loop and hydrate
                    // reach this probe, so the rank bit is cleared here.
                    peer_list.clear_not_gossiping(peer_id);
                    Ok(PeerHealth::Healthy)
                } else {
                    self.circuit_breaker.record_failure(peer_id);
                    Ok(PeerHealth::Unhealthy)
                }
            }
            GossipResponse::Rejected(reason) => {
                warn!("Health check rejected with reason: {:?}", reason);
                // Exhaustive on purpose: a new rejection reason must not inherit
                // a neighbour's answer. Split on whether the reason clears itself.
                match reason {
                    RejectionReason::HandshakeRequired(requirement) => {
                        warn!("Health check requires handshake: {:?}", requirement);
                        // The peer answered, so the breaker closes. A recorded
                        // failure would block pulls and pushes for the cooldown.
                        // The handshake below is what restores gossip service.
                        self.circuit_breaker.record_success(peer_id);
                        peer_list.initiate_handshake(peer.api, peer.gossip, true);
                        Ok(PeerHealth::AnsweredNotServing)
                    }
                    // The peer answered. Backpressure clears on its own, so
                    // there is nothing to initiate. Close the breaker.
                    RejectionReason::RateLimited => {
                        self.circuit_breaker.record_success(peer_id);
                        Ok(PeerHealth::AnsweredNotServing)
                    }
                    // The peer answered, so it is reachable and the breaker
                    // closes. GossipDisabled means this peer will not gossip
                    // to the rest of the network. The peer is not offline.
                    // Callers mark it online and its score is left unchanged.
                    RejectionReason::GossipDisabled => {
                        self.circuit_breaker.record_success(peer_id);
                        // Reachable, online, lower pull rank. The inactive-peer
                        // loop and hydrate both call this probe.
                        peer_list.mark_not_gossiping(peer_id);
                        Ok(PeerHealth::AnsweredNotServing)
                    }
                    RejectionReason::InvalidData
                    | RejectionReason::UnableToVerifyOrigin
                    | RejectionReason::InvalidCredentials
                    | RejectionReason::ProtocolMismatch
                    | RejectionReason::UnsupportedProtocolVersion(_)
                    | RejectionReason::UnsupportedFeature
                    | RejectionReason::ChainIdMismatch => {
                        self.circuit_breaker.record_failure(peer_id);
                        Ok(PeerHealth::Unhealthy)
                    }
                }
            }
        }
    }

    /// Pre-serialize a `GossipDataV2` once into `(GossipRoutes, bytes::Bytes)` for V2 peers.
    /// Returns `None` on serialization failure.
    pub fn pre_serialize_for_broadcast(
        &self,
        data: &GossipDataV2,
    ) -> Option<(GossipRoutes, bytes::Bytes)> {
        let (route, json_result) = match data {
            GossipDataV2::Chunk(chunk) => (
                GossipRoutes::Chunk,
                serde_json::to_vec(&self.create_request_v2_ref(chunk.as_ref())),
            ),
            GossipDataV2::Transaction(header) => (
                GossipRoutes::Transaction,
                serde_json::to_vec(&self.create_request_v2_ref(header)),
            ),
            GossipDataV2::CommitmentTransaction(tx) => (
                GossipRoutes::CommitmentTx,
                serde_json::to_vec(&self.create_request_v2_ref(tx)),
            ),
            GossipDataV2::BlockHeader(header) => {
                if header.poa.chunk.is_none() && header.poa_chunk_required() {
                    error!(
                        target = "p2p::gossip_client::pre_serialize",
                        block.hash = ?header.block_hash,
                        "Pre-serializing a block header without the POA chunk"
                    );
                }
                (
                    GossipRoutes::Block,
                    serde_json::to_vec(&self.create_request_v2_ref(header.as_ref())),
                )
            }
            GossipDataV2::BlockBody(body) => (
                GossipRoutes::BlockBody,
                serde_json::to_vec(&self.create_request_v2_ref(body.as_ref())),
            ),
            GossipDataV2::ExecutionPayload(payload) => (
                GossipRoutes::ExecutionPayload,
                serde_json::to_vec(&self.create_request_v2_ref(payload)),
            ),
            GossipDataV2::IngressProof(proof) => (
                GossipRoutes::IngressProof,
                serde_json::to_vec(&self.create_request_v2_ref(proof)),
            ),
        };
        match json_result {
            Ok(b) => Some((route, bytes::Bytes::from(b))),
            Err(e) => {
                warn!(?route, "Failed to pre-serialize gossip data: {}", e);
                None
            }
        }
    }

    /// Send pre-serialized JSON body to a V2 peer. Skips serialization — posts raw bytes.
    async fn send_preserialized(
        &self,
        gossip_address: &SocketAddr,
        route: GossipRoutes,
        body: bytes::Bytes,
    ) -> GossipResult<GossipResponse<()>> {
        let url = format!(
            "{}{}",
            gossip_base_url(gossip_address, ProtocolVersion::V2),
            route
        );

        debug!("Sending pre-serialized data to {}", url);

        let mut headers = traced_headers();
        headers.insert(
            reqwest::header::CONTENT_TYPE,
            reqwest::header::HeaderValue::from_static("application/json"),
        );

        let response = self
            .client
            .post(&url)
            .headers(headers)
            .body(body)
            .send()
            .await
            .map_err(|response_error| {
                GossipError::Network(format!(
                    "Failed to send data to {}: {}",
                    url, response_error
                ))
            })?;

        let status = response.status();

        match status {
            StatusCode::OK => self.parse_gossip_response(&url, response).await,
            _ => {
                let error_text = match self.read_capped_bytes(response).await {
                    Ok(bytes) => String::from_utf8(bytes)
                        .unwrap_or_else(|_| "peer response is not valid utf-8".to_string()),
                    Err(cap_error) => {
                        return Err(GossipError::Network(format!(
                            "API request {url} failed with status: {status} - {cap_error}"
                        )));
                    }
                };
                Err(GossipError::Network(format!(
                    "API request {} failed with status: {} - {}",
                    url, status, error_text
                )))
            }
        }
    }

    async fn parse_gossip_response<R: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        response: reqwest::Response,
    ) -> GossipResult<R> {
        let bytes = self.read_capped_bytes(response).await.map_err(|e| {
            GossipError::Network(format!("Failed to read response from {url}: {e}"))
        })?;
        let text = String::from_utf8(bytes).map_err(|_| {
            GossipError::Network(format!("peer response from {url} is not valid utf-8"))
        })?;

        if text.trim().is_empty() {
            return Err(GossipError::Network(format!("Empty response from {}", url)));
        }

        let parsed = serde_json::from_str(&text).map_err(|e| {
            GossipError::Network(format!(
                "{}: Failed to parse JSON: {} - Response: {}",
                url, e, text
            ))
        })?;
        Ok(parsed)
    }

    /// Spawns a detached task that sends pre-serialized data, updates peer score, and records cache seen.
    pub fn send_preserialized_detached(
        &self,
        peer: (&IrysPeerId, &PeerListItem),
        route: GossipRoutes,
        body: bytes::Bytes,
        peer_list: &PeerList,
        cache: Arc<GossipCache>,
        gossip_cache_key: GossipCacheKey,
    ) {
        let client = self.clone();
        let peer_list = peer_list.clone();
        let peer_id = *peer.0;
        let peer = peer.1.clone();
        let span = tracing::Span::current();

        self.runtime_handle.spawn(
            async move {
                let result = client
                    .push_preserialized_with_backoff(&peer_id, &peer.address.gossip, route, body)
                    .await;
                Self::complete_push(
                    &peer_list,
                    &result,
                    &peer_id,
                    &client.circuit_breaker,
                    &cache,
                    gossip_cache_key,
                    "pre-serialized push",
                );
            }
            .instrument(span),
        );
    }

    /// Send one pre-serialized push, repeating while the peer is rate-limiting.
    /// The final response is returned uninterpreted so the caller can score it
    /// and decide whether the peer has the data.
    async fn push_preserialized_with_backoff(
        &self,
        peer_id: &IrysPeerId,
        address: &SocketAddr,
        route: GossipRoutes,
        body: bytes::Bytes,
    ) -> GossipResult<GossipResponse<()>> {
        // One admission for the whole push. A rate-limit retry is the same
        // offer, and each check takes a half-open trial. Spending the window
        // here leaves none for the source-peer body pull.
        self.check_circuit_breaker(peer_id)?;
        self.push_preserialized_retries(address, route, body).await
    }

    /// Rate-limit retries for a push whose admission is already settled.
    /// A chunk-announce 404 uses this so the fallback does not take a second
    /// half-open trial.
    async fn push_preserialized_retries(
        &self,
        address: &SocketAddr,
        route: GossipRoutes,
        body: bytes::Bytes,
    ) -> GossipResult<GossipResponse<()>> {
        let mut attempt = 0_u32;
        loop {
            let result = self.send_preserialized(address, route, body.clone()).await;
            if !push_response_rate_limited(&result) || attempt == PUSH_BACKPRESSURE_RETRIES {
                return result;
            }
            let shift = 1_u32.checked_shl(attempt).unwrap_or(u32::MAX);
            tokio::time::sleep(self.push_backpressure_backoff.saturating_mul(shift)).await;
            attempt = attempt.saturating_add(1);
        }
    }

    /// Send data to a peer
    ///
    /// # Errors
    ///
    /// If the peer is offline or the request fails, an error is returned.
    async fn send_data(
        &self,
        peer: &PeerListItem,
        data: &GossipDataV2,
    ) -> GossipResult<GossipResponse<()>> {
        if peer.protocol_version == irys_types::ProtocolVersion::V1 {
            if let GossipDataV2::BlockBody(_) = data {
                return Ok(GossipResponse::Rejected(
                    RejectionReason::UnsupportedFeature,
                ));
            }

            if let Some(data_v1) = data.to_v1() {
                return self.send_data_v1(peer, &data_v1).await;
            }

            return Ok(GossipResponse::Rejected(
                RejectionReason::UnsupportedFeature,
            ));
        }

        match data {
            GossipDataV2::Chunk(unpacked_chunk) => {
                let wire: wire_types::UnpackedChunk = unpacked_chunk.as_ref().clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::Chunk,
                    wire,
                    ProtocolVersion::V2,
                )
                .await
            }
            GossipDataV2::Transaction(irys_transaction_header) => {
                let wire: wire_types::DataTransactionHeader =
                    irys_transaction_header.clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::Transaction,
                    wire,
                    ProtocolVersion::V2,
                )
                .await
            }
            GossipDataV2::CommitmentTransaction(commitment_tx) => {
                let wire: wire_types::CommitmentTransaction = commitment_tx.clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::CommitmentTx,
                    wire,
                    ProtocolVersion::V2,
                )
                .await
            }
            GossipDataV2::BlockHeader(irys_block_header) => {
                if irys_block_header.poa.chunk.is_none() && irys_block_header.poa_chunk_required() {
                    error!(
                        target = "p2p::gossip_client::send_data",
                        block.hash = ?irys_block_header.block_hash,
                        "Sending a block header without the POA chunk"
                    );
                }
                let wire: wire_types::IrysBlockHeader = irys_block_header.as_ref().clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::Block,
                    wire,
                    ProtocolVersion::V2,
                )
                .await
            }
            GossipDataV2::BlockBody(block_body) => {
                let wire: wire_types::BlockBody = block_body.as_ref().clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::BlockBody,
                    wire,
                    ProtocolVersion::V2,
                )
                .await
            }
            GossipDataV2::ExecutionPayload(execution_payload) => {
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::ExecutionPayload,
                    execution_payload.clone(), // clone: Block not Arc-wrapped, send_data_internal takes ownership
                    ProtocolVersion::V2,
                )
                .await
            }
            GossipDataV2::IngressProof(ingress_proof) => {
                let wire: wire_types::IngressProof = ingress_proof.clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::IngressProof,
                    wire,
                    ProtocolVersion::V2,
                )
                .await
            }
        }
    }

    async fn send_data_v1(
        &self,
        peer: &PeerListItem,
        data: &irys_types::v1::GossipDataV1,
    ) -> GossipResult<GossipResponse<()>> {
        use irys_types::v1::GossipDataV1;
        match data {
            GossipDataV1::Chunk(unpacked_chunk) => {
                let wire: wire_types::UnpackedChunk = unpacked_chunk.clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::Chunk,
                    &wire,
                    ProtocolVersion::V1,
                )
                .await
            }
            GossipDataV1::Transaction(irys_transaction_header) => {
                let wire: wire_types::DataTransactionHeader =
                    irys_transaction_header.clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::Transaction,
                    &wire,
                    ProtocolVersion::V1,
                )
                .await
            }
            GossipDataV1::CommitmentTransaction(commitment_tx) => {
                let wire: wire_types::CommitmentTransaction = commitment_tx.clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::CommitmentTx,
                    &wire,
                    ProtocolVersion::V1,
                )
                .await
            }
            GossipDataV1::Block(irys_block_header) => {
                if irys_block_header.poa.chunk.is_none() && irys_block_header.poa_chunk_required() {
                    error!(
                        target = "p2p::gossip_client::send_data",
                        block.hash = ?irys_block_header.block_hash,
                        "Sending a block header without the POA chunk"
                    );
                }
                let wire: wire_types::IrysBlockHeader = irys_block_header.as_ref().clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::Block,
                    &wire,
                    ProtocolVersion::V1,
                )
                .await
            }
            GossipDataV1::ExecutionPayload(execution_payload) => {
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::ExecutionPayload,
                    execution_payload,
                    ProtocolVersion::V1,
                )
                .await
            }
            GossipDataV1::IngressProof(ingress_proof) => {
                let wire: wire_types::IngressProof = ingress_proof.clone().into();
                self.send_data_internal(
                    &peer.address.gossip,
                    GossipRoutes::IngressProof,
                    &wire,
                    ProtocolVersion::V1,
                )
                .await
            }
        }
    }

    #[instrument(name = "send_data_internal", skip_all, fields(%route, ?protocol_version))]
    async fn send_data_internal<T, R>(
        &self,
        gossip_address: &SocketAddr,
        route: GossipRoutes,
        data: T,
        protocol_version: ProtocolVersion,
    ) -> GossipResult<GossipResponse<R>>
    where
        T: Serialize,
        for<'de> R: Deserialize<'de>,
    {
        // Construct URL based on protocol version
        let url = format!(
            "{}{}",
            gossip_base_url(gossip_address, protocol_version),
            route
        );

        debug!("Sending data to {} using {:?}", url, protocol_version);

        let headers = traced_headers();

        let response = match protocol_version {
            ProtocolVersion::V1 => {
                let req = self.create_request_v1(data);
                self.client
                    .post(&url)
                    .headers(headers)
                    .json(&req)
                    .send()
                    .await
            }
            ProtocolVersion::V2 => {
                let req = self.create_request_v2(data);
                self.client
                    .post(&url)
                    .headers(headers)
                    .json(&req)
                    .send()
                    .await
            }
        };

        let response = response.map_err(|response_error| {
            GossipError::Network(format!(
                "Failed to send data to {}: {}",
                url, response_error
            ))
        })?;

        let status = response.status();

        match status {
            StatusCode::OK => {
                let bytes = self.read_capped_bytes(response).await.map_err(|e| {
                    GossipError::Network(format!("Failed to read response from {url}: {e}"))
                })?;
                let text = String::from_utf8(bytes).map_err(|_| {
                    GossipError::Network(format!("peer response from {url} is not valid utf-8"))
                })?;

                if text.trim().is_empty() {
                    return Err(GossipError::Network(format!("Empty response from {}", url)));
                }

                let body = serde_json::from_str(&text).map_err(|e| {
                    GossipError::Network(format!(
                        "{}: Failed to parse JSON: {} - Response: {}",
                        url, e, text
                    ))
                })?;
                Ok(body)
            }
            _ => {
                let error_text = match self.read_capped_bytes(response).await {
                    Ok(bytes) => String::from_utf8(bytes)
                        .unwrap_or_else(|_| "peer response is not valid utf-8".to_string()),
                    Err(cap_error) => {
                        return Err(GossipError::Network(format!(
                            "API request {url} failed with status: {status} - {cap_error}"
                        )));
                    }
                };
                Err(GossipError::Network(format!(
                    "API request {} failed with status: {} - {}",
                    url, status, error_text
                )))
            }
        }
    }

    fn handle_score<T>(
        peer_list: &PeerList,
        result: &GossipResult<GossipResponse<T>>,
        peer_id: &IrysPeerId,
        circuit_breaker: &CircuitBreakerManager<IrysPeerId>,
    ) {
        match result {
            Ok(GossipResponse::Accepted(_)) => {
                peer_list.increase_peer_score_by_peer_id(peer_id, ScoreIncreaseReason::DataRequest);
                peer_list.set_is_online_by_peer_id(peer_id, true);
                circuit_breaker.record_success(peer_id);
            }
            // The peer answered, so it is reachable. The half-open trial is
            // a success. Not a delivery: no score change, no online change,
            // and the seen-cache still allows a later offer. Leaving the
            // trial unsettled would refuse the source-peer body pull for the
            // whole cooldown.
            Ok(GossipResponse::Rejected(
                RejectionReason::RateLimited
                | RejectionReason::HandshakeRequired(_)
                | RejectionReason::GossipDisabled,
            ))
            | Err(GossipError::RateLimited) => {
                circuit_breaker.record_success(peer_id);
            }
            Ok(GossipResponse::Rejected(_)) => {
                peer_list.decrease_peer_score_by_peer_id(
                    peer_id,
                    ScoreDecreaseReason::NetworkError("gossip push rejected".to_string()),
                );
                circuit_breaker.record_failure(peer_id);
            }
            // The send never started. There is no dial to score.
            Err(GossipError::CircuitBreakerOpen(_)) => {}
            Err(err) => {
                if let GossipError::Network(_message) = err {
                    debug!(
                        "Setting peer {:?} status to 'offline' due to a network error",
                        peer_id
                    );
                    peer_list.set_is_online_by_peer_id(peer_id, false);
                }
                peer_list.decrease_peer_score_by_peer_id(
                    peer_id,
                    ScoreDecreaseReason::NetworkError(format!("{:?}", err)),
                );
                circuit_breaker.record_failure(peer_id);
            }
        }
    }

    /// Score the final push once, and record the peer as having the data only
    /// when it accepted.
    fn complete_push<T>(
        peer_list: &PeerList,
        result: &GossipResult<GossipResponse<T>>,
        peer_id: &IrysPeerId,
        circuit_breaker: &CircuitBreakerManager<IrysPeerId>,
        cache: &GossipCache,
        key: GossipCacheKey,
        context: &str,
    ) {
        Self::complete_send(peer_list, result, peer_id, circuit_breaker, context);
        if push_response_accepted(result)
            && let Err(err) = cache.record_seen(*peer_id, key)
        {
            error!("Error recording seen data in cache: {:?}", err);
        }
    }

    fn complete_send<T>(
        peer_list: &PeerList,
        result: &GossipResult<GossipResponse<T>>,
        peer_id: &IrysPeerId,
        circuit_breaker: &CircuitBreakerManager<IrysPeerId>,
        context: &str,
    ) {
        Self::handle_score(peer_list, result, peer_id, circuit_breaker);
        if push_response_accepted(result) {
            return;
        }
        if push_response_rate_limited(result) {
            record_gossip_outbound_error("rate_limited");
            debug!(?peer_id, context, "peer rate-limited a gossip push");
            return;
        }
        if let Err(GossipError::CircuitBreakerOpen(_)) = result {
            record_gossip_outbound_error("circuit_breaker_open");
            return;
        }
        if let Err(error) = result {
            record_gossip_outbound_error(gossip_error_type(error));
            error!(?error, ?peer_id, context, "Error sending data to peer");
        } else {
            record_gossip_outbound_error("rejected");
            warn!(?peer_id, context, "peer rejected a gossip push");
        }
    }

    /// Handle scoring for data retrieval operations based on response time and success
    fn handle_data_retrieval_score<T: PullDelivery>(
        peer_list: &PeerList,
        result: &GossipResult<GossipResponse<T>>,
        peer_id: &IrysPeerId,
        response_time: Duration,
        circuit_breaker: &CircuitBreakerManager<IrysPeerId>,
    ) {
        match result {
            Ok(GossipResponse::Accepted(payload)) if payload.is_delivery() => {
                // The peer served this pull, so the next sample ranks it
                // with peers that gossip.
                peer_list.clear_not_gossiping(peer_id);
            }
            // An empty body is an answer, not a delivery. A fast
            // `Accepted(None)` must not earn `TimelyResponse` or clear
            // `not_gossiping`. The trial still closes: leaving it unsettled
            // refuses this peer for the whole cooldown.
            Ok(GossipResponse::Accepted(_)) => {
                circuit_breaker.record_success(peer_id);
                return;
            }
            // The peer answered, so the half-open trial is a success.
            // Not a delivery: no score change and no online mark. The
            // push path records the same success.
            Ok(GossipResponse::Rejected(
                RejectionReason::RateLimited
                | RejectionReason::HandshakeRequired(_)
                | RejectionReason::GossipDisabled,
            )) => {
                circuit_breaker.record_success(peer_id);
                return;
            }
            // Same class as a rejected push: the peer will not serve
            // this data. Do not raise the score. Record the failure.
            Ok(GossipResponse::Rejected(_)) => {
                peer_list.decrease_peer_score_by_peer_id(
                    peer_id,
                    ScoreDecreaseReason::NetworkError("gossip pull rejected".to_string()),
                );
                circuit_breaker.record_failure(peer_id);
                return;
            }
            Err(err) => {
                peer_list.decrease_peer_score_by_peer_id(
                    peer_id,
                    ScoreDecreaseReason::NetworkError(format!(
                        "handle_data_retrieval_score resulted in an error: {:?}",
                        err
                    )),
                );
                circuit_breaker.record_failure(peer_id);
                return;
            }
        };
        if response_time <= FAST_RESPONSE_THRESHOLD {
            peer_list.increase_peer_score_by_peer_id(peer_id, ScoreIncreaseReason::TimelyResponse);
        } else if response_time <= NORMAL_RESPONSE_THRESHOLD {
            peer_list.increase_peer_score_by_peer_id(peer_id, ScoreIncreaseReason::Online);
        } else {
            peer_list.decrease_peer_score_by_peer_id(peer_id, ScoreDecreaseReason::SlowResponse);
        }
        // Only an accepted pull is a delivery.
        peer_list.set_is_online_by_peer_id(peer_id, true);
        circuit_breaker.record_success(peer_id);
    }

    /// Sends data to a peer and update their score in a detached task
    pub fn send_data_and_update_the_score_detached(
        &self,
        peer: (&IrysPeerId, &PeerListItem),
        data: Arc<GossipDataV2>,
        peer_list: &PeerList,
        cache: Arc<GossipCache>,
        gossip_cache_key: GossipCacheKey,
    ) {
        let client = self.clone();
        let peer_list = peer_list.clone();
        let peer_id = *peer.0;
        let peer = peer.1.clone();

        self.runtime_handle.spawn(async move {
            let result = client.push_data_with_backoff(&peer_id, &peer, &data).await;
            Self::complete_push(
                &peer_list,
                &result,
                &peer_id,
                &client.circuit_breaker,
                &cache,
                gossip_cache_key,
                "gossip push",
            );
        });
    }

    async fn push_data_with_backoff(
        &self,
        peer_id: &IrysPeerId,
        peer: &PeerListItem,
        data: &GossipDataV2,
    ) -> GossipResult<GossipResponse<()>> {
        // Same rule as the pre-serialized push: one admission, then every
        // rate-limit retry rides on it.
        self.check_circuit_breaker(peer_id)?;
        let mut attempt = 0_u32;
        loop {
            let result = self.send_data(peer, data).await;
            if !push_response_rate_limited(&result) || attempt == PUSH_BACKPRESSURE_RETRIES {
                return result;
            }
            let shift = 1_u32.checked_shl(attempt).unwrap_or(u32::MAX);
            tokio::time::sleep(self.push_backpressure_backoff.saturating_mul(shift)).await;
            attempt = attempt.saturating_add(1);
        }
    }

    /// Sends data to a peer without updating their score
    pub fn send_data_without_score_update(
        &self,
        peer: (&IrysPeerId, &PeerListItem),
        data: Arc<GossipDataV2>,
    ) {
        let client = self.clone();
        let peer = peer.1.clone();

        self.runtime_handle.spawn(async move {
            if let Err(e) = client.send_data(&peer, &data).await {
                record_gossip_outbound_error(gossip_error_type(&e));
                error!("Error sending data to peer: {}", e);
            }
        });
    }

    /// Sends data to a peer and updates their score specifically for data requests
    pub fn send_data_and_update_score_for_request(
        &self,
        peer: (&IrysPeerId, &PeerListItem),
        data: Arc<GossipDataV2>,
        peer_list: &PeerList,
    ) {
        let client = self.clone();
        let peer_list = peer_list.clone();
        let peer_id = *peer.0;
        let peer = peer.1.clone();

        self.runtime_handle.spawn(async move {
            let result = client.send_data(&peer, &data).await;
            match &result {
                Ok(_) => {
                    peer_list
                        .increase_peer_score_by_peer_id(&peer_id, ScoreIncreaseReason::DataRequest);
                }
                Err(err) => {
                    record_gossip_outbound_error(gossip_error_type(err));
                    peer_list.decrease_peer_score_by_peer_id(
                        &peer_id,
                        ScoreDecreaseReason::NetworkError(format!(
                            "send_data_and_update_score_for_request resulted in an error: {:?}",
                            err
                        )),
                    );
                }
            }
        });
    }

    fn create_request_v1<T>(&self, data: T) -> wire_types::GossipRequestV1<T> {
        wire_types::GossipRequestV1 {
            miner_address: self.mining_address,
            data,
        }
    }

    pub(crate) fn peer_lacks_announce(&self, peer_id: &IrysPeerId) -> bool {
        let expired = match self.announce_unsupported.get(peer_id) {
            Some(at) if at.elapsed() < ANNOUNCE_UNSUPPORTED_TTL => return true,
            Some(_) => true,
            None => false,
        };
        if expired {
            self.announce_unsupported.remove(peer_id);
        }
        false
    }

    /// Offer an announcement. On 404, remember the peer, then lazily serialize
    /// and push the body only when `push_fallback` is provided.
    pub(crate) fn send_chunk_announcement_detached(
        &self,
        peer: (&IrysPeerId, &PeerListItem),
        announcement: crate::wire_types::ChunkAnnouncement,
        push_fallback: Option<LazyPreserialized>,
        peer_list: &PeerList,
        cache: Arc<GossipCache>,
        gossip_cache_key: GossipCacheKey,
    ) {
        let client = self.clone();
        let peer_list = peer_list.clone();
        let peer_id = *peer.0;
        let address = peer.1.address.gossip;
        let span = tracing::Span::current();
        self.runtime_handle.spawn(
            async move {
                let result = match client.check_circuit_breaker(&peer_id) {
                    Err(error) => Err(error),
                    Ok(()) => {
                        match client.announce_retries(&address, &announcement).await {
                            AnnounceOutcome::Answered(result) => result,
                            AnnounceOutcome::RouteMissing => {
                                client
                                    .announce_unsupported
                                    .insert(peer_id, std::time::Instant::now());
                                // The 404 answered the admission above. Settle
                                // that trial, then push without taking another.
                                client.circuit_breaker.record_success(&peer_id);
                                let Some(lazy_fallback) = push_fallback else {
                                    debug!(
                                        ?peer_id,
                                        "peer lacks the chunk announce route; no body fallback"
                                    );
                                    return;
                                };
                                let Some((push_route, push_body)) =
                                    lazy_fallback.get_or_serialize(&client)
                                else {
                                    warn!(
                                        ?peer_id,
                                        "failed to serialize fallback chunk body after 404"
                                    );
                                    return;
                                };
                                let result = client
                                    .push_preserialized_retries(&address, push_route, push_body)
                                    .await;
                                Self::complete_push(
                                    &peer_list,
                                    &result,
                                    &peer_id,
                                    &client.circuit_breaker,
                                    &cache,
                                    gossip_cache_key,
                                    "chunk fallback push",
                                );
                                return;
                            }
                        }
                    }
                };
                // Announcement acceptance is admission; only body pushes update delivery bookkeeping.
                Self::complete_send(
                    &peer_list,
                    &result,
                    &peer_id,
                    &client.circuit_breaker,
                    "chunk announcement",
                );
            }
            .instrument(span),
        );
    }

    /// Rate-limit retries for an announcement whose admission is already
    /// settled. A 429 means the peer is busy, not that it lacks the route,
    /// so this does not push the body and does not remember the peer as old.
    async fn announce_retries(
        &self,
        address: &SocketAddr,
        announcement: &crate::wire_types::ChunkAnnouncement,
    ) -> AnnounceOutcome {
        let mut attempt = 0_u32;
        loop {
            let outcome = self.send_chunk_announcement(address, announcement).await;
            let AnnounceOutcome::Answered(result) = &outcome else {
                return outcome;
            };
            if !push_response_rate_limited(result) || attempt == PUSH_BACKPRESSURE_RETRIES {
                return outcome;
            }
            let shift = 1_u32.checked_shl(attempt).unwrap_or(u32::MAX);
            tokio::time::sleep(self.push_backpressure_backoff.saturating_mul(shift)).await;
            attempt = attempt.saturating_add(1);
        }
    }

    pub(crate) async fn send_chunk_announcement(
        &self,
        address: &SocketAddr,
        announcement: &crate::wire_types::ChunkAnnouncement,
    ) -> AnnounceOutcome {
        let url = format!(
            "{}{}",
            gossip_base_url(address, ProtocolVersion::V2),
            GossipRoutes::ChunkAnnounce.as_str()
        );
        let body = self.create_request_v2(*announcement);
        let response = match self
            .client
            .post(&url)
            .headers(traced_headers())
            .json(&body)
            .send()
            .await
        {
            Ok(response) => response,
            Err(error) => {
                return AnnounceOutcome::Answered(Err(GossipError::Network(format!(
                    "Failed to send chunk announcement to {url}: {error}"
                ))));
            }
        };
        match response.status() {
            StatusCode::NOT_FOUND => AnnounceOutcome::RouteMissing,
            StatusCode::OK => {
                AnnounceOutcome::Answered(self.parse_gossip_response(&url, response).await)
            }
            status => AnnounceOutcome::Answered(Err(GossipError::Network(format!(
                "chunk announcement to {url} failed with status {status}"
            )))),
        }
    }

    /// Fetch an announced chunk from one source. Scored like any pull, and
    /// admitted as a recovery probe: the announcement proves the source
    /// reached us. `Ok(None)`: the source no longer has the body.
    pub(crate) async fn fetch_chunk(
        &self,
        peer_id: &IrysPeerId,
        address: &SocketAddr,
        announcement: &crate::wire_types::ChunkAnnouncement,
        peer_list: &PeerList,
        timeout: Duration,
    ) -> GossipResult<Option<UnpackedChunk>> {
        self.admit_pull(peer_id, true)?;
        let url = format!(
            "{}{}",
            gossip_base_url(address, ProtocolVersion::V2),
            GossipRoutes::ChunkFetch.as_str()
        );
        let started = std::time::Instant::now();
        let body = self.create_request_v2(*announcement);
        let request = async {
            match self
                .client
                .post(&url)
                .headers(traced_headers())
                .json(&body)
                .send()
                .await
            {
                Ok(response) if response.status() == StatusCode::OK => {
                    self.parse_gossip_response(&url, response).await
                }
                Ok(response) => Err(GossipError::Network(format!(
                    "chunk fetch from {url} failed with status {}",
                    response.status()
                ))),
                Err(error) => Err(GossipError::Network(format!(
                    "chunk fetch from {url} failed: {error}"
                ))),
            }
        };
        // Settle the breaker on a network deadline, just as on the HTTP client's timeout.
        let result: GossipResult<GossipResponse<Option<crate::wire_types::UnpackedChunk>>> =
            tokio::time::timeout(timeout, request)
                .await
                .unwrap_or_else(|_| Err(GossipError::Network("chunk fetch timed out".to_owned())));
        Self::handle_data_retrieval_score(
            peer_list,
            &result,
            peer_id,
            started.elapsed(),
            &self.circuit_breaker,
        );
        match result? {
            GossipResponse::Accepted(maybe) => Ok(maybe.map(Into::into)),
            GossipResponse::Rejected(RejectionReason::RateLimited) => Err(GossipError::RateLimited),
            GossipResponse::Rejected(reason) => Err(GossipError::Network(format!(
                "chunk fetch rejected: {reason:?}"
            ))),
        }
    }

    fn create_request_v2<T>(&self, data: T) -> wire_types::GossipRequestV2<T> {
        wire_types::GossipRequestV2 {
            peer_id: self.peer_id,
            miner_address: self.mining_address,
            data,
        }
    }

    fn create_request_v2_ref<'a, T>(&self, data: &'a T) -> GossipRequestV2Ref<'a, T> {
        GossipRequestV2Ref {
            peer_id: self.peer_id,
            miner_address: self.mining_address,
            data,
        }
    }

    pub async fn pull_block_header_from_network(
        &self,
        block_hash: BlockHash,
        use_trusted_peers_only: bool,
        peer_list: &PeerList,
    ) -> Result<(IrysPeerId, Arc<IrysBlockHeader>), PeerNetworkError> {
        let data_request = GossipDataRequestV2::BlockHeader(block_hash);
        self.pull_data_from_network(
            data_request,
            None,
            use_trusted_peers_only,
            peer_list,
            |gossip_data| self.requested_block_header(block_hash, gossip_data),
        )
        .await
    }

    pub async fn pull_block_body_from_network(
        &self,
        header: Arc<IrysBlockHeader>,
        use_trusted_peers_only: bool,
        peer_list: &PeerList,
    ) -> Result<(IrysPeerId, SealedBlock), PeerNetworkError> {
        let data_request = GossipDataRequestV2::BlockBody(header.block_hash);
        self.pull_data_from_network(
            data_request,
            Some(&header),
            use_trusted_peers_only,
            peer_list,
            |gossip_data| match gossip_data {
                GossipDataV2::BlockBody(body) => SealedBlock::new(
                    Arc::clone(&header),
                    Arc::unwrap_or_clone(body),
                    self.consensus.chain_id,
                )
                .map_err(|e| {
                    PeerNetworkError::UnexpectedData(format!("Invalid block body: {e:?}"))
                }),
                GossipDataV2::Chunk(_)
                | GossipDataV2::Transaction(_)
                | GossipDataV2::CommitmentTransaction(_)
                | GossipDataV2::BlockHeader(_)
                | GossipDataV2::ExecutionPayload(_)
                | GossipDataV2::IngressProof(_) => Err(PeerNetworkError::UnexpectedData(format!(
                    "Expected BlockBody, got {:?}",
                    gossip_data.data_type_and_id()
                ))),
            },
        )
        .await
    }

    /// Pull a block body from a specific peer, updating its score accordingly.
    pub async fn pull_block_body_from_peer(
        &self,
        header: &Arc<IrysBlockHeader>,
        peer: &(IrysPeerId, PeerListItem),
        peer_list: &PeerList,
    ) -> Result<(IrysPeerId, SealedBlock), PeerNetworkError> {
        let data_request = GossipDataRequestV2::BlockBody(header.block_hash);
        let (peer_id, body) = self
            .pull_data_from_peer_with_retry(
                data_request,
                Some(header.as_ref()),
                peer,
                peer_list,
                Self::block_body,
                true,
            )
            .await?;

        let sealed = SealedBlock::new(
            Arc::clone(header),
            Arc::unwrap_or_clone(body),
            self.consensus.chain_id,
        )
        .map_err(|e| PeerNetworkError::InvalidBlockBody {
            peer_id,
            reason: format!("{e:?}"),
        })?;
        Ok((peer_id, sealed))
    }

    pub async fn pull_payload_from_network(
        &self,
        evm_payload_hash: B256,
        use_trusted_peers_only: bool,
        peer_list: &PeerList,
    ) -> Result<(IrysPeerId, Block), PeerNetworkError> {
        let data_request = GossipDataRequestV2::ExecutionPayload(evm_payload_hash);
        self.pull_data_from_network(
            data_request,
            None,
            use_trusted_peers_only,
            peer_list,
            |gossip_data| Self::requested_execution_payload(evm_payload_hash, gossip_data),
        )
        .await
    }

    pub async fn pull_transaction_from_network(
        &self,
        tx_id: H256,
        use_trusted_peers_only: bool,
        peer_list: &PeerList,
    ) -> Result<(IrysPeerId, IrysTransactionResponse), PeerNetworkError> {
        let data_request = GossipDataRequestV2::Transaction(tx_id);
        self.pull_data_from_network(
            data_request,
            None,
            use_trusted_peers_only,
            peer_list,
            |gossip_data| Self::transaction(tx_id, gossip_data),
        )
        .await
    }

    /// The caller has already admitted `peer`. Score the transaction, and
    /// do not take another breaker trial for it.
    async fn pull_admitted_transaction_from_peer(
        &self,
        tx_id: H256,
        peer: &(IrysPeerId, PeerListItem),
        peer_list: &PeerList,
    ) -> Result<(IrysPeerId, IrysTransactionResponse), PeerNetworkError> {
        let data_request = GossipDataRequestV2::Transaction(tx_id);
        self.pull_with_handshake_retry(
            data_request.clone(),
            peer,
            peer_list,
            |gossip_data| Self::transaction(tx_id, gossip_data),
            || self.fetch_primitive_and_score(peer, data_request.clone(), peer_list),
        )
        .await
    }

    /// Pull a block from a specific peer, updating its score accordingly.
    pub async fn pull_block_header_from_peer(
        &self,
        block_hash: BlockHash,
        peer: &(IrysPeerId, PeerListItem),
        peer_list: &PeerList,
    ) -> Result<(IrysPeerId, Arc<IrysBlockHeader>), PeerNetworkError> {
        let data_request = GossipDataRequestV2::BlockHeader(block_hash);
        let (peer_id, header) = self
            .pull_data_from_peer_with_retry(data_request, None, peer, peer_list, Self::block, false)
            .await?;
        if let Err(err) = Self::ensure_requested_block_header(block_hash, &header)
            .and_then(|()| self.ensure_authentic_block_header(&header))
        {
            peer_list.decrease_peer_score_by_peer_id(
                &peer_id,
                ScoreDecreaseReason::BogusData(format!("{err}")),
            );
            return Err(err);
        }
        Ok((peer_id, header))
    }

    pub async fn pull_transaction_from_peer(
        &self,
        tx_id: H256,
        peer: &(IrysPeerId, PeerListItem),
        peer_list: &PeerList,
    ) -> Result<(IrysPeerId, IrysTransactionResponse), PeerNetworkError> {
        let data_request = GossipDataRequestV2::Transaction(tx_id);
        // Use primitive fetch to avoid recursion: pull_data_and_update_the_score
        // can call pull_block_body_from_v1_peer which calls pull_transaction_from_peer.
        self.pull_primitive_data_from_peer_with_retry(
            data_request,
            peer,
            peer_list,
            |gossip_data| Self::transaction(tx_id, gossip_data),
        )
        .await
    }

    fn block(gossip_data: GossipDataV2) -> Result<Arc<IrysBlockHeader>, PeerNetworkError> {
        match gossip_data {
            GossipDataV2::BlockHeader(block) => Ok(block),
            GossipDataV2::Chunk(_)
            | GossipDataV2::Transaction(_)
            | GossipDataV2::CommitmentTransaction(_)
            | GossipDataV2::BlockBody(_)
            | GossipDataV2::ExecutionPayload(_)
            | GossipDataV2::IngressProof(_) => Err(PeerNetworkError::UnexpectedData(format!(
                "Expected IrysBlockHeader, got {:?}",
                gossip_data.data_type_and_id()
            ))),
        }
    }

    /// The reply must be an authentic full header for the requested block.
    fn requested_block_header(
        &self,
        requested_hash: BlockHash,
        gossip_data: GossipDataV2,
    ) -> Result<Arc<IrysBlockHeader>, PeerNetworkError> {
        let header = Self::block(gossip_data)?;
        Self::ensure_requested_block_header(requested_hash, &header)?;
        self.ensure_authentic_block_header(&header)?;
        Ok(header)
    }

    fn ensure_authentic_block_header(
        &self,
        header: &IrysBlockHeader,
    ) -> Result<(), PeerNetworkError> {
        if let Err(error) = block_header_fields_are_canonical(header) {
            return Err(PeerNetworkError::UnexpectedData(error.to_string()));
        }
        if let Err(error) = header.check_v2_admission_bounds(&self.consensus) {
            return Err(PeerNetworkError::UnexpectedData(error.to_string()));
        }
        if !header.is_signature_and_poa_chunk_valid(&self.consensus) {
            return Err(PeerNetworkError::UnexpectedData(
                "Invalid block signature or PoA chunk".into(),
            ));
        }
        Ok(())
    }

    fn ensure_requested_block_header(
        requested_hash: BlockHash,
        header: &IrysBlockHeader,
    ) -> Result<(), PeerNetworkError> {
        if header.block_hash != requested_hash {
            return Err(PeerNetworkError::UnexpectedData(format!(
                "Requested block header {requested_hash}, got {}",
                header.block_hash
            )));
        }
        Ok(())
    }

    fn execution_payload(gossip_data: GossipDataV2) -> Result<Block, PeerNetworkError> {
        match gossip_data {
            GossipDataV2::ExecutionPayload(block) => Ok(block),
            GossipDataV2::Chunk(_)
            | GossipDataV2::Transaction(_)
            | GossipDataV2::CommitmentTransaction(_)
            | GossipDataV2::BlockHeader(_)
            | GossipDataV2::BlockBody(_)
            | GossipDataV2::IngressProof(_) => Err(PeerNetworkError::UnexpectedData(format!(
                "Expected ExecutionPayload, got {:?}",
                gossip_data.data_type_and_id()
            ))),
        }
    }

    /// A payload whose hash is not the requested one, whose body does not
    /// match its header, or whose cached transaction hashes are wrong is bogus
    /// data from the peer: the pull scores the peer down and tries the next one.
    fn requested_execution_payload(
        requested_hash: B256,
        gossip_data: GossipDataV2,
    ) -> Result<Block, PeerNetworkError> {
        let block = Self::execution_payload(gossip_data)?;
        let sealed_block = block.seal_slow();
        let received_hash = sealed_block.hash();
        if received_hash != requested_hash {
            return Err(PeerNetworkError::UnexpectedData(format!(
                "Requested execution payload {requested_hash}, got {received_hash}"
            )));
        }
        validate_payload_body(&sealed_block)
            .map_err(|err| PeerNetworkError::UnexpectedData(err.to_string()))?;
        Ok(sealed_block.into_block())
    }

    fn transaction(
        requested_id: H256,
        gossip_data: GossipDataV2,
    ) -> Result<IrysTransactionResponse, PeerNetworkError> {
        let transaction = match gossip_data {
            GossipDataV2::Transaction(tx) => Ok(IrysTransactionResponse::Storage(tx)),
            GossipDataV2::CommitmentTransaction(tx) => Ok(IrysTransactionResponse::Commitment(tx)),
            GossipDataV2::Chunk(_)
            | GossipDataV2::BlockHeader(_)
            | GossipDataV2::BlockBody(_)
            | GossipDataV2::ExecutionPayload(_)
            | GossipDataV2::IngressProof(_) => Err(PeerNetworkError::UnexpectedData(format!(
                "Expected Transaction or CommitmentTransaction, got {:?}",
                gossip_data.data_type_and_id()
            ))),
        }?;
        let (received_id, signature_valid) = match &transaction {
            IrysTransactionResponse::Storage(tx) => (tx.id(), tx.is_signature_valid()),
            IrysTransactionResponse::Commitment(tx) => (tx.id(), tx.is_signature_valid()),
        };
        if received_id != requested_id {
            return Err(PeerNetworkError::UnexpectedData(format!(
                "Requested transaction {requested_id}, got {received_id}"
            )));
        }
        if !signature_valid {
            return Err(PeerNetworkError::UnexpectedData(format!(
                "Transaction {received_id} has an invalid signature"
            )));
        }
        Ok(transaction)
    }

    fn block_body(gossip_data: GossipDataV2) -> Result<Arc<BlockBody>, PeerNetworkError> {
        match gossip_data {
            GossipDataV2::BlockBody(body) => Ok(body),
            GossipDataV2::Chunk(_)
            | GossipDataV2::Transaction(_)
            | GossipDataV2::CommitmentTransaction(_)
            | GossipDataV2::BlockHeader(_)
            | GossipDataV2::ExecutionPayload(_)
            | GossipDataV2::IngressProof(_) => Err(PeerNetworkError::UnexpectedData(format!(
                "Expected BlockBody, got {:?}",
                gossip_data.data_type_and_id()
            ))),
        }
    }

    /// Pull data from a specific peer with a single handshake retry.
    ///
    /// Runs the provided `fetch` closure up to twice. On the first attempt,
    /// if the peer responds with `HandshakeRequired`, a handshake is initiated
    /// and the request is retried once.
    async fn pull_with_handshake_retry<T, F, Fut, M>(
        &self,
        data_request: GossipDataRequestV2,
        peer: &(IrysPeerId, PeerListItem),
        peer_list: &PeerList,
        map_data: M,
        fetch: F,
    ) -> Result<(IrysPeerId, T), PeerNetworkError>
    where
        F: Fn() -> Fut,
        Fut: std::future::Future<Output = GossipResult<GossipResponse<Option<GossipDataV2>>>>,
        M: Fn(GossipDataV2) -> Result<T, PeerNetworkError>,
    {
        for attempt in 0..2 {
            let result = fetch().await;
            match Self::handle_peer_pull_response(
                result,
                &data_request,
                peer,
                peer_list,
                &map_data,
                attempt,
            )
            .await
            {
                PeerPullOutcome::Ok(val) => return Ok(val),
                PeerPullOutcome::Err(e) => return Err(e),
                PeerPullOutcome::RetryAfterHandshake => continue,
            }
        }
        unreachable!("loop always returns: attempt 1 never yields RetryAfterHandshake")
    }

    /// Pull data using `pull_data_and_update_the_score` with handshake retry.
    ///
    /// Includes circuit breaker checks and V1 BlockBody compatibility handling.
    /// Used by `pull_block_body_from_peer` and `pull_block_header_from_peer`.
    async fn pull_data_from_peer_with_retry<T>(
        &self,
        data_request: GossipDataRequestV2,
        fallback_header: Option<&IrysBlockHeader>,
        peer: &(IrysPeerId, PeerListItem),
        peer_list: &PeerList,
        map_data: fn(GossipDataV2) -> Result<T, PeerNetworkError>,
        probe: bool,
    ) -> Result<(IrysPeerId, T), PeerNetworkError> {
        self.pull_with_handshake_retry(data_request.clone(), peer, peer_list, map_data, || {
            self.pull_data_and_update_the_score(
                peer,
                data_request.clone(),
                fallback_header,
                peer_list,
                probe,
            )
        })
        .await
    }

    /// Like `pull_data_from_peer_with_retry` but uses
    /// `pull_primitive_data_and_update_the_score` to avoid the recursive cycle
    /// through `pull_block_body_from_v1_peer` → `pull_transaction_from_peer`.
    /// Used by `pull_transaction_from_peer`.
    async fn pull_primitive_data_from_peer_with_retry<T, M>(
        &self,
        data_request: GossipDataRequestV2,
        peer: &(IrysPeerId, PeerListItem),
        peer_list: &PeerList,
        map_data: M,
    ) -> Result<(IrysPeerId, T), PeerNetworkError>
    where
        M: Fn(GossipDataV2) -> Result<T, PeerNetworkError>,
    {
        self.pull_with_handshake_retry(data_request.clone(), peer, peer_list, map_data, || {
            self.pull_primitive_data_and_update_the_score(peer, data_request.clone(), peer_list)
        })
        .await
    }

    /// Shared response handling for single-peer pull retries.
    async fn handle_peer_pull_response<T, M>(
        result: GossipResult<GossipResponse<Option<GossipDataV2>>>,
        data_request: &GossipDataRequestV2,
        peer: &(IrysPeerId, PeerListItem),
        peer_list: &PeerList,
        map_data: M,
        attempt: u32,
    ) -> PeerPullOutcome<T>
    where
        M: Fn(GossipDataV2) -> Result<T, PeerNetworkError>,
    {
        match result {
            Ok(response) => match response {
                GossipResponse::Accepted(Some(data)) => match map_data(data) {
                    Ok(mapped) => PeerPullOutcome::Ok((peer.0, mapped)),
                    Err(e) => {
                        peer_list.decrease_peer_score_by_peer_id(
                            &peer.0,
                            ScoreDecreaseReason::BogusData(format!("{e}")),
                        );
                        PeerPullOutcome::Err(e)
                    }
                },
                GossipResponse::Accepted(None) => {
                    PeerPullOutcome::Err(PeerNetworkError::FailedToRequestData(format!(
                        "Peer {} did not have the requested {:?}",
                        peer.0, data_request
                    )))
                }
                GossipResponse::Rejected(reason) => {
                    debug!(
                        "Peer {:?} rejected {:?} request: {:?}",
                        peer.0, data_request, reason
                    );
                    match reason {
                        RejectionReason::HandshakeRequired(handshake_reason) => {
                            warn!(
                                "Request {:?} requires handshake: {:?}",
                                data_request, handshake_reason
                            );
                            peer_list.initiate_handshake(
                                peer.1.address.api,
                                peer.1.address.gossip,
                                true,
                            );
                            if attempt == 0 {
                                debug!("Waiting for handshake to complete...");
                                tokio::time::sleep(HANDSHAKE_WAIT_TIMEOUT).await;
                                return PeerPullOutcome::RetryAfterHandshake;
                            }
                        }
                        RejectionReason::InvalidCredentials | RejectionReason::ProtocolMismatch => {
                            warn!(
                                "Peer {:?} rejected {:?} with {:?}",
                                peer.0, data_request, reason
                            );
                        }
                        RejectionReason::InvalidData
                        | RejectionReason::RateLimited
                        | RejectionReason::GossipDisabled
                        | RejectionReason::UnableToVerifyOrigin
                        | RejectionReason::UnsupportedProtocolVersion(_)
                        | RejectionReason::UnsupportedFeature
                        | RejectionReason::ChainIdMismatch => {}
                    }
                    PeerPullOutcome::Err(PeerNetworkError::FailedToRequestData(format!(
                        "Peer {:?} rejected {:?} request: {:?}",
                        peer.0, data_request, reason
                    )))
                }
            },
            Err(err) => match err {
                GossipError::PeerNetwork(e) => PeerPullOutcome::Err(e),
                other @ (GossipError::Network(_)
                | GossipError::CircuitBreakerOpen(_)
                | GossipError::InvalidPeer(_)
                | GossipError::Cache(_)
                | GossipError::Internal(_)
                | GossipError::InvalidData(_)
                | GossipError::BlockPool(_)
                | GossipError::TransactionIsAlreadyHandled
                | GossipError::CommitmentValidation(_)
                | GossipError::RateLimited
                | GossipError::Advisory(_)) => {
                    PeerPullOutcome::Err(PeerNetworkError::FailedToRequestData(other.to_string()))
                }
            },
        }
    }

    /// Build the candidate peer set for a network pull.
    ///
    /// Returns up to 5 peers (filtered to exclude peers whose circuit-breaker
    /// is open), plus the count of peers excluded by the filter (pre-truncate).
    /// Shuffle first, then stable-partition so peers that gossip come before
    /// peers in `not_gossiping`. The shuffle order inside each group stays.
    /// `not_gossiping` peers remain eligible and fill slots that serving peers
    /// did not take. The breaker filter runs after the partition and before
    /// truncate, so a closed breaker does not consume one of the 5 slots.
    /// Trusted-only callers get the full trusted set; general callers get every
    /// active+online peer sorted by reputation — capping the pool *before* the
    /// CB filter would let a cluster of high-score CB-open peers starve the
    /// pull even when healthy peers are available further down the list.
    /// Caller must handle the empty-result case (no peers known).
    pub(crate) fn select_candidates_for_pull(
        &self,
        peer_list: &PeerList,
        use_trusted_peers_only: bool,
    ) -> (Vec<(IrysPeerId, PeerListItem)>, usize) {
        let mut peers = if use_trusted_peers_only {
            peer_list.online_trusted_peers()
        } else {
            peer_list.top_active_peers(None, None)
        };
        peers.shuffle(&mut rand::thread_rng());
        // Stable partition. `not_gossiping` peers stay eligible, but a peer
        // that still gossips fills a slot first. The shuffled order inside
        // each group stays, so a rolling restart cannot shuffle the serving
        // peer out of every sample.
        let not_gossiping = peer_list.not_gossiping();
        let mut demoted = Vec::new();
        let mut gossiping = Vec::with_capacity(peers.len());
        for peer in peers.drain(..) {
            if not_gossiping.contains(&peer.0) {
                demoted.push(peer);
            } else {
                gossiping.push(peer);
            }
        }
        gossiping.append(&mut demoted);
        peers = gossiping;
        let before = peers.len();
        peers.retain(|(peer_id, _)| self.circuit_breaker.would_allow(peer_id));
        let cb_filtered = before - peers.len();
        peers.truncate(5);
        (peers, cb_filtered)
    }

    pub async fn pull_data_from_network<T>(
        &self,
        data_request: GossipDataRequestV2,
        fallback_header: Option<&IrysBlockHeader>,
        use_trusted_peers_only: bool,
        peer_list: &PeerList,
        map_data: impl Fn(GossipDataV2) -> Result<T, PeerNetworkError>,
    ) -> Result<(IrysPeerId, T), PeerNetworkError> {
        let (peers, cb_filtered_count) =
            self.select_candidates_for_pull(peer_list, use_trusted_peers_only);
        let kind = pull_kind_label(&data_request);
        for _ in 0..cb_filtered_count {
            crate::metrics::record_gossip_pull_failure(kind, "cb_filtered");
        }

        if peers.is_empty() {
            crate::metrics::record_gossip_pull_failure(kind, "no_peers_available");
            return Err(PeerNetworkError::NoPeersAvailable);
        }

        // Try up to DATA_REQUEST_RETRIES rounds across peers; only retry peers on transient errors.
        // Last error per peer wins: when a peer is re-queued across rounds, each round's
        // `insert(peer_id, ...)` overwrites the previous error. Intended for the diagnostic
        // summary in `format_pull_failure_summary` — not a historical record. If you need
        // per-attempt history, switch to `Vec<(IrysPeerId, GossipError)>` and update the
        // summary formatter accordingly.
        let mut errors_by_peer: BTreeMap<IrysPeerId, GossipError> = BTreeMap::new();

        // Track peers eligible for retry across rounds (transient failures only)
        let mut retryable_peers = peers.clone();

        // Peers that responded HandshakeRequired in any round. After the inner loop
        // we wait for handshakes to complete and retry these specifically, even
        // when other peers in the round failed for non-handshake reasons.
        let mut handshake_retry_candidates: Vec<(IrysPeerId, PeerListItem)> = Vec::new();
        let mut had_any_attempts = false;

        for attempt in 1..=DATA_REQUEST_RETRIES {
            // If no peers remain to try, stop early
            if retryable_peers.is_empty() {
                break;
            }

            // Fan-out concurrently to all retryable peers in this round and accept first success

            let current_round = retryable_peers.clone();
            let mut futs = futures::stream::FuturesUnordered::new();

            for peer in current_round {
                let gc = self.clone();
                let dr = data_request.clone();
                let pl = peer_list;
                let fh = fallback_header;
                futs.push(async move {
                    let peer_id = peer.0;
                    let res = gc
                        .pull_data_and_update_the_score(&peer, dr, fh, pl, false)
                        .await;
                    (peer_id, peer, res)
                });
            }

            let mut next_retryable = Vec::new();

            while let Some((peer_id, peer, result)) = futs.next().await {
                had_any_attempts = true;
                match result {
                    Ok(GossipResponse::Accepted(maybe_data)) => {
                        match maybe_data {
                            Some(data) => match map_data(data) {
                                Ok(data) => {
                                    debug!(
                                        "Successfully pulled {:?} from peer {}",
                                        data_request, peer_id
                                    );
                                    // Drop remaining futures to cancel outstanding requests
                                    return Ok((peer_id, data));
                                }
                                Err(err) => {
                                    warn!("Failed to map data from peer {}: {}", peer_id, err);
                                    peer_list.decrease_peer_score_by_peer_id(
                                        &peer_id,
                                        ScoreDecreaseReason::BogusData(format!("{err}")),
                                    );
                                    let synth = GossipError::from(err);
                                    crate::metrics::record_gossip_pull_failure(
                                        kind,
                                        pull_failure_reason(&synth),
                                    );
                                    errors_by_peer.insert(peer_id, synth);
                                    // Not retriable: don't include this peer for future rounds
                                }
                            },
                            None => {
                                debug!("Peer {} doesn't have {:?}", peer_id, data_request);
                                let synth = GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Peer {peer_id} did not have requested data {data_request:?}"
                                    )),
                                );
                                crate::metrics::record_gossip_pull_failure(
                                    kind,
                                    pull_failure_reason(&synth),
                                );
                                errors_by_peer.insert(peer_id, synth);
                                // Peer doesn't have this data yet; keep for future rounds in case
                                // it receives the data via gossip between rounds.
                                next_retryable.push(peer);
                            }
                        }
                    }
                    Ok(GossipResponse::Rejected(reason)) => {
                        warn!(
                            "Peer {} rejected the request: {:?}: {:?}",
                            peer_id, data_request, reason
                        );
                        // Capture rejection-specific label before the move into `match reason`.
                        // Each inner arm wraps its synth error in
                        // PeerNetworkError::FailedToRequestData, which would otherwise collapse
                        // every variant to "failed_to_request_data" via pull_failure_reason.
                        let reason_label = pull_rejection_reason(&reason);
                        match reason {
                            RejectionReason::HandshakeRequired(handshake_reason) => {
                                warn!(
                                    "Data request {:?} requires handshake: {:?}",
                                    data_request, handshake_reason
                                );
                                peer_list.initiate_handshake(
                                    peer.1.address.api,
                                    peer.1.address.gossip,
                                    true,
                                );
                                let synth = GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Request {:?}: Peer {:?} requires a handshake",
                                        data_request, peer_id
                                    )),
                                );
                                crate::metrics::record_gossip_pull_failure(kind, reason_label);
                                errors_by_peer.insert(peer_id, synth);
                                // Retry this peer after HANDSHAKE_WAIT_TIMEOUT, regardless of
                                // other peers' outcomes — its handshake may complete by then.
                                // Invariant: a peer can appear in `handshake_retry_candidates`
                                // at most once per call, because this arm moves `peer` and does
                                // NOT push it to `next_retryable`, so it drops out of
                                // `retryable_peers` for subsequent rounds. Do not add a
                                // `next_retryable.push(peer.clone())` here without also
                                // deduping the candidates Vec — otherwise the post-loop retry
                                // would send duplicate requests to the same peer.
                                handshake_retry_candidates.push(peer);
                            }
                            RejectionReason::GossipDisabled => {
                                let synth = GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Request {:?}: Peer {:?} has gossip disabled",
                                        data_request, peer_id
                                    )),
                                );
                                crate::metrics::record_gossip_pull_failure(kind, reason_label);
                                errors_by_peer.insert(peer_id, synth);
                            }
                            RejectionReason::InvalidData => {
                                let synth = GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Request {:?}: Peer {:?} reported invalid data",
                                        data_request, peer_id
                                    )),
                                );
                                crate::metrics::record_gossip_pull_failure(kind, reason_label);
                                errors_by_peer.insert(peer_id, synth);
                            }
                            RejectionReason::RateLimited => {
                                let synth = GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Request {:?}: Peer {:?} rate limited the request",
                                        data_request, peer_id
                                    )),
                                );
                                crate::metrics::record_gossip_pull_failure(kind, reason_label);
                                errors_by_peer.insert(peer_id, synth);
                            }
                            RejectionReason::UnableToVerifyOrigin => {
                                let synth = GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Request {:?}: Peer {:?} unable to verify our origin",
                                        data_request, peer_id
                                    )),
                                );
                                crate::metrics::record_gossip_pull_failure(kind, reason_label);
                                errors_by_peer.insert(peer_id, synth);
                            }
                            RejectionReason::InvalidCredentials
                            | RejectionReason::ProtocolMismatch
                            | RejectionReason::ChainIdMismatch => {
                                let synth = GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Request {:?}: Peer {:?} rejected with {:?}",
                                        data_request, peer_id, reason
                                    )),
                                );
                                crate::metrics::record_gossip_pull_failure(kind, reason_label);
                                errors_by_peer.insert(peer_id, synth);
                            }
                            RejectionReason::UnsupportedProtocolVersion(unsupported_version) => {
                                let synth = GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Request {:?}: Peer {:?} doesn't support protocol version {:?}",
                                        data_request, peer_id, unsupported_version
                                    )),
                                );
                                crate::metrics::record_gossip_pull_failure(kind, reason_label);
                                errors_by_peer.insert(peer_id, synth);
                            }
                            RejectionReason::UnsupportedFeature => {
                                let synth = GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "Request {:?}: Peer {:?} doesn't support the requested feature",
                                        data_request, peer_id
                                    )),
                                );
                                crate::metrics::record_gossip_pull_failure(kind, reason_label);
                                errors_by_peer.insert(peer_id, synth);
                            }
                        }
                        // Do not retry the same peer on rejection
                    }
                    Err(err) => {
                        warn!(
                            "Failed to fetch {:?} from peer {:?} (attempt {}/{}): {}",
                            data_request, peer_id, attempt, DATA_REQUEST_RETRIES, &err
                        );
                        crate::metrics::record_gossip_pull_failure(kind, pull_failure_reason(&err));
                        let requeue = should_requeue_peer_after_error(&err);
                        errors_by_peer.insert(peer_id, err);
                        if requeue {
                            next_retryable.push(peer);
                        }
                    }
                }
            }

            retryable_peers = next_retryable;

            // minimal delay between attempts, skip after final iteration
            if attempt != DATA_REQUEST_RETRIES {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        // If any peer responded HandshakeRequired, wait for handshakes and retry just those.
        // Runs even when other peers failed for non-handshake reasons — the targeted
        // retry is cheap (only the handshake-required subset) and catches a peer whose
        // handshake completes while the rest of the round is busy with unrelated failures.
        if had_any_attempts && !handshake_retry_candidates.is_empty() {
            debug!(
                "{} peer(s) requested handshake for {:?}. Waiting {}s for handshake completion...",
                handshake_retry_candidates.len(),
                data_request,
                HANDSHAKE_WAIT_TIMEOUT.as_secs()
            );

            tokio::time::sleep(HANDSHAKE_WAIT_TIMEOUT).await;

            let mut retry_futs = futures::stream::FuturesUnordered::new();
            for peer in &handshake_retry_candidates {
                let gc = self.clone();
                let dr = data_request.clone();
                let pl = peer_list;
                let fh = fallback_header;
                retry_futs.push(async move {
                    let peer_id = peer.0;
                    let res = gc
                        .pull_data_and_update_the_score(peer, dr, fh, pl, false)
                        .await;
                    (peer_id, res)
                });
            }

            while let Some((peer_id, result)) = retry_futs.next().await {
                match result {
                    Ok(GossipResponse::Accepted(Some(data))) => match map_data(data) {
                        Ok(data) => {
                            debug!(
                                "Successfully retrieved {:?} from peer {} after handshake wait",
                                data_request, peer_id
                            );
                            return Ok((peer_id, data));
                        }
                        Err(err) => {
                            warn!(
                                "Failed to map data from peer {} after handshake wait: {}",
                                peer_id, err
                            );
                            peer_list.decrease_peer_score_by_peer_id(
                                &peer_id,
                                ScoreDecreaseReason::BogusData(format!("{err}")),
                            );
                            let synth = GossipError::from(err);
                            crate::metrics::record_gossip_pull_failure(
                                kind,
                                pull_failure_reason(&synth),
                            );
                            errors_by_peer.insert(peer_id, synth);
                        }
                    },
                    Ok(GossipResponse::Accepted(None)) => {
                        let synth = GossipError::from(PeerNetworkError::FailedToRequestData(
                            format!(
                                "Peer {peer_id} did not have requested data {data_request:?} after handshake wait"
                            ),
                        ));
                        crate::metrics::record_gossip_pull_failure(
                            kind,
                            pull_failure_reason(&synth),
                        );
                        errors_by_peer.insert(peer_id, synth);
                    }
                    Ok(GossipResponse::Rejected(reason)) => {
                        let synth = GossipError::from(PeerNetworkError::FailedToRequestData(
                            format!(
                                "Peer {peer_id} rejected {data_request:?} after handshake wait: {reason:?}"
                            ),
                        ));
                        // Use pull_rejection_reason to preserve the rejection taxonomy;
                        // synth is wrapped in PeerNetworkError::FailedToRequestData and would
                        // collapse to "failed_to_request_data" under pull_failure_reason.
                        crate::metrics::record_gossip_pull_failure(
                            kind,
                            pull_rejection_reason(&reason),
                        );
                        errors_by_peer.insert(peer_id, synth);
                    }
                    Err(err) => {
                        crate::metrics::record_gossip_pull_failure(kind, pull_failure_reason(&err));
                        errors_by_peer.insert(peer_id, err);
                    }
                }
            }
        }

        Err(PeerNetworkError::FailedToRequestData(
            format_pull_failure_summary(&format!("{:?}", data_request), &errors_by_peer),
        ))
    }

    /// Refresh every known peer's online flag.
    ///
    /// Probes run concurrently, capped at [`HYDRATE_HEALTH_CHECK_CONCURRENCY`],
    /// under a single [`HYDRATE_PASS_BUDGET`] deadline. Sequential probing made
    /// the pass cost the *sum* of every unreachable peer's request timeout,
    /// which is paid by the caller — the sync service's periodic check.
    ///
    /// Peers still unresolved when the budget expires keep their previous flag.
    /// Marking them offline would attribute our own impatience to the peer, and
    /// the flag feeds peer selection for block and chunk pulls.
    ///
    /// Sets the online flag only. A timeout cannot tell a peer that is down
    /// from a lost local uplink, and this sweep covers every peer, so scoring
    /// here would charge the whole list for one local fault. Probe-driven
    /// reputation belongs to the peer-network service's health check.
    pub async fn hydrate_peers_online_status(&self, peer_list: &PeerList) {
        self.hydrate_peers_online_status_within(
            peer_list,
            HYDRATE_PASS_BUDGET,
            HYDRATE_MIN_INTERVAL,
        )
        .await;
    }

    /// [`Self::hydrate_peers_online_status`] with explicit bounds, so a test can
    /// exercise the expiry path without waiting out the shipped ones. A
    /// `min_interval` of zero disables the freshness skip.
    async fn hydrate_peers_online_status_within(
        &self,
        peer_list: &PeerList,
        budget: Duration,
        min_interval: Duration,
    ) {
        // Skip rather than queue. Two passes would sweep the same peers, fight
        // over the cursor, and double the probe burst.
        let Ok(mut last_finished) = self.hydrate_pass.try_lock() else {
            debug!("Peer hydration already in flight, skipping this pass");
            return;
        };
        if let Some(finished) = *last_finished
            && finished.elapsed() < min_interval
        {
            debug!("Peer hydration ran recently, skipping this pass");
            return;
        }

        debug!("Hydrating peers online status");
        let mut peers = peer_list.all_peers_sorted_by_score();
        let total = peers.len();

        // Resume where the previous pass stopped. The budget covers only part of
        // a long peer list, and nothing about the order guarantees a peer ever
        // reaches the front: with scoring disabled every peer holds the same
        // score, so the order is whatever the caches enumerate. Always starting
        // at the head can therefore leave the same tail unprobed indefinitely,
        // holding a stale online flag that peer selection then acts on.
        let start = if total == 0 {
            0
        } else {
            self.hydrate_cursor.load(Ordering::Relaxed) % total
        };
        peers.rotate_left(start);

        // Counted as each probe starts, not as it finishes: a pass whose probes
        // all hang resolves nothing, and the cursor still has to move past the
        // peers it tried or the next pass would retry the same stalled head.
        // The cost is that peers still in flight when the budget fires are
        // stepped over, keeping their previous flag until the cursor wraps.
        let attempted = AtomicUsize::new(0);
        let probes = futures::stream::iter(peers.into_iter().map(|peer| {
            let attempted = &attempted;
            async move {
                attempted.fetch_add(1, Ordering::Relaxed);
                let outcome = self
                    .check_health(&peer.0, peer.1.address, peer.1.protocol_version, peer_list)
                    .await;
                (peer.0, outcome)
            }
        }))
        .buffer_unordered(HYDRATE_HEALTH_CHECK_CONCURRENCY);

        let mut resolved = 0_usize;
        let pass = probes.for_each(|(peer_id, outcome)| {
            resolved += 1;
            match outcome {
                Ok(health) => {
                    debug!("Peer {} health: {:?}", peer_id, health);
                    // The peer answered. Stay online for every
                    // AnsweredNotServing reason: gossip disabled, rate
                    // limited, or a handshake `check_health` already started.
                    let is_online =
                        matches!(health, PeerHealth::Healthy | PeerHealth::AnsweredNotServing);
                    peer_list.set_is_online_by_peer_id(&peer_id, is_online);
                }
                Err(err) => {
                    warn!(
                        "Failed to check the health of peer {}: {}, setting offline status",
                        peer_id, err
                    );
                    peer_list.set_is_online_by_peer_id(&peer_id, false);
                }
            }
            std::future::ready(())
        });

        if tokio::time::timeout(budget, pass).await.is_err() {
            warn!(
                peers.total = total,
                peers.resolved = resolved,
                ?budget,
                "Peer online-status hydration hit its budget; unresolved peers keep their previous status"
            );
        }

        // Advance past the peers this pass tried, so the next one picks up where
        // the budget cut it off. Coverage therefore does not depend on scoring
        // being enabled to reorder the list.
        self.hydrate_cursor.store(
            start.saturating_add(attempted.load(Ordering::Relaxed)),
            Ordering::Relaxed,
        );
        *last_finished = Some(std::time::Instant::now());
    }

    #[instrument(level = "debug", skip_all)]
    pub async fn stake_and_pledge_whitelist(
        &self,
        peer_list: &PeerList,
    ) -> Result<Vec<IrysAddress>, PeerNetworkError> {
        // Work only with trusted peers
        let mut peers = peer_list.online_trusted_peers();
        peers.shuffle(&mut rand::thread_rng());

        if peers.is_empty() {
            warn!("The node has no trusted peers to fetch stake_and_pledge_whitelist from");
            return Err(PeerNetworkError::NoPeersAvailable);
        }

        // Retry strategy similar to other network pulls: up to 5 attempts across trusted peers
        let mut last_error: Option<GossipError> = None;
        for attempt in 1..=5 {
            let mut round_failures_were_handshake = true;
            let mut round_had_attempts = false;

            for peer in &peers {
                round_had_attempts = true;
                debug!(
                    "Attempting to fetch stake_and_pledge_whitelist from peer {} (attempt {}/5)",
                    peer.0, attempt
                );
                let url = format!(
                    "{}{}",
                    gossip_base_url(&peer.1.address.gossip, peer.1.protocol_version),
                    GossipRoutes::StakeAndPledgeWhitelist
                );

                let headers = traced_headers();
                let response = self
                    .client
                    .get(&url)
                    .headers(headers)
                    .send()
                    .await
                    .map_err(|response_error| {
                        PeerNetworkError::FailedToRequestData(format!(
                            "Failed to get the stake/pledge whitelist {}: {:?}",
                            url, response_error
                        ))
                    })?;

                let status = response.status();

                let res: GossipResult<GossipResponse<Vec<IrysAddress>>> = match status {
                    StatusCode::OK => match self.read_capped_bytes(response).await {
                        Err(error) => Err(PeerNetworkError::FailedToRequestData(format!(
                            "Failed to read response from {url}: {error}"
                        ))
                        .into()),
                        Ok(bytes) => match String::from_utf8(bytes) {
                            Err(_) => Err(PeerNetworkError::FailedToRequestData(format!(
                                "peer response from {url} is not valid utf-8"
                            ))
                            .into()),
                            Ok(text) => {
                                if text.trim().is_empty() {
                                    Err(PeerNetworkError::FailedToRequestData(format!(
                                        "Empty response from {}",
                                        url
                                    ))
                                    .into())
                                } else {
                                    serde_json::from_str(&text).map_err(|e| {
                                        PeerNetworkError::FailedToRequestData(format!(
                                            "{}: Failed to parse JSON: {} - Response: {}",
                                            url, e, text
                                        ))
                                        .into()
                                    })
                                }
                            }
                        },
                    },
                    _ => {
                        let error_text = match self.read_capped_bytes(response).await {
                            Ok(bytes) => String::from_utf8(bytes)
                                .unwrap_or_else(|_| "peer response is not valid utf-8".to_string()),
                            Err(cap_error) => cap_error,
                        };
                        Err(PeerNetworkError::FailedToRequestData(format!(
                            "API request {} failed with status: {} - {}",
                            url, status, error_text
                        ))
                        .into())
                    }
                };

                // Update score for the peer based on the result
                Self::handle_score(peer_list, &res, &peer.0, &self.circuit_breaker);

                match res {
                    Ok(response) => match response {
                        GossipResponse::Accepted(addresses) => return Ok(addresses),
                        GossipResponse::Rejected(reason) => match reason {
                            RejectionReason::HandshakeRequired(reason) => {
                                warn!(
                                    "Stake and pledge whitelist request requires handshake: {:?}",
                                    reason
                                );
                                last_error =
                                    Some(GossipError::from(PeerNetworkError::FailedToRequestData(
                                        format!("{}: Peer {:?} requires a handshake", url, peer.0),
                                    )));
                                peer_list.initiate_handshake(
                                    peer.1.address.api,
                                    peer.1.address.gossip,
                                    true,
                                );
                            }
                            RejectionReason::GossipDisabled => {
                                last_error =
                                    Some(GossipError::from(PeerNetworkError::FailedToRequestData(
                                        format!("{}: Peer {:?} has gossip disabled", url, peer.0),
                                    )));
                                round_failures_were_handshake = false;
                            }
                            RejectionReason::InvalidData => {
                                last_error =
                                    Some(GossipError::from(PeerNetworkError::FailedToRequestData(
                                        format!("{}: Peer {:?} reported invalid data", url, peer.0),
                                    )));
                                round_failures_were_handshake = false;
                            }
                            RejectionReason::RateLimited => {
                                last_error = Some(GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "{}: Peer {:?} rate limited the request when updating the stake and pledge list",
                                        url, peer.0
                                    )),
                                ));
                                round_failures_were_handshake = false;
                            }
                            RejectionReason::UnableToVerifyOrigin => {
                                last_error = Some(GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "{}: Peer {:?} unable to verify our origin when updating the stake and pledge list",
                                        url, peer.0
                                    )),
                                ));
                                round_failures_were_handshake = false;
                            }
                            RejectionReason::InvalidCredentials
                            | RejectionReason::ProtocolMismatch
                            | RejectionReason::ChainIdMismatch => {
                                last_error = Some(GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "{}: Peer {:?} rejected with {:?}",
                                        url, peer.0, reason
                                    )),
                                ));
                                round_failures_were_handshake = false;
                            }
                            RejectionReason::UnsupportedProtocolVersion(unsupported_version) => {
                                last_error = Some(GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "{}: Peer {:?} doesn't support protocol version {:?}",
                                        url, peer.0, unsupported_version
                                    )),
                                ));
                                round_failures_were_handshake = false;
                            }
                            RejectionReason::UnsupportedFeature => {
                                last_error = Some(GossipError::from(
                                    PeerNetworkError::FailedToRequestData(format!(
                                        "{}: Peer {:?} doesn't support the requested feature",
                                        url, peer.0
                                    )),
                                ));
                                round_failures_were_handshake = false;
                            }
                        },
                    },
                    Err(err) => {
                        last_error = Some(err);
                        round_failures_were_handshake = false;
                        continue;
                    }
                }
            }

            if round_had_attempts && round_failures_were_handshake {
                debug!(
                    "All attempts in round {} failed with HandshakeRequired. Waiting...",
                    attempt
                );
                tokio::time::sleep(HANDSHAKE_WAIT_TIMEOUT).await;
            } else {
                // Small backoff before retrying the whole set again
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }

        // Map the last error into a PeerNetworkError
        Err(match last_error {
            Some(GossipError::PeerNetwork(e)) => e,
            Some(other) => PeerNetworkError::FailedToRequestData(other.to_string()),
            None => PeerNetworkError::FailedToRequestData(
                "Failed to fetch stake and pledge whitelist".to_string(),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::time::Duration;
    use reqwest::StatusCode;
    use std::io::prelude::*;
    use std::net::TcpListener;
    use std::thread;

    // Test fixtures and utilities
    struct TestFixture {
        client: GossipClient,
    }

    impl TestFixture {
        fn new() -> Self {
            Self {
                client: GossipClient::with_circuit_breaker_config(
                    Duration::from_secs(1),
                    IrysAddress::from([1_u8; 20]),
                    IrysPeerId::from([1_u8; 20]),
                    &irys_types::ConsensusConfig::testing(),
                    CircuitBreakerConfig::testing(),
                    tokio::runtime::Handle::current(),
                    irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
                ),
            }
        }

        fn with_timeout(timeout: Duration) -> Self {
            Self {
                client: GossipClient::with_circuit_breaker_config(
                    timeout,
                    IrysAddress::from([1_u8; 20]),
                    IrysPeerId::from([1_u8; 20]),
                    &irys_types::ConsensusConfig::testing(),
                    CircuitBreakerConfig::testing(),
                    tokio::runtime::Handle::current(),
                    irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
                ),
            }
        }
    }

    fn client_with_cap(cap: u64) -> GossipClient {
        GossipClient::with_circuit_breaker_config(
            Duration::from_secs(5),
            IrysAddress::from([1_u8; 20]),
            IrysPeerId::from([1_u8; 20]),
            &irys_types::ConsensusConfig::testing(),
            CircuitBreakerConfig::testing(),
            tokio::runtime::Handle::current(),
            cap,
        )
    }

    fn spawn_raw(response_prefix: &'static [u8], then_body: &'static [u8]) -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req = [0_u8; 2048];
            let _ = stream.read(&mut req);
            stream.write_all(response_prefix).expect("headers");
            if !then_body.is_empty() {
                stream.write_all(then_body).expect("body");
            }
            stream.flush().expect("flush");
            let mut sink = [0_u8; 64];
            let _ = stream.read(&mut sink);
        });
        std::thread::sleep(std::time::Duration::from_millis(50));
        port
    }

    #[tokio::test]
    async fn get_peer_list_rejects_an_over_cap_content_length_before_the_timeout() {
        let port = spawn_raw(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n", b"");
        let client = client_with_cap(8);
        let started = std::time::Instant::now();
        let err = client
            .get_peer_list(format!("127.0.0.1:{port}").parse().expect("addr"))
            .await
            .expect_err("over cap");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "waited {:?}",
            started.elapsed()
        );
        assert!(err.to_string().contains("exceeds cap"), "{err}");
    }

    #[tokio::test]
    async fn capped_reader_rejects_the_chunk_past_the_cap_before_eof() {
        let port = spawn_raw(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"8\r\n12345678\r\n1\r\nX\r\n",
        );
        let client = client_with_cap(8);
        let response = client
            .internal_client()
            .get(format!("http://127.0.0.1:{port}/gossip"))
            .send()
            .await
            .expect("headers");
        let started = std::time::Instant::now();
        let err = client
            .read_capped_bytes(response)
            .await
            .expect_err("ninth byte");
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "waited {:?}",
            started.elapsed()
        );
        assert!(err.contains("exceeds cap"), "{err}");
        assert!(!err.contains("12345678"), "{err}");
    }

    fn get_free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .expect("Failed to bind to port")
            .local_addr()
            .expect("Failed to get local addr")
            .port()
    }

    fn create_peer_address(host: &str, port: u16) -> PeerAddress {
        PeerAddress {
            gossip: format!("{}:{}", host, port).parse().expect("Valid address"),
            api: format!("{}:{}", host, port).parse().expect("Valid address"),
            execution: Default::default(),
        }
    }

    // Mock HTTP server for testing
    struct MockHttpServer {
        port: u16,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockHttpServer {
        fn new_with_response(status_code: u16, body: &str, content_type: &str) -> Self {
            let port = get_free_port();
            let body = body.to_string();
            let content_type = content_type.to_string();

            let handle = thread::spawn(move || {
                let listener =
                    TcpListener::bind(format!("127.0.0.1:{}", port)).expect("Failed to bind");

                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buffer = [0; 1024];
                    let _ = stream.read(&mut buffer);

                    let response = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n{}",
                        status_code,
                        Self::status_text(status_code),
                        content_type,
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
            });

            std::thread::sleep(Duration::from_millis(50));

            Self {
                port,
                handle: Some(handle),
            }
        }

        fn new_with_delay(status_code: u16, body: &str, content_type: &str, delay_ms: u64) -> Self {
            let port = get_free_port();
            let body = body.to_string();
            let content_type = content_type.to_string();

            let handle = thread::spawn(move || {
                let listener =
                    TcpListener::bind(format!("127.0.0.1:{}", port)).expect("Failed to bind");

                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buffer = [0; 1024];
                    let _ = stream.read(&mut buffer);

                    std::thread::sleep(Duration::from_millis(delay_ms));

                    let response = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n\r\n{}",
                        status_code,
                        Self::status_text(status_code),
                        content_type,
                        body.len(),
                        body
                    );
                    let _ = stream.write_all(response.as_bytes());
                }
            });

            std::thread::sleep(Duration::from_millis(50));

            Self {
                port,
                handle: Some(handle),
            }
        }

        fn status_text(code: u16) -> &'static str {
            match code {
                200 => "OK",
                404 => "Not Found",
                500 => "Internal Server Error",
                _ => "Unknown",
            }
        }

        fn port(&self) -> u16 {
            self.port
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    mod pure_function_tests {
        use super::*;
        use crate::types::{InternalGossipError, InvalidDataError};
        use rstest::rstest;
        use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

        #[rstest]
        #[case(ProtocolVersion::V1, "http://127.0.0.1:8080/gossip")]
        #[case(ProtocolVersion::V2, "http://127.0.0.1:8080/gossip/v2")]
        fn base_url_format(#[case] version: ProtocolVersion, #[case] expected: &str) {
            let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 8080));
            assert_eq!(gossip_base_url(&addr, version), expected);
        }

        #[rstest]
        #[case(GossipError::Network("x".into()), "network")]
        #[case(GossipError::InvalidPeer("x".into()), "invalid_peer")]
        #[case(GossipError::Cache("x".into()), "cache")]
        #[case(GossipError::Internal(InternalGossipError::Unknown("x".into())), "internal")]
        #[case(
            GossipError::InvalidData(InvalidDataError::ChunkInvalidProof),
            "invalid_data"
        )]
        #[case(GossipError::TransactionIsAlreadyHandled, "already_handled")]
        #[case(GossipError::RateLimited, "rate_limited")]
        #[case(GossipError::CircuitBreakerOpen(IrysPeerId::from([0_u8; 20])), "circuit_breaker_open")]
        fn error_type_mapping(#[case] err: GossipError, #[case] expected: &str) {
            assert_eq!(gossip_error_type(&err), expected);
        }
    }

    mod connection_tests {
        use super::*;

        #[tokio::test]
        async fn test_connection_refused() {
            let fixture = TestFixture::new();
            let unreachable_port = get_free_port();
            let peer = create_peer_address("127.0.0.1", unreachable_port);
            let mock_list = PeerList::test_mock().expect("to create peer list mock");

            let peer_id = IrysPeerId::from(IrysAddress::from([1_u8; 20]));
            let result = fixture
                .client
                .check_health(&peer_id, peer, ProtocolVersion::V1, &mock_list)
                .await;

            assert!(result.is_err());
            match result.unwrap_err() {
                GossipClientError::GetRequest(addr, reason) => {
                    assert_eq!(addr, peer.gossip.to_string());
                    assert!(
                        reason.to_lowercase().contains("connection refused"),
                        "Expected connection refused error, got: {}",
                        reason
                    );
                }
                err => panic!("Expected GetRequest error, got: {:?}", err),
            }
        }

        #[tokio::test]
        async fn test_request_timeout() {
            let fixture = TestFixture::with_timeout(Duration::from_millis(1));
            // Use a non-routable IP address
            let peer = create_peer_address("192.0.2.1", 8080);
            let mock_list = PeerList::test_mock().expect("to create peer list mock");

            let peer_id = IrysPeerId::from(IrysAddress::from([1_u8; 20]));
            let result = fixture
                .client
                .check_health(&peer_id, peer, ProtocolVersion::V1, &mock_list)
                .await;

            assert!(result.is_err());
            match result.unwrap_err() {
                GossipClientError::GetRequest(addr, reason) => {
                    assert_eq!(addr, peer.gossip.to_string());
                    assert!(!reason.is_empty(), "Expected timeout error message");
                }
                err => panic!("Expected GetRequest error for timeout, got: {:?}", err),
            }
        }
    }

    mod health_check_error_tests {
        use super::*;

        async fn test_health_check_error_status(status_code: u16, expected_status: StatusCode) {
            let server = MockHttpServer::new_with_response(status_code, "", "text/plain");
            let fixture = TestFixture::new();
            let peer = create_peer_address("127.0.0.1", server.port());
            let mock_list = PeerList::test_mock().expect("to create peer list mock");

            let peer_id = IrysPeerId::from(IrysAddress::from([1_u8; 20]));
            let result = fixture
                .client
                .check_health(&peer_id, peer, ProtocolVersion::V1, &mock_list)
                .await;

            assert!(result.is_err());
            match result.unwrap_err() {
                GossipClientError::HealthCheck(addr, status) => {
                    assert_eq!(addr, peer.gossip.to_string());
                    assert_eq!(status, expected_status);
                }
                err => panic!(
                    "Expected HealthCheck error for status {}, got: {:?}",
                    status_code, err
                ),
            }
        }

        #[tokio::test]
        async fn test_404_not_found() {
            test_health_check_error_status(404, StatusCode::NOT_FOUND).await;
        }

        #[tokio::test]
        async fn test_500_internal_server_error() {
            test_health_check_error_status(500, StatusCode::INTERNAL_SERVER_ERROR).await;
        }
    }

    mod handshake_rejection_tests {
        use super::*;
        use irys_types::{HandshakeRequest, HandshakeRequestV2};

        fn rejection_body(reason: RejectionReason) -> String {
            serde_json::to_string(&GossipResponse::<()>::Rejected(reason))
                .expect("to serialize a rejection")
        }

        /// A rate limit is the peer applying backpressure, not a fault. It has
        /// to be distinguishable from an unexpected rejection so the caller can
        /// back off instead of recording an unexplained request failure.
        #[tokio::test]
        async fn v1_handshake_reports_a_rate_limit_as_a_rate_limit() {
            let body = rejection_body(RejectionReason::RateLimited);
            let server = MockHttpServer::new_with_response(200, &body, "application/json");
            let fixture = TestFixture::new();

            let result = fixture
                .client
                .post_handshake_v1(
                    format!("127.0.0.1:{}", server.port()).parse().unwrap(),
                    HandshakeRequest::default(),
                )
                .await;

            assert!(
                matches!(result, Err(GossipClientError::RateLimited(_))),
                "expected a rate-limit error, got {:?}",
                result
            );
        }

        #[tokio::test]
        async fn v2_handshake_reports_a_rate_limit_as_a_rate_limit() {
            let body = rejection_body(RejectionReason::RateLimited);
            let server = MockHttpServer::new_with_response(200, &body, "application/json");
            let fixture = TestFixture::new();

            let result = fixture
                .client
                .post_handshake_v2(
                    format!("127.0.0.1:{}", server.port()).parse().unwrap(),
                    HandshakeRequestV2::default(),
                )
                .await;

            assert!(
                matches!(result, Err(GossipClientError::RateLimited(_))),
                "expected a rate-limit error, got {:?}",
                result
            );
        }

        /// The reasons we genuinely do not expect from a handshake must stay
        /// distinct from backpressure, or splitting the rate limit out buys
        /// nothing.
        #[tokio::test]
        async fn v1_handshake_still_reports_an_unexpected_reason_as_a_request_error() {
            let body = rejection_body(RejectionReason::GossipDisabled);
            let server = MockHttpServer::new_with_response(200, &body, "application/json");
            let fixture = TestFixture::new();

            let result = fixture
                .client
                .post_handshake_v1(
                    format!("127.0.0.1:{}", server.port()).parse().unwrap(),
                    HandshakeRequest::default(),
                )
                .await;

            assert!(
                matches!(result, Err(GossipClientError::GetRequest(_, _))),
                "expected an unexpected-rejection request error, got {:?}",
                result
            );
        }
    }

    mod health_check_v2_tests {
        use super::*;

        #[tokio::test]
        async fn test_v2_connection_refused() {
            let fixture = TestFixture::new();
            let unreachable_port = get_free_port();
            let peer = create_peer_address("127.0.0.1", unreachable_port);
            let mock_list = PeerList::test_mock().expect("to create peer list mock");

            let peer_id = IrysPeerId::from(IrysAddress::from([1_u8; 20]));
            let result = fixture
                .client
                .check_health(&peer_id, peer, ProtocolVersion::V2, &mock_list)
                .await;

            assert!(result.is_err());
            match result.unwrap_err() {
                GossipClientError::GetRequest(addr, reason) => {
                    assert_eq!(addr, peer.gossip.to_string());
                    assert!(
                        reason.to_lowercase().contains("connection refused"),
                        "Expected connection refused error, got: {}",
                        reason
                    );
                }
                err => panic!("Expected GetRequest error, got: {:?}", err),
            }
        }

        #[tokio::test]
        async fn test_v2_health_check_accepted() {
            let body = serde_json::to_string(&GossipResponse::Accepted(true)).unwrap();
            let server = MockHttpServer::new_with_response(200, &body, "application/json");
            let fixture = TestFixture::new();
            let peer = create_peer_address("127.0.0.1", server.port());
            let mock_list = PeerList::test_mock().expect("to create peer list mock");

            let peer_id = IrysPeerId::from(IrysAddress::from([1_u8; 20]));
            let result = fixture
                .client
                .check_health(&peer_id, peer, ProtocolVersion::V2, &mock_list)
                .await;

            assert!(
                result.is_ok(),
                "V2 health check should succeed: {:?}",
                result
            );
            assert_eq!(
                result.unwrap(),
                PeerHealth::Healthy,
                "V2 health check should report the peer healthy"
            );
        }

        #[tokio::test]
        async fn test_v2_404_not_found() {
            let server = MockHttpServer::new_with_response(404, "", "text/plain");
            let fixture = TestFixture::new();
            let peer = create_peer_address("127.0.0.1", server.port());
            let mock_list = PeerList::test_mock().expect("to create peer list mock");

            let peer_id = IrysPeerId::from(IrysAddress::from([1_u8; 20]));
            let result = fixture
                .client
                .check_health(&peer_id, peer, ProtocolVersion::V2, &mock_list)
                .await;

            assert!(result.is_err());
            match result.unwrap_err() {
                GossipClientError::HealthCheck(addr, status) => {
                    assert_eq!(addr, peer.gossip.to_string());
                    assert_eq!(status, StatusCode::NOT_FOUND);
                }
                err => panic!("Expected HealthCheck error, got: {:?}", err),
            }
        }

        #[tokio::test]
        async fn test_v2_invalid_json_response() {
            let server =
                MockHttpServer::new_with_response(200, "invalid json {", "application/json");
            let fixture = TestFixture::new();
            let peer = create_peer_address("127.0.0.1", server.port());
            let mock_list = PeerList::test_mock().expect("to create peer list mock");

            let peer_id = IrysPeerId::from(IrysAddress::from([1_u8; 20]));
            let result = fixture
                .client
                .check_health(&peer_id, peer, ProtocolVersion::V2, &mock_list)
                .await;

            assert!(result.is_err());
            assert!(matches!(
                result.unwrap_err(),
                GossipClientError::GetJsonResponsePayload(_, _)
            ));
        }
    }

    // Response parsing tests
    mod response_parsing_tests {
        use super::*;

        #[tokio::test]
        async fn test_invalid_json_response() {
            let server =
                MockHttpServer::new_with_response(200, "invalid json {", "application/json");
            let fixture = TestFixture::new();
            let peer = create_peer_address("127.0.0.1", server.port());
            let mock_list = PeerList::test_mock().expect("to create peer list mock");

            let peer_id = IrysPeerId::from(IrysAddress::from([1_u8; 20]));
            let result = fixture
                .client
                .check_health(&peer_id, peer, ProtocolVersion::V1, &mock_list)
                .await;

            assert!(result.is_err());
            match result.unwrap_err() {
                GossipClientError::GetJsonResponsePayload(addr, reason) => {
                    assert_eq!(addr, peer.gossip.to_string());
                    assert!(
                        reason.contains("expected")
                            || reason.contains("EOF")
                            || reason.contains("invalid"),
                        "Expected JSON parsing error, got: {}",
                        reason
                    );
                }
                err => panic!("Expected GetJsonResponsePayload error, got: {:?}", err),
            }
        }

        // Additional test for malformed JSON
        #[tokio::test]
        async fn test_truncated_json_response() {
            let server = MockHttpServer::new_with_response(
                200,
                r#"{"status": "healthy", "version"#,
                "application/json",
            );
            let fixture = TestFixture::new();
            let peer = create_peer_address("127.0.0.1", server.port());
            let mock_list = PeerList::test_mock().expect("to create peer list mock");

            let peer_id = IrysPeerId::from(IrysAddress::from([1_u8; 20]));
            let result = fixture
                .client
                .check_health(&peer_id, peer, ProtocolVersion::V1, &mock_list)
                .await;

            assert!(result.is_err());
            assert!(matches!(
                result.unwrap_err(),
                GossipClientError::GetJsonResponsePayload(_, _)
            ));
        }
    }

    mod data_retrieval_scoring_tests {
        use super::*;
        use irys_types::IrysAddress;
        use irys_types::{PeerAddress, PeerListItem, PeerScore, RethPeerInfo};
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::time::{SystemTime, UNIX_EPOCH};

        fn create_test_peer(id: u8) -> (IrysPeerId, IrysAddress, PeerListItem) {
            let mining_addr = IrysAddress::from([id; 20]);
            let peer_id = IrysPeerId::from(mining_addr); // For tests: peer_id = mining_addr for simplicity
            let peer_address = PeerAddress {
                gossip: SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::new(192, 168, 1, id)),
                    8000 + id as u16,
                ),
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
                protocol_version: Default::default(),
                ..Default::default()
            };
            (peer_id, mining_addr, peer)
        }

        #[tokio::test]
        async fn test_handle_data_retrieval_score_success_cases() {
            let test_cases = vec![
                (Duration::from_millis(300), true),
                (Duration::from_millis(499), true),
                (Duration::from_millis(500), true),
                (Duration::from_millis(1500), true),
                (Duration::from_millis(1999), true),
                (Duration::from_millis(2000), true),
            ];

            for (response_time, should_increase) in test_cases {
                let peer_list = PeerList::test_mock().expect("to create peer list mock");
                let fixture = TestFixture::new();
                let (peer_id, _, peer) = create_test_peer(1);
                peer_list.add_or_update_peer(peer, true);

                let initial_score = peer_list.get_peer(&peer_id).unwrap().reputation_score.get();

                GossipClient::handle_data_retrieval_score(
                    &peer_list,
                    &Ok(GossipResponse::Accepted(())),
                    &peer_id,
                    response_time,
                    &fixture.client.circuit_breaker,
                );

                let updated_score = peer_list.get_peer(&peer_id).unwrap().reputation_score.get();
                if should_increase {
                    assert!(
                        updated_score > initial_score,
                        "Response time {:?} should increase score from {} to {}",
                        response_time,
                        initial_score,
                        updated_score
                    );
                }
            }
        }

        #[tokio::test]
        async fn accepted_pull_clears_not_gossiping() {
            let peer_list = PeerList::test_mock().expect("peer list");
            let fixture = TestFixture::new();
            let (peer_id, _, peer) = create_test_peer(1);
            peer_list.add_or_update_peer(peer, true);
            peer_list.mark_not_gossiping(&peer_id);
            assert!(peer_list.is_not_gossiping(&peer_id));

            GossipClient::handle_data_retrieval_score(
                &peer_list,
                &Ok(GossipResponse::Accepted(())),
                &peer_id,
                Duration::from_millis(100),
                &fixture.client.circuit_breaker,
            );

            assert!(
                !peer_list.is_not_gossiping(&peer_id),
                "an accepted pull clears not_gossiping"
            );
        }

        #[tokio::test]
        async fn test_handle_data_retrieval_score_sluggish_response() {
            const EXPECTED_DECREASE_OF_ONE: u16 = 1;
            let test_cases = vec![
                (Duration::from_secs(3), EXPECTED_DECREASE_OF_ONE),
                (Duration::from_secs(5), EXPECTED_DECREASE_OF_ONE),
                (Duration::from_secs(10), EXPECTED_DECREASE_OF_ONE),
            ];

            for (response_time, expected_decrease) in test_cases {
                let peer_list = PeerList::test_mock().expect("to create peer list mock");
                let fixture = TestFixture::new();
                let (peer_id, _, peer) = create_test_peer(1);
                peer_list.add_or_update_peer(peer, true);

                let initial_score = peer_list.get_peer(&peer_id).unwrap().reputation_score.get();

                GossipClient::handle_data_retrieval_score(
                    &peer_list,
                    &Ok(GossipResponse::Accepted(())),
                    &peer_id,
                    response_time,
                    &fixture.client.circuit_breaker,
                );

                let updated_score = peer_list.get_peer(&peer_id).unwrap().reputation_score.get();
                assert_eq!(
                    updated_score,
                    initial_score - expected_decrease,
                    "Slow response {:?} should decrease score by {}",
                    response_time,
                    expected_decrease
                );
            }
        }

        #[tokio::test]
        async fn test_handle_data_retrieval_score_failed_response() {
            let peer_list = PeerList::test_mock().expect("to create peer list mock");
            let fixture = TestFixture::new();
            let (peer_id, _, peer) = create_test_peer(1);
            peer_list.add_or_update_peer(peer, true);

            let initial_score = peer_list.get_peer(&peer_id).unwrap().reputation_score.get();
            let response_time = Duration::from_millis(500);

            GossipClient::handle_data_retrieval_score::<()>(
                &peer_list,
                &Err(GossipError::Network("timeout".to_string())),
                &peer_id,
                response_time,
                &fixture.client.circuit_breaker,
            );

            let updated_score = peer_list.get_peer(&peer_id).unwrap().reputation_score.get();
            // NetworkError penalty is -1, not -3. A transient timeout against
            // an overloaded-but-honest peer is not the same signal as an
            // offline peer.
            assert_eq!(
                updated_score,
                initial_score - 1,
                "Failed response should decrease by 1 (NetworkError penalty)"
            );
        }

        #[tokio::test]
        async fn test_multiple_score_updates_in_sequence() {
            let peer_list = PeerList::test_mock().expect("to create peer list mock");
            let fixture = TestFixture::new();
            let (peer_id, _, peer) = create_test_peer(1);
            peer_list.add_or_update_peer(peer, true);

            // Sequence: 50 (initial) → +1 (fast Ok) → +1 (normal Ok) → -1 (slow Ok)
            // → -1 (NetworkError). NetworkError carries a smaller penalty than
            // Offline since transient network errors are not the same signal as
            // a peer being deliberately unreachable.
            let operations = vec![
                (Duration::from_millis(100), Ok(()), 51),
                (Duration::from_millis(1500), Ok(()), 52),
                (Duration::from_secs(3), Ok(()), 51),
                (
                    Duration::from_millis(500),
                    Err(GossipError::Network("error".to_string())),
                    50,
                ),
            ];

            for (response_time, result, expected_score) in operations {
                match result {
                    Ok(()) => {
                        GossipClient::handle_data_retrieval_score(
                            &peer_list,
                            &Ok(GossipResponse::Accepted(())),
                            &peer_id,
                            response_time,
                            &fixture.client.circuit_breaker,
                        );
                    }
                    Err(e) => {
                        GossipClient::handle_data_retrieval_score::<()>(
                            &peer_list,
                            &Err(e),
                            &peer_id,
                            response_time,
                            &fixture.client.circuit_breaker,
                        );
                    }
                }

                let current_score = peer_list.get_peer(&peer_id).unwrap().reputation_score.get();
                assert_eq!(
                    current_score, expected_score,
                    "After response time {:?}, score should be {}",
                    response_time, expected_score
                );
            }
        }

        fn production_client() -> GossipClient {
            GossipClient::with_circuit_breaker_config(
                Duration::from_secs(1),
                IrysAddress::from([1_u8; 20]),
                IrysPeerId::from([1_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                CircuitBreakerConfig::p2p_defaults(),
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            )
        }

        /// Five failures is the production threshold. The breaker is open and
        /// the cooldown has not elapsed.
        fn open_breaker(client: &GossipClient, peer_id: &IrysPeerId) {
            for _ in 0..5 {
                client.circuit_breaker.record_failure(peer_id);
            }
            assert!(
                !client.circuit_breaker.would_allow(peer_id),
                "precondition: breaker is open"
            );
        }

        fn offline_peer(id: u8) -> (PeerList, IrysPeerId, u16) {
            let peer_list = PeerList::test_mock().expect("to create peer list mock");
            let (peer_id, _, mut peer) = create_test_peer(id);
            peer.is_online = false;
            peer_list.add_or_update_peer(peer, true);
            let score = peer_list.get_peer(&peer_id).unwrap().reputation_score.get();
            (peer_list, peer_id, score)
        }

        fn score_and_online(peer_list: &PeerList, peer_id: &IrysPeerId) -> (u16, bool) {
            let peer = peer_list.get_peer(peer_id).unwrap();
            (peer.reputation_score.get(), peer.is_online)
        }

        /// An accepted pull scores by response time, marks the peer online,
        /// and closes the breaker.
        #[tokio::test]
        async fn accepted_pull_scores_marks_online_and_closes_the_breaker() {
            let client = production_client();
            let (peer_list, peer_id, initial_score) = offline_peer(1);
            open_breaker(&client, &peer_id);

            GossipClient::handle_data_retrieval_score(
                &peer_list,
                &Ok(GossipResponse::Accepted(())),
                &peer_id,
                Duration::from_millis(100),
                &client.circuit_breaker,
            );

            let (score, online) = score_and_online(&peer_list, &peer_id);
            assert!(score > initial_score, "a fast accept must raise the score");
            assert!(online, "an accepted pull marks the peer online");
            assert!(
                client.circuit_breaker.would_allow(&peer_id),
                "an accepted pull closes the breaker"
            );
        }

        /// The peer answered. Record success so the half-open trial is not
        /// wasted. Do not change the score and do not mark the peer online.
        #[tokio::test]
        async fn answered_pull_rejections_close_the_breaker_without_score_or_online() {
            let reasons = [
                RejectionReason::RateLimited,
                RejectionReason::HandshakeRequired(None),
                RejectionReason::GossipDisabled,
            ];
            for (index, reason) in reasons.into_iter().enumerate() {
                let client = production_client();
                let (peer_list, peer_id, initial_score) = offline_peer(index as u8 + 2);
                open_breaker(&client, &peer_id);

                GossipClient::handle_data_retrieval_score::<()>(
                    &peer_list,
                    &Ok(GossipResponse::Rejected(reason)),
                    &peer_id,
                    Duration::from_millis(100),
                    &client.circuit_breaker,
                );

                let (score, online) = score_and_online(&peer_list, &peer_id);
                assert_eq!(score, initial_score, "{reason:?} must not change the score");
                assert!(!online, "{reason:?} must not mark the peer online");
                assert!(
                    client.circuit_breaker.would_allow(&peer_id),
                    "{reason:?} is an answer and must close the breaker"
                );
            }
        }

        /// A rejection the push path treats as a failure records a failure
        /// and does not raise the score.
        #[tokio::test]
        async fn other_pull_rejection_records_a_failure_and_does_not_raise_the_score() {
            let client = production_client();
            let (peer_list, peer_id, initial_score) = offline_peer(8);
            open_breaker(&client, &peer_id);

            GossipClient::handle_data_retrieval_score::<()>(
                &peer_list,
                &Ok(GossipResponse::Rejected(RejectionReason::ChainIdMismatch)),
                &peer_id,
                Duration::from_millis(100),
                &client.circuit_breaker,
            );

            let (score, online) = score_and_online(&peer_list, &peer_id);
            assert!(
                score < initial_score,
                "a hard pull rejection must not raise the score"
            );
            assert!(
                !online,
                "a hard pull rejection must not mark the peer online"
            );
            assert!(
                !client.circuit_breaker.would_allow(&peer_id),
                "a hard pull rejection records a failure"
            );
        }

        /// A transport error records a failure, lowers the score, and does
        /// not mark the peer online.
        #[tokio::test]
        async fn pull_error_records_a_failure_and_stays_offline() {
            let client = production_client();
            let (peer_list, peer_id, initial_score) = offline_peer(9);
            open_breaker(&client, &peer_id);

            GossipClient::handle_data_retrieval_score::<()>(
                &peer_list,
                &Err(GossipError::Network("timeout".to_string())),
                &peer_id,
                Duration::from_millis(100),
                &client.circuit_breaker,
            );

            let (score, online) = score_and_online(&peer_list, &peer_id);
            assert!(score < initial_score, "a pull error must lower the score");
            assert!(!online, "a pull error must not mark the peer online");
            assert!(
                !client.circuit_breaker.would_allow(&peer_id),
                "a pull error records a failure"
            );
        }

        /// `Accepted(None)` is the chunk-fetch miss and a pull miss. It must
        /// not raise the score, mark the peer online, or clear
        /// `not_gossiping`. It must close the breaker.
        #[tokio::test]
        async fn empty_pull_is_an_answer_and_not_a_delivery() {
            for response_time in [Duration::from_millis(100), Duration::from_secs(3)] {
                let client = production_client();
                let (peer_list, peer_id, initial_score) = offline_peer(11);
                open_breaker(&client, &peer_id);
                peer_list.mark_not_gossiping(&peer_id);

                GossipClient::handle_data_retrieval_score(
                    &peer_list,
                    &Ok(GossipResponse::Accepted(None::<()>)),
                    &peer_id,
                    response_time,
                    &client.circuit_breaker,
                );

                let (score, online) = score_and_online(&peer_list, &peer_id);
                assert_eq!(
                    score, initial_score,
                    "an empty body at {response_time:?} must not change the score"
                );
                assert!(!online, "an empty body must not mark the peer online");
                assert!(
                    peer_list.is_not_gossiping(&peer_id),
                    "an empty body must not clear not_gossiping"
                );
                assert!(
                    client.circuit_breaker.would_allow(&peer_id),
                    "an empty body is an answer and must close the breaker"
                );
            }
        }

        /// `Accepted(Some)` stays a delivery, including the `not_gossiping` clear.
        #[tokio::test]
        async fn accepted_some_is_still_a_delivery() {
            let client = production_client();
            let (peer_list, peer_id, initial_score) = offline_peer(12);
            open_breaker(&client, &peer_id);
            peer_list.mark_not_gossiping(&peer_id);

            GossipClient::handle_data_retrieval_score(
                &peer_list,
                &Ok(GossipResponse::Accepted(Some(()))),
                &peer_id,
                Duration::from_millis(100),
                &client.circuit_breaker,
            );

            let (score, online) = score_and_online(&peer_list, &peer_id);
            assert!(score > initial_score, "a fast body must raise the score");
            assert!(online, "a body marks the peer online");
            assert!(
                !peer_list.is_not_gossiping(&peer_id),
                "a body clears not_gossiping"
            );
            assert!(
                client.circuit_breaker.would_allow(&peer_id),
                "a body closes the breaker"
            );
        }
    }

    mod push_delivery_tests {
        use super::*;
        use irys_types::{PeerAddress, PeerListItem, PeerScore, RethPeerInfo};
        use std::net::{IpAddr, Ipv4Addr, SocketAddr};
        use std::time::{SystemTime, UNIX_EPOCH};

        fn create_test_peer(id: u8) -> (IrysPeerId, IrysAddress, PeerListItem) {
            let mining_addr = IrysAddress::from([id; 20]);
            let peer_id = IrysPeerId::from(mining_addr);
            let peer_address = PeerAddress {
                gossip: SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::new(192, 168, 1, id)),
                    8000 + id as u16,
                ),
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
                protocol_version: Default::default(),
                ..Default::default()
            };
            (peer_id, mining_addr, peer)
        }

        fn scored_peer() -> (PeerList, IrysPeerId, u16) {
            let peer_list = PeerList::test_mock().expect("peer list");
            let (peer_id, _, peer) = create_test_peer(1);
            peer_list.add_or_update_peer(peer, true);
            let score = peer_list
                .get_peer(&peer_id)
                .expect("peer")
                .reputation_score
                .get();
            (peer_list, peer_id, score)
        }

        fn production_client() -> GossipClient {
            GossipClient::with_circuit_breaker_config(
                Duration::from_secs(1),
                IrysAddress::from([1_u8; 20]),
                IrysPeerId::from([1_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                CircuitBreakerConfig::p2p_defaults(),
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            )
        }

        fn cache_key() -> GossipCacheKey {
            GossipCacheKey::Block(H256::zero())
        }

        fn peer_has_data(cache: &GossipCache, peer_id: IrysPeerId) -> bool {
            cache
                .peers_that_have_seen(&cache_key())
                .expect("cache")
                .contains(&peer_id)
        }

        fn finish_push(
            client: &GossipClient,
            peer_list: &PeerList,
            peer_id: &IrysPeerId,
            result: &GossipResult<GossipResponse<()>>,
            cache: &GossipCache,
        ) {
            GossipClient::complete_push(
                peer_list,
                result,
                peer_id,
                &client.circuit_breaker,
                cache,
                cache_key(),
                "test push",
            );
        }

        /// Open the breaker, then spend one trial so the peer is half-open
        /// with trials still left. A soft answer must close this state.
        fn enter_half_open(client: &GossipClient, peer_id: &IrysPeerId) {
            for _ in 0..5 {
                client.circuit_breaker.record_failure(peer_id);
            }
            assert!(
                !client.circuit_breaker.would_allow(peer_id),
                "precondition: breaker is open and the cooldown has not elapsed"
            );
            assert!(
                client.circuit_breaker.begin_probe(peer_id),
                "precondition: breaker is half-open"
            );
            assert_eq!(client.circuit_breaker.metrics().half_open_count, 1);
        }

        fn assert_answer_closed_the_breaker(client: &GossipClient, peer_id: &IrysPeerId) {
            let metrics = client.circuit_breaker.metrics();
            assert_eq!(
                metrics.open_count, 0,
                "a peer that answers is reachable, so the breaker must not stay open"
            );
            assert_eq!(
                metrics.half_open_count, 0,
                "a peer that answers is reachable, so a half-open breaker closes"
            );
            assert!(
                client.circuit_breaker.is_available(peer_id),
                "a peer that answers stays reachable"
            );
        }

        #[tokio::test]
        async fn accepted_push_raises_score_and_counts_as_delivery() {
            let client = production_client();
            let (peer_list, peer_id, initial) = scored_peer();
            let cache = GossipCache::new();
            let result = Ok(GossipResponse::<()>::Accepted(()));

            finish_push(&client, &peer_list, &peer_id, &result, &cache);

            let updated = peer_list
                .get_peer(&peer_id)
                .expect("peer")
                .reputation_score
                .get();
            assert!(updated > initial);
            assert!(push_response_accepted(&result));
            assert!(peer_has_data(&cache, peer_id));
            assert!(client.circuit_breaker.is_available(&peer_id));
        }

        #[tokio::test]
        async fn rate_limited_push_does_not_score_or_open_the_breaker() {
            let cases = [
                Ok(GossipResponse::<()>::Rejected(RejectionReason::RateLimited)),
                Err(GossipError::RateLimited),
            ];
            for result in cases {
                let client = production_client();
                let (peer_list, peer_id, initial) = scored_peer();
                let cache = GossipCache::new();
                peer_list.set_is_online_by_peer_id(&peer_id, false);
                enter_half_open(&client, &peer_id);

                for _ in 0..5 {
                    finish_push(&client, &peer_list, &peer_id, &result, &cache);
                }

                let updated = peer_list
                    .get_peer(&peer_id)
                    .expect("peer")
                    .reputation_score
                    .get();
                assert_eq!(updated, initial);
                assert!(
                    !peer_list.get_peer(&peer_id).expect("peer").is_online,
                    "a rate limit is not a delivery and must not mark the peer online"
                );
                assert!(!push_response_accepted(&result));
                assert!(push_response_rate_limited(&result));
                assert!(!peer_has_data(&cache, peer_id));
                assert_answer_closed_the_breaker(&client, &peer_id);
            }
        }

        #[tokio::test]
        async fn gossip_disabled_push_does_not_score_or_open_the_breaker() {
            let client = production_client();
            let (peer_list, peer_id, initial) = scored_peer();
            let cache = GossipCache::new();
            let result = Ok(GossipResponse::<()>::Rejected(
                RejectionReason::GossipDisabled,
            ));
            peer_list.set_is_online_by_peer_id(&peer_id, false);
            enter_half_open(&client, &peer_id);

            for _ in 0..5 {
                finish_push(&client, &peer_list, &peer_id, &result, &cache);
            }

            let updated = peer_list
                .get_peer(&peer_id)
                .expect("peer")
                .reputation_score
                .get();
            assert_eq!(updated, initial);
            assert!(
                !peer_list.get_peer(&peer_id).expect("peer").is_online,
                "gossip paused on purpose must not mark the peer online"
            );
            assert!(!push_response_accepted(&result));
            assert!(!peer_has_data(&cache, peer_id));
            assert_answer_closed_the_breaker(&client, &peer_id);
        }

        #[tokio::test]
        async fn handshake_required_push_closes_half_open_breaker_without_score() {
            let client = production_client();
            let (peer_list, peer_id, initial) = scored_peer();
            let cache = GossipCache::new();
            let result = Ok(GossipResponse::<()>::Rejected(
                RejectionReason::HandshakeRequired(None),
            ));
            peer_list.set_is_online_by_peer_id(&peer_id, false);
            enter_half_open(&client, &peer_id);

            finish_push(&client, &peer_list, &peer_id, &result, &cache);

            let updated = peer_list
                .get_peer(&peer_id)
                .expect("peer")
                .reputation_score
                .get();
            assert_eq!(updated, initial);
            assert!(!peer_list.get_peer(&peer_id).expect("peer").is_online);
            assert!(!push_response_accepted(&result));
            assert!(!peer_has_data(&cache, peer_id));
            assert_answer_closed_the_breaker(&client, &peer_id);
        }

        #[tokio::test]
        async fn hard_rejection_is_not_a_delivery_and_trips_the_breaker() {
            let client = production_client();
            let (peer_list, peer_id, initial) = scored_peer();
            let cache = GossipCache::new();
            let result = Ok(GossipResponse::<()>::Rejected(RejectionReason::InvalidData));

            for _ in 0..5 {
                finish_push(&client, &peer_list, &peer_id, &result, &cache);
            }

            let updated = peer_list
                .get_peer(&peer_id)
                .expect("peer")
                .reputation_score
                .get();
            assert!(updated < initial);
            assert!(!push_response_accepted(&result));
            assert!(!peer_has_data(&cache, peer_id));
            assert!(!client.circuit_breaker.is_available(&peer_id));
        }

        /// Longer than the rate-limit backoff, so a push that takes the last
        /// half-open trial cannot refill that window before the test checks.
        const PUSH_TRIAL_COOLDOWN: Duration = Duration::from_millis(100);

        /// Ordinary admission waits out the open cooldown. `begin_probe` does not.
        async fn wait_out_open_cooldown() {
            tokio::time::sleep(PUSH_TRIAL_COOLDOWN + Duration::from_millis(20)).await;
        }

        /// Two recovery trials. `begin_probe` spends the first after the open
        /// cooldown, so the push has one left.
        fn client_with_one_push_trial_left() -> GossipClient {
            use irys_utils::circuit_breaker::{FailureThreshold, RecoveryAttempts};
            use std::num::NonZeroU32;

            let mut config = CircuitBreakerConfig::p2p_defaults();
            config.failure_threshold = FailureThreshold::new(NonZeroU32::new(1).expect("1"));
            config.recovery_attempts = RecoveryAttempts::new(NonZeroU32::new(2).expect("2"));
            config.cooldown_duration = PUSH_TRIAL_COOLDOWN;
            GossipClient::with_circuit_breaker_config(
                Duration::from_secs(2),
                IrysAddress::from([3_u8; 20]),
                IrysPeerId::from([4_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                config,
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            )
            .with_push_backpressure_backoff(Duration::from_millis(5))
        }

        /// Answers every push with `RateLimited` and counts the requests.
        struct RateLimitedPeer {
            addr: SocketAddr,
            hits: Arc<AtomicUsize>,
            stop: Arc<std::sync::atomic::AtomicBool>,
            handle: Option<std::thread::JoinHandle<()>>,
        }

        impl RateLimitedPeer {
            fn spawn() -> Self {
                use std::io::Write as _;

                let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = listener.local_addr().expect("addr");
                let hits = Arc::new(AtomicUsize::new(0));
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let hits_thread = Arc::clone(&hits);
                let stop_thread = Arc::clone(&stop);
                let body = serde_json::to_string(&GossipResponse::<()>::Rejected(
                    RejectionReason::RateLimited,
                ))
                .expect("rate-limit body");
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let handle = std::thread::spawn(move || {
                    while !stop_thread.load(Ordering::SeqCst) {
                        let Ok((mut stream, _)) = listener.accept() else {
                            break;
                        };
                        if stop_thread.load(Ordering::SeqCst) {
                            break;
                        }
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .expect("read timeout");
                        stream
                            .set_write_timeout(Some(Duration::from_secs(2)))
                            .expect("write timeout");
                        if read_http_request(&mut stream).is_err() {
                            continue;
                        }
                        hits_thread.fetch_add(1, Ordering::SeqCst);
                        if stream.write_all(response.as_bytes()).is_err() {
                            continue;
                        }
                        let _ = stream.flush();
                    }
                });
                std::thread::sleep(Duration::from_millis(50));
                Self {
                    addr,
                    hits,
                    stop,
                    handle: Some(handle),
                }
            }
        }

        impl Drop for RateLimitedPeer {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::SeqCst);
                let _ = std::net::TcpStream::connect(self.addr);
                if let Some(handle) = self.handle.take() {
                    let _ = handle.join();
                }
            }
        }

        fn content_length_of(headers: &str) -> usize {
            for line in headers.split("\r\n") {
                let Some((name, value)) = line.split_once(':') else {
                    continue;
                };
                if name.eq_ignore_ascii_case("content-length") {
                    return value.trim().parse().unwrap_or(0);
                }
            }
            0
        }

        fn read_http_request(stream: &mut std::net::TcpStream) -> std::io::Result<String> {
            use std::io::Read as _;

            let mut buf = Vec::with_capacity(1024);
            let mut tmp = [0_u8; 1024];
            loop {
                let n = stream.read(&mut tmp)?;
                if n == 0 {
                    return Ok(String::new());
                }
                buf.extend_from_slice(&tmp[..n]);
                let Some(header_end) = buf.windows(4).position(|window| window == b"\r\n\r\n")
                else {
                    if buf.len() > 1024 * 1024 {
                        return Ok(String::new());
                    }
                    continue;
                };
                let headers = std::str::from_utf8(&buf[..header_end]).unwrap_or("");
                let content_length = content_length_of(headers);
                if buf.len() - (header_end + 4) >= content_length {
                    let path = headers
                        .lines()
                        .next()
                        .unwrap_or("")
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("")
                        .to_string();
                    return Ok(path);
                }
            }
        }

        fn peer_aimed_at(id: u8, addr: SocketAddr) -> (PeerList, IrysPeerId, PeerListItem, u16) {
            let peer_list = PeerList::test_mock().expect("peer list");
            let (peer_id, _, mut peer) = create_test_peer(id);
            peer.address.gossip = addr;
            peer.address.api = addr;
            peer.is_online = false;
            peer_list.add_or_update_peer(peer.clone(), true);
            let score = peer_list
                .get_peer(&peer_id)
                .expect("peer")
                .reputation_score
                .get();
            (peer_list, peer_id, peer, score)
        }

        /// The push has one half-open trial. Every rate-limit retry must use
        /// that trial, and the answer must close the breaker.
        fn assert_rate_limited_retries_take_one_trial(
            client: &GossipClient,
            peer_list: &PeerList,
            peer_id: &IrysPeerId,
            initial_score: u16,
            hits: &AtomicUsize,
            result: &GossipResult<GossipResponse<()>>,
            cache: &GossipCache,
        ) {
            let expected_pushes = usize::try_from(PUSH_BACKPRESSURE_RETRIES + 1).expect("fits");
            assert_eq!(
                hits.load(Ordering::SeqCst),
                expected_pushes,
                "one admission must cover every rate-limit retry, got {result:?}"
            );
            assert!(
                matches!(
                    result,
                    Ok(GossipResponse::Rejected(RejectionReason::RateLimited))
                ),
                "the push finishes on the rate limit, not on an open breaker: {result:?}"
            );
            assert!(
                !client.circuit_breaker.begin_probe(peer_id),
                "the push took the last half-open trial"
            );
            assert!(
                !client.circuit_breaker.would_allow(peer_id),
                "the trial is taken and not yet settled"
            );
            assert_eq!(client.circuit_breaker.metrics().half_open_count, 1);

            finish_push(client, peer_list, peer_id, result, cache);

            let peer = peer_list.get_peer(peer_id).expect("peer");
            assert_eq!(peer.reputation_score.get(), initial_score);
            assert!(
                !peer.is_online,
                "a rate limit is not a delivery and must not mark the peer online"
            );
            assert!(!peer_has_data(cache, *peer_id));
            let metrics = client.circuit_breaker.metrics();
            assert_eq!(metrics.open_count, 0);
            assert_eq!(
                metrics.half_open_count, 0,
                "a rate-limited answer closes the half-open breaker"
            );
            assert!(
                client.circuit_breaker.begin_probe(peer_id),
                "the source-peer body pull is admitted once the answer closes the breaker"
            );
        }

        #[tokio::test]
        async fn preserialized_push_rate_limited_during_half_open_takes_one_trial() {
            let server = RateLimitedPeer::spawn();
            let client = client_with_one_push_trial_left();
            let (peer_list, peer_id, _, initial_score) = peer_aimed_at(4, server.addr);
            let cache = GossipCache::new();
            client.circuit_breaker.record_failure(&peer_id);
            wait_out_open_cooldown().await;
            assert!(
                client.circuit_breaker.begin_probe(&peer_id),
                "precondition: half-open, one trial spent, one left"
            );
            assert!(
                client.circuit_breaker.would_allow(&peer_id),
                "precondition: one half-open trial remains"
            );

            let result = client
                .push_preserialized_with_backoff(
                    &peer_id,
                    &server.addr,
                    GossipRoutes::Chunk,
                    bytes::Bytes::from_static(b"{}"),
                )
                .await;

            assert_rate_limited_retries_take_one_trial(
                &client,
                &peer_list,
                &peer_id,
                initial_score,
                &server.hits,
                &result,
                &cache,
            );
        }

        #[tokio::test]
        async fn data_push_rate_limited_during_half_open_takes_one_trial() {
            let server = RateLimitedPeer::spawn();
            let client = client_with_one_push_trial_left();
            let (peer_list, peer_id, peer, initial_score) = peer_aimed_at(5, server.addr);
            let cache = GossipCache::new();
            client.circuit_breaker.record_failure(&peer_id);
            wait_out_open_cooldown().await;
            assert!(client.circuit_breaker.begin_probe(&peer_id));
            assert!(client.circuit_breaker.would_allow(&peer_id));

            let data = GossipDataV2::BlockBody(Arc::new(BlockBody {
                block_hash: H256::zero(),
                data_transactions: Vec::new(),
                commitment_transactions: Vec::new(),
            }));
            let result = client.push_data_with_backoff(&peer_id, &peer, &data).await;

            assert_rate_limited_retries_take_one_trial(
                &client,
                &peer_list,
                &peer_id,
                initial_score,
                &server.hits,
                &result,
                &cache,
            );
        }

        #[tokio::test]
        async fn accepted_announcement_does_not_record_delivery() -> eyre::Result<()> {
            let body = serde_json::to_string(&GossipResponse::<()>::Accepted(()))?;
            let server = MockHttpServer::new_with_response(200, &body, "application/json");
            let client = production_client();
            let (peer_list, peer_id, peer, initial_score) =
                peer_aimed_at(8, SocketAddr::from(([127, 0, 0, 1], server.port())));
            let cache = Arc::new(GossipCache::new());
            let key = GossipCacheKey::Chunk(irys_types::ChunkKey(H256::zero()));
            let announcement = wire_types::ChunkAnnouncement {
                data_root: irys_types::DataRoot(H256::zero()),
                data_size: 32,
                tx_offset: irys_types::TxChunkOffset::from(0),
                chunk_path_hash: H256::zero(),
            };

            let lazy = LazyPreserialized::new(Arc::new(GossipDataV2::Chunk(Arc::new(
                irys_types::UnpackedChunk::default(),
            ))));
            client.send_chunk_announcement_detached(
                (&peer_id, &peer),
                announcement,
                Some(lazy.clone()),
                &peer_list,
                Arc::clone(&cache),
                key,
            );
            crate::tests::util::poll_until(Duration::from_secs(5), "offer completed", || {
                Arc::strong_count(&cache) == 1
            })
            .await?;

            assert!(
                !lazy.is_serialized(),
                "accepted announcement must not serialize the fallback chunk body"
            );

            let scored = peer_list
                .get_peer(&peer_id)
                .ok_or_else(|| eyre::eyre!("peer missing"))?;
            assert!(scored.is_online, "acceptance still settles peer health");
            assert!(scored.reputation_score.get() > initial_score);
            assert!(
                !cache.peers_that_have_seen(&key)?.contains(&peer_id),
                "an accepted announcement must leave the peer eligible for a later broadcast"
            );
            Ok(())
        }

        /// The announcement takes the last half-open trial. A 404 must still
        /// push the body, and that trial must be settled so the peer is not
        /// blocked for a cooldown.
        #[tokio::test]
        async fn announce_404_with_the_last_half_open_trial_still_pushes_the_body() {
            use irys_utils::circuit_breaker::{FailureThreshold, RecoveryAttempts};
            use std::num::NonZeroU32;

            let announce_hits = Arc::new(AtomicUsize::new(0));
            let chunk_hits = Arc::new(AtomicUsize::new(0));
            let server =
                OldAnnouncePeer::spawn(Arc::clone(&announce_hits), Arc::clone(&chunk_hits));

            let mut config = CircuitBreakerConfig::p2p_defaults();
            config.failure_threshold = FailureThreshold::new(NonZeroU32::new(1).expect("1"));
            config.recovery_attempts = RecoveryAttempts::new(NonZeroU32::new(1).expect("1"));
            config.cooldown_duration = Duration::from_millis(200);
            let client = GossipClient::with_circuit_breaker_config(
                Duration::from_secs(2),
                IrysAddress::from([6_u8; 20]),
                IrysPeerId::from([7_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                config,
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            );
            let (peer_list, peer_id, peer, _) = peer_aimed_at(6, server.addr);
            let cache = Arc::new(GossipCache::new());
            let key = GossipCacheKey::Chunk(irys_types::ChunkKey(H256::zero()));
            client.circuit_breaker.record_failure(&peer_id);
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                client.circuit_breaker.would_allow(&peer_id),
                "precondition: the open cooldown has elapsed"
            );
            assert_eq!(client.circuit_breaker.metrics().half_open_count, 0);

            let announcement = wire_types::ChunkAnnouncement {
                data_root: irys_types::DataRoot(H256::zero()),
                data_size: 32,
                tx_offset: irys_types::TxChunkOffset::from(0),
                chunk_path_hash: H256::zero(),
            };
            client.send_chunk_announcement_detached(
                (&peer_id, &peer),
                announcement,
                Some(LazyPreserialized::from_preserialized(
                    GossipRoutes::Chunk,
                    bytes::Bytes::from_static(b"{}"),
                )),
                &peer_list,
                Arc::clone(&cache),
                key,
            );

            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            loop {
                let seen = cache.peers_that_have_seen(&key).expect("seen cache");
                if seen.contains(&peer_id) {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "fallback push was not accepted; announce={} chunk={}",
                    announce_hits.load(Ordering::SeqCst),
                    chunk_hits.load(Ordering::SeqCst)
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            assert_eq!(announce_hits.load(Ordering::SeqCst), 1);
            assert_eq!(
                chunk_hits.load(Ordering::SeqCst),
                1,
                "the body must be pushed"
            );
            assert!(
                client.circuit_breaker.would_allow(&peer_id),
                "the 404 must settle the half-open trial"
            );
            assert_eq!(client.circuit_breaker.metrics().half_open_count, 0);
            assert_eq!(client.circuit_breaker.metrics().open_count, 0);
        }

        /// The announcement takes the last half-open trial. Every rate-limit
        /// retry must reuse it. The body is not pushed, and a 429 does not
        /// mark the peer as unable to announce.
        #[tokio::test]
        async fn rate_limited_announcement_retries_on_one_trial_without_a_body_push() {
            let server = RateLimitedPeer::spawn();
            let client = client_with_one_push_trial_left();
            let (peer_list, peer_id, peer, initial_score) = peer_aimed_at(7, server.addr);
            let cache = Arc::new(GossipCache::new());
            let key = GossipCacheKey::Chunk(irys_types::ChunkKey(H256::zero()));
            client.circuit_breaker.record_failure(&peer_id);
            wait_out_open_cooldown().await;
            assert!(client.circuit_breaker.begin_probe(&peer_id));
            assert!(
                client.circuit_breaker.would_allow(&peer_id),
                "precondition: one half-open trial remains"
            );

            let announcement = wire_types::ChunkAnnouncement {
                data_root: irys_types::DataRoot(H256::zero()),
                data_size: 32,
                tx_offset: irys_types::TxChunkOffset::from(0),
                chunk_path_hash: H256::zero(),
            };
            client.send_chunk_announcement_detached(
                (&peer_id, &peer),
                announcement,
                Some(LazyPreserialized::from_preserialized(
                    GossipRoutes::Chunk,
                    bytes::Bytes::from_static(b"{}"),
                )),
                &peer_list,
                Arc::clone(&cache),
                key,
            );

            let expected = usize::try_from(PUSH_BACKPRESSURE_RETRIES + 1).expect("fits");
            let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
            loop {
                let hits = server.hits.load(Ordering::SeqCst);
                let settled = client.circuit_breaker.would_allow(&peer_id)
                    && client.circuit_breaker.metrics().half_open_count == 0;
                if hits == expected && settled {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "announcement retries did not finish: hits={hits} expected={expected}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }

            assert_eq!(
                server.hits.load(Ordering::SeqCst),
                expected,
                "retries stay on the announcement; a body push would add more requests"
            );
            assert!(
                !client.peer_lacks_announce(&peer_id),
                "a rate limit is not a missing announce route"
            );
            assert!(
                !peer_has_data(&cache, peer_id),
                "a rate limit must not record the chunk as seen"
            );
            let scored = peer_list.get_peer(&peer_id).expect("peer");
            assert_eq!(scored.reputation_score.get(), initial_score);
            assert!(!scored.is_online);
            assert_eq!(client.circuit_breaker.metrics().open_count, 0);
        }

        /// Without a fallback body, a 404 on `/chunk_announce` remembers the
        /// peer as lacking the route, settles the breaker trial, and pushes
        /// nothing. Re-announcement relies on this to stay small.
        #[tokio::test]
        async fn announce_404_without_a_fallback_pushes_nothing() -> eyre::Result<()> {
            let announce_hits = Arc::new(AtomicUsize::new(0));
            let chunk_hits = Arc::new(AtomicUsize::new(0));
            let server =
                OldAnnouncePeer::spawn(Arc::clone(&announce_hits), Arc::clone(&chunk_hits));
            let client = production_client();
            let (peer_list, peer_id, peer, _) = peer_aimed_at(9, server.addr);
            let cache = Arc::new(GossipCache::new());
            let key = GossipCacheKey::Chunk(irys_types::ChunkKey(H256::zero()));
            let announcement = wire_types::ChunkAnnouncement {
                data_root: irys_types::DataRoot(H256::zero()),
                data_size: 32,
                tx_offset: irys_types::TxChunkOffset::from(0),
                chunk_path_hash: H256::zero(),
            };

            client.send_chunk_announcement_detached(
                (&peer_id, &peer),
                announcement,
                None,
                &peer_list,
                Arc::clone(&cache),
                key,
            );
            crate::tests::util::poll_until(
                Duration::from_secs(5),
                "the 404 marked the peer",
                || client.peer_lacks_announce(&peer_id),
            )
            .await?;
            crate::tests::util::poll_until(Duration::from_secs(5), "offer completed", || {
                Arc::strong_count(&cache) == 1
            })
            .await?;

            assert_eq!(announce_hits.load(Ordering::SeqCst), 1);
            assert_eq!(
                chunk_hits.load(Ordering::SeqCst),
                0,
                "no body may follow the 404"
            );
            assert!(!cache.peers_that_have_seen(&key)?.contains(&peer_id));
            assert!(
                client.circuit_breaker.would_allow(&peer_id),
                "the 404 settles the admission trial"
            );
            Ok(())
        }

        /// 404 on `/chunk_announce`, then accept the body push.
        struct OldAnnouncePeer {
            addr: SocketAddr,
            stop: Arc<std::sync::atomic::AtomicBool>,
            handle: Option<std::thread::JoinHandle<()>>,
        }

        impl OldAnnouncePeer {
            fn spawn(announce_hits: Arc<AtomicUsize>, chunk_hits: Arc<AtomicUsize>) -> Self {
                use std::io::Write as _;

                let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
                let addr = listener.local_addr().expect("addr");
                let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let stop_thread = Arc::clone(&stop);
                let accepted = serde_json::to_string(&GossipResponse::<()>::Accepted(()))
                    .expect("accepted body");
                let accepted_response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    accepted.len(),
                    accepted
                );
                let missing =
                    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
                let handle = std::thread::spawn(move || {
                    while !stop_thread.load(Ordering::SeqCst) {
                        let Ok((mut stream, _)) = listener.accept() else {
                            break;
                        };
                        if stop_thread.load(Ordering::SeqCst) {
                            break;
                        }
                        stream
                            .set_read_timeout(Some(Duration::from_secs(2)))
                            .expect("read timeout");
                        stream
                            .set_write_timeout(Some(Duration::from_secs(2)))
                            .expect("write timeout");
                        let path = match read_http_request(&mut stream) {
                            Ok(path) => path,
                            Err(_) => continue,
                        };
                        let response = if path.contains("/chunk_announce") {
                            announce_hits.fetch_add(1, Ordering::SeqCst);
                            missing
                        } else {
                            chunk_hits.fetch_add(1, Ordering::SeqCst);
                            accepted_response.as_str()
                        };
                        if stream.write_all(response.as_bytes()).is_err() {
                            continue;
                        }
                        if stream.flush().is_err() {
                            continue;
                        }
                    }
                });
                std::thread::sleep(Duration::from_millis(50));
                Self {
                    addr,
                    stop,
                    handle: Some(handle),
                }
            }
        }

        impl Drop for OldAnnouncePeer {
            fn drop(&mut self) {
                self.stop.store(true, Ordering::SeqCst);
                if let Err(error) = std::net::TcpStream::connect(self.addr) {
                    debug!(%error, "old-announce test server was already stopped");
                }
                if let Some(handle) = self.handle.take()
                    && handle.join().is_err()
                {
                    debug!("old-announce test server thread panicked");
                }
            }
        }
    }

    mod integration_timing_tests {
        use super::*;

        #[tokio::test]
        async fn test_mock_server_with_delay_functionality() {
            // Test that new_with_delay creates servers with appropriate delays
            let fast_server = MockHttpServer::new_with_delay(200, "test", "text/plain", 20);
            let slow_server = MockHttpServer::new_with_delay(200, "test", "text/plain", 200);

            let client = reqwest::Client::new();

            // Test fast server
            let start_time = std::time::Instant::now();
            let fast_url = format!("http://127.0.0.1:{}/", fast_server.port());
            let fast_response = client.get(&fast_url).send().await;
            let fast_duration = start_time.elapsed();

            assert!(fast_response.is_ok(), "Fast server should respond");
            assert!(
                fast_duration >= Duration::from_millis(20),
                "Fast server should have at least 20ms delay"
            );
            assert!(
                fast_duration < Duration::from_millis(200),
                "Fast server should respond quickly"
            );

            // Test slow server
            let start_time = std::time::Instant::now();
            let slow_url = format!("http://127.0.0.1:{}/", slow_server.port());
            let slow_response = client.get(&slow_url).send().await;
            let slow_duration = start_time.elapsed();

            assert!(slow_response.is_ok(), "Slow server should respond");
            assert!(
                slow_duration >= Duration::from_millis(200),
                "Slow server should have at least 200ms delay"
            );
        }
    }

    mod pull_data_from_network_tests {
        use super::*;
        use irys_types::IrysPeerId;
        use proptest::prelude::*;
        use std::collections::BTreeMap;

        fn make_test_peer(id_byte: u8) -> (IrysPeerId, irys_types::PeerListItem) {
            use irys_types::{
                IrysAddress, PeerAddress, PeerListItem, PeerScore, ProtocolVersion, RethPeerInfo,
            };
            use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
            let addr = IrysAddress::from([id_byte; 20]);
            let peer_id = IrysPeerId::from(addr);
            let port: u16 = 9000_u16.saturating_add(u16::from(id_byte));
            let peer = PeerListItem {
                peer_id,
                mining_address: addr,
                address: PeerAddress {
                    gossip: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), port)),
                    api: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), port + 1)),
                    execution: RethPeerInfo::default(),
                },
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                last_seen: 0,
                is_online: true,
                protocol_version: ProtocolVersion::default(),
                ..Default::default()
            };
            (peer_id, peer)
        }

        proptest! {
            #[test]
            fn cb_open_peers_excluded_from_candidate_set(
                cb_open_flags in proptest::collection::vec(any::<bool>(), 1..=10),
            ) {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("tokio runtime");
                runtime.block_on(async {
                    let fixture = TestFixture::new();
                    let peer_list = irys_domain::PeerList::test_mock()
                        .expect("test peer list");
                    let mut expected_available_count: usize = 0;
                    let mut expected_filtered_count: usize = 0;

                    for (i, is_cb_open) in cb_open_flags.iter().enumerate() {
                        let id_byte = u8::try_from(i + 1)
                            .expect("test peer index fits in u8");
                        let (peer_id, peer) = make_test_peer(id_byte);
                        peer_list.add_or_update_peer(peer, true);
                        if *is_cb_open {
                            // Force CB open: record failures past the testing-config threshold (100).
                            for _ in 0..100 {
                                fixture.client.circuit_breaker.record_failure(&peer_id);
                            }
                            prop_assert!(
                                !fixture.client.circuit_breaker.would_allow(&peer_id),
                                "CB should be open for peer {peer_id}"
                            );
                            expected_filtered_count += 1;
                        } else {
                            expected_available_count += 1;
                        }
                    }

                    // use_trusted_peers_only = false: test_mock's NodeConfig has empty
                    // trusted_peers, so online_trusted_peers() always returns empty.
                    // The top_active_peers path exercises the same filter logic.
                    let (candidates, cb_filtered) = fixture
                        .client
                        .select_candidates_for_pull(&peer_list, false);

                    for (peer_id, _) in &candidates {
                        prop_assert!(
                            fixture.client.circuit_breaker.would_allow(peer_id),
                            "candidate {peer_id} should not have CB open"
                        );
                    }
                    prop_assert!(
                        candidates.len() <= expected_available_count.min(5),
                        "candidate count {} exceeds available count {} (capped at 5)",
                        candidates.len(),
                        expected_available_count
                    );
                    prop_assert_eq!(
                        cb_filtered,
                        expected_filtered_count,
                        "cb_filtered count must match the number of CB-open peers"
                    );
                    Ok(())
                })?;
            }
        }

        /// Selection is a filter. A half-open window with one trial left must
        /// still have that trial after repeated selection: `would_allow` does
        /// not move Open to HalfOpen, and a later `is_available` still grants
        /// the trial.
        #[tokio::test]
        async fn select_candidates_for_pull_does_not_consume_the_recovery_trial() {
            use irys_utils::circuit_breaker::{FailureThreshold, RecoveryAttempts};
            use std::num::NonZeroU32;

            let mut breaker_config = CircuitBreakerConfig::p2p_defaults();
            breaker_config.failure_threshold = FailureThreshold::new(NonZeroU32::new(1).unwrap());
            breaker_config.recovery_attempts = RecoveryAttempts::new(NonZeroU32::new(1).unwrap());
            // Elapsed immediately, so the open breaker is selectable. A zero
            // cooldown also refills a consumed trial at once, so the lock is
            // the state: selection must leave the breaker Open.
            breaker_config.cooldown_duration = Duration::ZERO;
            let client = GossipClient::with_circuit_breaker_config(
                Duration::from_secs(1),
                IrysAddress::from([1_u8; 20]),
                IrysPeerId::from([1_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                breaker_config,
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            );
            let peer_list = PeerList::test_mock().expect("peer list");
            let (peer_id, peer) = make_test_peer(7);
            peer_list.add_or_update_peer(peer, true);

            client.circuit_breaker.record_failure(&peer_id);
            let before = client.circuit_breaker.metrics();
            assert_eq!(before.open_count, 1);
            assert_eq!(before.half_open_count, 0);
            assert!(
                client.circuit_breaker.would_allow(&peer_id),
                "cooldown has elapsed, so the peer is selectable"
            );

            for _ in 0..5 {
                let (candidates, filtered) = client.select_candidates_for_pull(&peer_list, false);
                assert_eq!(filtered, 0, "a selectable peer must not be filtered");
                assert!(
                    candidates.iter().any(|(id, _)| id == &peer_id),
                    "the peer must stay a candidate"
                );
            }

            let after = client.circuit_breaker.metrics();
            assert_eq!(
                after.open_count, 1,
                "selection must not move the breaker to half-open"
            );
            assert_eq!(after.half_open_count, 0);
            assert!(
                client.circuit_breaker.is_available(&peer_id),
                "the recovery trial is still available after selection"
            );
            let granted = client.circuit_breaker.metrics();
            assert_eq!(granted.half_open_count, 1);
            assert_eq!(granted.open_count, 0);
        }

        const SELECTION_TRIALS: usize = 64;

        /// Six online peers, five of them `not_gossiping`. A shuffle that
        /// keeps five can drop the one serving peer. Ranking must not.
        #[tokio::test]
        async fn serving_peer_is_selected_ahead_of_not_gossiping_peers() {
            let fixture = TestFixture::new();
            let peer_list = PeerList::test_mock().expect("peer list");
            let mut peer_ids = Vec::with_capacity(6);
            for id in 1..=6_u8 {
                let (peer_id, peer) = make_test_peer(id);
                peer_list.add_or_update_peer(peer, true);
                peer_ids.push(peer_id);
            }
            let serving = peer_ids[0];
            for peer_id in peer_ids.iter().skip(1) {
                peer_list.mark_not_gossiping(peer_id);
            }

            for _ in 0..SELECTION_TRIALS {
                let (candidates, filtered) =
                    fixture.client.select_candidates_for_pull(&peer_list, false);
                assert_eq!(filtered, 0);
                assert_eq!(candidates.len(), 5, "not_gossiping peers still fill slots");
                assert!(
                    candidates.iter().any(|(id, _)| *id == serving),
                    "the serving peer must be in every sample of 5"
                );
                let first_demoted = candidates
                    .iter()
                    .position(|(id, _)| peer_list.is_not_gossiping(id));
                if let Some(demoted_at) = first_demoted {
                    assert!(
                        candidates[..demoted_at]
                            .iter()
                            .all(|(id, _)| !peer_list.is_not_gossiping(id)),
                        "peers that gossip come before not_gossiping peers"
                    );
                }
            }
        }

        /// GossipDisabled marks the peer. A later Healthy reply clears it,
        /// so the peer is ranked with peers that gossip.
        #[tokio::test]
        async fn healthy_reply_clears_not_gossiping_and_restores_pull_rank() {
            let fixture = TestFixture::new();
            let peer_list = PeerList::test_mock().expect("peer list");
            let mut peer_ids = Vec::with_capacity(6);
            for id in 1..=6_u8 {
                let (peer_id, peer) = make_test_peer(id);
                peer_list.add_or_update_peer(peer, true);
                peer_ids.push(peer_id);
            }
            let serving = peer_ids[0];
            let recovered = peer_ids[1];
            for peer_id in peer_ids.iter().skip(2) {
                peer_list.mark_not_gossiping(peer_id);
            }

            let disabled = serde_json::to_string(&GossipResponse::<()>::Rejected(
                RejectionReason::GossipDisabled,
            ))
            .expect("serialize GossipDisabled");
            let disabled_server =
                MockHttpServer::new_with_response(200, &disabled, "application/json");
            let health = fixture
                .client
                .check_health(
                    &recovered,
                    create_peer_address("127.0.0.1", disabled_server.port()),
                    ProtocolVersion::V1,
                    &peer_list,
                )
                .await
                .expect("GossipDisabled is a reply");
            assert_eq!(health, PeerHealth::AnsweredNotServing);
            assert!(
                peer_list.is_not_gossiping(&recovered),
                "a GossipDisabled health reply marks the peer not_gossiping"
            );

            let healthy_body =
                serde_json::to_string(&GossipResponse::Accepted(true)).expect("serialize Healthy");
            let healthy_server =
                MockHttpServer::new_with_response(200, &healthy_body, "application/json");
            let health = fixture
                .client
                .check_health(
                    &recovered,
                    create_peer_address("127.0.0.1", healthy_server.port()),
                    ProtocolVersion::V1,
                    &peer_list,
                )
                .await
                .expect("Healthy is a reply");
            assert_eq!(health, PeerHealth::Healthy);
            assert!(
                !peer_list.is_not_gossiping(&recovered),
                "Healthy clears not_gossiping"
            );

            for _ in 0..SELECTION_TRIALS {
                let (candidates, filtered) =
                    fixture.client.select_candidates_for_pull(&peer_list, false);
                assert_eq!(filtered, 0);
                assert_eq!(candidates.len(), 5);
                assert!(
                    candidates.iter().any(|(id, _)| *id == serving),
                    "the peer that already gossips stays selected"
                );
                assert!(
                    candidates.iter().any(|(id, _)| *id == recovered),
                    "a peer that answered Healthy is no longer deprioritised"
                );
            }
        }

        #[test]
        fn pull_kind_label_covers_all_variants() {
            use irys_types::v2::GossipDataRequestV2;
            use irys_types::{BlockHash, ChunkKey, H256};
            use reth::revm::primitives::B256;

            assert_eq!(
                pull_kind_label(&GossipDataRequestV2::BlockHeader(BlockHash::zero())),
                "header"
            );
            assert_eq!(
                pull_kind_label(&GossipDataRequestV2::BlockBody(BlockHash::zero())),
                "body"
            );
            assert_eq!(
                pull_kind_label(&GossipDataRequestV2::ExecutionPayload(B256::ZERO)),
                "payload"
            );
            assert_eq!(
                pull_kind_label(&GossipDataRequestV2::Chunk(ChunkKey::default())),
                "chunk"
            );
            assert_eq!(
                pull_kind_label(&GossipDataRequestV2::Transaction(H256::zero())),
                "transaction"
            );
        }

        #[test]
        fn pull_failure_reason_distinguishes_cb_from_network() {
            let peer_id = IrysPeerId::from([0x99_u8; 20]);
            assert_eq!(
                pull_failure_reason(&GossipError::CircuitBreakerOpen(peer_id)),
                "circuit_breaker_open"
            );
            assert_eq!(
                pull_failure_reason(&GossipError::Network("conn".to_string())),
                "network"
            );
            assert_eq!(
                pull_failure_reason(&GossipError::PeerNetwork(
                    PeerNetworkError::NoPeersAvailable
                )),
                "no_peers_available"
            );
            assert_eq!(
                pull_failure_reason(&GossipError::PeerNetwork(
                    PeerNetworkError::FailedToRequestData("boom".to_string())
                )),
                "failed_to_request_data"
            );
        }

        #[test]
        fn record_gossip_pull_failure_does_not_panic() {
            crate::metrics::record_gossip_pull_failure("body", "circuit_breaker_open");
            crate::metrics::record_gossip_pull_failure("body", "cb_filtered");
            crate::metrics::record_gossip_pull_failure("body", "no_peers_available");
            crate::metrics::record_gossip_pull_failure("header", "network");
        }

        #[test]
        fn cb_open_error_is_not_requeued() {
            let peer_id = IrysPeerId::from([0x42_u8; 20]);
            let cb_err = GossipError::CircuitBreakerOpen(peer_id);
            assert!(
                !should_requeue_peer_after_error(&cb_err),
                "CB-open errors must not be re-queued for retry"
            );
        }

        #[test]
        fn transient_errors_are_requeued() {
            let transient = GossipError::Network("conn reset".to_string());
            assert!(
                should_requeue_peer_after_error(&transient),
                "transient errors must be re-queued for retry"
            );
        }

        #[test]
        fn pull_data_from_network_error_format_is_deterministic_per_peer() {
            let p1 = IrysPeerId::from([0x10_u8; 20]);
            let p2 = IrysPeerId::from([0x20_u8; 20]);
            let p3 = IrysPeerId::from([0x30_u8; 20]);

            let mut errors: BTreeMap<IrysPeerId, GossipError> = BTreeMap::new();
            errors.insert(p1, GossipError::Network("conn refused".to_string()));
            errors.insert(p2, GossipError::CircuitBreakerOpen(p2));
            errors.insert(p3, GossipError::Cache("bogus tx".to_string()));

            let msg = format_pull_failure_summary("BlockBody(0x…)", &errors);
            let lines: Vec<&str> = msg.lines().collect();

            assert_eq!(
                lines.len(),
                4,
                "expected 4 lines (header + 3 peers), got: {msg}"
            );
            assert!(lines[0].contains("after trying 3 peers"));
            // BTreeMap iteration is by key order — p1 < p2 < p3 by byte content.
            assert!(
                lines[1].contains(&format!("{p1}")),
                "first peer line: {}",
                lines[1]
            );
            assert!(
                lines[2].contains(&format!("{p2}")),
                "second peer line: {}",
                lines[2]
            );
            assert!(
                lines[3].contains(&format!("{p3}")),
                "third peer line: {}",
                lines[3]
            );
            assert!(lines[1].contains("conn refused"));
            assert!(lines[2].contains("Circuit breaker open"));
            assert!(lines[3].contains("bogus tx"));
        }
    }

    mod circuit_breaker_tests {
        use super::*;
        use irys_types::IrysAddress;

        /// Probe `probed_peer` `count` times, each against a fresh server that
        /// answers with `reason`, asserting the health verdict every time.
        async fn probe_repeatedly_with_rejection(
            client: &GossipClient,
            peer_list: &PeerList,
            probed_peer: &IrysPeerId,
            reason: RejectionReason,
            count: u32,
            expected: PeerHealth,
        ) {
            let body = serde_json::to_string(&GossipResponse::<()>::Rejected(reason))
                .expect("to serialize a rejection");
            for _ in 0..count {
                let server = MockHttpServer::new_with_response(200, &body, "application/json");
                let port = server.port();
                let health = client
                    .check_health(
                        probed_peer,
                        create_peer_address("127.0.0.1", port),
                        ProtocolVersion::V1,
                        peer_list,
                    )
                    .await;
                match health {
                    Ok(health) => assert_eq!(health, expected),
                    Err(err) => {
                        // The probe returned before this server answered.
                        // Connect so the mock's accept thread can finish, or
                        // its `Drop` joins forever and the failure surfaces
                        // as a hang instead.
                        let _ = std::net::TcpStream::connect(("127.0.0.1", port));
                        panic!("probe did not reach the peer: {err:?}");
                    }
                }
            }
        }

        fn client_with_production_breaker() -> GossipClient {
            GossipClient::with_circuit_breaker_config(
                Duration::from_secs(1),
                IrysAddress::from([1_u8; 20]),
                IrysPeerId::from([1_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                CircuitBreakerConfig::p2p_defaults(),
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            )
        }

        /// A handshake request is an answer, not a fault. Recording a failure
        /// would open the breaker and block later pulls and pushes.
        #[tokio::test]
        async fn repeated_handshake_required_does_not_open_the_circuit_breaker() {
            let client = client_with_production_breaker();
            let peer_list = PeerList::test_mock().expect("to create peer list mock");
            let probed_peer = IrysPeerId::from(IrysAddress::from([9_u8; 20]));

            // Well past the production failure threshold of 5.
            probe_repeatedly_with_rejection(
                &client,
                &peer_list,
                &probed_peer,
                RejectionReason::HandshakeRequired(None),
                8,
                PeerHealth::AnsweredNotServing,
            )
            .await;

            assert!(
                client.circuit_breaker.is_available(&probed_peer),
                "a peer awaiting a handshake must stay probeable"
            );
        }

        /// An open breaker would outlast the rate limit that caused it.
        #[tokio::test]
        async fn repeated_rate_limits_do_not_open_the_circuit_breaker() {
            let client = client_with_production_breaker();
            let peer_list = PeerList::test_mock().expect("to create peer list mock");
            let probed_peer = IrysPeerId::from(IrysAddress::from([11_u8; 20]));

            // Well past the production failure threshold of 5.
            probe_repeatedly_with_rejection(
                &client,
                &peer_list,
                &probed_peer,
                RejectionReason::RateLimited,
                8,
                PeerHealth::AnsweredNotServing,
            )
            .await;

            assert!(
                client.circuit_breaker.is_available(&probed_peer),
                "a peer asking us to back off must stay probeable"
            );
        }

        /// The control: a rejection that means "I will not serve you" must still
        /// trip the breaker, or moving the failure record buys nothing.
        #[tokio::test]
        async fn repeated_unhealthy_rejections_open_the_circuit_breaker() {
            let client = client_with_production_breaker();
            let peer_list = PeerList::test_mock().expect("to create peer list mock");
            let probed_peer = IrysPeerId::from(IrysAddress::from([10_u8; 20]));

            probe_repeatedly_with_rejection(
                &client,
                &peer_list,
                &probed_peer,
                RejectionReason::ChainIdMismatch,
                5,
                PeerHealth::Unhealthy,
            )
            .await;

            assert!(
                !client.circuit_breaker.is_available(&probed_peer),
                "a peer that will not serve us must trip the breaker"
            );
        }

        /// The health GET is the recovery probe. An open breaker must not
        /// stop it: nothing else will close the breaker while pulls stay refused.
        #[tokio::test]
        async fn open_breaker_health_check_still_reaches_the_server() {
            let client = client_with_production_breaker();
            let peer_list = PeerList::test_mock().expect("to create peer list mock");
            let peer_id = IrysPeerId::from(IrysAddress::from([40_u8; 20]));

            for _ in 0..5 {
                client.circuit_breaker.record_failure(&peer_id);
            }
            assert!(
                !client.circuit_breaker.would_allow(&peer_id),
                "breaker is open and the cooldown has not elapsed"
            );

            let body = serde_json::to_string(&GossipResponse::Accepted(true)).unwrap();
            let server = MockHttpServer::new_with_response(200, &body, "application/json");
            let health = client
                .check_health(
                    &peer_id,
                    create_peer_address("127.0.0.1", server.port()),
                    ProtocolVersion::V1,
                    &peer_list,
                )
                .await;

            assert_eq!(
                health.expect("the health GET must run while the breaker is open"),
                PeerHealth::Healthy
            );
            let metrics = client.circuit_breaker.metrics();
            assert_eq!(metrics.open_count, 0);
            assert_eq!(metrics.half_open_count, 0);
        }

        /// GossipDisabled means the peer will not gossip to the rest of the
        /// network. The peer answered, so the breaker closes and the verdict
        /// is AnsweredNotServing. The peer is not offline, and its score is
        /// left unchanged.
        #[tokio::test]
        async fn gossip_disabled_health_reply_closes_the_breaker() {
            let client = client_with_production_breaker();
            let peer_list = PeerList::test_mock().expect("to create peer list mock");
            let peer_id = IrysPeerId::from(IrysAddress::from([41_u8; 20]));

            for _ in 0..5 {
                client.circuit_breaker.record_failure(&peer_id);
            }
            assert!(!client.circuit_breaker.would_allow(&peer_id));

            let body = serde_json::to_string(&GossipResponse::<()>::Rejected(
                RejectionReason::GossipDisabled,
            ))
            .unwrap();
            let server = MockHttpServer::new_with_response(200, &body, "application/json");
            let health = client
                .check_health(
                    &peer_id,
                    create_peer_address("127.0.0.1", server.port()),
                    ProtocolVersion::V1,
                    &peer_list,
                )
                .await;

            assert_eq!(
                health.expect("GossipDisabled is a reply, not a transport error"),
                PeerHealth::AnsweredNotServing
            );
            let metrics = client.circuit_breaker.metrics();
            assert_eq!(metrics.open_count, 0, "success must close the open breaker");
            assert_eq!(metrics.half_open_count, 0);
        }

        /// RateLimited and HandshakeRequired are answers. An open breaker
        /// closes, the verdict stays AnsweredNotServing, and a handshake
        /// requirement still asks for a handshake.
        #[tokio::test]
        async fn answered_not_serving_health_replies_close_an_open_breaker() {
            let reasons = [
                RejectionReason::RateLimited,
                RejectionReason::HandshakeRequired(None),
            ];
            for (index, reason) in reasons.into_iter().enumerate() {
                let client = client_with_production_breaker();
                let peer_list = PeerList::test_mock().expect("to create peer list mock");
                let peer_id =
                    IrysPeerId::from(IrysAddress::from([50 + u8::try_from(index).unwrap(); 20]));

                for _ in 0..5 {
                    client.circuit_breaker.record_failure(&peer_id);
                }
                assert!(
                    !client.circuit_breaker.would_allow(&peer_id),
                    "precondition: breaker is open"
                );

                let body = serde_json::to_string(&GossipResponse::<()>::Rejected(reason))
                    .expect("serialize the rejection");
                let server = MockHttpServer::new_with_response(200, &body, "application/json");
                let health = client
                    .check_health(
                        &peer_id,
                        create_peer_address("127.0.0.1", server.port()),
                        ProtocolVersion::V1,
                        &peer_list,
                    )
                    .await;

                assert_eq!(
                    health.expect("the peer answered"),
                    PeerHealth::AnsweredNotServing,
                    "{reason:?} stays AnsweredNotServing"
                );
                assert!(
                    client.circuit_breaker.would_allow(&peer_id),
                    "{reason:?} is an answer and must close the breaker"
                );
                assert_eq!(client.circuit_breaker.metrics().open_count, 0);
                assert!(
                    !peer_list.is_not_gossiping(&peer_id),
                    "{reason:?} is not GossipDisabled and must not mark not_gossiping"
                );
            }
        }

        /// A chain-id mismatch is still a failure. Four recorded failures leave
        /// the breaker closed; this reply is the one that opens it.
        #[tokio::test]
        async fn chain_id_mismatch_health_reply_records_a_failure() {
            let client = client_with_production_breaker();
            let peer_list = PeerList::test_mock().expect("to create peer list mock");
            let peer_id = IrysPeerId::from(IrysAddress::from([42_u8; 20]));

            for _ in 0..4 {
                client.circuit_breaker.record_failure(&peer_id);
            }
            assert!(
                client.circuit_breaker.would_allow(&peer_id),
                "four failures stay under the production threshold"
            );

            let body = serde_json::to_string(&GossipResponse::<()>::Rejected(
                RejectionReason::ChainIdMismatch,
            ))
            .unwrap();
            let server = MockHttpServer::new_with_response(200, &body, "application/json");
            let health = client
                .check_health(
                    &peer_id,
                    create_peer_address("127.0.0.1", server.port()),
                    ProtocolVersion::V1,
                    &peer_list,
                )
                .await;

            assert_eq!(health.expect("the peer answered"), PeerHealth::Unhealthy);
            assert!(
                !client.circuit_breaker.would_allow(&peer_id),
                "ChainIdMismatch must record a failure and open the breaker"
            );
            assert_eq!(client.circuit_breaker.metrics().open_count, 1);
        }

        /// The outer V1 body pull already took the only half-open trial.
        /// The inner transaction pulls must still run, and their outcome
        /// must still score the peer.
        #[tokio::test]
        async fn v1_body_transaction_pulls_do_not_take_another_breaker_trial() {
            use crate::tests::util::FakeGossipServer;
            use irys_testing_utils::IrysBlockHeaderTestExt as _;
            use irys_types::irys::IrysSigner;
            use irys_types::{
                ConsensusConfig, DataTransaction, DataTransactionHeader, H256List, PeerAddress,
                PeerListItem, PeerScore, RethPeerInfo,
            };
            use irys_utils::circuit_breaker::{FailureThreshold, RecoveryAttempts};
            use std::num::NonZeroU32;
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::time::{SystemTime, UNIX_EPOCH};

            let config = ConsensusConfig::testing();
            let signer = IrysSigner::random_signer(&config);
            let signed = signer
                .sign_transaction({
                    let mut tx = DataTransaction::default();
                    tx.header = DataTransactionHeader::new(&config);
                    tx
                })
                .expect("sign the data transaction");
            let tx_id = signed.header.id;
            let tx_header = signed.header;

            let mut header = irys_testing_utils::new_mock_signed_header();
            header.data_ledgers[0].tx_ids = H256List(vec![tx_id]);
            header.test_sign();
            let header = Arc::new(header);

            let mut breaker_config = CircuitBreakerConfig::p2p_defaults();
            breaker_config.failure_threshold = FailureThreshold::new(NonZeroU32::new(1).unwrap());
            breaker_config.recovery_attempts = RecoveryAttempts::new(NonZeroU32::new(1).unwrap());
            breaker_config.cooldown_duration = Duration::from_secs(60);
            let client = GossipClient::with_circuit_breaker_config(
                Duration::from_secs(5),
                IrysAddress::from([1_u8; 20]),
                IrysPeerId::from([2_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                breaker_config,
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            );

            let pulls = Arc::new(AtomicUsize::new(0));
            let hits = Arc::clone(&pulls);
            let server = FakeGossipServer::new();
            server.set_on_pull_data_request(move |_| {
                hits.fetch_add(1, Ordering::SeqCst);
                GossipResponse::Accepted(Some(GossipDataV2::Transaction(tx_header.clone())))
            });
            let addr = server.spawn();

            let mining_address = IrysAddress::repeat_byte(0x71);
            let peer_id = IrysPeerId::from(mining_address);
            let peer = PeerListItem {
                peer_id,
                mining_address,
                address: PeerAddress {
                    gossip: addr,
                    api: addr,
                    execution: RethPeerInfo::default(),
                },
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                last_seen: SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_secs(),
                is_online: false,
                protocol_version: ProtocolVersion::V1,
                ..Default::default()
            };
            let peer_list = PeerList::test_mock().expect("peer list");
            peer_list.add_or_update_peer(peer.clone(), true);
            let initial_score = peer_list.get_peer(&peer_id).unwrap().reputation_score.get();

            client.circuit_breaker.record_failure(&peer_id);
            assert!(
                !client.circuit_breaker.would_allow(&peer_id),
                "the only recovery trial is still unused and the cooldown has not elapsed"
            );

            let result = client
                .pull_block_body_from_peer(&header, &(peer_id, peer), &peer_list)
                .await;

            assert!(
                pulls.load(Ordering::SeqCst) >= 1,
                "the transaction pull must run on the trial the body pull already took"
            );
            assert!(
                result.is_ok(),
                "the V1 body must be assembled from that pull: {result:?}"
            );
            assert!(
                client.circuit_breaker.would_allow(&peer_id),
                "a served transaction closes the breaker"
            );
            let peer = peer_list.get_peer(&peer_id).unwrap();
            assert!(peer.is_online, "a served transaction marks the peer online");
            assert!(
                peer.reputation_score.get() > initial_score,
                "the transaction outcome must still score the peer"
            );
        }

        #[tokio::test]
        async fn hydrate_marks_cb_open_peer_offline() {
            use irys_types::{
                IrysAddress, PeerAddress, PeerListItem, PeerScore, ProtocolVersion, RethPeerInfo,
            };
            use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

            let fixture = TestFixture::new();
            let peer_list = PeerList::test_mock().expect("peer list");
            let addr = IrysAddress::from([0x55_u8; 20]);
            let peer_id = IrysPeerId::from(addr);
            let peer = PeerListItem {
                peer_id,
                mining_address: addr,
                address: PeerAddress {
                    gossip: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 9_500)),
                    api: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 9_501)),
                    execution: RethPeerInfo::default(),
                },
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                last_seen: 0,
                is_online: true,
                protocol_version: ProtocolVersion::default(),
                ..Default::default()
            };
            peer_list.add_or_update_peer(peer, true);

            assert!(
                peer_list.get_peer(&peer_id).expect("peer exists").is_online,
                "pre-condition: peer is online"
            );

            for _ in 0..100 {
                fixture.client.circuit_breaker.record_failure(&peer_id);
            }
            assert!(!fixture.client.circuit_breaker.is_available(&peer_id));

            fixture.client.hydrate_peers_online_status(&peer_list).await;

            assert!(
                !peer_list.get_peer(&peer_id).expect("peer exists").is_online,
                "a failed health dial marks the peer offline"
            );

            // Recovery invariant 1: the offline peer must remain enumerable so
            // subsequent hydrate cycles can revisit it. `hydrate_peers_online_status`
            // iterates `all_peers_sorted_by_score()`, which includes offline peers;
            // if a future change switched it to an online-only enumeration, an
            // offline+CB-open peer would be stuck.
            let all_peers = peer_list.all_peers_sorted_by_score();
            assert!(
                all_peers.iter().any(|(pid, _)| pid == &peer_id),
                "offline peer must stay enumerable for hydrate to revisit it"
            );

            // Recovery invariant 2: once the breaker is closed, pulls and pushes
            // are admitted again. Hydrate always sends the health GET; the
            // offline flag above came from the failed dial, not from the breaker.
            fixture.client.circuit_breaker.record_success(&peer_id);
            assert!(
                fixture.client.circuit_breaker.is_available(&peer_id),
                "after CB recovery, peer must be eligible for re-onlining"
            );
        }
    }

    mod hydrate_concurrency_tests {
        use super::*;
        use irys_types::{
            IrysAddress, PeerAddress, PeerListItem, PeerScore, ProtocolVersion, RethPeerInfo,
        };
        use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
        use std::time::Instant;

        /// Builds a peer pointed at an unroutable address (TEST-NET-1, RFC 5737),
        /// which genuinely blocks the connect attempt until the client's request
        /// timeout fires rather than failing fast — the same address class the
        /// existing `test_request_timeout` test relies on.
        fn unreachable_peer(id_byte: u8, port: u16, is_online: bool) -> (IrysPeerId, PeerListItem) {
            let addr = IrysAddress::from([id_byte; 20]);
            let peer_id = IrysPeerId::from(addr);
            let peer = PeerListItem {
                peer_id,
                mining_address: addr,
                address: PeerAddress {
                    gossip: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), port)),
                    api: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), port)),
                    execution: RethPeerInfo::default(),
                },
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                last_seen: 0,
                is_online,
                protocol_version: ProtocolVersion::default(),
                ..Default::default()
            };
            (peer_id, peer)
        }

        /// A pass over many unreachable peers must cost roughly ONE request
        /// timeout, not the sum of every peer's timeout. Before the fix,
        /// `hydrate_peers_online_status` probed peers sequentially, so 20 peers
        /// at a 300ms timeout would take ~6s; concurrent probing (capped at
        /// `HYDRATE_HEALTH_CHECK_CONCURRENCY` = 16) finishes in about two
        /// batches, well under 1.5s.
        #[tokio::test]
        async fn hydrate_probes_unreachable_peers_concurrently() {
            let timeout = Duration::from_millis(300);
            let fixture = TestFixture::with_timeout(timeout);
            let peer_list = PeerList::test_mock().expect("to create peer list mock");

            const PEER_COUNT: u16 = 20;
            for i in 0..PEER_COUNT {
                let (_, peer) = unreachable_peer((i + 1) as u8, 8000 + i, true);
                peer_list.add_or_update_peer(peer, true);
            }

            let start = Instant::now();
            fixture.client.hydrate_peers_online_status(&peer_list).await;
            let elapsed = start.elapsed();

            // Sequential would cost PEER_COUNT * timeout = 6s. Concurrent
            // (2 batches of <=16) should land close to 2 * timeout; the bound is
            // 5 * timeout so a slow CI host cannot fail it, while still being
            // four times under the sequential cost this test guards against.
            assert!(
                elapsed < timeout * 5,
                "expected concurrent hydration well under {:?} (sequential bound would be {:?}), got {:?}",
                timeout * 5,
                timeout * u32::from(PEER_COUNT),
                elapsed
            );
        }

        /// When the pass budget expires before every peer resolves, peers that
        /// already resolved must keep their fresh status, and peers still
        /// in-flight must keep their PREVIOUS status rather than being forced
        /// offline — and the call must not panic.
        ///
        /// Drives `hydrate_peers_online_status_within` with a short budget rather
        /// than waiting out the shipped `HYDRATE_PASS_BUDGET`: the behaviour under
        /// test is "the budget cut the pass short", which does not depend on the
        /// budget's magnitude. The per-request timeout is set well above the test
        /// budget so the unreachable peer is guaranteed still in-flight when the
        /// budget fires.
        #[tokio::test]
        async fn hydrate_budget_expiry_keeps_resolved_peers_and_previous_status_for_the_rest() {
            const TEST_BUDGET: Duration = Duration::from_millis(300);
            let fixture = TestFixture::with_timeout(Duration::from_secs(11));
            let peer_list = PeerList::test_mock().expect("to create peer list mock");

            // Fast peer: a real local server answering immediately, regardless
            // of the 11s client timeout.
            let fast_body = serde_json::to_string(&GossipResponse::Accepted(true)).unwrap();
            let fast_server =
                MockHttpServer::new_with_response(200, &fast_body, "application/json");
            let fast_addr = IrysAddress::from([200_u8; 20]);
            let fast_peer_id = IrysPeerId::from(fast_addr);
            let fast_peer = PeerListItem {
                peer_id: fast_peer_id,
                mining_address: fast_addr,
                address: create_peer_address("127.0.0.1", fast_server.port()),
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                last_seen: 0,
                is_online: false,
                protocol_version: ProtocolVersion::default(),
                ..Default::default()
            };
            peer_list.add_or_update_peer(fast_peer, true);

            // Slow peer: unroutable, so still in-flight when the budget fires
            // (its own timeout is 11s). Pre-set online so we can tell whether the
            // budget-expiry path left it alone.
            let (slow_peer_id, slow_peer) = unreachable_peer(201, 9_000, true);
            peer_list.add_or_update_peer(slow_peer, true);

            let start = Instant::now();
            fixture
                .client
                .hydrate_peers_online_status_within(&peer_list, TEST_BUDGET, Duration::ZERO)
                .await;
            let elapsed = start.elapsed();

            // Lower bound: the budget, not an early return. Upper bound: well
            // under the 11s per-request timeout, so it was the budget that cut
            // the pass short and not the probe completing.
            assert!(
                elapsed >= TEST_BUDGET && elapsed < Duration::from_secs(5),
                "expected the pass to be cut short by the {TEST_BUDGET:?} budget, got {elapsed:?}"
            );
            assert!(
                peer_list
                    .get_peer(&fast_peer_id)
                    .expect("fast peer exists")
                    .is_online,
                "resolved peer must keep its fresh status"
            );
            assert!(
                peer_list
                    .get_peer(&slow_peer_id)
                    .expect("slow peer exists")
                    .is_online,
                "unresolved peer must keep its previous status rather than being forced offline"
            );
        }

        /// Charging a failed probe would charge every peer at once when this
        /// node loses its own uplink, sinking the whole list below
        /// `ACTIVE_THRESHOLD`. The credit is pinned too, so scoring cannot
        /// creep back in on the other side.
        #[tokio::test]
        async fn hydrate_sets_online_flags_without_touching_reputation() {
            let fixture = TestFixture::with_timeout(Duration::from_millis(200));
            let peer_list = PeerList::test_mock().expect("to create peer list mock");

            let body = serde_json::to_string(&GossipResponse::Accepted(true)).unwrap();
            let server = MockHttpServer::new_with_response(200, &body, "application/json");
            let healthy_addr = IrysAddress::from([220_u8; 20]);
            let healthy_id = IrysPeerId::from(healthy_addr);
            peer_list.add_or_update_peer(
                PeerListItem {
                    peer_id: healthy_id,
                    mining_address: healthy_addr,
                    address: create_peer_address("127.0.0.1", server.port()),
                    reputation_score: PeerScore::new(PeerScore::INITIAL),
                    response_time: 0,
                    last_seen: 0,
                    is_online: false,
                    protocol_version: ProtocolVersion::default(),
                    ..Default::default()
                },
                true,
            );

            // Unroutable, so the probe fails once the 200ms client timeout fires,
            // well inside the pass budget.
            let (failing_id, failing_peer) = unreachable_peer(221, 9_100, true);
            peer_list.add_or_update_peer(failing_peer, true);

            fixture
                .client
                .hydrate_peers_online_status_within(
                    &peer_list,
                    Duration::from_secs(5),
                    Duration::ZERO,
                )
                .await;

            let failing_score = peer_list
                .get_peer(&failing_id)
                .expect("failing peer still listed")
                .reputation_score
                .get();
            let healthy_score = peer_list
                .get_peer(&healthy_id)
                .expect("healthy peer still listed")
                .reputation_score
                .get();

            assert_eq!(
                failing_score,
                PeerScore::INITIAL,
                "a failed probe must not charge the peer for a fault it may not own"
            );
            assert_eq!(
                healthy_score,
                PeerScore::INITIAL,
                "a healthy probe must not credit the peer either"
            );

            // The flags still move — the pass does its actual job.
            assert!(
                peer_list
                    .get_peer(&healthy_id)
                    .expect("healthy peer still listed")
                    .is_online,
                "a peer that answered must be marked online"
            );
            assert!(
                !peer_list
                    .get_peer(&failing_id)
                    .expect("failing peer still listed")
                    .is_online,
                "a peer that did not answer must be marked offline"
            );
        }

        /// Adds a peer served by `body`, and returns its id.
        fn peer_answering_with(
            peer_list: &PeerList,
            id_byte: u8,
            body: &str,
            is_online: bool,
        ) -> (IrysPeerId, MockHttpServer) {
            let server = MockHttpServer::new_with_response(200, body, "application/json");
            let addr = IrysAddress::from([id_byte; 20]);
            let peer_id = IrysPeerId::from(addr);
            peer_list.add_or_update_peer(
                PeerListItem {
                    peer_id,
                    mining_address: addr,
                    address: create_peer_address("127.0.0.1", server.port()),
                    reputation_score: PeerScore::new(PeerScore::INITIAL),
                    response_time: 0,
                    last_seen: 0,
                    is_online,
                    protocol_version: ProtocolVersion::V1,
                    ..Default::default()
                },
                true,
            );
            (peer_id, server)
        }

        /// A peer that answers "handshake first" is alive, so it keeps its online
        /// flag and stays enumerable — but it earns no credit while it is
        /// refusing to serve us.
        #[tokio::test]
        async fn hydrate_keeps_a_handshake_pending_peer_online_without_crediting_it() {
            let fixture = TestFixture::with_timeout(Duration::from_millis(200));
            let peer_list = PeerList::test_mock().expect("to create peer list mock");

            let body = serde_json::to_string(&GossipResponse::<bool>::Rejected(
                RejectionReason::HandshakeRequired(None),
            ))
            .unwrap();
            let (peer_id, _server) = peer_answering_with(&peer_list, 230, &body, false);

            fixture
                .client
                .hydrate_peers_online_status_within(
                    &peer_list,
                    Duration::from_secs(5),
                    Duration::ZERO,
                )
                .await;

            let peer = peer_list.get_peer(&peer_id).expect("peer still listed");
            assert!(peer.is_online, "a peer that answered is still reachable");
            assert_eq!(
                peer.reputation_score.get(),
                PeerScore::INITIAL,
                "a peer refusing our probe must not earn credit"
            );
        }

        /// Any other rejection means the peer will not serve us, so it is not
        /// online. Before the rejection match was made exhaustive these reasons
        /// fell through to the `HandshakeRequired` answer and marked the peer
        /// online — feeding it to block and chunk pull selection.
        #[tokio::test]
        async fn hydrate_marks_a_peer_rejecting_us_offline() {
            let fixture = TestFixture::with_timeout(Duration::from_millis(200));
            let peer_list = PeerList::test_mock().expect("to create peer list mock");

            let body = serde_json::to_string(&GossipResponse::<bool>::Rejected(
                RejectionReason::ChainIdMismatch,
            ))
            .unwrap();
            let (peer_id, _server) = peer_answering_with(&peer_list, 231, &body, true);

            fixture
                .client
                .hydrate_peers_online_status_within(
                    &peer_list,
                    Duration::from_secs(5),
                    Duration::ZERO,
                )
                .await;

            assert!(
                !peer_list
                    .get_peer(&peer_id)
                    .expect("peer still listed")
                    .is_online,
                "a peer on another chain must not be left online"
            );
        }

        /// The periodic sync check hydrates, then starts a sync task that would
        /// hydrate again immediately — two sweeps of the same peers seconds
        /// apart.
        #[tokio::test]
        async fn hydrate_skips_a_pass_that_follows_a_recent_one() {
            let fixture = TestFixture::with_timeout(Duration::from_millis(200));
            let peer_list = PeerList::test_mock().expect("to create peer list mock");

            // Answers every pass, unlike MockHttpServer which serves once and
            // would make the skip below indistinguishable from a dead server.
            let server = crate::tests::util::FakeGossipServer::new();
            let address = server.spawn();
            let addr = IrysAddress::from([240_u8; 20]);
            let peer_id = IrysPeerId::from(addr);
            peer_list.add_or_update_peer(
                PeerListItem {
                    peer_id,
                    mining_address: addr,
                    address: create_peer_address(&address.ip().to_string(), address.port()),
                    reputation_score: PeerScore::new(PeerScore::INITIAL),
                    response_time: 0,
                    last_seen: 0,
                    is_online: false,
                    // V1 hits /gossip/health, the route the fake server serves.
                    protocol_version: ProtocolVersion::V1,
                    ..Default::default()
                },
                true,
            );

            let sweep = |min_interval| {
                fixture.client.hydrate_peers_online_status_within(
                    &peer_list,
                    Duration::from_secs(5),
                    min_interval,
                )
            };

            sweep(Duration::ZERO).await;
            assert!(
                peer_list.get_peer(&peer_id).expect("listed").is_online,
                "pre-condition: the first pass resolves the peer"
            );

            // Force the peer offline; a pass that runs would flip it back.
            peer_list.set_is_online_by_peer_id(&peer_id, false);

            sweep(Duration::from_secs(30)).await;
            assert!(
                !peer_list.get_peer(&peer_id).expect("listed").is_online,
                "a pass inside the freshness window must not run"
            );

            // The control: the same sweep without the window does flip it back,
            // so the assertion above pinned the skip and not a dead server.
            sweep(Duration::ZERO).await;
            assert!(
                peer_list.get_peer(&peer_id).expect("listed").is_online,
                "the peer was still answering; only the freshness window held the pass back"
            );
        }

        /// Concurrent passes would sweep the same peers and fight over the
        /// cursor, so the second skips instead of queueing behind the first.
        #[tokio::test]
        async fn hydrate_skips_a_pass_while_another_is_in_flight() {
            // Long per-request timeout so the first pass is still in flight.
            let fixture = TestFixture::with_timeout(Duration::from_secs(11));
            let peer_list = PeerList::test_mock().expect("to create peer list mock");

            let (_, stalled_peer) = unreachable_peer(241, 9_200, true);
            peer_list.add_or_update_peer(stalled_peer, true);

            let first = fixture.client.hydrate_peers_online_status_within(
                &peer_list,
                Duration::from_millis(600),
                Duration::ZERO,
            );
            let second = async {
                // Let the first pass take the lock before this one tries.
                tokio::time::sleep(Duration::from_millis(100)).await;
                let start = Instant::now();
                fixture
                    .client
                    .hydrate_peers_online_status_within(
                        &peer_list,
                        Duration::from_millis(600),
                        Duration::ZERO,
                    )
                    .await;
                start.elapsed()
            };

            let (_, second_elapsed) = tokio::join!(first, second);

            assert!(
                second_elapsed < Duration::from_millis(100),
                "the second pass must return at once rather than run or queue, took {second_elapsed:?}"
            );
        }

        /// Consecutive budget-limited passes must reach peers the previous pass
        /// did not. The stalled head never resolves, so no score changes can
        /// reorder the list between the two passes: without the cursor the same
        /// head would be retried forever, leaving the tail on a stale online flag
        /// that block and chunk pull selection then acts on.
        #[tokio::test]
        async fn hydrate_passes_advance_past_peers_the_budget_cut_off() {
            const TEST_BUDGET: Duration = Duration::from_millis(300);
            const STALLED_PEERS: usize = HYDRATE_HEALTH_CHECK_CONCURRENCY;

            // One client for both passes: the cursor lives on it. The request
            // timeout is far above the budget so the stalled head is still in
            // flight when the budget fires.
            let fixture = TestFixture::with_timeout(Duration::from_secs(11));

            let peer_list = PeerList::test_mock().expect("to create peer list mock");

            // A full concurrency window of peers that accept a connection and
            // never answer, so every one of them is still in flight when the
            // budget fires. Bound listeners that are never accepted from: the
            // kernel completes the handshake into the backlog, so the probe
            // blocks on the response rather than on connect. Deliberately not
            // unroutable addresses — whether those hang or fail fast depends on
            // the host's routing, and one fast failure would pull an extra peer
            // into the window and shift the cursor.
            let mut stalled_listeners = Vec::with_capacity(STALLED_PEERS);
            for i in 0..STALLED_PEERS {
                let listener =
                    std::net::TcpListener::bind("127.0.0.1:0").expect("to bind a stalled listener");
                let address = listener.local_addr().expect("listener address");
                let addr = IrysAddress::from([(i + 1) as u8; 20]);
                peer_list.add_or_update_peer(
                    PeerListItem {
                        peer_id: IrysPeerId::from(addr),
                        mining_address: addr,
                        address: create_peer_address("127.0.0.1", address.port()),
                        // Above the tail's score, so the stalled peers are
                        // deterministically at the head of the pass.
                        reputation_score: PeerScore::new(PeerScore::INITIAL + 10),
                        response_time: 0,
                        last_seen: 0,
                        is_online: true,
                        protocol_version: ProtocolVersion::V1,
                        ..Default::default()
                    },
                    true,
                );
                stalled_listeners.push(listener);
            }

            // One healthy peer behind the stalled head, offline so that a
            // successful probe is visible. Served by `FakeGossipServer` rather
            // than `MockHttpServer`: the latter joins its accept thread on drop,
            // so a server this test never reaches would hang instead of failing.
            let tail_server = crate::tests::util::FakeGossipServer::new();
            let tail_address = tail_server.spawn();
            let tail_addr = IrysAddress::from([240_u8; 20]);
            let tail_id = IrysPeerId::from(tail_addr);
            peer_list.add_or_update_peer(
                PeerListItem {
                    peer_id: tail_id,
                    mining_address: tail_addr,
                    address: create_peer_address(
                        &tail_address.ip().to_string(),
                        tail_address.port(),
                    ),
                    reputation_score: PeerScore::new(PeerScore::INITIAL),
                    response_time: 0,
                    last_seen: 0,
                    is_online: false,
                    // V1, so the probe hits `/gossip/health` — the route the fake
                    // server serves.
                    protocol_version: ProtocolVersion::V1,
                    ..Default::default()
                },
                true,
            );

            // First pass: the stalled head fills the concurrency window and the
            // budget fires before any of it resolves, so the tail is never probed.
            fixture
                .client
                .hydrate_peers_online_status_within(&peer_list, TEST_BUDGET, Duration::ZERO)
                .await;
            assert!(
                !peer_list
                    .get_peer(&tail_id)
                    .expect("tail peer listed")
                    .is_online,
                "pre-condition: the first pass cannot reach the tail"
            );

            // Second pass: starts where the first stopped, so the tail resolves.
            fixture
                .client
                .hydrate_peers_online_status_within(&peer_list, TEST_BUDGET, Duration::ZERO)
                .await;
            assert!(
                peer_list
                    .get_peer(&tail_id)
                    .expect("tail peer listed")
                    .is_online,
                "the next pass must reach the peer the budget cut off"
            );
        }
    }

    mod concurrent_scoring_tests {
        use super::*;
        use irys_types::IrysAddress;
        use irys_types::{PeerAddress, PeerListItem, PeerScore, ProtocolVersion, RethPeerInfo};
        use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
        use std::sync::Arc;
        use tokio::task::JoinSet;

        #[tokio::test]
        async fn test_concurrent_score_updates() {
            let peer_list = Arc::new(PeerList::test_mock().expect("to create peer list mock"));
            let fixture = Arc::new(TestFixture::new());
            let mining_addr = IrysAddress::from([1_u8; 20]);
            let peer_id = IrysPeerId::from(mining_addr);
            let peer = PeerListItem {
                peer_id,
                mining_address: mining_addr,
                address: PeerAddress {
                    gossip: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 9000)),
                    api: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 9001)),
                    execution: RethPeerInfo::default(),
                },
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                last_seen: 0,
                is_online: true,
                protocol_version: ProtocolVersion::default(),
                ..Default::default()
            };
            peer_list.add_or_update_peer(peer, true);

            let mut join_set = JoinSet::new();

            for i in 0..20 {
                let peer_list_clone = peer_list.clone();
                let fixture_clone = fixture.clone();
                let peer_id_copy = peer_id;

                join_set.spawn(async move {
                    let response_time = if i % 3 == 0 {
                        Duration::from_millis(300)
                    } else if i % 3 == 1 {
                        Duration::from_millis(1500)
                    } else {
                        Duration::from_secs(3)
                    };

                    if i % 4 == 0 {
                        GossipClient::handle_data_retrieval_score::<()>(
                            &peer_list_clone,
                            &Err(GossipError::Network("test".to_string())),
                            &peer_id_copy,
                            response_time,
                            &fixture_clone.client.circuit_breaker,
                        );
                    } else {
                        GossipClient::handle_data_retrieval_score(
                            &peer_list_clone,
                            &Ok(GossipResponse::Accepted(())),
                            &peer_id_copy,
                            response_time,
                            &fixture_clone.client.circuit_breaker,
                        );
                    }
                });
            }

            while (join_set.join_next().await).is_some() {}

            let final_peer = peer_list.get_peer(&peer_id);
            assert!(final_peer.is_some());
            let final_score = final_peer.unwrap().reputation_score.get();
            // Score should be within valid bounds
            assert!(final_score <= PeerScore::MAX);
        }
    }

    mod protocol_version_tests {
        use super::*;

        #[tokio::test]
        async fn test_get_protocol_versions() {
            let server = MockHttpServer::new_with_response(200, "[1, 2]", "application/json");
            let fixture = TestFixture::new();
            let peer = create_peer_address("127.0.0.1", server.port());

            let versions = fixture
                .client
                .get_protocol_versions(peer)
                .await
                .expect("to get versions");
            assert_eq!(versions, vec![1, 2]);
        }

        /// v1 peers — older nodes whose `/protocol_version` endpoint
        /// returns the bare `u32` they understand instead of an array —
        /// must round-trip through the untagged-enum fallback. This is the
        /// exact regression the `ProtocolVersionsRepr` enum was added to
        /// fix; without this test, a future "simplification" back to
        /// `Vec<u32>` would silently break v1 peer discovery.
        #[tokio::test]
        async fn test_get_protocol_versions_accepts_single_u32() {
            let server = MockHttpServer::new_with_response(200, "1", "application/json");
            let fixture = TestFixture::new();
            let peer = create_peer_address("127.0.0.1", server.port());

            let versions = fixture
                .client
                .get_protocol_versions(peer)
                .await
                .expect("to accept the v1 single-u32 shape");
            assert_eq!(versions, vec![1]);
        }

        /// Sanity: the untagged fallback isn't *too* permissive. An object
        /// shape (e.g. `{"version": 1}`) is neither `Vec<u32>` nor `u32`,
        /// so it must error rather than silently produce an empty Vec or
        /// some other surprise.
        #[tokio::test]
        async fn test_get_protocol_versions_rejects_object_shape() {
            let server =
                MockHttpServer::new_with_response(200, r#"{"version": 1}"#, "application/json");
            let fixture = TestFixture::new();
            let peer = create_peer_address("127.0.0.1", server.port());

            let result = fixture.client.get_protocol_versions(peer).await;
            assert!(
                result.is_err(),
                "object-shaped response must be rejected, got {result:?}",
            );
        }
    }

    mod requested_block_header_tests {
        use super::*;
        use irys_testing_utils::{IrysBlockHeaderTestExt as _, new_mock_signed_header};
        use irys_types::{Base64, PeerScore, hash_sha256};

        fn header_with_hash(byte: u8) -> Arc<IrysBlockHeader> {
            let mut header = new_mock_signed_header();
            header.height = u64::from(byte);
            header.test_sign();
            Arc::new(header)
        }

        fn signed_v2_header() -> Arc<IrysBlockHeader> {
            let header = new_mock_signed_header();
            let mut header = match header {
                IrysBlockHeader::V1(inner) => IrysBlockHeader::V2(inner),
                IrysBlockHeader::V2(_) => unreachable!("the mock helper returns version 1"),
            };
            let chunk = vec![0xA5; 32];
            header.poa.ledger_id = Some(irys_types::DataLedger::Publish.into());
            header.poa.tx_path = Some(Base64(vec![1; 16]));
            header.poa.data_path = Some(Base64(vec![2; 16]));
            header.chunk_hash = H256::from(hash_sha256(&chunk));
            header.poa.chunk = Some(Base64(chunk));
            header.vdf_limiter_info.global_step_number = 1;
            header.vdf_limiter_info.steps = irys_types::H256List(vec![H256::zero()]);
            header.test_sign();
            Arc::new(header)
        }

        fn signed_v2_capacity_header() -> Arc<IrysBlockHeader> {
            let header = new_mock_signed_header();
            let mut header = match header {
                IrysBlockHeader::V1(inner) => IrysBlockHeader::V2(inner),
                IrysBlockHeader::V2(_) => unreachable!("the mock helper returns version 1"),
            };
            header.poa.ledger_id = None;
            header.poa.tx_path = None;
            header.poa.data_path = None;
            header.poa.chunk = None;
            header.vdf_limiter_info.global_step_number = 1;
            header.vdf_limiter_info.steps = irys_types::H256List(vec![H256::zero()]);
            header.test_sign();
            Arc::new(header)
        }

        fn changed_chunk(header: &IrysBlockHeader) -> Arc<IrysBlockHeader> {
            let mut changed = header.clone();
            changed.poa.chunk = Some(Base64(vec![0x5A; 32]));
            assert!(
                changed.is_signature_valid(irys_types::ConsensusConfig::testing().chain_id),
                "the signature stays valid"
            );
            assert!(
                !changed.is_signature_and_poa_chunk_valid(&irys_types::ConsensusConfig::testing())
            );
            Arc::new(changed)
        }

        fn test_client() -> GossipClient {
            GossipClient::new(
                Duration::from_secs(5),
                IrysAddress::from([1_u8; 20]),
                IrysPeerId::from([2_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            )
        }

        #[tokio::test]
        async fn client_clones_share_the_consensus_config() {
            let client = test_client();
            let cloned = client.clone();
            assert!(Arc::ptr_eq(&client.consensus, &cloned.consensus));
        }

        #[tokio::test]
        async fn header_with_requested_hash_is_returned() {
            let header = header_with_hash(1);
            let result = test_client().requested_block_header(
                header.block_hash,
                GossipDataV2::BlockHeader(Arc::clone(&header)),
            );
            assert_eq!(result.expect("hash matches"), header);
        }

        #[tokio::test]
        async fn header_with_other_hash_is_rejected() {
            let requested = header_with_hash(1);
            let result = test_client().requested_block_header(
                requested.block_hash,
                GossipDataV2::BlockHeader(header_with_hash(2)),
            );
            assert!(
                matches!(result, Err(PeerNetworkError::UnexpectedData(_))),
                "{result:?}"
            );
        }

        #[test]
        fn peer_check_rejects_other_hash_and_accepts_requested() {
            let header = header_with_hash(1);
            assert!(
                GossipClient::ensure_requested_block_header(header.block_hash, &header).is_ok()
            );
            assert!(matches!(
                GossipClient::ensure_requested_block_header(
                    header_with_hash(2).block_hash,
                    &header
                ),
                Err(PeerNetworkError::UnexpectedData(_))
            ));
        }

        #[tokio::test]
        async fn single_peer_pull_of_other_header_lowers_the_peer_score() {
            use crate::tests::util::{FakeGossipServer, peer_list_item};

            let server = FakeGossipServer::new();
            let requested = header_with_hash(1);
            server.set_on_pull_data_request(|_| {
                GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(header_with_hash(2))))
            });
            let peer = peer_list_item(0x71, server.spawn(), true, PeerScore::INITIAL);
            let peer_list = PeerList::test_mock().expect("peer list");
            peer_list.add_or_update_peer(peer.clone(), true);
            let client = test_client();

            let result = client
                .pull_block_header_from_peer(
                    requested.block_hash,
                    &(peer.peer_id, peer.clone()),
                    &peer_list,
                )
                .await;

            assert!(
                matches!(result, Err(PeerNetworkError::UnexpectedData(_))),
                "{result:?}"
            );
            assert!(
                peer_list
                    .get_peer(&peer.peer_id)
                    .expect("peer in the list")
                    .reputation_score
                    .get()
                    < PeerScore::INITIAL,
                "a peer that sends another header is scored down"
            );
        }

        #[tokio::test]
        async fn single_peer_pull_rejects_a_changed_v2_poa_chunk() {
            use crate::tests::util::{FakeGossipServer, peer_list_item};

            let honest = signed_v2_header();
            let changed = changed_chunk(&honest);
            let server = FakeGossipServer::new();
            server.set_on_pull_data_request(move |_| {
                GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&changed))))
            });
            let peer = peer_list_item(0x72, server.spawn(), true, PeerScore::INITIAL);
            let peer_list = PeerList::test_mock().expect("peer list");
            peer_list.add_or_update_peer(peer.clone(), true);

            let result = test_client()
                .pull_block_header_from_peer(
                    honest.block_hash,
                    &(peer.peer_id, peer.clone()),
                    &peer_list,
                )
                .await;

            let err = result.expect_err("the changed PoA chunk must be rejected");
            assert!(
                err.to_string()
                    .contains("Invalid block signature or PoA chunk"),
                "{err}"
            );
            assert!(
                peer_list
                    .get_peer(&peer.peer_id)
                    .expect("peer in the list")
                    .reputation_score
                    .get()
                    < PeerScore::INITIAL,
                "the peer that changed the chunk is scored down"
            );
        }

        #[tokio::test]
        async fn single_peer_pull_accepts_a_version_2_capacity_header() {
            use crate::tests::util::{FakeGossipServer, peer_list_item};

            let header = signed_v2_capacity_header();
            let served = Arc::clone(&header);
            let server = FakeGossipServer::new();
            server.set_on_pull_data_request(move |_| {
                GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&served))))
            });
            let peer = peer_list_item(0x74, server.spawn(), true, PeerScore::INITIAL);
            let peer_list = PeerList::test_mock().expect("peer list");
            peer_list.add_or_update_peer(peer.clone(), true);

            let result = test_client()
                .pull_block_header_from_peer(header.block_hash, &(peer.peer_id, peer), &peer_list)
                .await;

            let (_peer_id, got) =
                result.expect("a chunk-less version 2 capacity header is accepted");
            assert!(got.poa.chunk.is_none());
            assert_eq!(got.block_hash, header.block_hash);
        }

        #[tokio::test]
        async fn single_peer_pull_rejects_a_version_2_capacity_chunk() {
            use crate::tests::util::{FakeGossipServer, peer_list_item};

            let mut header = (*signed_v2_capacity_header()).clone();
            header.poa.chunk = Some(Base64(vec![0xA5; 32]));
            let requested = header.block_hash;
            let served = Arc::new(header);
            let server = FakeGossipServer::new();
            server.set_on_pull_data_request(move |_| {
                GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&served))))
            });
            let peer = peer_list_item(0x75, server.spawn(), true, PeerScore::INITIAL);
            let peer_list = PeerList::test_mock().expect("peer list");
            peer_list.add_or_update_peer(peer.clone(), true);

            let result = test_client()
                .pull_block_header_from_peer(requested, &(peer.peer_id, peer.clone()), &peer_list)
                .await;

            let err = result.expect_err("a carried capacity chunk must be rejected");
            assert!(err.to_string().contains("must not carry a chunk"), "{err}");
            assert!(
                peer_list
                    .get_peer(&peer.peer_id)
                    .expect("peer in the list")
                    .reputation_score
                    .get()
                    < PeerScore::INITIAL
            );
        }

        #[tokio::test(flavor = "multi_thread")]
        async fn network_pull_uses_an_honest_v2_header_after_a_changed_chunk() {
            use crate::tests::util::{FakeGossipServer, peer_list_item};

            let honest = signed_v2_header();
            let changed = changed_chunk(&honest);

            let bad_server = FakeGossipServer::new();
            bad_server.set_on_pull_data_request(move |_| {
                GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&changed))))
            });
            let bad_peer = peer_list_item(0x73, bad_server.spawn(), true, PeerScore::INITIAL);
            let peer_list = PeerList::test_mock().expect("peer list");
            peer_list.add_or_update_peer(bad_peer.clone(), true);

            let (bad_penalized_tx, bad_penalized_rx) = std::sync::mpsc::sync_channel(1);
            let observed_peer_list = peer_list.clone();
            let bad_peer_id = bad_peer.peer_id;
            tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        let score = observed_peer_list
                            .get_peer(&bad_peer_id)
                            .expect("bad peer in the list")
                            .reputation_score
                            .get();
                        if score < PeerScore::INITIAL {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                })
                .await
                .expect("the changed chunk is penalized");
                bad_penalized_tx
                    .send(())
                    .expect("the honest server waits for the penalty");
            });

            let served = Arc::clone(&honest);
            let bad_penalized_rx = Arc::new(std::sync::Mutex::new(bad_penalized_rx));
            let honest_server = FakeGossipServer::new();
            honest_server.set_on_pull_data_request(move |_| {
                bad_penalized_rx
                    .lock()
                    .expect("bad-penalty channel lock")
                    .recv()
                    .expect("the changed chunk is handled first");
                GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&served))))
            });
            let honest_peer = peer_list_item(0x74, honest_server.spawn(), true, PeerScore::INITIAL);

            peer_list.add_or_update_peer(honest_peer.clone(), true);

            let (source, pulled) = test_client()
                .pull_block_header_from_network(honest.block_hash, false, &peer_list)
                .await
                .expect("the honest peer supplies the requested header");

            assert_eq!(source, honest_peer.peer_id);
            assert_eq!(pulled, honest);
            assert!(
                peer_list
                    .get_peer(&bad_peer.peer_id)
                    .expect("bad peer in the list")
                    .reputation_score
                    .get()
                    < PeerScore::INITIAL,
                "only the peer that changed the chunk is penalised"
            );
            assert!(
                peer_list
                    .get_peer(&honest_peer.peer_id)
                    .expect("honest peer in the list")
                    .reputation_score
                    .get()
                    >= PeerScore::INITIAL,
                "the honest peer is not penalised"
            );
        }
    }

    mod requested_transaction_tests {
        use super::*;
        use crate::tests::util::{FakeGossipServer, peer_list_item};
        use irys_testing_utils::IrysBlockHeaderTestExt as _;
        use irys_types::irys::IrysSigner;
        use irys_types::{ConsensusConfig, DataTransactionHeader, H256List, PeerScore};

        fn signed_data_transaction(anchor: H256) -> DataTransactionHeader {
            let config = ConsensusConfig::testing();
            let signer = IrysSigner::random_signer(&config);
            let mut transaction = DataTransactionHeader::new(&config);
            transaction.anchor = anchor;
            transaction.sign(&signer).expect("sign data transaction")
        }

        fn test_client() -> GossipClient {
            GossipClient::new(
                Duration::from_secs(5),
                IrysAddress::from([1_u8; 20]),
                IrysPeerId::from([2_u8; 20]),
                &irys_types::ConsensusConfig::testing(),
                tokio::runtime::Handle::current(),
                irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
            )
        }

        #[tokio::test]
        async fn transaction_with_other_id_is_rejected_and_lowers_peer_score() {
            let requested = signed_data_transaction(H256::repeat_byte(1));
            let returned = signed_data_transaction(H256::repeat_byte(2));
            let server = FakeGossipServer::new();
            server.set_on_pull_data_request(move |_| {
                GossipResponse::Accepted(Some(GossipDataV2::Transaction(returned.clone())))
            });
            let peer = peer_list_item(0x72, server.spawn(), true, PeerScore::INITIAL);
            let peer_list = PeerList::test_mock().expect("peer list");
            peer_list.add_or_update_peer(peer.clone(), true);

            let result = test_client()
                .pull_transaction_from_peer(requested.id, &(peer.peer_id, peer.clone()), &peer_list)
                .await;

            assert!(
                matches!(result, Err(PeerNetworkError::UnexpectedData(_))),
                "{result:?}"
            );
            assert!(
                peer_list
                    .get_peer(&peer.peer_id)
                    .expect("peer in the list")
                    .reputation_score
                    .get()
                    < PeerScore::INITIAL,
                "a peer that sends another transaction is scored down"
            );
        }

        #[tokio::test]
        async fn valid_transaction_is_accepted_and_invalid_signature_is_rejected() {
            let valid = signed_data_transaction(H256::repeat_byte(3));
            let mut invalid = signed_data_transaction(H256::repeat_byte(4));
            invalid.anchor = H256::repeat_byte(5);
            let valid_id = valid.id;
            let invalid_id = invalid.id;
            let server = FakeGossipServer::new();
            server.set_on_pull_data_request(move |request| {
                let transaction = match request {
                    GossipDataRequestV2::Transaction(id) if id == valid_id => valid.clone(),
                    GossipDataRequestV2::Transaction(id) if id == invalid_id => invalid.clone(),
                    other => panic!("unexpected request: {other:?}"),
                };
                GossipResponse::Accepted(Some(GossipDataV2::Transaction(transaction)))
            });
            let peer = peer_list_item(0x73, server.spawn(), true, PeerScore::INITIAL);
            let peer_list = PeerList::test_mock().expect("peer list");
            peer_list.add_or_update_peer(peer.clone(), true);
            let client = test_client();

            let valid_result = client
                .pull_transaction_from_peer(valid_id, &(peer.peer_id, peer.clone()), &peer_list)
                .await;
            assert!(valid_result.is_ok(), "{valid_result:?}");

            let invalid_result = client
                .pull_transaction_from_peer(invalid_id, &(peer.peer_id, peer), &peer_list)
                .await;
            assert!(
                matches!(invalid_result, Err(PeerNetworkError::UnexpectedData(_))),
                "{invalid_result:?}"
            );
        }

        #[tokio::test]
        async fn v1_body_pull_stops_after_first_transaction_with_other_id() {
            let first = signed_data_transaction(H256::repeat_byte(6));
            let second = signed_data_transaction(H256::repeat_byte(7));
            let returned = signed_data_transaction(H256::repeat_byte(8));
            let mut header = irys_testing_utils::new_mock_signed_header();
            header.data_ledgers[0].tx_ids = H256List(vec![first.id, second.id]);
            header.test_sign();
            let header = Arc::new(header);

            let pulls = Arc::new(AtomicUsize::new(0));
            let pull_count = Arc::clone(&pulls);
            let server = FakeGossipServer::new();
            server.set_on_pull_data_request(move |_| {
                pull_count.fetch_add(1, Ordering::SeqCst);
                GossipResponse::Accepted(Some(GossipDataV2::Transaction(returned.clone())))
            });
            let mut peer = peer_list_item(0x74, server.spawn(), true, PeerScore::INITIAL);
            peer.protocol_version = ProtocolVersion::V1;
            let peer_list = PeerList::test_mock().expect("peer list");
            peer_list.add_or_update_peer(peer.clone(), true);

            let result = test_client()
                .pull_block_body_from_peer(&header, &(peer.peer_id, peer), &peer_list)
                .await;

            assert!(result.is_err(), "{result:?}");
            assert_eq!(
                pulls.load(Ordering::SeqCst),
                1,
                "the first wrong transaction must stop the body pull"
            );
        }
    }

    mod requested_execution_payload_tests {
        use super::*;
        use reth::primitives::Header;

        fn block_with_number(number: u64) -> Block {
            Block {
                header: Header {
                    number,
                    ..Default::default()
                },
                body: Default::default(),
            }
        }

        #[test]
        fn payload_with_requested_hash_is_returned() {
            let block = block_with_number(1);
            let result = GossipClient::requested_execution_payload(
                block.hash_slow(),
                GossipDataV2::ExecutionPayload(block.clone()),
            );
            assert_eq!(result.expect("hash matches"), block);
        }

        #[test]
        fn payload_with_other_hash_is_rejected() {
            let requested = block_with_number(1).hash_slow();
            let result = GossipClient::requested_execution_payload(
                requested,
                GossipDataV2::ExecutionPayload(block_with_number(2)),
            );
            assert!(
                matches!(result, Err(PeerNetworkError::UnexpectedData(_))),
                "{result:?}"
            );
        }
    }

    mod handle_peer_pull_response_tests {
        use super::*;
        use crate::types::HandshakeRequirementReason;
        use irys_types::PeerScore;

        fn test_peer() -> (IrysPeerId, PeerListItem) {
            let peer_id = IrysPeerId::from([2_u8; 20]);
            let item = PeerListItem {
                peer_id,
                mining_address: IrysAddress::from([2_u8; 20]),
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                address: create_peer_address("127.0.0.1", 9999),
                last_seen: 0,
                is_online: true,
                protocol_version: ProtocolVersion::V2,
                ..Default::default()
            };
            (peer_id, item)
        }

        fn identity_block(data: GossipDataV2) -> Result<Arc<IrysBlockHeader>, PeerNetworkError> {
            match data {
                GossipDataV2::BlockHeader(h) => Ok(h),
                _ => Err(PeerNetworkError::UnexpectedData(
                    "expected block header".into(),
                )),
            }
        }

        #[tokio::test]
        async fn accepted_some_returns_ok() {
            let peer = test_peer();
            let peer_list = PeerList::test_mock().unwrap();
            let header = Arc::new(IrysBlockHeader::default());
            let result: GossipResult<GossipResponse<Option<GossipDataV2>>> = Ok(
                GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(header.clone()))),
            );

            let outcome = GossipClient::handle_peer_pull_response(
                result,
                &GossipDataRequestV2::BlockHeader(H256::zero()),
                &peer,
                &peer_list,
                identity_block,
                0,
            )
            .await;

            match outcome {
                PeerPullOutcome::Ok((id, _block)) => assert_eq!(id, peer.0),
                other => panic!("expected Ok, got {:?}", other),
            }
        }

        #[tokio::test]
        async fn accepted_none_returns_err() {
            let peer = test_peer();
            let peer_list = PeerList::test_mock().unwrap();
            let result = Ok(GossipResponse::Accepted(None));

            let outcome = GossipClient::handle_peer_pull_response(
                result,
                &GossipDataRequestV2::BlockHeader(H256::zero()),
                &peer,
                &peer_list,
                identity_block,
                0,
            )
            .await;

            assert!(matches!(outcome, PeerPullOutcome::Err(_)));
        }

        #[tokio::test(start_paused = true)]
        async fn handshake_required_on_first_attempt_returns_retry() {
            let peer = test_peer();
            let peer_list = PeerList::test_mock().unwrap();
            let result = Ok(GossipResponse::Rejected(
                RejectionReason::HandshakeRequired(Some(
                    HandshakeRequirementReason::RequestOriginIsNotInThePeerList,
                )),
            ));

            let outcome = GossipClient::handle_peer_pull_response(
                result,
                &GossipDataRequestV2::BlockHeader(H256::zero()),
                &peer,
                &peer_list,
                identity_block,
                0,
            )
            .await;

            assert!(matches!(outcome, PeerPullOutcome::RetryAfterHandshake));
        }

        #[tokio::test]
        async fn handshake_required_on_second_attempt_returns_err() {
            let peer = test_peer();
            let peer_list = PeerList::test_mock().unwrap();
            let result = Ok(GossipResponse::Rejected(
                RejectionReason::HandshakeRequired(Some(
                    HandshakeRequirementReason::RequestOriginIsNotInThePeerList,
                )),
            ));

            let outcome = GossipClient::handle_peer_pull_response(
                result,
                &GossipDataRequestV2::BlockHeader(H256::zero()),
                &peer,
                &peer_list,
                identity_block,
                1,
            )
            .await;

            assert!(matches!(outcome, PeerPullOutcome::Err(_)));
        }

        /// GossipDisabled is a reply. The pull fails, and the peer stays
        /// online: a peer that answered is reachable.
        #[tokio::test]
        async fn gossip_disabled_keeps_peer_online() {
            let peer = test_peer();
            let peer_list = PeerList::test_mock().unwrap();
            // Add the peer so set_is_online_by_peer_id can find it
            peer_list.add_or_update_peer(peer.1.clone(), true);
            let result = Ok(GossipResponse::Rejected(RejectionReason::GossipDisabled));

            let outcome = GossipClient::handle_peer_pull_response(
                result,
                &GossipDataRequestV2::BlockHeader(H256::zero()),
                &peer,
                &peer_list,
                identity_block,
                0,
            )
            .await;

            assert!(matches!(outcome, PeerPullOutcome::Err(_)));
            let item = peer_list
                .peer_by_id(&peer.0)
                .expect("the peer stays in the list");
            assert!(
                item.is_online,
                "GossipDisabled must not mark a reachable peer offline"
            );
        }

        #[tokio::test]
        async fn gossip_error_returns_err() {
            let peer = test_peer();
            let peer_list = PeerList::test_mock().unwrap();
            let result = Err(GossipError::Network("connection reset".into()));

            let outcome = GossipClient::handle_peer_pull_response(
                result,
                &GossipDataRequestV2::BlockHeader(H256::zero()),
                &peer,
                &peer_list,
                identity_block,
                0,
            )
            .await;

            assert!(matches!(outcome, PeerPullOutcome::Err(_)));
        }
    }

    mod pull_with_handshake_retry_tests {
        use super::*;
        use crate::types::HandshakeRequirementReason;
        use irys_types::PeerScore;
        use std::sync::atomic::{AtomicU32, Ordering};

        fn test_peer() -> (IrysPeerId, PeerListItem) {
            let peer_id = IrysPeerId::from([3_u8; 20]);
            let item = PeerListItem {
                peer_id,
                mining_address: IrysAddress::from([3_u8; 20]),
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                address: create_peer_address("127.0.0.1", 9998),
                last_seen: 0,
                is_online: true,
                protocol_version: ProtocolVersion::V2,
                ..Default::default()
            };
            (peer_id, item)
        }

        fn identity_block(data: GossipDataV2) -> Result<Arc<IrysBlockHeader>, PeerNetworkError> {
            match data {
                GossipDataV2::BlockHeader(h) => Ok(h),
                _ => Err(PeerNetworkError::UnexpectedData(
                    "expected block header".into(),
                )),
            }
        }

        #[tokio::test]
        async fn immediate_success() {
            let fixture = TestFixture::new();
            let peer = test_peer();
            let peer_list = PeerList::test_mock().unwrap();
            let header = Arc::new(IrysBlockHeader::default());
            let header_clone = header.clone();

            let result =
                fixture
                    .client
                    .pull_with_handshake_retry(
                        GossipDataRequestV2::BlockHeader(H256::zero()),
                        &peer,
                        &peer_list,
                        identity_block,
                        || {
                            let h = header_clone.clone();
                            async move {
                                Ok(GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(h))))
                            }
                        },
                    )
                    .await;

            assert!(result.is_ok());
            let (peer_id, _block) = result.unwrap();
            assert_eq!(peer_id, peer.0);
        }

        #[tokio::test(start_paused = true)]
        async fn handshake_required_then_success_on_retry() {
            let fixture = TestFixture::new();
            let peer = test_peer();
            let peer_list = PeerList::test_mock().unwrap();
            let header = Arc::new(IrysBlockHeader::default());
            let header_clone = header.clone();
            let call_count = Arc::new(AtomicU32::new(0));
            let call_count_clone = call_count.clone();

            let result = fixture
                .client
                .pull_with_handshake_retry(
                    GossipDataRequestV2::BlockHeader(H256::zero()),
                    &peer,
                    &peer_list,
                    identity_block,
                    move || {
                        let attempt = call_count_clone.fetch_add(1, Ordering::SeqCst);
                        let h = header_clone.clone();
                        async move {
                            if attempt == 0 {
                                Ok(GossipResponse::Rejected(
                                    RejectionReason::HandshakeRequired(Some(
                                        HandshakeRequirementReason::RequestOriginIsNotInThePeerList,
                                    )),
                                ))
                            } else {
                                Ok(GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(h))))
                            }
                        }
                    },
                )
                .await;

            assert!(result.is_ok());
            assert_eq!(call_count.load(Ordering::SeqCst), 2);
        }

        #[tokio::test(start_paused = true)]
        async fn handshake_required_both_attempts_returns_err() {
            let fixture = TestFixture::new();
            let peer = test_peer();
            let peer_list = PeerList::test_mock().unwrap();

            let result = fixture
                .client
                .pull_with_handshake_retry(
                    GossipDataRequestV2::BlockHeader(H256::zero()),
                    &peer,
                    &peer_list,
                    identity_block,
                    || async {
                        Ok(GossipResponse::Rejected(
                            RejectionReason::HandshakeRequired(Some(
                                HandshakeRequirementReason::RequestOriginIsNotInThePeerList,
                            )),
                        ))
                    },
                )
                .await;

            assert!(result.is_err());
        }

        #[tokio::test]
        async fn persistent_error_returns_err() {
            let fixture = TestFixture::new();
            let peer = test_peer();
            let peer_list = PeerList::test_mock().unwrap();

            let result = fixture
                .client
                .pull_with_handshake_retry(
                    GossipDataRequestV2::BlockHeader(H256::zero()),
                    &peer,
                    &peer_list,
                    identity_block,
                    || async { Err(GossipError::Network("connection refused".into())) },
                )
                .await;

            assert!(result.is_err());
        }
    }

    #[test]
    fn gossip_request_v2_ref_envelope_matches_v2_owned() {
        let peer_id = IrysPeerId::random();
        let miner_address = IrysAddress::from([0xAB; 20]);
        let data = 42_u64;

        let borrowed = GossipRequestV2Ref {
            peer_id,
            miner_address,
            data: &data,
        };
        let owned = wire_types::GossipRequestV2 {
            peer_id,
            miner_address,
            data,
        };

        assert_eq!(
            serde_json::to_value(&borrowed).unwrap(),
            serde_json::to_value(&owned).unwrap(),
        );
    }
}
