//! A signer has at most one stake. A Stake from a signer that is already
//! staked, or that has a pending stake (included earlier in this epoch), is
//! rejected at mempool ingress, skipped by block-producer selection, and
//! rejected by block prevalidation and full validation.

use super::send_block_and_read_state;
use crate::utils::{
    AddTxError, InjectCommitmentsStrategy, IrysNodeTest, assert_validation_error, solution_context,
};
use irys_actors::{
    ProductionStrategy,
    block_discovery::{BlockDiscoveryError, BlockDiscoveryFacade as _},
    block_producer::BlockProdStrategy as _,
    block_validation::ValidationError,
    mempool_service::TxIngressError,
};
use irys_chain::IrysNodeCtx;
use irys_domain::CommitmentSnapshotStatus;
use irys_types::{
    CommitmentTransaction, CommitmentTypeV2, CommitmentValidationError, H256, NodeConfig,
    irys::IrysSigner,
};
use std::sync::Arc;

const NUM_BLOCKS_IN_EPOCH: u64 = 8;
const SECONDS_TO_WAIT: usize = 20;

async fn start_node_with_funded_signer() -> (IrysNodeTest<IrysNodeCtx>, IrysSigner) {
    let mut config = NodeConfig::testing_with_epochs(NUM_BLOCKS_IN_EPOCH as usize);
    config.consensus.get_mut().chunk_size = 32;
    let signer = IrysSigner::random_signer(&config.consensus_config());
    config.fund_genesis_accounts(vec![&signer]);
    let node = IrysNodeTest::new_genesis(config)
        .start_and_wait_for_packing("GENESIS", SECONDS_TO_WAIT)
        .await;
    (node, signer)
}

/// Signs a Stake for `signer`. `fee_increment` makes each stake's id distinct.
fn signed_stake(
    node: &IrysNodeTest<IrysNodeCtx>,
    signer: &IrysSigner,
    anchor: H256,
    fee_increment: u64,
) -> eyre::Result<CommitmentTransaction> {
    let mut stake = CommitmentTransaction::new_stake(&node.node_ctx.config.consensus, anchor);
    stake.set_fee(stake.fee() + fee_increment);
    signer.sign_commitment(&mut stake)?;
    Ok(stake)
}

/// Produces a block that carries exactly `stakes` in its commitment ledger, then
/// checks that block prevalidation and full validation both reject it with
/// `AlreadyStaked`.
async fn assert_block_with_stakes_rejected(
    node: &IrysNodeTest<IrysNodeCtx>,
    mut stakes: Vec<CommitmentTransaction>,
    rejected_stake_id: H256,
) -> eyre::Result<()> {
    stakes.sort();
    let strategy = InjectCommitmentsStrategy {
        txs: stakes,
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

    let prevalidation = strategy
        .inner()
        .block_discovery
        .handle_block(Arc::clone(&block), false)
        .await;
    assert!(
        matches!(
            &prevalidation,
            Err(BlockDiscoveryError::InvalidCommitmentTransaction(msg))
                if msg.contains(&rejected_stake_id.to_string())
        ),
        "prevalidation must reject the second stake, got {prevalidation:?}"
    );

    let outcome = send_block_and_read_state(&node.node_ctx, block, false).await?;
    assert_validation_error(
        outcome,
        |e| {
            matches!(
                e,
                ValidationError::CommitmentSnapshotRejected {
                    tx_id,
                    status: CommitmentSnapshotStatus::AlreadyStaked,
                } if *tx_id == rejected_stake_id
            )
        },
        "full validation must reject the second stake with AlreadyStaked",
    );
    Ok(())
}

/// Verifies on a single node within one epoch:
/// 1. A block carrying two Stakes from the same signer fails prevalidation and full validation (`AlreadyStaked`).
/// 2. With two Stakes in mempool, the producer selects only one of them (`pending_stakes == 1`).
/// 3. With that pending Stake in the epoch, a subsequent Stake from the same signer has
///    `AlreadyStaked` status, is rejected at mempool ingress, and is rejected if forced into a block.
#[test_log::test(tokio::test)]
async fn duplicate_stake_rejected_and_deduplicated() -> eyre::Result<()> {
    let (node, signer) = start_node_with_funded_signer().await;

    // 1. Two Stakes from one signer in the same block -> rejected
    let anchor = node.get_anchor().await?;
    let first_stake = signed_stake(&node, &signer, anchor, 0)?;
    let second_stake = signed_stake(&node, &signer, anchor, 1)?;
    let rejected_stake_id = std::cmp::max(first_stake.clone(), second_stake.clone()).id();
    assert_block_with_stakes_rejected(
        &node,
        vec![first_stake.clone(), second_stake.clone()],
        rejected_stake_id,
    )
    .await?;

    // 2. Post both Stakes to mempool; producer selects exactly one of them
    let stakes = [first_stake, second_stake];
    for stake in &stakes {
        node.post_commitment_tx(stake).await?;
    }
    node.wait_for_mempool_commitment_txs(
        stakes.iter().map(CommitmentTransaction::id).collect(),
        SECONDS_TO_WAIT,
    )
    .await?;

    let mut included_stakes = Vec::new();
    for _ in 0..2 {
        let block = node.mine_block().await?;
        assert!(block.height < NUM_BLOCKS_IN_EPOCH);
        for stake in &stakes {
            if block.commitment_tx_ids().contains(&stake.id()) {
                included_stakes.push(stake.clone());
            }
        }
    }
    assert_eq!(
        included_stakes.len(),
        1,
        "exactly one of the two stakes must be included, got {included_stakes:?}"
    );
    assert_eq!(
        node.get_commitment_snapshot_status(&included_stakes[0]),
        CommitmentSnapshotStatus::Accepted
    );

    let snapshot = node
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_commitment_snapshot();
    let pending_stakes = snapshot
        .get_epoch_commitments()
        .into_iter()
        .filter(|tx| tx.signer() == signer.address())
        .filter(|tx| matches!(tx.commitment_type(), CommitmentTypeV2::Stake))
        .count();
    assert_eq!(pending_stakes, 1);

    // 3. Signer now has a pending stake in this epoch: a new Stake is AlreadyStaked
    let third_stake = signed_stake(&node, &signer, node.get_anchor().await?, 2)?;
    assert_eq!(
        node.get_commitment_snapshot_status(&third_stake),
        CommitmentSnapshotStatus::AlreadyStaked
    );

    let ingress = node.ingest_commitment_tx(third_stake.clone()).await;
    assert!(
        matches!(
            ingress,
            Err(AddTxError::TxIngress(
                TxIngressError::CommitmentValidationError(CommitmentValidationError::AlreadyStaked)
            ))
        ),
        "mempool ingress must reject the second stake, got {ingress:?}"
    );

    assert_block_with_stakes_rejected(&node, vec![third_stake.clone()], third_stake.id()).await?;

    node.stop().await;
    Ok(())
}
