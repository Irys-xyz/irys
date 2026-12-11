use crate::utils::IrysNodeTest;
use irys_actors::mempool_service::{MempoolServiceMessage, MempoolTxs};
use irys_actors::tx_selector::TxSelectorError;
use irys_chain::IrysNodeCtx;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::db_cache::CachedDataRoot;
use irys_database::tables::{CachedDataRoots, CompactCachedIngressProof, IngressProofs};
use irys_types::ingress::{CachedIngressProof, generate_ingress_proof};
use irys_types::{DataLedger, NodeConfig, SendTraced as _, UnixTimestamp};
use tracing::info;

/// Runs `select_best_txs` on the canonical tip in a separate task, so a
/// panic returns as a `JoinError`.
async fn select_best_txs_in_task(
    genesis_node: &IrysNodeTest<IrysNodeCtx>,
) -> eyre::Result<Result<Result<MempoolTxs, TxSelectorError>, tokio::task::JoinError>> {
    let parent = genesis_node
        .get_block_by_height(genesis_node.get_canonical_chain_height().await)
        .await?;

    // Spawn in a separate task so the panic is caught as a JoinError.
    // We clone all Arc-wrapped values; references to them are valid within the async move block.
    let db = genesis_node.node_ctx.db.clone();
    let block_tree = genesis_node.node_ctx.block_tree_guard.clone();
    let reth_adapter = genesis_node.node_ctx.reth_node_adapter.clone();
    let config = genesis_node.node_ctx.config.clone();
    let mempool_guard = genesis_node.node_ctx.mempool_guard.clone();
    let chunk_ingress_state = genesis_node.node_ctx.chunk_ingress_state.clone();
    let block_index = genesis_node
        .node_ctx
        .block_producer_inner
        .block_index
        .clone();
    let parent_hash = parent.block_hash;
    let parent_timestamp = {
        let tree = block_tree.read();
        tree.get_block(&parent_hash)
            .expect("parent block should exist")
            .timestamp_secs()
    };

    let result = tokio::task::spawn(async move {
        let ctx = irys_actors::tx_selector::TxSelectionContext {
            block_tree: &block_tree,
            db: &db,
            reth_adapter: &reth_adapter,
            config: &config,
            mempool_state: mempool_guard.atomic_state(),
            chunk_ingress_state: &chunk_ingress_state,
            block_index: &block_index,
            mempool_guard: &mempool_guard,
        };
        irys_actors::tx_selector::select_best_txs(
            parent_hash,
            irys_types::UnixTimestamp::from_secs(parent_timestamp.as_secs() + 1),
            &ctx,
        )
        .await
    })
    .await;
    Ok(result)
}

/// Combined lifecycle test for stale txids in `CachedDataRoot.txid_set`:
/// 1. Phase 1 (`pruned_txid_before_cache_scrub_is_skipped`): mempool-pruned txid still present
///    in `CachedDataRoot.txid_set` (before cache scrub) is skipped without panicking.
/// 2. Phase 2 (`stale_txid_in_cached_data_root_does_not_block_after_fix`): gossip-ingested tx with
///    quickly-expiring genesis anchor is pruned and scrubbed from `CachedDataRoot.txid_set` so
///    subsequent block production succeeds cleanly.
/// 3. Phase 3: an orphan ingress-proof row that is not a tenant of its CDR is skipped before
///    transaction-header lookup.
#[tokio::test]
async fn stale_txid_in_cached_data_root_lifecycle() -> eyre::Result<()> {
    let seconds_to_wait = 30;

    let mut config = NodeConfig::testing()
        .with_consensus(|consensus| {
            consensus.chunk_size = 32;
            consensus.num_partitions_per_slot = irys_types::ReplicaCount::new(1);
            consensus.block_migration_depth = 1;
            consensus.mempool.tx_anchor_expiry_depth = 3;
            consensus.hardforks.frontier.number_of_ingress_proofs_total = 1;
        })
        .with_genesis_peer_discovery_timeout(1000);
    let control_signer = config.new_random_signer();
    config.fund_genesis_accounts([&control_signer]);

    let genesis_signer = config.signer();

    let genesis_node = IrysNodeTest::new_genesis(config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // Mine 3 blocks so tip == 3 (exact edge for Phase 2's genesis-anchored tx).
    genesis_node.mine_blocks(3).await?;

    // === Phase 1: Pruned txid before cache scrub is skipped (even in debug builds) ===
    {
        let chunks: Vec<[u8; 32]> = vec![[11; 32], [21; 32], [31; 32]];
        let data: Vec<u8> = chunks.iter().flat_map(|c| c.iter()).copied().collect();
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await?;
        let anchor = genesis_node.get_anchor().await?;
        let data_tx = genesis_signer.create_publish_transaction(
            data,
            anchor,
            price_info.perm_fee.into(),
            price_info.term_fee.into(),
        )?;
        let data_tx = genesis_signer.sign_transaction(data_tx)?;
        let txid = data_tx.header.id;
        let data_commitment = data_tx
            .header
            .data_commitment(&genesis_node.node_ctx.config.data_tree_geometry());
        genesis_node.post_data_tx_raw(&data_tx.header).await;
        genesis_node.wait_for_mempool(txid, seconds_to_wait).await?;

        let ingress_proof = generate_ingress_proof(
            &genesis_signer,
            data_tx.header.id,
            data_tx.header.data_tree_root,
            data_tx.header.data_size,
            0,
            config
                .consensus_config()
                .data_tree_geometry()?
                .chunk_count(data_tx.header.data_size)?,
            chunks.iter().copied().map(Ok),
            config.consensus_config().chain_id,
            anchor,
        )?;
        genesis_node.node_ctx.db.update_cache_eyre(|db_tx| {
            irys_database::store_ingress_proof_checked(
                db_tx,
                &ingress_proof,
                &genesis_signer,
                &config.consensus_config().data_tree_geometry()?,
                Some(u64::MAX),
                0,
                0,
                |_| Ok(Some(0)),
            )
        })?;

        // Mempool half of the prune, without the cache scrub that follows it.
        genesis_node
            .node_ctx
            .mempool_guard
            .atomic_state()
            .batch_prune_data_txs(&[(txid, anchor)])
            .await?;
        genesis_node.node_ctx.db.view_cache_eyre(|db_tx| {
            let cdr = irys_database::cached_data_root_by_commitment(db_tx, data_commitment)?
                .expect("CachedDataRoot should exist");
            assert!(cdr.txid_set.contains(&txid), "the scrub has not run yet");
            Ok(())
        })?;

        let selected = select_best_txs_in_task(&genesis_node)
            .await?
            .expect("tx selection must not panic on a pruned txid")?;
        assert!(
            selected.publish_tx.txs.iter().all(|tx| tx.id != txid),
            "a pruned tx must not be promoted"
        );
    }

    // === Phase 2: Expired genesis-anchored tx is pruned and scrubbed from CachedDataRoots ===
    {
        let chunks: Vec<[u8; 32]> = vec![[10; 32], [20; 32], [30; 32]];
        let data: Vec<u8> = chunks.iter().flat_map(|c| c.iter()).copied().collect();
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await?;

        let genesis_block = genesis_node.get_block_by_height(0).await?;
        let data_tx = genesis_signer.create_publish_transaction(
            data,
            genesis_block.block_hash,
            price_info.perm_fee.into(),
            price_info.term_fee.into(),
        )?;
        let data_tx = genesis_signer.sign_transaction(data_tx)?;
        let txid = data_tx.header.id;
        let data_commitment = data_tx
            .header
            .data_commitment(&genesis_node.node_ctx.config.data_tree_geometry());

        info!(
            tx.id = %txid,
            tx.data_commitment = %data_commitment,
            "Submitting tx via gossip with genesis anchor (will expire quickly)"
        );

        let (resp_tx, resp_rx) = tokio::sync::oneshot::channel();
        genesis_node
            .node_ctx
            .service_senders
            .mempool
            .send_traced(MempoolServiceMessage::IngestDataTxFromGossip(
                data_tx.header.clone(),
                resp_tx,
            ))
            .map_err(|_| eyre::eyre!("failed to send mempool message"))?;
        let _ = resp_rx.await?;
        genesis_node.wait_for_mempool(txid, seconds_to_wait).await?;

        let anchor = genesis_node.get_anchor().await?;
        let ingress_proof = generate_ingress_proof(
            &genesis_signer,
            data_tx.header.id,
            data_tx.header.data_tree_root,
            data_tx.header.data_size,
            0,
            config
                .consensus_config()
                .data_tree_geometry()?
                .chunk_count(data_tx.header.data_size)?,
            chunks.iter().copied().map(Ok),
            config.consensus_config().chain_id,
            anchor,
        )?;
        genesis_node.node_ctx.db.update_cache_eyre(|db_tx| {
            irys_database::store_ingress_proof_checked(
                db_tx,
                &ingress_proof,
                &genesis_signer,
                &config.consensus_config().data_tree_geometry()?,
                Some(u64::MAX),
                0,
                0,
                |_| Ok(Some(0)),
            )
        })?;

        genesis_node.node_ctx.db.view_cache_eyre(|db_tx| {
            let cdr = irys_database::cached_data_root_by_commitment(db_tx, data_commitment)?
                .expect("CachedDataRoot should exist");
            assert!(cdr.txid_set.contains(&txid));
            Ok(())
        })?;

        // Cross mempool prune horizon: effective_expiry = 3 + 1 + 5 = 9; height 3 + 9 = 12.
        genesis_node.mine_blocks(9).await?;

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let still_present = genesis_node.node_ctx.db.view_cache_eyre(|db_tx| {
                Ok(
                    irys_database::cached_data_root_by_commitment(db_tx, data_commitment)?
                        .is_some_and(|cdr| cdr.txid_set.contains(&txid)),
                )
            })?;
            if !still_present {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "Timed out waiting for stale txid to be pruned from CachedDataRoot.txid_set"
            );
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }

        genesis_node.node_ctx.db.view_cache_eyre(|db_tx| {
            if let Some(cdr) =
                irys_database::cached_data_root_by_commitment(db_tx, data_commitment)?
            {
                assert!(
                    !cdr.txid_set.contains(&txid),
                    "Fix B should have removed the stale txid from CachedDataRoot.txid_set"
                );
            }
            Ok(())
        })?;

        let block = genesis_node.mine_block().await?;
        for ledger in block.data_ledgers.iter() {
            assert!(
                !ledger.tx_ids.contains(&txid),
                "Stale txid should not appear in any block ledger"
            );
        }
    }

    // === Phase 3: Orphan proof rows are skipped before header lookup ===
    {
        let chunks: Vec<[u8; 32]> = vec![[12; 32], [22; 32], [32; 32]];
        let data: Vec<u8> = chunks.iter().flat_map(|c| c.iter()).copied().collect();
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await?;

        let data_tx = genesis_signer.create_publish_transaction(
            data.clone(),
            genesis_node.get_anchor().await?,
            price_info.perm_fee.into(),
            price_info.term_fee.into(),
        )?;
        let data_tx = genesis_signer.sign_transaction(data_tx)?;

        let stale_txid = data_tx.header.id;
        let data_commitment = data_tx
            .header
            .data_commitment(&genesis_node.node_ctx.config.data_tree_geometry());

        info!(
            tx.id = %stale_txid,
            tx.data_commitment = %data_commitment,
            "Injecting an orphan IngressProof row (tx NOT in mempool or DB)"
        );

        genesis_node.node_ctx.db.update_cache_eyre(|db_tx| {
            let cached = CachedDataRoot {
                data_size: data_tx.header.data_size,
                data_tree_root: data_tx.header.data_tree_root,
                txid_set: vec![],
                block_set: vec![],
                expiry_height: Some(1000),
                cached_at: UnixTimestamp::from_secs(0),
            };
            db_tx.put::<CachedDataRoots>(data_commitment, cached)?;
            Ok(())
        })?;

        let anchor = genesis_node.get_anchor().await?;
        let ingress_proof = generate_ingress_proof(
            &genesis_signer,
            data_tx.header.id,
            data_tx.header.data_tree_root,
            data_tx.header.data_size,
            0,
            config
                .consensus_config()
                .data_tree_geometry()?
                .chunk_count(data_tx.header.data_size)?,
            chunks.iter().copied().map(Ok),
            config.consensus_config().chain_id,
            anchor,
        )?;
        genesis_node.node_ctx.db.update_cache_eyre(|db_tx| {
            db_tx.put::<IngressProofs>(
                ingress_proof.tx_id,
                CompactCachedIngressProof(CachedIngressProof {
                    address: genesis_signer.address(),
                    proof: ingress_proof.clone(),
                }),
            )?;
            Ok(())
        })?;

        genesis_node.node_ctx.db.view_cache_eyre(|db_tx| {
            let cdr = irys_database::cached_data_root_by_commitment(db_tx, data_commitment)?
                .expect("CachedDataRoot should exist");
            assert!(
                !cdr.txid_set.contains(&stale_txid),
                "orphan proof must not be a CDR tenant"
            );
            let proofs = irys_database::ingress_proofs_by_tx(db_tx, data_tx.header.id)?;
            assert!(
                !proofs.is_empty(),
                "IngressProofs should contain a proof for this transaction"
            );
            Ok(())
        })?;

        let control_tx = control_signer.create_publish_transaction(
            data,
            anchor,
            price_info.perm_fee.into(),
            price_info.term_fee.into(),
        )?;
        let control_tx = control_signer.sign_transaction(control_tx)?;
        let control_txid = control_tx.header.id;
        assert_ne!(
            control_txid, stale_txid,
            "the control must share the payload without sharing the orphan transaction ID"
        );
        genesis_node.post_data_tx_raw(&control_tx.header).await;
        genesis_node
            .wait_for_mempool(control_txid, seconds_to_wait)
            .await?;
        let control_proof = generate_ingress_proof(
            &control_signer,
            control_txid,
            control_tx.header.data_tree_root,
            control_tx.header.data_size,
            0,
            config
                .consensus_config()
                .data_tree_geometry()?
                .chunk_count(control_tx.header.data_size)?,
            chunks.iter().copied().map(Ok),
            config.consensus_config().chain_id,
            anchor,
        )?;
        genesis_node.node_ctx.db.update_cache_eyre(|db_tx| {
            irys_database::store_ingress_proof_checked(
                db_tx,
                &control_proof,
                &control_signer,
                &config.consensus_config().data_tree_geometry()?,
                Some(u64::MAX),
                0,
                0,
                |_| Ok(Some(0)),
            )
        })?;
        genesis_node.node_ctx.db.view_cache_eyre(|db_tx| {
            let cdr = irys_database::cached_data_root_by_commitment(db_tx, data_commitment)?
                .expect("the shared CachedDataRoot exists");
            assert_eq!(
                cdr.txid_set.as_slice(),
                [control_txid],
                "the shared CachedDataRoot must list only the valid control transaction"
            );
            Ok(())
        })?;

        // Turn recording on and drop earlier batches.
        let _ = irys_actors::tx_selector::take_publish_header_lookup_batches();
        let selected = select_best_txs_in_task(&genesis_node)
            .await?
            .expect("orphan proof must not panic selection")?;
        let lookup_ids = irys_actors::tx_selector::take_publish_header_lookup_batches()
            .into_iter()
            .flatten()
            .collect::<std::collections::BTreeSet<_>>();
        assert!(
            lookup_ids.contains(&control_txid),
            "header lookup must include the valid CachedDataRoot tenant"
        );
        assert!(
            !lookup_ids.contains(&stale_txid),
            "header lookup must exclude the orphan proof transaction"
        );
        assert!(selected.publish_tx.txs.iter().all(|tx| tx.id != stale_txid));
    }

    genesis_node.stop().await;
    Ok(())
}
