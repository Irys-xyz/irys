use crate::utils::{AddTxError, IrysNodeTest, TimeMode};
use irys_actors::mempool_service::TxIngressError;
use irys_chain::IrysNodeCtx;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    BlockHash, ConsensusConfig, ConsensusOptions, DataTransaction, IrysBlockHeader,
    IrysTransactionId, NodeConfig, NodeMode, SyncMode, irys::IrysSigner,
};
use std::collections::HashMap;
use tracing::{debug, warn};

/// This test verifies that VDF reset seeds work correctly. Reset seeds prevent miners
/// from precomputing VDF steps too far ahead by periodically changing the seed value.
///
/// The test:
/// 1. Mines blocks until we observe at least 3 VDF reset events
/// 2. For each reset, verifies that:
///    - next_seed = previous block's hash
///    - seed = previous block's next_seed
/// 3. Verifies non-reset blocks maintain seed continuity
/// 4. Spins up a peer node to verify reset seeds propagate correctly during sync
#[test_log::test(tokio::test)]
async fn spiky_slow_heavy_reset_seeds_should_be_correctly_applied_by_the_miner_and_verified_by_the_peer()
-> eyre::Result<()> {
    // pin Real: multi-node VDF-reset timing; pin Real.
    // SAFETY: test code; env var set before other threads spawn.
    unsafe { std::env::set_var("RUST_LOG", "debug") };
    initialize_tracing();
    let max_seconds = 120;
    // A scaled reset window. The confirmation gate fails closed (it only ever gates on the
    // confirmed chain step), so the VDF may run at most one window ahead of the confirmed tip;
    // `reset_frequency` must therefore comfortably exceed a block's worth of run-ahead plus the
    // confirmation lag. A tiny window (e.g. 48, where steps-per-block approaches the window)
    // would wedge honest mining, whereas 240 keeps honest mining smooth while running faster.
    let reset_frequency = 240; // Reset every 240 VDF steps
    let min_resets_required = 3; // Need at least 3 resets to verify seed rotation behavior
    let block_migration_depth = 1;

    // Setting up parameters explicitly to check that the reset seed is applied correctly
    let mut consensus_config = ConsensusConfig::testing();
    consensus_config.vdf.reset_frequency = reset_frequency;
    consensus_config.block_migration_depth = block_migration_depth;
    consensus_config.block_tree_depth = 200;

    // setup trusted peers connection data and configs for genesis and nodes
    let mut testing_config_genesis = NodeConfig::testing();
    testing_config_genesis.consensus = ConsensusOptions::Custom(consensus_config);

    let account1 = testing_config_genesis.signer();

    let ctx_genesis_node = IrysNodeTest::new_genesis(testing_config_genesis.clone())
        .with_time_mode(TimeMode::Real)
        .start_and_wait_for_packing("GENESIS", max_seconds)
        .await;

    // Generate a test transaction to include in blocks
    generate_test_transaction_and_add_to_block(&ctx_genesis_node, &account1).await;

    // Mine blocks until we observe enough VDF resets AND have enough total blocks
    // to confirm resets aren't happening too frequently (at least 2x blocks per reset).
    //
    // NOTE: `blocks` inside the closure includes genesis (heights 0..=N), so
    // `blocks.len() == total_blocks_mined + 1`. We use `saturating_sub(1)` to
    // compare against `total_blocks_mined` consistently with the post-loop assertion.
    let reset_frequency_u64 = reset_frequency as u64;
    let total_blocks_mined = ctx_genesis_node
        .mine_until_condition(
            |blocks| {
                let num_resets = blocks
                    .iter()
                    .filter(|block| {
                        block
                            .vdf_limiter_info
                            .reset_step(reset_frequency_u64)
                            .is_some()
                    })
                    .count();
                num_resets >= min_resets_required
                    && blocks.len().saturating_sub(1) >= num_resets * 2
            },
            1,   // blocks_per_batch
            100, // max_blocks
            max_seconds,
        )
        .await?;

    let genesis_node_blocks = ctx_genesis_node
        .get_blocks(0, total_blocks_mined as u64)
        .await?;

    // Find and verify blocks that contain VDF resets
    let blocks_with_resets = ctx_genesis_node
        .get_blocks_with_vdf_resets(0, total_blocks_mined as u64)
        .await?;

    verify_reset_seeds(&blocks_with_resets, &genesis_node_blocks);

    // Verify that resets don't happen too frequently
    let num_resets = blocks_with_resets.len();

    assert!(
        num_resets >= min_resets_required,
        "Expected at least {} resets, but found {}",
        min_resets_required,
        num_resets
    );

    // The stop condition uses the same `total_blocks_mined` semantics (genesis-exclusive),
    // so this should always hold. Assert defensively in case the stop logic is changed.
    assert!(
        total_blocks_mined >= num_resets * 2,
        "Too many reset blocks: {} resets out of {} blocks mined. Expected at least twice as many blocks as resets.",
        num_resets,
        total_blocks_mined
    );

    // Verify seed continuity across all blocks
    verify_seed_continuity(&genesis_node_blocks, reset_frequency as u64);

    warn!("Reset seed verification completed, starting peer node to verify that syncing works");

    let mut ctx_peer1_node = ctx_genesis_node.testing_peer();
    // Setting up mode to full validation sync to check that the reset seed is applied correctly
    //  and all blocks are validated successfully
    ctx_peer1_node.node_mode = NodeMode::Miner;
    ctx_peer1_node.consensus.get_mut().expected_genesis_hash =
        Some(ctx_genesis_node.node_ctx.genesis_hash);
    ctx_peer1_node.sync_mode = SyncMode::Full;
    let ctx_peer1_node = IrysNodeTest::new(ctx_peer1_node.clone())
        .with_time_mode(TimeMode::Real)
        .start_with_name("PEER1")
        .await;

    // Wait for peer to sync
    let peer_sync_height = (total_blocks_mined as u64).saturating_sub(block_migration_depth as u64);
    ctx_peer1_node
        .wait_until_height(peer_sync_height, max_seconds * 3)
        .await?;

    warn!("Peer node synced, verifying blocks match");

    ctx_genesis_node
        .verify_blocks_match(&ctx_peer1_node, 0, peer_sync_height)
        .await?;

    warn!("Block verification completed, shutting down nodes");

    ctx_genesis_node.stop().await;
    ctx_peer1_node.stop().await;

    warn!("Reset seed peer verification completed");

    Ok(())
}

/// generate a test transaction, submit it to be added to mempool, return txn hashmap
async fn generate_test_transaction_and_add_to_block(
    node: &IrysNodeTest<IrysNodeCtx>,
    account: &IrysSigner,
) -> HashMap<IrysTransactionId, irys_types::DataTransaction> {
    let data_bytes = "Test transaction!".as_bytes().to_vec();
    let mut irys_txs: HashMap<IrysTransactionId, DataTransaction> = HashMap::new();
    match node.post_publish_data_tx(account, data_bytes).await {
        Ok(tx) => {
            irys_txs.insert(tx.header.id, tx);
        }
        Err(AddTxError::TxIngress(TxIngressError::Unfunded(tx_id))) => {
            panic!("unfunded account error for tx {}", tx_id)
        }
        Err(AddTxError::TxIngress(TxIngressError::Skipped)) => {}
        Err(e) => panic!("unexpected error {:?}", e),
    }
    irys_txs
}

/// Verify reset seeds are applied correctly
fn verify_reset_seeds(blocks_with_resets: &[IrysBlockHeader], all_blocks: &[IrysBlockHeader]) {
    for block in blocks_with_resets.iter() {
        // Find the previous block
        let previous_block = if block.height == 0 {
            None
        } else {
            all_blocks.iter().find(|b| b.height == block.height - 1)
        };

        // When performing a reset, the next reset seed is set to the block hash of the previous block,
        // and the current reset seed is set to the next reset seed of the previous block.
        let (expected_next_reset_seed, expected_current_reset_seed) = previous_block
            .map(|block| (block.block_hash, block.vdf_limiter_info.next_seed))
            .unwrap_or_else(|| (BlockHash::zero(), BlockHash::zero()));

        let first_step = block.vdf_limiter_info.first_step_number();
        let last_step = block.vdf_limiter_info.global_step_number;

        assert_eq!(
            block.vdf_limiter_info.next_seed, expected_next_reset_seed,
            "Reset seed mismatch for block {:?}: expected {:?}, got {:?}",
            block.block_hash, expected_next_reset_seed, block.vdf_limiter_info.next_seed
        );
        assert_eq!(
            block.vdf_limiter_info.seed, expected_current_reset_seed,
            "Current reset seed mismatch for block {:?}: expected {:?}, got {:?}",
            block.block_hash, expected_current_reset_seed, block.vdf_limiter_info.seed
        );
        debug!(
            "Block with reset seed found: {}: first_step: {}, last_step: {}, next_seed: {:?}",
            block.block_hash, first_step, last_step, block.vdf_limiter_info.next_seed
        );
    }
}

/// Verify seed continuity across all blocks
fn verify_seed_continuity(blocks: &[IrysBlockHeader], reset_frequency: u64) {
    let mut resets_so_far = 0;

    for (index, block) in blocks.iter().enumerate() {
        let previous_block = if index == 0 {
            None
        } else {
            Some(&blocks[index - 1])
        };

        // Check that reset seeds are rotating correctly
        if let Some(prev_block) = previous_block {
            if block.vdf_limiter_info.reset_step(reset_frequency).is_some() {
                // For reset blocks:
                // - next_seed should always be the previous block's hash
                // - seed should be the previous block's next_seed (except for first reset)
                assert_eq!(block.vdf_limiter_info.next_seed, prev_block.block_hash);

                if resets_so_far == 0 {
                    // During the first reset, the seed should still be zero
                    assert_eq!(block.vdf_limiter_info.seed, BlockHash::zero());
                } else {
                    // After the first reset, seed should come from previous block's next_seed
                    assert_eq!(
                        block.vdf_limiter_info.seed,
                        prev_block.vdf_limiter_info.next_seed
                    );
                    // Verify that seeds are actually rotating (changing)
                    assert_ne!(
                        block.vdf_limiter_info.seed,
                        prev_block.vdf_limiter_info.seed
                    );
                    assert_ne!(
                        block.vdf_limiter_info.next_seed,
                        prev_block.vdf_limiter_info.next_seed
                    );
                }
                resets_so_far += 1;
            } else {
                assert_eq!(
                    block.vdf_limiter_info.seed, prev_block.vdf_limiter_info.seed,
                    "Seed should not change for non-reset blocks at index {}",
                    index
                );
            }
        } else {
            // The genesis block should not have a reset seed
            assert_eq!(block.vdf_limiter_info.seed, BlockHash::zero());
            assert_eq!(block.vdf_limiter_info.next_seed, BlockHash::zero());
        }
    }
}
