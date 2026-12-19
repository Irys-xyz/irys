use crate::utils::*;
use alloy_core::primitives::{B256, Bytes, TxKind, U256};
use alloy_eips::{BlockId, Encodable2718 as _};
use alloy_genesis::GenesisAccount;
use alloy_signer_local::LocalSigner;
use irys_chain::IrysNodeCtx;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_database::tables::IngressProofs;
use irys_reth_node_bridge::IrysRethNodeAdapter;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    CommitmentTransaction, DataLedger, DataTransaction, H256, IngressProofsList, IrysBlockHeader,
    NodeConfig, SystemLedger, irys::IrysSigner,
};
use k256::ecdsa::SigningKey;
use rand::Rng as _;
use reth::rpc::{
    api::EthApiClient,
    types::{Block, Header, TransactionRequest},
};
use reth_e2e_test_utils::transaction::TransactionTestContext;
use reth_ethereum_primitives::{Receipt, Transaction};
use std::{sync::Arc, time::Duration};
use tokio::time::sleep;
use tracing::debug;

#[test_log::test(tokio::test)]
async fn test_pending_chunks_and_promoted_tx_not_reselected() -> eyre::Result<()> {
    initialize_tracing();

    let mut genesis_config = NodeConfig::testing();
    genesis_config.consensus.get_mut().chunk_size = 32;

    let signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&signer]);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start()
        .await;
    let app = genesis_node.start_public_api().await;

    let block_migration_depth = genesis_node.node_ctx.config.consensus.block_migration_depth;

    let chunks = vec![[10; 32], [20; 32], [30; 32]];
    let data: Vec<u8> = chunks.concat();

    let price_info = genesis_node
        .get_data_price(DataLedger::Publish, data.len() as u64)
        .await
        .expect("Failed to get price");

    let tx = signer.create_publish_transaction(
        data,
        genesis_node.get_anchor().await?,
        price_info.perm_fee.into(),
        price_info.term_fee.into(),
    )?;
    let tx = signer.sign_transaction(tx)?;

    // Post chunks before posting the tx header
    post_chunk(&app, &tx, 0, &chunks).await;
    post_chunk(&app, &tx, 1, &chunks).await;
    post_chunk(&app, &tx, 2, &chunks).await;
    post_data_tx(&app, &tx).await;

    genesis_node.wait_for_chunk_cache_count(3, 10).await?;

    let stale_parent_hash = genesis_node.get_max_difficulty_block().block_hash;

    // Mine a block to confirm tx in submit ledger, triggering ingress proof generation
    let inclusion_block = genesis_node.mine_block().await?;
    assert!(
        inclusion_block.data_ledgers[DataLedger::Submit]
            .tx_ids
            .0
            .contains(&tx.header.id),
        "tx should be included in Submit ledger"
    );

    // Poll for included_height to be set (mempool processes BlockConfirmed asynchronously)
    let mut included = false;
    for _ in 0..100 {
        if let Ok(header) = genesis_node
            .get_storage_tx_header_from_mempool(&tx.header.id)
            .await
            && header.metadata().included_height == Some(inclusion_block.height)
        {
            included = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        included,
        "tx should have included_height set after submit confirmation"
    );

    // Wait for ingress proofs after submit confirmation
    genesis_node
        .wait_for_ingress_proofs_no_mining(vec![tx.header.id], 10)
        .await?;

    // Mine another block to promote from submit to publish
    let promotion_block = genesis_node.mine_block().await?;
    assert!(
        promotion_block.data_ledgers[DataLedger::Publish]
            .tx_ids
            .0
            .contains(&tx.header.id),
        "tx should be promoted into Publish in the subsequent block"
    );

    // Poll for promoted_height to be set (mempool processes confirmations asynchronously)
    let mut promoted = false;
    for _ in 0..10 {
        let header = genesis_node
            .get_storage_tx_header_from_mempool(&tx.header.id)
            .await?;
        if header.promoted_height() == Some(promotion_block.height) {
            promoted = true;
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert!(promoted, "tx should have promoted_height set");

    let best_txs = genesis_node.get_best_mempool_tx(stale_parent_hash).await?;
    assert!(
        !best_txs
            .submit_tx
            .iter()
            .any(|header| header.id == tx.header.id),
        "confirmed promoted tx must not be reselected into Submit when building on a stale parent"
    );
    assert!(
        !best_txs
            .publish_tx
            .txs
            .iter()
            .any(|header| header.id == tx.header.id),
        "already-promoted tx must not be selected for Publish again"
    );

    // Mine remaining blocks to trigger block and chunk migration for block 1
    let remaining_migration_blocks: usize = block_migration_depth.saturating_sub(1).try_into()?;
    if remaining_migration_blocks > 0 {
        genesis_node.mine_blocks(remaining_migration_blocks).await?;
    }
    genesis_node.wait_until_block_index_height(1, 5).await?;

    // Verify the chunks didn't get dropped after migration
    genesis_node
        .wait_for_chunk(&app, DataLedger::Submit, 0, 5)
        .await?;
    genesis_node
        .wait_for_chunk(&app, DataLedger::Submit, 1, 5)
        .await?;
    genesis_node
        .wait_for_chunk(&app, DataLedger::Submit, 2, 5)
        .await?;

    genesis_node.stop().await;
    Ok(())
}

#[tokio::test]
async fn test_pending_pledges() -> eyre::Result<()> {
    // Turn on tracing even before the nodes start
    // SAFETY: test code; env var set before other threads spawn.
    unsafe { std::env::set_var("RUST_LOG", "debug") };
    initialize_tracing();

    // Configure a test network
    let mut genesis_config = NodeConfig::testing();
    genesis_config.consensus.get_mut().chunk_size = 32;

    // Create a signer (keypair) for transactions and fund it
    let signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&signer]);

    // Start the genesis node
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start()
        .await;

    // Create stake and pledge commitments for the signer
    let config = &genesis_node.node_ctx.config.consensus;
    let anchor = genesis_node.get_anchor().await?;
    let stake_tx = new_stake_tx(&anchor, &signer, config);
    let pledge_tx = new_pledge_tx(
        &anchor,
        &signer,
        config,
        genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
    )
    .await;

    // Post the pledge before the stake
    genesis_node.post_commitment_tx(&pledge_tx).await?;
    genesis_node.post_commitment_tx(&stake_tx).await?;

    // Wait for both transactions to be processed into the mempool
    genesis_node
        .wait_for_mempool_commitment_txs(vec![stake_tx.id(), pledge_tx.id()], 10)
        .await?;

    // Mine a block to confirm the commitments
    genesis_node.mine_block().await.unwrap();

    // Validate the SystemLedger in the block that it contains the correct commitments
    let block = genesis_node.get_block_by_height(1).await.unwrap();
    assert_eq!(
        block.system_ledgers[0].tx_ids,
        vec![stake_tx.id(), pledge_tx.id()]
    );

    genesis_node.stop().await;

    Ok(())
}

#[tokio::test]
/// Test mempool persists to disk during shutdown
///
/// FIXME: This test will not be effective until mempool tree/index separation work is complete
///
/// post stake, post pledge, restart node
/// confirm pledge is present in mempool
/// post storage tx, restart node
/// confirm storage tx is present in mempool
async fn test_mempool_persistence() -> eyre::Result<()> {
    // Turn on tracing even before the node starts
    initialize_tracing();

    // Configure a test network
    let mut genesis_config = NodeConfig::testing();
    genesis_config.consensus.get_mut().chunk_size = 32;

    // Create a signer (keypair) for transactions and fund it
    let signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&signer]);

    // Start the genesis node
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start()
        .await;

    // Create and post stake commitment for the signer
    let config = &genesis_node.node_ctx.config.consensus;
    let anchor = genesis_node.get_anchor().await?;
    let stake_tx = new_stake_tx(&anchor, &signer, config);
    genesis_node.post_commitment_tx(&stake_tx).await?;
    genesis_node.mine_block().await.unwrap();

    let expected_txs = vec![stake_tx.id()];
    let result = genesis_node
        .wait_for_mempool_commitment_txs(expected_txs, 20)
        .await;
    assert!(result.is_ok());

    //create and post pledge commitment for the signer
    let pledge_tx = new_pledge_tx(
        &anchor,
        &signer,
        config,
        genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
    )
    .await;
    genesis_node.post_commitment_tx(&pledge_tx).await?;

    // test storage data
    let chunks = [[10; 32], [20; 32], [30; 32]];
    let data: Vec<u8> = chunks.concat();

    // post storage tx
    let storage_tx = genesis_node
        .post_data_tx_without_gossip(anchor, data, &signer)
        .await;

    // Restart the node
    tracing::info!("Restarting node");
    let restarted_node = genesis_node.stop().await.start().await;

    // confirm the mempool data tx have appeared back in the mempool after a restart
    // Use mempool-only lookup (no DB fallback) to verify the tx was actually restored to mempool state
    let data_tx_from_mempool = restarted_node
        .node_ctx
        .mempool_guard
        .atomic_state()
        .batch_valid_submit_ledger_tx_cloned(&[storage_tx.header.id])
        .await;
    assert!(
        data_tx_from_mempool
            .first()
            .expect("expected a data tx")
            .is_some()
    );

    // confirm the commitment tx has appeared back in the mempool after a restart
    let result = restarted_node
        .wait_for_mempool_commitment_txs(vec![pledge_tx.id()], 10)
        .await;
    assert!(result.is_ok());

    restarted_node.stop().await;

    Ok(())
}

#[tokio::test]
async fn heavy3_mempool_submit_tx_fork_recovery_test() -> eyre::Result<()> {
    // Turn on tracing even before the nodes start
    // SAFETY: test code; env var set before other threads spawn.
    unsafe {
        std::env::set_var(
            "RUST_LOG",
            "debug,irys_actors::block_validation=off,storage::db::mdbx=off,reth=off,irys_p2p::server=off,irys_actors::mining=error",
        );
    }

    initialize_tracing();

    // Configure a test network with accelerated epochs (2 blocks per epoch)
    let num_blocks_in_epoch: u64 = 3;
    let seconds_to_wait = 15;
    // setup config / testnet
    let block_migration_depth = num_blocks_in_epoch - 1;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch as usize);
    genesis_config.consensus.get_mut().chunk_size = 32;
    // TODO: change anchor
    genesis_config
        .consensus
        .get_mut()
        .mempool
        .tx_anchor_expiry_depth = 100; // don't care about anchor expiry
    genesis_config.consensus.get_mut().block_migration_depth = block_migration_depth.try_into()?;

    // Create a signer (keypair) for the peer and fund it
    let peer1_signer = genesis_config.new_random_signer();
    let peer2_signer = genesis_config.new_random_signer();

    genesis_config.fund_genesis_accounts(vec![&peer1_signer, &peer2_signer]);

    // Start the genesis node and wait for packing
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // Initialize peer configs with their keypair/signer
    let peer1_config = genesis_node.testing_peer_with_signer(&peer1_signer);
    let peer2_config = genesis_node.testing_peer_with_signer(&peer2_signer);

    // Start the peers: No packing on the peers, they don't have partition assignments yet
    let peer1_node = IrysNodeTest::new(peer1_config.clone())
        .start_with_name("PEER1")
        .await;

    let peer2_node = IrysNodeTest::new(peer2_config.clone())
        .start_with_name("PEER2")
        .await;

    // Post stake + pledge commitments to peer1
    let peer1_stake_tx = peer1_node.post_stake_commitment(None).await?; // zero() is the genesis block hash
    let peer1_pledge_tx = peer1_node.post_pledge_commitment(None).await?;

    // Post stake + pledge commitments to peer2
    let peer2_stake_tx = peer2_node.post_stake_commitment(None).await?;
    let peer2_pledge_tx = peer2_node.post_pledge_commitment(None).await?;

    // Wait for all commitment tx to show up in the genesis_node's mempool
    genesis_node
        .wait_for_mempool(peer1_stake_tx.id(), seconds_to_wait)
        .await?;
    genesis_node
        .wait_for_mempool(peer1_pledge_tx.id(), seconds_to_wait)
        .await?;
    genesis_node
        .wait_for_mempool(peer2_stake_tx.id(), seconds_to_wait)
        .await?;
    genesis_node
        .wait_for_mempool(peer2_pledge_tx.id(), seconds_to_wait)
        .await?;

    let mut expected_height = num_blocks_in_epoch;

    // Mine blocks to get the commitments included, epoch tasks performed, and assignments of partition_hash's to the peers
    genesis_node.mine_blocks(expected_height as usize).await?;

    // wait for block mining to reach tree height
    genesis_node
        .wait_until_height(expected_height, seconds_to_wait)
        .await?;

    // wait for migration to reach index height
    genesis_node
        .wait_until_block_index_height(expected_height - block_migration_depth, seconds_to_wait)
        .await?;

    // Get the genesis nodes view of the peers assignments
    let peer1_assignments = genesis_node.get_partition_assignments(peer1_signer.address());
    let peer2_assignments = genesis_node.get_partition_assignments(peer2_signer.address());

    // Verify that one partition has been assigned to each peer to match its pledge
    assert_eq!(peer1_assignments.len(), 1);
    assert_eq!(peer2_assignments.len(), 1);

    // Wait for the peers to receive & process the epoch block
    peer1_node
        .wait_until_block_index_height(expected_height - block_migration_depth, seconds_to_wait)
        .await?;
    peer2_node
        .wait_until_block_index_height(expected_height - block_migration_depth, seconds_to_wait)
        .await?;

    // Wait for them to pack their storage modules with the partition_hashes
    peer1_node.wait_for_packing(seconds_to_wait).await;
    peer2_node.wait_for_packing(seconds_to_wait).await;

    let mut rng = rand::thread_rng();
    let chunks1: [[u8; 32]; 3] = [[rng.r#gen(); 32], [rng.r#gen(); 32], [rng.r#gen(); 32]];
    let data1: Vec<u8> = chunks1.concat();

    let chunks2 = [[rng.r#gen(); 32], [rng.r#gen(); 32], [rng.r#gen(); 32]];
    let data2: Vec<u8> = chunks2.concat();

    let chunks3 = [[rng.r#gen(); 32], [rng.r#gen(); 32], [rng.r#gen(); 32]];
    let data3: Vec<u8> = chunks3.concat();

    // Post a transaction that should be gossiped to all peers
    let shared_tx = genesis_node
        .post_data_tx(
            genesis_node.get_anchor().await?,
            data3,
            &genesis_node.node_ctx.config.irys_signer(),
        )
        .await;

    // Wait for the transaction to gossip

    let txid = shared_tx.header.id;

    peer1_node.wait_for_mempool(txid, seconds_to_wait).await?;
    peer2_node.wait_for_mempool(txid, seconds_to_wait).await?;

    // Keep the peers' gossip off until both fork blocks are mined. The gossip
    // service checks the broadcast flag when it sends, not when the tx is posted,
    // so a scoped `*_without_gossip` call can still leak a peer's tx to the other
    // peer. The other peer's fork block would then also include it, and the
    // reorg block below would not.
    peer1_node.gossip_disable();
    peer2_node.gossip_disable();

    // Post a unique storage transaction to each peer
    let peer1_tx = peer1_node
        .post_data_tx_without_gossip(peer1_node.get_anchor().await?, data1, &peer1_signer)
        .await;
    let peer2_tx = peer2_node
        .post_data_tx_without_gossip(peer2_node.get_anchor().await?, data2, &peer2_signer)
        .await;

    // Mine mine blocks on both peers in parallel
    let (result1, result2) = tokio::join!(
        peer1_node.mine_blocks_without_gossip(1),
        peer2_node.mine_blocks_without_gossip(1)
    );

    // Fail the test on any error results
    result1?;
    result2?;

    // Each fork block now holds only its own peer's unique tx
    peer1_node.gossip_enable();
    peer2_node.gossip_enable();

    expected_height += 1;

    // wait for block mining to reach tree height
    peer1_node
        .wait_until_height(expected_height, seconds_to_wait)
        .await?;
    peer2_node
        .wait_until_height(expected_height, seconds_to_wait)
        .await?;
    // wait for migration to reach index height
    peer1_node
        .wait_until_block_index_height(expected_height - block_migration_depth, seconds_to_wait)
        .await?;
    peer2_node
        .wait_until_block_index_height(expected_height - block_migration_depth, seconds_to_wait)
        .await?;

    // Validate the peer blocks create forks with different transactions
    let peer1_block: Arc<IrysBlockHeader> = peer1_node
        .get_block_by_height(expected_height)
        .await?
        .into();
    let peer2_block: Arc<IrysBlockHeader> = peer2_node
        .get_block_by_height(expected_height)
        .await?
        .into();

    let peer1_block_txids = &peer1_block.data_ledgers[DataLedger::Submit].tx_ids.0;
    assert!(
        peer1_block_txids.contains(&txid),
        "block {} {} should include submit tx {}",
        peer1_block.block_hash,
        peer1_block.height,
        txid
    );
    assert!(peer1_block_txids.contains(&peer1_tx.header.id));

    let peer2_block_txids = &peer2_block.data_ledgers[DataLedger::Submit].tx_ids.0;
    assert!(peer2_block_txids.contains(&txid));
    assert!(peer2_block_txids.contains(&peer2_tx.header.id));

    // Assert both blocks have the same cumulative difficulty this will ensure
    // that the peers prefer the first block they saw with this cumulative difficulty,
    // their own.
    assert_eq!(peer1_block.cumulative_diff, peer2_block.cumulative_diff);

    peer2_node.gossip_block_to_peers(&peer2_block)?;
    peer1_node.gossip_block_to_peers(&peer1_block)?;

    // Wait for gossip, to send blocks to opposite peers
    peer1_node
        .wait_for_block(&peer2_block.block_hash, 10)
        .await?;
    peer2_node
        .wait_for_block(&peer1_block.block_hash, 10)
        .await?;
    peer1_node.get_block_by_hash(&peer2_block.block_hash)?;
    peer2_node.get_block_by_hash(&peer1_block.block_hash)?;

    let peer1_block_after = peer1_node.get_block_by_height(expected_height).await?;
    let peer2_block_after = peer2_node.get_block_by_height(expected_height).await?;

    // Verify neither peer changed their blocks after receiving the other peers block
    // for the same height.
    assert_eq!(peer1_block_after.block_hash, peer1_block.block_hash);
    assert_eq!(peer2_block_after.block_hash, peer2_block.block_hash);
    debug!(
        "\nPEER1\n    before: {} c_diff: {}\n    after:  {} c_diff: {}\nPEER2\n    before: {} c_diff: {}\n    after:  {} c_diff: {}",
        peer1_block.block_hash,
        peer1_block.cumulative_diff,
        peer1_block_after.block_hash,
        peer1_block_after.cumulative_diff,
        peer2_block.block_hash,
        peer2_block.cumulative_diff,
        peer2_block_after.block_hash,
        peer2_block_after.cumulative_diff,
    );

    let _block_hash = genesis_node
        .wait_until_height(expected_height, seconds_to_wait)
        .await?;
    let genesis_block = genesis_node.get_block_by_height(expected_height).await?;

    debug!(
        "\nGENESIS: {:?} height: {}",
        genesis_block.block_hash, genesis_block.height
    );

    // Make sure the reorg_tx is back in the mempool ready to be included in the next block
    // NOTE: It turns out the reorg_tx is actually in the block because all tx are gossiped
    //       along with their blocks even if they are a fork, so when the peer
    //       extends their fork, they have the fork tx in their mempool already
    //       and it gets included in the block.
    // let pending_tx = genesis_node.get_best_mempool_tx(None).await;
    // let tx = pending_tx
    //     .submit_tx
    //     .iter()
    //     .find(|tx| tx.id == reorg_tx.header.id);
    // assert_eq!(tx, Some(&reorg_tx.header));

    // with that ^ in mind, validate that the reorg tip block has the fork submit tx included

    let reorg_future = genesis_node.wait_for_reorg(seconds_to_wait);

    let canon_before = genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .get_canonical_chain();

    // Determine which peer lost the fork race and extend the other peer's chain
    // to trigger a reorganization. The losing peer's transaction will be evicted
    // and returned to the mempool.
    let reorg_tx: DataTransaction;
    let _reorg_block_hash: H256;
    let reorg_block = if genesis_block.block_hash == peer1_block.block_hash {
        debug!(
            "GENESIS: should ignore {} and should already be on {} height: {}",
            peer2_block.block_hash, peer1_block.block_hash, genesis_block.height
        );
        reorg_tx = peer1_tx; // Peer1 won initially, so peer2's chain will overtake it
        // Wait for the fork block's tx to be processed into peer2's mempool before mining
        peer2_node
            .wait_for_mempool(reorg_tx.header.id, seconds_to_wait)
            .await?;
        peer2_node.mine_block().await?;
        expected_height += 1;
        peer2_node.get_block_by_height(expected_height).await?
    } else {
        debug!(
            "GENESIS: should ignore {} and should already be on {} height: {}",
            peer1_block.block_hash, peer2_block.block_hash, genesis_block.height
        );
        reorg_tx = peer2_tx; // Peer2 won initially, so peer1's chain will overtake it
        // Wait for the fork block's tx to be processed into peer1's mempool before mining
        peer1_node
            .wait_for_mempool(reorg_tx.header.id, seconds_to_wait)
            .await?;
        peer1_node.mine_block().await?;
        expected_height += 1;
        peer1_node.get_block_by_height(expected_height).await?
    };

    let reorg_event = reorg_future.await?;
    let _genesis_block = genesis_node.get_block_by_height(expected_height).await?;

    debug!("{:?}", reorg_event);
    let canon = genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .get_canonical_chain();

    let old_fork_hashes: Vec<_> = reorg_event
        .old_fork
        .iter()
        .map(|b| b.header().block_hash)
        .collect();
    let new_fork_hashes: Vec<_> = reorg_event
        .new_fork
        .iter()
        .map(|b| b.header().block_hash)
        .collect();

    debug!(
        "ReorgEvent:\n fork_parent: {:?}\n old_fork: {:?}\n new_fork:{:?}",
        reorg_event.fork_parent.block_hash, old_fork_hashes, new_fork_hashes
    );

    debug!("reorg_tx: {:?}", reorg_tx.header.id);
    debug!("canonical_before: {:?}", &canon_before.0);

    debug!("canonical_after: {:?}", &canon.0);

    // Validate the ReorgEvent with the canonical chains
    let old_fork: Vec<_> = reorg_event
        .old_fork
        .iter()
        .map(|bh| bh.header().block_hash)
        .collect();

    let new_fork: Vec<_> = reorg_event
        .new_fork
        .iter()
        .map(|bh| bh.header().block_hash)
        .collect();

    debug!("fork_parent: {:?}", reorg_event.fork_parent.block_hash);
    debug!("old_fork:  {:?}", old_fork);
    debug!("new_fork:  {:?}", new_fork);

    assert_eq!(old_fork, vec![canon_before.0.last().unwrap().block_hash()]);
    assert_eq!(
        new_fork,
        vec![
            canon.0[canon.0.len() - 2].block_hash(),
            canon.0.last().unwrap().block_hash()
        ]
    );

    assert_eq!(reorg_event.new_tip, *new_fork.last().unwrap());

    // fork_parent must be the LCA — the common parent of both divergent
    // suffixes' first blocks. This is the contract find_reorg_split holds.
    assert_reorg_event_lca_contract(&reorg_event);

    assert!(
        reorg_block.data_ledgers[DataLedger::Submit]
            .tx_ids
            .contains(&reorg_tx.header.id)
    );

    // Wind down test
    tokio::join!(genesis_node.stop(), peer1_node.stop(), peer2_node.stop());
    Ok(())
}

/// this test tests reorging in the context of confirmed publish ledger transactions
/// goals:
/// - ensure orphaned publish ledger txs are included in the mempool & in blocks post-reorg
/// - ensure reorged publish txs are always associated with the canonical ingress proof(s)
/// Steps:
/// create 2 nodes: A (genesis) and B
/// mine commitments for B using A
/// make sure both nodes are synchronised
/// prevent all gossip/P2P
/// send A a storage Tx, ready for promotion
/// send B a storage Tx
/// prime a fork - mine one block on A and two on B
///  the second B block should promote B's storage tx
/// assert A and B's blocks include their respective promoted tx
/// trigger a reorg - send B's txs & blocks to A
/// assert that A has a reorg event
/// assert that A's tx is returned to the mempool
/// send A's tx to B & prepare it for promotion
/// mine a block on B, assert A's tx is included correctly
/// send B's block back to A, assert mempool state ingress proofs etc are correct
#[test_log::test(tokio::test)]
async fn heavy_mempool_publish_fork_recovery_test() -> eyre::Result<()> {
    // SAFETY: test code; env var set before other threads spawn.
    unsafe {
        std::env::set_var(
            "RUST_LOG",
            "debug,irys_actors::block_validation=off,storage::db::mdbx=off,reth=off,irys_p2p::server=off,irys_actors::mining=error",
        );
    }
    initialize_tracing();

    // config variables
    let num_blocks_in_epoch = 5; // test currently mines 4 blocks, and expects txs to remain in mempool
    let seconds_to_wait = 15;

    // setup config
    let block_migration_depth: u64 = num_blocks_in_epoch - 1;
    let mut a_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch.try_into().unwrap());
    a_config.consensus.get_mut().chunk_size = 32;
    a_config.consensus.get_mut().block_migration_depth = block_migration_depth.try_into()?;
    a_config
        .consensus
        .get_mut()
        .enable_full_ingress_proof_validation = true;

    let b_signer = a_config.new_random_signer();
    a_config.fund_genesis_accounts(vec![&b_signer]);

    let a_node = IrysNodeTest::new_genesis(a_config.clone())
        .start_and_wait_for_packing("NODE_A", seconds_to_wait)
        .await;

    let a_signer = a_node.node_ctx.config.irys_signer();
    let config_1 = a_node.testing_peer_with_signer(&b_signer);

    let b_node = IrysNodeTest::new(config_1)
        .start_and_wait_for_packing("NODE_B", seconds_to_wait)
        .await;

    let mut network_height = 0;
    {
        // Post stake + pledge commitments to b
        let b_stake_tx = b_node.post_stake_commitment(None).await?;
        let b_pledge_tx = b_node.post_pledge_commitment(None).await?;

        // Wait for commitment txs to show up in node_a's mempool
        a_node
            .wait_for_mempool(b_stake_tx.id(), seconds_to_wait)
            .await?;
        a_node
            .wait_for_mempool(b_pledge_tx.id(), seconds_to_wait)
            .await?;

        // Mine blocks to get the commitments included, epoch tasks performed, and partition_hash assigned
        a_node
            .mine_blocks(num_blocks_in_epoch.try_into().unwrap())
            .await?;
        network_height += num_blocks_in_epoch;

        a_node
            .wait_until_block_index_height(network_height - block_migration_depth, seconds_to_wait)
            .await?;

        let b_assignments = a_node.get_partition_assignments(b_signer.address());
        assert_eq!(b_assignments.len(), 1);

        b_node
            .wait_until_block_index_height(network_height - block_migration_depth, seconds_to_wait)
            .await?;
        b_node.wait_for_packing(seconds_to_wait).await;
    }

    // check peer heights match a - i.e. that we are all in sync
    network_height = a_node.get_canonical_chain_height().await;
    b_node
        .wait_for_block_at_height(network_height, seconds_to_wait)
        .await?;

    // disable P2P/gossip
    a_node.gossip_disable();
    b_node.gossip_disable();

    // A: create tx & mine block 1 (relative)

    let a_blk1_tx1 = a_node
        .post_data_tx(
            a_node.get_anchor().await?,
            [[1; 32], [1; 32], [1; 32]].concat(),
            &a_signer,
        )
        .await;

    a_node.upload_chunks(&a_blk1_tx1).await?;

    // Mine block to confirm tx in submit ledger, triggering ingress proof generation
    a_node.mine_block().await?;
    network_height += 1;

    let a_blk1 = a_node.get_block_by_height(network_height).await?;
    assert_eq!(
        a_blk1.data_ledgers[DataLedger::Submit].tx_ids,
        vec![a_blk1_tx1.header.id]
    );
    assert_eq!(
        a_blk1.data_ledgers[DataLedger::Publish].tx_ids,
        vec![] // no ingress proof for the tx yet
    );

    // Wait for ingress proofs after submit confirmation, then mine for promotion
    a_node
        .wait_for_ingress_proofs_no_mining(vec![a_blk1_tx1.header.id], seconds_to_wait)
        .await?;
    let a_blk1_tx1_original_proof = a_node.node_ctx.db.view_cache_eyre(|tx| {
        Ok(tx
            .get::<IngressProofs>(a_blk1_tx1.header.id)?
            .expect("a_blk1_tx1 has an ingress proof before the reorg"))
    })?;

    a_node.mine_block().await?;
    network_height += 1;

    let a_blk2 = a_node.get_block_by_height(network_height).await?;
    assert_eq!(
        a_blk2.data_ledgers[DataLedger::Publish].tx_ids,
        vec![a_blk1_tx1.header.id]
    );

    // B: mine block 1

    let b_blk1_tx1 = {
        let b_blk1_tx1 = b_node
            .post_data_tx(
                b_node.get_anchor().await?,
                [[2; 32], [2; 32], [2; 32]].concat(),
                &b_signer,
            )
            .await;

        b_node.upload_chunks(&b_blk1_tx1).await?;
        b_blk1_tx1
    };

    // Mine block to confirm tx in submit ledger
    let (b_blk1, b_blk1_payload, b_blk1_txs) = b_node.mine_block_with_payload().await?;

    assert_eq!(
        b_blk1.data_ledgers[DataLedger::Submit].tx_ids,
        vec![b_blk1_tx1.header.id]
    );
    assert_eq!(
        b_blk1.data_ledgers[DataLedger::Publish].tx_ids,
        vec![] // no ingress proof for the tx yet
    );

    // Wait for ingress proofs after submit confirmation, then mine for promotion
    b_node
        .wait_for_ingress_proofs_no_mining(vec![b_blk1_tx1.header.id], seconds_to_wait)
        .await?;

    let (b_blk1_promo, b_blk1_promo_payload, b_blk1_promo_txs) =
        b_node.mine_block_with_payload().await?;

    assert_eq!(
        b_blk1_promo.data_ledgers[DataLedger::Publish].tx_ids,
        vec![b_blk1_tx1.header.id]
    );

    // B: Tx & Block 2

    // don't upload chunks, we want this in the submit ledger
    let b_blk2_tx1 = b_node
        .post_data_tx(
            b_node.get_anchor().await?,
            [[3; 32], [3; 32], [3; 32]].concat(),
            &b_signer,
        )
        .await;

    let (b_blk2, b_blk2_payload, b_blk2_txs) = {
        let result = b_node.mine_block_with_payload().await?;
        network_height += 1;
        result
    };

    assert_eq!(
        b_blk2.data_ledgers[DataLedger::Submit].tx_ids,
        vec![b_blk2_tx1.header.id]
    );
    assert_eq!(
        b_blk2.data_ledgers[DataLedger::Publish].tx_ids, // should not be promoted
        vec![]
    );

    b_node
        .wait_for_block_at_height(network_height, seconds_to_wait)
        .await?;
    b_node
        .wait_until_block_index_height(network_height - block_migration_depth, seconds_to_wait)
        .await?;

    // send B's blocks (submit, promote, submit-only) to A, causing a reorg
    {
        let a1_b2_reorg_fut = a_node.wait_for_reorg(seconds_to_wait);

        // note we send the full blocks to node a, including txs, and chunks
        b_node
            .send_full_block(&a_node, &b_blk1, b_blk1_payload, b_blk1_txs)
            .await?;
        a_node
            .wait_for_block(&b_blk1.block_hash, seconds_to_wait)
            .await?;
        b_node
            .send_full_block(
                &a_node,
                &b_blk1_promo,
                b_blk1_promo_payload,
                b_blk1_promo_txs,
            )
            .await?;
        a_node
            .wait_for_block(&b_blk1_promo.block_hash, seconds_to_wait)
            .await?;
        b_node
            .send_full_block(&a_node, &b_blk2, b_blk2_payload, b_blk2_txs)
            .await?;
        a_node
            .wait_for_block(&b_blk2.block_hash, seconds_to_wait)
            .await?;

        // wait for a reorg event
        let _a1_b2_reorg = a1_b2_reorg_fut.await?;
        a_node
            .wait_for_block_at_height(network_height, seconds_to_wait)
            .await?;
        assert_eq!(
            a_node.get_block_by_height(network_height).await?,
            b_node.get_block_by_height(network_height).await?
        );
    }

    // ensure mempool has settled to expected shape for submit/publish
    // (allow both A and B txs to appear)
    a_node
        .wait_until_block_index_height(network_height - block_migration_depth, seconds_to_wait)
        .await?;

    // The proof is anchored at the migrated block on the common prefix, so the
    // reorg leaves it includable. The orphaned tx is selected for submit in the
    // next block, and that same-block submit makes it a publish candidate too.
    a_node
        .wait_for_mempool_best_txs_shape(1, 1, 0, seconds_to_wait.try_into()?)
        .await?;

    let a_canonical_tip = a_node.get_canonical_chain().last().unwrap().block_hash();
    let a1_b2_reorg_mempool_txs = a_node.get_best_mempool_tx(a_canonical_tip).await?;

    // assert that a_blk1_tx1 is back in a’s mempool
    assert_eq!(
        a1_b2_reorg_mempool_txs.submit_tx.len(),
        1,
        "We expected 1 submit tx from the mempool shape"
    );
    assert_eq!(
        a1_b2_reorg_mempool_txs.submit_tx[0].id, a_blk1_tx1.header.id,
        "Expected submit tx to be {:?}",
        a_blk1_tx1.header.id
    );
    assert_eq!(a1_b2_reorg_mempool_txs.publish_tx.txs.len(), 1);
    assert_eq!(
        a1_b2_reorg_mempool_txs.publish_tx.txs[0].id,
        a_blk1_tx1.header.id
    );
    // The publish candidate carries the proof that A signed before the reorg.
    assert_eq!(
        a1_b2_reorg_mempool_txs.publish_tx.proofs,
        Some(IngressProofsList(vec![vec![
            a_blk1_tx1_original_proof.proof.to_block_proof()
        ]]))
    );

    let a_blk1_tx1_proof1 = a_node.node_ctx.db.view_cache_eyre(|tx| {
        Ok(tx
            .get::<IngressProofs>(a_blk1_tx1.header.id)?
            .expect("Able to get a_blk1_tx1’s ingress proof from DB"))
    })?;

    let a_blk1_tx1_mempool = {
        // Use mempool-only lookup (no DB fallback) to verify the tx was orphaned back into mempool state
        let results = a_node
            .node_ctx
            .mempool_guard
            .atomic_state()
            .batch_valid_submit_ledger_tx_cloned(&[a_blk1_tx1.header.id])
            .await;
        results.into_iter().next().unwrap().unwrap()
    };

    // ensure a_blk1_tx1 was orphaned back into the mempool
    assert_eq!(
        a_blk1_tx1_mempool.id, a_blk1_tx1.header.id,
        "Transaction ID should match after reorg"
    );

    // gossip A's orphaned tx to B
    // get it ready for promotion: mine a block to confirm in submit, then promote in next block

    b_node.post_data_tx_raw(&a_blk1_tx1.header).await;
    b_node.upload_chunks(&a_blk1_tx1).await?;

    // B: Mine B3 — confirms tx in submit ledger
    let (b_blk3, b_blk3_payload, b_blk3_txs) = {
        let result = b_node.mine_block_with_payload().await?;
        network_height += 1;
        result
    };

    assert_eq!(
        b_blk3.data_ledgers[DataLedger::Submit].tx_ids,
        vec![a_blk1_tx1.header.id]
    );
    assert_eq!(
        b_blk3.data_ledgers[DataLedger::Publish].tx_ids,
        vec![] // no ingress proof for the tx yet
    );

    // Wait for ingress proofs after submit confirmation, then mine for promotion
    b_node
        .wait_for_ingress_proofs_no_mining(vec![a_blk1_tx1.header.id], seconds_to_wait)
        .await?;

    // B: Mine B4 — promotes tx to publish ledger
    let (b_blk4, b_blk4_payload, b_blk4_txs) = {
        let result = b_node.mine_block_with_payload().await?;
        network_height += 1;
        result
    };

    assert_eq!(
        b_blk4.data_ledgers[DataLedger::Publish].tx_ids,
        vec![a_blk1_tx1.header.id]
    );

    assert!(b_blk4.data_ledgers[DataLedger::Publish].proofs.is_some());

    // a_blk1_tx1 should have a new ingress proof (assert it's not the original from a_blk1)
    assert!(
        b_blk4.data_ledgers[DataLedger::Publish]
            .proofs
            .clone()
            .unwrap()
            .ne(&IngressProofsList(vec![vec![
                a_blk1_tx1_proof1.proof.to_block_proof()
            ]]))
    );

    // now we send (bypassing gossip) B3 and B4 back to A
    // it shouldn't reorg, and should accept the blocks
    b_node
        .send_full_block(&a_node, &b_blk3, b_blk3_payload, b_blk3_txs)
        .await?;
    b_node
        .send_full_block(&a_node, &b_blk4, b_blk4_payload, b_blk4_txs)
        .await?;

    // wait for height and index on node a
    a_node
        .wait_for_block_at_height(network_height, seconds_to_wait)
        .await?;
    a_node
        .wait_until_block_index_height(network_height - block_migration_depth, seconds_to_wait)
        .await?;

    assert_eq!(
        a_node.get_block_by_height(network_height).await?,
        b_node.get_block_by_height(network_height).await?
    );

    // Wait for the "best mempool txs" to settle to expected shape
    a_node
        .wait_for_mempool_best_txs_shape(0, 0, 0, seconds_to_wait.try_into()?)
        .await?;

    // (a second check) assert that nothing is in the mempool
    let a_canonical_tip = a_node.get_canonical_chain().last().unwrap().block_hash();
    let a_b_blk3_mempool_txs = a_node.get_best_mempool_tx(a_canonical_tip).await?;
    assert!(a_b_blk3_mempool_txs.submit_tx.is_empty());
    assert!(a_b_blk3_mempool_txs.publish_tx.txs.is_empty());
    assert!(a_b_blk3_mempool_txs.publish_tx.proofs.is_none());
    assert!(a_b_blk3_mempool_txs.commitment_tx.is_empty());

    // get a_blk1_tx1 from a, it should have b_blk4's promotion height.
    // The mempool processes BlockConfirmed asynchronously, so poll until set.
    let mut promoted_height = None;
    for _ in 0..seconds_to_wait {
        let header = a_node
            .get_storage_tx_header_from_mempool(&a_blk1_tx1.header.id)
            .await?;
        if header.promoted_height().is_some() {
            promoted_height = header.promoted_height();
            break;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    assert_eq!(promoted_height, Some(b_blk4.height));

    // gracefully shutdown nodes
    tokio::join!(a_node.stop(), b_node.stop());
    Ok(())
}

// This test aims to (currently) test how the EVM interacts with forks and reorgs in the context of the mempool deciding which txs it should select
// it does this by:
// 1.) creating a fork with a transfer that would allow an account (recipient2) to afford a storage transaction (& validating this tx is included by the mempool)
// 2.) checking that the mempool function called for the block before this fork would prevent their transaction from being selected
// 3.) re-connecting the peers and ensuring that the correct fork was selected, and the account cannot afford the storage transaction (the funding tx was on the shorter fork)
// This test will probably be expanded in the future - it also includes a set of primitives for managing forks on the EVM/reth side too

#[tokio::test]
async fn heavy3_evm_mempool_fork_recovery_test() -> eyre::Result<()> {
    // Turn on tracing even before the nodes start
    // SAFETY: test code; env var set before other threads spawn.
    unsafe {
        std::env::set_var(
            "RUST_LOG",
            "debug,irys_actors::block_validation=none;irys_p2p::server=none;irys_actors::mining=error",
        );
    }
    initialize_tracing();

    // Configure a test network with accelerated epochs (2 blocks per epoch)
    let num_blocks_in_epoch = 2;
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;
    genesis_config.consensus.get_mut().num_chunks_in_partition = 10;
    genesis_config
        .consensus
        .get_mut()
        .num_chunks_in_recall_range = 2;
    genesis_config.consensus.get_mut().num_partitions_per_slot = irys_types::ReplicaCount::new(1);
    genesis_config.storage.num_writes_before_sync = 1;
    genesis_config
        .consensus
        .get_mut()
        .entropy_packing_iterations = 1_000;
    genesis_config.consensus.get_mut().block_migration_depth = 1;

    // Create signers for the test accounts
    let peer1_signer = genesis_config.new_random_signer();
    let peer2_signer = genesis_config.new_random_signer();
    let rich_account = IrysSigner::random_signer(&genesis_config.consensus_config());
    let recipient1 = IrysSigner::random_signer(&genesis_config.consensus_config());
    let recipient2 = IrysSigner::random_signer(&genesis_config.consensus_config());

    let chain_id = genesis_config.consensus_config().chain_id;

    // Fund genesis accounts for EVM transactions
    genesis_config.consensus.extend_genesis_accounts(vec![(
        rich_account.address(),
        GenesisAccount {
            balance: U256::from(100000000000000000000_u128), // 100 IRYS
            ..Default::default()
        },
    )]);

    // Fund the peer signers for network participation
    genesis_config.fund_genesis_accounts(vec![&peer1_signer, &peer2_signer]);

    // Start the genesis node and wait for packing
    let genesis = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // Setup Reth context for EVM transactions
    let genesis_reth_context = genesis.node_ctx.reth_node_adapter.clone();

    // Initialize peer configs with their keypair/signer
    let peer1_config = genesis.testing_peer_with_signer(&peer1_signer);
    let peer2_config = genesis.testing_peer_with_signer(&peer2_signer);

    // Start the peers
    let peer1 = IrysNodeTest::new(peer1_config.clone())
        .start_with_name("PEER1")
        .await;

    let peer2 = IrysNodeTest::new(peer2_config.clone())
        .start_with_name("PEER2")
        .await;

    // Setup Reth contexts for peers
    let peer1_reth_context = peer1.node_ctx.reth_node_adapter.clone();
    let peer2_reth_context = peer2.node_ctx.reth_node_adapter.clone();

    // ensure recipients have 0 balance
    let recipient1_init_balance = genesis_reth_context
        .get_balance(recipient1.address(), None)
        .await?;
    let recipient2_init_balance = genesis_reth_context
        .get_balance(recipient2.address(), None)
        .await?;
    assert_eq!(recipient1_init_balance, U256::from(0));
    assert_eq!(recipient2_init_balance, U256::from(0));

    // need to stake & pledge peers before they can mine
    let post_wait_stake_commitment =
        async |peer: &IrysNodeTest<IrysNodeCtx>,
               genesis: &IrysNodeTest<IrysNodeCtx>|
               -> eyre::Result<(CommitmentTransaction, CommitmentTransaction)> {
            let stake_tx = peer.post_stake_commitment(None).await?;
            genesis
                .wait_for_mempool(stake_tx.id(), seconds_to_wait)
                .await?;
            let pledge_tx = peer.post_pledge_commitment(None).await?;
            genesis
                .wait_for_mempool(pledge_tx.id(), seconds_to_wait)
                .await?;
            Ok((stake_tx, pledge_tx))
        };

    post_wait_stake_commitment(&peer1, &genesis).await?;
    post_wait_stake_commitment(&peer2, &genesis).await?;

    // Mine a block to get the commitments included
    genesis.mine_block().await.unwrap();

    // Mine another block to perform epoch tasks, and assign partition_hash's to the peers
    genesis.mine_block().await.unwrap();

    // Wait for peers to sync and start packing
    let _block_hash = peer1.wait_until_height(2, seconds_to_wait).await?;
    let _block_hash = peer2.wait_until_height(2, seconds_to_wait).await?;
    peer1.wait_for_packing(seconds_to_wait).await;
    peer2.wait_for_packing(seconds_to_wait).await;

    // Create EVM transactions that will be used in the fork scenario
    let rich_signer: LocalSigner<SigningKey> = rich_account.clone().into();

    // Transaction 1: Send to recipient1 (will be in peer1's fork)
    let evm_tx_req1 = TransactionRequest {
        to: Some(TxKind::Call(recipient1.alloy_address())),
        max_fee_per_gas: Some(20e9 as u128),
        max_priority_fee_per_gas: Some(20e9 as u128),
        gas: Some(21000),
        value: Some(U256::from(1)),
        nonce: Some(1),
        chain_id: Some(chain_id),
        ..Default::default()
    };
    let tx_env1 = TransactionTestContext::sign_tx(rich_signer.clone(), evm_tx_req1).await;
    let signed_tx1: Bytes = tx_env1.encoded_2718().into();

    // Transaction 2: Send to recipient2 (will be in peer2's fork)
    // TODO: remove manual nonce calculations (tricky when dealing with forks...)
    let evm_tx_req2 = TransactionRequest {
        to: Some(TxKind::Call(recipient2.alloy_address())),
        max_fee_per_gas: Some(20e9 as u128),
        max_priority_fee_per_gas: Some(20e9 as u128),
        gas: Some(21000),
        value: Some(U256::from(1000000000000000000_u128)),
        nonce: Some(1),
        chain_id: Some(chain_id),
        ..Default::default()
    };
    let tx_env2 = TransactionTestContext::sign_tx(rich_signer.clone(), evm_tx_req2).await;
    let signed_tx2: Bytes = tx_env2.encoded_2718().into();

    // Shared transaction that should be gossiped to all peers
    let shared_evm_tx_req = TransactionRequest {
        to: Some(TxKind::Call(recipient1.alloy_address())),
        max_fee_per_gas: Some(20e9 as u128),
        max_priority_fee_per_gas: Some(20e9 as u128),
        gas: Some(21000),
        value: Some(U256::from(123)),
        nonce: Some(0),
        chain_id: Some(chain_id),
        ..Default::default()
    };
    let shared_tx_env = TransactionTestContext::sign_tx(rich_signer, shared_evm_tx_req).await;
    let shared_signed_tx: Bytes = shared_tx_env.encoded_2718().into();

    // Inject the shared EVM transaction to genesis node (should gossip to peers)
    genesis_reth_context
        .inject_tx(shared_signed_tx)
        .await
        .expect("shared tx should be accepted");

    peer1
        .wait_for_evm_tx(shared_tx_env.hash(), seconds_to_wait)
        .await?;
    peer2
        .wait_for_evm_tx(shared_tx_env.hash(), seconds_to_wait)
        .await?;

    // mine a block
    let (block, reth_exec_env, _block_txs) = genesis.mine_block_with_payload().await?;

    assert_eq!(reth_exec_env.block().transaction_count(), 1 + 1); // +1 for block reward

    let _block_hash = peer1.wait_until_height(3, seconds_to_wait).await?;
    let _block_hash = peer2.wait_until_height(3, seconds_to_wait).await?;

    peer1
        .wait_for_evm_block(block.evm_block_hash, seconds_to_wait)
        .await?;
    let evm_block = peer1.get_evm_block_by_hash(block.evm_block_hash)?;
    let evm_block2 = peer1.get_evm_block_by_hash2(block.evm_block_hash).await?;
    assert_eq!(evm_block, evm_block2.into());
    assert_eq!(evm_block.body.transactions.len(), 2);

    // ensure the change is there
    let mut expected_recipient1_balance = U256::from(123);
    let mut expected_recipient2_balance = U256::from(0);

    let recipient1_balance = genesis_reth_context
        .get_balance(recipient1.address(), Some(BlockId::latest()))
        .await?;

    let recipient2_balance = genesis_reth_context
        .get_balance(recipient2.address(), None)
        .await?;

    assert_eq!(recipient1_balance, expected_recipient1_balance);
    assert_eq!(recipient2_balance, expected_recipient2_balance);

    // disconnect peers
    let genesis_peers = genesis.disconnect_all_reth_peers().await?;
    let peer1_peers = peer1.disconnect_all_reth_peers().await?;
    let peer2_peers = peer2.disconnect_all_reth_peers().await?;

    let wait_for_evm_tx = async |ctx: &IrysRethNodeAdapter, hash: &B256| -> eyre::Result<()> {
        // wait until the tx shows up
        let rpc = ctx.rpc_server_handle().http_client().unwrap();
        loop {
            match EthApiClient::<TransactionRequest, Transaction, Block, Receipt, Header, Bytes>::transaction_by_hash(
                &rpc, *hash,
            )
            .await?
            {
                Some(_tx) => {
                    return Ok(());
                }
                None => sleep(Duration::from_millis(200)).await,
            }
        }
    };

    peer1_reth_context
        .inject_tx(signed_tx1.clone())
        .await
        .expect("peer1 tx should be accepted");

    wait_for_evm_tx(&peer1_reth_context, tx_env1.hash()).await?;

    expected_recipient1_balance += U256::from(1);

    peer2_reth_context
        .inject_tx(signed_tx2.clone())
        .await
        .expect("peer2 tx should be accepted");

    wait_for_evm_tx(&peer2_reth_context, tx_env2.hash()).await?;

    // Initial balance + received value
    expected_recipient2_balance += U256::from(1000000000000000000_u128);

    // Mine blocks on both peers in parallel to create a fork
    let (result1, result2) = tokio::join!(
        peer1.mine_blocks_without_gossip(1),
        peer2.mine_blocks_without_gossip(1)
    );

    // Fail the test on any error results
    result1?;
    result2?;

    // validate the peer blocks create forks with different EVM transactions

    let peer1_recipient1_balance = peer1_reth_context
        .get_balance(recipient1.address(), None)
        .await?;

    let peer1_recipient2_balance = peer1_reth_context
        .get_balance(recipient2.address(), None)
        .await?;

    let peer2_recipient1_balance = peer2_reth_context
        .get_balance(recipient1.address(), None)
        .await?;

    let peer2_recipient2_balance = peer2_reth_context
        .get_balance(recipient2.address(), None)
        .await?;

    // verify the fork
    assert_eq!(peer1_recipient1_balance, expected_recipient1_balance);
    assert_ne!(peer1_recipient2_balance, expected_recipient2_balance);

    assert_eq!(peer2_recipient2_balance, expected_recipient2_balance);
    assert_ne!(peer2_recipient1_balance, expected_recipient1_balance);

    // reconnect the peers
    genesis.reconnect_all_reth_peers(&genesis_peers);
    peer1.reconnect_all_reth_peers(&peer1_peers);
    peer2.reconnect_all_reth_peers(&peer2_peers);

    // try to insert a storage tx that is only valid on peer2's fork
    // then try to fetch best txs from peer2 once it reorgs to peer1's fork
    // which should fail/not include the TX

    let chunks = [[40; 32], [50; 32], [60; 32]];
    let data: Vec<u8> = chunks.concat();

    // Anchor this storage transaction to the actual genesis block hash instead of H256::zero()
    // Using H256::zero() encodes to base58 "1111.." which is now rejected as an invalid anchor.
    let _peer2_tx = peer2
        .post_data_tx_without_gossip(peer2.node_ctx.genesis_hash, data, &recipient2)
        .await;

    // call get best txs from the mempool

    // Get the block hash at height - 1
    let previous_height = peer2.get_canonical_chain_height().await - 1;
    let previous_block_hash = peer2
        .get_block_by_height_from_index(previous_height, false)?
        .block_hash;

    let best_previous = peer2.get_best_mempool_tx(previous_block_hash).await?;
    // previous block does not have the fund tx, the tx should not be present
    assert_eq!(
        best_previous.submit_tx.len(),
        0,
        "there should not be a storage tx (lack of funding due to changed parent Irys block)"
    );

    // Wait for mempool to stabilize after reconnection
    let (best_current_submit, _, _) = peer2
        .wait_for_mempool_best_txs_shape(1, 0, 0, seconds_to_wait.try_into()?)
        .await?;

    // latest block has the fund tx, so it should be present
    assert_eq!(best_current_submit.len(), 1, "There should be a storage tx");

    // mine another block on peer1, so it's the longest chain (with gossip)
    let height = peer1.get_canonical_chain_height().await;
    peer1.mine_block().await?;
    // peers should be able to sync
    let (genesis_result, p2) = tokio::join!(
        genesis.wait_until_height(height + 1, 20),
        peer2.wait_until_height(height + 1, 20)
    );

    let _block_hash = genesis_result?;
    let _block_hash = p2?;

    // the storage tx shouldn't be in the best mempool txs due to the fork change

    // Wait for mempool to stabilize after fork recovery
    let (best_current_submit, _, _) = peer2
        .wait_for_mempool_best_txs_shape(0, 0, 0, seconds_to_wait.try_into()?)
        .await?;

    assert_eq!(
        best_current_submit.len(),
        0,
        "There shouldn't be a storage tx"
    );

    tokio::join!(genesis.stop(), peer1.stop(), peer2.stop());

    Ok(())
}

/// Consolidated cumulative fee validation across 4 distinct signers on 1 node:
/// - signer 0: enough balance for stake (`0` pledges)
/// - signer 1: zero balance (`0` pledges)
/// - signer 2: enough balance for stake + 1 of 15 pledges
/// - signer 3: enough balance for stake + 4 of 15 pledges
///
/// Block 1 includes all affordable commitments; block 2 funds remaining balances via
/// `rich_signer`; block 3 includes all remaining commitments.
#[test_log::test(tokio::test)]
async fn test_commitment_tx_cumulative_fee_validation() -> eyre::Result<()> {
    use std::collections::HashSet;

    let cases: [(irys_types::U256, u64, u64); 4] = [
        (irys_types::U256::from(20000000000000000000100_u128), 1, 0),
        (irys_types::U256::from(0), 0, 0),
        (
            irys_types::U256::from(20000000000000000000100_u128 + 950000000000000000100_u128),
            2,
            15,
        ),
        (
            irys_types::U256::from(
                20000000000000000000100_u128
                    + 950000000000000000100_u128
                    + 509092394704739255819_u128
                    + 353439005113955754102_u128
                    + 272815859311795815354_u128,
            ),
            5,
            15,
        ),
    ];

    let mut genesis_config = NodeConfig::testing();
    let rich_signer = genesis_config.new_random_signer();
    let signers: Vec<IrysSigner> = (0..cases.len())
        .map(|_| genesis_config.new_random_signer())
        .collect();

    let mut genesis_accounts = vec![(
        rich_signer.address(),
        GenesisAccount {
            balance: U256::MAX,
            ..Default::default()
        },
    )];
    for (signer, (starting_balance, _, _)) in signers.iter().zip(cases.iter()) {
        genesis_accounts.push((
            signer.address(),
            GenesisAccount {
                balance: (*starting_balance).into(),
                ..Default::default()
            },
        ));
    }
    genesis_config
        .consensus
        .extend_genesis_accounts(genesis_accounts);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start()
        .await;
    let config = &genesis_config.consensus_config();

    let mut all_expected_block1 = HashSet::new();
    let mut all_expected_block3 = HashSet::new();
    let mut signer_states: Vec<(&IrysSigner, irys_types::U256, irys_types::U256)> = Vec::new();

    for (signer, &(starting_balance, initial_commitments, total_pledge_count)) in
        signers.iter().zip(cases.iter())
    {
        let mut stake = CommitmentTransaction::new_stake(config, genesis_node.get_anchor().await?);
        signer.sign_commitment(&mut stake)?;

        let mut fee_total = stake.total_cost();
        let mut first_block_commitments = HashSet::new();
        let mut third_block_commitments = HashSet::new();

        if starting_balance >= stake.total_cost() {
            first_block_commitments.insert(stake.id());
        } else {
            third_block_commitments.insert(stake.id());
        }

        let mut commitments = vec![stake];
        for i in 0..total_pledge_count {
            let mut pledge_tx = CommitmentTransaction::new_pledge(
                config,
                genesis_node.get_anchor().await?,
                &i,
                signer.address(),
            )
            .await;
            signer.sign_commitment(&mut pledge_tx)?;
            fee_total += pledge_tx.total_cost();
            if fee_total <= starting_balance {
                first_block_commitments.insert(pledge_tx.id());
            } else {
                third_block_commitments.insert(pledge_tx.id());
            }
            commitments.push(pledge_tx);
        }

        assert_eq!(first_block_commitments.len(), initial_commitments as usize);
        assert_eq!(
            first_block_commitments.len() + third_block_commitments.len(),
            (total_pledge_count + 1) as usize
        );

        all_expected_block1.extend(first_block_commitments);
        all_expected_block3.extend(third_block_commitments);
        signer_states.push((signer, starting_balance, fee_total));

        for commitment in &commitments {
            genesis_node.gossip_commitment_to_node(commitment).await?;
        }
    }

    // Block 1: only affordable commitments should be included
    let block1 = genesis_node.mine_block().await?;
    let block1_tx_ids: HashSet<H256> = block1
        .system_ledgers
        .iter()
        .find(|ledger| ledger.ledger_id == SystemLedger::Commitment as u32)
        .map(|ledger| HashSet::from_iter(ledger.tx_ids.0.iter().copied()))
        .unwrap_or_default();
    assert_eq!(block1_tx_ids, all_expected_block1);

    // Block 2: fund remaining balances for signers that couldn't afford all commitments
    let reth_context = genesis_node.node_ctx.reth_node_adapter.clone();
    let mut old_balances = Vec::new();
    let mut nonce = 0_u64;
    for &(signer, starting_balance, fee_total) in &signer_states {
        let remaining_fees = fee_total.saturating_sub(starting_balance);
        if remaining_fees > irys_types::U256::zero() {
            let old_balance: irys_types::U256 = reth_context
                .get_balance(signer.address(), None)
                .await?
                .into();
            let evm_tx_req = TransactionRequest {
                to: Some(TxKind::Call(signer.address().into())),
                max_fee_per_gas: Some(20_000_000_000),
                max_priority_fee_per_gas: Some(20_000_000_000),
                gas: Some(21_000),
                value: Some(remaining_fees.into()),
                nonce: Some(nonce),
                chain_id: Some(config.chain_id),
                ..Default::default()
            };
            nonce += 1;
            let tx_env =
                TransactionTestContext::sign_tx(rich_signer.clone().into(), evm_tx_req).await;
            reth_context
                .inject_tx(tx_env.encoded_2718().into())
                .await
                .expect("tx should be accepted");
            old_balances.push((signer.address(), old_balance, remaining_fees));
        }
    }

    let block2 = genesis_node.mine_block().await?;
    for (addr, old_balance, remaining_fees) in old_balances {
        let new_balance: irys_types::U256 = reth_context.get_balance(addr, None).await?.into();
        assert_eq!(new_balance, old_balance + remaining_fees);
    }
    let block2_tx_ids: HashSet<H256> = block2
        .system_ledgers
        .iter()
        .find(|ledger| ledger.ledger_id == SystemLedger::Commitment as u32)
        .map(|ledger| HashSet::from_iter(ledger.tx_ids.0.iter().copied()))
        .unwrap_or_default();
    assert!(block2_tx_ids.is_empty());

    // Block 3: all remaining commitments now have sufficient funds
    let block3 = genesis_node.mine_block().await?;
    let block3_tx_ids: HashSet<H256> = block3
        .system_ledgers
        .iter()
        .find(|ledger| ledger.ledger_id == SystemLedger::Commitment as u32)
        .map(|ledger| HashSet::from_iter(ledger.tx_ids.0.iter().copied()))
        .unwrap_or_default();
    assert_eq!(block3_tx_ids, all_expected_block3);

    genesis_node.stop().await;
    Ok(())
}
