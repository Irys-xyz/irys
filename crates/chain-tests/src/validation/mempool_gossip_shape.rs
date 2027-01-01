use crate::utils::IrysNodeTest;
use irys_actors::mempool_service::{MempoolServiceMessage, TxIngressError};
use irys_types::{CommitmentTransaction, NodeConfig, SendTraced as _, TxKnownStatus};
use tokio::sync::oneshot;

/// Validate that gossip ingress rejects commitments with wrong value or insufficient fee,
/// does not store them in the mempool, and marks them invalid so re-gossip skips them.
#[test_log::test(tokio::test)]
async fn gossip_rejects_invalid_commitments_and_blacklists() -> eyre::Result<()> {
    let mut genesis_config = NodeConfig::testing();
    let signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&signer]);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start()
        .await;
    let consensus = &genesis_node.cfg.consensus_config();

    // 1. Wrong-value Stake commitment
    {
        let anchor = genesis_node.get_anchor().await?;
        let mut tx = CommitmentTransaction::new_stake(consensus, anchor);
        tx.set_value(consensus.stake_value.amount.saturating_add(1.into()));
        signer.sign_commitment(&mut tx)?;

        let (resp_tx, resp_rx) = oneshot::channel();
        genesis_node.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::IngestCommitmentTxFromGossip(tx.clone(), resp_tx),
        )?;
        let res = resp_rx.await.expect("mempool responded");
        assert!(res.is_err(), "expected gossip to reject invalid value");

        let (exists_tx, exists_rx) = oneshot::channel();
        genesis_node.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::CommitmentTxExists(tx.id(), exists_tx),
        )?;
        let exists = exists_rx
            .await
            .expect("mempool responded")
            .unwrap()
            .is_known_and_valid();
        assert!(!exists, "invalid-value tx must not be stored in mempool");

        let (resp_tx2, resp_rx2) = oneshot::channel();
        genesis_node.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::IngestCommitmentTxFromGossip(tx.clone(), resp_tx2),
        )?;
        let res2 = resp_rx2.await.expect("mempool responded");
        assert!(res2.is_err(), "expected gossip to skip already invalid tx");
    }

    // 2. Insufficient-fee Stake commitment
    {
        let anchor = genesis_node.get_anchor().await?;
        let mut tx = CommitmentTransaction::new_stake(consensus, anchor);
        tx.set_fee(consensus.mempool.commitment_fee.saturating_sub(1));
        signer.sign_commitment(&mut tx)?;

        let (resp_tx, resp_rx) = oneshot::channel();
        genesis_node.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::IngestCommitmentTxFromGossip(tx.clone(), resp_tx),
        )?;
        let res = resp_rx.await.expect("mempool responded");
        assert!(res.is_err(), "expected gossip to reject low-fee commitment");

        let (exists_tx, exists_rx) = oneshot::channel();
        genesis_node.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::CommitmentTxExists(tx.id(), exists_tx),
        )?;
        let exists = exists_rx
            .await
            .expect("mempool responded")
            .unwrap()
            .is_known_and_valid();
        assert!(!exists, "low-fee tx must not be stored in mempool");

        let (resp_tx2, resp_rx2) = oneshot::channel();
        genesis_node.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::IngestCommitmentTxFromGossip(tx.clone(), resp_tx2),
        )?;
        let res2 = resp_rx2.await.expect("mempool responded");
        assert!(res2.is_err(), "expected gossip to skip already invalid tx");
    }

    genesis_node.stop().await;
    Ok(())
}

/// MC-020 regression: an unpaid gossip Stake claiming a huge fee cannot evict
/// funded commitment addresses when `valid_commitment_tx` is at capacity.
#[test_log::test(tokio::test)]
async fn unpaid_gossip_stake_cannot_evict_funded_commitments() -> eyre::Result<()> {
    let mut genesis_config = NodeConfig::testing();
    genesis_config.mempool.max_valid_commitment_addresses = 2;

    let honest_a = genesis_config.new_random_signer();
    let honest_b = genesis_config.new_random_signer();
    let unpaid_attacker = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&honest_a, &honest_b]);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config).start().await;
    let consensus = genesis_node.cfg.consensus_config();
    let anchor = genesis_node.get_anchor().await?;

    let mut stake_a = CommitmentTransaction::new_stake(&consensus, anchor);
    honest_a.sign_commitment(&mut stake_a)?;
    let mut stake_b = CommitmentTransaction::new_stake(&consensus, anchor);
    honest_b.sign_commitment(&mut stake_b)?;

    let stake_a_id = stake_a.id();
    let stake_b_id = stake_b.id();

    // Fill both commitment address slots with funded Stakes.
    genesis_node.ingest_commitment_tx(stake_a).await?;
    genesis_node.ingest_commitment_tx(stake_b).await?;

    // Gossip an unpaid Stake claiming fee = u64::MAX.
    let mut unpaid_stake = CommitmentTransaction::new_stake(&consensus, anchor);
    unpaid_stake.set_fee(u64::MAX);
    unpaid_attacker.sign_commitment(&mut unpaid_stake)?;
    let unpaid_stake_id = unpaid_stake.id();

    let (resp_tx, resp_rx) = oneshot::channel();
    genesis_node.node_ctx.service_senders.mempool.send_traced(
        MempoolServiceMessage::IngestCommitmentTxFromGossip(unpaid_stake, resp_tx),
    )?;
    let res = resp_rx.await.expect("mempool responded");
    assert!(
        matches!(res, Err(TxIngressError::MempoolFull(_))),
        "unpaid gossip stake must be rejected at capacity instead of evicting funded commitments; got {res:?}"
    );

    // Both funded commitments remain live; unpaid attacker tx is absent.
    for (label, tx_id, expected_live) in [
        ("honest_a", stake_a_id, true),
        ("honest_b", stake_b_id, true),
        ("unpaid_attacker", unpaid_stake_id, false),
    ] {
        let (exists_tx, exists_rx) = oneshot::channel();
        genesis_node
            .node_ctx
            .service_senders
            .mempool
            .send_traced(MempoolServiceMessage::CommitmentTxExists(tx_id, exists_tx))?;
        let status = exists_rx
            .await
            .expect("mempool responded")
            .expect("mempool read succeeded");
        assert_eq!(
            matches!(status, TxKnownStatus::Valid),
            expected_live,
            "{label} expected live={expected_live}, got {status:?}"
        );
    }

    genesis_node.stop().await;
    Ok(())
}

/// MC-019 regression: zero-balance gossip Stakes admitted into spare capacity
/// are immediately displaced by equal-value funded Stakes and are evicted from
/// `valid_commitment_tx` on the next block selection rather than locking slots
/// until anchor expiry.
#[test_log::test(tokio::test)]
async fn unpaid_gossip_stake_displaced_by_funded_and_evicted_on_selection() -> eyre::Result<()> {
    let mut genesis_config = NodeConfig::testing();
    genesis_config.mempool.max_valid_commitment_addresses = 2;

    let honest_signer = genesis_config.new_random_signer();
    let attacker_high_fee = genesis_config.new_random_signer();
    let attacker_min_fee = genesis_config.new_random_signer();
    let attacker_overflow = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&honest_signer]);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config).start().await;
    let consensus = genesis_node.cfg.consensus_config();
    let anchor = genesis_node.get_anchor().await?;

    // Fill both spare slots with zero-balance gossip Stakes.
    let mut unpaid_high = CommitmentTransaction::new_stake(&consensus, anchor);
    unpaid_high.set_fee(u64::MAX);
    attacker_high_fee.sign_commitment(&mut unpaid_high)?;

    let mut unpaid_min = CommitmentTransaction::new_stake(&consensus, anchor);
    attacker_min_fee.sign_commitment(&mut unpaid_min)?;

    for tx in [&unpaid_high, &unpaid_min] {
        let (resp_tx, resp_rx) = oneshot::channel();
        genesis_node.node_ctx.service_senders.mempool.send_traced(
            MempoolServiceMessage::IngestCommitmentTxFromGossip(tx.clone(), resp_tx),
        )?;
        resp_rx
            .await
            .expect("mempool responded")
            .expect("unpaid gossip stake accepted into spare capacity");
    }

    // A third unpaid gossip Stake cannot churn the full pool.
    let mut unpaid_extra = CommitmentTransaction::new_stake(&consensus, anchor);
    unpaid_extra.set_fee(u64::MAX);
    attacker_overflow.sign_commitment(&mut unpaid_extra)?;
    let (resp_tx, resp_rx) = oneshot::channel();
    genesis_node.node_ctx.service_senders.mempool.send_traced(
        MempoolServiceMessage::IngestCommitmentTxFromGossip(unpaid_extra, resp_tx),
    )?;
    assert!(matches!(
        resp_rx.await.expect("mempool responded"),
        Err(TxIngressError::MempoolFull(_))
    ));

    // Equal-value honest funded Stake displaces the lowest-claimed unfunded Stake.
    let mut honest_stake = CommitmentTransaction::new_stake(&consensus, anchor);
    honest_signer.sign_commitment(&mut honest_stake)?;
    let honest_stake_id = honest_stake.id();
    genesis_node.ingest_commitment_tx(honest_stake).await?;

    // Mine a block: selector confirms honest_stake and purges the remaining unpaid Stake.
    let block = genesis_node.mine_block().await?;
    assert!(
        block.commitment_tx_ids().contains(&honest_stake_id),
        "honest funded stake must be included in mined block"
    );
    assert!(
        !block.commitment_tx_ids().contains(&unpaid_high.id()),
        "unpaid gossip stake must not be included in mined block"
    );

    // The remaining unpaid Stake must no longer occupy valid_commitment_tx.
    let (exists_tx, exists_rx) = oneshot::channel();
    genesis_node.node_ctx.service_senders.mempool.send_traced(
        MempoolServiceMessage::CommitmentTxExists(unpaid_high.id(), exists_tx),
    )?;
    let status = exists_rx
        .await
        .expect("mempool responded")
        .expect("mempool read succeeded");
    assert!(
        matches!(status, TxKnownStatus::ValidSeen),
        "evicted unpaid stake must be dropped from valid_commitment_tx while retained in recent_valid_tx; got {status:?}"
    );

    // Re-gossiping the same unpaid Stake is skipped and does not re-enter valid_commitment_tx.
    let (resp_tx, resp_rx) = oneshot::channel();
    genesis_node.node_ctx.service_senders.mempool.send_traced(
        MempoolServiceMessage::IngestCommitmentTxFromGossip(unpaid_high.clone(), resp_tx),
    )?;
    assert!(matches!(
        resp_rx.await.expect("mempool responded"),
        Err(TxIngressError::Skipped)
    ));

    genesis_node.stop().await;
    Ok(())
}
