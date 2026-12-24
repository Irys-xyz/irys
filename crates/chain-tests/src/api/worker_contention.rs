use crate::utils::IrysNodeTest;
use irys_types::{DataLedger, NodeConfig, irys::IrysSigner};
use reqwest::StatusCode;
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::time::{Duration, Instant};

/// Verifies that with a single Actix worker thread (`actix_workers = 1`),
/// concurrent GET load across DB/Reth/storage/chunk routes does not starve
/// `POST /v1/tx` or `GET /v1/info` (no HTTP 408 or client timeouts).
#[test_log::test(tokio::test)]
async fn heavy_test_post_tx_and_info_stay_responsive_under_concurrent_get_load() -> eyre::Result<()>
{
    let mut config = NodeConfig::testing();
    config.http.actix_workers = 1;
    config.consensus.get_mut().chunk_size = 32;
    config.consensus.get_mut().num_chunks_in_partition = 10;
    config.consensus.get_mut().entropy_packing_iterations = 1;
    if let Some(fission) = config.consensus.get_mut().hardforks.fission.as_mut() {
        fission.entropy_packing_iterations = 1;
    }

    let signer = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&signer]);

    let node = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("GENESIS", 30)
        .await;

    // Seed a mined + migrated data tx AND upload its chunks so GET routes
    // exercise real MDBX, Reth, block-index, storage-module, and chunk reads.
    let chunk_size = node.node_ctx.config.consensus.chunk_size as usize;
    let data = vec![0xAB_u8; chunk_size * 2];
    let seeded_tx = node.post_publish_data_tx(&signer, data).await?;
    node.upload_chunks(&seeded_tx).await?;
    let migration_depth = node.node_ctx.config.consensus.block_migration_depth as usize;
    node.mine_blocks(1 + migration_depth).await?;
    node.wait_until_block_index_height(1, 10).await?;

    let api_base = format!(
        "http://127.0.0.1:{}",
        node.node_ctx.config.node_config.http.bind_port
    );
    let tx_id = seeded_tx.header.id;
    let commitment = seeded_tx
        .header
        .data_commitment(&node.node_ctx.config.data_tree_geometry());
    let address = signer.address();

    let chunk_path = format!("/v1/chunk/data-commitment/1/{commitment}/0");
    let get_paths = Arc::new(vec![
        "/v1/supply".to_owned(),
        format!("/v1/balance/{address}"),
        "/v1/block/latest".to_owned(),
        "/v1/block/1".to_owned(),
        "/v1/block-index?height=0&limit=10".to_owned(),
        format!("/v1/tx/{tx_id}/status"),
        format!("/v1/tx/{tx_id}/promotion-status"),
        format!("/v1/tx/{tx_id}/ingress-status"),
        "/v1/storage/intervals/Submit/0/Data".to_owned(),
        "/v1/storage/counts/Submit/0".to_owned(),
        chunk_path.clone(),
        "/v1/anchor".to_owned(),
    ]);

    // Use a tighter 5s timeout for the measured POST /v1/tx and GET /v1/info
    // probes, and a generous 30s timeout for the background GET storm so slow
    // background reads don't spuriously fail the test.
    let probe_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let storm_client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()?;

    // Pre-flight: wait briefly for the seeded chunk to be retrievable via the
    // chunk endpoint, then verify every route in `get_paths` returns 200 OK
    // before launching the concurrent storm (so no 404 silently passes as load).
    let chunk_ready_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let resp = storm_client
            .get(format!("{api_base}{chunk_path}"))
            .send()
            .await?;
        if resp.status() == StatusCode::OK {
            break;
        }
        eyre::ensure!(
            Instant::now() < chunk_ready_deadline,
            "seeded chunk at {chunk_path} did not become 200 OK (last status: {})",
            resp.status()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    for path in get_paths.iter() {
        let resp = storm_client.get(format!("{api_base}{path}")).send().await?;
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "pre-flight GET {path} must return 200 OK before starting load"
        );
    }

    let stop = Arc::new(AtomicBool::new(false));
    let completed_gets = Arc::new(AtomicUsize::new(0));
    let completed_chunk_gets = Arc::new(AtomicUsize::new(0));
    let mut workers = Vec::new();
    for worker_idx in 0..12 {
        let client = storm_client.clone();
        let api_base = api_base.clone();
        let get_paths = Arc::clone(&get_paths);
        let chunk_path = chunk_path.clone();
        let stop = Arc::clone(&stop);
        let completed_gets = Arc::clone(&completed_gets);
        let completed_chunk_gets = Arc::clone(&completed_chunk_gets);
        workers.push(tokio::spawn(async move {
            let mut step = worker_idx;
            while !stop.load(Ordering::Relaxed) {
                let path = &get_paths[step % get_paths.len()];
                step += 1;
                let url = format!("{api_base}{path}");
                let resp = client.get(&url).send().await?;
                let status = resp.status();
                // Every route passed pre-flight 200 OK; only 200 OK or 503
                // (admission gate backpressure) is valid under load.
                eyre::ensure!(
                    status == StatusCode::OK || status == StatusCode::SERVICE_UNAVAILABLE,
                    "unexpected status {status} from GET {path}"
                );
                if status == StatusCode::OK {
                    completed_gets.fetch_add(1, Ordering::Relaxed);
                    if *path == chunk_path {
                        completed_chunk_gets.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
            Ok::<(), eyre::Report>(())
        }));
    }

    // Synchronize until the GET storm is actively completing requests against
    // the single Actix worker.
    let storm_start_deadline = Instant::now() + Duration::from_secs(10);
    while completed_gets.load(Ordering::Relaxed) < 12 {
        eyre::ensure!(
            Instant::now() < storm_start_deadline,
            "background GET storm did not start completing requests in time"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let price_info = node
        .get_data_price(DataLedger::Publish, chunk_size as u64)
        .await?;
    let anchor = node.get_anchor().await?;

    // Send POST /v1/tx and GET /v1/info interleaved while GET load is active.
    for i in 0_u8..10 {
        let payload = vec![i.wrapping_add(1); chunk_size];
        let tx = signer.create_publish_transaction(
            payload,
            anchor,
            price_info.perm_fee.into(),
            price_info.term_fee.into(),
        )?;
        let tx = signer.sign_transaction(tx)?;

        let post_start = Instant::now();
        let post_resp = probe_client
            .post(format!("{api_base}/v1/tx"))
            .json(&tx.header)
            .send()
            .await?;
        let post_elapsed = post_start.elapsed();
        assert_eq!(
            post_resp.status(),
            StatusCode::OK,
            "POST /v1/tx failed under GET load (elapsed {post_elapsed:?}): {}",
            post_resp.text().await.unwrap_or_default()
        );

        let info_start = Instant::now();
        let info_resp = probe_client
            .get(format!("{api_base}/v1/info"))
            .send()
            .await?;
        let info_elapsed = info_start.elapsed();
        assert_eq!(
            info_resp.status(),
            StatusCode::OK,
            "GET /v1/info failed under GET load (elapsed {info_elapsed:?})"
        );
    }

    stop.store(true, Ordering::Relaxed);
    for handle in workers {
        handle.await??;
    }
    assert!(
        completed_chunk_gets.load(Ordering::Relaxed) > 0,
        "background GET load should have completed seeded chunk reads"
    );

    node.stop().await;
    Ok(())
}
