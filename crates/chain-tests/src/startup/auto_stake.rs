use crate::utils::IrysNodeTest;
use irys_testing_utils::initialize_tracing;
use irys_types::{CommitmentTransaction, NodeConfig, U256, irys::IrysSigner};
use std::sync::Arc;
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
