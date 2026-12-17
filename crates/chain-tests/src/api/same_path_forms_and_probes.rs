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

/// Only the hash of a migrated block names bytes that cannot change.
#[test_log::test(tokio::test)]
async fn only_a_migrated_block_by_hash_is_cacheable() -> eyre::Result<()> {
    let config = irys_types::NodeConfig::testing().with_consensus(|consensus| {
        consensus.block_tree_depth = 5;
        consensus.block_migration_depth = 2;
    });
    let node = IrysNodeTest::new_genesis(config).start().await;
    node.mine_blocks(12).await?;
    let base = format!(
        "http://127.0.0.1:{}/v1/blocks",
        node.node_ctx.config.node_config.http.bind_port
    );
    let client = reqwest::Client::new();

    let by_height = client.get(format!("{base}/1")).send().await?;
    assert_eq!(by_height.status(), StatusCode::OK);
    assert_eq!(by_height.headers()["cache-control"], "no-store");
    assert!(by_height.headers().get("etag").is_none());
    let hash = by_height.json::<serde_json::Value>().await?["blockHash"]
        .as_str()
        .expect("block hash")
        .to_owned();

    let by_hash = client.get(format!("{base}/{hash}")).send().await?;
    assert_eq!(by_hash.status(), StatusCode::OK);
    assert_eq!(
        by_hash.headers()["cache-control"],
        "public, max-age=31536000, immutable"
    );
    let etag = by_hash.headers()["etag"].clone();

    let repeated = client
        .get(format!("{base}/{hash}"))
        .header("if-none-match", etag.clone())
        .send()
        .await?;
    assert_eq!(repeated.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(repeated.headers()["etag"], etag);
    assert!(repeated.bytes().await?.is_empty());

    let latest = client.get(format!("{base}/latest")).send().await?;
    let tip_hash = latest.json::<serde_json::Value>().await?["blockHash"]
        .as_str()
        .expect("block hash")
        .to_owned();
    let recent = client.get(format!("{base}/{tip_hash}")).send().await?;
    assert_eq!(recent.headers()["cache-control"], "no-store");
    assert!(recent.headers().get("etag").is_none());

    node.stop().await;
    Ok(())
}
