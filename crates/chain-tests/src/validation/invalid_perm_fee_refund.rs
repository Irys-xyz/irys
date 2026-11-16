// These tests create malicious block producers that include invalid PermFeeRefund shadow transactions.
// They verify that blocks are rejected when they contain inappropriate refunds.
use crate::utils::{IrysNodeTest, assert_validation_error, solution_context};
use crate::validation::{send_block_and_read_state, submit_expiry_two_node_setup};
use irys_actors::block_validation::ValidationError;
use irys_actors::{
    BlockProdStrategy, BlockProducerInner, ProductionStrategy, async_trait,
    block_producer::ledger_expiry::LedgerExpiryBalanceDelta,
    shadow_tx_generator::PublishLedgerWithTxs,
};
use irys_reth_node_bridge::irys_reth::shadow_tx::{ShadowTransaction, TransactionPacket};
use irys_types::IrysAddress;
use irys_types::{DataLedger, H256, IrysBlockHeader, NodeConfig, U256};
use reth::rpc::types::TransactionTrait as _;
use std::collections::BTreeMap;
use std::sync::Mutex;

// This test verifies that promotion, and only promotion, stops the perm-fee
// refund when a Submit slot expires. Two txs share the expiring slot 0: one is
// promoted, the other never gets chunks. At the epoch block that settles the
// slot, the honest chain refunds only the unpromoted tx, and both nodes reject
// a block that also refunds the promoted tx.
#[test_log::test(tokio::test)]
pub async fn heavy_block_perm_fee_refund_for_promoted_tx_gets_rejected() -> eyre::Result<()> {
    type PermFeeRefund = (H256, U256, IrysAddress);

    /// Builds the honest block bundle, then adds a refund for the promoted tx.
    /// Every honest settlement output stays, so the extra refund is the only
    /// fault in the block.
    struct ExtraRefundStrategy {
        prod: ProductionStrategy,
        extra_refund: PermFeeRefund,
        honest_refunds: Mutex<Option<Vec<PermFeeRefund>>>,
    }

    #[async_trait::async_trait]
    impl BlockProdStrategy for ExtraRefundStrategy {
        fn inner(&self) -> &BlockProducerInner {
            &self.prod.inner
        }

        async fn get_mempool_txs(
            &self,
            prev_block_header: &IrysBlockHeader,
            block_timestamp: irys_types::UnixTimestampMs,
        ) -> Result<
            irys_actors::block_producer::MempoolTxsBundle,
            irys_actors::tx_selector::TxSelectorError,
        > {
            let mut bundle = self
                .prod
                .get_mempool_txs(prev_block_header, block_timestamp)
                .await?;
            let refunds = &mut bundle.aggregated_miner_fees.user_perm_fee_refunds;
            *self.honest_refunds.lock().expect("honest refund record") = Some(refunds.clone());
            // When the honest producer already refunds the promoted tx, the
            // block stays honest, and the rejection checks below fail.
            if !refunds
                .iter()
                .any(|(tx_id, ..)| *tx_id == self.extra_refund.0)
            {
                refunds.push(self.extra_refund);
                // Honest refunds are in tx-id order.
                refunds.sort_by_key(|(tx_id, ..)| *tx_id);
            }
            Ok(bundle)
        }
    }

    // Two nodes, 5-block epochs, a 2-epoch Submit term, 10-chunk partitions,
    // and twelve single-chunk txs in block 1. The overflow makes a second
    // Submit slot, so slot 0 is not the last slot and expires at
    // `blocks_per_cycle`.
    let setup = submit_expiry_two_node_setup(1).await?;
    let genesis_node = setup.genesis_node;
    let peer_node = setup.peer_node;
    let seconds_to_wait = setup.seconds_to_wait;
    let settlement_height = setup.blocks_per_cycle;
    assert!(
        settlement_height.is_multiple_of(setup.num_blocks_in_epoch),
        "Submit slot 0 must settle at an epoch block"
    );

    // Single-chunk txs take Submit offsets in on-chain order, so the first
    // two txs of the data block sit in slot 0.
    let data_block = genesis_node
        .get_block_by_height(genesis_node.get_canonical_chain_height().await)
        .await?;
    let submit_order = data_block
        .get_data_ledger_tx_ids()
        .unwrap()
        .get(&DataLedger::Submit)
        .cloned()
        .unwrap_or_default();
    assert_eq!(submit_order.len(), setup.txs.len());
    let posted_tx = |tx_id: H256| {
        setup
            .txs
            .iter()
            .find(|tx| tx.header.id == tx_id)
            .cloned()
            .expect("the data block holds only posted txs")
    };
    let promoted_tx = posted_tx(submit_order[0]);
    let unpromoted_tx = posted_tx(submit_order[1]);
    let refund_of = |tx: &irys_types::DataTransaction| -> PermFeeRefund {
        (
            tx.header.id,
            tx.header
                .perm_fee
                .expect("a Submit tx has a perm fee")
                .get(),
            tx.header.signer,
        )
    };
    let promoted_refund = refund_of(&promoted_tx);
    let unpromoted_refund = refund_of(&unpromoted_tx);

    // Promote one tx and require both nodes to observe the promotion.
    genesis_node.upload_chunks(&promoted_tx).await?;
    genesis_node
        .wait_for_ingress_proofs(vec![promoted_tx.header.id], seconds_to_wait)
        .await?;
    let promotion_block = genesis_node.mine_block().await?;
    genesis_node
        .wait_for_promotion(&promoted_tx.header.id, seconds_to_wait)
        .await?;
    peer_node
        .wait_until_height(promotion_block.height, seconds_to_wait)
        .await?;
    peer_node
        .wait_for_promotion(&promoted_tx.header.id, seconds_to_wait)
        .await?;
    assert!(
        promotion_block.height < settlement_height - 1,
        "the promotion must come before the settlement epoch"
    );

    // Advance both nodes to the parent of the settlement epoch block.
    while genesis_node.get_canonical_chain_height().await < settlement_height - 1 {
        genesis_node.mine_block().await?;
    }
    let settlement_parent = genesis_node
        .get_block_by_height(settlement_height - 1)
        .await?;
    assert_eq!(
        genesis_node.get_canonical_chain_height().await,
        settlement_parent.height
    );
    peer_node
        .wait_until_height(settlement_parent.height, seconds_to_wait)
        .await?;
    assert_eq!(
        peer_node
            .get_block_by_height(settlement_parent.height)
            .await?
            .block_hash,
        settlement_parent.block_hash,
        "both nodes must be on the same chain"
    );

    // Both txs are in the Submit slot that the next block settles, so only
    // promotion can make their refunds differ.
    let settlement_parent_snapshot = genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .get_epoch_snapshot(&settlement_parent.block_hash)
        .expect("epoch snapshot of the settlement parent");
    let expired_tx_ids = irys_actors::block_producer::ledger_expiry::expired_submit_tx_ids(
        &settlement_parent_snapshot,
        &settlement_parent,
        settlement_height,
        &genesis_node.node_ctx.config,
        genesis_node
            .node_ctx
            .config
            .consensus
            .hardforks
            .cascade_for_block(settlement_parent.timestamp_secs()),
        genesis_node
            .node_ctx
            .block_producer_inner
            .block_index
            .clone(),
        &genesis_node.node_ctx.block_tree_guard,
        &genesis_node.node_ctx.mempool_guard,
        &genesis_node.node_ctx.db,
    )
    .await?;
    assert!(
        expired_tx_ids.contains(&promoted_tx.header.id)
            && expired_tx_ids.contains(&unpromoted_tx.header.id),
        "both txs must expire at the settlement block, got {expired_tx_ids:?}"
    );

    // Negative check: the settlement block with the honest outputs plus a
    // refund for the promoted tx.
    let block_prod_strategy = ExtraRefundStrategy {
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
        extra_refund: promoted_refund,
        honest_refunds: Mutex::new(None),
    };
    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();
    assert_eq!(block.header().height, settlement_height);
    let honest_refunds = block_prod_strategy
        .honest_refunds
        .lock()
        .expect("honest refund record")
        .clone()
        .expect("the producer built the settlement bundle");
    assert!(
        honest_refunds.contains(&unpromoted_refund),
        "the evil block must keep the honest refund of the unpromoted tx"
    );

    let outcome = send_block_and_read_state(&genesis_node.node_ctx, block.clone(), false).await?;
    assert_validation_error(
        outcome,
        |e| matches!(e, ValidationError::ShadowTransactionInvalid(_)),
        "Genesis should reject block with refund for promoted transaction",
    );
    let outcome = send_block_and_read_state(&peer_node.node_ctx, block.clone(), false).await?;
    assert_validation_error(
        outcome,
        |e| matches!(e, ValidationError::ShadowTransactionInvalid(_)),
        "Peer should reject block with refund for promoted transaction",
    );
    // Shadow validation must stop the peer before it submits the EVM block.
    peer_node
        .assert_evm_block_absent(block.header().evm_block_hash, 2)
        .await?;

    // Positive check: the honest settlement block refunds the unpromoted tx
    // and not the promoted tx, and both nodes accept it.
    let settlement_block = genesis_node.mine_block().await?;
    assert_eq!(settlement_block.height, settlement_height);
    peer_node
        .wait_until_height(settlement_height, seconds_to_wait)
        .await?;
    assert_eq!(
        peer_node
            .get_block_by_height(settlement_height)
            .await?
            .block_hash,
        settlement_block.block_hash,
        "both nodes must accept the honest settlement block"
    );
    let settlement_evm_block = genesis_node
        .wait_for_evm_block(settlement_block.evm_block_hash, seconds_to_wait)
        .await?;
    let refunds: BTreeMap<H256, U256> = settlement_evm_block
        .body
        .transactions
        .into_iter()
        .filter_map(|tx| {
            let shadow_tx = ShadowTransaction::decode(&mut tx.input().as_ref()).ok()?;
            match shadow_tx.as_v1()? {
                TransactionPacket::PermFeeRefund(refund) => Some((
                    H256(refund.irys_ref.into()),
                    U256::from_le_bytes(refund.amount.to_le_bytes()),
                )),
                _ => None,
            }
        })
        .collect();
    assert_eq!(
        refunds.get(&unpromoted_tx.header.id),
        Some(&unpromoted_refund.1),
        "the unpromoted tx must get its perm-fee refund at settlement"
    );
    assert!(
        !refunds.contains_key(&promoted_tx.header.id),
        "the promoted tx must not get a perm-fee refund"
    );

    peer_node.stop().await;
    genesis_node.stop().await;

    Ok(())
}

// This test verifies that blocks are rejected when they contain a PermFeeRefund
// for a transaction that doesn't exist in the ledger.
#[test_log::test(tokio::test)]
pub async fn heavy_block_perm_fee_refund_for_nonexistent_tx_gets_rejected() -> eyre::Result<()> {
    struct PhantomRefundStrategy {
        pub prod: ProductionStrategy,
        pub invalid_refund: (H256, U256, IrysAddress),
    }

    #[async_trait::async_trait]
    impl BlockProdStrategy for PhantomRefundStrategy {
        fn inner(&self) -> &BlockProducerInner {
            &self.prod.inner
        }

        async fn get_mempool_txs(
            &self,
            _prev_block_header: &IrysBlockHeader,
            _block_timestamp: irys_types::UnixTimestampMs,
        ) -> Result<
            irys_actors::block_producer::MempoolTxsBundle,
            irys_actors::tx_selector::TxSelectorError,
        > {
            let user_perm_fee_refunds = vec![self.invalid_refund];

            Ok(irys_actors::block_producer::MempoolTxsBundle {
                commitment_txs: vec![],
                commitment_txs_to_bill: vec![],
                submit_txs: vec![],
                one_year_txs: vec![],
                thirty_day_txs: vec![],
                publish_txs: PublishLedgerWithTxs {
                    txs: vec![],
                    proofs: None,
                    submit_start_offsets: vec![],
                },
                aggregated_miner_fees: LedgerExpiryBalanceDelta {
                    reward_balance_increment: BTreeMap::new(),
                    user_perm_fee_refunds, // But we have a refund!
                },
                commitment_refund_events: vec![],
                unstake_refund_events: vec![],
                epoch_snapshot: irys_domain::dummy_epoch_snapshot(),
            })
        }
    }

    // Configure a test network with accelerated epochs
    let num_blocks_in_epoch = 4;
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;
    genesis_config.consensus.get_mut().block_migration_depth = 2;

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // Spawn a peer node that will receive blocks via gossip
    let peer_config = genesis_node.testing_peer_with_signer(&test_signer);
    let peer_node = IrysNodeTest::new(peer_config).start_with_name("PEER").await;

    // Create a phantom refund for a transaction that doesn't exist
    let phantom_tx_id = H256::random();
    let invalid_refund = (
        phantom_tx_id,
        U256::from(3000), // Arbitrary refund amount
        test_signer.address(),
    );

    let block_prod_strategy = PhantomRefundStrategy {
        invalid_refund,
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // Send block to the Genesis node for validation
    let outcome = send_block_and_read_state(&genesis_node.node_ctx, block.clone(), false).await?;
    assert_validation_error(
        outcome,
        |e| matches!(e, ValidationError::ShadowTransactionInvalid(_)),
        "Genesis should reject block with refund for nonexistent transaction",
    );

    // Send block to the PEER node for validation
    let outcome = send_block_and_read_state(&peer_node.node_ctx, block.clone(), false).await?;
    assert_validation_error(
        outcome,
        |e| matches!(e, ValidationError::ShadowTransactionInvalid(_)),
        "Peer should reject block with refund for nonexistent transaction",
    );

    // Verify the block was NOT submitted to the PEER's reth due to shadow validation failure
    // The new shadow validation sequence should prevent submission of blocks with invalid shadow transactions
    peer_node
        .assert_evm_block_absent(block.header().evm_block_hash, 2)
        .await?;

    // Clean up both nodes
    peer_node.stop().await;
    genesis_node.stop().await;

    Ok(())
}
