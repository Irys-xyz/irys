use eyre::Result;
use irys_types::{
    BlockIndexItem, BlockIndexQuery, CombinedBlockHeader, CommitmentTransaction,
    DataTransactionHeader, H256, IrysTransactionResponse, NodeInfo,
};
pub use reqwest::{Client, StatusCode, Url};
use serde::{Serialize, de::DeserializeOwned};
use std::net::SocketAddr;
use std::time::Duration;

pub mod ext;
pub use ext::ApiClientExt;
pub mod receipt;
pub use receipt::{
    ByteRangeError, HttpTrustedChain, MAX_VERIFIED_CHUNK_RANGE_BYTES, ReceiptClientError,
    TrustedCanonicalBlock, TrustedChain, TrustedConsensus, TrustedPacking, TrustedReceipt,
    VerifiedDataRange, VerifiedReceipt, chunk_range_for_bytes,
};

pub const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

/// Error text keeps a short prefix so a large body cannot fill a log line.
const ERROR_BODY_PREVIEW_BYTES: usize = 512;

/// Upper bound for one receipt body. The request uses the smaller of this
/// value and the configured peer response limit.
pub(crate) const TX_RECEIPT_RESPONSE_CAP: u64 = 64 * 1024;

pub(crate) fn error_body_preview(text: &str) -> &str {
    if text.len() <= ERROR_BODY_PREVIEW_BYTES {
        text
    } else {
        let end = text.floor_char_boundary(ERROR_BODY_PREVIEW_BYTES);
        &text[..end]
    }
}

/// Status and body from one capped GET. The body is at most `cap` bytes.
pub(crate) struct CappedBody {
    pub status: StatusCode,
    pub body: Vec<u8>,
}

/// A JSON body, an empty 200, or a 404. Callers decide which of the last two
/// mean "absent".
enum JsonResponse<T> {
    Value(T),
    Empty,
    NotFound,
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

pub(crate) fn extend_url(base: &Url, segments: &[&str]) -> Result<Url> {
    let mut url = base.clone(); // clone: Url has no borrow-friendly path_segments_mut API
    url.path_segments_mut()
        .map_err(|()| eyre::eyre!("URL cannot be a base: {}", base))?
        .pop_if_empty()
        .extend(segments);
    Ok(url)
}

pub(crate) fn receipt_ledger_name(ledger: irys_types::DataLedger) -> &'static str {
    match ledger {
        irys_types::DataLedger::Publish => "publish",
        irys_types::DataLedger::Submit => "submit",
        irys_types::DataLedger::OneYear => "one_year",
        irys_types::DataLedger::ThirtyDay => "thirty_day",
    }
}

pub enum Method {
    GET,
    POST,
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
    /// Receipt fetches. Replacing [`Self::client`] does not change this
    /// transport, so a caller cannot turn receipt redirects back on.
    receipt_client: Client,
    max_peer_response_bytes: u64,
}

fn http_client(redirects: reqwest::redirect::Policy) -> Client {
    Client::builder()
        .redirect(redirects)
        .timeout(CLIENT_TIMEOUT)
        .read_timeout(CLIENT_TIMEOUT)
        .build()
        .expect("reqwest client builds with a fixed timeout")
}

impl Default for IrysApiClient {
    fn default() -> Self {
        Self::new(irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES)
    }
}

impl IrysApiClient {
    pub fn new(max_peer_response_bytes: u64) -> Self {
        // No API route redirects. Following one would let an untrusted
        // server choose the next host. Receipt requests use a second client
        // so replacing `client` cannot change that policy for them.
        let client = http_client(reqwest::redirect::Policy::none());
        Self {
            client,
            receipt_client: http_client(reqwest::redirect::Policy::none()),
            max_peer_response_bytes,
        }
    }

    async fn read_capped_bytes(
        &self,
        mut response: reqwest::Response,
        cap: u64,
    ) -> Result<Vec<u8>, String> {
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
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
        let url = extend_url(&peer_base_url(peer)?, &segments)?;
        self.make_request_url(url.as_str(), method, body).await
    }

    /// Send `method` to `url`.
    ///
    /// Redirects are off. The client does not follow one, including the
    /// server root redirect from `/` to `/v1/info`. Typed routes already
    /// request `/v1`.
    pub async fn make_request_url<RESBODY: DeserializeOwned, REQBODY: Serialize>(
        &self,
        url: &str,
        method: Method,
        body: Option<&REQBODY>,
    ) -> Result<Option<RESBODY>> {
        Ok(
            match self
                .read_json(
                    &self.client,
                    url,
                    method,
                    body,
                    self.max_peer_response_bytes,
                )
                .await?
            {
                JsonResponse::Value(value) => Some(value),
                // POST routes use an empty 200 for success. 404 stays absent here.
                JsonResponse::Empty | JsonResponse::NotFound => None,
            },
        )
    }

    /// GET that keeps the HTTP status and a capped body.
    ///
    /// Uses the private no-redirect client, not `client`. The ranged receipt
    /// path classifies two statuses itself. Other callers stay on
    /// [`Self::get_json_capped`].
    pub(crate) async fn get_capped(&self, url: &str, cap: u64) -> Result<CappedBody> {
        let response = self.receipt_client.get(url).send().await?;
        let status = response.status();
        let body = self
            .read_capped_bytes(response, cap)
            .await
            .map_err(|error| {
                eyre::eyre!("API request {url} failed with status: {status} - {error}")
            })?;
        Ok(CappedBody { status, body })
    }

    /// JSON GET. Only 404 is absence. An empty 200 is an error: it is not a
    /// missing resource.
    pub(crate) async fn get_json_capped<T: DeserializeOwned>(
        &self,
        url: &str,
        cap: u64,
    ) -> Result<Option<T>> {
        self.get_json_with(&self.client, url, cap).await
    }

    /// Receipt JSON. Uses the private no-redirect client, not `client`.
    pub(crate) async fn get_receipt_json<T: DeserializeOwned>(
        &self,
        url: &str,
        cap: u64,
    ) -> Result<Option<T>> {
        self.get_json_with(&self.receipt_client, url, cap).await
    }

    async fn get_json_with<T: DeserializeOwned>(
        &self,
        http: &Client,
        url: &str,
        cap: u64,
    ) -> Result<Option<T>> {
        match self
            .read_json(http, url, Method::GET, None::<&()>, cap)
            .await?
        {
            JsonResponse::Value(value) => Ok(Some(value)),
            JsonResponse::NotFound => Ok(None),
            JsonResponse::Empty => Err(eyre::eyre!("GET {url} returned an empty body")),
        }
    }

    async fn read_json<RESBODY: DeserializeOwned, REQBODY: Serialize>(
        &self,
        http: &Client,
        url: &str,
        method: Method,
        body: Option<&REQBODY>,
        cap: u64,
    ) -> Result<JsonResponse<RESBODY>> {
        let mut request = match method {
            Method::GET => http.get(url),
            Method::POST => http.post(url),
        };

        if let Some(body) = body {
            request = request.json(body);
        }

        let response = request.send().await?;
        let status = response.status();

        match status {
            StatusCode::OK => {
                let bytes = self
                    .read_capped_bytes(response, cap)
                    .await
                    .map_err(|error| eyre::eyre!(error))?;
                let text = std::str::from_utf8(&bytes)
                    .map_err(|_| eyre::eyre!("peer response is not valid utf-8"))?;
                if text.trim().is_empty() {
                    return Ok(JsonResponse::Empty);
                }
                let body: RESBODY = serde_json::from_str(text).map_err(|error| {
                    // The Display of a data error repeats the bad value. An
                    // invalid enum can copy the whole body into the message.
                    // Keep the category, the position, and one short preview.
                    let category = match error.classify() {
                        serde_json::error::Category::Io => "io",
                        serde_json::error::Category::Syntax => "syntax",
                        serde_json::error::Category::Data => "data",
                        serde_json::error::Category::Eof => "eof",
                    };
                    eyre::eyre!(
                        "{url}: Failed to parse JSON ({category}) at line {} column {} - Response: {}",
                        error.line(),
                        error.column(),
                        error_body_preview(text)
                    )
                })?;
                Ok(JsonResponse::Value(body))
            }
            StatusCode::NOT_FOUND => Ok(JsonResponse::NotFound),
            _ => {
                let error_text = match self.read_capped_bytes(response, cap).await {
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
                    error_body_preview(&error_text)
                ))
            }
        }
    }

    pub async fn get_transaction_url(
        &self,
        url: &Url,
        tx_id: H256,
    ) -> Result<IrysTransactionResponse> {
        let url = extend_url(url, &["tx", &tx_id.to_string()])?;
        self.make_request_url(url.as_str(), Method::GET, None::<&()>)
            .await?
            .ok_or_else(|| eyre::eyre!("Expected transaction response to have a body: {}", tx_id))
    }

    pub async fn post_transaction_url(
        &self,
        url: &Url,
        transaction: DataTransactionHeader,
    ) -> Result<()> {
        let url = extend_url(url, &["tx"])?;
        self.make_request_url::<(), _>(url.as_str(), Method::POST, Some(&transaction))
            .await?;
        Ok(())
    }

    pub async fn post_commitment_transaction_url(
        &self,
        url: &Url,
        transaction: CommitmentTransaction,
    ) -> Result<()> {
        let url = extend_url(url, &["commitment-tx"])?;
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

    async fn get_block_url(
        &self,
        url: &Url,
        id: &str,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>> {
        let segments: &[&str] = if with_poa {
            &["block", id, "full"]
        } else {
            &["block", id]
        };
        let url = extend_url(url, segments)?;
        self.get_json_capped(url.as_str(), self.max_peer_response_bytes)
            .await
    }

    pub async fn get_block_by_hash_url(
        &self,
        url: &Url,
        block_hash: H256,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>> {
        self.get_block_url(url, &block_hash.to_string(), with_poa)
            .await
    }

    pub async fn get_block_by_height_url(
        &self,
        url: &Url,
        block_height: u64,
        with_poa: bool,
    ) -> Result<Option<CombinedBlockHeader>> {
        self.get_block_url(url, &block_height.to_string(), with_poa)
            .await
    }

    pub async fn get_block_index_url(
        &self,
        url: &Url,
        block_index_query: BlockIndexQuery,
    ) -> Result<Vec<BlockIndexItem>> {
        let mut url = extend_url(url, &["block-index"])?;
        url.query_pairs_mut()
            .append_pair("height", &block_index_query.height.to_string())
            .append_pair("limit", &block_index_query.limit.to_string());
        // 404 and an empty 200 are not an empty page. The route returns `[]`
        // when the range is past the tip.
        match self
            .get_json_capped(url.as_str(), self.max_peer_response_bytes)
            .await?
        {
            Some(block_index) => Ok(block_index),
            None => Err(eyre::eyre!("block index route returned 404")),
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
        let url = extend_url(url, &["tx", &tx_id.to_string(), "status"])?;
        self.make_request_url::<TransactionStatusResponse, _>(
            url.as_str(),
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

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;
    use rstest::rstest;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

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
                results.push(self.get_transaction(peer, tx_id).await?);
            }
            Ok(results)
        }
        async fn post_transaction(&self, _: SocketAddr, _: DataTransactionHeader) -> Result<()> {
            Ok(())
        }
        async fn post_commitment_transaction(
            &self,
            _: SocketAddr,
            _: CommitmentTransaction,
        ) -> Result<()> {
            Ok(())
        }
        async fn get_block_by_hash(
            &self,
            _: SocketAddr,
            _: H256,
            _: bool,
        ) -> Result<Option<CombinedBlockHeader>> {
            Ok(None)
        }
        async fn get_block_by_height(
            &self,
            _: SocketAddr,
            _: u64,
            _: bool,
        ) -> Result<Option<CombinedBlockHeader>> {
            Ok(None)
        }
        async fn get_block_index(
            &self,
            _: SocketAddr,
            _: BlockIndexQuery,
        ) -> Result<Vec<BlockIndexItem>> {
            Ok(vec![])
        }
        async fn node_info(&self, _: SocketAddr) -> Result<NodeInfo> {
            Ok(NodeInfo::default())
        }
        async fn get_transaction_status(
            &self,
            _: SocketAddr,
            _: H256,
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
        let IrysTransactionResponse::Storage(header) = mock
            .get_transaction("127.0.0.1:8080".parse().unwrap(), tx_id)
            .await
            .unwrap()
        else {
            panic!("Expected storage transaction");
        };
        assert!(header.eq_tx(&tx_header));
    }

    proptest! {
        #[test]
        fn peer_base_url_and_extend_url_invariants(
            a in 0_u8..=255_u8,
            b in 0_u8..=255_u8,
            c in 0_u8..=255_u8,
            d in 0_u8..=255_u8,
            port in 1_u16..=65535_u16,
        ) {
            let addr: SocketAddr = format!("{a}.{b}.{c}.{d}:{port}").parse().unwrap();
            let base = peer_base_url(addr).unwrap();
            prop_assert_eq!(base.scheme(), "http");
            // `Url::port()` returns `None` for scheme-default ports (80 for http).
            prop_assert_eq!(base.port_or_known_default(), Some(port));
            prop_assert_eq!(base.path(), "/v1");

            for segments in [
                &["tx", "abc123"][..],
                &["tx"],
                &["block", "latest"],
                &["block", "latest", "full"],
                &["block-index"],
                &["info"],
            ] {
                let url_str = extend_url(&base, segments).unwrap().to_string();
                prop_assert!(url_str.starts_with("http://"));
                prop_assert!(!url_str["http://".len()..].contains("//"), "double slash in {url_str}");
            }
        }
    }

    #[rstest]
    #[case("[::1]:8080", "http://[::1]:8080/v1")]
    #[case("[2001:db8::1]:3000", "http://[2001:db8::1]:3000/v1")]
    fn peer_base_url_ipv6_and_scoped_rejection(#[case] addr: &str, #[case] expected: &str) {
        assert_eq!(
            peer_base_url(addr.parse().unwrap()).unwrap().as_str(),
            expected
        );
        let scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
            std::net::Ipv6Addr::LOCALHOST,
            8080,
            0,
            1,
        ));
        assert!(peer_base_url(scoped).is_err());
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
        assert_eq!(
            extend_url(&Url::parse(base).unwrap(), segments)
                .unwrap()
                .as_str(),
            expected
        );
    }

    fn spawn_response(raw: Vec<u8>) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut req = [0_u8; 2048];
            let _ = stream.read(&mut req);
            stream.write_all(&raw).expect("write");
            stream.flush().expect("flush");
            let mut sink = [0_u8; 64];
            let _ = stream.read(&mut sink);
        });
        port
    }

    fn http_response(status: u16, body: &str) -> Vec<u8> {
        format!(
            "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .into_bytes()
    }

    fn http_chunked_response(body: &str) -> Vec<u8> {
        let (first, rest) = body.as_bytes().split_at(5);
        let mut raw =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        for part in [first, rest] {
            raw.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
            raw.extend_from_slice(part);
            raw.extend_from_slice(b"\r\n");
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        raw
    }

    /// First server answers 302. The second server counts hits and serves a marker.
    fn spawn_redirect_pair() -> (u16, Arc<AtomicUsize>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let secret_port = listener.local_addr().expect("addr").port();
        let recorded = Arc::clone(&hits);
        std::thread::spawn(move || {
            listener.set_nonblocking(true).expect("nonblocking");
            let started = Instant::now();
            while started.elapsed() <= Duration::from_secs(3) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        recorded.fetch_add(1, Ordering::SeqCst);
                        let mut req = [0_u8; 2048];
                        let _ = stream.read(&mut req);
                        stream
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\nConnection: close\r\n\r\nSECRET_MARKER")
                            .expect("reply");
                        break;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(e) => panic!("accept secret: {e}"),
                }
            }
        });
        let redirect = format!(
            "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{secret_port}/secret\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        (spawn_response(redirect.into_bytes()), hits)
    }

    async fn get_x(cap: u64, raw: Vec<u8>) -> Result<Option<serde_json::Value>> {
        let port = spawn_response(raw);
        IrysApiClient::new(cap)
            .make_request_url(
                &format!("http://127.0.0.1:{port}/v1/x"),
                Method::GET,
                None::<&()>,
            )
            .await
    }

    #[tokio::test]
    async fn response_cap_enforcement_and_error_previews() {
        // Content-Length over cap fails immediately without waiting for timeout.
        let started = Instant::now();
        let err = get_x(8, b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n".to_vec())
            .await
            .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2) && err.to_string().contains("exceeds cap")
        );

        // Chunked byte past cap fails before withheld 0-chunk and never leaks payload.
        let started = Instant::now();
        let msg = get_x(
            8,
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n8\r\n12345678\r\n1\r\nX\r\n"
                .to_vec(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            started.elapsed() < Duration::from_secs(2)
                && msg.contains("exceeds cap")
                && !msg.contains("12345678")
        );

        // Exact cap JSON parses cleanly.
        let body = get_x(
            7,
            b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 7\r\n\r\n{\"a\":1}".to_vec(),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(body["a"], 1);

        // Non-success over cap keeps status + cap diagnostic; under cap keeps body.
        let msg = get_x(
            8,
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 9\r\n\r\n".to_vec(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(msg.contains("exceeds cap") && msg.contains("500"));
        let msg = get_x(
            8,
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\n\r\nnope".to_vec(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(msg.contains("nope"));

        // 511 ASCII bytes + 2-byte char + tail marker past byte 512 truncates safely on UTF-8 boundary.
        let oversized = format!("{}éTAIL_MARKER", "a".repeat(511));
        for status in [500_u16, 200_u16] {
            let msg = get_x(8_192, http_response(status, &oversized))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                msg.contains(&"a".repeat(511))
                    && !msg.contains('é')
                    && !msg.contains("TAIL_MARKER"),
                "{msg}"
            );
        }

        // Invalid enum value is not echoed in serde data error message.
        let body = format!(r#"{{"status":"{}TAIL_MARKER"}}"#, "n".repeat(4_000));
        let port = spawn_response(http_response(200, &body));
        let msg = IrysApiClient::new(64 * 1024)
            .get_tx_receipt(
                format!("127.0.0.1:{port}").parse().unwrap(),
                H256([0_u8; 32]),
                irys_types::DataLedger::Submit,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            msg.len() <= ERROR_BODY_PREVIEW_BYTES + 400
                && !msg.contains("TAIL_MARKER")
                && msg.contains("(data)")
                && msg.contains("line ")
                && msg.contains("column "),
            "{msg}"
        );
    }

    #[tokio::test]
    async fn redirects_are_never_followed_even_when_public_client_is_replaced() {
        let assert_blocked = |msg: &str, port: Option<u16>, hits: &AtomicUsize| {
            assert!(msg.contains("status: 302"), "expected 302: {msg}");
            if let Some(p) = port {
                assert!(
                    msg.contains(&format!("127.0.0.1:{p}")),
                    "missing host: {msg}"
                );
            }
            assert!(
                !msg.contains("SECRET_MARKER"),
                "leaked redirect body: {msg}"
            );
            assert_eq!(hits.load(Ordering::SeqCst), 0, "followed redirect");
        };

        let (port, hits) = spawn_redirect_pair();
        let err = IrysApiClient::default()
            .make_request_url::<serde_json::Value, ()>(
                &format!("http://127.0.0.1:{port}/v1/tx/x/receipt"),
                Method::GET,
                None,
            )
            .await
            .unwrap_err();
        assert_blocked(&err.to_string(), Some(port), &hits);

        // Replacing the public client with a redirect-following one must not affect receipts or HttpTrustedChain.
        let api_client = IrysApiClient {
            client: Client::builder()
                .timeout(CLIENT_TIMEOUT)
                .read_timeout(CLIENT_TIMEOUT)
                .build()
                .unwrap(),
            ..IrysApiClient::default()
        };
        let (port, hits) = spawn_redirect_pair();
        let err = api_client
            .get_tx_receipt(
                format!("127.0.0.1:{port}").parse().unwrap(),
                H256([1_u8; 32]),
                irys_types::DataLedger::Submit,
            )
            .await
            .unwrap_err();
        assert_blocked(&err.to_string(), Some(port), &hits);

        let (capped_port, capped_hits) = spawn_redirect_pair();
        let capped = api_client
            .get_capped(&format!("http://127.0.0.1:{capped_port}/v1/x"), 64)
            .await
            .unwrap();
        assert_eq!(capped.status, StatusCode::FOUND);
        assert_eq!(capped_hits.load(Ordering::SeqCst), 0, "followed redirect");

        let (trusted_port, trusted_hits) = spawn_redirect_pair();
        let trusted = HttpTrustedChain::new(
            api_client,
            format!("127.0.0.1:{trusted_port}").parse().unwrap(),
        );
        assert_blocked(
            &trusted.geometry().await.unwrap_err().to_string(),
            None,
            &trusted_hits,
        );
    }

    #[rstest]
    #[case::over_64kib_default(None, 64 * 1024 + 1, false, 1024)]
    #[case::small_cap_fixed(Some(8), 321, false, 64)]
    #[case::small_cap_chunked(Some(8), 321, true, 64)]
    #[tokio::test]
    async fn receipt_response_caps_reject_oversized_bodies(
        #[case] custom_cap: Option<u64>,
        #[case] body_len: usize,
        #[case] chunked: bool,
        #[case] leak_probe_len: usize,
    ) {
        let body = "x".repeat(body_len);
        let raw = if chunked {
            http_chunked_response(&body)
        } else {
            http_response(200, &body)
        };
        let port = spawn_response(raw);
        let client = custom_cap.map_or_else(IrysApiClient::default, IrysApiClient::new);
        let msg = client
            .get_tx_receipt(
                format!("127.0.0.1:{port}").parse().unwrap(),
                H256([0_u8; 32]),
                irys_types::DataLedger::Submit,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            msg.contains("exceeds cap") && !msg.contains(&"x".repeat(leak_probe_len)),
            "{msg}"
        );
    }
}
