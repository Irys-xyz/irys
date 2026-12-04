use crate::utils::IrysNodeTest;
use irys_config::submodules::StorageSubmodulesConfig;
use irys_domain::ChunkType;
use irys_types::NodeConfig;
use std::time::{Duration, Instant};
use tracing::{debug, error, info};

/// Tests that a reorg crossing two epoch boundaries results in the correct
/// canonical epoch state reflecting both epoch transitions on the winning fork,
/// and parks physical storage modules that held reverted fork-only partitions.
///
/// This exercises the code path at `block_tree_service.rs` where `.find()`
/// returns only the first epoch block in `new_fork`. The block tree cache
/// maintains the correct epoch snapshot at the tip regardless, and this test
/// validates end-to-end correctness across multi-epoch reorgs.
///
/// Peer runs the minority fork because peer starts with 3 empty drives (taking
/// 1 in Phase 1), leaving 2 genuinely empty drives that immediately accept and
/// pack both fork-only partitions on the unindexed minority fork without
/// tripping destructive-transition deferral.
///
/// Timeline:
///   Blocks 1–2  (gossip ON)  — shared chain, peer stakes+pledges, epoch 1 boundary
///   Blocks 3–6  (gossip OFF) — each node posts 2 pledges, mines through epochs 2 & 3
///   Block 7     (gossip OFF) — genesis extends majority fork to be longer
///   Gossip ON   — genesis's fork gossiped to peer, triggers reorg on peer
///
/// Verifies on peer after reorg:
///   - epoch_snapshot.epoch_height == 6 (final epoch on winning fork)
///   - Peer fork-only pledges (2, 3) absent from commitment state
///   - Genesis fork-only pledges (2, 3) present in commitment state
///   - Peer assignments revert (3 → 1) and both fork-only storage modules are parked
///   - Genesis assignments advance (5 → 7)
///   - System (including the reorged peer) continues mining after reorg (not stuck)
#[test_log::test(tokio::test)]
async fn heavy4_partition_recovery_multi_epoch() -> eyre::Result<()> {
    let num_blocks_in_epoch = 2;
    let seconds_to_wait = 10;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;

    let peer_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&peer_signer]);

    // ─── Phase 0: Start nodes ───

    let genesis_test = IrysNodeTest::new_genesis(genesis_config.clone());
    StorageSubmodulesConfig::load_for_test(genesis_test.cfg.base_directory.clone(), 5)?;
    let genesis_node = genesis_test
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    let genesis_addr = genesis_node.cfg.miner_address();

    let peer_config = genesis_node.testing_peer_with_signer(&peer_signer);
    let peer_node = IrysNodeTest::new(peer_config).start_with_name("PEER").await;
    let peer_addr = peer_signer.address();

    // ─── Phase 1: Shared chain — peer stakes and pledges 1 partition, leaving
    //     2 empty physical storage modules free to receive fork-only partitions
    //     during Phase 2 ───

    let peer_stake_tx = peer_node.post_stake_commitment(None).await?;
    let peer_pledge_tx = peer_node.post_pledge_commitment(None).await?;

    genesis_node
        .wait_for_mempool(peer_stake_tx.id(), seconds_to_wait)
        .await?;
    genesis_node
        .wait_for_mempool(peer_pledge_tx.id(), seconds_to_wait)
        .await?;

    // Block 1: includes peer's stake + pledge
    genesis_node.mine_block().await?;
    peer_node.wait_until_height(1, seconds_to_wait).await?;

    // Block 2: EPOCH 1 boundary → assigns peer's initial partition
    genesis_node.mine_block().await?;
    peer_node.wait_until_height(2, seconds_to_wait).await?;
    info!("Both nodes synced to height 2 (epoch 1 boundary)");

    genesis_node.wait_for_packing(seconds_to_wait).await;
    peer_node.wait_for_packing(seconds_to_wait).await;

    // Checkpoint: verify initial assignments
    let genesis_initial_assignments = genesis_node.get_partition_assignments(genesis_addr);
    let peer_initial_assignments = peer_node.get_partition_assignments(peer_addr);
    info!(
        genesis_count = genesis_initial_assignments.len(),
        peer_count = peer_initial_assignments.len(),
        "Initial partition assignments"
    );
    assert_eq!(
        genesis_initial_assignments.len(),
        5,
        "Genesis should have 5 partition assignments from auto-pledges (5 submodules)"
    );
    assert_eq!(
        peer_initial_assignments.len(),
        1,
        "Peer should have 1 partition assignment (leaving 2 empty submodules)"
    );

    let peer_initial_partition_hashes: Vec<_> = peer_initial_assignments
        .iter()
        .map(|pa| pa.partition_hash)
        .collect();

    // ─── Phase 2: Fork — each node posts 2 pledges across 2 epoch boundaries ───

    genesis_node.gossip_disable();
    peer_node.gossip_disable();
    error!("Gossip disabled, fork point at height 2");

    // --- Genesis's fork (majority) ---

    // Genesis pledge2: included in block 3a, assigned at epoch 2 (block 4a)
    let genesis_pledge2 = genesis_node
        .post_pledge_commitment_without_gossip(Some(genesis_node.get_anchor().await?))
        .await?;
    info!(id = %genesis_pledge2.id(), "Genesis posted fork pledge2");

    let (genesis_fork_3, _, _) = genesis_node.mine_block_without_gossip().await?;
    genesis_node.wait_until_height(3, seconds_to_wait).await?;
    error!(
        "Genesis mined fork block 3a at height {}: {}",
        genesis_fork_3.height, genesis_fork_3.block_hash
    );

    let (genesis_fork_4, _, _) = genesis_node.mine_block_without_gossip().await?;
    genesis_node.wait_until_height(4, seconds_to_wait).await?;
    error!(
        "Genesis mined fork epoch block 4a at height {}: {}",
        genesis_fork_4.height, genesis_fork_4.block_hash
    );

    // Genesis pledge3: included in block 5a, assigned at epoch 3 (block 6a)
    let genesis_pledge3 = genesis_node
        .post_pledge_commitment_without_gossip(Some(genesis_node.get_anchor().await?))
        .await?;
    info!(id = %genesis_pledge3.id(), "Genesis posted fork pledge3");

    let (genesis_fork_5, _, _) = genesis_node.mine_block_without_gossip().await?;
    genesis_node.wait_until_height(5, seconds_to_wait).await?;
    error!(
        "Genesis mined fork block 5a at height {}: {}",
        genesis_fork_5.height, genesis_fork_5.block_hash
    );

    let (genesis_fork_6, _, _) = genesis_node.mine_block_without_gossip().await?;
    genesis_node.wait_until_height(6, seconds_to_wait).await?;
    error!(
        "Genesis mined fork epoch block 6a at height {}: {}",
        genesis_fork_6.height, genesis_fork_6.block_hash
    );

    // --- Peer's fork (minority) ---

    // Peer pledge2: included in block 3b, assigned at epoch 2 (block 4b)
    let peer_pledge2 = peer_node
        .post_pledge_commitment_without_gossip(Some(peer_node.get_anchor().await?))
        .await?;
    info!(id = %peer_pledge2.id(), "Peer posted fork pledge2");

    let (peer_fork_3, _, _) = peer_node.mine_block_without_gossip().await?;
    peer_node.wait_until_height(3, seconds_to_wait).await?;
    error!(
        "Peer mined fork block 3b at height {}: {}",
        peer_fork_3.height, peer_fork_3.block_hash
    );

    let (peer_fork_4, _, _) = peer_node.mine_block_without_gossip().await?;
    peer_node.wait_until_height(4, seconds_to_wait).await?;
    error!(
        "Peer mined fork epoch block 4b at height {}: {}",
        peer_fork_4.height, peer_fork_4.block_hash
    );

    // Peer pledge3: included in block 5b, assigned at epoch 3 (block 6b)
    let peer_pledge3 = peer_node
        .post_pledge_commitment_without_gossip(Some(peer_node.get_anchor().await?))
        .await?;
    info!(id = %peer_pledge3.id(), "Peer posted fork pledge3");

    let (peer_fork_5, _, _) = peer_node.mine_block_without_gossip().await?;
    peer_node.wait_until_height(5, seconds_to_wait).await?;
    error!(
        "Peer mined fork block 5b at height {}: {}",
        peer_fork_5.height, peer_fork_5.block_hash
    );

    let (peer_fork_6, _, _) = peer_node.mine_block_without_gossip().await?;
    peer_node.wait_until_height(6, seconds_to_wait).await?;
    error!(
        "Peer mined fork epoch block 6b at height {}: {}",
        peer_fork_6.height, peer_fork_6.block_hash
    );

    // Verify forks diverged
    assert_ne!(
        genesis_fork_3.block_hash, peer_fork_3.block_hash,
        "Fork blocks at height 3 should differ"
    );
    assert_ne!(
        genesis_fork_6.block_hash, peer_fork_6.block_hash,
        "Epoch blocks at height 6 should differ (different forks)"
    );

    // Checkpoint: verify genesis has 7 assignments on its own fork (5 + pledge2 + pledge3)
    let genesis_fork_assignments = genesis_node.get_partition_assignments(genesis_addr);
    assert_eq!(
        genesis_fork_assignments.len(),
        7,
        "Genesis should have 7 assignments after 2 fork epochs (5 + pledge2 + pledge3)"
    );

    // Checkpoint: verify peer has 3 assignments on its minority fork (1 + pledge2 + pledge3)
    let peer_fork_assignments = peer_node.get_partition_assignments(peer_addr);
    assert_eq!(
        peer_fork_assignments.len(),
        3,
        "Peer should have 3 assignments after 2 fork epochs (1 + pledge2 + pledge3)"
    );

    // Identify peer's fork-only partition hashes (the 2 new ones not in initial set)
    let peer_fork_only_hashes: Vec<_> = peer_fork_assignments
        .iter()
        .filter(|pa| !peer_initial_partition_hashes.contains(&pa.partition_hash))
        .map(|pa| pa.partition_hash)
        .collect();
    assert_eq!(
        peer_fork_only_hashes.len(),
        2,
        "Should find 2 fork-only partition hashes for peer_pledge2 and peer_pledge3"
    );

    // Poll until StorageModuleService applies both fork-only assignments onto peer's
    // 2 empty physical storage modules and packing completes.
    let affected_modules: Vec<(usize, irys_types::H256)> = {
        let start = Instant::now();
        let timeout = Duration::from_secs(seconds_to_wait as u64);
        loop {
            let found: Vec<(usize, irys_types::H256)> = {
                let sms = peer_node.node_ctx.storage_modules_guard.read();
                sms.iter()
                    .filter_map(|sm| {
                        let pa = sm.partition_assignment()?;
                        peer_fork_only_hashes
                            .contains(&pa.partition_hash)
                            .then_some((sm.id, pa.partition_hash))
                    })
                    .collect()
            };
            if found.len() == 2 {
                break found;
            }
            assert!(
                start.elapsed() < timeout,
                "Peer must assign both empty physical storage modules to its 2 fork-only partitions so post-reorg parking/clearing is actually exercised (found={found:?})"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    peer_node.wait_for_packing(seconds_to_wait).await;
    {
        let sms = peer_node.node_ctx.storage_modules_guard.read();
        for (module_id, hash) in &affected_modules {
            let sm = sms
                .iter()
                .find(|sm| sm.id == *module_id)
                .expect("Affected module should exist");
            assert!(
                !sm.get_intervals(ChunkType::Entropy).is_empty(),
                "Peer fork-only storage module (id={module_id}, hash={hash}) should be packed with Entropy before reorg"
            );
        }
    }
    info!(
        ?affected_modules,
        "Identified and packed peer fork-only storage modules"
    );

    // ─── Phase 3: Extend genesis's fork to be longer ───

    let (genesis_fork_7, _, _) = genesis_node.mine_block_without_gossip().await?;
    genesis_node.wait_until_height(7, seconds_to_wait).await?;
    error!(
        "Genesis mined block 7a at height {}: {}",
        genesis_fork_7.height, genesis_fork_7.block_hash
    );

    // ─── Phase 4: Trigger reorg on peer ───

    genesis_node.gossip_enable();
    peer_node.gossip_enable();
    IrysNodeTest::announce_between(&genesis_node, &peer_node).await?;
    error!("Gossip re-enabled, gossiping genesis's fork to peer to trigger reorg");

    // Gossip genesis's fork blocks to peer
    genesis_node.gossip_block_to_peers(&genesis_fork_3)?;
    peer_node
        .wait_for_block(&genesis_fork_3.block_hash, seconds_to_wait)
        .await?;

    genesis_node.gossip_block_to_peers(&genesis_fork_4)?;
    peer_node
        .wait_for_block(&genesis_fork_4.block_hash, seconds_to_wait)
        .await?;

    genesis_node.gossip_block_to_peers(&genesis_fork_5)?;
    peer_node
        .wait_for_block(&genesis_fork_5.block_hash, seconds_to_wait)
        .await?;

    genesis_node.gossip_block_to_peers(&genesis_fork_6)?;
    peer_node
        .wait_for_block(&genesis_fork_6.block_hash, seconds_to_wait)
        .await?;

    genesis_node.gossip_block_to_peers(&genesis_fork_7)?;
    peer_node
        .wait_for_block(&genesis_fork_7.block_hash, seconds_to_wait)
        .await?;

    // Poll until genesis's block is canonical at height 7 on peer
    {
        let start = Instant::now();
        let timeout = Duration::from_secs(seconds_to_wait as u64);
        loop {
            if let Ok(block) = peer_node.get_block_by_height(7).await
                && block.block_hash == genesis_fork_7.block_hash
            {
                break;
            }
            eyre::ensure!(
                start.elapsed() < timeout,
                "Timeout waiting for genesis's block {} to become canonical at height 7 on peer",
                genesis_fork_7.block_hash
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }
    error!("Reorg complete: genesis's fork is now canonical on peer");

    // ─── Phase 5: Verify multi-epoch reorg state on peer ───

    // Poll until epoch commitment state reflects both epoch transitions
    {
        let start = Instant::now();
        let timeout = Duration::from_secs(seconds_to_wait as u64);

        loop {
            let epoch_snapshot = peer_node
                .node_ctx
                .block_tree_guard
                .read()
                .canonical_epoch_snapshot();
            let cs = &epoch_snapshot.commitment_state;

            // A. Peer fork pledges should be absent
            let peer_has_pledge2 = cs
                .pledge_commitments
                .get(&peer_addr)
                .map(|v| v.iter().any(|e| e.id == peer_pledge2.id()))
                .unwrap_or(false);

            let peer_has_pledge3 = cs
                .pledge_commitments
                .get(&peer_addr)
                .map(|v| v.iter().any(|e| e.id == peer_pledge3.id()))
                .unwrap_or(false);

            // B. Genesis fork pledges should be present
            let genesis_has_pledge2 = cs
                .pledge_commitments
                .get(&genesis_addr)
                .map(|v| v.iter().any(|e| e.id == genesis_pledge2.id()))
                .unwrap_or(false);

            let genesis_has_pledge3 = cs
                .pledge_commitments
                .get(&genesis_addr)
                .map(|v| v.iter().any(|e| e.id == genesis_pledge3.id()))
                .unwrap_or(false);

            if !peer_has_pledge2 && !peer_has_pledge3 && genesis_has_pledge2 && genesis_has_pledge3
            {
                info!("Epoch commitment state reflects multi-epoch reorg correctly");
                break;
            }

            if start.elapsed() > timeout {
                panic!(
                    "Timeout waiting for epoch commitment state after multi-epoch reorg: \
                     peer_has_pledge2={peer_has_pledge2}, \
                     peer_has_pledge3={peer_has_pledge3}, \
                     genesis_has_pledge2={genesis_has_pledge2}, \
                     genesis_has_pledge3={genesis_has_pledge3}"
                );
            }

            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    // C. Verify epoch_height reflects the FINAL epoch on the winning fork
    let epoch_snapshot = peer_node
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    assert_eq!(
        epoch_snapshot.epoch_height, 6,
        "Epoch snapshot should be from height 6 (final epoch on winning fork)"
    );

    // D. Partition assignment counts
    let peer_post_reorg = peer_node.get_partition_assignments(peer_addr);
    let genesis_post_reorg = peer_node.get_partition_assignments(genesis_addr);
    debug!(
        peer_count = peer_post_reorg.len(),
        genesis_count = genesis_post_reorg.len(),
        "Post-reorg partition assignments"
    );
    assert_eq!(
        peer_post_reorg.len(),
        1,
        "Peer should revert to 1 assignment (both fork-only pledges reverted)"
    );
    assert_eq!(
        genesis_post_reorg.len(),
        7,
        "Genesis should have 7 assignments (5 original + pledge2 + pledge3)"
    );

    // E. Fork-only partition hashes should not appear in peer assignments
    for hash in &peer_fork_only_hashes {
        assert!(
            !peer_post_reorg.iter().any(|pa| pa.partition_hash == *hash),
            "Fork-only partition hash {hash} should not be in peer assignments after reorg"
        );
    }

    // F. Both genesis pledges should have partition_hashes assigned
    let cs = &epoch_snapshot.commitment_state;
    let genesis_pledge_entries = cs
        .pledge_commitments
        .get(&genesis_addr)
        .expect("Genesis should have pledge entries");
    for pledge_id in [genesis_pledge2.id(), genesis_pledge3.id()] {
        let entry = genesis_pledge_entries
            .iter()
            .find(|e| e.id == pledge_id)
            .unwrap_or_else(|| panic!("Genesis pledge {pledge_id} should be in commitment state"));
        assert!(
            entry.partition_hash.is_some(),
            "Genesis pledge {pledge_id} should have a partition_hash assigned"
        );
    }

    // G. Poll until StorageModuleService applies the winning epoch 6 update on peer:
    //    both physical storage modules that held reverted fork-only partitions must be
    //    parked (unassigned in memory) while the single canonical module stays active.
    {
        let start = Instant::now();
        let timeout = Duration::from_secs(seconds_to_wait as u64);
        loop {
            let settled = {
                let sms = peer_node.node_ctx.storage_modules_guard.read();
                let assigned_count = sms
                    .iter()
                    .filter(|sm| sm.partition_assignment().is_some())
                    .count();
                let affected_parked = affected_modules.iter().all(|(module_id, _)| {
                    sms.iter()
                        .find(|sm| sm.id == *module_id)
                        .is_some_and(|sm| sm.partition_assignment().is_none())
                });
                let no_reverted = sms.iter().all(|sm| {
                    sm.partition_assignment()
                        .is_none_or(|pa| !peer_fork_only_hashes.contains(&pa.partition_hash))
                });
                assigned_count == 1 && affected_parked && no_reverted
            };
            if settled {
                break;
            }
            assert!(
                start.elapsed() < timeout,
                "Timeout waiting for peer's StorageModuleService to park reverted fork-only modules"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    peer_node.wait_for_packing(seconds_to_wait).await;

    // Verify peer's remaining active storage module still holds its original canonical partition
    {
        let sms = peer_node.node_ctx.storage_modules_guard.read();
        let active: Vec<_> = sms
            .iter()
            .filter_map(|sm| {
                sm.partition_assignment()
                    .map(|pa| (sm.id, pa.partition_hash))
            })
            .collect();
        assert_eq!(
            active.len(),
            1,
            "Exactly 1 peer storage module should remain assigned after reorg: {active:?}"
        );
        assert!(
            peer_initial_partition_hashes.contains(&active[0].1),
            "Remaining active peer storage module should hold the original Phase-1 partition"
        );
        for (module_id, reverted_hash) in &affected_modules {
            let sm = sms
                .iter()
                .find(|sm| sm.id == *module_id)
                .expect("Affected module should still exist");
            assert!(
                sm.partition_assignment().is_none(),
                "Affected module (id={module_id}, reverted={reverted_hash}) must be parked after reorg"
            );
        }
    }

    // ─── Phase 6: Post-reorg continuation — verify both nodes (including the reorged
    //     peer with parked modules) continue mining and syncing cleanly ───

    genesis_node.mine_block().await?;
    peer_node.wait_until_height(8, seconds_to_wait).await?;
    info!("Both nodes synced to height 8 (epoch 4 boundary)");

    peer_node.mine_block().await?;
    genesis_node.wait_until_height(9, seconds_to_wait).await?;
    info!(
        "Peer mined height 9 and genesis synced — system continues mining after multi-epoch reorg"
    );

    genesis_node.wait_for_packing(seconds_to_wait).await;
    peer_node.wait_for_packing(seconds_to_wait).await;

    // Verify canonical assignments remain consistent after epoch 4
    let genesis_after_epoch4 = peer_node.get_partition_assignments(genesis_addr);
    let peer_after_epoch4 = peer_node.get_partition_assignments(peer_addr);
    assert_eq!(
        genesis_after_epoch4.len(),
        7,
        "Genesis should still have 7 assignments after epoch 4"
    );
    assert_eq!(
        peer_after_epoch4.len(),
        1,
        "Peer should still have 1 assignment after epoch 4"
    );

    // ─── Phase 7: Cleanup ───

    genesis_node.stop().await;
    peer_node.stop().await;
    Ok(())
}
