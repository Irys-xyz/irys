use eyre::Result;
use irys_api_routes::PublicRoute;
use irys_types::{
    BlockIndexItem, BlockIndexQuery, CombinedBlockHeader, CommitmentTransaction,
    DataTransactionHeader, H256, IrysTransactionResponse, NodeInfo, UnpackedChunk,
};
pub use reqwest::{Client, StatusCode, Url};
use serde::{Serialize, de::DeserializeOwned};
use std::net::SocketAddr;
use std::time::Duration;

pub mod ext;
pub use ext::ApiClientExt;

pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether a peer's answer means that it does not have the new route. A Problem with another
/// code means that the peer has the route and the entity is absent: a second request to the
/// old path would only ask the same question again.
fn should_fallback_to_legacy(status: StatusCode, content_type: Option<&str>, body: &[u8]) -> bool {
    if status != StatusCode::NOT_FOUND {
        return false;
    }
    let is_problem = content_type
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| {
            value
                .trim()
                .eq_ignore_ascii_case("application/problem+json")
        });
    if !is_problem {
        return true;
    }
    serde_json::from_slice::<serde_json::Value>(body)
        .is_ok_and(|problem| problem["code"] == "ROUTE_NOT_FOUND")
}

pub fn peer_base_url(peer: SocketAddr) -> Result<Url> {
    if let std::net::SocketAddr::V6(v6) = &peer
        && v6.scope_id() != 0
    {
        eyre::bail!("scoped IPv6 addresses are not supported in peer URLs: {peer}");
    }
    let mut url = Url::parse("http://placeholder/v1")
        .map_err(|e| eyre::eyre!("failed to parse base URL: {e}"))?;
    url.set_ip_host(peer.ip())
        .map_err(|()| eyre::eyre!("invalid IP for URL host: {}", peer.ip()))?;
    url.set_port(Some(peer.port()))
        .map_err(|()| eyre::eyre!("invalid port for URL: {}", peer.port()))?;
    Ok(url)
}

fn extend_url(base: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base.clone(); // clone: Url has no borrow-friendly path_segments_mut API
    url.path_segments_mut()
        .map_err(|()| eyre::eyre!("URL cannot be a base: {}", base))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

fn route_url(base: &Url, path: &str) -> Result<Url> {
    let relative = path
        .strip_prefix("/v1/")
        .ok_or_else(|| eyre::eyre!("public route does not start with /v1/: {path}"))?;
    let segments: Vec<_> = relative.split('/').collect();
    extend_url(base, &segments)
}

#[derive(Clone, Copy)]
pub enum Method {
    GET,
    POST,
}

/// Result of posting one chunk.
///
/// Only 204 confirms the chunk. 202 means that the node knows no header for
/// its commitment yet. 200 is the old path, which gives the same answer for a
/// parked chunk, and on an older node for a chunk that nothing has checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostedChunk {
    Checked,
    AcceptedNotChecked,
}

#[derive(serde::Deserialize)]
#[serde(untagged)]
enum BlockIndexResponse {
    Page { items: Vec<BlockIndexEntry> },
    Legacy(Vec<BlockIndexItem>),
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct BlockIndexEntry {
    block_hash: H256,
    num_ledgers: u8,
    ledgers: Vec<LedgerIndexEntry>,
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct LedgerIndexEntry {
    #[serde(with = "irys_types::serialization::string_u64")]
    total_chunks: u64,
    tx_root: H256,
    ledger_id: u32,
}

impl TryFrom<BlockIndexEntry> for BlockIndexItem {
    type Error = eyre::Error;

    fn try_from(value: BlockIndexEntry) -> Result<Self> {
        Ok(Self {
            block_hash: value.block_hash,
            num_ledgers: value.num_ledgers,
            ledgers: value
                .ledgers
                .into_iter()
                .map(|item| {
                    Ok(irys_types::LedgerIndexItem {
                        total_chunks: item.total_chunks,
                        tx_root: item.tx_root,
                        ledger: irys_types::DataLedger::try_from(item.ledger_id).map_err(|_| {
                            eyre::eyre!("peer returned invalid ledger id {}", item.ledger_id)
                        })?,
                    })
                })
                .collect::<Result<Vec<_>>>()?,
        })
    }
}

/// Trait defining the interface for the API client
#[async_trait::async_trait]
pub trait ApiClient: Clone + Unpin + Default + Send + Sync + 'static {
    /// Fetch a transaction header by its ID from a peer
    async fn get_transaction(
        &self,
        peer: SocketAddr,
        tx_id: H256,
    ) -> Result<IrysTransactionResponse>;

    /// Post a transaction header to a node
    async fn post_transaction(
        &self,
        peer: SocketAddr,
        transaction: DataTransactionHeader,
    ) -> Result<()>;

    /// Post a commitment transaction to a node
    async fn post_commitment_transaction(
        &self,
        peer: SocketAddr,
        transaction: CommitmentTransaction,
    ) -> Result<()>;

    /// Fetch multiple transaction headers by their IDs from a peer
    async fn get_transactions(
        &self,
        peer: SocketAddr,
        tx_ids: &[H256],
    ) -> Result<Vec<IrysTransactionResponse>>;

    /// Gets block by hash
    async fn get_block_by_hash(
        &self,
        peer: SocketAddr,
        block_hash: H256,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>>;

    /// Gets block by height
    async fn get_block_by_height(
        &self,
        peer: SocketAddr,
        block_height: u64,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>>;

    async fn get_latest_block(
        &self,
        peer: SocketAddr,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>>;

    async fn get_block_index(
        &self,
        peer: SocketAddr,
        block_index_query: BlockIndexQuery,
    ) -> Result<Vec<BlockIndexItem>>;

    async fn node_info(&self, peer: SocketAddr) -> Result<NodeInfo>;

    /// Get the transaction status (PENDING, INCLUDED, or CONFIRMED)
    async fn get_transaction_status(
        &self,
        peer: SocketAddr,
        tx_id: H256,
    ) -> Result<Option<TransactionStatusResponse>>;
}

pub use irys_types::{TransactionStatus, TransactionStatusResponse};

/// Real implementation of the API client that makes actual HTTP requests.
///
/// By default, requests are sent as `http://{peer}/v1{path}`. Use
/// [`IrysApiClient::make_request_url`] to override this pattern

#[derive(Clone, Debug)]
pub struct IrysApiClient {
    pub client: Client,
    max_peer_response_bytes: u64,
}

impl Default for IrysApiClient {
    fn default() -> Self {
        Self::new(irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES)
    }
}

impl IrysApiClient {
    pub fn new(max_peer_response_bytes: u64) -> Self {
        Self {
            client: Client::builder()
                .timeout(CLIENT_TIMEOUT)
                .read_timeout(CLIENT_TIMEOUT)
                .build()
                .expect("reqwest client builds with a fixed timeout"),
            max_peer_response_bytes,
        }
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

    pub(crate) async fn make_request<RESBODY: DeserializeOwned, REQBODY: Serialize>(
        &self,
        peer: SocketAddr,
        method: Method,
        path: &str,
        body: Option<&REQBODY>,
    ) -> Result<Option<RESBODY>> {
        let base = peer_base_url(peer)?;
        let url = if path.starts_with("/v1/") {
            route_url(&base, path)?
        } else {
            let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
            extend_url(&base, &segments)?
        };
        self.make_request_url(url.as_str(), method, body).await
    }

    /// Post one chunk. A missing new route falls
    /// back to `POST /v1/chunk` only when that 404 is not a Problem, or its code
    /// is `ROUTE_NOT_FOUND`.
    pub async fn post_chunk(&self, peer: SocketAddr, chunk: &UnpackedChunk) -> Result<PostedChunk> {
        let base = peer_base_url(peer)?;
        let new_url = route_url(&base, irys_api_routes::PublicRoute::Chunk.template())?;
        let legacy_url = route_url(&base, "/v1/chunk")?;
        let response = self
            .send_request(new_url.as_str(), Method::POST, Some(chunk))
            .await?;
        if response.status() != StatusCode::NOT_FOUND {
            return self.posted_chunk(new_url.as_str(), response).await;
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = self
            .read_capped_bytes(response)
            .await
            .map_err(|error| eyre::eyre!(error))?;
        if !should_fallback_to_legacy(StatusCode::NOT_FOUND, content_type.as_deref(), &bytes) {
            return Err(eyre::eyre!(
                "API request {} failed with status: 404 - {}",
                new_url,
                String::from_utf8_lossy(&bytes)
            ));
        }
        let legacy = self
            .send_request(legacy_url.as_str(), Method::POST, Some(chunk))
            .await?;
        self.posted_chunk(legacy_url.as_str(), legacy).await
    }

    async fn posted_chunk(&self, url: &str, response: reqwest::Response) -> Result<PostedChunk> {
        let status = response.status();
        let bytes = self
            .read_capped_bytes(response)
            .await
            .map_err(|error| eyre::eyre!(error))?;
        match status {
            StatusCode::NO_CONTENT => Ok(PostedChunk::Checked),
            status if status.is_success() => Ok(PostedChunk::AcceptedNotChecked),
            _ => Err(eyre::eyre!(
                "API request {} failed with status: {} - {}",
                url,
                status,
                String::from_utf8_lossy(&bytes)
            )),
        }
    }

    pub async fn make_request_url<RESBODY: DeserializeOwned, REQBODY: Serialize>(
        &self,
        url: &str,
        method: Method,
        body: Option<&REQBODY>,
    ) -> Result<Option<RESBODY>> {
        let response = self.send_request(url, method, body).await?;
        self.decode_response(url, method, response).await
    }

    async fn send_request<REQBODY: Serialize>(
        &self,
        url: &str,
        method: Method,
        body: Option<&REQBODY>,
    ) -> Result<reqwest::Response> {
        let mut request = match method {
            Method::GET => self.client.get(url),
            Method::POST => self.client.post(url),
        };

        if let Some(body) = body {
            request = request.json(body);
        }

        Ok(request.send().await?)
    }

    async fn decode_response<RESBODY: DeserializeOwned>(
        &self,
        url: &str,
        method: Method,
        response: reqwest::Response,
    ) -> Result<Option<RESBODY>> {
        let status = response.status();

        match status {
            status if status.is_success() => {
                let bytes = self
                    .read_capped_bytes(response)
                    .await
                    .map_err(|error| eyre::eyre!(error))?;
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| eyre::eyre!("peer response is not valid utf-8"))?;
                if text.trim().is_empty() {
                    return Ok(None);
                }
                let body: RESBODY = serde_json::from_str(text).map_err(|e| {
                    eyre::eyre!("{}: Failed to parse JSON: {} - Response: {}", url, e, text)
                })?;
                Ok(Some(body))
            }
            // An item that does not exist. After a POST it means that nothing was accepted.
            StatusCode::NOT_FOUND if matches!(method, Method::GET) => Ok(None),
            _ => {
                let error_text = match self.read_capped_bytes(response).await {
                    Ok(bytes) => String::from_utf8(bytes)
                        .unwrap_or_else(|_| "peer response is not valid utf-8".to_string()),
                    Err(cap_error) => {
                        return Err(eyre::eyre!(
                            "API request {url} failed with status: {status} - {cap_error}"
                        ));
                    }
                };
                Err(eyre::eyre!(
                    "API request {} failed with status: {} - {}",
                    url,
                    status,
                    error_text
                ))
            }
        }
    }

    pub(crate) async fn make_request_with_fallback<
        RESBODY: DeserializeOwned,
        REQBODY: Serialize,
    >(
        &self,
        peer: SocketAddr,
        method: Method,
        new_path: &str,
        legacy_path: &str,
        body: Option<&REQBODY>,
    ) -> Result<Option<RESBODY>> {
        let base = peer_base_url(peer)?;
        let new_url = route_url(&base, new_path)?;
        let legacy_url = route_url(&base, legacy_path)?;
        self.make_request_url_with_url_fallback(&new_url, &legacy_url, method, body)
            .await
    }

    async fn make_request_url_with_url_fallback<RESBODY: DeserializeOwned, REQBODY: Serialize>(
        &self,
        new_url: &Url,
        legacy_url: &Url,
        method: Method,
        body: Option<&REQBODY>,
    ) -> Result<Option<RESBODY>> {
        let response = self.send_request(new_url.as_str(), method, body).await?;
        if response.status() != StatusCode::NOT_FOUND {
            return self
                .decode_response(new_url.as_str(), method, response)
                .await;
        }

        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .map(str::to_owned);
        let bytes = self
            .read_capped_bytes(response)
            .await
            .map_err(|error| eyre::eyre!(error))?;
        if !should_fallback_to_legacy(StatusCode::NOT_FOUND, content_type.as_deref(), &bytes) {
            if matches!(method, Method::POST) {
                return Err(eyre::eyre!(
                    "API request {new_url} failed with status: 404 - {}",
                    String::from_utf8_lossy(&bytes)
                ));
            }
            return Ok(None);
        }

        self.make_request_url(legacy_url.as_str(), method, body)
            .await
    }

    pub async fn get_transaction_url(
        &self,
        url: &Url,
        tx_id: H256,
    ) -> Result<IrysTransactionResponse> {
        let new_path = PublicRoute::tx_by_id(&tx_id.to_string());
        let new_url = route_url(url, &new_path)?;
        let legacy_url = extend_url(url, &["tx", &tx_id.to_string()])?;
        self.make_request_url_with_url_fallback(&new_url, &legacy_url, Method::GET, None::<&()>)
            .await?
            .ok_or_else(|| eyre::eyre!("Expected transaction response to have a body: {}", tx_id))
    }

    pub async fn post_transaction_url(
        &self,
        url: &Url,
        transaction: DataTransactionHeader,
    ) -> Result<()> {
        let new_url = route_url(url, PublicRoute::Tx.template())?;
        let legacy_url = extend_url(url, &["tx"])?;
        self.make_request_url_with_url_fallback::<(), _>(
            &new_url,
            &legacy_url,
            Method::POST,
            Some(&transaction),
        )
        .await?;
        Ok(())
    }

    pub async fn post_commitment_transaction_url(
        &self,
        url: &Url,
        transaction: CommitmentTransaction,
    ) -> Result<()> {
        let url = route_url(url, PublicRoute::CommitmentTx.template())?;
        self.make_request_url::<(), _>(url.as_str(), Method::POST, Some(&transaction))
            .await?;
        Ok(())
    }

    pub async fn get_transactions_url(
        &self,
        url: &Url,
        tx_ids: &[H256],
    ) -> Result<Vec<IrysTransactionResponse>> {
        let mut results = Vec::with_capacity(tx_ids.len());
        for &tx_id in tx_ids {
            let result = self.get_transaction_url(url, tx_id).await?;
            results.push(result);
        }
        Ok(results)
    }

    pub async fn get_block_by_hash_url(
        &self,
        url: &Url,
        block_hash: H256,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>> {
        let hash_str = block_hash.to_string();
        self.get_block_url(url, &hash_str, with_poa).await
    }

    pub async fn get_block_by_height_url(
        &self,
        url: &Url,
        block_height: u64,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>> {
        let height_str = block_height.to_string();
        self.get_block_url(url, &height_str, with_poa).await
    }

    pub async fn get_latest_block_url(
        &self,
        url: &Url,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>> {
        self.get_block_url(url, "latest", with_poa).await
    }

    async fn get_block_url(
        &self,
        base: &Url,
        block: &str,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>> {
        let new_path = if with_poa {
            PublicRoute::block_full(block)
        } else {
            PublicRoute::block(block)
        };
        let new_url = route_url(base, &new_path)?;
        let legacy_segments: &[&str] = if with_poa {
            &["block", block, "full"]
        } else {
            &["block", block]
        };
        let legacy_url = extend_url(base, legacy_segments)?;
        self.make_request_url_with_url_fallback(&new_url, &legacy_url, Method::GET, None::<&()>)
            .await
    }

    pub async fn get_block_index_url(
        &self,
        url: &Url,
        block_index_query: BlockIndexQuery,
    ) -> Result<Vec<BlockIndexItem>> {
        let mut new_url = route_url(url, PublicRoute::Blocks.template())?;
        let limit = if block_index_query.limit == 0 {
            100
        } else {
            block_index_query.limit
        };
        new_url
            .query_pairs_mut()
            .append_pair("fromHeight", &block_index_query.height.to_string())
            .append_pair("order", "ASC")
            .append_pair("limit", &limit.to_string());
        let mut legacy_url = extend_url(url, &["block-index"])?;
        legacy_url
            .query_pairs_mut()
            .append_pair("height", &block_index_query.height.to_string())
            .append_pair("limit", &block_index_query.limit.to_string());
        let response = self
            .make_request_url_with_url_fallback::<BlockIndexResponse, _>(
                &new_url,
                &legacy_url,
                Method::GET,
                None::<&()>,
            )
            .await;
        match response {
            Ok(Some(BlockIndexResponse::Legacy(block_index))) => Ok(block_index),
            Ok(Some(BlockIndexResponse::Page { items })) => {
                items.into_iter().map(BlockIndexItem::try_from).collect()
            }
            Ok(None) => Ok(vec![]),
            Err(e) => Err(e),
        }
    }

    pub async fn node_info_url(&self, url: &Url) -> Result<NodeInfo> {
        let url = extend_url(url, &["info"])?;
        let response = self
            .make_request_url::<NodeInfo, _>(url.as_str(), Method::GET, None::<&()>)
            .await;
        match response {
            Ok(Some(node_info)) => Ok(node_info),
            Ok(None) => Err(eyre::eyre!("No response from peer")),
            Err(e) => Err(e),
        }
    }

    pub async fn get_transaction_status_url(
        &self,
        url: &Url,
        tx_id: H256,
    ) -> Result<Option<TransactionStatusResponse>> {
        let new_url = route_url(url, &PublicRoute::tx_status(&tx_id.to_string()))?;
        let legacy_url = extend_url(url, &["tx", &tx_id.to_string(), "status"])?;
        self.make_request_url_with_url_fallback::<TransactionStatusResponse, _>(
            &new_url,
            &legacy_url,
            Method::GET,
            None::<&()>,
        )
        .await
    }
}

#[async_trait::async_trait]
impl ApiClient for IrysApiClient {
    async fn get_transaction(
        &self,
        peer: SocketAddr,
        tx_id: H256,
    ) -> Result<IrysTransactionResponse> {
        self.get_transaction_url(&peer_base_url(peer)?, tx_id).await
    }

    async fn post_transaction(
        &self,
        peer: SocketAddr,
        transaction: DataTransactionHeader,
    ) -> Result<()> {
        self.post_transaction_url(&peer_base_url(peer)?, transaction)
            .await
    }

    async fn post_commitment_transaction(
        &self,
        peer: SocketAddr,
        transaction: CommitmentTransaction,
    ) -> Result<()> {
        self.post_commitment_transaction_url(&peer_base_url(peer)?, transaction)
            .await
    }

    async fn get_transactions(
        &self,
        peer: SocketAddr,
        tx_ids: &[H256],
    ) -> Result<Vec<IrysTransactionResponse>> {
        self.get_transactions_url(&peer_base_url(peer)?, tx_ids)
            .await
    }

    async fn get_block_by_hash(
        &self,
        peer: SocketAddr,
        block_hash: H256,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>> {
        self.get_block_by_hash_url(&peer_base_url(peer)?, block_hash, with_poa)
            .await
    }

    async fn get_block_by_height(
        &self,
        peer: SocketAddr,
        block_height: u64,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>> {
        self.get_block_by_height_url(&peer_base_url(peer)?, block_height, with_poa)
            .await
    }

    async fn get_latest_block(
        &self,
        peer: SocketAddr,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>> {
        self.get_latest_block_url(&peer_base_url(peer)?, with_poa)
            .await
    }

    async fn get_block_index(
        &self,
        peer: SocketAddr,
        block_index_query: BlockIndexQuery,
    ) -> Result<Vec<BlockIndexItem>> {
        self.get_block_index_url(&peer_base_url(peer)?, block_index_query)
            .await
    }

    async fn node_info(&self, peer: SocketAddr) -> Result<NodeInfo> {
        self.node_info_url(&peer_base_url(peer)?).await
    }

    async fn get_transaction_status(
        &self,
        peer: SocketAddr,
        tx_id: H256,
    ) -> Result<Option<TransactionStatusResponse>> {
        self.get_transaction_status_url(&peer_base_url(peer)?, tx_id)
            .await
    }
}

#[cfg(feature = "test-utils")]
pub mod test_utils {
    use super::*;
    use async_trait::async_trait;
    use eyre::eyre;

    #[derive(Default, Clone)]
    pub struct CountingMockClient {}

    #[async_trait]
    impl ApiClient for CountingMockClient {
        async fn get_transaction(
            &self,
            _peer: std::net::SocketAddr,
            _tx_id: H256,
        ) -> eyre::Result<IrysTransactionResponse> {
            Err(eyre!("No transactions found"))
        }
        async fn post_transaction(
            &self,
            _peer: std::net::SocketAddr,
            _transaction: DataTransactionHeader,
        ) -> eyre::Result<()> {
            Ok(())
        }

        async fn post_commitment_transaction(
            &self,
            _peer: SocketAddr,
            _transaction: CommitmentTransaction,
        ) -> Result<()> {
            Ok(())
        }

        async fn get_transactions(
            &self,
            _peer: std::net::SocketAddr,
            _tx_ids: &[H256],
        ) -> eyre::Result<Vec<IrysTransactionResponse>> {
            Ok(vec![])
        }

        async fn get_block_by_hash(
            &self,
            _peer: std::net::SocketAddr,
            _block_hash: H256,
            _with_poa: bool,
        ) -> eyre::Result<Option<CombinedBlockHeader>> {
            Ok(None)
        }

        async fn get_block_by_height(
            &self,
            _peer: SocketAddr,
            _block_height: u64,
            _with_poa: bool,
        ) -> Result<Option<CombinedBlockHeader>> {
            Ok(None)
        }

        async fn get_latest_block(
            &self,
            _peer: std::net::SocketAddr,
            _with_poa: bool,
        ) -> eyre::Result<Option<CombinedBlockHeader>> {
            Ok(None)
        }

        async fn get_block_index(
            &self,
            _peer: SocketAddr,
            _block_index_query: BlockIndexQuery,
        ) -> eyre::Result<Vec<BlockIndexItem>> {
            Ok(vec![])
        }

        async fn node_info(&self, _peer: SocketAddr) -> eyre::Result<NodeInfo> {
            Ok(NodeInfo::default())
        }

        async fn get_transaction_status(
            &self,
            _peer: SocketAddr,
            _tx_id: H256,
        ) -> Result<Option<TransactionStatusResponse>> {
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read as _, Write as _},
        net::TcpListener,
        sync::{Arc, Mutex},
    };

    fn spawn_responses(responses: Vec<String>) -> (u16, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let recorded_paths = Arc::clone(&paths);
        std::thread::spawn(move || {
            for response in responses {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut request = [0_u8; 4096];
                let length = stream.read(&mut request).expect("read request");
                let request = std::str::from_utf8(&request[..length]).expect("request utf-8");
                let path = request
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .expect("request path")
                    .to_owned();
                recorded_paths.lock().expect("path lock").push(path);
                stream.write_all(response.as_bytes()).expect("response");
                stream.flush().expect("flush");
            }
        });
        (port, paths)
    }

    fn response(status: &str, content_type: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    #[derive(Default, Clone)]
    pub(crate) struct MockApiClient {
        pub expected_transactions: std::collections::HashMap<H256, IrysTransactionResponse>,
    }

    #[async_trait::async_trait]
    impl ApiClient for MockApiClient {
        async fn get_transaction(
            &self,
            _peer: SocketAddr,
            tx_id: H256,
        ) -> Result<IrysTransactionResponse> {
            Ok(self
                .expected_transactions
                .get(&tx_id)
                .ok_or(eyre::eyre!("Transaction isn't found: {}", tx_id))?
                .clone())
        }

        async fn get_transactions(
            &self,
            peer: SocketAddr,
            tx_ids: &[H256],
        ) -> Result<Vec<IrysTransactionResponse>> {
            let mut results = Vec::with_capacity(tx_ids.len());

            for &tx_id in tx_ids {
                let result = self.get_transaction(peer, tx_id).await?;
                results.push(result);
            }

            Ok(results)
        }

        async fn post_transaction(
            &self,
            _peer: SocketAddr,
            _tx: DataTransactionHeader,
        ) -> Result<()> {
            Ok(())
        }

        async fn get_block_by_hash(
            &self,
            _peer: SocketAddr,
            _block_hash: H256,
            _with_poa: bool,
        ) -> Result<Option<CombinedBlockHeader>> {
            Ok(None)
        }

        async fn get_latest_block(
            &self,
            _peer: SocketAddr,
            _with_poa: bool,
        ) -> Result<Option<CombinedBlockHeader>> {
            Ok(None)
        }

        async fn get_block_index(
            &self,
            _peer: SocketAddr,
            _block_index_query: BlockIndexQuery,
        ) -> Result<Vec<BlockIndexItem>> {
            Ok(vec![])
        }

        async fn node_info(&self, _peer: SocketAddr) -> Result<NodeInfo> {
            Ok(NodeInfo::default())
        }

        async fn post_commitment_transaction(
            &self,
            _peer: SocketAddr,
            _transaction: CommitmentTransaction,
        ) -> Result<()> {
            Ok(())
        }

        async fn get_block_by_height(
            &self,
            _peer: SocketAddr,
            _block_height: u64,
            _with_poa: bool,
        ) -> Result<Option<CombinedBlockHeader>> {
            Ok(None)
        }

        async fn get_transaction_status(
            &self,
            _peer: SocketAddr,
            _tx_id: H256,
        ) -> Result<Option<TransactionStatusResponse>> {
            Ok(None)
        }
    }

    #[tokio::test]
    async fn test_mock_client() {
        let mut mock = MockApiClient::default();
        let tx_id = H256::random();
        let tx_header = DataTransactionHeader::default();
        mock.expected_transactions
            .insert(tx_id, IrysTransactionResponse::Storage(tx_header.clone()));

        let result = mock
            .get_transaction("127.0.0.1:8080".parse().unwrap(), tx_id)
            .await
            .unwrap();

        let result_header = match &result {
            IrysTransactionResponse::Storage(header) => header,
            _ => panic!("Expected storage transaction"),
        };
        assert!(result_header.eq_tx(&tx_header));
    }

    #[tokio::test]
    async fn old_peer_falls_back_to_the_legacy_path() {
        let (port, paths) = spawn_responses(vec![
            response("404 Not Found", "text/plain", "not found"),
            response("200 OK", "application/json", r#"{"source":"legacy"}"#),
        ]);
        let client = IrysApiClient::default();
        let base = Url::parse(&format!("http://127.0.0.1:{port}/v1")).expect("base URL");
        let new_url = route_url(&base, "/v1/txs/id").expect("new URL");
        let legacy_url = route_url(&base, "/v1/tx/id").expect("legacy URL");

        let body: serde_json::Value = client
            .make_request_url_with_url_fallback(&new_url, &legacy_url, Method::GET, None::<&()>)
            .await
            .expect("request")
            .expect("response body");

        assert_eq!(body["source"], "legacy");
        assert_eq!(
            *paths.lock().expect("path lock"),
            ["/v1/txs/id", "/v1/tx/id"]
        );
    }

    #[tokio::test]
    async fn new_peer_entity_not_found_does_not_fall_back() {
        let problem = r#"{"code":"NOT_FOUND"}"#;
        let (port, paths) = spawn_responses(vec![response(
            "404 Not Found",
            "application/problem+json",
            problem,
        )]);
        let client = IrysApiClient::default();
        let base = Url::parse(&format!("http://127.0.0.1:{port}/v1")).expect("base URL");
        let new_url = route_url(&base, "/v1/txs/id").expect("new URL");
        let legacy_url = route_url(&base, "/v1/tx/id").expect("legacy URL");

        let body: Option<serde_json::Value> = client
            .make_request_url_with_url_fallback(&new_url, &legacy_url, Method::GET, None::<&()>)
            .await
            .expect("request");

        assert!(body.is_none());
        assert_eq!(*paths.lock().expect("path lock"), ["/v1/txs/id"]);
    }

    #[tokio::test]
    async fn new_peer_entity_present_uses_only_the_new_path() {
        let (port, paths) = spawn_responses(vec![response(
            "200 OK",
            "application/json",
            r#"{"source":"new"}"#,
        )]);
        let client = IrysApiClient::default();
        let base = Url::parse(&format!("http://127.0.0.1:{port}/v1")).expect("base URL");
        let new_url = route_url(&base, "/v1/txs/id").expect("new URL");
        let legacy_url = route_url(&base, "/v1/tx/id").expect("legacy URL");

        let body: serde_json::Value = client
            .make_request_url_with_url_fallback(&new_url, &legacy_url, Method::GET, None::<&()>)
            .await
            .expect("request")
            .expect("response body");

        assert_eq!(body["source"], "new");
        assert_eq!(*paths.lock().expect("path lock"), ["/v1/txs/id"]);
    }

    use proptest::prelude::*;

    proptest! {
        #[test]
        fn peer_base_url_format(
            a in 0_u8..=255_u8,
            b in 0_u8..=255_u8,
            c in 0_u8..=255_u8,
            d in 0_u8..=255_u8,
            port in 1_u16..=65535_u16,
        ) {
            let addr_str = format!("{}.{}.{}.{}:{}", a, b, c, d, port);
            let addr: SocketAddr = addr_str.parse().unwrap();
            let url = peer_base_url(addr).unwrap();
            prop_assert_eq!(url.scheme(), "http");
            // `Url::port()` returns `None` for scheme-default ports (80 for http),
            // so use `port_or_known_default()` which reflects the effective port.
            prop_assert_eq!(url.port_or_known_default(), Some(port));
            prop_assert_eq!(url.path(), "/v1");
        }

        #[test]
        fn extend_url_never_panics_and_no_double_slash(
            a in 0_u8..=255_u8,
            b in 0_u8..=255_u8,
            c in 0_u8..=255_u8,
            d in 0_u8..=255_u8,
            port in 1_u16..=65535_u16,
        ) {
            let addr_str = format!("{}.{}.{}.{}:{}", a, b, c, d, port);
            let addr: SocketAddr = addr_str.parse().unwrap();
            let base = peer_base_url(addr).unwrap();

            for segments in [
                vec!["tx", "abc123"],
                vec!["tx"],
                vec!["block", "latest"],
                vec!["block", "latest", "full"],
                vec!["block-index"],
                vec!["info"],
            ] {
                let result = extend_url(&base, &segments);
                prop_assert!(result.is_ok());
                let url_str = result.unwrap().to_string();
                prop_assert!(url_str.starts_with("http://"));
                let after_scheme = &url_str["http://".len()..];
                prop_assert!(!after_scheme.contains("//"), "double slash in {url_str}");
            }
        }
    }

    use rstest::rstest;

    #[rstest]
    #[case("[::1]:8080", "http://[::1]:8080/v1")]
    #[case("[2001:db8::1]:3000", "http://[2001:db8::1]:3000/v1")]
    fn peer_base_url_ipv6(#[case] addr: &str, #[case] expected: &str) {
        let addr: SocketAddr = addr.parse().unwrap();
        let url = peer_base_url(addr).unwrap();
        assert_eq!(url.as_str(), expected);
    }

    #[test]
    fn peer_base_url_rejects_scoped_ipv6() {
        let addr = SocketAddr::V6(std::net::SocketAddrV6::new(
            std::net::Ipv6Addr::LOCALHOST,
            8080,
            0,
            1,
        ));
        assert!(peer_base_url(addr).is_err());
    }

    #[rstest]
    #[case("http://127.0.0.1:8080/v1", &["tx", "abc"], "http://127.0.0.1:8080/v1/tx/abc")]
    #[case("http://127.0.0.1:8080/v1", &["block", "latest"], "http://127.0.0.1:8080/v1/block/latest")]
    #[case("http://10.0.0.1:3000/v1", &["info"], "http://10.0.0.1:3000/v1/info")]
    #[case("http://10.0.0.1:3000/v1", &["block", "0", "full"], "http://10.0.0.1:3000/v1/block/0/full")]
    #[case("http://192.168.1.1:9000/v1", &["commitment-tx"], "http://192.168.1.1:9000/v1/commitment-tx")]
    fn extend_url_known_cases(
        #[case] base: &str,
        #[case] segments: &[&str],
        #[case] expected: &str,
    ) {
        let base = Url::parse(base).unwrap();
        let result = extend_url(&base, segments).unwrap();
        assert_eq!(result.as_str(), expected);
    }
}

#[cfg(test)]
mod cap_tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    fn spawn_raw(response_prefix: &'static [u8], then_body: &'static [u8]) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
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
        port
    }

    #[tokio::test]
    async fn a_post_that_answers_404_is_an_error() {
        let port = spawn_raw(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n", b"");
        let error = IrysApiClient::new(64)
            .make_request_url::<(), _>(
                &format!("http://127.0.0.1:{port}/v1/commitment-txs"),
                Method::POST,
                Some(&serde_json::json!({})),
            )
            .await
            .expect_err("nothing accepted the body");
        assert!(error.to_string().contains("404"), "{error}");
    }

    #[tokio::test]
    async fn content_length_over_cap_fails_before_the_timeout() {
        let port = spawn_raw(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n", b"");
        let client = IrysApiClient::new(8);
        let started = Instant::now();
        let err = client
            .make_request_url::<serde_json::Value, ()>(
                &format!("http://127.0.0.1:{port}/v1/x"),
                Method::GET,
                None,
            )
            .await
            .expect_err("over-cap Content-Length");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "waited {:?} — the reader consumed the body or the timeout",
            started.elapsed()
        );
        let msg = err.to_string();
        assert!(msg.contains("exceeds cap"), "{msg}");
    }

    #[tokio::test]
    async fn chunked_byte_past_the_cap_fails_before_eof() {
        // Two complete chunks (8 bytes, then 1). The terminating 0-chunk is withheld.
        let port = spawn_raw(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
            b"8\r\n12345678\r\n1\r\nX\r\n",
        );
        let client = IrysApiClient::new(8);
        let started = Instant::now();
        let err = client
            .make_request_url::<serde_json::Value, ()>(
                &format!("http://127.0.0.1:{port}/v1/x"),
                Method::GET,
                None,
            )
            .await
            .expect_err("ninth byte");
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "waited {:?} for a withheld EOF",
            started.elapsed()
        );
        let msg = err.to_string();
        assert!(msg.contains("exceeds cap"), "{msg}");
        assert!(
            !msg.contains("12345678"),
            "payload leaked into the error: {msg}"
        );
    }

    #[tokio::test]
    async fn exact_cap_json_is_parsed() {
        let port = spawn_raw(
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 7\r\n\r\n",
            b"{\"a\":1}",
        );
        let client = IrysApiClient::new(7);
        let body = client
            .make_request_url::<serde_json::Value, ()>(
                &format!("http://127.0.0.1:{port}/v1/x"),
                Method::GET,
                None,
            )
            .await
            .expect("exact cap")
            .expect("body");
        assert_eq!(body["a"], 1);
    }

    #[tokio::test]
    async fn non_success_over_cap_keeps_the_diagnostic() {
        let port = spawn_raw(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 9\r\n\r\n",
            b"",
        );
        let client = IrysApiClient::new(8);
        let err = client
            .make_request_url::<serde_json::Value, ()>(
                &format!("http://127.0.0.1:{port}/v1/x"),
                Method::GET,
                None,
            )
            .await
            .expect_err("500 over cap");
        let msg = err.to_string();
        assert!(msg.contains("exceeds cap"), "{msg}");
        assert!(msg.contains("500"), "{msg}");
    }

    #[tokio::test]
    async fn non_success_under_cap_still_includes_the_body() {
        let port = spawn_raw(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\n\r\n",
            b"nope",
        );
        let client = IrysApiClient::new(8);
        let err = client
            .make_request_url::<serde_json::Value, ()>(
                &format!("http://127.0.0.1:{port}/v1/x"),
                Method::GET,
                None,
            )
            .await
            .expect_err("500 under cap");
        assert!(err.to_string().contains("nope"), "{}", err);
    }

    fn one_chunk() -> irys_types::UnpackedChunk {
        irys_types::UnpackedChunk {
            data_root: irys_types::DataRoot(irys_types::H256::from([1_u8; 32])),
            data_size: 1,
            tx_offset: irys_types::TxChunkOffset::from(0),
            data_path: Default::default(),
            bytes: Default::default(),
        }
    }

    fn peer(port: u16) -> std::net::SocketAddr {
        std::net::SocketAddr::from(([127, 0, 0, 1], port))
    }

    #[tokio::test]
    async fn post_chunk_reports_202_as_accepted_but_not_checked() {
        let port = spawn_raw(b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\n\r\n", b"");
        let posted = IrysApiClient::new(64)
            .post_chunk(peer(port), &one_chunk())
            .await
            .expect("202 is success");
        assert_eq!(posted, PostedChunk::AcceptedNotChecked);
    }

    #[tokio::test]
    async fn only_204_reports_a_checked_chunk() {
        let no_content = spawn_raw(b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\n\r\n", b"");
        let checked = IrysApiClient::new(64)
            .post_chunk(peer(no_content), &one_chunk())
            .await
            .expect("204 is success");
        assert_eq!(checked, PostedChunk::Checked);

        let ok = spawn_raw(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n", b"");
        let legacy = IrysApiClient::new(64)
            .post_chunk(peer(ok), &one_chunk())
            .await
            .expect("200 is success");
        assert_eq!(legacy, PostedChunk::AcceptedNotChecked);
    }

    #[tokio::test]
    async fn post_chunk_rejects_a_400() {
        let port = spawn_raw(
            b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n",
            b"",
        );
        let err = IrysApiClient::new(64)
            .post_chunk(peer(port), &one_chunk())
            .await
            .expect_err("400 is not success");
        assert!(err.to_string().contains("400"), "{err}");
    }
}
