use crate::utils::IrysNodeTest;
use reqwest::StatusCode;

#[test_log::test(tokio::test)]
async fn same_path_forms_and_root_probes_follow_the_public_contract() -> eyre::Result<()> {
    let node = IrysNodeTest::default_async().start().await;
    let base = format!(
        "http://127.0.0.1:{}",
        node.node_ctx.config.node_config.http.bind_port
    );
    let client = reqwest::Client::new();

    let health = client.get(format!("{base}/health")).send().await?;
    assert_eq!(health.status(), StatusCode::OK);
    assert_eq!(
        health.json::<serde_json::Value>().await?,
        serde_json::json!({"status": "OK"})
    );

    let ready = client.get(format!("{base}/readyz")).send().await?;
    assert_eq!(ready.status(), StatusCode::OK);
    assert_eq!(ready.json::<serde_json::Value>().await?["ready"], true);

    let legacy_ready = client.get(format!("{base}/v1/ready")).send().await?;
    assert_eq!(legacy_ready.status(), StatusCode::OK);
    assert_eq!(legacy_ready.headers()["deprecation"], "true");

    let genesis = client
        .get(format!("{base}/v1/genesis"))
        .send()
        .await?
        .json::<serde_json::Value>()
        .await?;
    assert!(genesis.get("genesisBlockHash").is_some());
    assert!(genesis.get("genesis_block_hash").is_none());
    assert_eq!(genesis["height"], "0");

    let tip = client
        .get(format!("{base}/v1/tip"))
        .send()
        .await?
        .json::<serde_json::Value>()
        .await?;
    assert!(tip["height"].is_string());
    assert!(tip.get("cumulativeDiff").is_some());
    assert!(tip.get("cumulative_diff").is_none());

    let mining = client
        .get(format!("{base}/v1/mining/info"))
        .send()
        .await?
        .json::<serde_json::Value>()
        .await?;
    assert!(
        mining["blockMinedAt"]
            .as_str()
            .is_some_and(|time| time.ends_with('Z'))
    );
    assert!(
        !mining["minerAddress"]
            .as_str()
            .unwrap_or_default()
            .contains('"')
    );

    let peers = client
        .get(format!("{base}/v1/network/peers"))
        .send()
        .await?
        .json::<serde_json::Value>()
        .await?;
    assert!(peers.get("self").is_some());
    assert!(peers.get("peers").is_some());

    let legacy_peers = client.get(format!("{base}/v1/peer-list")).send().await?;
    assert_eq!(legacy_peers.status(), StatusCode::OK);
    assert_eq!(legacy_peers.headers()["deprecation"], "true");

    node.stop().await;
    Ok(())
}
