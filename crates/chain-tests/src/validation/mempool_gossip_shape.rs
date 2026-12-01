use crate::utils::IrysNodeTest;
use irys_actors::mempool_service::MempoolServiceMessage;
use irys_types::{CommitmentTransaction, NodeConfig, SendTraced as _};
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
