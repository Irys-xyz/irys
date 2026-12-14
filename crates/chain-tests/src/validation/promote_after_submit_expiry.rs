// NC-0042 §4b + §4c consensus rules:
//   - §4b (producer): the honest producer must not promote a tx whose Submit-ledger
//     storage has expired — even when that tx is otherwise promotable in the very
//     block its slot expires. `refunded_tx_ids` must equal `expired_set` exactly
//     and peer must accept the expiry block.
//   - §4c (validator): a block at E+1 that promotes a tx whose Submit-ledger storage
//     has already expired must be rejected with `ShadowTransactionInvalid` carrying
//     the NC-0042 marker by both genesis and peer, and never committed to EVM.

use crate::utils::{assert_validation_error, solution_context};
use crate::validation::{
    EvilPublishStrategy, is_nc_0042_expiry_rejection, send_block_and_read_state,
    submit_expiry_two_node_setup,
};
use irys_actors::{BlockProdStrategy as _, ProductionStrategy};
use irys_database::{db::DatabaseProviderCacheExt as _, store_external_ingress_proof_checked};
use irys_reth_node_bridge::irys_reth::shadow_tx::{ShadowTransaction, TransactionPacket};
use irys_types::ingress::generate_ingress_proof;
use irys_types::{DataLedger, H256, IngressProofsList};
use reth::rpc::types::TransactionTrait as _;
use std::collections::BTreeSet;
use tracing::info;

#[test_log::test(tokio::test)]
async fn heavy_submit_expiry_filter_and_rejected_promotion() -> eyre::Result<()> {
    // --- 1 + 2. Shared config + two-node startup + overflow data posting ---
    let setup = submit_expiry_two_node_setup(1).await?;
    let genesis_config = setup.genesis_config;
    let genesis_node = setup.genesis_node;
    let peer_node = setup.peer_node;
    let txs = setup.txs;
    let user_signer = setup.user_signer;
    let blocks_per_cycle = setup.blocks_per_cycle;
    let num_blocks_in_epoch = setup.num_blocks_in_epoch;
    let seconds_to_wait = setup.seconds_to_wait;

    // Verify all posted txs landed in the Submit ledger at the data block.
    let data_block = genesis_node
        .get_block_by_height(genesis_node.get_canonical_chain_height().await)
        .await?;
    let num_txs = txs.len();
    let submit_ids: BTreeSet<_> = data_block
        .get_data_ledger_tx_ids()
        .unwrap()
        .get(&DataLedger::Submit)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();
    assert_eq!(
        submit_ids.len(),
        num_txs,
        "all posted txs should land in the Submit ledger at the data block"
    );

    // --- 3. §4b: Advance to one block before the expiry epoch, inject proofs for
    //         every data tx, and mine the honest expiry epoch block. ---
    let expiry_height = blocks_per_cycle; // = 10
    assert_eq!(
        expiry_height % num_blocks_in_epoch,
        0,
        "expiry must coincide with an epoch boundary so the refund pipeline runs"
    );
    while genesis_node.get_canonical_chain_height().await < expiry_height - 1 {
        genesis_node.mine_block().await?;
    }
    let height_before = genesis_node.get_canonical_chain_height().await;
    assert_eq!(
        height_before,
        expiry_height - 1,
        "must be exactly one block before the expiry epoch boundary"
    );

    let genesis_signer = genesis_config.signer();
    let chain_id = genesis_config.consensus_config().chain_id;
    let proof_anchor = genesis_node.get_anchor().await?;
    let geometry = genesis_node.node_ctx.config.data_tree_geometry();
    let chunk_size = usize::try_from(genesis_config.consensus_config().chunk_size)?;
    for tx in &txs {
        let data: Vec<u8> = tx
            .data
            .clone()
            .expect("posted tx must carry data bytes")
            .into();
        let proof = generate_ingress_proof(
            &genesis_signer,
            tx.header.id,
            tx.header.data_tree_root,
            tx.header.data_size,
            0,
            geometry.chunk_count(tx.header.data_size)?,
            data.chunks(chunk_size).map(Ok),
            chain_id,
            proof_anchor,
        )?;
        genesis_node.node_ctx.db.update_cache_eyre(|rw_tx| {
            store_external_ingress_proof_checked(
                rw_tx,
                &proof,
                genesis_signer.address(),
                &geometry,
                Some(u64::MAX),
                0,
                0,
                |_| Ok(Some(0)),
            )?;
            Ok(())
        })?;
    }

    let expiry_block = genesis_node.mine_block().await?;
    assert_eq!(
        expiry_block.height, expiry_height,
        "mined block must be the expiry epoch block"
    );

    // Core §4b invariant: no tx is both promoted and perm-fee-refunded, and
    // Pipeline A's drop list matches Pipeline B's refund list exactly.
    let publish_ids: BTreeSet<_> = expiry_block
        .get_data_ledger_tx_ids()
        .unwrap()
        .get(&DataLedger::Publish)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .collect();

    let evm_block = genesis_node
        .wait_for_evm_block(expiry_block.evm_block_hash, seconds_to_wait)
        .await?;
    let user_addr = user_signer.address().to_alloy_address();
    let refunded_tx_ids: BTreeSet<H256> = evm_block
        .body
        .transactions
        .into_iter()
        .filter(|tx| tx.input().len() >= 4)
        .filter_map(|tx| {
            let shadow_tx = ShadowTransaction::decode(&mut tx.input().as_ref()).ok()?;
            let packet = shadow_tx.as_v1()?;
            match packet {
                TransactionPacket::PermFeeRefund(refund) if refund.target == user_addr => {
                    Some(H256(refund.irys_ref.into()))
                }
                _ => None,
            }
        })
        .collect();

    info!(
        refund_count = refunded_tx_ids.len(),
        publish_count = publish_ids.len(),
        "expiry block produced without panic"
    );

    assert!(
        !refunded_tx_ids.is_empty(),
        "at least one expired tx must be perm-fee-refunded (else the test is vacuous)"
    );

    let expiry_parent_snapshot = genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .get_epoch_snapshot(&expiry_block.previous_block_hash)
        .expect("epoch snapshot for the expiry block's parent");
    let expiry_parent_block = genesis_node.get_block_by_height(expiry_height - 1).await?;
    assert_eq!(
        expiry_parent_block.block_hash, expiry_block.previous_block_hash,
        "parent header must be the expiry block's parent"
    );
    let expiry_cascade_active = genesis_node
        .node_ctx
        .config
        .consensus
        .hardforks
        .cascade_for_block(expiry_parent_block.timestamp_secs());
    let expiry_expired_set = irys_actors::block_producer::ledger_expiry::expired_submit_tx_ids(
        &expiry_parent_snapshot,
        &expiry_parent_block,
        expiry_height,
        &genesis_node.node_ctx.config,
        expiry_cascade_active,
        genesis_node
            .node_ctx
            .block_producer_inner
            .block_index
            .clone(),
        &genesis_node.node_ctx.block_tree_guard,
        &genesis_node.node_ctx.mempool_guard,
        &genesis_node.node_ctx.db,
    )
    .await?;
    assert!(
        !expiry_expired_set.is_empty(),
        "the genesis Submit slot must have expired at this epoch"
    );
    for expired_tx_id in &expiry_expired_set {
        assert!(
            !publish_ids.contains(expired_tx_id),
            "expired Submit tx {expired_tx_id} must NOT be promoted (NC-0042 §4b)"
        );
    }
    assert_eq!(
        refunded_tx_ids, expiry_expired_set,
        "refunded tx-id set must equal the expired set exactly — \
         Pipeline A's drop list and Pipeline B's refund list must not diverge (NC-0042 §4b)"
    );

    // Peer must converge on the same canonical expiry block.
    peer_node
        .wait_until_height(expiry_height, seconds_to_wait)
        .await?;
    let peer_block = peer_node.get_block_by_height(expiry_height).await?;
    assert_eq!(
        peer_block.block_hash, expiry_block.block_hash,
        "peer must converge on the same block at the expiry height"
    );

    // --- 4. §4c: Pick a target tx and confirm it is genuinely expired at the NEXT
    //         (cross-block) height we'll produce the evil block at. ---
    let evil_height = expiry_height + 1; // E+1: cross-block, not the epoch block
    let evil_parent_block = genesis_node.get_block_by_height(expiry_height).await?;
    let tip_hash = evil_parent_block.block_hash;
    let tip_snapshot = genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .get_epoch_snapshot(&tip_hash)
        .expect("epoch snapshot for the current tip");
    let evil_cascade_active = genesis_node
        .node_ctx
        .config
        .consensus
        .hardforks
        .cascade_for_block(evil_parent_block.timestamp_secs());
    let expired_set = irys_actors::block_producer::ledger_expiry::expired_submit_tx_ids(
        &tip_snapshot,
        &evil_parent_block,
        evil_height,
        &genesis_node.node_ctx.config,
        evil_cascade_active,
        genesis_node
            .node_ctx
            .block_producer_inner
            .block_index
            .clone(),
        &genesis_node.node_ctx.block_tree_guard,
        &genesis_node.node_ctx.mempool_guard,
        &genesis_node.node_ctx.db,
    )
    .await?;

    // Differential check: per-candidate predicate must agree EXACTLY with the walk oracle.
    let mut per_candidate_expired = Vec::new();
    for tx in &txs {
        let per_candidate = irys_actors::block_producer::ledger_expiry::is_submit_storage_expired(
            tx.header.id,
            evil_height,
            &tip_snapshot,
            &evil_parent_block,
            &genesis_node.node_ctx.config,
            evil_cascade_active,
            &genesis_node.node_ctx.block_producer_inner.block_index,
            &genesis_node.node_ctx.block_tree_guard,
            &genesis_node.node_ctx.mempool_guard,
            &genesis_node.node_ctx.db,
        )
        .await?;
        assert_eq!(
            per_candidate,
            expired_set.contains(&tx.header.id),
            "is_submit_storage_expired must agree exactly with the expired_submit_tx_ids \
             walk oracle for tx {} (both are exact offset comparisons — NC-0042 §4b/R2)",
            tx.header.id,
        );
        if per_candidate {
            per_candidate_expired.push(tx);
        }
    }

    let target = per_candidate_expired
        .first()
        .copied()
        .expect("at least one posted tx must be expired by the per-candidate (§4c) verdict");
    let expired_tx = target.header.clone();

    // --- 5. Build a valid ingress proof for the expired tx so the evil block fails
    //         ONLY on the §4c expiry rule. ---
    let proof_anchor = genesis_node.get_anchor().await?;
    let target_data = target.data.clone().expect(
        "posted tx payload must be retained to build the ingress proof (fixture invariant)",
    );
    let chunks: Vec<Vec<u8>> = vec![target_data.into()];
    let proof = generate_ingress_proof(
        &genesis_signer,
        expired_tx.id,
        expired_tx.data_tree_root,
        expired_tx.data_size,
        0,
        genesis_config
            .consensus_config()
            .data_tree_geometry()?
            .chunk_count(expired_tx.data_size)?,
        chunks.iter().map(|c| Ok(c.as_slice())),
        genesis_config.consensus_config().chain_id,
        proof_anchor,
    )?;

    // --- 6. Evil producer builds a block at E+1 that promotes the expired tx ---
    let evil_strategy = EvilPublishStrategy {
        publish_tx: expired_tx.clone(),
        proofs: IngressProofsList(vec![vec![proof.to_block_proof()]]),
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
        block_tree_guard: genesis_node.node_ctx.block_tree_guard.clone(),
    };
    let (block, _adj, _payload) = evil_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .expect("evil block should be produced (the guard fires at validation, not production)");

    assert_eq!(block.header().height, evil_height, "evil block at E+1");
    assert!(
        block.header().data_ledgers[DataLedger::Publish]
            .tx_ids
            .contains(&expired_tx.id),
        "evil block must promote the expired tx"
    );

    // --- 7. Both nodes must reject it with ShadowTransactionInvalid (§4c) ---
    let genesis_outcome =
        send_block_and_read_state(&genesis_node.node_ctx, block.clone(), false).await?;
    assert_validation_error(
        genesis_outcome,
        is_nc_0042_expiry_rejection,
        "Genesis must reject a block promoting an already-expired Submit tx (NC-0042 §4c)",
    );

    let peer_outcome = send_block_and_read_state(&peer_node.node_ctx, block.clone(), false).await?;
    assert_validation_error(
        peer_outcome,
        is_nc_0042_expiry_rejection,
        "Peer must reject a block promoting an already-expired Submit tx (NC-0042 §4c)",
    );

    // Neither node should have committed the evil block to the EVM layer.
    genesis_node
        .assert_evm_block_absent(block.header().evm_block_hash, 2)
        .await?;
    peer_node
        .assert_evm_block_absent(block.header().evm_block_hash, 2)
        .await?;

    peer_node.stop().await;
    genesis_node.stop().await;
    Ok(())
}
