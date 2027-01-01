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
    GossipCacheKey, H256, HandshakeRequestV2, IrysAddress, IrysBlockHeader, IrysPeerId,
    IrysTransactionCommon as _, IrysTransactionResponse, NodeInfo, PeerAddress, PeerListItem,
    PeerNetworkError, PeerResponse, ProtocolVersion, SealedBlock, UnpackedChunk,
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

/// Builds the V2 base gossip URL for a peer address (`http://<addr>/gossip/v2`).
fn gossip_base_url(addr: &SocketAddr) -> String {
    format!("http://{addr}/gossip/v2")
}

fn gossip_url(addr: &SocketAddr, route: GossipRoutes) -> String {
    match route {
        // `/gossip/protocol_version` is the version-agnostic discovery route.
        GossipRoutes::ProtocolVersion => format!("http://{addr}/gossip{route}"),
        GossipRoutes::Transaction
        | GossipRoutes::CommitmentTx
        | GossipRoutes::Chunk
        | GossipRoutes::ChunkAnnounce
        | GossipRoutes::ChunkFetch
        | GossipRoutes::Block
        | GossipRoutes::BlockBody
        | GossipRoutes::IngressProof
        | GossipRoutes::ExecutionPayload
        | GossipRoutes::GetData
        | GossipRoutes::PullData
        | GossipRoutes::Handshake
        | GossipRoutes::Health
        | GossipRoutes::StakeAndPledgeWhitelist
        | GossipRoutes::Info
        | GossipRoutes::PeerList
        | GossipRoutes::BlockIndex => format!("{}{}", gossip_base_url(addr), route),
    }
}

pub(crate) fn rejection_detail(reason: &RejectionReason, context_suffix: &str) -> String {
    match reason {
        RejectionReason::HandshakeRequired(_) => "requires a handshake".to_string(),
        RejectionReason::GossipDisabled => "has gossip disabled".to_string(),
        RejectionReason::InvalidData => "reported invalid data".to_string(),
        RejectionReason::RateLimited => format!("rate limited the request{context_suffix}"),
        RejectionReason::UnableToVerifyOrigin => {
            format!("unable to verify our origin{context_suffix}")
        }
        RejectionReason::InvalidCredentials
        | RejectionReason::ProtocolMismatch
        | RejectionReason::ChainIdMismatch => format!("rejected with {reason:?}"),
        RejectionReason::UnsupportedProtocolVersion(version) => {
            format!("doesn't support protocol version {version:?}")
        }
        RejectionReason::UnsupportedFeature => "doesn't support the requested feature".to_string(),
    }
}

fn map_handshake_rejection(
    peer: SocketAddr,
    reason: RejectionReason,
) -> Result<PeerResponse, GossipClientError> {
    match reason {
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
                message: Some("Chain ID mismatch — peer is on a different network".to_string()),
                retry_after: None,
            },
        )),
        // Backpressure, not a fault: the peer is up and asking us to
        // come back later, so the caller backs off and retries rather
        // than recording an unexplained request failure.
        RejectionReason::RateLimited => Err(GossipClientError::RateLimited(peer.to_string())),
        RejectionReason::HandshakeRequired(_)
        | RejectionReason::GossipDisabled
        | RejectionReason::InvalidData
        | RejectionReason::UnableToVerifyOrigin
        | RejectionReason::UnsupportedProtocolVersion(_)
        | RejectionReason::UnsupportedFeature => Err(GossipClientError::GetRequest(
            peer.to_string(),
            format!("Unexpected rejection reason: {:?}", reason),
        )),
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
    let GossipError::PeerNetwork(inner) = err else {
        return gossip_error_type(err);
    };
    match inner {
        PeerNetworkError::NoPeersAvailable => "no_peers_available",
        PeerNetworkError::FailedToRequestData(_) => "failed_to_request_data",
        PeerNetworkError::UnexpectedData(_) => "unexpected_data",
        PeerNetworkError::InvalidBlockBody { .. } => "invalid_block_body",
        PeerNetworkError::Database(_)
        | PeerNetworkError::InternalSendError(_)
        | PeerNetworkError::OtherInternalError(_) => "peer_network_other",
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

/// `error` followed by each `source()` in its chain, joined by `": "`.
///
/// reqwest 0.12 leaves the cause out of `Display` (for example "connection
/// refused" under "error sending request"), so a bare `to_string()` would
/// drop it from logs and peer errors.
fn reqwest_error_chain(error: &reqwest::Error) -> String {
    let mut message = error.to_string();
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        message.push_str(": ");
        message.push_str(&cause.to_string());
        source = cause.source();
    }
    message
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
            let next = response
                .chunk()
                .await
                .map_err(|err| reqwest_error_chain(&err))?;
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

    async fn read_capped_json<T: serde::de::DeserializeOwned>(
        &self,
        peer: SocketAddr,
        response: reqwest::Response,
    ) -> Result<T, GossipClientError> {
        let bytes = self
            .read_capped_bytes(response)
            .await
            .map_err(|error| GossipClientError::GetJsonResponsePayload(peer.to_string(), error))?;
        serde_json::from_slice(&bytes).map_err(|error| {
            GossipClientError::GetJsonResponsePayload(peer.to_string(), error.to_string())
        })
    }

    async fn send_client_request<T: serde::de::DeserializeOwned>(
        &self,
        peer: SocketAddr,
        request: reqwest::RequestBuilder,
    ) -> Result<T, GossipClientError> {
        let response = request
            .headers(traced_headers())
            .send()
            .await
            .map_err(|error| {
                GossipClientError::GetRequest(peer.to_string(), reqwest_error_chain(&error))
            })?;

        if !response.status().is_success() {
            return Err(GossipClientError::GetRequest(
                peer.to_string(),
                response.status().to_string(),
            ));
        }

        self.read_capped_json(peer, response).await
    }

    fn unwrap_accepted_gossip_response<T>(
        peer: SocketAddr,
        response: GossipResponse<T>,
    ) -> Result<T, GossipClientError> {
        match response {
            GossipResponse::Accepted(value) => Ok(value),
            GossipResponse::Rejected(reason) => Err(GossipClientError::GetRequest(
                peer.to_string(),
                format!("Request rejected: {:?}", reason),
            )),
        }
    }

    /// Retry a push/announce operation with exponential backoff while the peer
    /// is rate-limiting.
    async fn retry_while_rate_limited<T, F, Fut>(
        &self,
        mut op: F,
        is_rate_limited: impl Fn(&T) -> bool,
    ) -> T
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let mut attempt = 0_u32;
        loop {
            let result = op().await;
            if !is_rate_limited(&result) || attempt == PUSH_BACKPRESSURE_RETRIES {
                return result;
            }
            let shift = 1_u32.checked_shl(attempt).unwrap_or(u32::MAX);
            tokio::time::sleep(self.push_backpressure_backoff.saturating_mul(shift)).await;
            attempt = attempt.saturating_add(1);
        }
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

        let res = self
            .send_data_internal(
                &peer.1.address.gossip,
                GossipRoutes::GetData,
                &requested_data,
            )
            .await;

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

    /// The pull itself. The caller has already admitted the peer, so this
    /// must not take another trial for the same request.
    async fn fetch_primitive_and_score(
        &self,
        peer: &(IrysPeerId, PeerListItem),
        requested_data: GossipDataRequestV2,
        peer_list: &PeerList,
    ) -> GossipResult<GossipResponse<Option<GossipDataV2>>> {
        let start_time = std::time::Instant::now();

        let res: GossipResult<GossipResponse<Option<GossipDataV2>>> = self
            .send_data_internal(
                &peer.1.address.gossip,
                GossipRoutes::PullData,
                &requested_data,
            )
            .await;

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
        peer_list: &PeerList,
        probe: bool,
    ) -> GossipResult<GossipResponse<Option<GossipDataV2>>> {
        self.admit_pull(&peer.0, probe)?;
        self.fetch_primitive_and_score(peer, requested_data, peer_list)
            .await
    }

    pub async fn get_info(&self, peer: PeerAddress) -> Result<NodeInfo, GossipClientError> {
        let url = gossip_url(&peer.gossip, GossipRoutes::Info);
        let response: GossipResponse<wire_types::NodeInfoV2> = self
            .send_client_request(peer.gossip, self.internal_client().get(&url))
            .await?;
        Self::unwrap_accepted_gossip_response(peer.gossip, response).map(Into::into)
    }

    pub async fn get_peer_list(
        &self,
        peer: SocketAddr,
    ) -> Result<Vec<PeerAddress>, GossipClientError> {
        let url = gossip_url(&peer, GossipRoutes::PeerList);
        let response: GossipResponse<Vec<wire_types::PeerAddress>> = self
            .send_client_request(peer, self.internal_client().get(&url))
            .await?;
        Self::unwrap_accepted_gossip_response(peer, response)
            .map(|peers| peers.into_iter().map(Into::into).collect())
    }

    pub async fn post_handshake_v2(
        &self,
        peer: SocketAddr,
        version: HandshakeRequestV2,
    ) -> Result<PeerResponse, GossipClientError> {
        // V2 uses /v2/handshake endpoint
        let url = gossip_url(&peer, GossipRoutes::Handshake);
        debug!("Posting V2 handshake to {}: {:?}", url, version);
        let wire_version: wire_types::HandshakeRequestV2 = version.into();
        let response: GossipResponse<wire_types::HandshakeResponseV2> = self
            .send_client_request(peer, self.internal_client().post(&url).json(&wire_version))
            .await?;

        match response {
            GossipResponse::Accepted(response) => Ok(PeerResponse::Accepted(response.into())),
            GossipResponse::Rejected(reason) => map_handshake_rejection(peer, reason),
        }
    }

    pub async fn get_block_index(
        &self,
        peer: PeerAddress,
        query: BlockIndexQuery,
    ) -> Result<Vec<BlockIndexItem>, GossipClientError> {
        let url = gossip_url(&peer.gossip, GossipRoutes::BlockIndex);
        let response: GossipResponse<Vec<wire_types::BlockIndexItemV2>> = self
            .send_client_request(peer.gossip, self.internal_client().get(&url).query(&query))
            .await?;
        let wire_items = Self::unwrap_accepted_gossip_response(peer.gossip, response)?;
        wire_items
            .into_iter()
            .map(|item| {
                item.try_into()
                    .map_err(|e: wire_types::BlockIndexItemV2ConversionError| {
                        GossipClientError::GetRequest(peer.gossip.to_string(), e.to_string())
                    })
            })
            .collect()
    }

    pub async fn get_protocol_versions(
        &self,
        peer: PeerAddress,
    ) -> Result<Vec<u32>, GossipClientError> {
        let url = gossip_url(&peer.gossip, GossipRoutes::ProtocolVersion);
        let versions: Vec<u32> = self
            .send_client_request(peer.gossip, self.internal_client().get(&url))
            .await?;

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

    /// Probe a peer's `/gossip/v2/health` endpoint.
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
        peer_list: &PeerList,
    ) -> Result<PeerHealth, GossipClientError> {
        // Do not consult the breaker. This GET is the recovery probe. The
        // inactive-peer loop and the hydrate pass already bound how often it runs.
        let url = gossip_url(&peer.gossip, GossipRoutes::Health);
        let peer_addr_str = peer.gossip.to_string();

        let response = match self
            .internal_client()
            .get(&url)
            .headers(traced_headers())
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(error) => {
                let error = reqwest_error_chain(&error);
                tracing::debug!(
                    peer.id = ?peer_id,
                    error = %error,
                    "health check request failed, recording circuit breaker failure"
                );
                self.circuit_breaker.record_failure(peer_id);
                return Err(GossipClientError::GetRequest(peer_addr_str, error));
            }
        };

        if !response.status().is_success() {
            self.circuit_breaker.record_failure(peer_id);
            return Err(GossipClientError::HealthCheck(
                peer_addr_str,
                response.status(),
            ));
        }

        let response: GossipResponse<bool> =
            match self.read_capped_json(peer.gossip, response).await {
                Ok(parsed) => parsed,
                Err(error) => {
                    self.circuit_breaker.record_failure(peer_id);
                    return Err(error);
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
        let url = gossip_url(gossip_address, route);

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
                    url,
                    reqwest_error_chain(&response_error)
                ))
            })?;

        self.parse_ok_or_status_error(&url, response).await
    }

    async fn parse_ok_or_status_error<R: serde::de::DeserializeOwned>(
        &self,
        url: &str,
        response: reqwest::Response,
    ) -> GossipResult<R> {
        let status = response.status();
        match status {
            StatusCode::OK => self.parse_gossip_response(url, response).await,
            _ => {
                let error_text = match self.read_capped_bytes(response).await {
                    Ok(bytes) => String::from_utf8(bytes)
                        .unwrap_or_else(|_| "peer response is not valid utf-8".to_string()),
                    Err(cap_error) => cap_error,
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
        self.retry_while_rate_limited(
            || self.send_preserialized(address, route, body.clone()),
            push_response_rate_limited,
        )
        .await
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
        let addr = &peer.address.gossip;
        match data {
            GossipDataV2::Chunk(unpacked_chunk) => {
                self.send_data_internal(addr, GossipRoutes::Chunk, unpacked_chunk.as_ref())
                    .await
            }
            GossipDataV2::Transaction(irys_transaction_header) => {
                self.send_data_internal(addr, GossipRoutes::Transaction, irys_transaction_header)
                    .await
            }
            GossipDataV2::CommitmentTransaction(commitment_tx) => {
                self.send_data_internal(addr, GossipRoutes::CommitmentTx, commitment_tx)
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
                self.send_data_internal(addr, GossipRoutes::Block, irys_block_header.as_ref())
                    .await
            }
            GossipDataV2::BlockBody(block_body) => {
                self.send_data_internal(addr, GossipRoutes::BlockBody, block_body.as_ref())
                    .await
            }
            GossipDataV2::ExecutionPayload(execution_payload) => {
                self.send_data_internal(addr, GossipRoutes::ExecutionPayload, execution_payload)
                    .await
            }
            GossipDataV2::IngressProof(ingress_proof) => {
                self.send_data_internal(addr, GossipRoutes::IngressProof, ingress_proof)
                    .await
            }
        }
    }

    #[instrument(name = "send_data_internal", skip_all, fields(%route))]
    async fn send_data_internal<T, R>(
        &self,
        gossip_address: &SocketAddr,
        route: GossipRoutes,
        data: T,
    ) -> GossipResult<GossipResponse<R>>
    where
        T: Serialize,
        for<'de> R: Deserialize<'de>,
    {
        let url = gossip_url(gossip_address, route);

        debug!("Sending data to {}", url);

        let headers = traced_headers();
        let response = self
            .client
            .post(&url)
            .headers(headers)
            .json(&self.create_request_v2(data))
            .send()
            .await
            .map_err(|response_error| {
                GossipError::Network(format!(
                    "Failed to send data to {}: {}",
                    url,
                    reqwest_error_chain(&response_error)
                ))
            })?;

        self.parse_ok_or_status_error(&url, response).await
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
        self.retry_while_rate_limited(|| self.send_data(peer, data), push_response_rate_limited)
            .await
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
        self.retry_while_rate_limited(
            || self.send_chunk_announcement(address, announcement),
            |outcome| {
                matches!(outcome, AnnounceOutcome::Answered(result) if push_response_rate_limited(result))
            },
        )
        .await
    }

    pub(crate) async fn send_chunk_announcement(
        &self,
        address: &SocketAddr,
        announcement: &crate::wire_types::ChunkAnnouncement,
    ) -> AnnounceOutcome {
        let url = gossip_url(address, GossipRoutes::ChunkAnnounce);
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
                    "Failed to send chunk announcement to {url}: {}",
                    reqwest_error_chain(&error)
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
        let url = gossip_url(address, GossipRoutes::ChunkFetch);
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
                    "chunk fetch from {url} failed: {}",
                    reqwest_error_chain(&error)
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
            GossipResponse::Accepted(maybe) => Ok(maybe),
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
            use_trusted_peers_only,
            peer_list,
            |gossip_data| {
                let body = Self::block_body(gossip_data)?;
                SealedBlock::new(
                    Arc::clone(&header),
                    Arc::unwrap_or_clone(body),
                    self.consensus.chain_id,
                )
                .map_err(|e| PeerNetworkError::UnexpectedData(format!("Invalid block body: {e:?}")))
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
            .pull_data_from_peer_with_retry(data_request, peer, peer_list, Self::block_body, true)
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
            use_trusted_peers_only,
            peer_list,
            |gossip_data| Self::requested_execution_payload(evm_payload_hash, gossip_data),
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
            .pull_data_from_peer_with_retry(data_request, peer, peer_list, Self::block, false)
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
        self.pull_data_from_peer_with_retry(
            data_request,
            peer,
            peer_list,
            |gossip_data| Self::transaction(tx_id, gossip_data),
            false,
        )
        .await
    }

    fn unexpected_data(expected: &str, gossip_data: &GossipDataV2) -> PeerNetworkError {
        PeerNetworkError::UnexpectedData(format!(
            "Expected {expected}, got {:?}",
            gossip_data.data_type_and_id()
        ))
    }

    fn block(gossip_data: GossipDataV2) -> Result<Arc<IrysBlockHeader>, PeerNetworkError> {
        let GossipDataV2::BlockHeader(block) = gossip_data else {
            return Err(Self::unexpected_data("IrysBlockHeader", &gossip_data));
        };
        Ok(block)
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
        if !header.has_valid_data_ledger_shape() {
            return Err(PeerNetworkError::UnexpectedData(format!(
                "Invalid data ledger shape ({} ledgers)",
                header.data_ledgers.len()
            )));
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
        let GossipDataV2::ExecutionPayload(block) = gossip_data else {
            return Err(Self::unexpected_data("ExecutionPayload", &gossip_data));
        };
        Ok(block)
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
        let transaction = if let GossipDataV2::Transaction(tx) = gossip_data {
            IrysTransactionResponse::Storage(tx)
        } else if let GossipDataV2::CommitmentTransaction(tx) = gossip_data {
            IrysTransactionResponse::Commitment(tx)
        } else {
            return Err(Self::unexpected_data(
                "Transaction or CommitmentTransaction",
                &gossip_data,
            ));
        };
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
        let GossipDataV2::BlockBody(body) = gossip_data else {
            return Err(Self::unexpected_data("BlockBody", &gossip_data));
        };
        Ok(body)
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
    async fn pull_data_from_peer_with_retry<T, M>(
        &self,
        data_request: GossipDataRequestV2,
        peer: &(IrysPeerId, PeerListItem),
        peer_list: &PeerList,
        map_data: M,
        probe: bool,
    ) -> Result<(IrysPeerId, T), PeerNetworkError>
    where
        M: Fn(GossipDataV2) -> Result<T, PeerNetworkError>,
    {
        self.pull_with_handshake_retry(data_request.clone(), peer, peer_list, map_data, || {
            self.pull_data_and_update_the_score(peer, data_request.clone(), peer_list, probe)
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
        let mut retryable_peers = peers;

        // Peers that responded HandshakeRequired in any round. After the inner loop
        // we wait for handshakes to complete and retry these specifically, even
        // when other peers in the round failed for non-handshake reasons.
        let mut handshake_retry_candidates: Vec<(IrysPeerId, PeerListItem)> = Vec::new();
        let mut had_any_attempts = false;

        let record_failure = |errors_by_peer: &mut BTreeMap<IrysPeerId, GossipError>,
                              peer_id: IrysPeerId,
                              reason_override: Option<&'static str>,
                              err: GossipError| {
            let reason = reason_override.unwrap_or_else(|| pull_failure_reason(&err));
            crate::metrics::record_gossip_pull_failure(kind, reason);
            errors_by_peer.insert(peer_id, err);
        };

        for attempt in 1..=DATA_REQUEST_RETRIES {
            if retryable_peers.is_empty() {
                break;
            }

            // Fan-out concurrently to all retryable peers in this round and accept first success
            let mut futs = futures::stream::FuturesUnordered::new();
            for peer in std::mem::take(&mut retryable_peers) {
                let gc = self.clone();
                let dr = data_request.clone();
                futs.push(async move {
                    let res = gc
                        .pull_data_and_update_the_score(&peer, dr, peer_list, false)
                        .await;
                    (peer, res)
                });
            }

            let mut next_retryable = Vec::new();
            while let Some((peer, result)) = futs.next().await {
                had_any_attempts = true;
                let peer_id = peer.0;
                match result {
                    Ok(GossipResponse::Accepted(Some(data))) => match map_data(data) {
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
                            record_failure(&mut errors_by_peer, peer_id, None, err.into());
                            // Not retriable: don't include this peer for future rounds
                        }
                    },
                    Ok(GossipResponse::Accepted(None)) => {
                        debug!("Peer {} doesn't have {:?}", peer_id, data_request);
                        record_failure(
                            &mut errors_by_peer,
                            peer_id,
                            None,
                            PeerNetworkError::FailedToRequestData(format!(
                                "Peer {peer_id} did not have requested data {data_request:?}"
                            ))
                            .into(),
                        );
                        // Peer doesn't have this data yet; keep for future rounds in case
                        // it receives the data via gossip between rounds.
                        next_retryable.push(peer);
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
                        if let RejectionReason::HandshakeRequired(handshake_reason) = &reason {
                            warn!(
                                "Data request {:?} requires handshake: {:?}",
                                data_request, handshake_reason
                            );
                            peer_list.initiate_handshake(
                                peer.1.address.api,
                                peer.1.address.gossip,
                                true,
                            );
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
                        let detail = rejection_detail(&reason, "");
                        record_failure(
                            &mut errors_by_peer,
                            peer_id,
                            Some(reason_label),
                            PeerNetworkError::FailedToRequestData(format!(
                                "Request {data_request:?}: Peer {peer_id:?} {detail}"
                            ))
                            .into(),
                        );
                        // Do not retry the same peer on rejection
                    }
                    Err(err) => {
                        warn!(
                            "Failed to fetch {:?} from peer {:?} (attempt {}/{}): {}",
                            data_request, peer_id, attempt, DATA_REQUEST_RETRIES, &err
                        );
                        let requeue = should_requeue_peer_after_error(&err);
                        record_failure(&mut errors_by_peer, peer_id, None, err);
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
                retry_futs.push(async move {
                    let res = gc
                        .pull_data_and_update_the_score(peer, dr, peer_list, false)
                        .await;
                    (peer.0, res)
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
                            record_failure(&mut errors_by_peer, peer_id, None, err.into());
                        }
                    },
                    Ok(GossipResponse::Accepted(None)) => {
                        record_failure(
                            &mut errors_by_peer,
                            peer_id,
                            None,
                            PeerNetworkError::FailedToRequestData(format!(
                                "Peer {peer_id} did not have requested data {data_request:?} after handshake wait"
                            ))
                            .into(),
                        );
                    }
                    Ok(GossipResponse::Rejected(reason)) => {
                        // Use pull_rejection_reason to preserve the rejection taxonomy;
                        // synth is wrapped in PeerNetworkError::FailedToRequestData and would
                        // collapse to "failed_to_request_data" under pull_failure_reason.
                        record_failure(
                            &mut errors_by_peer,
                            peer_id,
                            Some(pull_rejection_reason(&reason)),
                            PeerNetworkError::FailedToRequestData(format!(
                                "Peer {peer_id} rejected {data_request:?} after handshake wait: {reason:?}"
                            ))
                            .into(),
                        );
                    }
                    Err(err) => {
                        record_failure(&mut errors_by_peer, peer_id, None, err);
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
                let outcome = self.check_health(&peer.0, peer.1.address, peer_list).await;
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
                let url = gossip_url(
                    &peer.1.address.gossip,
                    GossipRoutes::StakeAndPledgeWhitelist,
                );

                let response = self
                    .client
                    .get(&url)
                    .headers(traced_headers())
                    .send()
                    .await
                    .map_err(|response_error| {
                        PeerNetworkError::FailedToRequestData(format!(
                            "Failed to get the stake/pledge whitelist {}: {:?}",
                            url, response_error
                        ))
                    })?;

                let res: GossipResult<GossipResponse<Vec<IrysAddress>>> = self
                    .parse_ok_or_status_error(&url, response)
                    .await
                    .map_err(|err| {
                        if let GossipError::Network(msg) = err {
                            PeerNetworkError::FailedToRequestData(msg).into()
                        } else {
                            err
                        }
                    });

                // Update score for the peer based on the result
                Self::handle_score(peer_list, &res, &peer.0, &self.circuit_breaker);

                match res {
                    Ok(GossipResponse::Accepted(addresses)) => return Ok(addresses),
                    Ok(GossipResponse::Rejected(reason)) => {
                        if let RejectionReason::HandshakeRequired(handshake_reason) = &reason {
                            warn!(
                                "Stake and pledge whitelist request requires handshake: {:?}",
                                handshake_reason
                            );
                            peer_list.initiate_handshake(
                                peer.1.address.api,
                                peer.1.address.gossip,
                                true,
                            );
                        } else {
                            round_failures_were_handshake = false;
                        }
                        let detail =
                            rejection_detail(&reason, " when updating the stake and pledge list");
                        last_error =
                            Some(GossipError::from(PeerNetworkError::FailedToRequestData(
                                format!("{url}: Peer {:?} {detail}", peer.0),
                            )));
                    }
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
    use crate::tests::util::{FakeGossipServer, peer_list_item};
    use crate::types::{HandshakeRequirementReason, InternalGossipError, InvalidDataError};
    use core::time::Duration;
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, new_mock_signed_header};
    use irys_types::irys::IrysSigner;
    use irys_types::{
        Base64, ConsensusConfig, DataTransactionHeader, PeerScore, ProtocolVersion, RethPeerInfo,
        hash_sha256,
    };
    use irys_utils::circuit_breaker::{FailureThreshold, RecoveryAttempts};
    use proptest::prelude::*;
    use reqwest::StatusCode;
    use reth::primitives::Header;
    use rstest::rstest;
    use std::io::{Read as _, Write as _};
    use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener};
    use std::num::NonZeroU32;
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use std::thread;
    use std::time::Instant;
    use tokio::task::JoinSet;

    const PUSH_TRIAL_COOLDOWN: Duration = Duration::from_millis(100);

    fn client_with(timeout: Duration, cb: CircuitBreakerConfig, cap: u64) -> GossipClient {
        GossipClient::with_circuit_breaker_config(
            timeout,
            IrysAddress::from([1_u8; 20]),
            IrysPeerId::from([1_u8; 20]),
            &ConsensusConfig::testing(),
            cb,
            tokio::runtime::Handle::current(),
            cap,
        )
    }

    fn test_client() -> GossipClient {
        test_client_timeout(Duration::from_secs(1))
    }

    fn test_client_timeout(timeout: Duration) -> GossipClient {
        client_with(
            timeout,
            CircuitBreakerConfig::testing(),
            irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
        )
    }

    fn prod_client() -> GossipClient {
        client_with(
            Duration::from_secs(1),
            CircuitBreakerConfig::p2p_defaults(),
            irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
        )
    }

    fn five_sec_prod_client() -> GossipClient {
        client_with(
            Duration::from_secs(5),
            CircuitBreakerConfig::p2p_defaults(),
            irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
        )
    }

    fn client_with_trials(recovery_attempts: u32, cooldown: Duration) -> GossipClient {
        let mut config = CircuitBreakerConfig::p2p_defaults();
        config.failure_threshold = FailureThreshold::new(NonZeroU32::new(1).expect("1"));
        config.recovery_attempts =
            RecoveryAttempts::new(NonZeroU32::new(recovery_attempts).expect("nonzero"));
        config.cooldown_duration = cooldown;
        client_with(
            Duration::from_secs(2),
            config,
            irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES,
        )
        .with_push_backpressure_backoff(Duration::from_millis(5))
    }

    fn get_free_port() -> u16 {
        TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    }

    fn peer_addr(host: &str, port: u16) -> PeerAddress {
        let addr: SocketAddr = format!("{host}:{port}").parse().unwrap();
        PeerAddress {
            gossip: addr,
            api: addr,
            execution: RethPeerInfo::default(),
        }
    }

    fn make_peer(
        id: u8,
        addr: SocketAddr,
        is_online: bool,
        score: u16,
    ) -> (IrysPeerId, PeerListItem) {
        let mining_address = IrysAddress::from([id; 20]);
        let peer_id = IrysPeerId::from(mining_address);
        let item = PeerListItem {
            peer_id,
            mining_address,
            address: PeerAddress {
                gossip: addr,
                api: addr,
                execution: RethPeerInfo::default(),
            },
            reputation_score: PeerScore::new(score),
            response_time: 100,
            is_online,
            protocol_version: ProtocolVersion::V2,
            ..Default::default()
        };
        (peer_id, item)
    }

    fn add_peer(
        pl: &PeerList,
        id: u8,
        addr: SocketAddr,
        online: bool,
        score: u16,
    ) -> (IrysPeerId, PeerListItem) {
        let (pid, item) = make_peer(id, addr, online, score);
        pl.add_or_update_peer(item.clone(), true);
        (pid, item)
    }

    fn default_peer(id: u8) -> (IrysPeerId, PeerListItem) {
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 9000 + u16::from(id));
        make_peer(id, addr, true, PeerScore::INITIAL)
    }

    /// Peer at RFC 5737 TEST-NET-1 so connects block until the client timeout fires.
    fn unreachable_peer(id: u8, port: u16, online: bool) -> (IrysPeerId, PeerListItem) {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), port));
        make_peer(id, addr, online, PeerScore::INITIAL)
    }

    fn score_and_online(pl: &PeerList, pid: &IrysPeerId) -> (u16, bool) {
        let p = pl.get_peer(pid).expect("peer");
        (p.reputation_score.get(), p.is_online)
    }

    fn json_body<T: Serialize>(value: &T) -> String {
        serde_json::to_string(value).unwrap()
    }

    fn rejection_body(reason: RejectionReason) -> String {
        json_body(&GossipResponse::<()>::Rejected(reason))
    }

    fn open_breaker(client: &GossipClient, peer_id: &IrysPeerId) {
        for _ in 0..5 {
            client.circuit_breaker.record_failure(peer_id);
        }
        assert!(!client.circuit_breaker.would_allow(peer_id));
    }

    fn enter_half_open(client: &GossipClient, peer_id: &IrysPeerId) {
        open_breaker(client, peer_id);
        assert!(client.circuit_breaker.begin_probe(peer_id));
        assert_eq!(client.circuit_breaker.metrics().half_open_count, 1);
    }

    fn assert_breaker_closed(client: &GossipClient, peer_id: &IrysPeerId) {
        let m = client.circuit_breaker.metrics();
        assert_eq!((m.open_count, m.half_open_count), (0, 0));
        assert!(client.circuit_breaker.is_available(peer_id));
    }

    fn read_http_request(stream: &mut std::net::TcpStream) -> std::io::Result<String> {
        let (mut buf, mut tmp) = (Vec::with_capacity(1024), [0_u8; 1024]);
        loop {
            let n = stream.read(&mut tmp)?;
            if n == 0 {
                return Ok(String::new());
            }
            buf.extend_from_slice(&tmp[..n]);
            let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                if buf.len() > 1024 * 1024 {
                    return Ok(String::new());
                }
                continue;
            };
            let hdrs = std::str::from_utf8(&buf[..end]).unwrap_or("");
            let cl = hdrs
                .split("\r\n")
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse().unwrap_or(0))
                })
                .unwrap_or(0);
            if buf.len() - (end + 4) >= cl {
                return Ok(hdrs
                    .lines()
                    .next()
                    .unwrap_or("")
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or("")
                    .to_string());
            }
        }
    }

    struct MockHttpServer {
        addr: SocketAddr,
        hits: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl MockHttpServer {
        fn spawn_loop(
            single_shot: bool,
            delay_ms: u64,
            handler: impl Fn(&str) -> (u16, String, &'static str) + Send + 'static,
        ) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (hits, stop) = (
                Arc::new(AtomicUsize::new(0)),
                Arc::new(AtomicBool::new(false)),
            );
            let (hits_t, stop_t) = (Arc::clone(&hits), Arc::clone(&stop));
            let handle = thread::spawn(move || {
                while !stop_t.load(Ordering::SeqCst) {
                    let Ok((mut stream, _)) = listener.accept() else {
                        break;
                    };
                    if stop_t.load(Ordering::SeqCst) {
                        break;
                    }
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                    let Ok(path) = read_http_request(&mut stream) else {
                        continue;
                    };
                    hits_t.fetch_add(1, Ordering::SeqCst);
                    if delay_ms > 0 {
                        thread::sleep(Duration::from_millis(delay_ms));
                    }
                    let (code, body, ct) = handler(&path);
                    let reason = match code {
                        200 => "OK",
                        404 => "Not Found",
                        500 => "Internal Server Error",
                        _ => "Unknown",
                    };
                    let resp = format!(
                        "HTTP/1.1 {code} {reason}\r\nContent-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = stream.write_all(resp.as_bytes());
                    let _ = stream.flush();
                    if single_shot {
                        break;
                    }
                }
            });
            Self {
                addr,
                hits,
                stop,
                handle: Some(handle),
            }
        }

        fn once(code: u16, body: &str, ct: &'static str) -> Self {
            let body = body.to_string();
            Self::spawn_loop(true, 0, move |_| (code, body.clone(), ct))
        }

        fn once_json<T: Serialize>(value: &T) -> Self {
            Self::once(200, &json_body(value), "application/json")
        }

        fn with_delay(code: u16, body: &str, ct: &'static str, delay_ms: u64) -> Self {
            let body = body.to_string();
            Self::spawn_loop(true, delay_ms, move |_| (code, body.clone(), ct))
        }

        fn router(handler: impl Fn(&str) -> (u16, String, &'static str) + Send + 'static) -> Self {
            Self::spawn_loop(false, 0, handler)
        }

        fn port(&self) -> u16 {
            self.addr.port()
        }
    }

    impl Drop for MockHttpServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = std::net::TcpStream::connect(self.addr);
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }

    fn spawn_raw(prefix: &'static [u8], body: &'static [u8]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let _ = s.read(&mut [0_u8; 2048]);
            s.write_all(prefix).unwrap();
            if !body.is_empty() {
                s.write_all(body).unwrap();
            }
            s.flush().unwrap();
            let _ = s.read(&mut [0_u8; 64]);
        });
        port
    }

    #[tokio::test]
    async fn capped_response_reading_rejects_over_cap_content_length_and_chunked_body() {
        let client = client_with(Duration::from_secs(5), CircuitBreakerConfig::testing(), 8);

        let port = spawn_raw(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n", b"");
        let t0 = Instant::now();
        let err = client
            .get_peer_list(SocketAddr::from(([127, 0, 0, 1], port)))
            .await
            .expect_err("over cap");
        assert!(t0.elapsed() < Duration::from_secs(2));
        assert!(err.to_string().contains("exceeds cap"), "{err}");

        let port = spawn_raw(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"8\r\n12345678\r\n1\r\nX\r\n",
        );
        let resp = client
            .internal_client()
            .get(format!("http://127.0.0.1:{port}/gossip"))
            .send()
            .await
            .unwrap();
        let t1 = Instant::now();
        let err = client.read_capped_bytes(resp).await.expect_err("9th byte");
        assert!(t1.elapsed() < Duration::from_secs(2));
        assert!(
            err.contains("exceeds cap") && !err.contains("12345678"),
            "{err}"
        );
    }

    #[test]
    fn url_envelope_pull_labels_requeue_and_summary() {
        let addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 8080));
        assert_eq!(gossip_base_url(&addr), "http://127.0.0.1:8080/gossip/v2");
        assert_eq!(
            gossip_url(&addr, GossipRoutes::ProtocolVersion),
            "http://127.0.0.1:8080/gossip/protocol_version"
        );

        let (peer_id, miner_address, data) =
            (IrysPeerId::random(), IrysAddress::from([0xAB; 20]), 42_u64);
        assert_eq!(
            serde_json::to_value(&GossipRequestV2Ref {
                peer_id,
                miner_address,
                data: &data
            })
            .unwrap(),
            serde_json::to_value(&wire_types::GossipRequestV2 {
                peer_id,
                miner_address,
                data
            })
            .unwrap(),
        );

        for (req, expected) in [
            (
                GossipDataRequestV2::BlockHeader(BlockHash::zero()),
                "header",
            ),
            (GossipDataRequestV2::BlockBody(BlockHash::zero()), "body"),
            (GossipDataRequestV2::ExecutionPayload(B256::ZERO), "payload"),
            (
                GossipDataRequestV2::Chunk(irys_types::ChunkKey::default()),
                "chunk",
            ),
            (
                GossipDataRequestV2::Transaction(H256::zero()),
                "transaction",
            ),
        ] {
            assert_eq!(pull_kind_label(&req), expected);
        }

        let pid = IrysPeerId::from([0x99_u8; 20]);
        for (err, expected) in [
            (GossipError::CircuitBreakerOpen(pid), "circuit_breaker_open"),
            (GossipError::Network("conn".into()), "network"),
            (
                GossipError::PeerNetwork(PeerNetworkError::NoPeersAvailable),
                "no_peers_available",
            ),
            (
                GossipError::PeerNetwork(PeerNetworkError::FailedToRequestData("boom".into())),
                "failed_to_request_data",
            ),
        ] {
            assert_eq!(pull_failure_reason(&err), expected);
        }
        assert!(!should_requeue_peer_after_error(
            &GossipError::CircuitBreakerOpen(pid)
        ));
        assert!(should_requeue_peer_after_error(&GossipError::Network(
            "conn reset".into()
        )));
        for (k, r) in [
            ("body", "circuit_breaker_open"),
            ("body", "cb_filtered"),
            ("body", "no_peers_available"),
            ("header", "network"),
        ] {
            crate::metrics::record_gossip_pull_failure(k, r);
        }

        let (p1, p2, p3) = (
            IrysPeerId::from([0x10; 20]),
            IrysPeerId::from([0x20; 20]),
            IrysPeerId::from([0x30; 20]),
        );
        let errors = BTreeMap::from([
            (p1, GossipError::Network("conn refused".into())),
            (p2, GossipError::CircuitBreakerOpen(p2)),
            (p3, GossipError::InvalidPeer("bogus tx".into())),
        ]);
        let msg = format_pull_failure_summary("BlockBody(0x…)", &errors);
        let lines: Vec<&str> = msg.lines().collect();
        assert_eq!(lines.len(), 4, "{msg}");
        assert!(lines[0].contains("after trying 3 peers"));
        assert!(lines[1].contains(&format!("{p1}")) && lines[1].contains("conn refused"));
        assert!(lines[2].contains(&format!("{p2}")) && lines[2].contains("Circuit breaker open"));
        assert!(lines[3].contains(&format!("{p3}")) && lines[3].contains("bogus tx"));
    }

    #[rstest]
    #[case(GossipError::Network("x".into()), "network")]
    #[case(GossipError::InvalidPeer("x".into()), "invalid_peer")]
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

    #[tokio::test]
    async fn check_health_connection_refused_and_timeout() {
        let pl = PeerList::test_mock().unwrap();
        let pid = IrysPeerId::from([1_u8; 20]);

        let refused = peer_addr("127.0.0.1", get_free_port());
        match test_client()
            .check_health(&pid, refused, &pl)
            .await
            .unwrap_err()
        {
            GossipClientError::GetRequest(addr, reason) => {
                assert_eq!(addr, refused.gossip.to_string());
                assert!(
                    reason.to_lowercase().contains("connection refused"),
                    "{reason}"
                );
            }
            err => panic!("expected GetRequest, got {err:?}"),
        }

        let timeout_peer = peer_addr("192.0.2.1", 8080);
        match test_client_timeout(Duration::from_millis(1))
            .check_health(&pid, timeout_peer, &pl)
            .await
            .unwrap_err()
        {
            GossipClientError::GetRequest(addr, reason) => {
                assert_eq!(addr, timeout_peer.gossip.to_string());
                assert!(!reason.is_empty());
            }
            err => panic!("expected GetRequest for timeout, got {err:?}"),
        }
    }

    #[rstest]
    #[case::healthy(200, json_body(&GossipResponse::Accepted(true)), "application/json", Some(PeerHealth::Healthy), None)]
    #[case::not_found(404, String::new(), "text/plain", None, Some(StatusCode::NOT_FOUND))]
    #[case::internal_error(
        500,
        String::new(),
        "text/plain",
        None,
        Some(StatusCode::INTERNAL_SERVER_ERROR)
    )]
    #[case::invalid_json(200, "invalid json {".to_string(), "application/json", None, None)]
    #[case::truncated_json(200, r#"{"status": "healthy", "version"#.to_string(), "application/json", None, None)]
    #[tokio::test]
    async fn check_health_http_responses(
        #[case] status: u16,
        #[case] body: String,
        #[case] content_type: &'static str,
        #[case] expected_ok: Option<PeerHealth>,
        #[case] expected_http_err: Option<StatusCode>,
    ) {
        let srv = MockHttpServer::once(status, &body, content_type);
        let peer = peer_addr("127.0.0.1", srv.port());
        let pl = PeerList::test_mock().unwrap();
        let result = test_client()
            .check_health(&IrysPeerId::from([1_u8; 20]), peer, &pl)
            .await;
        match (expected_ok, expected_http_err) {
            (Some(health), _) => assert_eq!(result.unwrap(), health),
            (None, Some(code)) => match result.unwrap_err() {
                GossipClientError::HealthCheck(addr, got) => {
                    assert_eq!((addr, got), (peer.gossip.to_string(), code));
                }
                err => panic!("expected HealthCheck({code}), got {err:?}"),
            },
            (None, None) => match result.unwrap_err() {
                GossipClientError::GetJsonResponsePayload(addr, reason) => {
                    assert_eq!(addr, peer.gossip.to_string());
                    assert!(
                        reason.contains("expected")
                            || reason.contains("EOF")
                            || reason.contains("invalid"),
                        "{reason}"
                    );
                }
                err => panic!("expected GetJsonResponsePayload, got {err:?}"),
            },
        }
    }

    /// RateLimited is backpressure (not a fault) and must stay distinct from
    /// unexpected handshake rejections.
    #[rstest]
    #[case::rate_limited(RejectionReason::RateLimited, true)]
    #[case::unexpected_gossip_disabled(RejectionReason::GossipDisabled, false)]
    #[tokio::test]
    async fn v2_handshake_rejection_classification(
        #[case] reason: RejectionReason,
        #[case] expect_rate_limited: bool,
    ) {
        let srv = MockHttpServer::once(200, &rejection_body(reason), "application/json");
        let res = test_client()
            .post_handshake_v2(srv.addr, HandshakeRequestV2::default())
            .await;
        if expect_rate_limited {
            assert!(matches!(res, Err(GossipClientError::RateLimited(_))));
        } else {
            assert!(matches!(res, Err(GossipClientError::GetRequest(_, _))));
        }
    }

    #[tokio::test]
    async fn get_protocol_versions_and_mock_delay() {
        let ok_srv = MockHttpServer::once(200, "[2]", "application/json");
        assert_eq!(
            test_client()
                .get_protocol_versions(peer_addr("127.0.0.1", ok_srv.port()))
                .await
                .unwrap(),
            vec![2]
        );
        let obj_srv = MockHttpServer::once(200, r#"{"version": 1}"#, "application/json");
        assert!(
            test_client()
                .get_protocol_versions(peer_addr("127.0.0.1", obj_srv.port()))
                .await
                .is_err()
        );

        let fast = MockHttpServer::with_delay(200, "test", "text/plain", 20);
        let slow = MockHttpServer::with_delay(200, "test", "text/plain", 200);
        let http = reqwest::Client::new();
        let t0 = Instant::now();
        assert!(
            http.get(format!("http://{}/", fast.addr))
                .send()
                .await
                .is_ok()
        );
        assert!(
            t0.elapsed() >= Duration::from_millis(20) && t0.elapsed() < Duration::from_millis(200)
        );
        let t1 = Instant::now();
        assert!(
            http.get(format!("http://{}/", slow.addr))
                .send()
                .await
                .is_ok()
        );
        assert!(t1.elapsed() >= Duration::from_millis(200));
    }

    fn setup_offline_open_peer(client: &GossipClient, id: u8) -> (PeerList, IrysPeerId, u16) {
        let pl = PeerList::test_mock().unwrap();
        let (pid, _) = add_peer(
            &pl,
            id,
            SocketAddr::from(([127, 0, 0, 1], 8000 + u16::from(id))),
            false,
            PeerScore::INITIAL,
        );
        let initial = score_and_online(&pl, &pid).0;
        open_breaker(client, &pid);
        (pl, pid, initial)
    }

    #[tokio::test]
    async fn data_retrieval_scoring_delivery_rejections_and_concurrency() {
        let client = test_client();

        // Fast/normal increase score; sluggish decreases by 1
        for (dt, expect_up) in [
            (Duration::from_millis(300), true),
            (Duration::from_millis(499), true),
            (Duration::from_millis(500), true),
            (Duration::from_millis(1500), true),
            (Duration::from_millis(1999), true),
            (Duration::from_millis(2000), true),
            (Duration::from_secs(3), false),
            (Duration::from_secs(5), false),
            (Duration::from_secs(10), false),
        ] {
            let pl = PeerList::test_mock().unwrap();
            let (pid, peer) = default_peer(1);
            pl.add_or_update_peer(peer, true);
            let initial = score_and_online(&pl, &pid).0;
            GossipClient::handle_data_retrieval_score(
                &pl,
                &Ok(GossipResponse::Accepted(())),
                &pid,
                dt,
                &client.circuit_breaker,
            );
            let updated = score_and_online(&pl, &pid).0;
            if expect_up {
                assert!(updated > initial, "{dt:?}");
            } else {
                assert_eq!(updated, initial - 1, "{dt:?}");
            }
        }

        // Sequence: 50 -> +1 (fast) -> +1 (normal) -> -1 (slow) -> -1 (NetworkError = -1, not -3)
        let pl = PeerList::test_mock().unwrap();
        let (pid, peer) = default_peer(2);
        pl.add_or_update_peer(peer, true);
        for (dt, res, expected) in [
            (
                Duration::from_millis(100),
                Ok(GossipResponse::Accepted(())),
                51_u16,
            ),
            (
                Duration::from_millis(1500),
                Ok(GossipResponse::Accepted(())),
                52,
            ),
            (Duration::from_secs(3), Ok(GossipResponse::Accepted(())), 51),
            (
                Duration::from_millis(500),
                Err(GossipError::Network("timeout".into())),
                50,
            ),
        ] {
            GossipClient::handle_data_retrieval_score(&pl, &res, &pid, dt, &client.circuit_breaker);
            assert_eq!(score_and_online(&pl, &pid).0, expected);
        }

        // Accepted(()) & Accepted(Some(())): raise score, mark online, clear not_gossiping, close breaker
        for use_option in [false, true] {
            let c = prod_client();
            let (pl, pid, initial) = setup_offline_open_peer(&c, if use_option { 12 } else { 1 });
            pl.mark_not_gossiping(&pid);
            if use_option {
                GossipClient::handle_data_retrieval_score(
                    &pl,
                    &Ok(GossipResponse::Accepted(Some(()))),
                    &pid,
                    Duration::from_millis(100),
                    &c.circuit_breaker,
                );
            } else {
                GossipClient::handle_data_retrieval_score(
                    &pl,
                    &Ok(GossipResponse::Accepted(())),
                    &pid,
                    Duration::from_millis(100),
                    &c.circuit_breaker,
                );
            }
            let (score, online) = score_and_online(&pl, &pid);
            assert!(
                score > initial
                    && online
                    && !pl.is_not_gossiping(&pid)
                    && c.circuit_breaker.would_allow(&pid)
            );
        }

        // Accepted(None): answer, not a delivery — score/online/not_gossiping unchanged, breaker closes
        for dt in [Duration::from_millis(100), Duration::from_secs(3)] {
            let c = prod_client();
            let (pl, pid, initial) = setup_offline_open_peer(&c, 11);
            pl.mark_not_gossiping(&pid);
            GossipClient::handle_data_retrieval_score(
                &pl,
                &Ok(GossipResponse::Accepted(None::<()>)),
                &pid,
                dt,
                &c.circuit_breaker,
            );
            let (score, online) = score_and_online(&pl, &pid);
            assert_eq!(score, initial);
            assert!(!online && pl.is_not_gossiping(&pid) && c.circuit_breaker.would_allow(&pid));
        }

        // Soft rejections close breaker without score/online change; hard rejection & error lower score and keep breaker open
        for (id, res, expect_close, expect_lower) in [
            (
                2,
                Ok(GossipResponse::<()>::Rejected(RejectionReason::RateLimited)),
                true,
                false,
            ),
            (
                3,
                Ok(GossipResponse::Rejected(
                    RejectionReason::HandshakeRequired(None),
                )),
                true,
                false,
            ),
            (
                4,
                Ok(GossipResponse::Rejected(RejectionReason::GossipDisabled)),
                true,
                false,
            ),
            (
                8,
                Ok(GossipResponse::Rejected(RejectionReason::ChainIdMismatch)),
                false,
                true,
            ),
            (9, Err(GossipError::Network("timeout".into())), false, true),
        ] {
            let c = prod_client();
            let (pl, pid, initial) = setup_offline_open_peer(&c, id);
            GossipClient::handle_data_retrieval_score(
                &pl,
                &res,
                &pid,
                Duration::from_millis(100),
                &c.circuit_breaker,
            );
            let (score, online) = score_and_online(&pl, &pid);
            assert_eq!(score < initial, expect_lower);
            if !expect_lower {
                assert_eq!(score, initial);
            }
            assert!(!online);
            assert_eq!(c.circuit_breaker.would_allow(&pid), expect_close);
        }

        // Concurrent updates stay within PeerScore::MAX
        let pl = Arc::new(PeerList::test_mock().unwrap());
        let c = Arc::new(test_client());
        let (pid, peer) = default_peer(1);
        pl.add_or_update_peer(peer, true);
        let mut set = JoinSet::new();
        for i in 0..20 {
            let (pl, c) = (Arc::clone(&pl), Arc::clone(&c));
            set.spawn(async move {
                let dt = [
                    Duration::from_millis(300),
                    Duration::from_millis(1500),
                    Duration::from_secs(3),
                ][i % 3];
                let res = if i % 4 == 0 {
                    Err(GossipError::Network("test".into()))
                } else {
                    Ok(GossipResponse::Accepted(()))
                };
                GossipClient::handle_data_retrieval_score(&pl, &res, &pid, dt, &c.circuit_breaker);
            });
        }
        while set.join_next().await.is_some() {}
        assert!(pl.get_peer(&pid).unwrap().reputation_score.get() <= PeerScore::MAX);
    }

    fn push_cache_key() -> GossipCacheKey {
        GossipCacheKey::Block(H256::zero())
    }

    fn peer_has_data(cache: &GossipCache, peer_id: IrysPeerId) -> bool {
        cache
            .peers_that_have_seen(&push_cache_key())
            .unwrap()
            .contains(&peer_id)
    }

    fn sample_announcement() -> wire_types::ChunkAnnouncement {
        wire_types::ChunkAnnouncement {
            data_root: irys_types::DataRoot(H256::zero()),
            data_size: 32,
            tx_offset: irys_types::TxChunkOffset::from(0),
            chunk_path_hash: H256::zero(),
        }
    }

    fn finish_push(
        client: &GossipClient,
        pl: &PeerList,
        pid: &IrysPeerId,
        res: &GossipResult<GossipResponse<()>>,
        cache: &GossipCache,
    ) {
        GossipClient::complete_push(
            pl,
            res,
            pid,
            &client.circuit_breaker,
            cache,
            push_cache_key(),
            "test push",
        );
    }

    fn rate_limited_server() -> MockHttpServer {
        let body = rejection_body(RejectionReason::RateLimited);
        MockHttpServer::router(move |_| (200, body.clone(), "application/json"))
    }

    fn old_announce_server(a_hits: Arc<AtomicUsize>, c_hits: Arc<AtomicUsize>) -> MockHttpServer {
        let accepted = json_body(&GossipResponse::<()>::Accepted(()));
        MockHttpServer::router(move |path| {
            if path.contains("/chunk_announce") {
                a_hits.fetch_add(1, Ordering::SeqCst);
                (404, String::new(), "text/plain")
            } else {
                c_hits.fetch_add(1, Ordering::SeqCst);
                (200, accepted.clone(), "application/json")
            }
        })
    }

    #[tokio::test]
    async fn push_scoring_seen_cache_and_breaker_outcomes() {
        // Accepted push raises score and records seen
        let client = prod_client();
        let pl = PeerList::test_mock().unwrap();
        let (pid, peer) = default_peer(1);
        pl.add_or_update_peer(peer, true);
        let initial = score_and_online(&pl, &pid).0;
        let cache = GossipCache::new();
        let ok = Ok(GossipResponse::<()>::Accepted(()));
        finish_push(&client, &pl, &pid, &ok, &cache);
        assert!(score_and_online(&pl, &pid).0 > initial && push_response_accepted(&ok));
        assert!(peer_has_data(&cache, pid) && client.circuit_breaker.is_available(&pid));

        // Soft rejections & RateLimited close half-open breaker without score, online, or seen
        for (res, repeat, expect_rl) in [
            (
                Ok(GossipResponse::<()>::Rejected(RejectionReason::RateLimited)),
                5,
                true,
            ),
            (Err(GossipError::RateLimited), 5, true),
            (
                Ok(GossipResponse::Rejected(RejectionReason::GossipDisabled)),
                5,
                false,
            ),
            (
                Ok(GossipResponse::Rejected(
                    RejectionReason::HandshakeRequired(None),
                )),
                1,
                false,
            ),
        ] {
            let client = prod_client();
            let pl = PeerList::test_mock().unwrap();
            let (pid, mut peer) = default_peer(2);
            peer.is_online = false;
            pl.add_or_update_peer(peer, true);
            let initial = score_and_online(&pl, &pid).0;
            let cache = GossipCache::new();
            enter_half_open(&client, &pid);
            for _ in 0..repeat {
                finish_push(&client, &pl, &pid, &res, &cache);
            }
            let (score, online) = score_and_online(&pl, &pid);
            assert_eq!(score, initial);
            assert!(!online && !push_response_accepted(&res) && !peer_has_data(&cache, pid));
            assert_eq!(push_response_rate_limited(&res), expect_rl);
            assert_breaker_closed(&client, &pid);
        }

        // Hard rejection lowers score, is not a delivery, and trips breaker
        let client = prod_client();
        let pl = PeerList::test_mock().unwrap();
        let (pid, peer) = default_peer(3);
        pl.add_or_update_peer(peer, true);
        let initial = score_and_online(&pl, &pid).0;
        let cache = GossipCache::new();
        let hard = Ok(GossipResponse::<()>::Rejected(RejectionReason::InvalidData));
        for _ in 0..5 {
            finish_push(&client, &pl, &pid, &hard, &cache);
        }
        assert!(score_and_online(&pl, &pid).0 < initial);
        assert!(!push_response_accepted(&hard) && !peer_has_data(&cache, pid));
        assert!(!client.circuit_breaker.is_available(&pid));
    }

    /// Push has one half-open trial; every rate-limit retry must reuse it and
    /// the answer must close the breaker.
    #[rstest]
    #[case::preserialized(true)]
    #[case::data(false)]
    #[tokio::test]
    async fn push_rate_limited_during_half_open_takes_one_trial(#[case] preserialized: bool) {
        let srv = rate_limited_server();
        let client = client_with_trials(2, PUSH_TRIAL_COOLDOWN);
        let pl = PeerList::test_mock().unwrap();
        let (pid, peer) = add_peer(&pl, 4, srv.addr, false, PeerScore::INITIAL);
        let initial = score_and_online(&pl, &pid).0;
        let cache = GossipCache::new();

        client.circuit_breaker.record_failure(&pid);
        tokio::time::sleep(PUSH_TRIAL_COOLDOWN + Duration::from_millis(20)).await;
        assert!(
            client.circuit_breaker.begin_probe(&pid) && client.circuit_breaker.would_allow(&pid)
        );

        let res = if preserialized {
            client
                .push_preserialized_with_backoff(
                    &pid,
                    &srv.addr,
                    GossipRoutes::Chunk,
                    bytes::Bytes::from_static(b"{}"),
                )
                .await
        } else {
            let data = GossipDataV2::BlockBody(Arc::new(BlockBody {
                block_hash: H256::zero(),
                data_transactions: Vec::new(),
                commitment_transactions: Vec::new(),
            }));
            client.push_data_with_backoff(&pid, &peer, &data).await
        };

        assert_eq!(
            srv.hits.load(Ordering::SeqCst),
            usize::try_from(PUSH_BACKPRESSURE_RETRIES + 1).unwrap()
        );
        assert!(matches!(
            res,
            Ok(GossipResponse::Rejected(RejectionReason::RateLimited))
        ));
        assert!(
            !client.circuit_breaker.begin_probe(&pid) && !client.circuit_breaker.would_allow(&pid)
        );
        assert_eq!(client.circuit_breaker.metrics().half_open_count, 1);

        finish_push(&client, &pl, &pid, &res, &cache);
        let (score, online) = score_and_online(&pl, &pid);
        assert_eq!(score, initial);
        assert!(!online && !peer_has_data(&cache, pid));
        assert_breaker_closed(&client, &pid);
        assert!(client.circuit_breaker.begin_probe(&pid));
    }

    #[tokio::test]
    async fn chunk_announcement_accepted_404_fallbacks_and_rate_limit() -> eyre::Result<()> {
        let key = GossipCacheKey::Chunk(irys_types::ChunkKey(H256::zero()));
        let ann = sample_announcement();

        // 1. Accepted announcement does not serialize lazy fallback or mark seen
        {
            let srv = MockHttpServer::once_json(&GossipResponse::<()>::Accepted(()));
            let client = prod_client();
            let pl = PeerList::test_mock().unwrap();
            let (pid, peer) = add_peer(&pl, 8, srv.addr, false, PeerScore::INITIAL);
            let initial = score_and_online(&pl, &pid).0;
            let cache = Arc::new(GossipCache::new());
            let lazy = LazyPreserialized::new(Arc::new(GossipDataV2::Chunk(Arc::new(
                UnpackedChunk::default(),
            ))));
            client.send_chunk_announcement_detached(
                (&pid, &peer),
                ann,
                Some(lazy.clone()),
                &pl,
                Arc::clone(&cache),
                key,
            );
            crate::tests::util::poll_until(Duration::from_secs(5), "done", || {
                Arc::strong_count(&cache) == 1
            })
            .await?;
            assert!(!lazy.is_serialized());
            let (score, online) = score_and_online(&pl, &pid);
            assert!(online && score > initial && !cache.peers_that_have_seen(&key)?.contains(&pid));
        }

        // 2. 404 on last half-open trial still pushes fallback body and settles breaker
        {
            let (a_hits, c_hits) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
            let srv = old_announce_server(Arc::clone(&a_hits), Arc::clone(&c_hits));
            let client = client_with_trials(1, Duration::from_millis(200));
            let pl = PeerList::test_mock().unwrap();
            let (pid, peer) = add_peer(&pl, 6, srv.addr, false, PeerScore::INITIAL);
            let cache = Arc::new(GossipCache::new());
            client.circuit_breaker.record_failure(&pid);
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(
                client.circuit_breaker.would_allow(&pid)
                    && client.circuit_breaker.metrics().half_open_count == 0
            );
            client.send_chunk_announcement_detached(
                (&pid, &peer),
                ann,
                Some(LazyPreserialized::from_preserialized(
                    GossipRoutes::Chunk,
                    bytes::Bytes::from_static(b"{}"),
                )),
                &pl,
                Arc::clone(&cache),
                key,
            );
            crate::tests::util::poll_until(Duration::from_secs(2), "seen", || {
                cache
                    .peers_that_have_seen(&key)
                    .is_ok_and(|s| s.contains(&pid))
            })
            .await?;
            assert_eq!(
                (a_hits.load(Ordering::SeqCst), c_hits.load(Ordering::SeqCst)),
                (1, 1)
            );
            assert_breaker_closed(&client, &pid);
        }

        // 3. 404 without fallback marks peer_lacks_announce, settles breaker, pushes nothing
        {
            let (a_hits, c_hits) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
            let srv = old_announce_server(Arc::clone(&a_hits), Arc::clone(&c_hits));
            let client = prod_client();
            let pl = PeerList::test_mock().unwrap();
            let (pid, peer) = add_peer(&pl, 9, srv.addr, false, PeerScore::INITIAL);
            let cache = Arc::new(GossipCache::new());
            client.send_chunk_announcement_detached(
                (&pid, &peer),
                ann,
                None,
                &pl,
                Arc::clone(&cache),
                key,
            );
            crate::tests::util::poll_until(Duration::from_secs(5), "404 marked", || {
                client.peer_lacks_announce(&pid) && Arc::strong_count(&cache) == 1
            })
            .await?;
            assert_eq!(
                (a_hits.load(Ordering::SeqCst), c_hits.load(Ordering::SeqCst)),
                (1, 0)
            );
            assert!(
                !cache.peers_that_have_seen(&key)?.contains(&pid)
                    && client.circuit_breaker.would_allow(&pid)
            );
        }

        // 4. Rate-limited announcement retries on single trial without pushing body or marking lacks_announce
        {
            let srv = rate_limited_server();
            let client = client_with_trials(2, PUSH_TRIAL_COOLDOWN);
            let pl = PeerList::test_mock().unwrap();
            let (pid, peer) = add_peer(&pl, 7, srv.addr, false, PeerScore::INITIAL);
            let initial = score_and_online(&pl, &pid).0;
            let cache = Arc::new(GossipCache::new());
            client.circuit_breaker.record_failure(&pid);
            tokio::time::sleep(PUSH_TRIAL_COOLDOWN + Duration::from_millis(20)).await;
            assert!(
                client.circuit_breaker.begin_probe(&pid)
                    && client.circuit_breaker.would_allow(&pid)
            );
            client.send_chunk_announcement_detached(
                (&pid, &peer),
                ann,
                Some(LazyPreserialized::from_preserialized(
                    GossipRoutes::Chunk,
                    bytes::Bytes::from_static(b"{}"),
                )),
                &pl,
                Arc::clone(&cache),
                key,
            );
            let expected = usize::try_from(PUSH_BACKPRESSURE_RETRIES + 1).unwrap();
            crate::tests::util::poll_until(Duration::from_secs(8), "retries done", || {
                srv.hits.load(Ordering::SeqCst) == expected
                    && client.circuit_breaker.would_allow(&pid)
                    && client.circuit_breaker.metrics().half_open_count == 0
            })
            .await?;
            assert_eq!(srv.hits.load(Ordering::SeqCst), expected);
            assert!(!client.peer_lacks_announce(&pid) && !peer_has_data(&cache, pid));
            assert_eq!(score_and_online(&pl, &pid), (initial, false));
            assert_eq!(client.circuit_breaker.metrics().open_count, 0);
        }
        Ok(())
    }

    proptest! {
        #[test]
        fn cb_open_peers_excluded_from_candidate_set(
            cb_open_flags in proptest::collection::vec(any::<bool>(), 1..=10),
        ) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            rt.block_on(async {
                let client = test_client();
                let pl = PeerList::test_mock().unwrap();
                let (mut avail, mut filtered) = (0_usize, 0_usize);
                for (i, is_open) in cb_open_flags.iter().enumerate() {
                    let (pid, peer) = default_peer(u8::try_from(i + 1).unwrap());
                    pl.add_or_update_peer(peer, true);
                    if *is_open {
                        for _ in 0..100 {
                            client.circuit_breaker.record_failure(&pid);
                        }
                        prop_assert!(!client.circuit_breaker.would_allow(&pid));
                        filtered += 1;
                    } else {
                        avail += 1;
                    }
                }
                let (candidates, cb_filtered) = client.select_candidates_for_pull(&pl, false);
                for (pid, _) in &candidates {
                    prop_assert!(client.circuit_breaker.would_allow(pid));
                }
                prop_assert!(candidates.len() <= avail.min(5));
                prop_assert_eq!(cb_filtered, filtered);
                Ok(())
            })?;
        }
    }

    #[tokio::test]
    async fn pull_selection_preserves_recovery_trial_and_ranks_serving_peers_first() {
        // 1. Selection must not consume recovery trial on elapsed open breaker
        let client = client_with_trials(1, Duration::ZERO);
        let pl = PeerList::test_mock().unwrap();
        let (pid, peer) = default_peer(7);
        pl.add_or_update_peer(peer, true);
        client.circuit_breaker.record_failure(&pid);
        assert_eq!(
            (
                client.circuit_breaker.metrics().open_count,
                client.circuit_breaker.metrics().half_open_count
            ),
            (1, 0)
        );
        assert!(client.circuit_breaker.would_allow(&pid));
        for _ in 0..5 {
            let (cands, filtered) = client.select_candidates_for_pull(&pl, false);
            assert_eq!(filtered, 0);
            assert!(cands.iter().any(|(id, _)| id == &pid));
        }
        assert_eq!(
            (
                client.circuit_breaker.metrics().open_count,
                client.circuit_breaker.metrics().half_open_count
            ),
            (1, 0)
        );
        assert!(client.circuit_breaker.is_available(&pid));
        assert_eq!(
            (
                client.circuit_breaker.metrics().open_count,
                client.circuit_breaker.metrics().half_open_count
            ),
            (0, 1)
        );

        // 2. Serving peers rank ahead of not_gossiping; GossipDisabled demotes, Healthy restores
        const TRIALS: usize = 64;
        let client = test_client();
        let pl = PeerList::test_mock().unwrap();
        let pids: Vec<_> = (1..=6_u8)
            .map(|id| {
                let (p, item) = default_peer(id);
                pl.add_or_update_peer(item, true);
                p
            })
            .collect();
        let (serving, recovered) = (pids[0], pids[1]);
        for p in &pids[2..] {
            pl.mark_not_gossiping(p);
        }

        let dis_srv = MockHttpServer::once(
            200,
            &rejection_body(RejectionReason::GossipDisabled),
            "application/json",
        );
        assert_eq!(
            client
                .check_health(&recovered, peer_addr("127.0.0.1", dis_srv.port()), &pl)
                .await
                .unwrap(),
            PeerHealth::AnsweredNotServing
        );
        assert!(pl.is_not_gossiping(&recovered));
        for _ in 0..TRIALS {
            let (cands, filtered) = client.select_candidates_for_pull(&pl, false);
            assert_eq!((filtered, cands.len()), (0, 5));
            assert!(cands.iter().any(|(id, _)| *id == serving));
            if let Some(pos) = cands.iter().position(|(id, _)| pl.is_not_gossiping(id)) {
                assert!(cands[..pos].iter().all(|(id, _)| !pl.is_not_gossiping(id)));
            }
        }

        let ok_srv = MockHttpServer::once_json(&GossipResponse::Accepted(true));
        assert_eq!(
            client
                .check_health(&recovered, peer_addr("127.0.0.1", ok_srv.port()), &pl)
                .await
                .unwrap(),
            PeerHealth::Healthy
        );
        assert!(!pl.is_not_gossiping(&recovered));
        for _ in 0..TRIALS {
            let (cands, filtered) = client.select_candidates_for_pull(&pl, false);
            assert_eq!((filtered, cands.len()), (0, 5));
            assert!(cands.iter().any(|(id, _)| *id == serving));
            assert!(cands.iter().any(|(id, _)| *id == recovered));
        }
    }

    #[rstest]
    #[case::handshake_required(
        RejectionReason::HandshakeRequired(None),
        8,
        PeerHealth::AnsweredNotServing,
        true
    )]
    #[case::rate_limited(RejectionReason::RateLimited, 8, PeerHealth::AnsweredNotServing, true)]
    #[case::chain_id_mismatch(RejectionReason::ChainIdMismatch, 5, PeerHealth::Unhealthy, false)]
    #[tokio::test]
    async fn repeated_health_rejections_breaker_behavior(
        #[case] reason: RejectionReason,
        #[case] count: u32,
        #[case] expected_health: PeerHealth,
        #[case] expect_available: bool,
    ) {
        let client = prod_client();
        let pl = PeerList::test_mock().unwrap();
        let pid = IrysPeerId::from([9_u8; 20]);
        let body = rejection_body(reason);
        let srv = MockHttpServer::router(move |_| (200, body.clone(), "application/json"));
        let addr = peer_addr("127.0.0.1", srv.port());
        for _ in 0..count {
            assert_eq!(
                client.check_health(&pid, addr, &pl).await.unwrap(),
                expected_health
            );
        }
        assert_eq!(client.circuit_breaker.is_available(&pid), expect_available);
    }

    #[tokio::test]
    async fn open_breaker_health_recovery_threshold_and_hydrate_invariants() {
        for (id, body, expected_health, expect_not_gossiping) in [
            (
                40_u8,
                json_body(&GossipResponse::Accepted(true)),
                PeerHealth::Healthy,
                false,
            ),
            (
                41,
                rejection_body(RejectionReason::GossipDisabled),
                PeerHealth::AnsweredNotServing,
                true,
            ),
            (
                50,
                rejection_body(RejectionReason::RateLimited),
                PeerHealth::AnsweredNotServing,
                false,
            ),
            (
                51,
                rejection_body(RejectionReason::HandshakeRequired(None)),
                PeerHealth::AnsweredNotServing,
                false,
            ),
        ] {
            let client = prod_client();
            let pl = PeerList::test_mock().unwrap();
            let pid = IrysPeerId::from([id; 20]);
            open_breaker(&client, &pid);
            let srv = MockHttpServer::once(200, &body, "application/json");
            let health = client
                .check_health(&pid, peer_addr("127.0.0.1", srv.port()), &pl)
                .await
                .unwrap();
            assert_eq!(health, expected_health);
            assert_eq!(pl.is_not_gossiping(&pid), expect_not_gossiping);
            assert_breaker_closed(&client, &pid);
        }

        // 4 failures stay closed; 5th failure from ChainIdMismatch trips breaker
        let client = prod_client();
        let pl = PeerList::test_mock().unwrap();
        let pid = IrysPeerId::from([42_u8; 20]);
        for _ in 0..4 {
            client.circuit_breaker.record_failure(&pid);
        }
        assert!(client.circuit_breaker.would_allow(&pid));
        let srv = MockHttpServer::once(
            200,
            &rejection_body(RejectionReason::ChainIdMismatch),
            "application/json",
        );
        assert_eq!(
            client
                .check_health(&pid, peer_addr("127.0.0.1", srv.port()), &pl)
                .await
                .unwrap(),
            PeerHealth::Unhealthy
        );
        assert!(
            !client.circuit_breaker.would_allow(&pid)
                && client.circuit_breaker.metrics().open_count == 1
        );

        // Hydrate marks CB-open peer offline while preserving enumerability and recovery
        let client = test_client();
        let pl = PeerList::test_mock().unwrap();
        let (pid, _) = add_peer(
            &pl,
            0x55,
            SocketAddr::from(([127, 0, 0, 1], get_free_port())),
            true,
            PeerScore::INITIAL,
        );
        for _ in 0..100 {
            client.circuit_breaker.record_failure(&pid);
        }
        assert!(!client.circuit_breaker.is_available(&pid));
        client.hydrate_peers_online_status(&pl).await;
        assert!(!pl.get_peer(&pid).unwrap().is_online);
        assert!(
            pl.all_peers_sorted_by_score()
                .iter()
                .any(|(id, _)| id == &pid)
        );
        client.circuit_breaker.record_success(&pid);
        assert!(client.circuit_breaker.is_available(&pid));
    }

    #[tokio::test]
    async fn hydrate_concurrency_budget_and_cursor_advancement() {
        // 1. Concurrent probing of 20 unreachable peers finishes well under 5 * timeout
        let timeout = Duration::from_millis(300);
        let client = test_client_timeout(timeout);
        let pl = PeerList::test_mock().unwrap();
        for i in 0..20_u16 {
            pl.add_or_update_peer(unreachable_peer((i + 1) as u8, 8000 + i, true).1, true);
        }
        let start = Instant::now();
        client.hydrate_peers_online_status(&pl).await;
        assert!(start.elapsed() < timeout * 5, "got {:?}", start.elapsed());

        // 2. Budget expiry keeps resolved status and leaves unresolved peers at prior status
        const TEST_BUDGET: Duration = Duration::from_millis(300);
        let client = test_client_timeout(Duration::from_secs(11));
        let pl = PeerList::test_mock().unwrap();
        let fast_srv = MockHttpServer::once_json(&GossipResponse::Accepted(true));
        let (fast_id, _) = add_peer(&pl, 200, fast_srv.addr, false, PeerScore::INITIAL);
        let (slow_id, slow_peer) = unreachable_peer(201, 9_000, true);
        pl.add_or_update_peer(slow_peer, true);
        let t0 = Instant::now();
        client
            .hydrate_peers_online_status_within(&pl, TEST_BUDGET, Duration::ZERO)
            .await;
        assert!(t0.elapsed() >= TEST_BUDGET && t0.elapsed() < Duration::from_secs(5));
        assert!(
            pl.get_peer(&fast_id).unwrap().is_online && pl.get_peer(&slow_id).unwrap().is_online
        );

        // 3. Cursor advances past a full concurrency window of stalled listeners to reach tail peer
        let client = test_client_timeout(Duration::from_secs(11));
        let pl = PeerList::test_mock().unwrap();
        let stalled: Vec<_> = (0..HYDRATE_HEALTH_CHECK_CONCURRENCY)
            .map(|i| {
                let l = TcpListener::bind("127.0.0.1:0").unwrap();
                add_peer(
                    &pl,
                    (i + 1) as u8,
                    l.local_addr().unwrap(),
                    true,
                    PeerScore::INITIAL + 10,
                );
                l
            })
            .collect();
        let (tail_id, _) = add_peer(
            &pl,
            240,
            FakeGossipServer::new().spawn(),
            false,
            PeerScore::INITIAL,
        );
        client
            .hydrate_peers_online_status_within(&pl, TEST_BUDGET, Duration::ZERO)
            .await;
        assert!(!pl.get_peer(&tail_id).unwrap().is_online);
        client
            .hydrate_peers_online_status_within(&pl, TEST_BUDGET, Duration::ZERO)
            .await;
        assert!(pl.get_peer(&tail_id).unwrap().is_online);
        drop(stalled);
    }

    #[tokio::test]
    async fn hydrate_flags_reputation_invariance_and_pass_skipping() {
        // 1. Healthy, failing, HandshakeRequired, and ChainIdMismatch update online flags without touching score
        let client = test_client_timeout(Duration::from_millis(200));
        let pl = PeerList::test_mock().unwrap();
        let ok_srv = MockHttpServer::once_json(&GossipResponse::Accepted(true));
        let (ok_id, _) = add_peer(&pl, 220, ok_srv.addr, false, PeerScore::INITIAL);
        let (fail_id, fail_peer) = unreachable_peer(221, 9_100, true);
        pl.add_or_update_peer(fail_peer, true);
        let hs_srv = MockHttpServer::once(
            200,
            &rejection_body(RejectionReason::HandshakeRequired(None)),
            "application/json",
        );
        let (hs_id, _) = add_peer(&pl, 230, hs_srv.addr, false, PeerScore::INITIAL);
        let rej_srv = MockHttpServer::once(
            200,
            &rejection_body(RejectionReason::ChainIdMismatch),
            "application/json",
        );
        let (rej_id, _) = add_peer(&pl, 231, rej_srv.addr, true, PeerScore::INITIAL);

        client
            .hydrate_peers_online_status_within(&pl, Duration::from_secs(5), Duration::ZERO)
            .await;
        for (pid, expected_online) in [
            (ok_id, true),
            (fail_id, false),
            (hs_id, true),
            (rej_id, false),
        ] {
            assert_eq!(
                score_and_online(&pl, &pid),
                (PeerScore::INITIAL, expected_online)
            );
        }

        // 2. Freshness window skip + control
        let client = test_client_timeout(Duration::from_millis(200));
        let pl = PeerList::test_mock().unwrap();
        let (pid, _) = add_peer(
            &pl,
            240,
            FakeGossipServer::new().spawn(),
            false,
            PeerScore::INITIAL,
        );
        client
            .hydrate_peers_online_status_within(&pl, Duration::from_secs(5), Duration::ZERO)
            .await;
        assert!(pl.get_peer(&pid).unwrap().is_online);
        pl.set_is_online_by_peer_id(&pid, false);
        client
            .hydrate_peers_online_status_within(
                &pl,
                Duration::from_secs(5),
                Duration::from_secs(30),
            )
            .await;
        assert!(!pl.get_peer(&pid).unwrap().is_online);
        client
            .hydrate_peers_online_status_within(&pl, Duration::from_secs(5), Duration::ZERO)
            .await;
        assert!(pl.get_peer(&pid).unwrap().is_online);

        // 3. Concurrent in-flight pass is skipped immediately
        let slow = test_client_timeout(Duration::from_secs(11));
        let pl2 = PeerList::test_mock().unwrap();
        pl2.add_or_update_peer(unreachable_peer(241, 9_200, true).1, true);
        let first = slow.hydrate_peers_online_status_within(
            &pl2,
            Duration::from_millis(600),
            Duration::ZERO,
        );
        let second = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let t0 = Instant::now();
            slow.hydrate_peers_online_status_within(
                &pl2,
                Duration::from_millis(600),
                Duration::ZERO,
            )
            .await;
            t0.elapsed()
        };
        let (_, elapsed) = tokio::join!(first, second);
        assert!(elapsed < Duration::from_millis(100), "took {elapsed:?}");
    }

    fn signed_v2_header() -> Arc<IrysBlockHeader> {
        let mut h = match new_mock_signed_header() {
            IrysBlockHeader::V1(inner) => IrysBlockHeader::V2(inner),
            IrysBlockHeader::V2(_) => unreachable!(),
        };
        let chunk = vec![0xA5; 32];
        h.poa.ledger_id = Some(irys_types::DataLedger::Publish.into());
        h.poa.tx_path = Some(Base64(vec![1; 16]));
        h.poa.data_path = Some(Base64(vec![2; 16]));
        h.chunk_hash = H256::from(hash_sha256(&chunk));
        h.poa.chunk = Some(Base64(chunk));
        h.vdf_limiter_info.global_step_number = 1;
        h.vdf_limiter_info.steps = irys_types::H256List(vec![H256::zero()]);
        h.test_sign();
        Arc::new(h)
    }

    fn changed_chunk(header: &IrysBlockHeader) -> Arc<IrysBlockHeader> {
        let mut c = header.clone();
        c.poa.chunk = Some(Base64(vec![0x5A; 32]));
        let consensus = ConsensusConfig::testing();
        assert!(
            c.is_signature_valid(consensus.chain_id)
                && !c.is_signature_and_poa_chunk_valid(&consensus)
        );
        Arc::new(c)
    }

    #[tokio::test]
    async fn requested_header_transaction_and_payload_validation() {
        let client = five_sec_prod_client();
        let pl = PeerList::test_mock().unwrap();

        let make_hdr = |n: u8| {
            let mut h = new_mock_signed_header();
            h.height = u64::from(n);
            h.test_sign();
            Arc::new(h)
        };
        let (h1, h2) = (make_hdr(1), make_hdr(2));
        assert_eq!(
            client
                .requested_block_header(h1.block_hash, GossipDataV2::BlockHeader(Arc::clone(&h1)))
                .unwrap(),
            h1
        );
        assert!(matches!(
            client
                .requested_block_header(h1.block_hash, GossipDataV2::BlockHeader(Arc::clone(&h2))),
            Err(PeerNetworkError::UnexpectedData(_))
        ));
        assert!(GossipClient::ensure_requested_block_header(h1.block_hash, &h1).is_ok());
        assert!(matches!(
            GossipClient::ensure_requested_block_header(h2.block_hash, &h1),
            Err(PeerNetworkError::UnexpectedData(_))
        ));

        // Single-peer header pull: wrong hash & changed V2 PoA chunk both reject and lower score
        let srv_wrong = FakeGossipServer::new();
        let ret = Arc::clone(&h2);
        srv_wrong.set_on_pull_data_request(move |_| {
            GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&ret))))
        });
        let p1 = peer_list_item(0x71, srv_wrong.spawn(), true, PeerScore::INITIAL);
        pl.add_or_update_peer(p1.clone(), true);
        assert!(matches!(
            client
                .pull_block_header_from_peer(h1.block_hash, &(p1.peer_id, p1.clone()), &pl)
                .await,
            Err(PeerNetworkError::UnexpectedData(_))
        ));
        assert!(score_and_online(&pl, &p1.peer_id).0 < PeerScore::INITIAL);

        let honest = signed_v2_header();
        let changed = changed_chunk(&honest);
        let srv_poa = FakeGossipServer::new();
        srv_poa.set_on_pull_data_request(move |_| {
            GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&changed))))
        });
        let p2 = peer_list_item(0x72, srv_poa.spawn(), true, PeerScore::INITIAL);
        pl.add_or_update_peer(p2.clone(), true);
        let err = client
            .pull_block_header_from_peer(honest.block_hash, &(p2.peer_id, p2.clone()), &pl)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .contains("Invalid block signature or PoA chunk")
        );
        assert!(score_and_online(&pl, &p2.peer_id).0 < PeerScore::INITIAL);

        // Transaction pull: wrong id lowers score; valid accepted; tampered sig rejected
        let sign_tx = |b: u8| {
            let cfg = ConsensusConfig::testing();
            let mut tx = DataTransactionHeader::new(&cfg);
            tx.anchor = H256::repeat_byte(b);
            tx.sign(&IrysSigner::random_signer(&cfg)).unwrap()
        };
        let (req_tx, other_tx, valid_tx, mut bad_tx) =
            (sign_tx(1), sign_tx(2), sign_tx(3), sign_tx(4));
        bad_tx.anchor = H256::repeat_byte(5);
        let (req_id, valid_id, bad_id) = (req_tx.id, valid_tx.id, bad_tx.id);
        let srv_tx = FakeGossipServer::new();
        srv_tx.set_on_pull_data_request(move |r| {
            let tx = match r {
                GossipDataRequestV2::Transaction(id) if id == req_id => other_tx.clone(),
                GossipDataRequestV2::Transaction(id) if id == valid_id => valid_tx.clone(),
                GossipDataRequestV2::Transaction(id) if id == bad_id => bad_tx.clone(),
                other => panic!("unexpected: {other:?}"),
            };
            GossipResponse::Accepted(Some(GossipDataV2::Transaction(tx)))
        });
        let p3 = peer_list_item(0x73, srv_tx.spawn(), true, PeerScore::INITIAL);
        pl.add_or_update_peer(p3.clone(), true);
        assert!(matches!(
            client
                .pull_transaction_from_peer(req_id, &(p3.peer_id, p3.clone()), &pl)
                .await,
            Err(PeerNetworkError::UnexpectedData(_))
        ));
        assert!(score_and_online(&pl, &p3.peer_id).0 < PeerScore::INITIAL);
        assert!(
            client
                .pull_transaction_from_peer(valid_id, &(p3.peer_id, p3.clone()), &pl)
                .await
                .is_ok()
        );
        assert!(matches!(
            client
                .pull_transaction_from_peer(bad_id, &(p3.peer_id, p3), &pl)
                .await,
            Err(PeerNetworkError::UnexpectedData(_))
        ));

        // Execution payload hash match / mismatch
        let mk_evm = |number| Block {
            header: Header {
                number,
                ..Default::default()
            },
            body: Default::default(),
        };
        let b1 = mk_evm(1);
        assert_eq!(
            GossipClient::requested_execution_payload(
                b1.hash_slow(),
                GossipDataV2::ExecutionPayload(b1.clone())
            )
            .unwrap(),
            b1
        );
        assert!(matches!(
            GossipClient::requested_execution_payload(
                b1.hash_slow(),
                GossipDataV2::ExecutionPayload(mk_evm(2))
            ),
            Err(PeerNetworkError::UnexpectedData(_))
        ));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn network_pull_uses_an_honest_v2_header_after_a_changed_chunk() {
        let honest = signed_v2_header();
        let changed = changed_chunk(&honest);
        let pl = PeerList::test_mock().unwrap();

        let bad_srv = FakeGossipServer::new();
        bad_srv.set_on_pull_data_request(move |_| {
            GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&changed))))
        });
        let bad_peer = peer_list_item(0x73, bad_srv.spawn(), true, PeerScore::INITIAL);
        pl.add_or_update_peer(bad_peer.clone(), true);

        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let (obs, bad_id) = (pl.clone(), bad_peer.peer_id);
        tokio::spawn(async move {
            tokio::time::timeout(Duration::from_secs(5), async {
                while score_and_online(&obs, &bad_id).0 >= PeerScore::INITIAL {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("penalized");
            tx.send(()).unwrap();
        });

        let (served, rx) = (Arc::clone(&honest), Arc::new(std::sync::Mutex::new(rx)));
        let good_srv = FakeGossipServer::new();
        good_srv.set_on_pull_data_request(move |_| {
            rx.lock().unwrap().recv().unwrap();
            GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&served))))
        });
        let good_peer = peer_list_item(0x74, good_srv.spawn(), true, PeerScore::INITIAL);
        pl.add_or_update_peer(good_peer.clone(), true);

        let (src, pulled) = five_sec_prod_client()
            .pull_block_header_from_network(honest.block_hash, false, &pl)
            .await
            .unwrap();
        assert_eq!((src, pulled), (good_peer.peer_id, honest));
        assert!(score_and_online(&pl, &bad_peer.peer_id).0 < PeerScore::INITIAL);
        assert!(score_and_online(&pl, &good_peer.peer_id).0 >= PeerScore::INITIAL);
    }

    #[tokio::test(start_paused = true)]
    async fn handle_peer_pull_response_and_handshake_retry_scenarios() {
        let identity = |data: GossipDataV2| match data {
            GossipDataV2::BlockHeader(h) => Ok(h),
            _ => Err(PeerNetworkError::UnexpectedData("expected header".into())),
        };
        let hs_req = || {
            Ok(GossipResponse::Rejected(
                RejectionReason::HandshakeRequired(Some(
                    HandshakeRequirementReason::RequestOriginIsNotInThePeerList,
                )),
            ))
        };

        let peer = default_peer(2);
        let pl = PeerList::test_mock().unwrap();
        pl.add_or_update_peer(peer.1.clone(), true);
        let req = GossipDataRequestV2::BlockHeader(H256::zero());
        let header = Arc::new(IrysBlockHeader::default());

        assert!(matches!(
            GossipClient::handle_peer_pull_response(Ok(GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(Arc::clone(&header))))), &req, &peer, &pl, identity, 0).await,
            PeerPullOutcome::Ok((id, _)) if id == peer.0
        ));
        assert!(matches!(
            GossipClient::handle_peer_pull_response(
                Ok(GossipResponse::Accepted(None)),
                &req,
                &peer,
                &pl,
                identity,
                0
            )
            .await,
            PeerPullOutcome::Err(_)
        ));
        assert!(matches!(
            GossipClient::handle_peer_pull_response(hs_req(), &req, &peer, &pl, identity, 0).await,
            PeerPullOutcome::RetryAfterHandshake
        ));
        assert!(matches!(
            GossipClient::handle_peer_pull_response(hs_req(), &req, &peer, &pl, identity, 1).await,
            PeerPullOutcome::Err(_)
        ));
        assert!(matches!(
            GossipClient::handle_peer_pull_response(
                Ok(GossipResponse::Rejected(RejectionReason::GossipDisabled)),
                &req,
                &peer,
                &pl,
                identity,
                0
            )
            .await,
            PeerPullOutcome::Err(_)
        ));
        assert!(pl.peer_by_id(&peer.0).unwrap().is_online);
        assert!(matches!(
            GossipClient::handle_peer_pull_response(
                Err(GossipError::Network("reset".into())),
                &req,
                &peer,
                &pl,
                identity,
                0
            )
            .await,
            PeerPullOutcome::Err(_)
        ));

        let client = test_client();
        let h = Arc::clone(&header);
        let (pid, _) = client
            .pull_with_handshake_retry(req.clone(), &peer, &pl, identity, || {
                let h = Arc::clone(&h);
                async move { Ok(GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(h)))) }
            })
            .await
            .unwrap();
        assert_eq!(pid, peer.0);

        let calls = Arc::new(AtomicU32::new(0));
        let (calls_cb, h) = (Arc::clone(&calls), Arc::clone(&header));
        assert!(
            client
                .pull_with_handshake_retry(req.clone(), &peer, &pl, identity, move || {
                    let (n, h) = (calls_cb.fetch_add(1, Ordering::SeqCst), Arc::clone(&h));
                    async move {
                        if n == 0 {
                            hs_req()
                        } else {
                            Ok(GossipResponse::Accepted(Some(GossipDataV2::BlockHeader(h))))
                        }
                    }
                })
                .await
                .is_ok()
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(
            client
                .pull_with_handshake_retry(req.clone(), &peer, &pl, identity, || async { hs_req() })
                .await
                .is_err()
        );
        assert!(
            client
                .pull_with_handshake_retry(req, &peer, &pl, identity, || async {
                    Err(GossipError::Network("refused".into()))
                })
                .await
                .is_err()
        );
    }
}
