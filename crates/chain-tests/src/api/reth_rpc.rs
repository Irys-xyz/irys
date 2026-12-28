use crate::utils::IrysNodeTest;
use irys_types::NodeConfig;
use serde_json::{Value, json};

/// JSON-RPC error code for a method the server does not serve.
const METHOD_NOT_FOUND: i64 = -32601;

async fn reth_rpc_call(url: &str, method: &str, params: Value) -> eyre::Result<Value> {
    let response = reqwest::Client::new()
        .post(url)
        .json(&json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }))
        .send()
        .await?
        .json::<Value>()
        .await?;
    Ok(response)
}

/// With the `debug` namespace on, the Reth HTTP RPC serves the read and trace
/// methods and does not serve the methods that change node state.
#[test_log::test(tokio::test)]
async fn reth_rpc_debug_namespace_serves_only_allowed_methods() -> eyre::Result<()> {
    let mut config = NodeConfig::testing();
    config.reth.rpc_args = vec!["--http.api=eth,debug".to_string()];
    let node = IrysNodeTest::new_genesis(config).start().await;

    let port = node
        .node_ctx
        .reth_node_adapter
        .rpc_server_handle()
        .http_local_addr()
        .expect("reth HTTP RPC is enabled")
        .port();
    let url = format!("http://127.0.0.1:{port}");

    let set_head = reth_rpc_call(&url, "debug_setHead", json!(["0x0"])).await?;
    assert_eq!(
        set_head["error"]["code"].as_i64(),
        Some(METHOD_NOT_FOUND),
        "debug_setHead must not be served: {set_head}"
    );

    let trace = reth_rpc_call(
        &url,
        "debug_traceTransaction",
        json!([format!("0x{}", "00".repeat(32))]),
    )
    .await?;
    assert_ne!(
        trace["error"]["code"].as_i64(),
        Some(METHOD_NOT_FOUND),
        "debug_traceTransaction must be served: {trace}"
    );

    let raw_header = reth_rpc_call(&url, "debug_getRawHeader", json!(["latest"])).await?;
    assert!(
        raw_header["result"].is_string(),
        "debug_getRawHeader must be served: {raw_header}"
    );

    node.stop().await;
    Ok(())
}

/// `eth_simulateV1` with call gas limits summing past `u64::MAX` must saturate
/// and return a JSON-RPC error rather than overflowing.
#[test_log::test(tokio::test)]
async fn eth_simulate_v1_overflow_gas_sum_does_not_panic() -> eyre::Result<()> {
    let config = NodeConfig::testing();
    let node = IrysNodeTest::new_genesis(config).start().await;

    let http_port = node.node_ctx.config.node_config.http.bind_port;
    let url = format!("http://127.0.0.1:{http_port}/v1/execution-rpc");

    let sim = reth_rpc_call(
        &url,
        "eth_simulateV1",
        json!([
            {
                "blockStateCalls": [{
                    "calls": [
                        { "to": "0x0000000000000000000000000000000000000001", "gas": "0x1" },
                        { "to": "0x0000000000000000000000000000000000000001", "gas": "0xffffffffffffffff" }
                    ]
                }]
            },
            "latest"
        ]),
    )
    .await?;

    let error = sim
        .get("error")
        .unwrap_or_else(|| panic!("expected JSON-RPC error on saturating gas sum, got: {sim}"));
    let error_code = error["code"].as_i64();
    assert_ne!(
        error_code,
        Some(METHOD_NOT_FOUND),
        "eth_simulateV1 must be served: {sim}"
    );
    assert_ne!(
        error_code,
        Some(-32603),
        "eth_simulateV1 must return a gas-limit error, not an internal error: {sim}"
    );
    let error_msg = error["message"].as_str().unwrap_or_default().to_lowercase();
    assert!(
        error_msg.contains("gas"),
        "expected gas-limit error message from eth_simulateV1, got: {sim}"
    );

    let block_num = reth_rpc_call(&url, "eth_blockNumber", json!([])).await?;
    assert!(
        block_num["result"].is_string(),
        "node should still serve eth_blockNumber after eth_simulateV1 error: {block_num}"
    );

    node.stop().await;
    Ok(())
}

/// An eth/68 `NewPooledTransactionHashes` announcement whose sizes sum past
/// `usize::MAX` must saturate when packing `GetPooledTransactions` requests.
#[test_log::test(tokio::test)]
async fn reth_p2p_oversized_tx_announcement_does_not_panic() -> eyre::Result<()> {
    use bytes::{BufMut as _, Bytes, BytesMut};
    use futures::{SinkExt as _, StreamExt as _};
    use reth::network::{NetworkInfo as _, PeersInfo as _};
    use reth_ecies::stream::ECIESStream;
    use reth_eth_wire::{HelloMessage, UnauthedP2PStream};
    use reth_network_peers::pk2id;
    use secp256k1::{SECP256K1, SecretKey};
    use std::net::SocketAddr;
    use std::time::Duration;
    use tokio::net::TcpStream;

    fn rlp_header(is_list: bool, len: usize, out: &mut BytesMut) {
        let base = if is_list { 0xc0 } else { 0x80 };
        if len < 56 {
            out.put_u8(base + len as u8);
        } else {
            let be = len.to_be_bytes();
            let first = be.iter().position(|&b| b != 0).unwrap();
            let slice = &be[first..];
            out.put_u8(base + 55 + slice.len() as u8);
            out.put_slice(slice);
        }
    }

    fn rlp_uint(v: u64, out: &mut BytesMut) {
        if v == 0 {
            out.put_u8(0x80);
        } else if v < 0x80 {
            out.put_u8(v as u8);
        } else {
            let be = v.to_be_bytes();
            let first = be.iter().position(|&b| b != 0).unwrap();
            let slice = &be[first..];
            out.put_u8(0x80 + slice.len() as u8);
            out.put_slice(slice);
        }
    }

    fn eth68_announcement(sizes: &[u64]) -> Bytes {
        let mut types = BytesMut::new();
        rlp_header(false, sizes.len(), &mut types);
        types.extend(std::iter::repeat_n(2_u8, sizes.len()));

        let mut size_items = BytesMut::new();
        for &s in sizes {
            rlp_uint(s, &mut size_items);
        }

        let mut hash_items = BytesMut::new();
        for (i, _) in sizes.iter().enumerate() {
            let mut h = [0_u8; 32];
            h[0] = (i as u8).wrapping_add(1);
            h[31] = 0xAA;
            rlp_header(false, 32, &mut hash_items);
            hash_items.put_slice(&h);
        }

        let mut body = BytesMut::new();
        body.extend_from_slice(&types);
        rlp_header(true, size_items.len(), &mut body);
        body.extend_from_slice(&size_items);
        rlp_header(true, hash_items.len(), &mut body);
        body.extend_from_slice(&hash_items);

        let mut msg = BytesMut::new();
        msg.put_u8(0x08);
        rlp_header(true, body.len(), &mut msg);
        msg.extend_from_slice(&body);
        msg.freeze()
    }

    let config = NodeConfig::testing();
    let node = IrysNodeTest::new_genesis(config).start().await;
    node.mine_block().await?;

    let target_peer = *node.node_ctx.reth_handle.network.peer_id();
    let mut target_addr = node.node_ctx.reth_handle.network.local_addr();
    if target_addr.ip().is_unspecified() {
        target_addr = SocketAddr::from(([127, 0, 0, 1], target_addr.port()));
    }

    let key = SecretKey::from_slice(&[0x42; 32])?;
    let our_id = pk2id(&key.public_key(SECP256K1));
    let tcp = TcpStream::connect(target_addr).await?;
    let ecies = ECIESStream::connect(tcp, key, target_peer).await?;
    let (mut p2p, _hello) = UnauthedP2PStream::new(ecies)
        .handshake(HelloMessage::builder(our_id).build())
        .await?;

    let status = tokio::time::timeout(Duration::from_secs(10), p2p.next())
        .await?
        .expect("expected eth Status")?;
    assert_eq!(status[0], 0x00, "expected Status message id 0x00");
    p2p.send(status.freeze()).await?;

    // Wait until Reth registers the active peer session instead of sleeping a fixed duration.
    let connect_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while node.node_ctx.reth_handle.network.num_connected_peers() == 0 {
        assert!(
            tokio::time::Instant::now() < connect_deadline,
            "timed out waiting for Reth to register active peer session"
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Use multiple small entries alongside u64::MAX so the packer's HashMap
    // iteration hits the saturating addition path reliably; deterministic
    // ordered-iterator coverage lives in reth-irys (`test_pack_request_eth68_saturates_oversized_announcement`).
    let mut sizes = [1_u64; 32];
    sizes[16] = u64::MAX;
    let msg = eth68_announcement(&sizes);
    p2p.send(msg).await?;

    let mut got_get_pooled_txs = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while let Ok(Some(Ok(frame))) = tokio::time::timeout_at(deadline, p2p.next()).await {
        if frame.first() == Some(&0x09) {
            got_get_pooled_txs = true;
            break;
        }
    }

    assert!(
        got_get_pooled_txs,
        "expected Reth tx fetcher to process announcement and request valid hash (0x09)"
    );

    drop(p2p);

    let http_port = node.node_ctx.config.node_config.http.bind_port;
    let url = format!("http://127.0.0.1:{http_port}/v1/execution-rpc");
    let block_num = reth_rpc_call(&url, "eth_blockNumber", json!([])).await?;
    assert!(
        block_num["result"].is_string(),
        "node should still be healthy after oversized tx announcement: {block_num}"
    );

    node.stop().await;
    Ok(())
}
