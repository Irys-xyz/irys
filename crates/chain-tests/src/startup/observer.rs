//! Observer-mode startup tests.
//!
//! These drive `IrysNodeTest`, which never runs `main.rs`, so neither half of the
//! mode gate there is exercised: the harness starts the VDF on demand inside its
//! `wait_*` helpers, and nothing here turns partition mining on. What is pinned
//! is the structure the gate acts on — a fresh Observer has no mining apparatus
//! at all, and a converted one keeps the apparatus its existing submodules
//! config describes. A converted Observer's controllers idling rests on the
//! construction default, which the wider suite already leans on.

use crate::utils::IrysNodeTest;
use irys_types::{NodeConfig, NodeMode};
use std::sync::Arc;

/// Consolidated observer-mode startup test on 1 shared genesis:
/// 1. A fresh `Observer` boots with 0 storage modules, 0 partition mining controllers,
///    and no `.irys_submodules.toml`, and follows the chain.
/// 2. A `Miner` that stakes, pledges, and gets partition assignments converts to
///    `Observer`, retains its storage modules and controllers, reuses `.irys_submodules.toml`
///    byte-for-byte, and continues following the chain alongside the fresh observer.
#[test_log::test(tokio::test)]
async fn heavy_test_observer_modes_fresh_and_converted_follow() -> eyre::Result<()> {
    let seconds_to_wait = 30;
    let num_blocks_in_epoch = 3;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    // Small chunks keep the packing the converted-observer phase needs fast.
    genesis_config.consensus.get_mut().chunk_size = 32;

    let fresh_observer_signer = genesis_config.new_random_signer();
    let converted_miner_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&fresh_observer_signer, &converted_miner_signer]);

    let genesis = IrysNodeTest::new_genesis(genesis_config)
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // ─── Fresh Observer ───
    let mut fresh_observer_config = genesis.testing_peer_with_signer(&fresh_observer_signer);
    fresh_observer_config.node_mode = NodeMode::Observer;
    fresh_observer_config.stake_pledge_drives = false;

    let fresh_observer = IrysNodeTest::new(fresh_observer_config)
        .start_with_name("FRESH_OBSERVER")
        .await;

    assert_eq!(
        fresh_observer.node_ctx.storage_modules_guard.read().len(),
        0,
        "fresh observer should have no storage modules"
    );
    assert_eq!(
        fresh_observer.node_ctx.partition_controllers.len(),
        0,
        "fresh observer should have no partition mining controllers"
    );
    let fresh_submodule_file = fresh_observer
        .node_ctx
        .config
        .node_config
        .base_directory
        .join(".irys_submodules.toml");
    assert!(
        !fresh_submodule_file.exists(),
        "fresh observer must not write a submodules config"
    );

    // ─── Phase 1: Miner stakes, pledges, and receives partition assignments ───
    let mut miner_config = genesis.testing_peer_with_signer(&converted_miner_signer);
    miner_config.stake_pledge_drives = true;

    let anchor_block = genesis.mine_block().await?;
    let miner = IrysNodeTest::new(miner_config)
        .start_with_name("MINER")
        .await;

    genesis.gossip_block_to_peers(&Arc::new(anchor_block.clone()))?;
    miner
        .wait_for_block_at_height(anchor_block.height, seconds_to_wait)
        .await?;

    // One stake plus one pledge per default submodule.
    genesis
        .wait_for_mempool_best_txs_shape(0, 0, 4, seconds_to_wait as u32)
        .await?;

    let (_, epoch_height) = genesis.mine_until_next_epoch().await?;
    miner
        .wait_for_block_at_height(epoch_height, seconds_to_wait)
        .await?;
    let assignments = miner.get_partition_assignments(converted_miner_signer.address());
    assert_eq!(
        assignments.len(),
        3,
        "the miner must hold on-chain partition assignments before conversion, \
         otherwise the converted node has nothing to build storage modules from"
    );
    miner.wait_for_packing(seconds_to_wait).await;

    let converted_submodules_path = miner
        .node_ctx
        .config
        .node_config
        .base_directory
        .join(".irys_submodules.toml");
    let submodules_before = std::fs::read_to_string(&converted_submodules_path)?;

    // ─── Phase 2: Operator flips the miner to Observer and restarts the same directory ───
    let mut stopped = miner.stop().await;
    stopped.cfg.node_mode = NodeMode::Observer;
    stopped.cfg.stake_pledge_drives = false;
    let converted_observer = stopped.start_with_name("CONVERTED_OBSERVER").await;

    let sm_count = converted_observer
        .node_ctx
        .storage_modules_guard
        .read()
        .len();
    let controller_count = converted_observer.node_ctx.partition_controllers.len();
    assert!(
        sm_count > 0,
        "a converted observer must keep the storage modules its existing \
         .irys_submodules.toml describes"
    );
    assert_eq!(
        controller_count, sm_count,
        "a converted observer must keep one partition mining controller per \
         storage module"
    );

    // Genesis mines 3 more blocks; BOTH fresh and converted observers must follow.
    genesis.mine_blocks(3).await?;
    let genesis_height = genesis.get_canonical_chain_height().await;
    fresh_observer
        .wait_until_height(genesis_height, seconds_to_wait)
        .await?;
    converted_observer
        .wait_until_height(genesis_height, seconds_to_wait)
        .await?;

    assert!(
        !fresh_submodule_file.exists(),
        "fresh observer must still not write a submodules config"
    );
    assert_eq!(
        std::fs::read_to_string(&converted_submodules_path)?,
        submodules_before,
        "a converted observer must leave the existing .irys_submodules.toml untouched"
    );

    fresh_observer.stop().await;
    converted_observer.stop().await;
    genesis.stop().await;
    Ok(())
}
