use crate::utils::{AddTxError, IrysNodeTest};
use irys_actors::MempoolServiceMessage;
use irys_chain::IrysNodeCtx;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_testing_utils::initialize_tracing;
use irys_types::SendTraced as _;
use irys_types::ingress::generate_ingress_proof;
use irys_types::{DataLedger, NodeConfig};
use std::time::{Duration, Instant};
use tracing::{info, warn};

// This test simulates a case encountered on testnet, where a submit tx was not able to be included in a block, but it was a promotion candidate.
#[actix_web::test]
async fn promotion_validates_submit_inclusion_test() -> eyre::Result<()> {
    // SAFETY: test code; env var set before other threads spawn.
    unsafe {
        std::env::set_var(
            "RUST_LOG",
            "debug,storage::db=off,irys_domain::models::block_tree=off,actix_web=off,engine=off,trie=off,pruner=off,irys_actors::reth_service=off,provider=off,hyper=off,reqwest=off,irys_vdf=off,irys_actors::cache_service=off,irys_p2p=off,irys_actors::mining=off,irys_efficient_sampling=off,reth::cli=off,payload_builder=off",
        );
    }
    initialize_tracing();

    let seconds_to_wait = 30;

    let config = NodeConfig::testing()
        .with_consensus(|consensus| {
            consensus.chunk_size = 32;
            consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
            consensus.epoch.num_blocks_in_epoch = 3;
            consensus.block_migration_depth = 1;
        })
        .with_genesis_peer_discovery_timeout(1000);

    let genesis_signer = config.signer();

    // Start the genesis node and wait for packing
    let genesis_node = IrysNodeTest::new_genesis(config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // mine some blocks
    genesis_node.mine_blocks(5).await?;
    let blk5 = genesis_node.get_block_by_height(5).await?;

    let chunks = [[10; 32], [20; 32], [30; 32]];
    let mut data: Vec<u8> = Vec::new();
    for chunk in &chunks {
        data.extend_from_slice(chunk);
    }

    // we create a transaction with an anchor that is too new for inclusion in a block
    let data_tx = {
        // Get data size before moving data
        let data_size = data.len() as u64;

        // Query the price endpoint to get required fees for Publish ledger
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data_size)
            .await
            .map_err(AddTxError::CreateTx)?;

        // Create transaction with proper fees
        let tx = genesis_signer
            .create_publish_transaction(
                data,
                blk5.block_hash, // anchor
                price_info.perm_fee.into(),
                price_info.term_fee.into(),
            )
            .map_err(AddTxError::CreateTx)?;

        genesis_signer
            .sign_transaction(tx)
            .map_err(AddTxError::CreateTx)
    }?;

    // we then submit it as gossip so it bypasses the at-ingress check for anchor maturity
    let (tx, rx) = tokio::sync::oneshot::channel();
    // ingest as gossip
    genesis_node
        .node_ctx
        .service_senders
        .mempool
        .send_traced(MempoolServiceMessage::IngestDataTxFromGossip(
            data_tx.header.clone(),
            tx,
        ))
        .map_err(|_| eyre::eyre!("failed to send mempool message"))?;
    // Ignore possible ingestion errors in tests
    let _ = rx.await?;

    // the tx should now be in the mempool - it should not be included in the submit ledger, but it should be a publish candidate
    genesis_node
        .wait_for_mempool(data_tx.header.id, seconds_to_wait)
        .await?;

    genesis_node.post_chunk_32b(&data_tx, 0, &chunks).await;
    genesis_node.post_chunk_32b(&data_tx, 1, &chunks).await;
    genesis_node.post_chunk_32b(&data_tx, 2, &chunks).await;

    // The tx has a too-new anchor so it shouldn't be included in any block yet
    let block = genesis_node.mine_block().await?;
    assert_eq!(
        block.data_ledgers.iter().fold(0, |n, l| n + l.tx_ids.len()),
        0,
        "tx with too-new anchor should not be included in any ledger"
    );
    let is_promoted = genesis_node.get_is_promoted(&data_tx.header.id).await?;
    assert!(!is_promoted);

    // Mine enough blocks for the anchor to mature, which also includes the tx in
    // the submit ledger and triggers ingress proof generation
    genesis_node
        .mine_blocks(config.consensus_config().block_migration_depth as usize + 1)
        .await?;

    // Wait for ingress proofs (may need additional mining for submit confirmation + proof trigger)
    genesis_node
        .wait_for_ingress_proofs(vec![data_tx.header.id], seconds_to_wait)
        .await?;

    // Mine a block to promote from submit to publish. Mempool reflects
    // promotion when it processes `BlockConfirmed` (behind production).
    genesis_node.mine_block().await?;
    genesis_node
        .wait_for_promotion(&data_tx.header.id, seconds_to_wait)
        .await?;

    // Wind down test
    genesis_node.stop().await;

    Ok(())
}

#[actix_web::test]
async fn promotion_validates_ingress_proof_anchor_and_edges() -> eyre::Result<()> {
    // SAFETY: test code; env var set before other threads spawn.
    unsafe {
        std::env::set_var(
            "RUST_LOG",
            "debug,storage::db=off,irys_domain::models::block_tree=off,actix_web=off,engine=off,trie=off,pruner=off,irys_actors::reth_service=off,provider=off,hyper=off,reqwest=off,irys_vdf=off,irys_actors::cache_service=off,irys_p2p=off,irys_actors::mining=off,irys_efficient_sampling=off,reth::cli=off,payload_builder=off",
        );
    }
    initialize_tracing();

    let seconds_to_wait = 30;

    let config = NodeConfig::testing()
        .with_consensus(|consensus| {
            consensus.chunk_size = 32;
            consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
            consensus.epoch.num_blocks_in_epoch = 3;
            consensus.block_migration_depth = 1;
            consensus.mempool.tx_anchor_expiry_depth = 3;
            consensus.mempool.ingress_proof_anchor_expiry_depth = 5;
            consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
        })
        .with_genesis_peer_discovery_timeout(1000);

    let genesis_signer = config.signer();

    // Start the genesis node and wait for packing
    let genesis_node = IrysNodeTest::new_genesis(config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // --- Part 1: Too-old ingress proof rejected with InvalidAnchor; valid proof accepted & promoted ---
    genesis_node.mine_blocks(5).await?;

    let chunks = [[10; 32], [20; 32], [30; 32]];
    let data: Vec<u8> = chunks.iter().flat_map(|c| c.iter()).copied().collect();
    let price_info = genesis_node
        .get_data_price(DataLedger::Publish, data.len() as u64)
        .await
        .expect("Failed to get price");

    let data_tx = genesis_signer.create_publish_transaction(
        data,
        genesis_node.get_anchor().await?,
        price_info.perm_fee.into(),
        price_info.term_fee.into(),
    )?;
    let data_tx = genesis_signer.sign_transaction(data_tx)?;

    genesis_node.post_data_tx_raw(&data_tx.header).await;
    genesis_node
        .wait_for_mempool(data_tx.header.id, seconds_to_wait)
        .await?;

    let too_old_ingress_proof = generate_ingress_proof(
        &genesis_signer,
        data_tx.header.id,
        data_tx.header.data_root,
        data_tx.header.data_size,
        0,
        config
            .consensus_config()
            .data_tree_geometry()?
            .chunk_count(data_tx.header.data_size)?,
        chunks.iter().copied().map(Ok),
        config.consensus_config().chain_id,
        genesis_node.get_block_by_height(0).await?.block_hash,
    )?;

    // ensure we are past the 5-block anchor depth for ingress proofs
    genesis_node
        .mine_blocks(6 - genesis_node.get_canonical_chain_height().await as usize)
        .await?;

    let resp = genesis_node
        .ingest_ingress_proof(too_old_ingress_proof)
        .await;
    assert!(resp.is_err_and(|e| e.to_string().starts_with("Invalid anchor")));

    let new_ingress_proof = generate_ingress_proof(
        &genesis_signer,
        data_tx.header.id,
        data_tx.header.data_root,
        data_tx.header.data_size,
        0,
        config
            .consensus_config()
            .data_tree_geometry()?
            .chunk_count(data_tx.header.data_size)?,
        chunks.iter().copied().map(Ok),
        config.consensus_config().chain_id,
        genesis_node.get_anchor().await?,
    )?;

    let resp = genesis_node.ingest_ingress_proof(new_ingress_proof).await;
    assert!(resp.is_ok());

    genesis_node
        .wait_for_ingress_proofs_no_mining(vec![data_tx.header.id], seconds_to_wait)
        .await?;

    genesis_node.mine_block().await?;
    genesis_node
        .wait_for_promotion(&data_tx.header.id, seconds_to_wait)
        .await?;

    // --- Part 2: Boundary anchor edge cases (offset=0 must NOT promote; offset=1 MUST promote) ---
    let ingress_anchor_expiry = config
        .consensus_config()
        .mempool
        .ingress_proof_anchor_expiry_depth as u64;
    genesis_node
        .mine_until_condition(
            |b| b.last().unwrap().height >= ingress_anchor_expiry + 3,
            1,
            10,
            30,
        )
        .await?;

    // offset = 0: anchor at H - 4 (valid at mempool, must NOT be promoted, must NOT fail validation)
    run_ingress_proof_anchor_edge_case(
        &genesis_node,
        &genesis_signer,
        ingress_anchor_expiry,
        0,
        false,
        &[[12; 32], [22; 32], [32; 32]],
        seconds_to_wait,
    )
    .await?;

    // offset = 1: anchor at H' - 3 (exact minimum expiry height, MUST promote)
    run_ingress_proof_anchor_edge_case(
        &genesis_node,
        &genesis_signer,
        ingress_anchor_expiry,
        1,
        true,
        &[[13; 32], [23; 32], [33; 32]],
        seconds_to_wait,
    )
    .await?;

    genesis_node.stop().await;
    Ok(())
}

/// Helper to test ingress proof anchor validation edge cases on an existing node.
async fn run_ingress_proof_anchor_edge_case(
    genesis_node: &IrysNodeTest<IrysNodeCtx>,
    genesis_signer: &irys_types::irys::IrysSigner,
    ingress_anchor_expiry: u64,
    anchor_height_offset: u64,
    should_promote: bool,
    chunks: &[[u8; 32]],
    seconds_to_wait: usize,
) -> eyre::Result<()> {
    let current_height = genesis_node.get_canonical_chain_height().await;
    let edge_case_anchor_height =
        (current_height + 2 - ingress_anchor_expiry) + anchor_height_offset - 1;
    let edge_case_block = genesis_node
        .get_block_by_height(edge_case_anchor_height)
        .await?;

    info!(
        "current_height: {}, edge_case_anchor_height:{} (offset: {})",
        current_height, edge_case_anchor_height, anchor_height_offset
    );

    let data: Vec<u8> = chunks.iter().flat_map(|c| c.iter()).copied().collect();
    let price_info = genesis_node
        .get_data_price(DataLedger::Publish, data.len() as u64)
        .await
        .expect("Failed to get price");

    let edge_data_tx = genesis_signer.create_publish_transaction(
        data,
        genesis_node.get_anchor().await?,
        price_info.perm_fee.into(),
        price_info.term_fee.into(),
    )?;
    let edge_data_tx = genesis_signer.sign_transaction(edge_data_tx)?;

    info!("Edge case transaction ID: {}", edge_data_tx.header.id);

    genesis_node.post_data_tx_raw(&edge_data_tx.header).await;
    genesis_node
        .wait_for_mempool(edge_data_tx.header.id, seconds_to_wait)
        .await?;

    let edge_case_ingress_proof = generate_ingress_proof(
        genesis_signer,
        edge_data_tx.header.id,
        edge_data_tx.header.data_root,
        edge_data_tx.header.data_size,
        0,
        genesis_node
            .node_ctx
            .config
            .data_tree_geometry()
            .chunk_count(edge_data_tx.header.data_size)?,
        chunks.iter().copied().map(Ok),
        genesis_node.node_ctx.config.consensus.chain_id,
        edge_case_block.block_hash,
    )?;
    let geometry = genesis_node.node_ctx.config.data_tree_geometry();

    info!(
        "Submitting ingress proof with anchor at height {} (block hash: {}, id: {})",
        edge_case_anchor_height,
        edge_case_block.block_hash,
        edge_case_ingress_proof.id(&geometry)
    );

    // Post chunks first so the node auto-generates an ingress proof once submit-confirmed.
    genesis_node.post_chunk_32b(&edge_data_tx, 0, chunks).await;
    genesis_node.post_chunk_32b(&edge_data_tx, 1, chunks).await;
    genesis_node.post_chunk_32b(&edge_data_tx, 2, chunks).await;

    // Mine a block to confirm tx in submit ledger, triggering ingress proof generation.
    genesis_node.mine_block().await?;

    // Wait for the auto-generated proof before replacing it with the edge-case proof.
    genesis_node
        .wait_for_multiple_ingress_proofs_no_mining(
            vec![edge_data_tx.header.id],
            1,
            seconds_to_wait,
        )
        .await?;

    let resp = genesis_node
        .ingest_ingress_proof(edge_case_ingress_proof.clone())
        .await;
    assert!(
        resp.is_ok(),
        "Edge case ingress proof should pass mempool validation but got: {:?}",
        resp.err()
    );

    // The ingress-proof sweep re-anchors a held proof that is near expiry, and
    // the producer then promotes with the new anchor. Hold the generation lease
    // so the edge-case proof is the only proof until the block is mined.
    let data_commitment = edge_data_tx.header.data_commitment(&geometry);
    let lease_deadline = Instant::now() + Duration::from_secs(seconds_to_wait as u64);
    let _generation_lease = loop {
        if let Some(lease) = genesis_node
            .node_ctx
            .chunk_ingress_state
            .ingress_proof_generation_state
            .try_acquire(
                edge_data_tx.header.id,
                data_commitment,
                edge_case_ingress_proof.chunk_start,
                edge_case_ingress_proof.chunk_end,
            )
        {
            break lease;
        }
        eyre::ensure!(
            Instant::now() < lease_deadline,
            "proof generation did not release its lease"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };

    genesis_node.node_ctx.db.update_cache_eyre(|tx| {
        tx.clear::<irys_database::tables::IngressProofs>()?;
        irys_database::store_ingress_proof_checked(
            tx,
            &edge_case_ingress_proof,
            genesis_signer,
            &genesis_node.node_ctx.config.data_tree_geometry(),
            Some(u64::MAX),
            0,
            0,
            |_| Ok(Some(0)),
        )
    })?;

    info!("Mining block at height {}...", current_height + 1);
    let mine_result = genesis_node.mine_block().await;

    match mine_result {
        Err(e) => {
            let error_str = format!("{:?}", e);
            if error_str.contains("InvalidAnchor")
                && error_str.contains(&edge_case_block.block_hash.to_string())
            {
                eyre::bail!(
                    "Block validation failed with InvalidAnchor error for edge case anchor at height {}",
                    edge_case_anchor_height
                )
            } else {
                eyre::bail!("Unexpected error, expected InvalidAnchor, got {}", &e)
            }
        }
        Ok(block) => {
            let publish_tx_ids: Vec<_> = block.data_ledgers[DataLedger::Publish].tx_ids.0.clone();

            if publish_tx_ids.contains(&edge_data_tx.header.id) {
                if should_promote {
                    info!("tx was promoted as expected");
                } else {
                    warn!("Tx was promoted but should NOT have been");
                    eyre::bail!(
                        "Expected submit tx {} to NOT be promoted by ingress proof {}",
                        &edge_data_tx.header.id,
                        &edge_case_ingress_proof.id(&geometry),
                    );
                }
            } else if should_promote {
                warn!("Tx was NOT promoted but should have been");
                eyre::bail!(
                    "Expected submit tx {} to be promoted by ingress proof {}",
                    &edge_data_tx.header.id,
                    &edge_case_ingress_proof.id(&geometry),
                );
            } else {
                info!("tx was NOT promoted as expected");
            }
        }
    }

    Ok(())
}
