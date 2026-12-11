use alloy_consensus::Transaction as _;
use alloy_core::primitives::FixedBytes;
use alloy_eips::HashOrNumber;
use irys_reth_node_bridge::irys_reth::shadow_tx::{
    ShadowTransaction, TransactionPacket, shadow_tx_topics,
};
use irys_testing_utils::initialize_tracing;
use irys_types::{
    CommitmentTransaction, PledgeDataProvider as _, U256, partition::PartitionAssignment,
};
use reth::providers::{ReceiptProvider as _, TransactionsProvider as _};
use reth::rpc::types::BlockNumberOrTag;
use tokio::time::{Duration, Instant, sleep};

use crate::block_production::unpledge_refund::{
    assert_single_log_for, send_unpledge_all, setup_env, setup_env_with_block_migration_depth,
};
use crate::utils::IrysNodeTest;

/// Two-node scenario exercising the full unstake lifecycle on one shared cluster:
/// 1. Phase A: Submit an unstake commitment while pledges are active -> accepted by mempool,
///    excluded from blocks & epochs while pledges remain active, no balance/treasury changes.
/// 2. Phase B: Unpledge all partitions while that unstake is pending -> unpledges + unstake are
///    included together (fee-only `UNSTAKE_DEBIT`), and the epoch emits `UNPLEDGE_REFUND` +
///    `UNSTAKE` refunds, releasing all assignments and clearing the stake.
/// 3. Phase C: Re-stake the now-unpledged peer (`pledge_count == 0` in the epoch snapshot), then
///    submit a standalone post-epoch unstake -> included alone (`UNSTAKE_DEBIT` with no unpledges)
///    and refunded alone at the next epoch (`UNSTAKE` refund, treasury delta, balance, stake removal).
#[test_log::test(tokio::test)]
async fn heavy_unstake_rejected_while_pledged_then_succeeds_after_unpledge() -> eyre::Result<()> {
    initialize_tracing();

    let num_blocks_in_epoch = 2_u64;
    let seconds_to_wait = 20_usize;
    let (genesis_node, peer_node, peer_addr, initial_assignment, consensus) =
        setup_env(num_blocks_in_epoch, seconds_to_wait).await?;
    let _initial_assignment: PartitionAssignment = initial_assignment;

    let reth_ctx = genesis_node.node_ctx.reth_node_adapter.clone();

    // Collect all pledged partitions - peer starts with active pledges
    let assigned_partitions: Vec<PartitionAssignment> = {
        let sms = peer_node.node_ctx.storage_modules_guard.read();
        sms.iter()
            .filter_map(|sm| sm.partition_assignment())
            .collect()
    };
    assert!(
        !assigned_partitions.is_empty(),
        "Test requires the peer to start with at least one pledged partition"
    );

    // === Phase A: Submit unstake while pledges are still active ===
    let anchor = peer_node.get_anchor().await?;
    let mut unstake_tx = CommitmentTransaction::new_unstake(&consensus, anchor);
    let expected_refund_amount: U256 = unstake_tx.value();
    let signer = peer_node.cfg.signer();
    signer
        .sign_commitment(&mut unstake_tx)
        .expect("sign unstake commitment");
    let expected_irys_ref: FixedBytes<32> = unstake_tx.id().into();

    let head_height = genesis_node.get_canonical_chain_height().await;
    let head_block = genesis_node.get_block_by_height(head_height).await?;
    let balance_before_unstake_attempt = genesis_node
        .get_balance(peer_addr, head_block.evm_block_hash)
        .await;
    let treasury_before_unstake_attempt = head_block.treasury;

    // Submit the unstake transaction (should be accepted by mempool)
    genesis_node.post_commitment_tx(&unstake_tx).await?;
    genesis_node
        .wait_for_mempool(unstake_tx.id(), seconds_to_wait)
        .await?;

    // Mine a block - unstake should NOT be included due to HasActivePledges
    let first_block_after_unstake = genesis_node.mine_block().await?;
    peer_node
        .wait_for_block_at_height(first_block_after_unstake.height, seconds_to_wait)
        .await
        .expect("peer should sync first block after unstake attempt");
    let first_block = genesis_node
        .get_block_by_height(first_block_after_unstake.height)
        .await?;

    assert_commitment_not_in_ledger(
        &first_block,
        unstake_tx.id(),
        "Unstake commitment must NOT be included in block while pledges are active",
    );

    let receipts_first_block = get_block_receipts(
        &genesis_node,
        &reth_ctx,
        first_block.height,
        first_block.evm_block_hash,
        seconds_to_wait,
    )
    .await?;
    assert_no_shadow_tx_log(
        &receipts_first_block,
        &shadow_tx_topics::UNSTAKE_DEBIT,
        peer_addr,
        "First block must not contain UNSTAKE_DEBIT shadow tx while pledges active",
    );

    assert_balance(
        &genesis_node,
        peer_addr,
        first_block.evm_block_hash,
        balance_before_unstake_attempt,
        "Balance must be unchanged when unstake is not included in block",
    )
    .await;

    assert_treasury(
        &genesis_node,
        &first_block,
        treasury_before_unstake_attempt,
        "Treasury must be unchanged when unstake is not included in block",
    );

    assert_no_unstake_in_commitment_snapshot(
        &genesis_node,
        first_block.block_hash,
        peer_addr,
        "Unstake must NOT be present in commitment snapshot (first block) while pledges are active",
    );

    // Advance to first epoch boundary
    let (_mined, first_epoch_height) = genesis_node.mine_until_next_epoch().await?;
    peer_node
        .wait_for_block_at_height(first_epoch_height, seconds_to_wait)
        .await
        .expect("peer to sync first epoch after unstake attempt");
    let first_epoch_block = genesis_node.get_block_by_height(first_epoch_height).await?;

    let receipts_first_epoch = get_block_receipts(
        &genesis_node,
        &reth_ctx,
        first_epoch_block.height,
        first_epoch_block.evm_block_hash,
        seconds_to_wait,
    )
    .await?;
    assert_no_shadow_tx_log(
        &receipts_first_epoch,
        &shadow_tx_topics::UNSTAKE,
        peer_addr,
        "Epoch block must not contain UNSTAKE refund for rejected unstake",
    );

    let epoch_prev = genesis_node
        .get_block_by_height(first_epoch_block.height - 1)
        .await?;
    assert_treasury(
        &genesis_node,
        &first_epoch_block,
        epoch_prev.treasury,
        "Treasury must remain unchanged at epoch when unstake was not processed",
    );

    assert_balance(
        &genesis_node,
        peer_addr,
        first_epoch_block.evm_block_hash,
        balance_before_unstake_attempt,
        "Balance must remain unchanged at epoch when unstake was not processed",
    )
    .await;

    assert_stake_exists_in_epoch(
        &genesis_node,
        peer_addr,
        "Stake must still exist in epoch snapshot after rejected unstake",
    );

    let mempool_unstake = genesis_node
        .get_commitment_tx_from_mempool(&unstake_tx.id())
        .await;
    assert!(
        mempool_unstake.is_ok(),
        "Unstake transaction must remain in mempool after being rejected from blocks"
    );

    // Mine another block and epoch - unstake should continue to be rejected
    let second_block_after_unstake = genesis_node.mine_block().await?;
    peer_node
        .wait_for_block_at_height(second_block_after_unstake.height, seconds_to_wait)
        .await
        .expect("peer to sync second block");
    let second_block = genesis_node
        .get_block_by_height(second_block_after_unstake.height)
        .await?;

    assert_commitment_not_in_ledger(
        &second_block,
        unstake_tx.id(),
        "Unstake must still not be included in subsequent blocks while pledges active",
    );

    assert_no_unstake_in_commitment_snapshot(
        &genesis_node,
        second_block.block_hash,
        peer_addr,
        "Unstake must NOT be present in commitment snapshot while pledges are active",
    );

    let (_mined, second_epoch_height) = genesis_node.mine_until_next_epoch().await?;
    peer_node
        .wait_for_block_at_height(second_epoch_height, seconds_to_wait)
        .await
        .expect("peer to sync second epoch");
    let second_epoch_block = genesis_node
        .get_block_by_height(second_epoch_height)
        .await?;

    let receipts_second_epoch = get_block_receipts(
        &genesis_node,
        &reth_ctx,
        second_epoch_block.height,
        second_epoch_block.evm_block_hash,
        seconds_to_wait,
    )
    .await?;
    assert_no_shadow_tx_log(
        &receipts_second_epoch,
        &shadow_tx_topics::UNSTAKE,
        peer_addr,
        "Second epoch block must also not contain UNSTAKE refund",
    );

    assert_stake_exists_in_epoch(
        &genesis_node,
        peer_addr,
        "Stake must still exist in epoch snapshot after multiple rejection attempts",
    );

    assert_balance(
        &genesis_node,
        peer_addr,
        second_epoch_block.evm_block_hash,
        balance_before_unstake_attempt,
        "Balance must remain unchanged after multiple epochs with rejected unstake",
    )
    .await;

    // === Phase B: Unpledge all partitions, then verify the same unstake succeeds ===
    let balance_before_inclusion = balance_before_unstake_attempt;
    let treasury_before_inclusion = second_epoch_block.treasury;

    let mut unpledge_txs = Vec::with_capacity(assigned_partitions.len());
    let mut total_unpledge_fee = U256::from(0_u64);
    let mut total_unpledge_refund = U256::from(0_u64);
    for assignment in &assigned_partitions {
        let anchor = peer_node.get_anchor().await?;
        let mut unpledge = CommitmentTransaction::new_unpledge(
            &consensus,
            anchor,
            peer_node.node_ctx.mempool_pledge_provider.as_ref(),
            peer_addr,
            assignment.partition_hash,
        )
        .await;
        let signer = peer_node.cfg.signer();
        signer
            .sign_commitment(&mut unpledge)
            .expect("sign unpledge commitment");

        total_unpledge_fee += U256::from(unpledge.fee());
        total_unpledge_refund += unpledge.value();

        genesis_node.post_commitment_tx(&unpledge).await?;
        genesis_node
            .wait_for_mempool(unpledge.id(), seconds_to_wait)
            .await?;
        unpledge_txs.push(unpledge);
    }

    // Mine inclusion block: unpledges (priority 2) clear the pledges in the simulated
    // commitment state, making the already-pending unstake (priority 3) eligible in
    // the same inclusion block.
    let inclusion = genesis_node.mine_block().await?;
    peer_node
        .wait_for_block_at_height(inclusion.height, seconds_to_wait)
        .await
        .expect("peer should sync unpledge+unstake inclusion block");
    let inclusion_block = genesis_node.get_block_by_height(inclusion.height).await?;

    let inclusion_commitments = inclusion_block.commitment_tx_ids();
    for tx in &unpledge_txs {
        assert!(
            inclusion_commitments.contains(&tx.id()),
            "Unpledge commitment {} missing from inclusion block",
            tx.id()
        );
    }
    assert_commitment_in_ledger(
        &inclusion_block,
        unstake_tx.id(),
        "Pending unstake commitment must now be included once unpledges clear pledges",
    );

    let receipts_inclusion = get_block_receipts(
        &genesis_node,
        &reth_ctx,
        inclusion_block.height,
        inclusion_block.evm_block_hash,
        seconds_to_wait,
    )
    .await?;
    let debit_receipt_idx = assert_single_log_for(
        &receipts_inclusion,
        &shadow_tx_topics::UNSTAKE_DEBIT,
        peer_addr,
        "inclusion UNSTAKE_DEBIT",
    );
    assert_no_shadow_tx_log(
        &receipts_inclusion,
        &shadow_tx_topics::UNSTAKE,
        peer_addr,
        "Inclusion block must not emit UNSTAKE refund logs",
    );

    let debit_receipt = &receipts_inclusion[debit_receipt_idx];
    assert!(
        debit_receipt.success,
        "Unstake debit shadow tx must succeed"
    );
    assert_eq!(
        debit_receipt.cumulative_gas_used, 0,
        "Unstake debit shadow tx should not consume gas"
    );

    let txs_inclusion = reth_ctx
        .provider
        .transactions_by_block(HashOrNumber::Hash(inclusion_block.evm_block_hash))?
        .expect("transactions should exist for inclusion block");
    assert_unstake_debit_packet(&txs_inclusion, peer_addr, expected_irys_ref);

    assert_balance(
        &genesis_node,
        peer_addr,
        inclusion_block.evm_block_hash,
        balance_before_inclusion - total_unpledge_fee - U256::from(unstake_tx.fee()),
        "Inclusion block should reduce balance by unpledge + unstake priority fees only",
    )
    .await;
    assert_treasury(
        &genesis_node,
        &inclusion_block,
        treasury_before_inclusion,
        "Treasury must remain unchanged during inclusion block",
    );

    // Advance to epoch and validate unpledge + unstake refunds, treasury delta, and stake removal
    let (_mined, epoch_height) = genesis_node.mine_until_next_epoch().await?;
    peer_node
        .wait_for_block_at_height(epoch_height, seconds_to_wait)
        .await
        .expect("peer to sync unpledge+unstake refund epoch");
    let epoch_block = genesis_node.get_block_by_height(epoch_height).await?;

    let receipts_epoch = get_block_receipts(
        &genesis_node,
        &reth_ctx,
        epoch_block.height,
        epoch_block.evm_block_hash,
        seconds_to_wait,
    )
    .await?;
    let mut unpledge_refund_logs = 0_usize;
    for receipt in &receipts_epoch {
        unpledge_refund_logs += receipt
            .logs
            .iter()
            .filter(|log| log.topics()[0] == *shadow_tx_topics::UNPLEDGE_REFUND)
            .count();
    }
    assert_eq!(
        unpledge_refund_logs,
        unpledge_txs.len(),
        "Expected one UNPLEDGE_REFUND log per drained pledge"
    );

    let refund_receipt_idx = assert_single_log_for(
        &receipts_epoch,
        &shadow_tx_topics::UNSTAKE,
        peer_addr,
        "epoch UNSTAKE refund",
    );
    assert_no_shadow_tx_log(
        &receipts_epoch,
        &shadow_tx_topics::UNSTAKE_DEBIT,
        peer_addr,
        "Epoch block must not contain UNSTAKE_DEBIT logs",
    );

    let refund_receipt = &receipts_epoch[refund_receipt_idx];
    assert!(
        refund_receipt.success,
        "Unstake refund shadow tx must succeed"
    );
    assert_eq!(
        refund_receipt.cumulative_gas_used, 0,
        "Unstake refund shadow tx should not consume gas"
    );

    let epoch_txs = reth_ctx
        .provider
        .transactions_by_block(HashOrNumber::Hash(epoch_block.evm_block_hash))?
        .expect("epoch block should include refund transactions");
    assert_unstake_refund_packet(
        &epoch_txs,
        peer_addr,
        expected_refund_amount,
        expected_irys_ref,
    );

    let epoch_prev = genesis_node
        .get_block_by_height(epoch_block.height - 1)
        .await?;
    assert_treasury(
        &genesis_node,
        &epoch_block,
        epoch_prev.treasury - total_unpledge_refund - expected_refund_amount,
        "Treasury must decrease exactly by total unpledge + unstake refund amounts",
    );

    let expected_final_balance =
        balance_before_inclusion - total_unpledge_fee - U256::from(unstake_tx.fee())
            + total_unpledge_refund
            + expected_refund_amount;
    assert_balance(
        &genesis_node,
        peer_addr,
        epoch_block.evm_block_hash,
        expected_final_balance,
        "Net effect should be -fees at inclusion + full refunds at epoch",
    )
    .await;

    let post_unpledge_assignments =
        wait_for_assignments_released(&peer_node, seconds_to_wait).await;
    assert!(
        post_unpledge_assignments.is_empty(),
        "All capacity assignments must be released after unpledge+unstake epoch"
    );

    let pledge_count_after_unpledge = peer_node
        .node_ctx
        .mempool_pledge_provider
        .as_ref()
        .pledge_count(peer_addr)
        .await;
    assert_eq!(
        pledge_count_after_unpledge, 0,
        "Pledge count must reach zero after unpledge+unstake epoch"
    );

    assert_no_stake_in_epoch(
        &genesis_node,
        peer_addr,
        "Epoch snapshot must remove the stake after refunding",
    );

    // === Phase C: Standalone post-epoch unstake (0 pledges already in epoch snapshot) ===
    {
        let anchor = peer_node.get_anchor().await?;
        let mut restake = CommitmentTransaction::new_stake(&consensus, anchor);
        peer_node
            .cfg
            .signer()
            .sign_commitment(&mut restake)
            .expect("sign restake commitment");
        genesis_node.post_commitment_tx(&restake).await?;
        genesis_node
            .wait_for_mempool(restake.id(), seconds_to_wait)
            .await?;

        let (_mined, restake_epoch_height) = genesis_node.mine_until_next_epoch().await?;
        peer_node
            .wait_for_block_at_height(restake_epoch_height, seconds_to_wait)
            .await
            .expect("peer should sync restake epoch");
        let restake_epoch_block = genesis_node
            .get_block_by_height(restake_epoch_height)
            .await?;
        assert_stake_exists_in_epoch(
            &genesis_node,
            peer_addr,
            "Restake must be active in epoch snapshot before standalone unstake",
        );
        assert_eq!(
            peer_node
                .node_ctx
                .mempool_pledge_provider
                .as_ref()
                .pledge_count(peer_addr)
                .await,
            0,
            "Peer must have 0 pledges in epoch snapshot before standalone unstake"
        );

        let balance_before_standalone = genesis_node
            .get_balance(peer_addr, restake_epoch_block.evm_block_hash)
            .await;
        let treasury_before_standalone = restake_epoch_block.treasury;

        let anchor = peer_node.get_anchor().await?;
        let mut standalone_unstake = CommitmentTransaction::new_unstake(&consensus, anchor);
        peer_node
            .cfg
            .signer()
            .sign_commitment(&mut standalone_unstake)
            .expect("sign standalone unstake");
        let standalone_refund = standalone_unstake.value();
        let standalone_ref: FixedBytes<32> = FixedBytes::from(standalone_unstake.id().0);
        genesis_node.post_commitment_tx(&standalone_unstake).await?;
        genesis_node
            .wait_for_mempool(standalone_unstake.id(), seconds_to_wait)
            .await?;

        // Inclusion block must contain ONLY the standalone unstake (no unpledges).
        let inc = genesis_node.mine_block().await?;
        peer_node
            .wait_for_block_at_height(inc.height, seconds_to_wait)
            .await
            .expect("peer should sync standalone unstake inclusion block");
        let inc_block = genesis_node.get_block_by_height(inc.height).await?;
        assert_eq!(
            inc_block.commitment_tx_ids(),
            vec![standalone_unstake.id()],
            "Standalone unstake inclusion block must contain only the unstake commitment"
        );

        let inc_receipts = get_block_receipts(
            &genesis_node,
            &reth_ctx,
            inc_block.height,
            inc_block.evm_block_hash,
            seconds_to_wait,
        )
        .await?;
        assert_single_log_for(
            &inc_receipts,
            &shadow_tx_topics::UNSTAKE_DEBIT,
            peer_addr,
            "standalone inclusion UNSTAKE_DEBIT",
        );
        assert_no_shadow_tx_log(
            &inc_receipts,
            &shadow_tx_topics::UNSTAKE,
            peer_addr,
            "Standalone inclusion block must not emit UNSTAKE refund logs",
        );
        let inc_txs = reth_ctx
            .provider
            .transactions_by_block(HashOrNumber::Hash(inc_block.evm_block_hash))?
            .expect("transactions should exist for standalone inclusion block");
        assert_unstake_debit_packet(&inc_txs, peer_addr, standalone_ref);
        assert_balance(
            &genesis_node,
            peer_addr,
            inc_block.evm_block_hash,
            balance_before_standalone - U256::from(standalone_unstake.fee()),
            "Standalone inclusion block should charge unstake priority fee only",
        )
        .await;
        assert_treasury(
            &genesis_node,
            &inc_block,
            treasury_before_standalone,
            "Treasury must remain unchanged during standalone unstake inclusion",
        );

        // Next epoch emits the standalone UNSTAKE refund alone and removes the stake.
        let (_mined, refund_epoch_height) = genesis_node.mine_until_next_epoch().await?;
        peer_node
            .wait_for_block_at_height(refund_epoch_height, seconds_to_wait)
            .await
            .expect("peer should sync standalone unstake refund epoch");
        let refund_epoch_block = genesis_node
            .get_block_by_height(refund_epoch_height)
            .await?;
        let refund_receipts = get_block_receipts(
            &genesis_node,
            &reth_ctx,
            refund_epoch_block.height,
            refund_epoch_block.evm_block_hash,
            seconds_to_wait,
        )
        .await?;
        assert_single_log_for(
            &refund_receipts,
            &shadow_tx_topics::UNSTAKE,
            peer_addr,
            "standalone epoch UNSTAKE refund",
        );
        assert_no_shadow_tx_log(
            &refund_receipts,
            &shadow_tx_topics::UNPLEDGE_REFUND,
            peer_addr,
            "Standalone unstake refund epoch must not emit UNPLEDGE_REFUND logs",
        );
        let refund_epoch_txs = reth_ctx
            .provider
            .transactions_by_block(HashOrNumber::Hash(refund_epoch_block.evm_block_hash))?
            .expect("standalone epoch block should include refund tx");
        assert_unstake_refund_packet(
            &refund_epoch_txs,
            peer_addr,
            standalone_refund,
            standalone_ref,
        );
        let refund_epoch_prev = genesis_node
            .get_block_by_height(refund_epoch_block.height - 1)
            .await?;
        assert_treasury(
            &genesis_node,
            &refund_epoch_block,
            refund_epoch_prev.treasury - standalone_refund,
            "Treasury must decrease by exact standalone unstake refund",
        );
        assert_balance(
            &genesis_node,
            peer_addr,
            refund_epoch_block.evm_block_hash,
            balance_before_standalone - U256::from(standalone_unstake.fee()) + standalone_refund,
            "Standalone unstake net effect should be -fee + refund",
        )
        .await;
        assert_no_stake_in_epoch(
            &genesis_node,
            peer_addr,
            "Epoch snapshot must remove stake after standalone refund",
        );
    }

    genesis_node.stop().await;
    peer_node.stop().await;
    Ok(())
}

/// Test scenario where both a pledge and an unstake transaction are submitted to the mempool
/// for a staked account that has NO active pledges (all pledges were previously cleared).
/// Expected behavior:
/// 1. Both transactions are accepted by the mempool
/// 2. When a block is mined, the PLEDGE is included (priority 1) but UNSTAKE is rejected (priority 3)
/// 3. The simulation validation sees the pledge being added, which creates an active pledge that blocks the unstake
/// 4. This demonstrates transaction priority ordering: Pledge (1) < Unstake (3)
#[test_log::test(tokio::test)]
async fn heavy_unstake_rejected_with_pending_pledge() -> eyre::Result<()> {
    initialize_tracing();

    let num_blocks_in_epoch = 2_u64;
    let seconds_to_wait = 20_usize;
    let block_migration_depth = 2_u32;
    let (genesis_node, peer_node, peer_addr, _initial_assignment, consensus) =
        setup_env_with_block_migration_depth(
            num_blocks_in_epoch,
            seconds_to_wait,
            block_migration_depth,
        )
        .await?;
    let peer_signer = peer_node.node_ctx.config.irys_signer();

    let reth_ctx = genesis_node.node_ctx.reth_node_adapter.clone();

    let (_fee, _refund, _unpledges) = send_unpledge_all(
        seconds_to_wait,
        &genesis_node,
        &peer_node,
        consensus.clone(),
        &peer_signer,
        {
            let sms = peer_node.node_ctx.storage_modules_guard.read();
            sms.iter().cloned().collect::<Vec<_>>()
        },
    )
    .await?;
    let (_mined, epoch_height_1) = genesis_node
        .mine_until_next_epoch()
        .await
        .expect("failed to mine until next epoch (first)");
    peer_node
        .wait_for_block_at_height(epoch_height_1, seconds_to_wait)
        .await
        .expect("peer did not sync to epoch_height_1");
    let (_mined, epoch_height_2) = genesis_node
        .mine_until_next_epoch()
        .await
        .expect("failed to mine until next epoch (second)");
    peer_node
        .wait_for_block_at_height(epoch_height_2, seconds_to_wait)
        .await
        .expect("peer did not sync to epoch_height_2");

    // Verify peer has no pledges
    let assigned_partitions: Vec<PartitionAssignment> = {
        let sms = peer_node.node_ctx.storage_modules_guard.read();
        sms.iter()
            .filter_map(|sm| sm.partition_assignment())
            .collect()
    };
    tracing::debug!(?assigned_partitions);
    assert!(
        assigned_partitions.is_empty(),
        "Test requires the peer to have no pledges"
    );

    // Verify peer is staked
    assert_stake_exists_in_epoch(&genesis_node, peer_addr, "Peer must be staked");

    // Verify peer has active pledges
    let pledge_count = peer_node
        .node_ctx
        .mempool_pledge_provider
        .as_ref()
        .pledge_count(peer_addr)
        .await;
    assert!(pledge_count == 0, "Peer must have no active pledges");

    // Submit both pledge and unstake transactions
    let head_height = genesis_node.get_canonical_chain_height().await;
    let head_block = genesis_node.get_block_by_height(head_height).await?;
    let balance_before = genesis_node
        .get_balance(peer_addr, head_block.evm_block_hash)
        .await;
    let treasury_before = head_block.treasury;

    // Create and submit pledge transaction
    let anchor = genesis_node.get_anchor().await?;
    let mut pledge_tx = CommitmentTransaction::new_pledge(
        &consensus,
        anchor,
        peer_node.node_ctx.mempool_pledge_provider.as_ref(),
        peer_addr,
    )
    .await;
    let pledge_value = pledge_tx.value();
    let pledge_fee = pledge_tx.fee();
    peer_signer
        .sign_commitment(&mut pledge_tx)
        .expect("sign pledge commitment");

    tracing::debug!(
        tx.id = ?pledge_tx.id(),
        tx.commitment_type = ?pledge_tx.commitment_type(),
        tx.anchor = ?anchor,
        "Submitting NEW pledge transaction"
    );
    genesis_node.post_commitment_tx(&pledge_tx).await?;

    let pledge_mempool_result = genesis_node
        .wait_for_mempool(pledge_tx.id(), seconds_to_wait)
        .await;
    tracing::debug!(
        tx.pledge_mempool_result = ?pledge_mempool_result,
        "Pledge wait_for_mempool result"
    );
    pledge_mempool_result?;

    // Create and submit unstake transaction
    let mut unstake_tx = CommitmentTransaction::new_unstake(&consensus, anchor);
    let _unstake_value = unstake_tx.value();
    peer_signer
        .sign_commitment(&mut unstake_tx)
        .expect("sign unstake commitment");

    tracing::debug!(
        tx.id = ?unstake_tx.id(),
        tx.commitment_type = ?unstake_tx.commitment_type(),
        tx.anchor = ?anchor,
        "Submitting NEW unstake transaction"
    );
    genesis_node.post_commitment_tx(&unstake_tx).await?;

    let unstake_mempool_result = genesis_node
        .wait_for_mempool(unstake_tx.id(), seconds_to_wait)
        .await;
    tracing::debug!(
        tx.unstake_mempool_result = ?unstake_mempool_result,
        "Unstake wait_for_mempool result"
    );
    unstake_mempool_result?;

    tracing::debug!("Both transactions confirmed in mempool, now mining block");

    // Mine block and verify pledge is included, unstake is NOT
    let block = genesis_node.mine_block().await?;
    let block_header = genesis_node.get_block_by_height(block.height).await?;

    // Assert PLEDGE IS in the commitment ledger
    assert_commitment_in_ledger(
        &block_header,
        pledge_tx.id(),
        "Pledge commitment MUST be included (higher priority than unstake)",
    );

    // Assert UNSTAKE is NOT in the commitment ledger
    assert_commitment_not_in_ledger(
        &block_header,
        unstake_tx.id(),
        "Unstake commitment must NOT be included when pledge is being added in same block",
    );

    // Verify commitment snapshot: unstake should NOT be present
    assert_no_unstake_in_commitment_snapshot(
        &genesis_node,
        block_header.block_hash,
        peer_addr,
        "Unstake must NOT be in commitment snapshot when pledge is being added in same block",
    );

    // Verify shadow transactions
    let receipts = get_block_receipts(
        &genesis_node,
        &reth_ctx,
        block_header.height,
        block_header.evm_block_hash,
        seconds_to_wait,
    )
    .await?;

    // Verify PLEDGE shadow transaction exists
    let pledge_receipt_idx = assert_single_log_for(
        &receipts,
        &shadow_tx_topics::PLEDGE,
        peer_addr,
        "Block must contain PLEDGE shadow tx for included pledge",
    );
    let pledge_receipt = &receipts[pledge_receipt_idx];
    assert!(pledge_receipt.success, "Pledge shadow tx must succeed");

    // No UNSTAKE_DEBIT or UNSTAKE shadow transactions should exist
    assert_no_shadow_tx_log(
        &receipts,
        &shadow_tx_topics::UNSTAKE_DEBIT,
        peer_addr,
        "Block must not contain UNSTAKE_DEBIT when unstake was rejected",
    );
    assert_no_shadow_tx_log(
        &receipts,
        &shadow_tx_topics::UNSTAKE,
        peer_addr,
        "Block must not contain UNSTAKE refund when unstake was rejected",
    );

    // Verify balance and treasury reflect ONLY pledge processing
    // Treasury should increase by pledge value (no unstake refund)
    assert_treasury(
        &genesis_node,
        &block_header,
        treasury_before + pledge_value,
        "Treasury should increase by pledge value only (unstake was rejected)",
    );

    // Balance should decrease by pledge value + pledge fee (no unstake fee charged)
    let expected_balance = balance_before - pledge_value - U256::from(pledge_fee);

    tracing::warn!(
        "balance_before: {:?}, pledge_value={:?}, pledge_fee={:?}",
        balance_before,
        pledge_value,
        pledge_fee
    );

    assert_balance(
        &genesis_node,
        peer_addr,
        block_header.evm_block_hash,
        expected_balance,
        "Balance should decrease by pledge value + fee only (unstake was rejected)",
    )
    .await;

    // Verify peer state after pledge inclusion
    // Peer should still have stake
    assert_stake_exists_in_epoch(
        &genesis_node,
        peer_addr,
        "Peer must still be staked after pledge inclusion",
    );

    // The pledge won't be in epoch snapshot yet (still within the same epoch)
    // It will be in the block's commitment snapshot instead
    let commitment_snapshot = {
        let tree = genesis_node.node_ctx.block_tree_guard.read();
        tree.get_commitment_snapshot(&block_header.block_hash)
            .expect("Block must have commitment snapshot")
    };

    let peer_commitments = commitment_snapshot
        .commitments
        .get(&peer_addr)
        .expect("Peer should have commitments in block's commitment snapshot");

    // Verify the pledge is in the commitment snapshot (not unstake)
    assert!(
        peer_commitments.unstake.is_none(),
        "Unstake should NOT be in commitment snapshot"
    );
    assert_eq!(
        peer_commitments.pledges.len(),
        1,
        "Exactly 1 pledge should be in commitment snapshot"
    );

    // Verify unstake remains in mempool
    let mempool_unstake = genesis_node
        .get_commitment_tx_from_mempool(&unstake_tx.id())
        .await;
    assert!(
        mempool_unstake.is_ok(),
        "Unstake transaction must remain in mempool after being rejected (contextually invalid)"
    );

    // Verify unstake continues to be rejected in next block
    let second_block = genesis_node.mine_block().await?;
    let second_block_header = genesis_node
        .get_block_by_height(second_block.height)
        .await?;

    // Unstake should still NOT be included because pledge is now active
    assert_commitment_not_in_ledger(
        &second_block_header,
        unstake_tx.id(),
        "Unstake must continue to be rejected in subsequent blocks while pledge is active",
    );

    // Verify unstake is NOT in commitment snapshot of second block either
    assert_no_unstake_in_commitment_snapshot(
        &genesis_node,
        second_block_header.block_hash,
        peer_addr,
        "Unstake must NOT be in commitment snapshot of second block while pledge is active",
    );

    // Wait for reth to index the second block before reading account state by EVM hash.
    genesis_node
        .wait_for_reth_marker(
            BlockNumberOrTag::Number(second_block_header.height),
            second_block_header.evm_block_hash,
            seconds_to_wait as u64,
        )
        .await?;

    // Balance should remain at expected_balance (no additional changes from unstake)
    assert_balance(
        &genesis_node,
        peer_addr,
        second_block_header.evm_block_hash,
        expected_balance,
        "Balance should remain unchanged from first block (no unstake processing in second block)",
    )
    .await;

    genesis_node.stop().await;
    peer_node.stop().await;
    Ok(())
}

/// Poll until every partition assignment is gone, or `seconds_to_wait` elapses.
///
/// The bound is monotonic. A wall-clock jump does not shorten or extend it.
async fn wait_for_assignments_released(
    peer: &IrysNodeTest<irys_chain::IrysNodeCtx>,
    seconds_to_wait: usize,
) -> Vec<PartitionAssignment> {
    let deadline = Instant::now() + Duration::from_secs(seconds_to_wait as u64);
    loop {
        let assignments = peer_assignments(peer);
        if assignments.is_empty() || Instant::now() >= deadline {
            return assignments;
        }
        sleep(Duration::from_millis(20)).await;
    }
}

fn peer_assignments(peer: &IrysNodeTest<irys_chain::IrysNodeCtx>) -> Vec<PartitionAssignment> {
    let sms = peer.node_ctx.storage_modules_guard.read();
    sms.iter()
        .filter_map(|sm| sm.partition_assignment())
        .collect()
}

/// Get receipts for a block
async fn get_block_receipts(
    node: &IrysNodeTest<irys_chain::IrysNodeCtx>,
    reth_ctx: &irys_reth_node_bridge::IrysRethNodeAdapter,
    block_height: u64,
    block_hash: FixedBytes<32>,
    seconds_to_wait: usize,
) -> eyre::Result<Vec<reth_ethereum_primitives::Receipt>> {
    node.wait_for_reth_marker(
        BlockNumberOrTag::Number(block_height),
        block_hash,
        seconds_to_wait as u64,
    )
    .await?;

    let poll_interval = Duration::from_millis(200);
    let max_retries = ((seconds_to_wait * 1000) / poll_interval.as_millis() as usize).max(1);

    for retry in 0..=max_retries {
        if let Some(receipts) = reth_ctx
            .provider
            .receipts_by_block(HashOrNumber::Hash(block_hash))?
        {
            return Ok(receipts);
        }

        if retry == max_retries {
            break;
        }
        sleep(poll_interval).await;
    }

    Err(eyre::eyre!(
        "Receipts not found for block {:?} at height {} after {} retries ({}s)",
        block_hash,
        block_height,
        max_retries,
        seconds_to_wait
    ))
}

/// Assert that a specific shadow tx log is NOT present in receipts
fn assert_no_shadow_tx_log(
    receipts: &[reth_ethereum_primitives::Receipt],
    topic: &[u8; 32],
    address: irys_types::IrysAddress,
    context: &str,
) {
    let found = receipts.iter().any(|r| {
        r.logs
            .iter()
            .any(|log| log.topics()[0] == *topic && log.address == address.to_alloy_address())
    });
    assert!(!found, "{}: shadow tx log must NOT be present", context);
}

/// Assert balance equals expected value
async fn assert_balance(
    node: &crate::utils::IrysNodeTest<irys_chain::IrysNodeCtx>,
    address: irys_types::IrysAddress,
    block_hash: FixedBytes<32>,
    expected: U256,
    message: &str,
) {
    let balance = node.get_balance(address, block_hash).await;
    assert_eq!(balance, expected, "{}", message);
}

/// Assert treasury equals `expected` plus the block's own reward share.
///
/// `expected` is the treasury from the parent's treasury and the block's
/// commitments and refunds. From Delta a capacity PoA block also sends part of
/// its reward to the treasury (see `block_reward_treasury_share`), so the
/// helper adds that share. Callers must pass a value built from the direct
/// parent's treasury.
fn assert_treasury(
    node: &crate::utils::IrysNodeTest<irys_chain::IrysNodeCtx>,
    block: &irys_types::IrysBlockHeader,
    expected: U256,
    message: &str,
) {
    let reward_share = crate::utils::block_reward_treasury_share(node, block)
        .expect("block reward treasury share");
    assert_eq!(block.treasury, expected + reward_share, "{}", message);
}

/// Assert commitment is in the block's commitment ledger
fn assert_commitment_in_ledger(
    block: &irys_types::IrysBlockHeader,
    tx_id: irys_types::H256,
    message: &str,
) {
    let commitments = block.commitment_tx_ids();
    assert!(commitments.contains(&tx_id), "{}", message);
}

/// Assert commitment is NOT in the block's commitment ledger
fn assert_commitment_not_in_ledger(
    block: &irys_types::IrysBlockHeader,
    tx_id: irys_types::H256,
    message: &str,
) {
    let commitments = block.commitment_tx_ids();
    assert!(!commitments.contains(&tx_id), "{}", message);
}

/// Assert stake exists for address in canonical epoch snapshot
fn assert_stake_exists_in_epoch(
    node: &crate::utils::IrysNodeTest<irys_chain::IrysNodeCtx>,
    address: irys_types::IrysAddress,
    message: &str,
) {
    let epoch_snapshot = node
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    assert!(
        epoch_snapshot
            .commitment_state
            .stake_commitments
            .contains_key(&address),
        "{}",
        message
    );
}

/// Assert stake does NOT exist for address in canonical epoch snapshot
fn assert_no_stake_in_epoch(
    node: &crate::utils::IrysNodeTest<irys_chain::IrysNodeCtx>,
    address: irys_types::IrysAddress,
    message: &str,
) {
    let epoch_snapshot = node
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    assert!(
        !epoch_snapshot
            .commitment_state
            .stake_commitments
            .contains_key(&address),
        "{}",
        message
    );
}

/// Find and validate UnstakeDebit shadow transaction packet
fn assert_unstake_debit_packet<T: alloy_rpc_types_eth::TransactionTrait>(
    transactions: &[T],
    peer_addr: irys_types::IrysAddress,
    expected_irys_ref: FixedBytes<32>,
) {
    let mut found = false;
    for tx in transactions {
        if let Ok(shadow_tx) = ShadowTransaction::decode(&mut tx.input().as_ref())
            && let Some(TransactionPacket::UnstakeDebit(debit)) = shadow_tx.as_v1()
            && debit.target == peer_addr.to_alloy_address()
        {
            assert_eq!(
                debit.irys_ref, expected_irys_ref,
                "Unstake debit irys_ref must match commitment id"
            );
            found = true;
            break;
        }
    }
    assert!(
        found,
        "Block must contain UNSTAKE_DEBIT packet for address {:?}",
        peer_addr
    );
}

/// Find and validate UnstakeRefund shadow transaction packet
fn assert_unstake_refund_packet<T: alloy_rpc_types_eth::TransactionTrait>(
    transactions: &[T],
    peer_addr: irys_types::IrysAddress,
    expected_amount: U256,
    expected_irys_ref: FixedBytes<32>,
) {
    let mut found = false;
    for tx in transactions {
        if let Ok(shadow_tx) = ShadowTransaction::decode(&mut tx.input().as_ref())
            && let Some(TransactionPacket::UnstakeRefund(increment)) = shadow_tx.as_v1()
            && increment.target == peer_addr.to_alloy_address()
        {
            let expected_amount_alloy: alloy_primitives::U256 = expected_amount.into();
            assert_eq!(
                increment.amount, expected_amount_alloy,
                "Unstake refund amount must equal configured stake value"
            );
            assert_eq!(
                increment.irys_ref, expected_irys_ref,
                "Unstake refund irys_ref must match commitment id"
            );
            found = true;
            break;
        }
    }
    assert!(
        found,
        "Block must contain UNSTAKE refund packet for address {:?}",
        peer_addr
    );
}

/// Assert that unstake is NOT present in block's commitment snapshot
fn assert_no_unstake_in_commitment_snapshot(
    node: &crate::utils::IrysNodeTest<irys_chain::IrysNodeCtx>,
    block_hash: irys_types::BlockHash,
    address: irys_types::IrysAddress,
    message: &str,
) {
    let commitment_snapshot = {
        let tree = node.node_ctx.block_tree_guard.read();
        tree.get_commitment_snapshot(&block_hash)
            .expect("Block must have commitment snapshot")
    };

    if let Some(commitments) = commitment_snapshot.commitments.get(&address) {
        assert!(commitments.unstake.is_none(), "{}", message);
    }
    // If no commitments exist for address, that's also valid
}

/// Test scenario where unpledge transactions for all partitions and an unstake transaction
/// are both submitted to the mempool concurrently while the account has active pledges.
/// Expected behavior:
/// 1. Both unpledge and unstake transactions are accepted by the mempool
/// 2. When mining to the next epoch, both are processed successfully
/// 3. Unpledges are processed (priority 2), clearing all active pledges
/// 4. Unstake is processed (priority 3), removing the stake
/// 5. Treasury decreases by total unpledge refunds + unstake refund
/// 6. Balance increases by total unpledge refunds + unstake refund - fees
/// 7. No storage modules remain assigned (all pledges cleared)
/// 8. User is no longer staked (removed from epoch snapshot)
#[test_log::test(tokio::test)]
async fn heavy_unpledge_and_unstake_concurrent_success_flow() -> eyre::Result<()> {
    initialize_tracing();

    let num_blocks_in_epoch = 2_u64;
    let seconds_to_wait = 20_usize;
    let (genesis_node, peer_node, peer_addr, _initial_assignment, consensus) =
        setup_env(num_blocks_in_epoch, seconds_to_wait).await?;

    let reth_ctx = genesis_node.node_ctx.reth_node_adapter.clone();

    // Collect all capacity assignments so we can drain every active pledge
    let assigned_partitions: Vec<PartitionAssignment> = {
        let sms = peer_node.node_ctx.storage_modules_guard.read();
        sms.iter()
            .filter_map(|sm| sm.partition_assignment())
            .collect()
    };
    assert!(
        !assigned_partitions.is_empty(),
        "Test requires the peer to start with at least one pledged partition"
    );

    let initial_pledge_count = peer_node
        .node_ctx
        .mempool_pledge_provider
        .as_ref()
        .pledge_count(peer_addr)
        .await;
    assert!(
        initial_pledge_count > 0,
        "Peer must have active pledges at start"
    );

    // Verify peer is staked
    assert_stake_exists_in_epoch(&genesis_node, peer_addr, "Peer must be staked");

    let head_height = genesis_node.get_canonical_chain_height().await;
    let head_block = genesis_node.get_block_by_height(head_height).await?;
    let balance_before = genesis_node
        .get_balance(peer_addr, head_block.evm_block_hash)
        .await;

    // Submit all unpledge transactions
    let mut unpledge_txs = Vec::with_capacity(assigned_partitions.len());
    let mut total_unpledge_fee = U256::from(0_u64);
    let mut total_unpledge_refund = U256::from(0_u64);

    for (idx, assignment) in assigned_partitions.iter().enumerate() {
        let anchor = peer_node.get_anchor().await?;
        let pledge_count = initial_pledge_count - (idx as u64);
        let mut unpledge = CommitmentTransaction::new_unpledge(
            &consensus,
            anchor,
            &pledge_count,
            peer_addr,
            assignment.partition_hash,
        )
        .await;
        let signer = peer_node.cfg.signer();
        signer
            .sign_commitment(&mut unpledge)
            .expect("sign unpledge commitment");

        total_unpledge_fee += U256::from(unpledge.fee());
        total_unpledge_refund += unpledge.value();

        genesis_node.post_commitment_tx(&unpledge).await?;
        genesis_node
            .wait_for_mempool(unpledge.id(), seconds_to_wait)
            .await?;
        unpledge_txs.push(unpledge);
    }

    // Submit unstake transaction
    let anchor = peer_node.get_anchor().await?;
    let mut unstake_tx = CommitmentTransaction::new_unstake(&consensus, anchor);
    let unstake_refund_amount: U256 = unstake_tx.value();
    let signer = peer_node.cfg.signer();
    signer
        .sign_commitment(&mut unstake_tx)
        .expect("sign unstake commitment");
    let expected_irys_ref: FixedBytes<32> = unstake_tx.id().into();

    genesis_node.post_commitment_tx(&unstake_tx).await?;
    genesis_node
        .wait_for_mempool(unstake_tx.id(), seconds_to_wait)
        .await?;

    let total_fees = total_unpledge_fee + U256::from(unstake_tx.fee());
    let total_refunds = total_unpledge_refund + unstake_refund_amount;

    // Mine until next epoch - this should process both unpledges and unstake
    let (_mined, epoch_height) = genesis_node.mine_until_next_epoch().await?;
    peer_node
        .wait_for_block_at_height(epoch_height, seconds_to_wait)
        .await
        .expect("peer to sync to epoch");
    let epoch_block = genesis_node.get_block_by_height(epoch_height).await?;

    // Assert epoch block contains UNPLEDGE_REFUND logs
    let receipts_epoch = get_block_receipts(
        &genesis_node,
        &reth_ctx,
        epoch_block.height,
        epoch_block.evm_block_hash,
        seconds_to_wait,
    )
    .await?;
    let mut unpledge_refund_logs = 0_usize;
    let mut unstake_refund_logs = 0_usize;

    for receipt in &receipts_epoch {
        unpledge_refund_logs += receipt
            .logs
            .iter()
            .filter(|log| {
                log.topics()[0] == *shadow_tx_topics::UNPLEDGE_REFUND
                    && log.address == peer_addr.to_alloy_address()
            })
            .count();
        unstake_refund_logs += receipt
            .logs
            .iter()
            .filter(|log| {
                log.topics()[0] == *shadow_tx_topics::UNSTAKE
                    && log.address == peer_addr.to_alloy_address()
            })
            .count();
    }
    assert_eq!(
        unpledge_refund_logs,
        unpledge_txs.len(),
        "Expected one UNPLEDGE_REFUND log per unpledge transaction"
    );
    assert_eq!(
        unstake_refund_logs, 1,
        "Expected exactly one UNSTAKE refund log"
    );

    // Decode and verify unpledge refund packets
    let epoch_txs = reth_ctx
        .provider
        .transactions_by_block(HashOrNumber::Hash(epoch_block.evm_block_hash))?
        .expect("epoch block should have transactions");

    let mut found_unpledge_refunds = 0_usize;
    let mut found_unstake_refund = false;

    for tx in &epoch_txs {
        if let Ok(shadow_tx) = ShadowTransaction::decode(&mut tx.input().as_ref()) {
            if let Some(TransactionPacket::UnpledgeRefund(refund)) = shadow_tx.as_v1() {
                if refund.target == peer_addr.to_alloy_address() {
                    found_unpledge_refunds += 1;
                }
            } else if let Some(TransactionPacket::UnstakeRefund(refund)) = shadow_tx.as_v1()
                && refund.target == peer_addr.to_alloy_address()
            {
                let refund_amount_alloy: alloy_primitives::U256 = unstake_refund_amount.into();
                assert_eq!(
                    refund.amount, refund_amount_alloy,
                    "Unstake refund amount must match stake value"
                );
                assert_eq!(
                    refund.irys_ref, expected_irys_ref,
                    "Unstake refund irys_ref must match commitment id"
                );
                found_unstake_refund = true;
            }
        }
    }
    assert_eq!(
        found_unpledge_refunds,
        unpledge_txs.len(),
        "Must find all unpledge refund packets"
    );
    assert!(
        found_unstake_refund,
        "Must find unstake refund packet in epoch block"
    );

    // Verify treasury decreased by total refunds
    let epoch_prev = genesis_node
        .get_block_by_height(epoch_block.height - 1)
        .await?;
    assert_treasury(
        &genesis_node,
        &epoch_block,
        epoch_prev.treasury - total_refunds,
        "Treasury must decrease by total unpledge refunds + unstake refund",
    );

    // Verify balance increased by refunds minus fees
    let expected_final_balance = balance_before - total_fees + total_refunds;
    assert_balance(
        &genesis_node,
        peer_addr,
        epoch_block.evm_block_hash,
        expected_final_balance,
        "Balance should equal initial - fees + total refunds",
    )
    .await;

    // The epoch block is published before the storage-module task finishes
    // the reset. The assignment stays until that reset returns, so wait for
    // the release instead of reading the guard once.
    let post_epoch_assignments = wait_for_assignments_released(&peer_node, seconds_to_wait).await;
    assert!(
        post_epoch_assignments.is_empty(),
        "All storage modules must be unassigned after unpledge refunds"
    );

    // Verify pledge count is zero
    let pledge_count_after = peer_node
        .node_ctx
        .mempool_pledge_provider
        .as_ref()
        .pledge_count(peer_addr)
        .await;
    assert_eq!(
        pledge_count_after, 0,
        "Pledge count must be zero after unpledge refunds"
    );

    // Verify stake is removed from epoch snapshot
    assert_no_stake_in_epoch(
        &genesis_node,
        peer_addr,
        "Stake must be removed from epoch snapshot after unstake refund",
    );

    genesis_node.stop().await;
    peer_node.stop().await;
    Ok(())
}
