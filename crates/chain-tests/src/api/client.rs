//! api client tests

use crate::utils::{IrysNodeTest, coverage_adjusted_timeout};
use irys_api_client::ApiClientExt as _;
use irys_api_client::{ApiClient as _, IrysApiClient, TransactionStatus};
use irys_chain::IrysNodeCtx;
use irys_types::{BlockIndexQuery, IrysTransactionResponse, NodeConfig};
use std::{
    net::{IpAddr, SocketAddr},
    str::FromStr as _,
};
use tracing::debug;

async fn check_get_block_index_endpoint(
    api_client: &IrysApiClient,
    api_address: SocketAddr,
    _ctx: &IrysNodeTest<IrysNodeCtx>,
) {
    api_client
        .get_block_index(
            api_address,
            BlockIndexQuery {
                height: 0,
                limit: 100,
            },
        )
        .await
        .expect("valid get block index response");
}

async fn check_transaction_endpoints(
    api_client: &IrysApiClient,
    api_address: SocketAddr,
    ctx: &IrysNodeTest<IrysNodeCtx>,
) {
    // advance one block
    let _previous_header = ctx.mine_block().await.expect("expected mined block");
    // advance one block, finalizing the previous block
    let _header = ctx.mine_block().await.expect("expected mined block");

    let tx = ctx
        .create_signed_data_tx(&ctx.node_ctx.config.irys_signer(), vec![1, 2, 3])
        .await
        .unwrap();
    let tx_id = tx.header.id;
    let tx_2 = ctx
        .create_signed_data_tx(&ctx.node_ctx.config.irys_signer(), vec![4, 5, 6])
        .await
        .unwrap();
    let tx_2_id = tx_2.header.id;

    // This method doesn't return anything if there's no error
    api_client
        .post_transaction(api_address, tx.header.clone())
        .await
        .expect("valid post transaction response");
    api_client
        .post_transaction(api_address, tx_2.header.clone())
        .await
        .expect("valid post transaction response");

    // advance one block to add the transaction to the block
    let _header = ctx.mine_block().await.expect("expected mined block");

    let retrieved_tx = api_client
        .get_transaction(api_address, tx_id)
        .await
        .expect("valid get transaction response");

    let storage_header = match retrieved_tx {
        IrysTransactionResponse::Storage(header) => header,
        _ => panic!("expected storage transaction response"),
    };

    assert!(storage_header.eq_tx(&tx.header));

    let txs = api_client
        .get_transactions(api_address, &[tx_id, tx_2_id])
        .await
        .expect("valid get transactions response");

    assert_eq!(txs.len(), 2);
    assert!(txs.contains(&IrysTransactionResponse::Storage(tx.header)));
    assert!(txs.contains(&IrysTransactionResponse::Storage(tx_2.header)));
}

async fn check_get_block_endpoint(
    api_client: &IrysApiClient,
    api_address: SocketAddr,
    ctx: &IrysNodeTest<IrysNodeCtx>,
) {
    // advance one block
    let previous_header = ctx.mine_block().await.expect("expected mined block");
    // advance one block, finalizing the previous block
    let _header = ctx.mine_block().await.expect("expected mined block");

    let previous_block_hash = previous_header.block_hash;
    let block = api_client
        .get_block_by_hash(api_address, previous_block_hash, true)
        .await
        .expect("valid get block response");

    assert!(block.is_some());
    debug!("block: {:?}", block);
}

async fn check_info_endpoint(
    api_client: &IrysApiClient,
    api_address: SocketAddr,
    ctx: &IrysNodeTest<IrysNodeCtx>,
) {
    let info = api_client
        .node_info(api_address)
        .await
        .expect("valid get info response");

    assert_eq!(info.chain_id, ctx.node_ctx.config.consensus.chain_id);
}

#[test_log::test(tokio::test)]
async fn api_client_all_endpoints_should_work() {
    let config = NodeConfig::testing();
    let ctx = IrysNodeTest::new_genesis(config).start().await;
    ctx.wait_for_packing(20).await;

    let api_address = SocketAddr::new(
        IpAddr::from_str("127.0.0.1").unwrap(),
        ctx.node_ctx.config.node_config.http.bind_port,
    );
    let api_client = IrysApiClient::new(irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES);

    // Unposted tx: wait_for_promotion must error rather than succeeding silently
    let unposted_tx = ctx
        .create_signed_data_tx(&ctx.node_ctx.config.irys_signer(), vec![7, 8, 9])
        .await
        .unwrap();
    let missing_promo = api_client
        .wait_for_promotion(api_address, unposted_tx.header.id, 3)
        .await;
    assert!(
        missing_promo.is_err(),
        "wait_for_promotion should error for a missing/unposted tx"
    );

    check_transaction_endpoints(&api_client, api_address, &ctx).await;
    check_get_block_endpoint(&api_client, api_address, &ctx).await;
    check_get_block_index_endpoint(&api_client, api_address, &ctx).await;
    check_info_endpoint(&api_client, api_address, &ctx).await;

    // Commitment tx status lifecycle (PENDING -> CONFIRMED|FINALIZED) & GET /v1/txs/{id}
    let anchor = ctx.get_anchor().await.expect("expected anchor");
    let signer = ctx.node_ctx.config.irys_signer();
    let mut pledge_tx = irys_types::CommitmentTransaction::new_pledge(
        &ctx.node_ctx.config.consensus,
        anchor,
        ctx.node_ctx.mempool_pledge_provider.as_ref(),
        signer.address(),
    )
    .await;
    signer
        .sign_commitment(&mut pledge_tx)
        .expect("expected pledge tx to sign");
    let pledge_tx_id = pledge_tx.id();

    api_client
        .post_commitment_transaction(api_address, pledge_tx.clone())
        .await
        .expect("post_commitment_transaction should succeed");

    let status = api_client
        .get_transaction_status(api_address, pledge_tx_id)
        .await
        .expect("get_transaction_status should succeed")
        .expect("status should exist");
    assert!(matches!(status.status, TransactionStatus::Pending));

    let mut commit_status = None;
    for _ in 0..25 {
        let s = api_client
            .get_transaction_status(api_address, pledge_tx_id)
            .await
            .expect("get_transaction_status should succeed")
            .expect("status should exist");

        if matches!(s.status, TransactionStatus::Pending) {
            ctx.mine_block().await.expect("expected mined block");
            continue;
        }

        commit_status = Some(s);
        break;
    }

    let commit_status = commit_status.expect("commitment tx should eventually be included");
    assert!(
        matches!(
            commit_status.status,
            TransactionStatus::Confirmed | TransactionStatus::Finalized
        ),
        "unexpected status: {:?}",
        commit_status
    );
    assert!(commit_status.block_height.is_some());
    assert!(commit_status.confirmations.is_some());

    let fetched = api_client
        .get_transaction(api_address, pledge_tx_id)
        .await
        .expect("get_transaction for commitment");
    match fetched {
        IrysTransactionResponse::Commitment(c) => assert_eq!(c, pledge_tx),
        IrysTransactionResponse::Storage(_) => panic!("expected commitment tx"),
    }

    ctx.stop().await;
}

/// Tests the transaction status API lifecycle (PENDING -> CONFIRMED -> FINALIZED)
/// and verifies that FINALIZED status survives a node restart.
#[test_log::test(tokio::test)]
async fn api_tx_status_finalized_survives_restart() {
    let config = NodeConfig::testing();
    let ctx = IrysNodeTest::new_genesis(config).start().await;
    ctx.wait_for_packing(20).await;

    let api_address = SocketAddr::new(
        IpAddr::from_str("127.0.0.1").unwrap(),
        ctx.node_ctx.config.node_config.http.bind_port,
    );
    let api_client = IrysApiClient::new(irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES);

    // Create and post a transaction
    let tx = ctx
        .create_signed_data_tx(&ctx.node_ctx.config.irys_signer(), vec![1, 2, 3])
        .await
        .unwrap();
    let tx_id = tx.header.id;

    api_client
        .post_transaction(api_address, tx.header.clone())
        .await
        .expect("post_transaction should succeed");

    // Check status immediately after post - should be PENDING with no block_height/confirmations
    let pending_status = api_client
        .get_transaction_status(api_address, tx_id)
        .await
        .expect("get_transaction_status should succeed")
        .expect("status should exist");
    assert!(matches!(pending_status.status, TransactionStatus::Pending));
    assert!(pending_status.block_height.is_none());
    assert!(pending_status.confirmations.is_none());

    // Mine blocks until transaction is included (CONFIRMED or FINALIZED)
    let mut included_status = None;
    for _ in 0..25 {
        ctx.mine_block().await.expect("expected mined block");
        let s = api_client
            .get_transaction_status(api_address, tx_id)
            .await
            .expect("get_transaction_status should succeed")
            .expect("status should exist");

        if matches!(s.status, TransactionStatus::Pending) {
            continue;
        }

        if matches!(
            s.status,
            TransactionStatus::Confirmed | TransactionStatus::Finalized
        ) {
            included_status = Some(s);
            break;
        }
    }
    let included_status = included_status.expect("tx should eventually be included");
    assert!(matches!(
        included_status.status,
        TransactionStatus::Confirmed | TransactionStatus::Finalized
    ));
    let included_height = included_status
        .block_height
        .expect("tx should eventually be included");
    assert!(included_status.confirmations.is_some());
    let migration_depth = ctx.node_ctx.config.consensus.block_migration_depth as u64;

    // Mine enough blocks past migration depth to finalize if still only Confirmed.
    if matches!(included_status.status, TransactionStatus::Confirmed) {
        for _ in 0..(migration_depth * 2) {
            ctx.mine_block().await.expect("expected mined block");
        }
        // Wait for block index to process finalization
        let target_height = included_height + migration_depth;
        ctx.wait_until_block_index_height(target_height, 15)
            .await
            .expect("block index should reach target height");
    } else {
        ctx.wait_until_block_index_height(included_height, 15)
            .await
            .expect("block index should contain already-finalized tx height");
    }

    // Capture status before restart
    let status_before = api_client
        .get_transaction_status(api_address, tx_id)
        .await
        .expect("get_transaction_status should succeed")
        .expect("status should exist");

    assert!(
        matches!(status_before.status, TransactionStatus::Finalized),
        "expected FINALIZED before restart, got {:?}",
        status_before.status
    );
    assert!(status_before.confirmations.is_some());
    let block_height_before = status_before
        .block_height
        .expect("FINALIZED should have block_height");

    // Restart the node
    let ctx = ctx.stop().await.start().await;

    // Get new API address (port may change on restart)
    let api_address = SocketAddr::new(
        IpAddr::from_str("127.0.0.1").unwrap(),
        ctx.node_ctx.config.node_config.http.bind_port,
    );

    // Verify status after restart matches exactly
    let status_after = api_client
        .get_transaction_status(api_address, tx_id)
        .await
        .expect("get_transaction_status should succeed after restart")
        .expect("status should exist after restart");

    assert!(
        matches!(status_after.status, TransactionStatus::Finalized),
        "expected FINALIZED after restart, got {:?}",
        status_after.status
    );
    assert_eq!(
        status_after.block_height.expect("should have block_height"),
        block_height_before,
        "block_height should be identical after restart"
    );

    // Exercise MDBX-only `GET /v1/txs/{id}` lookup (tx is finalized and not in mempool
    // after restart) for both Storage and Commitment variants.
    let fetched_storage = api_client
        .get_transaction(api_address, tx_id)
        .await
        .expect("MDBX-only storage tx lookup should succeed");
    assert!(
        matches!(fetched_storage, IrysTransactionResponse::Storage(ref hdr) if hdr.id == tx_id),
        "expected Storage variant for MDBX-only storage tx, got {fetched_storage:?}"
    );

    let mut commitment_tx = irys_types::CommitmentTransaction::new_stake(
        &ctx.node_ctx.config.consensus,
        irys_types::H256::zero(),
    );
    ctx.node_ctx
        .config
        .irys_signer()
        .sign_commitment(&mut commitment_tx)
        .expect("sign commitment tx");
    let commitment_id = commitment_tx.id();
    {
        use irys_database::db::IrysDatabaseExt as _;
        ctx.node_ctx
            .db
            .update_eyre(|tx| irys_database::insert_commitment_tx(tx, &commitment_tx))
            .expect("insert DB-only commitment tx");
    }
    let fetched_commitment = api_client
        .get_transaction(api_address, commitment_id)
        .await
        .expect("MDBX-only commitment tx lookup should succeed");
    assert!(
        matches!(fetched_commitment, IrysTransactionResponse::Commitment(ref c) if c.id() == commitment_id),
        "expected Commitment variant for MDBX-only commitment tx, got {fetched_commitment:?}"
    );

    ctx.stop().await;
}

/// A CONFIRMED-but-unmigrated transaction reverts to PENDING after a node
/// restart. `included_height` lives only in memory before migration, and the
/// block that included it is never durably persisted pre-migration — so after a
/// restart the mempool restores the tx as pending. Reporting it as CONFIRMED
/// would name a block the node no longer has. (The prior behavior persisted this
/// metadata to the consensus DB at confirmation to fake survival across restart;
/// that write was removed because it let an orphaned row masquerade as canonical
/// in consensus.)
#[test_log::test(tokio::test)]
async fn api_tx_status_reverts_to_pending_after_restart_before_migration() {
    let mut config = NodeConfig::testing();
    // Use a larger migration depth so we can capture CONFIRMED state without risking migration.
    // Must stay <= tx_anchor_expiry_depth (20 in testing config).
    config.consensus.get_mut().block_migration_depth = 20;

    let ctx = IrysNodeTest::new_genesis(config).start().await;
    ctx.wait_for_packing(20).await;

    let api_address = SocketAddr::new(
        IpAddr::from_str("127.0.0.1").unwrap(),
        ctx.node_ctx.config.node_config.http.bind_port,
    );
    let api_client = IrysApiClient::new(irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES);

    // Create and post a transaction
    let tx = ctx
        .create_signed_data_tx(&ctx.node_ctx.config.irys_signer(), vec![1, 2, 3])
        .await
        .unwrap();
    let tx_id = tx.header.id;

    api_client
        .post_transaction(api_address, tx.header.clone())
        .await
        .expect("post_transaction should succeed");

    // Mine blocks until the transaction reaches CONFIRMED
    let mut status_before = None;
    for _ in 0..25 {
        ctx.mine_block().await.expect("expected mined block");
        let s = api_client
            .get_transaction_status(api_address, tx_id)
            .await
            .expect("get_transaction_status should succeed")
            .expect("status should exist");

        if matches!(s.status, TransactionStatus::Confirmed) {
            status_before = Some(s);
            break;
        }
    }

    let status_before = status_before.expect("tx should eventually be CONFIRMED");
    assert!(matches!(status_before.status, TransactionStatus::Confirmed));
    let block_height_before = status_before
        .block_height
        .expect("CONFIRMED should have block_height");

    debug!(
        "Transaction {} is CONFIRMED at block_height {}. Restarting node...",
        tx_id, block_height_before
    );

    // Restart the node — the tx is confirmed but NOT yet migrated to DB
    let ctx = ctx.stop().await.start().await;

    // Get new API address
    let api_address = SocketAddr::new(
        IpAddr::from_str("127.0.0.1").unwrap(),
        ctx.node_ctx.config.node_config.http.bind_port,
    );

    // After restart the confirmed-but-unmigrated tx reverts to PENDING: its
    // block was never durably persisted, so the mempool restores the tx as
    // pending. `block_height_before` named a block the node no longer has.
    let status_after = api_client
        .get_transaction_status(api_address, tx_id)
        .await
        .expect("get_transaction_status should succeed after restart")
        .expect("tx should still be known (restored to mempool) after restart");

    assert!(
        matches!(status_after.status, TransactionStatus::Pending),
        "unmigrated CONFIRMED tx must revert to PENDING after restart (its block \
         is gone); was confirmed at {block_height_before}, got {:?}",
        status_after.status
    );

    ctx.stop().await;
}

/// A promotion that has not yet migrated does NOT survive a node restart: the
/// promoting (Publish) block was never durably persisted, so after restart the
/// tx reverts to un-promoted (restored to the mempool as pending). Re-promoting
/// it afterwards is legitimate recovery, not a double-promotion — the original
/// promotion never became canonical.
///
/// (Previously `promoted_height` was persisted to the consensus DB at
/// confirmation so this state faked survival across restart; that write was
/// removed because it let an orphaned row masquerade as canonical in consensus.
/// The genuine same-chain double-promotion guard — a tx already promoted on the
/// parent's branch cannot be re-promoted — is branch-correct in the producer/
/// validator and covered by their tests.)
#[test_log::test(tokio::test)]
async fn api_promotion_reverts_after_restart_before_migration() {
    let config = NodeConfig::testing();
    let ctx = IrysNodeTest::new_genesis(config).start().await;
    ctx.wait_for_packing(20).await;

    let api_address = SocketAddr::new(
        IpAddr::from_str("127.0.0.1").unwrap(),
        ctx.node_ctx.config.node_config.http.bind_port,
    );
    let api_client = IrysApiClient::new(irys_types::DEFAULT_MAX_PEER_RESPONSE_BYTES);

    // Create a Publish-eligible data tx (with fees), upload chunks, and post header
    let tx = ctx
        .create_signed_data_tx(
            &ctx.node_ctx.config.irys_signer(),
            vec![1, 2, 3, 4, 5, 6, 7, 8],
        )
        .await
        .unwrap();
    let tx_id = tx.header.id;

    api_client
        .upload_chunks(api_address, &tx)
        .await
        .expect("upload_chunks should succeed");

    api_client
        .post_transaction(api_address, tx.header.clone())
        .await
        .expect("post_transaction should succeed");

    // Mine a block so the tx is confirmed in the submit ledger, which triggers
    // ingress proof generation (proofs require block confirmation).
    ctx.mine_block().await.expect("expected mined block");

    // Wait for ingress proofs to be generated after submit ledger confirmation.
    ctx.wait_for_ingress_proofs_no_mining(vec![tx_id], 10)
        .await
        .expect("ingress proofs should be generated");

    // Mine another block to promote from submit to publish ledger.
    ctx.mine_block().await.expect("expected mined block");

    // Wait for the promotion to be reflected in the API
    api_client
        .wait_for_promotion(api_address, tx_id, coverage_adjusted_timeout(100_u64))
        .await
        .expect("tx should be promoted");

    // Confirm the tx is promoted before the restart.
    assert!(
        ctx.get_is_promoted(&tx_id)
            .await
            .expect("promotion state should be queryable"),
        "tx should be promoted before restart"
    );

    // Restart the node. The promoting block was not yet migrated, so it is not
    // durably persisted; the mempool restores the tx as pending with its
    // `promoted_height` gone (`#[serde(skip)]` strips it and the DB never held it
    // pre-migration).
    let ctx = ctx.stop().await.start().await;

    // The promotion did not survive: the tx is no longer reported as promoted.
    // (Re-promotion by subsequent mining would be legitimate recovery, since the
    // original promotion never became canonical — so we do not assert against
    // it; the same-chain double-promotion guard is exercised by the producer/
    // validator branch-correctness tests.)
    assert!(
        !ctx.get_is_promoted(&tx_id)
            .await
            .expect("promotion state should be queryable after restart"),
        "unmigrated promotion must not survive restart (its block is gone)"
    );

    ctx.stop().await;
}
