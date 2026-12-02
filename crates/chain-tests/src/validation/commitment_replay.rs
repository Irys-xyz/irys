//! Durable replay protection for commitment transactions in block_discovery
//! prevalidation and full validation, plus producer exclusion and genesis backfill.

use super::send_block_and_read_state;
use crate::utils::{
    InjectCommitmentsStrategy, IrysNodeTest, assert_validation_error, solution_context,
};
use irys_actors::{
    ProductionStrategy,
    block_discovery::{BlockDiscoveryError, BlockDiscoveryFacade as _},
    block_producer::{BlockProdStrategy as _, BlockProductionError},
    block_validation::ValidationError,
};
use irys_database::db::IrysDatabaseExt as _;
use irys_types::{CommitmentTransaction, IrysAddress, NodeConfig, irys::IrysSigner};
use std::sync::Arc;

/// Verifies durable commitment replay and duplicate protection on a single node:
/// 1. At boot, every genesis commitment resolves to `included_height = Some(0)`.
/// 2. After staking `signer1`, including `UpdateRewardAddress`, and finalizing across epochs:
///    - Replaying `update` via `block_discovery.handle_block` -> `DuplicateTransaction`.
///    - Replaying `update` via `send_block_and_read_state` -> `DuplicateCommitmentTransaction`.
///    - `update` stays in `sorted_commitments()`, and normal `mine_block()` at non-epoch height 13
///      excludes it.
/// 3. With `signer2` posting `dup` stake, `InjectCommitmentsStrategy([dup, dup])` fails block
///    assembly with `BlockProductionError::Irrecoverable` containing `"system ledger missing tx"`.
#[test_log::test(tokio::test)]
async fn commitment_replay_and_duplicate_protection() -> eyre::Result<()> {
    let seconds_to_wait = 20;
    let num_blocks_in_epoch = 4;
    let mut config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    config.consensus.get_mut().chunk_size = 32;
    config.consensus.get_mut().block_migration_depth = 1;
    config.consensus.get_mut().block_tree_depth = 3;

    let signer1 = IrysSigner::random_signer(&config.consensus_config());
    let signer2 = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&signer1, &signer2]);

    let node = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // 1. Genesis commitments resolve to included_height 0 after boot
    {
        let genesis = node.get_block_by_height_from_index(0, false)?;
        let genesis_commitment_ids = genesis.commitment_tx_ids().to_vec();
        assert!(
            !genesis_commitment_ids.is_empty(),
            "genesis must carry commitment txs for this regression to be meaningful"
        );
        for id in &genesis_commitment_ids {
            let resolved = node.node_ctx.db.view_eyre(|tx| {
                irys_database::canonical_commitment_included_height(tx, id, u64::MAX)
            })?;
            assert_eq!(
                resolved,
                Some(0),
                "genesis commitment {id} must resolve to included_height 0 after boot"
            );
        }
    }

    // 2. Stake signer1, cross epoch, post UpdateRewardAddress, finalize past depth (height 12)
    let _stake = node.post_stake_commitment_with_signer(&signer1).await?;
    node.mine_blocks(num_blocks_in_epoch).await?;
    node.wait_until_height_confirmed(num_blocks_in_epoch as u64, seconds_to_wait)
        .await?;

    let update: CommitmentTransaction = node
        .post_update_reward_address(&signer1, IrysAddress::random())
        .await?;
    node.wait_for_mempool(update.id(), seconds_to_wait).await?;
    node.mine_blocks(num_blocks_in_epoch * 2).await?;
    node.wait_until_height_confirmed(num_blocks_in_epoch as u64 * 3, seconds_to_wait)
        .await?;

    // Craft a non-epoch block re-including the finalized UpdateRewardAddress
    let replay_block = {
        let strategy = InjectCommitmentsStrategy {
            txs: vec![update.clone()],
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
        block
    };

    // 2a. Prevalidation via block_discovery -> DuplicateTransaction
    {
        let result = node
            .node_ctx
            .block_producer_inner
            .block_discovery
            .handle_block(Arc::clone(&replay_block), false)
            .await;
        assert!(
            matches!(&result, Err(BlockDiscoveryError::DuplicateTransaction(id)) if *id == update.id()),
            "re-included finalized commitment must be rejected as a replay, got {result:?}"
        );
    }

    // 2b. Full validation via send_block_and_read_state -> DuplicateCommitmentTransaction
    {
        let outcome =
            send_block_and_read_state(&node.node_ctx, Arc::clone(&replay_block), false).await?;
        assert_validation_error(
            outcome,
            |e| matches!(e, ValidationError::DuplicateCommitmentTransaction { tx_id } if *tx_id == update.id()),
            "full validation must reject the re-included finalized commitment as a duplicate",
        );
    }

    // 2c. Selection-side exclusion: update is still in sorted_commitments(), yet
    //     non-epoch block 13 mined normally must NOT re-select it.
    {
        let candidates = node
            .node_ctx
            .mempool_guard
            .atomic_state()
            .sorted_commitments()
            .await;
        assert!(
            candidates.iter().any(|c| c.id() == update.id()),
            "finalized UpdateRewardAddress must still be a mempool selection candidate \
             (confirmation stamps included_height but does not evict); got {} candidates",
            candidates.len()
        );

        let block = node.mine_block().await?;
        assert_ne!(
            block.height % 4,
            0,
            "assertion block must be a non-epoch block so commitment selection runs"
        );
        assert!(
            !block.commitment_tx_ids().contains(&update.id()),
            "producer must not re-select a commitment finalized below the reorg floor; \
             block {} at height {} re-included {}",
            block.block_hash,
            block.height,
            update.id()
        );
    }

    // 3. Same-block duplicate commitment ([dup, dup]) rejected during block assembly
    {
        let dup = node.post_stake_commitment_with_signer(&signer2).await?;
        node.wait_for_mempool_commitment_txs(vec![dup.id()], seconds_to_wait)
            .await?;

        let strategy = InjectCommitmentsStrategy {
            txs: vec![dup.clone(), dup],
            prod: ProductionStrategy {
                inner: node.node_ctx.block_producer_inner.clone(),
            },
        };
        node.gossip_disable();
        let production_result = strategy
            .fully_produce_new_block_without_gossip(&solution_context(&node.node_ctx).await?)
            .await;
        node.gossip_enable();

        match production_result {
            Err(BlockProductionError::Irrecoverable { source }) => {
                assert!(
                    source.to_string().contains("system ledger missing tx"),
                    "expected a header/body reconciliation failure on the duplicated commitment, got: {source}"
                );
            }
            Err(other) => panic!(
                "expected an irrecoverable header/body reconciliation error, got a different \
                 BlockProductionError: {other}"
            ),
            Ok(_) => panic!(
                "expected block production to fail on the same-block duplicate before a block is produced"
            ),
        }
    }

    node.stop().await;
    Ok(())
}
