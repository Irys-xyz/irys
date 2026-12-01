use crate::utils::{
    AddTxError, BlockValidationOutcome, InjectCommitmentsStrategy, IrysNodeTest, solution_context,
};
use irys_actors::mempool_service::TxIngressError;
use irys_actors::{
    ProductionStrategy,
    block_discovery::{BlockDiscoveryError, BlockDiscoveryFacade as _},
    block_producer::BlockProdStrategy as _,
};
use irys_testing_utils::initialize_tracing;
use irys_types::{CommitmentTransaction, DataLedger, NodeConfig, irys::IrysSigner};
use std::sync::Arc;

/// Commitments must be validated against `commitment_anchor_expiry_depth` (the
/// longer commitment window), while data txs stay gated by the shorter
/// `tx_anchor_expiry_depth`. `NodeConfig::testing()` sets tx depth = 20 and
/// commitment depth = 100, so an anchor ~26 blocks deep is too old for a data
/// tx but still valid for a commitment across ingress, block-production
/// selection, `mine_block_and_wait_for_validation()`, and real `mine_block()`.
#[test_log::test(tokio::test)]
async fn commitment_in_window_anchor_lifecycle() -> eyre::Result<()> {
    initialize_tracing();
    let mut config = NodeConfig::testing(); // tx depth 20, commitment depth 100, block_migration_depth 6, block_tree_depth 50
    let signer1 = IrysSigner::random_signer(&config.consensus_config());
    let signer2 = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&signer1, &signer2]);
    let node = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("N", 10)
        .await;

    // Capture an old anchor (height 1), then mine past the tx window (20) but
    // stay well within the commitment window (100).
    let old_anchor = node.mine_block().await?.block_hash;
    node.mine_blocks(25).await?;

    // 1. Data tx anchored at the same old block: rejected (too old for the shorter tx window).
    let price_info = node.get_data_price(DataLedger::Publish, 32).await?;
    let data_tx = signer1.create_publish_transaction(
        vec![7_u8; 32],
        old_anchor,
        price_info.perm_fee.into(),
        price_info.term_fee.into(),
    )?;
    let data_tx = signer1.sign_transaction(data_tx)?;

    let result = node.ingest_data_tx(data_tx.header).await;
    match result {
        Err(AddTxError::TxIngress(err)) => {
            assert!(
                matches!(err, TxIngressError::InvalidAnchor(_)),
                "expected InvalidAnchor, got {err:?}"
            );
        }
        other => panic!("expected data tx to be rejected with InvalidAnchor, got {other:?}"),
    }

    // 2. Commitment (stake) with signer1: accepted into mempool, selected by tx_selector,
    //    and validated via mine_block_and_wait_for_validation().
    let consensus = &node.node_ctx.config.consensus;
    let mut stake_tx1 = CommitmentTransaction::new_stake(consensus, old_anchor);
    signer1.sign_commitment(&mut stake_tx1)?;
    node.ingest_commitment_tx(stake_tx1.clone())
        .await
        .expect("commitment with old-but-in-window anchor should be accepted");

    let canonical_tip = node.get_canonical_chain().last().unwrap().block_hash();
    let selected = node.get_best_mempool_tx(canonical_tip).await?;
    assert!(
        selected
            .commitment_tx
            .iter()
            .any(|tx| tx.id() == stake_tx1.id()),
        "commitment with in-window (commitment-window) anchor must be selected for inclusion"
    );

    let (header, _payload, _txs, outcome) = node.mine_block_and_wait_for_validation().await?;
    assert!(
        matches!(outcome, BlockValidationOutcome::StoredOnNode(_)),
        "block with in-window commitment anchor must validate: {outcome:?}"
    );
    assert!(
        header.commitment_tx_ids().contains(&stake_tx1.id()),
        "the produced block must include the in-window commitment"
    );

    // 3. E2E real mine_block() path with signer2 (anchor age ~26, still > 20 and < 100).
    let mut stake_tx2 = CommitmentTransaction::new_stake(consensus, old_anchor);
    signer2.sign_commitment(&mut stake_tx2)?;
    node.ingest_commitment_tx(stake_tx2.clone())
        .await
        .expect("commitment with old-but-in-window anchor should be accepted");

    let height_before = node.get_canonical_chain_height().await;
    node.mine_block().await?;
    let height_after = node.get_canonical_chain_height().await;
    assert_eq!(
        height_after,
        height_before + 1,
        "the node must accept and canonicalize its own produced block"
    );

    let produced_block = node.get_block_by_height(height_after).await?;
    assert!(
        produced_block.commitment_tx_ids().contains(&stake_tx2.id()),
        "the produced, validated block must include the in-window commitment"
    );

    node.stop().await;
    Ok(())
}

/// Combines mempool-pruning survival past the data-tx window and block-level
/// validation when the in-window anchor sits BELOW the reorg floor (`block_tree_depth`),
/// forcing resolution from the finalized block index.
///
/// Config: `tx_anchor_expiry_depth = 4`, `block_migration_depth = 1`,
/// `block_tree_depth = 8`, default `commitment_anchor_expiry_depth = 100`.
/// Effective data expiry = 4+1+5 = 10; effective commitment expiry = 100+1+5 = 106.
#[test_log::test(tokio::test)]
async fn commitment_survives_pruning_and_below_reorg_floor_validates() -> eyre::Result<()> {
    initialize_tracing();
    let mut config = NodeConfig::testing();
    {
        let c = config.consensus.get_mut();
        c.mempool.tx_anchor_expiry_depth = 4;
        c.block_tree_depth = 8;
        c.block_migration_depth = 1;
    }
    let signer1 = IrysSigner::random_signer(&config.consensus_config());
    let signer2 = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&signer1, &signer2]);
    let node = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("N", 10)
        .await;

    // 1. Capture old_anchor (height 1) and ingest stake_tx1 for pruning survival check.
    let old_anchor = node.mine_block().await?.block_hash;
    let consensus = &node.node_ctx.config.consensus;
    let mut stake_tx1 = CommitmentTransaction::new_stake(consensus, old_anchor);
    signer1.sign_commitment(&mut stake_tx1)?;
    node.ingest_commitment_tx(stake_tx1.clone())
        .await
        .expect("commitment with old-but-in-window anchor should be accepted");

    // 2. Mine 9 blocks (tip = 10): old_anchor is 9 deep, past tx_anchor_expiry_depth (4)
    //    and below the reorg floor (block_tree_depth 8), resolved via block index.
    node.mine_blocks(9).await?;

    // 3. Ingest stake_tx2 anchored at old_anchor and validate via block production (height 11).
    let mut stake_tx2 = CommitmentTransaction::new_stake(consensus, old_anchor);
    signer2.sign_commitment(&mut stake_tx2)?;
    node.ingest_commitment_tx(stake_tx2.clone())
        .await
        .expect("commitment with old-but-in-window anchor should be accepted by the mempool");

    let (header, _payload, _txs, outcome) = node.mine_block_and_wait_for_validation().await?;
    assert!(
        matches!(outcome, BlockValidationOutcome::StoredOnNode(_)),
        "block with below-reorg-floor in-window commitment anchor must validate: {outcome:?}"
    );
    assert!(
        header.commitment_tx_ids().contains(&stake_tx2.id()),
        "the produced block must include the in-window commitment"
    );

    // 4. Mine 2 more blocks (tip = 13: 12 blocks after old_anchor, past effective data expiry
    //    4+1+5=10 and within 100+1+5=106) and verify stake_tx1 survived pruning.
    node.mine_blocks(2).await?;
    node.wait_for_mempool_commitment_txs(vec![stake_tx1.id()], 10)
        .await
        .expect("commitment must survive pruning within its longer window");

    node.stop().await;
    Ok(())
}

/// Block-level prevalidation must REJECT a commitment whose anchor is older than
/// `commitment_anchor_expiry_depth` (100). The mempool/selector would never
/// surface such a commitment, so an evil producer force-includes it; the block
/// must be rejected by `block_discovery` with `InvalidAnchor`.
#[test_log::test(tokio::test)]
async fn commitment_out_of_window_anchor_rejected() -> eyre::Result<()> {
    initialize_tracing();
    // Shrink the commitment window so we only need a handful of blocks to age an
    // anchor past it (mining a full 100-deep window would be prohibitively slow).
    // Must stay >= block_migration_depth (Config::validate).
    let commitment_depth: u16 = 8;
    let mut config = NodeConfig::testing();
    config
        .consensus
        .get_mut()
        .mempool
        .commitment_anchor_expiry_depth = commitment_depth;
    let signer = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&signer]);
    let node = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("N", 10)
        .await;

    // Capture an old anchor (height 1), then mine past the (shrunk) commitment
    // window so the anchor is out of window. At tip ~12 the anchor is ~11 deep >
    // commitment_anchor_expiry_depth (8).
    let old_anchor = node.mine_block().await?.block_hash;
    node.mine_blocks(commitment_depth as usize + 3).await?;

    // A stake anchored at the (now out-of-window) old block. Signed but never
    // ingested — the mempool would reject it; the evil producer injects it.
    let consensus = &node.node_ctx.config.consensus;
    let mut stake_tx = CommitmentTransaction::new_stake(consensus, old_anchor);
    signer.sign_commitment(&mut stake_tx)?;

    let strategy = InjectCommitmentsStrategy {
        txs: vec![stake_tx.clone()],
        prod: ProductionStrategy {
            inner: node.node_ctx.block_producer_inner.clone(),
        },
    };

    node.gossip_disable();
    let (block, _stats, _payload) = strategy
        .fully_produce_new_block_without_gossip(&solution_context(&node.node_ctx).await?)
        .await?
        .expect("block produced");
    node.gossip_enable();

    let result = strategy
        .inner()
        .block_discovery
        .handle_block(Arc::clone(&block), false)
        .await;

    assert!(
        matches!(
            &result,
            Err(BlockDiscoveryError::InvalidAnchor { anchor, .. }) if *anchor == old_anchor
        ),
        "commitment anchored past the commitment window must be rejected as InvalidAnchor, got {result:?}"
    );

    node.stop().await;
    Ok(())
}
