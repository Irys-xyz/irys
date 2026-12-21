#![allow(
    clippy::module_name_repetitions,
    reason = "I have no idea how to name this module to satisfy this lint"
)]
use crate::block_pool::CriticalBlockPoolError;
use crate::types::GossipRoutes;
use crate::wire_types::{
    self, DataTransactionHeader, GossipResponse, HandshakeRequirementReason, IrysBlockHeader,
    RejectionReason, rejected_v2_json,
};
use crate::{
    gossip_data_handler::GossipDataHandler,
    types::{GossipError, GossipResult, InternalGossipError, InvalidDataError},
};
use actix_web::{
    App, HttpResponse, HttpServer,
    body::{EitherBody, MessageBody},
    dev::{HttpServiceFactory, Server, ServiceRequest, ServiceResponse},
    http::header::{CONTENT_ENCODING, ContentType},
    middleware::{Next, from_fn},
    web::{self, Data},
};
use irys_actors::{block_discovery::BlockDiscoveryFacade, mempool_service::MempoolFacade};
use irys_domain::{PeerList, ScoreDecreaseReason, get_node_info};
use irys_types::v2::GossipDataRequestV2;
use irys_types::{
    BlockBody, BlockIndexItem, BlockIndexQuery, CommitmentTransaction, ConsensusConfig,
    DEFAULT_BLOCK_INDEX_QUERY_LIMIT, GossipRequestV2, IngressProof, IrysAddress, IrysPeerId,
    MAX_BLOCK_INDEX_QUERY_LIMIT, NodeInfo, PeerAddress, PeerListItem, PeerScore, ProtocolVersion,
    UnixTimestamp, UnpackedChunk, parse_user_agent,
};
use rand::prelude::SliceRandom as _;
use reth_ethereum_primitives::Block;
use std::net::{IpAddr, TcpListener};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio_util::sync::CancellationToken;
use tracing::{Instrument as _, debug, error, info, warn};
use tracing_actix_web::TracingLogger;

/// Default deduplication window for data requests.
/// Prevents rapid duplicate requests within this time window.
const DEFAULT_DUPLICATE_REQUEST_WINDOW: Duration = Duration::from_secs(10);

/// How long a chunk push waits before answering `RateLimited`.
/// The sender's gossip client times out at 5s and treats that as a dead peer.
/// Packing can outlive this budget; the write keeps running after the answer.
const CHUNK_GOSSIP_REPLY_BUDGET: Duration = Duration::from_secs(4);

// ============================================================================
// Temporary 1-release rolling-upgrade compatibility shim (V1 read-only GETs)
//
// Un-upgraded peers hardcode `GET /gossip/info`, `GET /gossip/block-index`,
// and `GET /gossip/peer-list` using the V1 wire schemas. Keep these three
// read-only routes until the network has rolled past V2-only peers; all other
// V1 routes remain removed and `/gossip/protocol_version` still returns `[2]`.
// ============================================================================

/// V1 wire schema for `GET /gossip/info`.
///
/// Unlike [`wire_types::NodeInfoV2`], `peerCount` is serialized as a bare JSON
/// integer (not a string); all other numeric fields use string encoding.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct NodeInfoV1Shim {
    version: String,
    peer_count: u64,
    #[serde(with = "irys_types::string_u64")]
    chain_id: u64,
    #[serde(with = "irys_types::string_u64")]
    height: u64,
    block_hash: irys_types::H256,
    #[serde(with = "irys_types::string_u64")]
    block_index_height: u64,
    block_index_hash: irys_types::H256,
    #[serde(with = "irys_types::string_u64")]
    pending_blocks: u64,
    is_syncing: bool,
    #[serde(with = "irys_types::string_u64")]
    current_sync_height: u64,
    #[serde(with = "irys_types::string_u64")]
    uptime_secs: u64,
    mining_address: IrysAddress,
    cumulative_difficulty: irys_types::U256,
}

impl From<NodeInfo> for NodeInfoV1Shim {
    fn from(src: NodeInfo) -> Self {
        Self {
            version: src.version,
            peer_count: src.peer_count,
            chain_id: src.chain_id,
            height: src.height,
            block_hash: src.block_hash,
            block_index_height: src.block_index_height,
            block_index_hash: src.block_index_hash,
            pending_blocks: src.pending_blocks,
            is_syncing: src.is_syncing,
            current_sync_height: src.current_sync_height,
            uptime_secs: src.uptime_secs,
            mining_address: src.mining_address,
            cumulative_difficulty: src.cumulative_difficulty,
        }
    }
}

/// V1 wire schema for `GET /gossip/block-index`.
///
/// Unlike [`wire_types::BlockIndexItemV2`], includes `num_ledgers` and sorts
/// `ledgers` in `DataLedger` positional order for pre-V2 peers.
#[derive(Debug, Clone, serde::Serialize)]
struct BlockIndexItemV1Shim {
    block_hash: irys_types::H256,
    num_ledgers: u8,
    #[serde(serialize_with = "serialize_ledgers_positional_v1")]
    ledgers: Vec<wire_types::LedgerIndexItem>,
}

impl From<BlockIndexItem> for BlockIndexItemV1Shim {
    fn from(src: BlockIndexItem) -> Self {
        Self {
            block_hash: src.block_hash,
            num_ledgers: src.num_ledgers,
            ledgers: src.ledgers.into_iter().map(Into::into).collect(),
        }
    }
}

fn serialize_ledgers_positional_v1<S>(
    ledgers: &[wire_types::LedgerIndexItem],
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    use serde::ser::SerializeSeq as _;

    let mut sorted: Vec<&wire_types::LedgerIndexItem> = ledgers.iter().collect();
    sorted.sort_by_key(|l| l.ledger as u32);

    let mut seq = serializer.serialize_seq(Some(sorted.len()))?;
    for item in sorted {
        seq.serialize_element(item)?;
    }
    seq.end()
}

/// Handshake `peers` payload: unique advertised addresses, then shuffle+cap.
fn handshake_peer_addresses(peer_list: &PeerList, cap: usize) -> Vec<PeerAddress> {
    let mut peers = peer_list.all_known_peers();
    peers.shuffle(&mut rand::thread_rng());
    if peers.len() > cap {
        peers.truncate(cap);
    }
    peers
}

#[derive(Debug)]
pub struct GossipServer<M, B>
where
    M: MempoolFacade,
    B: BlockDiscoveryFacade,
{
    data_handler: Arc<GossipDataHandler<M, B>>,
    peer_list: PeerList,
    chunk_semaphore: Arc<tokio::sync::Semaphore>,
    actix_workers: usize,
    /// Cancelling this token requests a controlled node shutdown. Used by the
    /// `FatalCacheCorruption` path so a poisoned local cache stops serving
    /// blocks instead of running on while penalising innocent peers.
    shutdown_token: CancellationToken,
}

impl<M, B> Clone for GossipServer<M, B>
where
    M: MempoolFacade,
    B: BlockDiscoveryFacade,
{
    fn clone(&self) -> Self {
        Self {
            data_handler: self.data_handler.clone(),
            peer_list: self.peer_list.clone(),
            chunk_semaphore: self.chunk_semaphore.clone(),
            actix_workers: self.actix_workers,
            shutdown_token: self.shutdown_token.clone(),
        }
    }
}

/// Render a [`RejectionReason`] in the V2 wire envelope so the
/// `HandshakeRequired` diagnostic payload survives on the wire.
fn rejection_response(reason: RejectionReason) -> HttpResponse {
    HttpResponse::Ok().json(rejected_v2_json(reason))
}

/// A cache miss is `Accepted(None)`. A local failure is not: the fetcher
/// would treat that as the peer no longer holding the chunk.
fn chunk_fetch_response(
    result: GossipResult<Option<UnpackedChunk>>,
) -> GossipResponse<Option<UnpackedChunk>> {
    match result {
        Ok(maybe) => GossipResponse::Accepted(maybe),
        Err(GossipError::RateLimited) => GossipResponse::Rejected(RejectionReason::RateLimited),
        Err(error) => {
            warn!(%error, "chunk fetch failed");
            GossipResponse::Rejected(RejectionReason::InvalidData)
        }
    }
}

/// A local failure is a server error, not an empty whitelist: an empty list
/// would replace the caller's whitelist. The fetcher moves on to its next peer.
fn stake_and_pledge_whitelist_response(result: GossipResult<Vec<IrysAddress>>) -> HttpResponse {
    match result {
        Ok(whitelist) => HttpResponse::Ok().json(GossipResponse::Accepted(whitelist)),
        Err(error) => {
            tracing::error!("Failed to get the stake and pledge whitelist: {error}");
            HttpResponse::InternalServerError().finish()
        }
    }
}

/// Maps `handle_get_data` / `handle_get_data_sync` errors to HTTP responses.
fn map_data_request_error(error: GossipError, rate_limit_log: &str) -> HttpResponse {
    if matches!(error, GossipError::RateLimited) {
        debug!("{rate_limit_log}");
        HttpResponse::Ok().json(GossipResponse::<()>::Rejected(RejectionReason::RateLimited))
    } else {
        error!("Failed to handle get data request: {}", error);
        HttpResponse::Ok().json(GossipResponse::<()>::Rejected(RejectionReason::InvalidData))
    }
}

impl<M, B> GossipServer<M, B>
where
    M: MempoolFacade,
    B: BlockDiscoveryFacade,
{
    pub fn new(
        gossip_server_data_handler: Arc<GossipDataHandler<M, B>>,
        peer_list: PeerList,
        max_concurrent_chunks: usize,
        actix_workers: usize,
        shutdown_token: CancellationToken,
    ) -> Self {
        let effective_limit = if max_concurrent_chunks == 0 {
            warn!("max_concurrent_gossip_chunks is 0, treating as unlimited");
            tokio::sync::Semaphore::MAX_PERMITS
        } else {
            max_concurrent_chunks
        };
        Self {
            data_handler: gossip_server_data_handler,
            peer_list,
            chunk_semaphore: Arc::new(tokio::sync::Semaphore::new(effective_limit)),
            actix_workers,
            shutdown_token,
        }
    }

    /// Core V2 peer check - uses peer_id as primary identifier and verifies
    /// that miner_address and origin IP match what we have stored.
    fn check_peer_v2_reason(
        peer_list: &PeerList,
        req: &actix_web::HttpRequest,
        peer_id: IrysPeerId,
        miner_address: IrysAddress,
    ) -> Result<PeerListItem, RejectionReason> {
        let Some(peer_address) = req.peer_addr() else {
            warn!("Failed to get peer address from gossip POST request");
            return Err(RejectionReason::UnableToVerifyOrigin);
        };

        // Look up by peer_id first; fall back to miner_address so a peer that
        // rotated its peer_id gets the mismatch diagnostic and triggers re-handshake.
        let Some(peer) = peer_list
            .peer_by_id(&peer_id)
            .or_else(|| peer_list.peer_by_mining_address(&miner_address))
        else {
            debug!(
                peer_id = %peer_id,
                miner_address = %miner_address,
                peer_ip = %peer_address.ip(),
                "Rejecting gossip: unknown peer requires handshake"
            );
            return Err(RejectionReason::HandshakeRequired(Some(
                HandshakeRequirementReason::MinerAddressIsUnknown,
            )));
        };

        let mismatch = RejectionReason::HandshakeRequired(Some(
            HandshakeRequirementReason::RequestOriginDoesNotMatchExpected,
        ));

        // Verify IP address matches
        if peer.address.gossip.ip() != peer_address.ip() {
            debug!(
                peer_id = %peer_id,
                miner_address = %miner_address,
                expected_ip = %peer.address.gossip.ip(),
                actual_ip = %peer_address.ip(),
                "Rejecting gossip: IP mismatch requires handshake"
            );
            return Err(mismatch);
        }

        // Verify peer_id matches the stored one
        if peer.peer_id != peer_id {
            warn!(
                stored_peer_id = %peer.peer_id,
                received_peer_id = %peer_id,
                miner_address = %miner_address,
                "Peer ID mismatch - peer may have changed their peer_id, requires handshake"
            );
            return Err(mismatch);
        }

        if peer.mining_address != miner_address {
            warn!(
                peer_id = %peer_id,
                stored_miner_address = %peer.mining_address,
                received_miner_address = %miner_address,
                "Miner address mismatch - peer may have changed their mining address, requires handshake"
            );
            return Err(mismatch);
        }

        Ok(peer)
    }

    /// Check peer for V2 requests - uses peer_id as primary identifier
    /// Also verifies that miner_address and source IP match what we have stored.
    ///
    /// Rejections are emitted via [`rejected_v2_json`] so the
    /// `HandshakeRequired` diagnostic survives the wire.
    fn check_peer_v2(
        peer_list: &PeerList,
        req: &actix_web::HttpRequest,
        peer_id: IrysPeerId,
        miner_address: IrysAddress,
    ) -> Result<PeerListItem, HttpResponse> {
        Self::check_peer_v2_reason(peer_list, req, peer_id, miner_address)
            .map_err(rejection_response)
    }

    /// Common admission gate for V2 gossip push routes: checks reception
    /// toggle, authenticates the sending peer via [`Self::check_peer_v2`], and
    /// marks it online.
    fn admit_gossip_request<T>(
        server: &Data<Self>,
        req: &actix_web::HttpRequest,
        v2_request: GossipRequestV2<T>,
        describe_ignored: impl FnOnce(&T) -> String,
    ) -> Result<(GossipRequestV2<T>, std::net::SocketAddr), HttpResponse> {
        if !server.data_handler.sync_state.is_gossip_reception_enabled() {
            let node_id = server.data_handler.gossip_client.mining_address;
            warn!(
                "Node {}: Gossip reception is disabled, ignoring {}",
                node_id,
                describe_ignored(&v2_request.data)
            );
            return Err(HttpResponse::Ok().json(GossipResponse::<()>::Rejected(
                RejectionReason::GossipDisabled,
            )));
        }

        Self::check_peer_v2(
            &server.peer_list,
            req,
            v2_request.peer_id,
            v2_request.miner_address,
        )?;
        let peer_addr = req
            .peer_addr()
            .ok_or_else(|| rejection_response(RejectionReason::UnableToVerifyOrigin))?;
        server
            .peer_list
            .set_is_online_by_peer_id(&v2_request.peer_id, true);
        Ok((v2_request, peer_addr))
    }

    /// Runs a synchronous gossip push handler and maps any error into the
    /// appropriate rejection/penalty response.
    async fn run_sync_push<Fut>(
        server: &Data<Self>,
        source_peer_id: IrysPeerId,
        context: &str,
        op: Fut,
    ) -> HttpResponse
    where
        Fut: std::future::Future<Output = GossipResult<()>>,
    {
        let is_syncing = server.data_handler.sync_state.is_syncing();
        if let Err(error) = op.await {
            return Self::rejection_response_for_error(
                &error,
                &source_peer_id,
                &server.peer_list,
                is_syncing,
                context,
                &server.shutdown_token,
                &server.data_handler.config.consensus,
            );
        }
        debug!("Gossip data handled");
        HttpResponse::Ok().json(GossipResponse::Accepted(()))
    }

    // ============================================================================
    // V2 Gossip Push Handlers
    // ============================================================================

    async fn handle_chunk(
        server: Data<Self>,
        unpacked_chunk_json: web::Json<GossipRequestV2<UnpackedChunk>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let (v2_request, _) =
            match Self::admit_gossip_request(&server, &req, unpacked_chunk_json.0, |chunk| {
                let chunk_key = chunk.chunk_key(&server.data_handler.config.data_tree_geometry());
                format!("chunk {chunk_key:?}")
            }) {
                Ok(admitted) => admitted,
                Err(response) => return response,
            };
        Self::drive_chunk_request(&server, v2_request).await
    }

    /// Admit one chunk push. The semaphore covers only the reply budget.
    /// When packing is still running at the deadline, the HTTP answer is
    /// `RateLimited` and the task keeps the write. Dropping the `JoinHandle`
    /// detaches that task; it does not cancel it.
    async fn drive_chunk_request(
        server: &Data<Self>,
        v2_request: GossipRequestV2<UnpackedChunk>,
    ) -> HttpResponse {
        let source_peer_id = v2_request.peer_id;
        let permit = match server.chunk_semaphore.clone().try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                return HttpResponse::Ok()
                    .json(GossipResponse::<()>::Rejected(RejectionReason::RateLimited));
            }
        };
        // Snapshot is_syncing before the await so the anchor-penalty decision
        // reflects node state at message acceptance, not at error observation.
        let is_syncing = server.data_handler.sync_state.is_syncing();
        let data_handler = server.data_handler.clone();
        let peer_list = server.peer_list.clone();
        let shutdown_token = server.shutdown_token.clone();
        let mut join = tokio::spawn(async move { data_handler.handle_chunk(v2_request).await });
        let waited = tokio::time::timeout(CHUNK_GOSSIP_REPLY_BUDGET, &mut join).await;
        drop(permit);
        match waited {
            Ok(Ok(Ok(()))) => {
                debug!("Gossip data handled");
                HttpResponse::Ok().json(GossipResponse::Accepted(()))
            }
            Ok(Ok(Err(error))) => Self::rejection_response_for_error(
                &error,
                &source_peer_id,
                &peer_list,
                is_syncing,
                "send chunk",
                &shutdown_token,
                &server.data_handler.config.consensus,
            ),
            Ok(Err(join_error)) => {
                let error =
                    GossipError::Internal(InternalGossipError::Unknown(join_error.to_string()));
                Self::rejection_response_for_error(
                    &error,
                    &source_peer_id,
                    &peer_list,
                    is_syncing,
                    "send chunk",
                    &shutdown_token,
                    &server.data_handler.config.consensus,
                )
            }
            Err(_) => {
                drop(join);
                HttpResponse::Ok()
                    .json(GossipResponse::<()>::Rejected(RejectionReason::RateLimited))
            }
        }
    }

    #[tracing::instrument(skip_all)]
    async fn handle_block_header(
        server: Data<Self>,
        irys_block_header_json: web::Json<GossipRequestV2<IrysBlockHeader>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let (v2_request, source_socket_addr) =
            match Self::admit_gossip_request(&server, &req, irys_block_header_json.0, |header| {
                format!("block header {:?}", header.block_hash)
            }) {
                Ok(admitted) => admitted,
                Err(response) => return response,
            };

        let source_peer_id = v2_request.peer_id;
        let source_miner_address = v2_request.miner_address;
        let block_header = v2_request.data;
        let this_node_id = server.data_handler.gossip_client.mining_address;
        let block_hash = block_header.block_hash;
        let block_height = block_header.height;
        if block_header.poa.chunk.is_none() {
            error!(
                target = "p2p::server",
                block.hash = ?block_hash,
                "received a block without a POA chunk"
            );
        }

        let block_header = Arc::new(block_header);
        let runtime_handle = server.data_handler.runtime_handle.clone();
        // Snapshot before spawn so the anchor-penalty decision reflects node
        // state at message acceptance, not at error observation.
        let is_syncing = server.data_handler.sync_state.is_syncing();
        runtime_handle.spawn(
            async move {
                if let Err(error) = server
                    .data_handler
                    .handle_block_header(
                        source_peer_id,
                        source_miner_address,
                        block_header,
                        source_socket_addr,
                    )
                    .in_current_span()
                    .await
                {
                    Self::handle_invalid_data(
                        &source_peer_id,
                        &error,
                        &server.peer_list,
                        is_syncing,
                        &server.shutdown_token,
                        &server.data_handler.config.consensus,
                    );
                    if !error.is_advisory() {
                        error!(
                            "Node {:?}: Failed to process the block {} height {}: {:?}",
                            this_node_id, block_hash, block_height, error
                        );
                    }
                } else {
                    info!(
                        "Node {:?}: Server handler handled block {} height {}",
                        this_node_id, block_hash, block_height
                    );
                }
            }
            .in_current_span(),
        );

        debug!(
            "Node {:?}: Started handling block {} height {} and returned ok response to the peer",
            this_node_id, block_hash, block_height
        );
        HttpResponse::Ok().json(GossipResponse::Accepted(()))
    }

    #[tracing::instrument(skip_all)]
    async fn handle_block_body(
        server: Data<Self>,
        block_body_request_json: web::Json<GossipRequestV2<BlockBody>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let (v2_request, source_socket_addr) =
            match Self::admit_gossip_request(&server, &req, block_body_request_json.0, |body| {
                format!("block body {:?}", body.block_hash)
            }) {
                Ok(admitted) => admitted,
                Err(response) => return response,
            };

        let source_peer_id = v2_request.peer_id;
        let this_node_id = server.data_handler.gossip_client.mining_address;
        let block_hash = v2_request.data.block_hash;

        let runtime_handle = server.data_handler.runtime_handle.clone();
        // Snapshot before spawn so the anchor-penalty decision reflects node
        // state at message acceptance, not at error observation.
        let is_syncing = server.data_handler.sync_state.is_syncing();
        runtime_handle.spawn(
            async move {
                if let Err(error) = server
                    .data_handler
                    .handle_block_body(v2_request, source_socket_addr)
                    .await
                {
                    Self::handle_invalid_data(
                        &source_peer_id,
                        &error,
                        &server.peer_list,
                        is_syncing,
                        &server.shutdown_token,
                        &server.data_handler.config.consensus,
                    );
                    if !error.is_advisory() {
                        error!(
                            "Node {:?}: Failed to process block body {}: {:?}",
                            this_node_id, block_hash, error
                        );
                    }
                } else {
                    info!(
                        "Node {:?}: Server handler handled block body {}",
                        this_node_id, block_hash
                    );
                }
            }
            .in_current_span(),
        );

        debug!(
            "Node {:?}: Started handling block body {} and returned ok response to the peer",
            this_node_id, block_hash
        );
        HttpResponse::Ok().json(GossipResponse::Accepted(()))
    }

    async fn handle_execution_payload(
        server: Data<Self>,
        irys_execution_payload_json: web::Json<GossipRequestV2<Block>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let (v2_request, _) = match Self::admit_gossip_request(
            &server,
            &req,
            irys_execution_payload_json.0,
            |payload| format!("execution payload for block {:?}", payload.hash_slow()),
        ) {
            Ok(admitted) => admitted,
            Err(response) => return response,
        };
        let source_peer_id = v2_request.peer_id;
        Self::run_sync_push(
            &server,
            source_peer_id,
            "send execution payload",
            server.data_handler.handle_execution_payload(v2_request),
        )
        .await
    }

    async fn handle_transaction(
        server: Data<Self>,
        irys_transaction_header_json: web::Json<GossipRequestV2<DataTransactionHeader>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let (v2_request, _) =
            match Self::admit_gossip_request(&server, &req, irys_transaction_header_json.0, |tx| {
                format!("transaction {}", tx.id)
            }) {
                Ok(admitted) => admitted,
                Err(response) => return response,
            };
        let source_peer_id = v2_request.peer_id;
        Self::run_sync_push(
            &server,
            source_peer_id,
            "send data transaction header",
            server.data_handler.handle_transaction(v2_request),
        )
        .await
    }

    async fn handle_commitment_tx(
        server: Data<Self>,
        commitment_tx_json: web::Json<GossipRequestV2<CommitmentTransaction>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let (v2_request, _) =
            match Self::admit_gossip_request(&server, &req, commitment_tx_json.0, |tx| {
                format!("commitment transaction {}", tx.id())
            }) {
                Ok(admitted) => admitted,
                Err(response) => return response,
            };
        let source_peer_id = v2_request.peer_id;
        Self::run_sync_push(
            &server,
            source_peer_id,
            "send commitment transaction",
            server.data_handler.handle_commitment_tx(v2_request),
        )
        .await
    }

    async fn handle_ingress_proof(
        server: Data<Self>,
        proof_json: web::Json<GossipRequestV2<IngressProof>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let (v2_request, _) =
            match Self::admit_gossip_request(&server, &req, proof_json.0, |proof| {
                format!(
                    "the ingress proof for data tree root {:?}, size {}",
                    proof.data_root, proof.data_size
                )
            }) {
                Ok(admitted) => admitted,
                Err(response) => return response,
            };
        let source_peer_id = v2_request.peer_id;
        Self::run_sync_push(
            &server,
            source_peer_id,
            "send ingress proof",
            server.data_handler.handle_ingress_proof(v2_request),
        )
        .await
    }

    /// Computes the V2 health-check decision.
    /// Returns `Ok(is_gossip_enabled)` when the peer is allowed to query and
    /// gossip is up, or `Err(reason)` for any rejection.
    fn compute_health_check(
        server: &Data<Self>,
        req: &actix_web::HttpRequest,
    ) -> Result<bool, RejectionReason> {
        let Some(peer_addr) = req.peer_addr() else {
            return Err(RejectionReason::UnableToVerifyOrigin);
        };
        match server.peer_list.peer_by_gossip_address(peer_addr) {
            Some(_info) => {
                let sync_state = &server.data_handler.sync_state;
                let is_gossip_enabled = sync_state.is_gossip_reception_enabled()
                    && sync_state.is_gossip_broadcast_enabled();
                if is_gossip_enabled {
                    Ok(is_gossip_enabled)
                } else {
                    debug!("Rejecting health check from peer {peer_addr:?}: gossip is disabled");
                    Err(RejectionReason::GossipDisabled)
                }
            }
            None => Err(RejectionReason::HandshakeRequired(Some(
                HandshakeRequirementReason::RequestOriginIsNotInThePeerList,
            ))),
        }
    }

    /// V2 health check handler: rejections go through [`rejected_v2_json`],
    /// keeping the `HandshakeRequired` diagnostic payload on the wire.
    #[expect(
        clippy::unused_async,
        reason = "Actix-web handler signature requires handlers to be async"
    )]
    async fn handle_health_check_v2(
        server: Data<Self>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        match Self::compute_health_check(&server, &req) {
            Ok(is_gossip_enabled) => {
                HttpResponse::Ok().json(GossipResponse::Accepted(is_gossip_enabled))
            }
            Err(reason) => rejection_response(reason),
        }
    }

    async fn handle_stake_and_pledge_whitelist(server: Data<Self>) -> HttpResponse {
        stake_and_pledge_whitelist_response(
            server
                .data_handler
                .handle_get_stake_and_pledge_whitelist()
                .await,
        )
    }

    async fn fetch_node_info(server: &Data<Self>) -> Result<NodeInfo, HttpResponse> {
        get_node_info(
            &server.data_handler.block_index,
            &server.data_handler.block_tree,
            &server.peer_list,
            &server.data_handler.sync_state,
            server.data_handler.started_at,
            server.data_handler.gossip_client.mining_address,
            server.data_handler.config.consensus.chain_id,
            server.data_handler.consensus_config_hash,
        )
        .await
        .map_err(|e| {
            tracing::error!("Failed to get node info: {e}");
            HttpResponse::InternalServerError().finish()
        })
    }

    async fn handle_info(server: Data<Self>) -> HttpResponse {
        let node_info = match Self::fetch_node_info(&server).await {
            Ok(info) => info,
            Err(resp) => return resp,
        };

        let wire_info: wire_types::NodeInfoV2 = node_info.into();
        HttpResponse::Ok()
            .content_type(ContentType::json())
            .json(GossipResponse::Accepted(wire_info))
    }

    /// Temporary 1-release rolling-upgrade shim for `GET /gossip/info` (V1 schema).
    async fn handle_info_v1_shim(server: Data<Self>) -> HttpResponse {
        let node_info = match Self::fetch_node_info(&server).await {
            Ok(info) => info,
            Err(resp) => return resp,
        };

        let wire_info: NodeInfoV1Shim = node_info.into();
        HttpResponse::Ok()
            .content_type(ContentType::json())
            .json(GossipResponse::Accepted(wire_info))
    }

    #[expect(
        clippy::unused_async,
        reason = "Actix-web handler signature requires handlers to be async"
    )]
    async fn handle_peer_list(server: Data<Self>) -> HttpResponse {
        let ips = server.peer_list.all_known_peers();
        HttpResponse::Ok()
            .content_type(ContentType::json())
            .json(GossipResponse::Accepted(ips))
    }

    #[expect(
        clippy::unused_async,
        reason = "Actix-web handler signature requires handlers to be async"
    )]
    async fn handle_handshake_v2(
        server: Data<Self>,
        req: actix_web::HttpRequest,
        body: web::Json<wire_types::HandshakeRequestV2>,
    ) -> HttpResponse {
        let version_request: irys_types::HandshakeRequestV2 = body.into_inner().into();
        let connection_info = req.connection_info();
        let Some(source_addr) = connection_info
            .peer_addr()
            .and_then(|s| s.parse::<IpAddr>().ok())
        else {
            return HttpResponse::Ok().json(GossipResponse::<()>::Rejected(
                RejectionReason::InvalidCredentials,
            ));
        };

        if source_addr != version_request.address.gossip.ip() {
            return HttpResponse::Ok().json(GossipResponse::<()>::Rejected(
                RejectionReason::InvalidCredentials,
            ));
        }

        if !ProtocolVersion::supported_versions().contains(&version_request.protocol_version) {
            return HttpResponse::Ok().json(GossipResponse::<()>::Rejected(
                RejectionReason::UnsupportedProtocolVersion(
                    version_request.protocol_version as u32,
                ),
            ));
        }

        // Hard reject peers on a different chain. The consensus-config-hash
        // mismatch logged below is advisory, but a chain_id mismatch means the
        // peer belongs to a different network entirely — we must never peer
        // with it. Checked before signature verification because it's a cheap
        // network-membership gate (like the protocol-version check above).
        let our_chain_id = server.data_handler.config.consensus.chain_id;
        if version_request.chain_id != our_chain_id {
            warn!(
                "Rejecting V2 handshake: chain ID mismatch ours={} theirs={} peer_addr={} mining_address={} peer_id={}",
                our_chain_id,
                version_request.chain_id,
                source_addr,
                version_request.mining_address,
                version_request.peer_id,
            );
            return HttpResponse::Ok().json(GossipResponse::<()>::Rejected(
                RejectionReason::ChainIdMismatch,
            ));
        }

        if !version_request.verify_signature() {
            warn!(
                "V2 Handshake signature verification failed for mining_address: {}, peer_id: {}",
                version_request.mining_address, version_request.peer_id
            );
            return HttpResponse::Ok().json(GossipResponse::<()>::Rejected(
                RejectionReason::InvalidCredentials,
            ));
        }
        debug!(
            "V2 Handshake signature verified for mining_address: {}",
            version_request.mining_address
        );

        let this_node_consensus_config_hash = server.data_handler.consensus_config_hash;
        if version_request.consensus_config_hash != this_node_consensus_config_hash {
            error!(
                "Consensus config mismatch with peer! ours={} theirs={} peer_addr={} mining_address={} peer_id={}",
                this_node_consensus_config_hash,
                version_request.consensus_config_hash,
                source_addr,
                version_request.mining_address,
                version_request.peer_id,
            );
        }

        let cap = server
            .data_handler
            .config
            .node_config
            .p2p_handshake
            .server_peer_list_cap;
        let peers = handshake_peer_addresses(&server.peer_list, cap);
        let now_millis = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        let peer_list_entry = PeerListItem {
            peer_id: version_request.peer_id,
            mining_address: version_request.mining_address,
            address: version_request.address,
            protocol_version: version_request.protocol_version,
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            response_time: 0,
            last_seen: now_millis,
            is_online: true,
            software_version: Some(version_request.version.clone()),
            consensus_config_hash: Some(version_request.consensus_config_hash),
        };

        let is_staked = server
            .data_handler
            .block_tree
            .read()
            .canonical_epoch_snapshot()
            .is_staked(version_request.mining_address);
        server
            .peer_list
            .add_or_update_peer(peer_list_entry, is_staked);

        let node_name = version_request
            .user_agent
            .as_deref()
            .and_then(parse_user_agent)
            .map(|(name, _, _, _)| name)
            .unwrap_or_default();

        tracing::info!(
            target = "handshake-node-info",
            peer_id = %version_request.peer_id,
            mining_address = %version_request.mining_address,
            gossip_addr = %version_request.address.gossip,
            peer_version = %version_request.version,
            protocol_version = ?version_request.protocol_version,
            handshake_version = "V2",
            "Peer handshake"
        );

        let response = wire_types::HandshakeResponseV2 {
            version: irys_types::get_version().clone(),
            protocol_version: version_request.protocol_version,
            peers: peers.into_iter().map(Into::into).collect(),
            timestamp: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            message: Some(format!("Welcome to the network {node_name}")),
            consensus_config_hash: this_node_consensus_config_hash,
        };
        HttpResponse::Ok()
            .content_type(ContentType::json())
            .json(GossipResponse::Accepted(response))
    }

    fn query_block_index(
        server: &Data<Self>,
        query: &BlockIndexQuery,
    ) -> Result<Vec<BlockIndexItem>, HttpResponse> {
        let limit = if query.limit == 0 {
            DEFAULT_BLOCK_INDEX_QUERY_LIMIT
        } else {
            query.limit
        };
        if limit > MAX_BLOCK_INDEX_QUERY_LIMIT {
            return Err(HttpResponse::Ok()
                .json(GossipResponse::<()>::Rejected(RejectionReason::InvalidData)));
        }

        Ok(server
            .data_handler
            .block_index
            .read()
            .get_range(query.height as u64, limit))
    }

    #[expect(
        clippy::unused_async,
        reason = "Actix-web handler signature requires handlers to be async"
    )]
    async fn handle_block_index(
        server: Data<Self>,
        query: web::Query<BlockIndexQuery>,
    ) -> HttpResponse {
        match Self::query_block_index(&server, &query) {
            Ok(blocks) => {
                let wire_blocks: Vec<wire_types::BlockIndexItemV2> =
                    blocks.into_iter().map(Into::into).collect();
                HttpResponse::Ok().json(GossipResponse::Accepted(wire_blocks))
            }
            Err(resp) => resp,
        }
    }

    /// Temporary 1-release rolling-upgrade shim for `GET /gossip/block-index` (V1 schema).
    #[expect(
        clippy::unused_async,
        reason = "Actix-web handler signature requires handlers to be async"
    )]
    async fn handle_block_index_v1_shim(
        server: Data<Self>,
        query: web::Query<BlockIndexQuery>,
    ) -> HttpResponse {
        match Self::query_block_index(&server, &query) {
            Ok(blocks) => {
                let wire_blocks: Vec<BlockIndexItemV1Shim> =
                    blocks.into_iter().map(Into::into).collect();
                HttpResponse::Ok().json(GossipResponse::Accepted(wire_blocks))
            }
            Err(resp) => resp,
        }
    }

    #[expect(
        clippy::unused_async,
        reason = "Actix-web handler signature requires handlers to be async"
    )]
    async fn handle_protocol_version() -> HttpResponse {
        HttpResponse::Ok().json(irys_types::ProtocolVersion::supported_versions_u32())
    }

    /// Convert a gossip-handler error into the appropriate `HttpResponse`,
    /// preserving the retryable-backpressure signal.
    ///
    /// `RateLimited` (and the chunk-ingress overload signal that gets mapped
    /// to it in `gossip_data_handler`) returns `RejectionReason::RateLimited`
    /// and applies no peer penalty — the peer is fine, we are saturated.
    /// Everything else routes through `handle_invalid_data` (which decides
    /// whether to penalise based on the variant) and surfaces as `InvalidData`.
    ///
    /// Use the peer ID verified at admission. Another peer may own the
    /// mining address by the time validation returns.
    fn rejection_response_for_error(
        error: &GossipError,
        peer_id: &IrysPeerId,
        peer_list: &PeerList,
        is_syncing: bool,
        context: &str,
        shutdown_token: &CancellationToken,
        consensus_config: &ConsensusConfig,
    ) -> HttpResponse {
        if matches!(error, GossipError::RateLimited) {
            debug!(%error, context, "Gossip rate-limited");
            return HttpResponse::Ok()
                .json(GossipResponse::<()>::Rejected(RejectionReason::RateLimited));
        }
        Self::handle_invalid_data(
            peer_id,
            error,
            peer_list,
            is_syncing,
            shutdown_token,
            consensus_config,
        );
        if error.is_advisory() {
            debug!(%error, context, "Gossip advisory error");
        } else {
            error!("Failed to {}: {}", context, error);
        }
        HttpResponse::Ok().json(GossipResponse::<()>::Rejected(RejectionReason::InvalidData))
    }

    /// `peer_id` is the peer admitted for this request. A later mining-address
    /// change must not move the penalty onto whoever owns that address now.
    fn handle_invalid_data(
        peer_id: &IrysPeerId,
        error: &GossipError,
        peer_list: &PeerList,
        is_syncing: bool,
        shutdown_token: &CancellationToken,
        consensus_config: &ConsensusConfig,
    ) {
        match error {
            GossipError::InvalidData(invalid_data_error) => {
                // The version rule depends on the local wall clock. Near a hardfork
                // activation a clock difference makes an honest peer's tx look invalid,
                // so the sender is not penalised in that window. Outside the window
                // all honest nodes apply the same rule.
                if matches!(
                    invalid_data_error,
                    InvalidDataError::TransactionInvalidVersion { .. }
                ) && UnixTimestamp::now().map_or(true, |now| {
                    consensus_config
                        .hardforks
                        .is_near_commitment_version_change(
                            now,
                            consensus_config.max_future_timestamp_drift_millis,
                        )
                }) {
                    debug!(
                        ?peer_id,
                        ?invalid_data_error,
                        "Skipping penalty for a version rejected near a hardfork activation",
                    );
                    return;
                }
                // Anchor errors during sync are caused by the receiver being behind,
                // not by sender misbehavior — suppress the penalty in that window.
                if is_syncing
                    && matches!(
                        invalid_data_error,
                        InvalidDataError::TransactionAnchor(_)
                            | InvalidDataError::IngressProofAnchor(_)
                    )
                {
                    debug!(
                        ?peer_id,
                        ?invalid_data_error,
                        "Skipping anchor penalty while syncing",
                    );
                    return;
                }
                peer_list.decrease_peer_score_by_peer_id(
                    peer_id,
                    ScoreDecreaseReason::BogusData(format!(
                        "Invalid data: {:?}",
                        invalid_data_error
                    )),
                );
            }
            GossipError::BlockPool(CriticalBlockPoolError::FatalCacheCorruption(msg)) => {
                // Local fault: the block-tree cache is poisoned. Do NOT penalise
                // the peer who happened to deliver the block that surfaced this.
                // Cancel the lifecycle's shutdown token so the node winds down
                // instead of repeatedly hitting the same poison and penalising
                // a different peer each time.
                error!(
                    error = %msg,
                    "Fatal block-tree cache corruption observed via gossip path; requesting controlled node shutdown"
                );
                shutdown_token.cancel();
            }
            GossipError::BlockPool(CriticalBlockPoolError::ParentNotInCache(msg)) => {
                // Local prune/reorg race: our cache evicted the parent before
                // this peer's child block arrived. The peer is innocent — do
                // NOT decrement reputation. The block is dropped; the peer
                // will resend on the next gossip round if they still have it.
                debug!(
                    error = %msg,
                    "Block pool: parent not in cache (local prune/reorg race); peer not penalised"
                );
            }
            GossipError::BlockPool(CriticalBlockPoolError::BlockError(msg)) => {
                peer_list.decrease_peer_score_by_peer_id(
                    peer_id,
                    ScoreDecreaseReason::BogusData(format!("Block pool error: {:?}", msg)),
                );
            }
            GossipError::Network(_)
            | GossipError::CircuitBreakerOpen(_)
            | GossipError::InvalidPeer(_)
            | GossipError::Internal(_)
            | GossipError::BlockPool(_)
            | GossipError::TransactionIsAlreadyHandled
            | GossipError::CommitmentValidation(_)
            | GossipError::PeerNetwork(_)
            | GossipError::RateLimited
            | GossipError::Advisory(_) => {}
        };
    }

    #[tracing::instrument(skip_all)]
    async fn handle_data_request(
        server: Data<Self>,
        data_request: web::Json<GossipRequestV2<GossipDataRequestV2>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let v2_request = data_request.0;
        if !server.data_handler.sync_state.is_gossip_reception_enabled()
            || !server.data_handler.sync_state.is_gossip_broadcast_enabled()
        {
            let node_id = server.data_handler.gossip_client.mining_address;
            warn!(
                "Node {}: Gossip reception/broadcast is disabled, ignoring the get data request for {:?}",
                node_id, v2_request.data
            );
            return HttpResponse::Ok().json(GossipResponse::<()>::Rejected(
                RejectionReason::GossipDisabled,
            ));
        }
        let peer = match Self::check_peer_v2(
            &server.peer_list,
            &req,
            v2_request.peer_id,
            v2_request.miner_address,
        ) {
            Ok(peer) => peer,
            Err(resp) => return resp,
        };

        match server
            .data_handler
            .handle_get_data(&peer, v2_request, DEFAULT_DUPLICATE_REQUEST_WINDOW)
            .await
        {
            Ok(has_data) => HttpResponse::Ok().json(GossipResponse::Accepted(has_data)),
            Err(error) => map_data_request_error(error, "Rate limited data request from peer"),
        }
    }

    #[tracing::instrument(skip_all)]
    async fn handle_pull_data(
        server: Data<Self>,
        data_request: web::Json<GossipRequestV2<GossipDataRequestV2>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let v2_request = data_request.0;
        if let Err(resp) = Self::check_peer_v2(
            &server.peer_list,
            &req,
            v2_request.peer_id,
            v2_request.miner_address,
        ) {
            return resp;
        }
        let maybe_data = match server
            .data_handler
            .handle_get_data_sync(v2_request, DEFAULT_DUPLICATE_REQUEST_WINDOW)
            .in_current_span()
            .await
            .map_err(|error| {
                map_data_request_error(error, "Rate limited pull data request from peer")
            }) {
            Ok(data) => data,
            Err(resp) => return resp,
        };
        HttpResponse::Ok().json(GossipResponse::Accepted(maybe_data))
    }

    async fn handle_chunk_announce_v2(
        server: Data<Self>,
        request: web::Json<wire_types::GossipRequestV2<wire_types::ChunkAnnouncement>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let request = request.into_inner();
        if !server.data_handler.sync_state.is_gossip_reception_enabled() {
            return HttpResponse::Ok().json(GossipResponse::<()>::Rejected(
                RejectionReason::GossipDisabled,
            ));
        }
        let admitted = match Self::check_peer_v2(
            &server.peer_list,
            &req,
            request.peer_id,
            request.miner_address,
        ) {
            Ok(peer) => peer,
            Err(error_response) => return error_response,
        };
        let admitted_peer_id = admitted.peer_id;
        server
            .peer_list
            .set_is_online_by_peer_id(&admitted_peer_id, true);
        // Acquire an announce permit on the async worker before queueing onto
        // Actix's shared blocking threadpool so announcement bursts reject
        // immediately instead of queuing behind blocking DB work.
        let Ok(permit) =
            Arc::clone(&server.data_handler.chunk_announce.announce_permits).try_acquire_owned()
        else {
            crate::metrics::record_chunk_announcement_capacity("concurrency");
            crate::metrics::record_chunk_announcement_received("over_capacity");
            return HttpResponse::Ok()
                .json(GossipResponse::<()>::Rejected(RejectionReason::RateLimited));
        };
        // Offload synchronous MDBX cache lookup (`announcement_is_held`) off the Actix worker thread.
        let data_handler = Arc::clone(&server.data_handler);
        let announcement = request.data;
        let span = tracing::Span::current();
        let outcome = web::block(move || {
            let _entered = span.enter();
            data_handler.handle_chunk_announcement_with_permit(
                admitted_peer_id,
                announcement,
                permit,
            )
        })
        .await;
        match outcome {
            Ok(Ok(())) => HttpResponse::Ok().json(GossipResponse::Accepted(())),
            Ok(Err(GossipError::RateLimited)) => HttpResponse::Ok()
                .json(GossipResponse::<()>::Rejected(RejectionReason::RateLimited)),
            Ok(Err(error @ GossipError::InvalidData(_))) => Self::rejection_response_for_error(
                &error,
                &admitted_peer_id,
                &server.peer_list,
                server.data_handler.sync_state.is_syncing(),
                "handle chunk announcement",
                &server.shutdown_token,
                &server.data_handler.config.consensus,
            ),
            Ok(Err(error)) => {
                // Only `record_seen` fails here. The chunk is held, or its
                // claim already has a fetch task, so the announcement is
                // still accepted.
                warn!(%error, "chunk announcement bookkeeping failed");
                HttpResponse::Ok().json(GossipResponse::Accepted(()))
            }
            Err(error) => {
                warn!(%error, "chunk announcement blocking task cancelled");
                HttpResponse::Ok()
                    .json(GossipResponse::<()>::Rejected(RejectionReason::RateLimited))
            }
        }
    }

    async fn handle_chunk_fetch_v2(
        server: Data<Self>,
        request: web::Json<wire_types::GossipRequestV2<wire_types::ChunkAnnouncement>>,
        req: actix_web::HttpRequest,
    ) -> HttpResponse {
        let request = request.into_inner();
        if let Err(error_response) = Self::check_peer_v2(
            &server.peer_list,
            &req,
            request.peer_id,
            request.miner_address,
        ) {
            return error_response;
        }
        // Acquire the serve permit on the async worker before queueing onto
        // Actix's shared blocking threadpool so fetch bursts reject immediately
        // without saturating blocking workers.
        let Ok(permit) =
            Arc::clone(&server.data_handler.chunk_announce.serve_permits).try_acquire_owned()
        else {
            return HttpResponse::Ok().json(chunk_fetch_response(Err(GossipError::RateLimited)));
        };
        // Offload synchronous 256 KiB MDBX read + SHA-256/merkle validation off the Actix worker thread.
        let data_handler = Arc::clone(&server.data_handler);
        let announcement = request.data;
        let span = tracing::Span::current();
        let outcome = web::block(move || {
            let _entered = span.enter();
            data_handler.handle_chunk_fetch_with_permit(&announcement, permit)
        })
        .await;
        let result = match outcome {
            Ok(result) => result,
            Err(error) => {
                warn!(%error, "chunk fetch blocking task cancelled");
                Err(GossipError::RateLimited)
            }
        };
        HttpResponse::Ok().json(chunk_fetch_response(result))
    }

    pub fn routes() -> impl HttpServiceFactory {
        web::scope("/gossip")
            .service(
                web::scope("/v2")
                    .route(
                        GossipRoutes::Transaction.as_str(),
                        web::post().to(Self::handle_transaction),
                    )
                    .route(
                        GossipRoutes::CommitmentTx.as_str(),
                        web::post().to(Self::handle_commitment_tx),
                    )
                    .route(
                        GossipRoutes::Chunk.as_str(),
                        web::post().to(Self::handle_chunk),
                    )
                    .route(
                        GossipRoutes::Block.as_str(),
                        web::post().to(Self::handle_block_header),
                    )
                    .route(
                        GossipRoutes::BlockBody.as_str(),
                        web::post().to(Self::handle_block_body),
                    )
                    .route(
                        GossipRoutes::IngressProof.as_str(),
                        web::post().to(Self::handle_ingress_proof),
                    )
                    .route(
                        GossipRoutes::ExecutionPayload.as_str(),
                        web::post().to(Self::handle_execution_payload),
                    )
                    .route(
                        GossipRoutes::GetData.as_str(),
                        web::post().to(Self::handle_data_request),
                    )
                    .route(
                        GossipRoutes::PullData.as_str(),
                        web::post().to(Self::handle_pull_data),
                    )
                    .route(
                        GossipRoutes::ChunkFetch.as_str(),
                        web::post().to(Self::handle_chunk_fetch_v2),
                    )
                    .route(
                        GossipRoutes::ChunkAnnounce.as_str(),
                        web::post().to(Self::handle_chunk_announce_v2),
                    )
                    .route(
                        GossipRoutes::Handshake.as_str(),
                        web::post().to(Self::handle_handshake_v2),
                    )
                    .route(
                        GossipRoutes::Health.as_str(),
                        web::get().to(Self::handle_health_check_v2),
                    )
                    .route(
                        GossipRoutes::StakeAndPledgeWhitelist.as_str(),
                        web::get().to(Self::handle_stake_and_pledge_whitelist),
                    )
                    .route(
                        GossipRoutes::Info.as_str(),
                        web::get().to(Self::handle_info),
                    )
                    .route(
                        GossipRoutes::PeerList.as_str(),
                        web::get().to(Self::handle_peer_list),
                    )
                    .route(
                        GossipRoutes::BlockIndex.as_str(),
                        web::get().to(Self::handle_block_index),
                    ),
            )
            // Temporary 1-release rolling-upgrade compatibility shim for
            // un-upgraded peers whose `GossipClient::{get_info,get_block_index,get_peer_list}`
            // hardcode legacy V1 GET paths. All other V1 routes remain removed
            // and `/gossip/protocol_version` still returns `[2]`.
            .route(
                GossipRoutes::Info.as_str(),
                web::get().to(Self::handle_info_v1_shim),
            )
            .route(
                GossipRoutes::BlockIndex.as_str(),
                web::get().to(Self::handle_block_index_v1_shim),
            )
            .route(
                GossipRoutes::PeerList.as_str(),
                web::get().to(Self::handle_peer_list),
            )
            .route(
                GossipRoutes::ProtocolVersion.as_str(),
                web::get().to(Self::handle_protocol_version),
            )
    }

    /// Start the gossip server
    ///
    /// # Errors
    ///
    /// If the server fails to bind to the specified address and port, an error is returned.
    pub(crate) fn run(self, listener: TcpListener) -> GossipResult<Server> {
        let node_id = self.data_handler.gossip_client.mining_address;
        let actix_workers = self.actix_workers;
        debug!(
            "Node {}: Starting the gossip server (actix_workers={:?})",
            node_id, actix_workers
        );
        let server = self;

        let mut server_handle = HttpServer::new(move || {
            let span = tracing::info_span!(target: "irys-api-gossip", "gossip_server");
            let _guard = span.enter();

            App::new()
                .app_data(Data::new(server.clone()))
                .app_data(web::JsonConfig::default().limit(100 * 1024 * 1024))
                .wrap(from_fn(reject_compressed_requests))
                .wrap(TracingLogger::default())
                .service(Self::routes())
        })
        .disable_signals()
        .shutdown_timeout(5)
        .keep_alive(actix_web::http::KeepAlive::Disabled);

        server_handle = server_handle.workers(actix_workers.max(1));

        let server_handle = server_handle.listen(listener).map_err(|error| {
            GossipError::Internal(InternalGossipError::Unknown(error.to_string()))
        })?;

        debug!(
            "Node {}: Gossip server listens on {:?}",
            node_id,
            server_handle.addrs()
        );

        Ok(server_handle.run())
    }
}

/// Rejects gossip HTTP requests that declare any non-`identity` `Content-Encoding`
/// so Actix's `Json` extractor never inflates compressed bodies before enforcing
/// `JsonConfig::limit`.
async fn reject_compressed_requests(
    req: ServiceRequest,
    next: Next<impl MessageBody + 'static>,
) -> Result<ServiceResponse<EitherBody<impl MessageBody>>, actix_web::Error> {
    let has_unsupported_encoding = req.headers().get_all(CONTENT_ENCODING).any(|val| {
        val.to_str()
            .map(|s| !s.trim().eq_ignore_ascii_case("identity"))
            .unwrap_or(true)
    });
    if has_unsupported_encoding {
        let resp = HttpResponse::UnsupportedMediaType()
            .body("Compressed request bodies (Content-Encoding) are not supported");
        return Ok(req.into_response(resp).map_into_right_body());
    }
    Ok(next.call(req).await?.map_into_left_body())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::util::{BlockDiscoveryStub, MempoolStub};
    use irys_database::DatabaseProviderTestExt as _;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{
        Config, IrysPeerId, NodeConfig, PeerAddress, PeerNetworkSender, PeerScore, RethPeerInfo,
    };
    use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
    use tokio::sync::mpsc;

    /// Rejections on V2 routes must preserve the `HandshakeRequired` diagnostic
    /// payload on the wire.
    #[tokio::test]
    async fn rejection_response_preserves_handshake_required_payload() {
        let reason = RejectionReason::HandshakeRequired(Some(
            HandshakeRequirementReason::MinerAddressIsUnknown,
        ));

        let v2 = rejection_response(reason);
        let v2_body = actix_web::body::to_bytes(v2.into_body())
            .await
            .expect("v2 body");
        let v2_json: serde_json::Value = serde_json::from_slice(&v2_body).expect("v2 json");
        assert_eq!(
            v2_json,
            serde_json::json!({ "Rejected": { "HandshakeRequired": "MinerAddressIsUnknown" } }),
            "v2 routes must preserve the HandshakeRequired payload",
        );
    }

    #[test]
    fn chunk_fetch_database_error_is_not_a_miss() {
        assert!(matches!(
            chunk_fetch_response(Ok(None)),
            GossipResponse::Accepted(None)
        ));
        assert!(matches!(
            chunk_fetch_response(Err(GossipError::RateLimited)),
            GossipResponse::Rejected(RejectionReason::RateLimited)
        ));
        assert!(matches!(
            chunk_fetch_response(Err(GossipError::Internal(InternalGossipError::Database(
                "read failed".into(),
            )))),
            GossipResponse::Rejected(RejectionReason::InvalidData)
        ));
    }

    #[tokio::test]
    async fn stake_and_pledge_whitelist_failure_is_not_an_empty_list() {
        let address = IrysAddress::repeat_byte(7);
        let accepted = stake_and_pledge_whitelist_response(Ok(vec![address]));
        assert_eq!(accepted.status(), actix_web::http::StatusCode::OK);
        let body = actix_web::body::to_bytes(accepted.into_body())
            .await
            .expect("whitelist body");
        let response: GossipResponse<Vec<IrysAddress>> =
            serde_json::from_slice(&body).expect("whitelist json");
        assert!(matches!(response, GossipResponse::Accepted(list) if list == vec![address]));

        let failed = stake_and_pledge_whitelist_response(Err(GossipError::Internal(
            InternalGossipError::Unknown("mempool stopped".into()),
        )));
        assert_eq!(
            failed.status(),
            actix_web::http::StatusCode::INTERNAL_SERVER_ERROR
        );
    }

    #[test]
    fn handshake_peer_payload_is_unique_then_capped() {
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let (tx, _rx) = mpsc::unbounded_channel();
        let (events, _) = tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(8);
        let list = PeerList::from_peers(vec![], PeerNetworkSender::new(tx), &config, events)
            .expect("peer list");

        for id in 1_u8..=5 {
            let mining = IrysAddress::from([id; 20]);
            let peer = PeerListItem {
                peer_id: IrysPeerId::from([id.wrapping_add(50); 20]),
                mining_address: mining,
                address: PeerAddress {
                    gossip: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, id), 8000)),
                    api: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, id), 9000)),
                    execution: RethPeerInfo::default(),
                },
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                response_time: 0,
                last_seen: 1,
                is_online: true,
                protocol_version: ProtocolVersion::V2,
                ..Default::default()
            };
            list.add_or_update_peer(peer, true);
        }

        let payload = handshake_peer_addresses(&list, 3);
        assert_eq!(payload.len(), 3);
        let unique: std::collections::HashSet<_> = payload.iter().copied().collect();
        assert_eq!(unique.len(), 3, "cap must apply after uniqueness");
        assert_eq!(list.all_known_peers().len(), 5);
    }

    fn setup_peer_list() -> (
        IrysAddress,
        PeerList,
        irys_testing_utils::tempfile::TempDir,
        irys_testing_utils::tempfile::TempDir,
    ) {
        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let cache_dir = TempDirBuilder::new().build();
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let db = irys_database::DatabaseProvider::for_testing(temp_dir.path(), cache_dir.path())
            .expect("test db setup");
        let (tx, _rx) = mpsc::unbounded_channel();
        let peer_network_sender = PeerNetworkSender::new(tx);
        let peer_list = PeerList::new(
            &config,
            &db,
            peer_network_sender,
            tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(100).0,
        )
        .expect("peer list");

        let miner = IrysAddress::new([1_u8; 20]);
        let test_peer = PeerListItem {
            peer_id: IrysPeerId::from(miner),
            mining_address: miner,
            address: PeerAddress {
                gossip: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 9000)),
                api: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(127, 0, 0, 1), 9001)),
                execution: RethPeerInfo::default(),
            },
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            response_time: 0,
            last_seen: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            is_online: true,
            protocol_version: ProtocolVersion::default(),
            ..Default::default()
        };
        peer_list.add_or_update_peer(test_peer, true);
        (miner, peer_list, temp_dir, cache_dir)
    }

    #[actix_web::test]
    async fn check_peer_v2_rejects_a_mismatched_miner_without_mutating_that_peer() {
        let (miner_a, peer_list, _dir, _cache_dir) = setup_peer_list();
        let peer_a = peer_list.peer_by_mining_address(&miner_a).expect("peer A");
        let miner_b = IrysAddress::new([2_u8; 20]);
        let score_b = PeerScore::INITIAL - 7;
        peer_list.add_or_update_peer(
            PeerListItem {
                peer_id: IrysPeerId::from([3_u8; 20]),
                mining_address: miner_b,
                address: PeerAddress {
                    gossip: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9010)),
                    api: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9011)),
                    execution: RethPeerInfo::default(),
                },
                reputation_score: PeerScore::new(score_b),
                is_online: false,
                protocol_version: ProtocolVersion::V2,
                ..Default::default()
            },
            true,
        );
        let request = actix_web::test::TestRequest::default()
            .peer_addr(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9020)))
            .to_http_request();

        let rejection = GossipServer::<MempoolStub, BlockDiscoveryStub>::check_peer_v2(
            &peer_list,
            &request,
            peer_a.peer_id,
            miner_b,
        )
        .expect_err("peer A cannot authenticate peer B's mining address");
        let body = actix_web::body::to_bytes(rejection.into_body())
            .await
            .expect("rejection body");
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).expect("rejection json"),
            serde_json::json!({
                "Rejected": {
                    "HandshakeRequired": "RequestOriginDoesNotMatchExpected"
                }
            })
        );
        let peer_b = peer_list
            .peer_by_mining_address(&miner_b)
            .expect("peer B remains registered");
        assert_eq!(peer_b.reputation_score.get(), score_b);
        assert!(!peer_b.is_online);

        assert!(
            GossipServer::<MempoolStub, BlockDiscoveryStub>::check_peer_v2(
                &peer_list,
                &request,
                peer_a.peer_id,
                miner_a,
            )
            .is_ok(),
            "matching peer and mining identities remain accepted"
        );
    }

    #[actix_web::test]
    async fn check_peer_v2_accepts_new_mining_address_after_rehandshake() {
        let (old_mining_address, peer_list, _dir, _cache_dir) = setup_peer_list();
        let mut peer = peer_list
            .peer_by_mining_address(&old_mining_address)
            .expect("peer");
        let new_mining_address = IrysAddress::new([4_u8; 20]);
        peer.mining_address = new_mining_address;
        peer.protocol_version = ProtocolVersion::V2;

        peer_list.add_or_update_peer(peer.clone(), true);

        let request = actix_web::test::TestRequest::default()
            .peer_addr(SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9020)))
            .to_http_request();
        assert!(
            GossipServer::<MempoolStub, BlockDiscoveryStub>::check_peer_v2(
                &peer_list,
                &request,
                peer.peer_id,
                new_mining_address,
            )
            .is_ok(),
            "a re-handshake must authorize gossip from the peer's new mining address"
        );
    }

    fn scored_peer_list() -> PeerList {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (tx, _rx) = mpsc::unbounded_channel();
        let (events, _) = tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(8);
        PeerList::from_peers(vec![], PeerNetworkSender::new(tx), &config, events)
            .expect("peer list")
    }

    fn shared_peer(
        peer_id: [u8; 20],
        mining: IrysAddress,
        ip: Ipv4Addr,
        port: u16,
    ) -> PeerListItem {
        let gossip = SocketAddr::V4(SocketAddrV4::new(ip, port));
        PeerListItem {
            peer_id: IrysPeerId::from(peer_id),
            mining_address: mining,
            address: PeerAddress {
                gossip,
                api: SocketAddr::V4(SocketAddrV4::new(ip, port.saturating_add(1))),
                execution: RethPeerInfo::default(),
            },
            reputation_score: PeerScore::new(PeerScore::INITIAL),
            is_online: true,
            protocol_version: ProtocolVersion::V2,
            last_seen: u64::from(port),
            ..Default::default()
        }
    }

    fn request_from(ip: Ipv4Addr) -> actix_web::HttpRequest {
        actix_web::test::TestRequest::default()
            .peer_addr(SocketAddr::V4(SocketAddrV4::new(ip, 9)))
            .to_http_request()
    }

    /// The invalid-data response the handlers return after admission.
    fn reject_admitted(peer_list: &PeerList, admitted: &PeerListItem) {
        let error = GossipError::InvalidData(InvalidDataError::TransactionSignature(
            IrysAddress::from([9_u8; 20]),
        ));
        GossipServer::<MempoolStub, BlockDiscoveryStub>::rejection_response_for_error(
            &error,
            &admitted.peer_id,
            peer_list,
            false,
            "send chunk",
            &CancellationToken::new(),
            &ConsensusConfig::testing(),
        );
    }

    fn score_of(peer_list: &PeerList, peer_id: IrysPeerId) -> u16 {
        peer_list
            .peer_by_id(&peer_id)
            .expect("peer")
            .reputation_score
            .get()
    }

    /// B was admitted, then its key moved, so A owns the old mining address.
    /// The penalty uses the peer admission returned. It breaks if that call
    /// looks the address up again and charges A.
    #[actix_web::test]
    async fn delayed_invalid_result_penalizes_the_admitted_peer_after_its_key_change() {
        let mining = IrysAddress::from([0x11; 20]);
        let peer_list = scored_peer_list();
        let peer_a = IrysPeerId::from([0xA1; 20]);
        let peer_b = IrysPeerId::from([0xB1; 20]);
        let ip_a = Ipv4Addr::new(10, 1, 0, 1);
        let ip_b = Ipv4Addr::new(10, 2, 0, 2);
        peer_list.add_or_update_peer(shared_peer([0xA1; 20], mining, ip_a, 19001), true);
        peer_list.add_or_update_peer(shared_peer([0xB1; 20], mining, ip_b, 19002), true);
        let admitted = GossipServer::<MempoolStub, BlockDiscoveryStub>::check_peer_v2(
            &peer_list,
            &request_from(ip_b),
            peer_b,
            mining,
        )
        .expect("peer b is admitted");
        assert_eq!(admitted.peer_id, peer_b);

        let mut moved = peer_list.peer_by_id(&peer_b).expect("peer b");
        moved.mining_address = IrysAddress::from([0x22; 20]);
        peer_list.add_or_update_peer(moved, true);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining)
                .expect("surviving owner")
                .peer_id,
            peer_a
        );

        reject_admitted(&peer_list, &admitted);

        assert_eq!(score_of(&peer_list, peer_b), PeerScore::INITIAL - 5);
        assert_eq!(score_of(&peer_list, peer_a), PeerScore::INITIAL);
    }

    /// Breaks if a penalty for a shared mining address charges the lookup
    /// owner instead of the peer that was admitted.
    #[actix_web::test]
    async fn delayed_invalid_result_penalizes_the_admitted_peer_when_another_owns_the_lookup() {
        let mining = IrysAddress::from([0x11; 20]);
        let peer_list = scored_peer_list();
        let peer_a = IrysPeerId::from([0xA1; 20]);
        let peer_b = IrysPeerId::from([0xB1; 20]);
        let ip_a = Ipv4Addr::new(10, 1, 0, 1);
        let ip_b = Ipv4Addr::new(10, 2, 0, 2);
        // The later insert owns the lookup.
        peer_list.add_or_update_peer(shared_peer([0xB1; 20], mining, ip_b, 19002), true);
        peer_list.add_or_update_peer(shared_peer([0xA1; 20], mining, ip_a, 19001), true);
        assert_eq!(
            peer_list
                .peer_by_mining_address(&mining)
                .expect("lookup owner")
                .peer_id,
            peer_a
        );
        let admitted = GossipServer::<MempoolStub, BlockDiscoveryStub>::check_peer_v2(
            &peer_list,
            &request_from(ip_b),
            peer_b,
            mining,
        )
        .expect("peer b is admitted");
        assert_eq!(admitted.peer_id, peer_b);

        reject_admitted(&peer_list, &admitted);

        assert_eq!(score_of(&peer_list, peer_b), PeerScore::INITIAL - 5);
        assert_eq!(score_of(&peer_list, peer_a), PeerScore::INITIAL);
    }

    #[test]
    // test that handle_invalid_data subtracts from peerscore in the case of GossipError::BlockPool(BlockPoolError::BlockError(_)))
    fn handle_invalid_block_penalizes_peer() {
        let (miner, peer_list, _dir, _cache_dir) = setup_peer_list();
        let error = GossipError::BlockPool(CriticalBlockPoolError::BlockError("bad".into()));
        let shutdown_token = CancellationToken::new();
        GossipServer::<MempoolStub, BlockDiscoveryStub>::handle_invalid_data(
            &IrysPeerId::from(miner),
            &error,
            &peer_list,
            false,
            &shutdown_token,
            &ConsensusConfig::testing(),
        );

        let peer = peer_list.peer_by_mining_address(&miner).unwrap();
        assert_eq!(peer.reputation_score.get(), PeerScore::INITIAL - 5);
        assert!(
            !shutdown_token.is_cancelled(),
            "BlockError must not trigger shutdown"
        );
    }

    /// `ParentNotInCache` is a *local* prune/reorg race — our cache evicted
    /// the parent before the peer's child block arrived. The peer is innocent;
    /// reputation must not move. The lifecycle's shutdown token must NOT be
    /// cancelled either (the node continues running normally and re-requests
    /// the block on the next gossip round if it is still relevant).
    #[test]
    fn handle_parent_not_in_cache_does_not_penalize_peer() {
        let (miner, peer_list, _dir, _cache_dir) = setup_peer_list();
        let initial_score = peer_list
            .peer_by_mining_address(&miner)
            .unwrap()
            .reputation_score
            .get();
        let error = GossipError::BlockPool(CriticalBlockPoolError::ParentNotInCache(
            "parent block 0xabc..def not in cache (expected at height 42)".into(),
        ));
        let shutdown_token = CancellationToken::new();
        GossipServer::<MempoolStub, BlockDiscoveryStub>::handle_invalid_data(
            &IrysPeerId::from(miner),
            &error,
            &peer_list,
            false,
            &shutdown_token,
            &ConsensusConfig::testing(),
        );

        let peer = peer_list.peer_by_mining_address(&miner).unwrap();
        assert_eq!(
            peer.reputation_score.get(),
            initial_score,
            "ParentNotInCache must not penalise the peer (local prune/reorg race)"
        );
        assert!(
            !shutdown_token.is_cancelled(),
            "ParentNotInCache must not trigger shutdown"
        );
    }

    /// `FatalCacheCorruption` is a *local* fault. The peer who happened to
    /// deliver the offending block must NOT be penalised, and the lifecycle's
    /// shutdown token must be cancelled so the node winds down instead of
    /// running on with a poisoned block-tree cache.
    #[test]
    fn handle_fatal_cache_corruption_triggers_shutdown_without_penalty() {
        let (miner, peer_list, _dir, _cache_dir) = setup_peer_list();
        let initial_score = peer_list
            .peer_by_mining_address(&miner)
            .unwrap()
            .reputation_score
            .get();
        let error = GossipError::BlockPool(CriticalBlockPoolError::FatalCacheCorruption(
            "block tree cache lock poisoned at: test_site".into(),
        ));
        let shutdown_token = CancellationToken::new();
        GossipServer::<MempoolStub, BlockDiscoveryStub>::handle_invalid_data(
            &IrysPeerId::from(miner),
            &error,
            &peer_list,
            false,
            &shutdown_token,
            &ConsensusConfig::testing(),
        );

        let peer = peer_list.peer_by_mining_address(&miner).unwrap();
        assert_eq!(
            peer.reputation_score.get(),
            initial_score,
            "peer must not be penalised for a local cache fault"
        );
        assert!(
            shutdown_token.is_cancelled(),
            "FatalCacheCorruption must cancel the shutdown token"
        );
    }

    #[rstest::rstest]
    #[case::syncing_skips_tx_anchor(
        GossipError::InvalidData(crate::types::InvalidDataError::TransactionAnchor(
            irys_types::H256::zero(),
        )),
        true,
        PeerScore::INITIAL
    )]
    #[case::syncing_skips_ingress_proof_anchor(
        GossipError::InvalidData(crate::types::InvalidDataError::IngressProofAnchor(
            irys_types::BlockHash::default(),
        )),
        true,
        PeerScore::INITIAL
    )]
    #[case::syncing_penalises_non_anchor(
        GossipError::InvalidData(crate::types::InvalidDataError::TransactionSignature(
            IrysAddress::new([2_u8; 20]),
        )),
        true,
        PeerScore::INITIAL - 5,
    )]
    #[case::synced_penalises_tx_anchor(
        GossipError::InvalidData(crate::types::InvalidDataError::TransactionAnchor(
            irys_types::H256::zero(),
        )),
        false,
        PeerScore::INITIAL - 5,
    )]
    fn handle_invalid_data_anchor_penalty_suppression(
        #[case] error: GossipError,
        #[case] is_syncing: bool,
        #[case] expected_score: u16,
    ) {
        let (miner, peer_list, _dir, _cache_dir) = setup_peer_list();
        let shutdown_token = CancellationToken::new();
        GossipServer::<MempoolStub, BlockDiscoveryStub>::handle_invalid_data(
            &IrysPeerId::from(miner),
            &error,
            &peer_list,
            is_syncing,
            &shutdown_token,
            &ConsensusConfig::testing(),
        );
        let peer = peer_list.peer_by_mining_address(&miner).unwrap();
        assert_eq!(peer.reputation_score.get(), expected_score);
    }

    /// A wrong-version tx is penalised, except near an activation that changes the
    /// allowed versions, where clock differences can make an honest peer look wrong.
    #[rstest::rstest]
    #[case::far_from_activation_penalises(-86_400, PeerScore::INITIAL - 5)]
    #[case::outside_window_penalises(-60, PeerScore::INITIAL - 5)]
    #[case::inside_window_skips(-10, PeerScore::INITIAL)]
    #[case::at_activation_skips(0, PeerScore::INITIAL)]
    fn handle_invalid_data_version_penalty_near_activation(
        #[case] activation_offset_secs: i64,
        #[case] expected_score: u16,
    ) {
        let (miner, peer_list, _dir, _cache_dir) = setup_peer_list();
        let mut consensus_config = ConsensusConfig::testing();
        let now = UnixTimestamp::now().unwrap().as_secs();
        consensus_config
            .hardforks
            .aurora
            .as_mut()
            .expect("testing config enables aurora")
            .activation_timestamp =
            UnixTimestamp::from_secs(now.saturating_add_signed(activation_offset_secs));
        let error =
            GossipError::InvalidData(crate::types::InvalidDataError::TransactionInvalidVersion {
                version: 1,
                minimum: 2,
            });
        GossipServer::<MempoolStub, BlockDiscoveryStub>::handle_invalid_data(
            &IrysPeerId::from(miner),
            &error,
            &peer_list,
            false,
            &CancellationToken::new(),
            &consensus_config,
        );
        let peer = peer_list.peer_by_mining_address(&miner).unwrap();
        assert_eq!(peer.reputation_score.get(), expected_score);
    }

    #[actix_web::test]
    async fn gossip_server_rejects_compressed_request_bodies() {
        use actix_web::{
            http::{StatusCode, header},
            test,
        };

        let app = test::init_service(
            App::new()
                .app_data(web::JsonConfig::default().limit(1024))
                .wrap(from_fn(reject_compressed_requests))
                .route(
                    "/gossip/test",
                    web::post().to(|body: web::Json<serde_json::Value>| async move {
                        HttpResponse::Ok().json(body.into_inner())
                    }),
                ),
        )
        .await;

        for encoding in ["br", "gzip", "deflate", "zstd"] {
            let req = test::TestRequest::post()
                .uri("/gossip/test")
                .insert_header((header::CONTENT_TYPE, "application/json"))
                .insert_header((header::CONTENT_ENCODING, encoding))
                .set_payload(vec![0_u8; 32])
                .to_request();
            let resp = test::call_service(&app, req).await;
            assert_eq!(
                resp.status(),
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "gossip server must reject {encoding:?} with 415 before decompression"
            );
        }

        let req = test::TestRequest::post()
            .uri("/gossip/test")
            .insert_header((header::CONTENT_TYPE, "application/json"))
            .set_payload(r#"{"ok":true}"#)
            .to_request();
        let resp = test::call_service(&app, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[test]
    fn rolling_upgrade_v1_shim_wire_serialization_matches_v1_schema() {
        use irys_types::{DataLedger, H256, LedgerIndexItem, U256};

        let node_info = NodeInfo {
            version: "1.2.3".to_string(),
            peer_count: 7,
            chain_id: 1270,
            height: 42,
            block_hash: H256::repeat_byte(0x11),
            block_index_height: 40,
            block_index_hash: H256::repeat_byte(0x22),
            pending_blocks: 2,
            is_syncing: false,
            current_sync_height: 40,
            uptime_secs: 900,
            mining_address: IrysAddress::repeat_byte(0x33),
            cumulative_difficulty: U256::from(12345_u64),
            ..Default::default()
        };

        let v1_json = serde_json::to_value(NodeInfoV1Shim::from(node_info)).expect("v1 info json");
        assert_eq!(
            v1_json["peerCount"],
            serde_json::json!(7),
            "V1 NodeInfo must serialize peerCount as a bare integer"
        );
        assert_eq!(v1_json["chainId"], serde_json::json!("1270"));
        assert_eq!(v1_json["height"], serde_json::json!("42"));
        assert_eq!(v1_json["blockIndexHeight"], serde_json::json!("40"));
        assert_eq!(v1_json["pendingBlocks"], serde_json::json!("2"));
        assert_eq!(v1_json["isSyncing"], serde_json::json!(false));
        assert_eq!(v1_json["currentSyncHeight"], serde_json::json!("40"));
        assert_eq!(v1_json["uptimeSecs"], serde_json::json!("900"));
        assert!(v1_json.get("protocolVersion").is_none());

        // Intentionally supply Submit before Publish to verify positional sorting.
        let index_item = BlockIndexItem {
            block_hash: H256::repeat_byte(0x44),
            num_ledgers: 2,
            ledgers: vec![
                LedgerIndexItem {
                    total_chunks: 200,
                    tx_root: H256::repeat_byte(0x55),
                    ledger: DataLedger::Submit,
                },
                LedgerIndexItem {
                    total_chunks: 100,
                    tx_root: H256::repeat_byte(0x66),
                    ledger: DataLedger::Publish,
                },
            ],
        };
        let v1_index_json =
            serde_json::to_value(BlockIndexItemV1Shim::from(index_item)).expect("v1 index json");
        assert_eq!(
            v1_index_json["num_ledgers"],
            serde_json::json!(2),
            "V1 BlockIndexItem must include num_ledgers"
        );
        let ledgers = v1_index_json["ledgers"].as_array().expect("ledgers array");
        assert_eq!(ledgers.len(), 2);
        assert_eq!(ledgers[0]["ledger"], serde_json::json!("Publish"));
        assert_eq!(ledgers[0]["total_chunks"], serde_json::json!("100"));
        assert_eq!(ledgers[1]["ledger"], serde_json::json!("Submit"));
        assert_eq!(ledgers[1]["total_chunks"], serde_json::json!("200"));
    }

    #[actix_web::test]
    async fn rolling_upgrade_v1_shim_routes_serve_v1_payloads_and_keep_v2_only_protocol_version() {
        use crate::tests::util::data_handler_stub;
        use actix_web::{http::StatusCode, test};
        use irys_domain::chain_sync_state::ChainSyncState;
        use irys_types::{DataLedger, H256, LedgerIndexItem};

        let temp_dir = TempDirBuilder::new().with_tracing().build();
        let cache_dir = TempDirBuilder::new().build();
        let node_config = NodeConfig::testing();
        let config = Config::new_with_random_peer_id(node_config);
        let db = irys_database::DatabaseProvider::for_testing(temp_dir.path(), cache_dir.path())
            .expect("test db");
        let (tx, _rx) = mpsc::unbounded_channel();
        let peer_list = PeerList::new(
            &config,
            &db,
            PeerNetworkSender::new(tx),
            tokio::sync::broadcast::channel::<irys_domain::PeerEvent>(16).0,
        )
        .expect("peer list");
        let peer_addr = PeerAddress {
            gossip: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9100)),
            api: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9101)),
            execution: RethPeerInfo::default(),
        };
        let miner = IrysAddress::new([0x21_u8; 20]);
        peer_list.add_or_update_peer(
            PeerListItem {
                peer_id: IrysPeerId::from(miner),
                mining_address: miner,
                address: peer_addr,
                reputation_score: PeerScore::new(PeerScore::INITIAL),
                is_online: true,
                protocol_version: ProtocolVersion::V2,
                ..Default::default()
            },
            true,
        );

        let handler = data_handler_stub(&config, &peer_list, db, ChainSyncState::new(false, false));
        handler
            .block_index
            .read()
            .push_item(
                &BlockIndexItem {
                    block_hash: H256::repeat_byte(0xAB),
                    num_ledgers: 2,
                    ledgers: vec![
                        LedgerIndexItem {
                            total_chunks: 50,
                            tx_root: H256::zero(),
                            ledger: DataLedger::Publish,
                        },
                        LedgerIndexItem {
                            total_chunks: 80,
                            tx_root: H256::zero(),
                            ledger: DataLedger::Submit,
                        },
                    ],
                },
                0,
            )
            .expect("push block index item");

        let server = GossipServer::new(handler, peer_list, 4, 1, CancellationToken::new());
        let app = test::init_service(
            App::new()
                .app_data(Data::new(server))
                .service(GossipServer::<MempoolStub, BlockDiscoveryStub>::routes()),
        )
        .await;

        // 1. GET /gossip/info -> V1 NodeInfo with bare integer peerCount
        let resp = test::call_service(
            &app,
            test::TestRequest::get().uri("/gossip/info").to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(
            body["Accepted"]["peerCount"],
            serde_json::json!(1),
            "/gossip/info must return bare integer peerCount"
        );

        // Contrast: GET /gossip/v2/info -> V2 NodeInfo with stringified peerCount
        let resp = test::call_service(
            &app,
            test::TestRequest::get().uri("/gossip/v2/info").to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = test::read_body_json(resp).await;
        assert_eq!(body["Accepted"]["peerCount"], serde_json::json!("1"));

        // 2. GET /gossip/block-index -> V1 BlockIndexItem with num_ledgers
        let resp = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/gossip/block-index?height=0&limit=10")
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: serde_json::Value = test::read_body_json(resp).await;
        let items = body["Accepted"].as_array().expect("block index array");
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0]["num_ledgers"],
            serde_json::json!(2),
            "/gossip/block-index must include num_ledgers"
        );

        // 3. GET /gossip/peer-list -> Accepted(Vec<PeerAddress>)
        let resp = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/gossip/peer-list")
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body: GossipResponse<Vec<PeerAddress>> = test::read_body_json(resp).await;
        assert!(matches!(body, GossipResponse::Accepted(peers) if peers == vec![peer_addr]));

        // 4. GET /gossip/protocol_version still advertises V2 only ([2])
        let resp = test::call_service(
            &app,
            test::TestRequest::get()
                .uri("/gossip/protocol_version")
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);
        let versions: Vec<u32> = test::read_body_json(resp).await;
        assert_eq!(versions, vec![2]);

        // 5. Other V1 routes remain removed (404)
        let resp = test::call_service(
            &app,
            test::TestRequest::post().uri("/gossip/block").to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    /// Two V2 peers share a mining key and a source IP. Each request that
    /// names its peer id is that peer. Reject unknown or missing IDs even
    /// when the miner and source IP match.
    #[actix_web::test]
    async fn v2_data_routes_require_the_registered_peer_id() {
        use crate::tests::util::data_handler_stub;
        use actix_web::test;
        use irys_domain::ChainSyncState;

        let mining = IrysAddress::from([0x11; 20]);
        let ip = Ipv4Addr::new(10, 4, 0, 4);
        let peer_a = IrysPeerId::from([0xA1; 20]);
        let peer_b = IrysPeerId::from([0xB1; 20]);
        let peer_list = scored_peer_list();
        peer_list.add_or_update_peer(shared_peer([0xA1; 20], mining, ip, 19001), true);
        peer_list.add_or_update_peer(shared_peer([0xB1; 20], mining, ip, 19002), true);

        let temp_dir = TempDirBuilder::new().build();
        let cache_dir = TempDirBuilder::new().build();
        let db = irys_database::DatabaseProvider::for_testing(temp_dir.path(), cache_dir.path())
            .expect("test database");
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let handler = data_handler_stub(&config, &peer_list, db, ChainSyncState::new(false, false));
        let tracker = handler.data_request_tracker.clone();
        let server = GossipServer::new(handler, peer_list, 4, 1, CancellationToken::new());
        let app = test::init_service(
            App::new()
                .app_data(Data::new(server))
                .service(GossipServer::<MempoolStub, BlockDiscoveryStub>::routes()),
        )
        .await;

        let source = SocketAddr::V4(SocketAddrV4::new(ip, 9));
        let handshake = serde_json::json!({
            "Rejected": { "HandshakeRequired": "RequestOriginDoesNotMatchExpected" }
        });
        let with_id = |peer_id: IrysPeerId| wire_types::GossipRequestV2 {
            peer_id,
            miner_address: mining,
            data: wire_types::GossipDataRequestV2::BlockHeader(irys_types::H256::zero()),
        };
        for path in ["/gossip/v2/pull_data", "/gossip/v2/get_data"] {
            tracker.clear();
            let mut without_id = serde_json::to_value(with_id(peer_a)).unwrap();
            without_id.as_object_mut().unwrap().remove("peer_id");
            let request = test::TestRequest::post()
                .uri(path)
                .peer_addr(source)
                .set_json(without_id)
                .to_request();
            let response = test::call_service(&app, request).await;
            assert_eq!(response.status(), actix_web::http::StatusCode::BAD_REQUEST);
            assert!(tracker.get_peer_stats(&peer_a).is_none());
            assert!(tracker.get_peer_stats(&peer_b).is_none());

            for (label, body) in [
                (
                    "peer A",
                    serde_json::to_value(with_id(peer_a)).expect("peer A json"),
                ),
                (
                    "peer B",
                    serde_json::to_value(with_id(peer_b)).expect("peer B json"),
                ),
                (
                    "unknown peer id",
                    serde_json::to_value(with_id(IrysPeerId::from([0xEE; 20])))
                        .expect("unknown id json"),
                ),
            ] {
                let expected_id = match label {
                    "peer A" => Some(peer_a),
                    "peer B" => Some(peer_b),
                    _ => None,
                };
                tracker.clear();
                let request = test::TestRequest::post()
                    .uri(path)
                    .peer_addr(source)
                    .set_json(body)
                    .to_request();
                let response = test::call_service(&app, request).await;
                let status = response.status();
                let bytes = test::read_body(response).await;
                let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                    panic!(
                        "{path} {label}: status {status}, body {}",
                        String::from_utf8_lossy(&bytes)
                    )
                });
                if let Some(peer_id) = expected_id {
                    assert!(
                        json.get("Accepted").is_some(),
                        "{path} must admit {label}, got {json}"
                    );
                    assert_eq!(
                        tracker
                            .get_peer_stats(&peer_id)
                            .map(|record| record.request_count),
                        Some(1),
                        "{path} must hand {label} to the data handler"
                    );
                    let other = if peer_id == peer_a { peer_b } else { peer_a };
                    assert!(
                        tracker.get_peer_stats(&other).is_none(),
                        "{path} recorded the other peer for {label}"
                    );
                } else {
                    assert_eq!(json, handshake, "{path} must reject {label}");
                    assert!(
                        tracker.get_peer_stats(&peer_a).is_none()
                            && tracker.get_peer_stats(&peer_b).is_none(),
                        "{path} recorded a peer for rejected {label}"
                    );
                }
            }
        }
    }
}
