//! Integration tests for the canonical ledger attribution endpoints:
//! `GET /v1/ledgers/{ledger_id}/offsets/{ledger_offset}/tx`, the
//! slot-relative variant
//! `GET /v1/ledgers/{ledger_id}/slots/{slot_index}/offsets/{slot_offset}/tx`,
//! and the range list variants
//! `GET /v1/ledgers/{ledger_id}/txs` /
//! `GET /v1/ledgers/{ledger_id}/slots/{slot_index}/txs`.

use crate::utils::IrysNodeTest;
use actix_web::body::MessageBody;
use actix_web::dev::{Service, ServiceResponse};
use actix_web::http::StatusCode;
use actix_web::test::{TestRequest, call_service, read_body_json};
use irys_api_server::routes::ledger::{
    HttpLedgerOffsetTxResponse, LedgerOffsetTxResponse, LedgerOffsetTxsResponse,
};
use irys_api_server::routes::tx::TxOffset;
use irys_config::submodules::StorageSubmodulesConfig;
use irys_types::{
    Base64, BoundedFee, DataLedger, H256, NodeConfig, UnixTimestamp, hardfork_config::Cascade,
    irys::IrysSigner,
};
use std::collections::HashMap;
use std::time::Duration;
use tokio::time::sleep;

async fn get_status<T, B>(app: &T, uri: &str) -> StatusCode
where
    T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
{
    let req = TestRequest::get().uri(uri).to_request();
    call_service(app, req).await.status()
}

async fn get_attribution<T, B>(app: &T, uri: &str) -> HttpLedgerOffsetTxResponse
where
    T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody,
{
    let req = TestRequest::get().uri(uri).to_request();
    let resp = call_service(app, req).await;
    assert_eq!(resp.status(), StatusCode::OK, "GET {uri} should succeed");
    read_body_json(resp).await
}

async fn get_legacy_attribution<T, B>(app: &T, uri: &str) -> LedgerOffsetTxResponse
where
    T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody,
{
    let req = TestRequest::get().uri(uri).to_request();
    let resp = call_service(app, req).await;
    assert_eq!(resp.status(), StatusCode::OK, "GET {uri} should succeed");
    read_body_json(resp).await
}

async fn get_tx_range<T, B>(app: &T, uri: &str) -> LedgerOffsetTxsResponse
where
    T: Service<actix_http::Request, Response = ServiceResponse<B>, Error = actix_web::Error>,
    B: MessageBody,
{
    let req = TestRequest::get().uri(uri).to_request();
    let resp = call_service(app, req).await;
    assert_eq!(resp.status(), StatusCode::OK, "GET {uri} should succeed");
    read_body_json(resp).await
}

/// Publish/Submit flow on a pre-Cascade chain: two data txs share one block's
/// Submit range, then one is promoted and cross-checked against the
/// storage-derived `/tx/{tx_id}/local/data-start-offset` endpoint.
#[test_log::test(tokio::test)]
async fn heavy_ledger_offset_tx_endpoint() -> eyre::Result<()> {
    let chunk_size = 32_u64;
    let num_chunks_in_partition = 10_u64;
    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = num_chunks_in_partition;
        c.num_chunks_in_recall_range = 2;
        c.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
        c.entropy_packing_iterations = 1_000;
        c.block_migration_depth = 1;
    });
    config.storage.num_writes_before_sync = 1;
    let signer = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&signer]);

    let node = IrysNodeTest::new_genesis(config).start().await;
    node.node_ctx
        .packing_waiter
        .wait_for_idle(Some(Duration::from_secs(10)))
        .await?;
    let app = node.start_public_api().await;

    // tx_a: 3 full chunks; tx_b: 2 chunks + 1 byte, so its partial last chunk
    // must round up to 3 chunks in the attribution walk
    let tx_a = node
        .post_data_tx(
            node.get_anchor().await?,
            vec![1_u8; (3 * chunk_size) as usize],
            &signer,
        )
        .await;
    let tx_b = node
        .post_data_tx(
            node.get_anchor().await?,
            vec![2_u8; (2 * chunk_size + 1) as usize],
            &signer,
        )
        .await;
    node.wait_for_mempool(tx_a.header.id, 20).await?;
    node.wait_for_mempool(tx_b.header.id, 20).await?;

    let inclusion_block = node.mine_block().await?;
    // block_migration_depth = 1: the next block pushes the inclusion block
    // into the block index
    node.mine_block().await?;
    node.wait_for_block_in_index_height(inclusion_block.height, 20)
        .await?;

    // Both txs landed in the Submit ledger; together they own [0, 6)
    let mut offsets_by_tx: HashMap<H256, Vec<u64>> = HashMap::new();
    for offset in 0..6_u64 {
        let resp = get_attribution(&app, &format!("/v1/ledgers/1/offsets/{offset}/tx")).await;
        assert_eq!(resp.ledger_id, 1);
        assert_eq!(resp.ledger_offset, offset);
        assert_eq!(resp.slot_index, 0);
        assert_eq!(resp.slot_offset, offset);
        assert_eq!(resp.block_height, inclusion_block.height);
        assert_eq!(resp.block_hash, inclusion_block.block_hash);
        assert_eq!(resp.block_start_offset, 0);
        assert_eq!(resp.block_end_offset, 6);
        assert_eq!(resp.chunks_in_tx, 3);
        assert!(
            resp.tx_start_offset <= offset && offset < resp.tx_end_offset,
            "offset {offset} outside claimed tx range [{}, {})",
            resp.tx_start_offset,
            resp.tx_end_offset
        );
        let expected_data_root = if resp.tx_id == tx_a.header.id {
            tx_a.header.data_root
        } else if resp.tx_id == tx_b.header.id {
            tx_b.header.data_root
        } else {
            panic!("offset {offset} attributed to unknown tx {}", resp.tx_id);
        };
        assert_eq!(resp.data_root, expected_data_root.0);
        offsets_by_tx.entry(resp.tx_id).or_default().push(offset);
    }
    // Each tx owns a contiguous 3-chunk range, meeting at the boundary
    assert_eq!(offsets_by_tx.len(), 2);
    for offsets in offsets_by_tx.values() {
        assert_eq!(offsets.len(), 3);
        assert_eq!(offsets[2] - offsets[0], 2, "range must be contiguous");
    }
    let at_boundary_left = get_attribution(&app, "/v1/ledgers/1/offsets/2/tx").await;
    let at_boundary_right = get_attribution(&app, "/v1/ledgers/1/offsets/3/tx").await;
    assert_ne!(at_boundary_left.tx_id, at_boundary_right.tx_id);
    assert_eq!(at_boundary_right.tx_start_offset, 3);
    // txIndex points into the block's Submit tx list — cross-check the
    // response indices against the canonical block content
    let submit_tx_ids = &inclusion_block
        .data_ledgers
        .iter()
        .find(|dl| dl.ledger_id == DataLedger::Submit)
        .expect("inclusion block should carry a Submit ledger entry")
        .tx_ids
        .0;
    assert_eq!(
        at_boundary_left.tx_id,
        submit_tx_ids[at_boundary_left.tx_index as usize]
    );
    assert_eq!(
        at_boundary_right.tx_id,
        submit_tx_ids[at_boundary_right.tx_index as usize]
    );

    // The slot-relative endpoint resolves to the identical response
    let direct = get_attribution(&app, "/v1/ledgers/1/offsets/4/tx").await;
    let via_slot = get_attribution(&app, "/v1/ledgers/1/slots/0/offsets/4/tx").await;
    assert_eq!(
        serde_json::to_value(&direct)?,
        serde_json::to_value(&via_slot)?
    );
    let legacy = get_legacy_attribution(&app, "/v1/ledger/1/offset/4/tx").await;
    assert_eq!(legacy.ledger, DataLedger::Submit);
    assert_eq!(legacy.tx_id, direct.tx_id);

    // Range list: one row per overlapping tx, not per chunk
    let all = get_tx_range(&app, "/v1/ledgers/1/txs?from=0&to=6").await;
    assert_eq!(all.items.len(), 2);
    assert_eq!(all.items[0].tx_id, at_boundary_left.tx_id);
    assert_eq!(all.items[0].tx_start_offset, 0);
    assert_eq!(all.items[0].tx_end_offset, 3);
    assert_eq!(all.items[1].tx_id, at_boundary_right.tx_id);
    assert_eq!(all.items[1].tx_start_offset, 3);
    assert_eq!(all.items[1].tx_end_offset, 6);
    assert!(all.items.iter().all(|tx| tx.chunks_in_tx == 3));

    let first_page = get_tx_range(&app, "/v1/ledgers/1/txs?from=0&to=6&limit=1").await;
    assert_eq!(first_page.items.len(), 1);
    let cursor = first_page
        .next_cursor
        .as_deref()
        .expect("another tx remains");
    let second_page = get_tx_range(
        &app,
        &format!("/v1/ledgers/1/txs?from=0&to=6&limit=1&cursor={cursor}"),
    )
    .await;
    assert_eq!(second_page.items, all.items[1..]);
    assert!(second_page.next_cursor.is_none());
    assert_eq!(
        get_status(
            &app,
            &format!("/v1/ledgers/1/txs?from=0&to=5&cursor={cursor}")
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        get_status(
            &app,
            &format!("/v1/ledgers/1/slots/0/txs?from=0&to=6&cursor={cursor}")
        )
        .await,
        StatusCode::BAD_REQUEST
    );

    // A page that resumes at the ledger's end is empty, not a missing range.
    let to_the_end = get_tx_range(&app, "/v1/ledgers/1/txs?from=0&to=10&limit=1").await;
    let cursor = to_the_end.next_cursor.expect("another tx remains");
    let mut cursor: serde_json::Value = serde_json::from_slice(&cursor.parse::<Base64>()?.0)?;
    cursor["nextOffset"] = "6".into();
    let cursor = serde_json::to_value(Base64(serde_json::to_vec(&cursor)?))?;
    let cursor = cursor.as_str().expect("base64url text");
    let after_the_end = get_tx_range(
        &app,
        &format!("/v1/ledgers/1/txs?from=0&to=10&limit=1&cursor={cursor}"),
    )
    .await;
    assert!(after_the_end.items.is_empty());
    assert!(after_the_end.next_cursor.is_none());

    // Window that straddles the tx boundary still returns both unique txs
    let straddle = get_tx_range(&app, "/v1/ledgers/1/txs?from=2&to=4").await;
    assert_eq!(straddle.items.len(), 2);
    assert_eq!(straddle.items[0].tx_id, all.items[0].tx_id);
    assert_eq!(straddle.items[1].tx_id, all.items[1].tx_id);

    let only_b = get_tx_range(&app, "/v1/ledgers/1/txs?from=3&to=4").await;
    assert_eq!(only_b.items.len(), 1);
    assert_eq!(only_b.items[0].tx_id, at_boundary_right.tx_id);

    let via_slot_range = get_tx_range(&app, "/v1/ledgers/1/slots/0/txs?from=0&to=6").await;
    assert_eq!(
        serde_json::to_value(&all)?,
        serde_json::to_value(&via_slot_range)?
    );

    // Empty window
    let empty = get_tx_range(&app, "/v1/ledgers/1/txs?from=2&to=2").await;
    assert!(empty.items.is_empty());

    // `to` past the frontier is clamped to indexed data
    let clamped = get_tx_range(&app, "/v1/ledgers/1/txs?from=0&to=10").await;
    assert_eq!(clamped.items.len(), 2);
    let max_limit = get_tx_range(
        &app,
        &format!("/v1/ledgers/1/txs?from=0&to=10&limit={}", u64::MAX),
    )
    .await;
    assert_eq!(max_limit.items, clamped.items);

    // A large absolute window is accepted and scanned in bounded pages.
    assert_eq!(
        get_status(&app, "/v1/ledgers/1/txs?from=0&to=11").await,
        StatusCode::OK
    );
    assert_eq!(
        get_status(&app, "/v1/ledgers/1/txs?from=5&to=4").await,
        StatusCode::BAD_REQUEST
    );
    // Slot-relative `to` may equal the partition size (exclusive end) but not exceed it
    assert_eq!(
        get_tx_range(&app, "/v1/ledgers/1/slots/0/txs?from=0&to=10")
            .await
            .items
            .len(),
        2
    );
    assert_eq!(
        get_status(&app, "/v1/ledgers/1/slots/0/txs?from=0&to=11").await,
        StatusCode::BAD_REQUEST
    );

    // Beyond the Submit frontier
    assert_eq!(
        get_status(&app, "/v1/ledgers/1/offsets/6/tx").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&app, &format!("/v1/ledgers/1/offsets/{}/tx", u64::MAX)).await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&app, "/v1/ledgers/1/txs?from=6&to=7").await,
        StatusCode::NOT_FOUND
    );
    // Cascade term ledgers are not active on this chain: no data, clean 404
    assert_eq!(
        get_status(&app, "/v1/ledgers/10/offsets/0/tx").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&app, "/v1/ledgers/20/offsets/0/tx").await,
        StatusCode::NOT_FOUND
    );
    // Invalid ledger ids (2 is not a DataLedger discriminant)
    assert_eq!(
        get_status(&app, "/v1/ledgers/2/offsets/0/tx").await,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        get_status(&app, "/v1/ledgers/999/offsets/0/tx").await,
        StatusCode::NOT_FOUND
    );
    // A path segment that does not parse is a 400 Problem.
    assert_eq!(
        get_status(&app, "/v1/ledgers/1/offsets/notanumber/tx").await,
        StatusCode::BAD_REQUEST
    );
    // Slot offset must be < num_chunks_in_partition
    assert_eq!(
        get_status(
            &app,
            &format!("/v1/ledgers/1/slots/0/offsets/{num_chunks_in_partition}/tx")
        )
        .await,
        StatusCode::BAD_REQUEST
    );
    // Slot index that overflows the ledger offset space
    assert_eq!(
        get_status(
            &app,
            &format!("/v1/ledgers/1/slots/{}/offsets/0/tx", u64::MAX)
        )
        .await,
        StatusCode::BAD_REQUEST
    );

    // A later block's tx is included when the window crosses the block boundary
    let tx_c = node
        .post_data_tx(
            node.get_anchor().await?,
            vec![3_u8; chunk_size as usize],
            &signer,
        )
        .await;
    node.wait_for_mempool(tx_c.header.id, 20).await?;
    let second_inclusion = node.mine_block().await?;
    node.mine_block().await?;
    node.wait_for_block_in_index_height(second_inclusion.height, 20)
        .await?;
    let cross_block = get_tx_range(&app, "/v1/ledgers/1/txs?from=5&to=7").await;
    assert_eq!(cross_block.items.len(), 2);
    assert_eq!(cross_block.items[0].tx_id, at_boundary_right.tx_id);
    assert_eq!(cross_block.items[0].block_height, inclusion_block.height);
    assert_eq!(cross_block.items[1].tx_id, tx_c.header.id);
    assert_eq!(cross_block.items[1].block_height, second_inclusion.height);
    assert_eq!(cross_block.items[1].tx_start_offset, 6);
    assert_eq!(cross_block.items[1].tx_end_offset, 7);

    // Promote tx_a into the Publish ledger, then cross-check attribution
    // against the storage-derived start offset (the spec's reverse check)
    node.upload_chunks(&tx_a).await?;
    node.wait_for_ingress_proofs(vec![tx_a.header.id], 60)
        .await?;

    let mut publish_offset = None;
    for _ in 0..30 {
        let req = TestRequest::get()
            .uri(&format!(
                "/v1/txs/{}/local/data-start-offset",
                tx_a.header.id
            ))
            .to_request();
        let resp = call_service(&app, req).await;
        if resp.status() == StatusCode::OK {
            let tx_offset: TxOffset = read_body_json(resp).await;
            publish_offset = Some(tx_offset.data_start_offset);
            break;
        }
        node.mine_block().await?;
        sleep(Duration::from_millis(500)).await;
    }
    let publish_offset =
        publish_offset.expect("tx_a should be promoted and its chunks migrated to Publish");

    let resp = get_attribution(&app, &format!("/v1/ledgers/0/offsets/{publish_offset}/tx")).await;
    assert_eq!(resp.ledger_id, 0);
    assert_eq!(resp.tx_id, tx_a.header.id);
    assert_eq!(resp.data_root, tx_a.header.data_root.0);
    assert_eq!(resp.tx_start_offset, publish_offset);
    assert_eq!(resp.chunks_in_tx, 3);

    node.stop().await;
    Ok(())
}

/// Post-Cascade chain: data txs target the OneYear/ThirtyDay term ledgers
/// directly and the attribution endpoints resolve their offsets.
#[test_log::test(tokio::test)]
async fn heavy_ledger_offset_tx_endpoint_cascade_term_ledgers() -> eyre::Result<()> {
    let num_blocks_in_epoch = 2_u64;
    let chunk_size = 32_u64;
    let num_chunks_in_partition = 10_u64;

    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.block_migration_depth = 1;
        c.epoch.num_blocks_in_epoch = num_blocks_in_epoch;
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = num_chunks_in_partition;
        c.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(0),
            one_year_epoch_length: 8,
            thirty_day_epoch_length: 2,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
    });
    let signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer]);

    // 5 storage submodules so all 4 data ledgers have assigned partitions
    let test_node = IrysNodeTest::new_genesis(config);
    StorageSubmodulesConfig::load_for_test(test_node.cfg.base_directory.clone(), 5)?;
    let node = test_node.start_and_wait_for_packing("test", 30).await;
    let app = node.start_public_api().await;

    // Cascade activates at the first epoch boundary
    while node.get_canonical_chain_height().await <= num_blocks_in_epoch {
        node.mine_block().await?;
    }

    // Term-ledger txs target their ledger directly (no Submit staging)
    let mut term_txs = Vec::new();
    for (ledger, data) in [
        (DataLedger::OneYear, vec![7_u8; (3 * chunk_size) as usize]),
        (
            DataLedger::ThirtyDay,
            // partial last chunk rounds up to 3 chunks
            vec![8_u8; (2 * chunk_size + 1) as usize],
        ),
    ] {
        let price = node.get_data_price(ledger, data.len() as u64).await?;
        let tx = signer.sign_transaction(signer.create_transaction_with_fees(
            data,
            node.get_anchor().await?,
            ledger,
            BoundedFee::new(price.term_fee),
            None,
        )?)?;
        node.ingest_data_tx(tx.header.clone()).await?;
        node.wait_for_mempool(tx.header.id, 30).await?;
        term_txs.push((ledger, tx));
    }

    let inclusion_block = node.mine_block().await?;
    node.mine_block().await?;
    node.wait_for_block_in_index_height(inclusion_block.height, 20)
        .await?;

    for (ledger, tx) in &term_txs {
        let ledger_id = ledger.get_id();
        for offset in 0..3_u64 {
            let resp = get_attribution(
                &app,
                &format!("/v1/ledgers/{ledger_id}/offsets/{offset}/tx"),
            )
            .await;
            assert_eq!(resp.ledger_id, ledger_id);
            assert_eq!(resp.ledger_offset, offset);
            assert_eq!(resp.block_height, inclusion_block.height);
            assert_eq!(resp.tx_id, tx.header.id);
            assert_eq!(resp.data_root, tx.header.data_root.0);
            assert_eq!(resp.tx_index, 0);
            assert_eq!(resp.tx_start_offset, 0);
            assert_eq!(resp.tx_end_offset, 3);
            assert_eq!(resp.chunks_in_tx, 3);
        }
        // Beyond each term ledger's frontier
        assert_eq!(
            get_status(&app, &format!("/v1/ledgers/{ledger_id}/offsets/3/tx")).await,
            StatusCode::NOT_FOUND
        );
    }

    // Slot-relative endpoint works for term ledgers too
    let direct = get_attribution(&app, "/v1/ledgers/20/offsets/1/tx").await;
    let via_slot = get_attribution(&app, "/v1/ledgers/20/slots/0/offsets/1/tx").await;
    assert_eq!(
        serde_json::to_value(&direct)?,
        serde_json::to_value(&via_slot)?
    );

    let term_range = get_tx_range(&app, "/v1/ledgers/20/txs?from=0&to=3").await;
    assert_eq!(term_range.items.len(), 1);
    assert_eq!(term_range.items[0].tx_id, direct.tx_id);
    assert_eq!(term_range.items[0].tx_start_offset, 0);
    assert_eq!(term_range.items[0].tx_end_offset, 3);

    // Term txs never pass through the Submit staging ledger
    assert_eq!(
        get_status(&app, "/v1/ledgers/1/offsets/0/tx").await,
        StatusCode::NOT_FOUND
    );

    node.stop().await;
    Ok(())
}
