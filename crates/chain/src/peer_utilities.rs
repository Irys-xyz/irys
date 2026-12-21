use crate::metrics;
pub use irys_reth_node_bridge::node::{RethNode, RethNodeAddOns, RethNodeHandle, RethNodeProvider};
use irys_types::{
    BlockIndexItem, CombinedBlockHeader, CommitmentTransaction, IrysBlockHeader,
    IrysTransactionResponse,
};
use reqwest::StatusCode;
use serde::de::DeserializeOwned;
use std::net::SocketAddr;
use std::time::Duration;
use tracing::warn;

const PEER_CLIENT_TIMEOUT: Duration = Duration::from_secs(5);

async fn client_request(url: &str) -> reqwest::Response {
    let client = reqwest::Client::new();
    client.get(url).send().await.expect("client request")
}

pub async fn info_endpoint_request(address: &str) -> reqwest::Response {
    client_request(&format!("{address}/v1/info")).await
}

pub async fn block_index_endpoint_request(
    address: &str,
    height: u64,
    limit: u64,
) -> reqwest::Response {
    client_request(&format!(
        "{address}/v1/block-index?height={height}&limit={limit}"
    ))
    .await
}

/// Maximum bytes of an error or malformed peer response body included in diagnostics.
const MAX_ERROR_BODY_PREVIEW_BYTES: usize = 512;

fn error_body_preview(body: &str) -> String {
    if body.len() <= MAX_ERROR_BODY_PREVIEW_BYTES {
        return body.to_owned();
    }
    let mut end = MAX_ERROR_BODY_PREVIEW_BYTES;
    while end > 0 && !body.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}... (truncated, {} bytes total)",
        &body[..end],
        body.len()
    )
}

fn peer_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(PEER_CLIENT_TIMEOUT)
        .read_timeout(PEER_CLIENT_TIMEOUT)
        .build()
        .expect("reqwest client builds with a fixed timeout")
}

fn peer_url(peer: &SocketAddr, path_and_query: &str) -> eyre::Result<String> {
    if let SocketAddr::V6(v6) = peer
        && v6.scope_id() != 0
    {
        eyre::bail!("scoped IPv6 addresses are not supported in peer URLs: {peer}");
    }
    Ok(format!("http://{peer}/v1/{path_and_query}"))
}

async fn read_capped_bytes(mut response: reqwest::Response, cap: u64) -> Result<Vec<u8>, String> {
    if let Some(len) = response.content_length()
        && len > cap
    {
        return Err(format!(
            "peer response Content-Length {len} exceeds cap of {cap} bytes"
        ));
    }
    let mut buf = Vec::new();
    let mut total = 0_u64;
    while let Some(chunk) = response.chunk().await.map_err(|err| err.to_string())? {
        let chunk_len = u64::try_from(chunk.len())
            .map_err(|_| "peer response chunk length does not fit in u64".to_string())?;
        total = irys_types::accumulate_response_bytes(total, chunk_len, cap)
            .map_err(|_| format!("peer response exceeds cap of {cap} bytes"))?;
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn get_json<T: DeserializeOwned>(
    client: &reqwest::Client,
    url: &str,
    max_bytes: u64,
) -> eyre::Result<Option<T>> {
    let response = client.get(url).send().await?;
    let status = response.status();
    match status {
        StatusCode::OK => {
            let bytes = read_capped_bytes(response, max_bytes)
                .await
                .map_err(|err| eyre::eyre!(err))?;
            let text = std::str::from_utf8(&bytes)
                .map_err(|_| eyre::eyre!("peer response is not valid utf-8"))?;
            if text.trim().is_empty() {
                return Ok(None);
            }
            let body = serde_json::from_str(text).map_err(|e| {
                eyre::eyre!(
                    "{url}: Failed to parse JSON: {e} - Response: {}",
                    error_body_preview(text)
                )
            })?;
            Ok(Some(body))
        }
        StatusCode::NOT_FOUND => Ok(None),
        _ => {
            let error_text = match read_capped_bytes(response, max_bytes).await {
                Ok(bytes) => String::from_utf8(bytes)
                    .map(|s| error_body_preview(&s))
                    .unwrap_or_else(|_| "peer response is not valid utf-8".to_string()),
                Err(cap_err) => {
                    return Err(eyre::eyre!(
                        "API request {url} failed with status: {status} - {cap_err}"
                    ));
                }
            };
            Err(eyre::eyre!(
                "API request {url} failed with status: {status} - {error_text}"
            ))
        }
    }
}

pub async fn fetch_genesis_block(
    peer: &SocketAddr,
    max_peer_response_bytes: u64,
) -> Option<IrysBlockHeader> {
    let client = peer_http_client();
    let index_url = peer_url(peer, "block-index?height=0&limit=1")
        .expect("expected valid trusted peer address");
    let block_index_genesis: Vec<BlockIndexItem> =
        get_json(&client, &index_url, max_peer_response_bytes)
            .await
            .expect("expected genesis block index from trusted peer")
            .unwrap_or_default();

    fetch_block(
        peer,
        &client,
        block_index_genesis
            .first()
            .expect("genesis block index entry"),
        max_peer_response_bytes,
    )
    .await
}

pub async fn fetch_genesis_commitments(
    peer: &SocketAddr,
    irys_block_header: &IrysBlockHeader,
    max_peer_response_bytes: u64,
) -> eyre::Result<Vec<CommitmentTransaction>> {
    peer_url(peer, "")?;
    let client = peer_http_client();
    let mut commitments = Vec::new();
    for tx_id in irys_block_header
        .system_ledgers
        .iter()
        .flat_map(|ledger| &ledger.tx_ids.0)
    {
        let url = peer_url(peer, &format!("tx/{tx_id}"))?;
        let tx: IrysTransactionResponse = get_json(&client, &url, max_peer_response_bytes)
            .await?
            .ok_or_else(|| {
            eyre::eyre!("Expected transaction response to have a body: {tx_id}")
        })?;
        if let IrysTransactionResponse::Commitment(commitment_tx) = tx {
            commitments.push(commitment_tx);
        }
    }
    Ok(commitments)
}

//TODO spread requests across peers
#[tracing::instrument(level = "trace", skip_all, fields(peer.address = %peer, block.hash = %block_index_item.block_hash))]
async fn fetch_block(
    peer: &SocketAddr,
    client: &reqwest::Client,
    block_index_item: &BlockIndexItem,
    max_peer_response_bytes: u64,
) -> Option<IrysBlockHeader> {
    let url = match peer_url(peer, &format!("block/{}", block_index_item.block_hash)) {
        Ok(url) => url,
        Err(error) => {
            warn!("Error building block URL for {peer}: {error}");
            metrics::record_peer_fetch_error("block_request_failed");
            return None;
        }
    };
    match get_json::<CombinedBlockHeader>(client, &url, max_peer_response_bytes).await {
        Ok(Some(combined)) => Some(combined.irys),
        Ok(None) => {
            warn!("Empty block response from {url}");
            metrics::record_peer_fetch_error("block_http_error");
            None
        }
        Err(error) => {
            warn!("Error reading block from {url}: {error}");
            metrics::record_peer_fetch_error("block_request_failed");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;

    #[test]
    fn peer_url_formats_v4_v6_and_rejects_scoped_v6() {
        let v4: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        assert_eq!(
            peer_url(&v4, "info").unwrap(),
            "http://127.0.0.1:8080/v1/info"
        );

        let v6: SocketAddr = "[::1]:8080".parse().unwrap();
        assert_eq!(peer_url(&v6, "info").unwrap(), "http://[::1]:8080/v1/info");

        let scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
            std::net::Ipv6Addr::LOCALHOST,
            8080,
            0,
            1,
        ));
        assert!(peer_url(&scoped, "info").is_err());
    }

    #[tokio::test]
    async fn get_json_enforces_response_cap() {
        fn spawn_raw_server(raw_response: Vec<u8>) -> SocketAddr {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let addr = listener.local_addr().expect("addr");
            std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().expect("accept");
                let mut req = [0_u8; 1024];
                let _ = stream.read(&mut req);
                let _ = stream.write_all(&raw_response);
            });
            addr
        }

        let client = peer_http_client();

        // 200 OK exceeding Content-Length cap
        let addr =
            spawn_raw_server(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n123456789".to_vec());
        let err = get_json::<serde_json::Value>(&client, &format!("http://{addr}/v1/x"), 8)
            .await
            .expect_err("over cap");
        assert!(err.to_string().contains("exceeds cap"), "{err}");

        // 200 OK streaming body (no Content-Length) exceeding cap
        let addr =
            spawn_raw_server(b"HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n123456789".to_vec());
        let err = get_json::<serde_json::Value>(&client, &format!("http://{addr}/v1/x"), 8)
            .await
            .expect_err("streaming over cap");
        assert!(err.to_string().contains("exceeds cap"), "{err}");

        // 200 OK with empty / whitespace body returns Ok(None)
        let addr = spawn_raw_server(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\n\r\n   ".to_vec());
        assert_eq!(
            get_json::<serde_json::Value>(&client, &format!("http://{addr}/v1/x"), 64)
                .await
                .unwrap(),
            None
        );

        // 200 OK with invalid UTF-8 and invalid JSON
        let mut bad_utf8 = b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n".to_vec();
        bad_utf8.extend_from_slice(&[0xff, 0xfe]);
        let addr = spawn_raw_server(bad_utf8);
        assert!(
            get_json::<serde_json::Value>(&client, &format!("http://{addr}/v1/x"), 64)
                .await
                .unwrap_err()
                .to_string()
                .contains("not valid utf-8")
        );

        let addr = spawn_raw_server(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n{bad".to_vec());
        assert!(
            get_json::<serde_json::Value>(&client, &format!("http://{addr}/v1/x"), 64)
                .await
                .unwrap_err()
                .to_string()
                .contains("Failed to parse JSON")
        );

        // 404 Not Found returns Ok(None)
        let addr =
            spawn_raw_server(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec());
        assert_eq!(
            get_json::<serde_json::Value>(&client, &format!("http://{addr}/v1/x"), 64)
                .await
                .unwrap(),
            None
        );

        // 500 error with UTF-8 body, invalid UTF-8 body, and over-cap body
        let addr = spawn_raw_server(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 4\r\n\r\nboom".to_vec(),
        );
        let err = get_json::<serde_json::Value>(&client, &format!("http://{addr}/v1/x"), 64)
            .await
            .expect_err("500 must error");
        assert!(
            err.to_string().contains("500") && err.to_string().contains("boom"),
            "{err}"
        );

        let mut bad_utf8_err =
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 2\r\n\r\n".to_vec();
        bad_utf8_err.extend_from_slice(&[0xff, 0xfe]);
        let addr = spawn_raw_server(bad_utf8_err);
        let err = get_json::<serde_json::Value>(&client, &format!("http://{addr}/v1/x"), 64)
            .await
            .expect_err("500 non-utf8 must error");
        assert!(err.to_string().contains("not valid utf-8"), "{err}");

        let addr = spawn_raw_server(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 10\r\n\r\n0123456789".to_vec(),
        );
        let err = get_json::<serde_json::Value>(&client, &format!("http://{addr}/v1/x"), 4)
            .await
            .expect_err("500 over cap must error");
        assert!(err.to_string().contains("exceeds cap"), "{err}");

        // Exercise fetch_block error/empty/scoped-v6 paths (also covering metrics::record_peer_fetch_error)
        let item = BlockIndexItem::default();
        let scoped = SocketAddr::V6(std::net::SocketAddrV6::new(
            std::net::Ipv6Addr::LOCALHOST,
            8080,
            0,
            1,
        ));
        assert!(fetch_block(&scoped, &client, &item, 1024).await.is_none());

        let addr_404 =
            spawn_raw_server(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec());
        assert!(fetch_block(&addr_404, &client, &item, 1024).await.is_none());

        let addr_500 = spawn_raw_server(
            b"HTTP/1.1 500 Internal Server Error\r\nContent-Length: 3\r\n\r\nerr".to_vec(),
        );
        assert!(fetch_block(&addr_500, &client, &item, 1024).await.is_none());

        // Redirects must not be followed away from the configured peer.
        let addr_302 = spawn_raw_server(
            b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/evil\r\nContent-Length: 0\r\n\r\n"
                .to_vec(),
        );
        let redirect_err =
            get_json::<serde_json::Value>(&client, &format!("http://{addr_302}/v1/block/x"), 1024)
                .await
                .expect_err("302 redirect must not be followed");
        assert!(redirect_err.to_string().contains("302"), "{redirect_err}");

        // Large error bodies are truncated in diagnostics.
        let big_body = "x".repeat(4096);
        let addr_big_500 = spawn_raw_server(
            format!(
                "HTTP/1.1 500 Internal Server Error\r\nContent-Length: {}\r\n\r\n{big_body}",
                big_body.len()
            )
            .into_bytes(),
        );
        let big_err = get_json::<serde_json::Value>(
            &client,
            &format!("http://{addr_big_500}/v1/block/x"),
            8192,
        )
        .await
        .expect_err("500 with large body must error");
        let big_msg = big_err.to_string();
        assert!(big_msg.contains("truncated, 4096 bytes total"), "{big_msg}");
        assert!(
            big_msg.len() < 1024,
            "error preview too large: {}",
            big_msg.len()
        );

        let combined_json = serde_json::to_string(&CombinedBlockHeader::default()).unwrap();
        let addr_ok = spawn_raw_server(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{combined_json}",
                combined_json.len()
            )
            .into_bytes(),
        );
        assert!(
            fetch_block(&addr_ok, &client, &item, 1024 * 1024)
                .await
                .is_some()
        );

        // Exercise fetch_genesis_block against a 2-request mock peer (block-index then block)
        let index_json = serde_json::to_string(&vec![item.clone()]).unwrap();
        let genesis_listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let genesis_addr = genesis_listener.local_addr().expect("addr");
        let combined_for_genesis = combined_json.clone();
        std::thread::spawn(move || {
            for body in [index_json, combined_for_genesis] {
                let (mut stream, _) = genesis_listener.accept().expect("accept");
                let mut req = [0_u8; 1024];
                let _ = stream.read(&mut req);
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(resp.as_bytes());
            }
        });
        assert!(
            fetch_genesis_block(&genesis_addr, 1024 * 1024)
                .await
                .is_some()
        );

        // Exercise fetch_genesis_commitments missing body error path and valid commitment path
        let mut header = IrysBlockHeader::new_mock_header();
        let tx = CommitmentTransaction::new_stake(
            &irys_types::ConsensusConfig::testing(),
            irys_types::H256::zero(),
        );
        header
            .system_ledgers
            .push(irys_types::SystemTransactionLedger {
                ledger_id: irys_types::SystemLedger::Commitment.into(),
                tx_ids: irys_types::H256List(vec![tx.id()]),
            });

        let addr_404_tx =
            spawn_raw_server(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".to_vec());
        let missing_body_err = fetch_genesis_commitments(&addr_404_tx, &header, 1024 * 1024)
            .await
            .expect_err("404 tx must fail");
        assert!(
            missing_body_err
                .to_string()
                .contains("Expected transaction response to have a body"),
            "{missing_body_err}"
        );

        let tx_json =
            serde_json::to_string(&IrysTransactionResponse::Commitment(tx.clone())).unwrap();
        let addr_ok_tx = spawn_raw_server(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{tx_json}",
                tx_json.len()
            )
            .into_bytes(),
        );
        let fetched = fetch_genesis_commitments(&addr_ok_tx, &header, 1024 * 1024)
            .await
            .unwrap();
        assert_eq!(fetched.len(), 1);
        assert_eq!(fetched[0].id(), tx.id());

        // Exercise public endpoint request helpers
        let addr_info =
            spawn_raw_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}".to_vec());
        assert_eq!(
            info_endpoint_request(&format!("http://{addr_info}"))
                .await
                .status(),
            StatusCode::OK
        );
        let addr_idx = spawn_raw_server(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]".to_vec());
        assert_eq!(
            block_index_endpoint_request(&format!("http://{addr_idx}"), 0, 1)
                .await
                .status(),
            StatusCode::OK
        );
    }
}
