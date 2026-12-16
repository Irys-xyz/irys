//! endpoint tests
use crate::{
    api::{
        block_index_endpoint_request, chunk_endpoint_request, client_request,
        info_endpoint_request, network_config_endpoint_request, peer_list_endpoint_request,
    },
    utils::IrysNodeTest,
};
use actix_web::http::header::ContentType;
use irys_testing_utils::initialize_tracing;
use irys_types::{BlockIndexItem, IrysBlockHeader, NodeInfo};
use reqwest::StatusCode;
use tracing::info;

#[tokio::test]
async fn external_api() -> eyre::Result<()> {
    initialize_tracing();

    let ctx = IrysNodeTest::default_async().start().await;

    // retrieve block_migration_depth for use later
    let mut consensus = ctx.cfg.consensus.clone();
    let block_migration_depth = consensus.get_mut().block_migration_depth;

    let address = format!(
        "http://127.0.0.1:{}",
        ctx.node_ctx.config.node_config.http.bind_port
    );

    // FIXME: Test to be updated with future endpoint work
    let mut _response = chunk_endpoint_request(&address).await;
    //assert_eq!(_response.status(), 200);
    //assert_eq!(_response.content_type(), ContentType::json());

    let mut _response = network_config_endpoint_request(&address).await;
    assert_eq!(_response.status(), StatusCode::OK);
    assert_eq!(
        _response.headers().get("content-type").unwrap(),
        &ContentType::json().to_string()
    );

    let mut _response = peer_list_endpoint_request(&address).await;
    assert_eq!(_response.status(), StatusCode::OK);
    assert_eq!(
        _response.headers().get("content-type").unwrap(),
        &ContentType::json().to_string()
    );

    let response = info_endpoint_request(&address).await;

    assert_eq!(response.status(), StatusCode::OK);
    info!("HTTP server started");

    // confirm we are receiving the correct content type
    assert_eq!(
        response.headers().get("content-type").unwrap(),
        &ContentType::json().to_string()
    );

    // deserialize the response into NodeInfo struct
    let json_response: NodeInfo = response.json().await.expect("valid NodeInfo");

    assert_eq!(json_response.block_index_height, 0);

    // advance enough blocks to cause 2 blocks to migrate from mempool to index
    ctx.mine_blocks(block_migration_depth as usize + 2).await?;

    // wait for 2 blocks in the index
    if let Err(e) = ctx.wait_until_block_index_height(2, 10).await {
        panic!("Error waiting for block height on chain. Error: {:?}", e);
    }

    let response = info_endpoint_request(&address).await;

    // deserialize the response into NodeInfo struct
    let json_response: NodeInfo = response.json().await.expect("valid NodeInfo");

    // The block index is 0-based, so the total number of entries is height + 1.
    let total_entries = json_response.block_index_height + 1;

    // check the api endpoint again, and it should now show 2 blocks are in the index
    assert_eq!(json_response.block_index_height, 2);

    // For this endpoint:
    // - height is the start index (0-based), inclusive
    // - limit == 0 means "use default limit", which is large enough to include all
    //   remaining items from height onward, so expected = total_entries - height
    // - otherwise, expected = min(limit, total_entries - height)
    fn expected_count(total_entries: u64, height: u64, limit: u64) -> u64 {
        let remaining = total_entries.saturating_sub(height);
        if limit == 0 {
            remaining
        } else {
            remaining.min(limit)
        }
    }

    let response = client_request(&format!("{}/v1/block/1", address)).await;
    let json: IrysBlockHeader = response.json().await.unwrap();
    assert!(json.poa.chunk.is_none());

    let response = client_request(&format!("{}/v1/block/1/full", address)).await;
    let json: IrysBlockHeader = response.json().await.unwrap();
    assert!(json.poa.chunk.is_some());

    // tests should check total number of json objects returned are equal to the expected number.
    for limit in 0..2 {
        for height in 0..2 {
            let response = block_index_endpoint_request(&address, height, limit).await;
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers().get("content-type").unwrap(),
                &ContentType::json().to_string()
            );
            let items: Vec<BlockIndexItem> = response.json().await.expect("valid BlockIndexItem");
            let expected = expected_count(total_entries, height, limit);
            assert_eq!(
                items.len() as u64,
                expected,
                "unexpected length for height={}, limit={}, total_entries={}",
                height,
                limit,
                total_entries
            );
        }
    }

    ctx.stop().await;
    Ok(())
}

/// A wrong or unknown block or tx names the caller's mistake: `400` or `404`,
/// never a server fault.
#[tokio::test]
async fn unknown_and_malformed_ids_are_client_errors() -> eyre::Result<()> {
    initialize_tracing();
    let ctx = IrysNodeTest::default_async().start().await;
    let api = format!(
        "http://127.0.0.1:{}/v1",
        ctx.node_ctx.config.node_config.http.bind_port
    );
    ctx.mine_blocks(2).await?;

    let unknown = irys_types::H256::repeat_byte(7);
    let address = ctx.node_ctx.config.node_config.miner_address();
    for (path, expected) in [
        ("block/not-a-tag".to_owned(), StatusCode::BAD_REQUEST),
        (format!("block/{unknown}"), StatusCode::NOT_FOUND),
        (format!("tx/{unknown}"), StatusCode::NOT_FOUND),
        (
            format!("balance/{address}?block=999999"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("balance/{address}?block={unknown}"),
            StatusCode::NOT_FOUND,
        ),
    ] {
        let response = client_request(&format!("{api}/{path}")).await;
        assert_eq!(response.status(), expected, "{path}");
    }

    // A block names the same state by its hash and by its height.
    let block = ctx.get_block_by_height(1).await?;
    let mut balances = Vec::new();
    for selector in [block.height.to_string(), block.block_hash.to_string()] {
        let response = client_request(&format!("{api}/balance/{address}?block={selector}")).await;
        assert_eq!(response.status(), StatusCode::OK, "{selector}");
        let body: serde_json::Value = response.json().await?;
        assert_eq!(body["blockHeight"], "1", "{selector}");
        balances.push(body["balance"].clone());
    }
    assert_eq!(balances[0], balances[1]);

    ctx.stop().await;
    Ok(())
}
