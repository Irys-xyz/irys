use crate::utils::IrysNodeTest;
use irys_testing_utils::initialize_tracing;
use irys_types::{
    CommitmentTransaction, CommitmentTypeV2, H256, IrysAddress, NodeConfig, U256, irys::IrysSigner,
};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::yield_now;
use tracing::debug;

const AUTO_STAKE_LOG_FILTER: &str = "debug,irys_database=off,irys_actors::storage_module_service=off,trie=off,irys_reth::evm=off,engine::root=off,storage::db::mdbx=off,reth_basic_payload_builder=off,providers::db=off,reth_payload_builder::service=off,irys_actors::mining_bus=off,reth_ethereum_payload_builder=off,provider::static_file=off,engine::persistence=off,provider::storage_writer=off,reth_engine_tree::persistence=off,irys_actors::cache_service=off,irys_vdf=off,irys_actors::vdf_service=off,eth_ethereum_payload_builder=off,reth_node_events::node=off,reth::cli=off,reth_engine_tree::tree=off,irys_actors::ema_service=off,irys_efficient_sampling=off,hyper_util::client::legacy::connect::http=off,hyper_util::client::legacy::pool=off,irys_database::migration::v0_to_v1=off,irys_storage::storage_module=off,actix_server::worker=off,irys::packing::update=off,engine::tree=off,irys_actors::mining=error,payload_builder=off,irys_actors::reth_service=off,irys_actors::packing=off,irys_actors::reth_service=off,irys::packing::progress=off,irys_chain::vdf=off,irys_vdf::vdf_state=off,irys_p2p::peer_list=error";

async fn run_auto_stake_case(
    genesis_node: &IrysNodeTest<irys_chain::IrysNodeCtx>,
    peer_signer: &IrysSigner,
    stake: bool,
    pledges: usize,
    after_epoch: bool,
    seconds_to_wait: u32,
) -> eyre::Result<()> {
    let mut peer_config = genesis_node.testing_peer_with_signer(peer_signer);
    peer_config.stake_pledge_drives = true;

    let mut already_processed_count = 0;
    let from_scratch_expected_count = 4;

    if genesis_node.get_canonical_chain_height().await == 0 {
        let blk = genesis_node.mine_block().await?;
        genesis_node
            .wait_for_block_at_height(blk.height, seconds_to_wait as usize)
            .await?;
    }

    let config = genesis_node.node_ctx.config.consensus.clone();

    if stake {
        let mut stake_tx =
            CommitmentTransaction::new_stake(&config, genesis_node.get_anchor().await?);
        peer_signer.sign_commitment(&mut stake_tx)?;

        genesis_node.post_commitment_tx(&stake_tx).await?;
        debug!("stake: {}", &stake_tx.id());
        already_processed_count += 1;
        genesis_node
            .wait_for_mempool_best_txs_shape(0, 0, already_processed_count, seconds_to_wait)
            .await?;
    }

    if pledges > 0 {
        let mut prev_price = U256::MAX;
        for _idx in 0..pledges {
            let tx = genesis_node
                .post_pledge_commitment_with_signer(peer_signer)
                .await;
            assert!(
                tx.value() < prev_price,
                "the price we pay for a pledge should go down with every tx"
            );
            prev_price = tx.value();
            already_processed_count += 1;
            if stake {
                genesis_node
                    .wait_for_mempool_best_txs_shape(0, 0, already_processed_count, seconds_to_wait)
                    .await?;
            } else {
                yield_now().await
            }
        }
    }

    if after_epoch {
        genesis_node.mine_until_next_epoch().await?;
        genesis_node
            .wait_for_mempool_best_txs_shape(0, 0, 0, seconds_to_wait)
            .await?;
    }

    let tip_height = genesis_node.get_canonical_chain_height().await;
    let tip_block = genesis_node.get_block_by_height(tip_height).await?;

    let peer_node = IrysNodeTest::new(peer_config).start_with_name("PEER").await;

    genesis_node.gossip_block_to_peers(&Arc::new(tip_block))?;
    peer_node
        .wait_for_block_at_height(tip_height, seconds_to_wait as usize)
        .await?;

    genesis_node
        .wait_for_mempool_best_txs_shape(
            0,
            0,
            if after_epoch {
                from_scratch_expected_count - already_processed_count
            } else {
                from_scratch_expected_count
            },
            seconds_to_wait,
        )
        .await?;

    let (_, head_height) = genesis_node.mine_until_next_epoch().await?;
    peer_node
        .wait_for_block_at_height(head_height, seconds_to_wait as usize)
        .await?;

    let peer_assignments = genesis_node.get_partition_assignments(peer_signer.address());
    assert_eq!(peer_assignments.len(), 3);

    peer_node.stop().await;
    Ok(())
}

/// Tests automatic stake & pledge when pre-existing commitments are in the mempool
/// (pre-epoch) across 5 distinct peer signers on 1 shared genesis node:
/// `(stake=false, pledges=0)`, `(true, 0)`, `(true, 1)`, `(true, 2)`, `(true, 3)`.
#[tokio::test]
async fn heavy_test_auto_stake_pledge_pre_epoch() -> eyre::Result<()> {
    // SAFETY: test code; env var set before other threads spawn.
    unsafe { std::env::set_var("RUST_LOG", AUTO_STAKE_LOG_FILTER) };
    initialize_tracing();

    let num_blocks_in_epoch = 3;
    let seconds_to_wait: u32 = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;

    let cases = [(false, 0_usize), (true, 0), (true, 1), (true, 2), (true, 3)];
    let peer_signers: Vec<IrysSigner> = (0..cases.len())
        .map(|_| genesis_config.new_random_signer())
        .collect();
    genesis_config.fund_genesis_accounts(peer_signers.iter());

    let genesis_node = IrysNodeTest::new_genesis(genesis_config)
        .start_and_wait_for_packing("GENESIS", seconds_to_wait as usize)
        .await;

    for (peer_signer, &(stake, pledges)) in peer_signers.iter().zip(cases.iter()) {
        run_auto_stake_case(
            &genesis_node,
            peer_signer,
            stake,
            pledges,
            false,
            seconds_to_wait,
        )
        .await?;
    }

    genesis_node.stop().await;
    Ok(())
}

/// Tests automatic stake & pledge when pre-existing commitments were already confirmed
/// in a prior epoch across 3 distinct peer signers on 1 shared genesis node:
/// `(stake=false, pledges=0)`, `(true, 1)`, `(true, 3)`.
#[tokio::test]
async fn heavy_test_auto_stake_pledge_post_epoch() -> eyre::Result<()> {
    // SAFETY: test code; env var set before other threads spawn.
    unsafe { std::env::set_var("RUST_LOG", AUTO_STAKE_LOG_FILTER) };
    initialize_tracing();

    let num_blocks_in_epoch = 3;
    let seconds_to_wait: u32 = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;

    let cases = [(false, 0_usize), (true, 1), (true, 3)];
    let peer_signers: Vec<IrysSigner> = (0..cases.len())
        .map(|_| genesis_config.new_random_signer())
        .collect();
    genesis_config.fund_genesis_accounts(peer_signers.iter());

    let genesis_node = IrysNodeTest::new_genesis(genesis_config)
        .start_and_wait_for_packing("GENESIS", seconds_to_wait as usize)
        .await;

    for (peer_signer, &(stake, pledges)) in peer_signers.iter().zip(cases.iter()) {
        run_auto_stake_case(
            &genesis_node,
            peer_signer,
            stake,
            pledges,
            true,
            seconds_to_wait,
        )
        .await?;
    }

    genesis_node.stop().await;
    Ok(())
}

type RunningNode = IrysNodeTest<irys_chain::IrysNodeCtx>;

fn drive_count(node: &RunningNode) -> usize {
    node.node_ctx.storage_modules_guard.read().len()
}

async fn post_auto_stake(node: &RunningNode) -> eyre::Result<()> {
    let anchor = node.get_anchor().await?;
    irys_chain::stake_and_pledge(
        &node.node_ctx.config,
        node.node_ctx.block_tree_guard.clone(),
        node.node_ctx.storage_modules_guard.clone(),
        anchor,
        node.node_ctx.mempool_pledge_provider.clone(),
    )
    .await
}

async fn miner_mempool_commitments(node: &RunningNode) -> Vec<CommitmentTransaction> {
    let address = node.cfg.miner_address();
    node.node_ctx
        .mempool_guard
        .atomic_state()
        .sorted_commitments()
        .await
        .into_iter()
        .filter(|tx| tx.signer() == address)
        .collect()
}

fn commitment_ids(txs: &[CommitmentTransaction]) -> HashSet<H256> {
    txs.iter().map(CommitmentTransaction::id).collect()
}

fn assert_one_stake_and_pledge_counts(txs: &[CommitmentTransaction], drives: usize) {
    let mut stakes = 0_usize;
    let mut counts = Vec::new();
    for tx in txs {
        match tx.commitment_type() {
            CommitmentTypeV2::Stake => stakes += 1,
            CommitmentTypeV2::Pledge {
                pledge_count_before_executing,
            } => counts.push(pledge_count_before_executing),
            other => panic!("unexpected commitment {other:?} in {txs:?}"),
        }
    }
    counts.sort_unstable();
    assert_eq!(stakes, 1, "commitments: {txs:?}");
    assert_eq!(
        counts,
        (0..drives as u64).collect::<Vec<_>>(),
        "commitments: {txs:?}"
    );
}

fn snapshot_pledge_count(node: &RunningNode, address: IrysAddress) -> usize {
    node.node_ctx
        .block_tree_guard
        .read()
        .canonical_commitment_snapshot()
        .commitments
        .get(&address)
        .map(|commitments| commitments.pledges.len())
        .unwrap_or(0)
}

fn epoch_pledge_count(node: &RunningNode, address: IrysAddress) -> usize {
    node.node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot()
        .commitment_state
        .pledge_commitments
        .get(&address)
        .map(Vec::len)
        .unwrap_or(0)
}

async fn wait_for_count(
    node: &RunningNode,
    seconds: u64,
    mut count: impl FnMut() -> usize,
    expected: usize,
) -> eyre::Result<()> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
    loop {
        let got = count();
        if got == expected {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            eyre::bail!(
                "pledge count stayed at {got}, expected {expected}; {}",
                node.sync_state_snapshot().await
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn start_funded_peer(
    epochs: Option<usize>,
) -> eyre::Result<(RunningNode, RunningNode, usize)> {
    let mut genesis_config = match epochs {
        Some(epochs) => NodeConfig::testing_with_epochs(epochs),
        None => NodeConfig::testing(),
    };
    if epochs.is_some() {
        genesis_config.consensus.get_mut().chunk_size = 32;
    }
    let signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(std::iter::once(&signer));

    let genesis = if epochs.is_some() {
        IrysNodeTest::new_genesis(genesis_config)
            .start_and_wait_for_packing("GENESIS", 20)
            .await
    } else {
        IrysNodeTest::new_genesis(genesis_config)
            .start_with_name("GENESIS")
            .await
    };

    let mut peer_config = genesis.testing_peer_with_signer(&signer);
    // The startup task must not also post. This test calls `stake_and_pledge` itself.
    peer_config.stake_pledge_drives = false;
    let peer = IrysNodeTest::new(peer_config).start_with_name("PEER").await;
    let drives = drive_count(&peer);
    assert!(
        drives >= 2,
        "the miner needs more than one storage module, got {drives}"
    );
    Ok((genesis, peer, drives))
}

/// Two calls with no block between them post one stake and one pledge per drive.
/// After those are mined, another call before the epoch, and one after the next
/// epoch, post nothing. A call while an unpledge is pending also posts nothing.
#[tokio::test]
async fn heavy_test_auto_stake_posts_one_stake_and_one_pledge_per_drive() -> eyre::Result<()> {
    initialize_tracing();
    let seconds_to_wait = 20_u64;
    let (genesis, peer, drives) = start_funded_peer(Some(4)).await?;
    let address = peer.cfg.miner_address();

    post_auto_stake(&peer).await?;
    post_auto_stake(&peer).await?;
    let posted = miner_mempool_commitments(&peer).await;
    assert_one_stake_and_pledge_counts(&posted, drives);
    let posted_ids = commitment_ids(&posted);

    genesis
        .wait_for_mempool_commitment_txs(
            posted_ids.iter().copied().collect(),
            seconds_to_wait as usize,
        )
        .await?;
    let block = genesis.mine_block().await?;
    peer.wait_for_block_at_height(block.height, seconds_to_wait as usize)
        .await?;
    wait_for_count(
        &peer,
        seconds_to_wait,
        || snapshot_pledge_count(&peer, address),
        drives,
    )
    .await?;
    assert_eq!(
        epoch_pledge_count(&peer, address),
        0,
        "the mined pledges are not in an epoch yet"
    );

    post_auto_stake(&peer).await?;
    let before_epoch = commitment_ids(&miner_mempool_commitments(&peer).await);
    assert!(
        before_epoch.is_subset(&posted_ids),
        "posted new commitments before the epoch: {before_epoch:?}"
    );

    let (_, height) = genesis.mine_until_next_epoch().await?;
    peer.wait_for_block_at_height(height, seconds_to_wait as usize)
        .await?;
    wait_for_count(
        &peer,
        seconds_to_wait,
        || epoch_pledge_count(&peer, address),
        drives,
    )
    .await?;

    post_auto_stake(&peer).await?;
    let after_epoch = commitment_ids(&miner_mempool_commitments(&peer).await);
    assert!(
        after_epoch.is_subset(&posted_ids),
        "posted new commitments after the epoch: {after_epoch:?}"
    );

    // A pledge that the operator is removing is not paid for again.
    let partition_hash = peer
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot()
        .commitment_state
        .pledge_commitments[&address]
        .iter()
        .find_map(|pledge| pledge.partition_hash)
        .expect("the epoch assigns a partition to a pledge");
    let mut unpledge = CommitmentTransaction::new_unpledge(
        &peer.node_ctx.config.consensus,
        peer.get_anchor().await?,
        peer.node_ctx.mempool_pledge_provider.as_ref(),
        address,
        partition_hash,
    )
    .await;
    peer.cfg.signer().sign_commitment(&mut unpledge)?;
    peer.post_commitment_tx(&unpledge).await?;
    let with_unpledge = commitment_ids(&miner_mempool_commitments(&peer).await);
    assert!(with_unpledge.contains(&unpledge.id()));

    post_auto_stake(&peer).await?;
    assert_eq!(
        commitment_ids(&miner_mempool_commitments(&peer).await),
        with_unpledge,
        "posted new commitments while an unpledge is pending"
    );

    peer.stop().await;
    genesis.stop().await;
    Ok(())
}

/// Pledges already in the mempool, one short of the drive count, are counted.
/// Only the missing pledge is posted.
#[tokio::test]
async fn heavy_test_auto_stake_posts_only_the_missing_pledge() -> eyre::Result<()> {
    initialize_tracing();
    let (genesis, peer, drives) = start_funded_peer(None).await?;

    peer.post_stake_commitment(None).await?;
    for _ in 0..(drives - 1) {
        peer.post_pledge_commitment(None).await?;
    }

    post_auto_stake(&peer).await?;
    let txs = miner_mempool_commitments(&peer).await;
    assert_one_stake_and_pledge_counts(&txs, drives);

    peer.stop().await;
    genesis.stop().await;
    Ok(())
}

/// A pending unstake means the address is leaving. Nothing else is posted.
/// The unstake is in the mempool, not yet in a commitment snapshot: a stake in
/// the mempool makes the unstake valid before either transaction is mined.
#[tokio::test]
async fn heavy_test_auto_stake_posts_nothing_while_unstake_is_pending() -> eyre::Result<()> {
    initialize_tracing();
    let (genesis, peer, _drives) = start_funded_peer(None).await?;

    let stake = peer.post_stake_commitment(None).await?;
    let anchor = peer.get_anchor().await?;
    let mut unstake = CommitmentTransaction::new_unstake(&peer.node_ctx.config.consensus, anchor);
    peer.cfg.signer().sign_commitment(&mut unstake)?;
    peer.post_commitment_tx(&unstake).await?;

    post_auto_stake(&peer).await?;
    let txs = miner_mempool_commitments(&peer).await;
    assert_eq!(
        commitment_ids(&txs),
        HashSet::from([stake.id(), unstake.id()]),
        "commitments: {txs:?}"
    );

    peer.stop().await;
    genesis.stop().await;
    Ok(())
}
