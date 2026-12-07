//! Comprehensive tests for block producer rebuild logic and solution validation.
//!
//! This module tests various scenarios where the block producer must decide whether to:
//! - Continue building with the current solution
//! - Rebuild the block with a new parent but same solution
//! - Discard the solution entirely due to invalidity
//!
//! Test scenarios covered:
//! 1. Valid solution reuse - parent changes but solution remains valid
//! 2. VDF too old - solution's VDF step is not greater than parent's VDF step
//! 3. Below difficulty - solution hash does not clear the parent's difficulty (producer + rebuild guard)
//! 4. Wrong hash order - solution hash order does not match Delta at the block timestamp

use irys_actors::{
    BlockProdStrategy, BlockProducerInner, InvalidReason, ParentCheckResult, ProductionStrategy,
    async_trait,
};
use irys_types::{
    H256, NodeConfig, U256, UnixTimestamp,
    block_production::SolutionContext,
    compute_solution_hash,
    hardfork_config::{Activation, Delta},
    u256_from_le_bytes,
};
use std::sync::Arc;
use tokio::sync::{Mutex, oneshot};
use tracing::info;

use crate::utils::{IrysNodeTest, solution_context};

/// Strategy that can pause and resume block production for testing.
struct TrackingStrategy {
    prod: ProductionStrategy,
    /// Signal when block production starts
    pause_signal: Mutex<Option<oneshot::Sender<()>>>,
    /// Signal to resume block production
    resume_signal: Mutex<Option<oneshot::Receiver<()>>>,
}

#[async_trait::async_trait]
impl BlockProdStrategy for TrackingStrategy {
    fn inner(&self) -> &BlockProducerInner {
        &self.prod.inner
    }

    async fn fully_produce_new_block(
        &self,
        solution: SolutionContext,
    ) -> Result<
        Option<(Arc<irys_types::SealedBlock>, reth::payload::EthBuiltPayload)>,
        irys_actors::BlockProductionError,
    > {
        // Signal that we're starting and wait for resume
        if let Some(pause_tx) = self.pause_signal.lock().await.take() {
            let _ = pause_tx.send(());
        }

        if let Some(resume_rx) = self.resume_signal.lock().await.take() {
            let _ = resume_rx.await;
        }

        // Continue with normal production - this will check validity
        let result = self.prod.fully_produce_new_block(solution).await?;

        Ok(result)
    }
}

/// Tests both parent-change outcomes in a two-node setup:
/// - Phase A: When a parent block changes during production, but the solution
///   still meets all requirements (VDF step and difficulty), the block producer
///   rebuilds on the new parent using the same solution.
/// - Phase B: When the parent chain advances and the solution's VDF step is no
///   longer greater than the parent's VDF step, the solution is discarded (`None`).
#[test_log::test(tokio::test)]
async fn heavy_solution_reused_or_discarded_on_parent_change() -> eyre::Result<()> {
    info!("Starting test: solution reused or discarded on parent change");

    // Setup
    let mut config = NodeConfig::testing();
    config.consensus.get_mut().chunk_size = 32;
    config.consensus.get_mut().epoch.num_blocks_in_epoch = 4;

    let peer_signer = config.new_random_signer();
    config.fund_genesis_accounts(vec![&peer_signer]);

    // Start nodes
    let node1 = IrysNodeTest::new_genesis(config.clone()).start().await;
    let node2 = node1.testing_peer_with_assignments(&peer_signer).await?;

    // Mine initial blocks
    for _ in 0..2 {
        let block = node1.mine_block().await?;
        node1.wait_for_block_at_height(block.height, 10).await?;
        node2.wait_for_block_at_height(block.height, 10).await?;
    }

    // === Phase A: Valid solution reused when parent changes ===
    // Mine ONE block on node2 WITHOUT gossip. This block will later cause
    // a parent change on node1 when gossiped, after production is paused.
    let (node2_block, _eth_payload, _txs) = node2.mine_block_without_gossip().await?;
    let node2_block_vdf = node2_block.vdf_limiter_info.global_step_number;
    info!(
        "Node2 mined block at height {} with VDF step {} (not yet gossiped)",
        node2_block.height, node2_block_vdf
    );

    // Generate solution on node1, retrying until its VDF step is strictly
    // greater than node2's block VDF step. This guarantees the solution
    // remains valid when node2's block becomes the new parent.
    let mut solution = solution_context(&node1.node_ctx).await?;
    let mut retry_count = 0;
    while solution.vdf_step <= node2_block_vdf {
        retry_count += 1;
        assert!(
            retry_count < 30,
            "Failed to generate solution with VDF step > {} after {} attempts",
            node2_block_vdf,
            retry_count
        );
        info!(
            "Solution VDF {} not > node2 block VDF {}, advancing VDF (attempt {})...",
            solution.vdf_step, node2_block_vdf, retry_count
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        solution = solution_context(&node1.node_ctx).await?;
    }
    let original_solution_hash = solution.solution_hash;
    let original_vdf_step = solution.vdf_step;

    info!(
        "Generated solution - hash: {}, VDF step: {} (> node2 block VDF {})",
        original_solution_hash, original_vdf_step, node2_block_vdf
    );

    let (pause_tx, pause_rx) = oneshot::channel();
    let (resume_tx, resume_rx) = oneshot::channel();

    let tracking_strategy = Arc::new(TrackingStrategy {
        prod: ProductionStrategy {
            inner: node1.node_ctx.block_producer_inner.clone(),
        },
        pause_signal: Mutex::new(Some(pause_tx)),
        resume_signal: Mutex::new(Some(resume_rx)),
    });

    // Start block production on node1 (will pause)
    let strategy_clone = tracking_strategy.clone();
    let sol_clone = solution.clone();
    let handle =
        tokio::spawn(async move { strategy_clone.fully_produce_new_block(sol_clone).await });

    pause_rx.await?;
    info!("Node1 paused, gossiping node2's block to trigger parent change");

    // Gossip node2's block to node1 to trigger a parent change.
    node2.gossip_block_to_peers(&node2_block)?;
    node1
        .wait_for_block_at_height(node2_block.height, 10)
        .await?;

    // Resume node1's block production
    info!("Resuming node1 block production");
    resume_tx.send(()).unwrap();

    let result = handle.await??;
    let (block, _eth_payload) = result.expect("Block should be produced successfully");

    // Verify the block was built on node2's block (parent changed)
    assert_eq!(
        block.header().previous_block_hash,
        node2_block.block_hash,
        "Block should be built on the new parent"
    );

    // Verify same solution hash was used
    assert_eq!(
        block.header().solution_hash,
        original_solution_hash,
        "Same solution hash should be reused after parent change"
    );

    info!("SUCCESS: Solution was reused when parent changed but remained valid");
    info!("Original solution hash: {}", original_solution_hash);
    info!("Block built on new parent: {}", node2_block.block_hash);
    info!("Final block height: {}", block.header().height);

    // Ensure both nodes sync to the newly produced block before Phase B.
    node1
        .wait_for_block_at_height(block.header().height, 10)
        .await?;
    node2
        .wait_for_block_at_height(block.header().height, 10)
        .await?;

    // === Phase B: Solution discarded when VDF becomes too old ===
    let (pause_tx2, pause_rx2) = oneshot::channel();
    let (resume_tx2, resume_rx2) = oneshot::channel();

    let tracking_strategy2 = Arc::new(TrackingStrategy {
        prod: ProductionStrategy {
            inner: node1.node_ctx.block_producer_inner.clone(),
        },
        pause_signal: Mutex::new(Some(pause_tx2)),
        resume_signal: Mutex::new(Some(resume_rx2)),
    });

    let solution2 = solution_context(&node1.node_ctx).await?;
    let original_vdf2 = solution2.vdf_step;

    let strategy_clone2 = tracking_strategy2.clone();
    let sol_clone2 = solution2.clone();
    let handle2 =
        tokio::spawn(async move { strategy_clone2.fully_produce_new_block(sol_clone2).await });

    pause_rx2.await?;

    // Mine blocks until solution becomes invalid (solution2.vdf_step <= parent.vdf_step)
    let initial_block = node2.mine_block().await?;
    node2
        .wait_for_block_at_height(initial_block.height, 10)
        .await?;
    let mut node2_latest_vdf = initial_block.vdf_limiter_info.global_step_number;
    let mut block_count = 1;

    while node2_latest_vdf < solution2.vdf_step {
        let block = node2.mine_block().await?;
        node2_latest_vdf = block.vdf_limiter_info.global_step_number;
        block_count += 1;

        info!(
            "Node2 mined block {} - VDF: {} (need >= {} to invalidate solution)",
            block_count, node2_latest_vdf, solution2.vdf_step
        );

        node2.wait_for_block_at_height(block.height, 10).await?;

        if block_count >= 50 {
            panic!(
                "Mining took too many blocks ({}), test may have issue",
                block_count
            );
        }
    }

    assert!(
        node2_latest_vdf >= solution2.vdf_step,
        "Should have mined until VDF {} >= solution VDF {}",
        node2_latest_vdf,
        solution2.vdf_step
    );
    info!(
        "Successfully mined {} blocks to invalidate solution (VDF {} >= solution VDF {})",
        block_count, node2_latest_vdf, solution2.vdf_step
    );

    // Wait for node1 to receive all of node2's blocks via gossip before resuming,
    // so node1 sees the advanced chain state and correctly rejects the stale solution
    let node2_height = node2.get_canonical_chain_height().await;
    node1.wait_for_block_at_height(node2_height, 10).await?;

    resume_tx2.send(()).unwrap();

    let result2 = handle2.await;
    let production_result = result2??;

    // Should be None because VDF is too old
    assert!(
        production_result.is_none(),
        "Expected None when VDF too old. Original VDF: {}, but chain advanced significantly",
        original_vdf2
    );

    // Cleanup
    node1.stop().await;
    node2.stop().await;
    Ok(())
}

/// Consolidates single-node solution discard & rebuild-guard checks:
/// 1. Solutions below the parent's difficulty are discarded (`Ok(None)`).
/// 2. Parent-change rebuild guard returns `SolutionInvalid { BelowDifficulty }` for a higher-difficulty new parent.
/// 3. Solutions hashed in the wrong Delta hash order are discarded (`Ok(None)`).
#[test_log::test(tokio::test)]
async fn solution_discarded_below_difficulty_or_wrong_hash_order() -> eyre::Result<()> {
    // Delta is active from genesis, so every block needs the seed-first order.
    let delta = Delta {
        activation_timestamp: UnixTimestamp::from_secs(1),
        initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
        capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
        ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
        token_price_safe_range: Delta::default_token_price_safe_range(),
        ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
    };
    let config = NodeConfig::testing().with_consensus(|consensus| {
        consensus.chunk_size = 32;
        consensus.epoch.num_blocks_in_epoch = 4;
        consensus.hardforks.delta = Some(delta);
    });
    let node = IrysNodeTest::new_genesis(config).start().await;

    // Mine 2 blocks so the tip has a real parent (height 2 on parent height 1).
    for _ in 0..2 {
        let block = node.mine_block().await?;
        node.wait_for_block_at_height(block.height, 10).await?;
    }

    let strategy = ProductionStrategy {
        inner: node.node_ctx.block_producer_inner.clone(),
    };

    // === Case A: Solution below parent difficulty is discarded ===
    {
        let prev_block = {
            let read = node.node_ctx.block_tree_guard.read();
            let parent_hash = read.get_max_cumulative_difficulty_block().1;
            read.get_block(&parent_hash)
                .cloned()
                .expect("parent block present in block tree")
        };
        assert!(
            prev_block.diff > U256::zero(),
            "test premise requires a non-zero parent difficulty"
        );

        let mut solution = solution_context(&node.node_ctx).await?;
        let mut attempts = 0;
        while solution.vdf_step <= prev_block.vdf_limiter_info.global_step_number {
            attempts += 1;
            assert!(
                attempts < 30,
                "VDF did not advance past parent step {} after {} attempts",
                prev_block.vdf_limiter_info.global_step_number,
                attempts
            );
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            solution = solution_context(&node.node_ctx).await?;
        }

        let below_difficulty = prev_block.diff - U256::one();
        solution.solution_hash = H256(below_difficulty.to_le_bytes());

        let result = strategy.fully_produce_new_block(solution).await?;
        assert!(
            result.is_none(),
            "a sub-difficulty solution must be discarded (Ok(None)), not built"
        );
    }

    // === Case B: Rebuild guard rejects a solution below the new parent's difficulty ===
    {
        let tip = {
            let read = node.node_ctx.block_tree_guard.read();
            let tip_hash = read.get_max_cumulative_difficulty_block().1;
            read.get_block(&tip_hash)
                .cloned()
                .expect("tip block present in block tree")
        };
        assert!(tip.diff > U256::one(), "test premise requires tip diff > 1");

        let mut solution = solution_context(&node.node_ctx).await?;
        solution.vdf_step = tip.vdf_limiter_info.global_step_number + 1;
        solution.solution_hash = H256((tip.diff - U256::one()).to_le_bytes());

        let result = strategy
            .check_parent_and_solution_validity(&tip.previous_block_hash, &solution)
            .await;

        assert!(
            matches!(
                result,
                ParentCheckResult::SolutionInvalid {
                    reason: InvalidReason::BelowDifficulty { .. },
                    ..
                }
            ),
            "expected SolutionInvalid::BelowDifficulty for a higher-difficulty new parent, got {:?}",
            result
        );
    }

    // === Case C: Solution hashed in the wrong Delta order is discarded ===
    {
        let parent_diff = {
            let read = node.node_ctx.block_tree_guard.read();
            let parent_hash = read.get_max_cumulative_difficulty_block().1;
            read.get_block(&parent_hash)
                .expect("parent block present in block tree")
                .diff
        };

        // The difficulty gate runs first. Find a solution whose chunk-first hash
        // also clears the parent difficulty, so only the order check can drop it.
        let mut solution = solution_context(&node.node_ctx).await?;
        assert_eq!(
            solution.solution_hash,
            compute_solution_hash(
                &solution.chunk,
                solution.chunk_offset,
                &solution.seed.0,
                Activation::Active(delta),
            ),
            "the test helper must mine in the Delta order"
        );
        let mut found = false;
        for attempt in 0..10_000_u64 {
            solution.chunk[0..8].copy_from_slice(&attempt.to_le_bytes());
            let chunk_first_hash = compute_solution_hash(
                &solution.chunk,
                solution.chunk_offset,
                &solution.seed.0,
                Activation::Inactive,
            );
            if u256_from_le_bytes(&chunk_first_hash.0) >= parent_diff {
                solution.solution_hash = chunk_first_hash;
                found = true;
                break;
            }
        }
        assert!(
            found,
            "no chunk-first hash cleared the difficulty within 10_000 attempts"
        );

        let result = strategy.fully_produce_new_block(solution).await?;
        assert!(
            result.is_none(),
            "a solution hashed in the wrong order must be discarded (Ok(None)), not built"
        );
    }

    node.stop().await;
    Ok(())
}
