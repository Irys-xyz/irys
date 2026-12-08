use super::send_block_and_read_state;
use crate::utils::{IrysNodeTest, assert_validation_error, solution_context};
use irys_actors::{
    BlockProdStrategy, BlockProducerInner, ProductionStrategy, async_trait,
    block_producer::ledger_expiry::LedgerExpiryBalanceDelta,
    block_validation::{PreValidationError, ValidationError},
    shadow_tx_generator::PublishLedgerWithTxs,
};
use irys_config::submodules::StorageSubmodulesConfig;
use irys_types::{
    BoundedFee, DataLedger, DataTransactionHeader, IrysBlockHeader, NodeConfig, U256,
    UnixTimestamp, hardfork_config::Cascade,
};

/// Verifies on a single Cascade-active node:
/// 1. A OneYear (term-ledger) tx carrying `perm_fee = Some(0)` is rejected with
///    `PreValidationError::TermLedgerTxHasPermFee` (folded from `data_tx_pricing.rs`).
/// 2. Multi-tx cumulative balance decrements (`wallet_a`: 2 OneYear + 2 ThirtyDay)
///    and single-tx balance decrement (`wallet_b`: 1 ThirtyDay) match exact `term_fee`s.
#[test_log::test(tokio::test)]
async fn term_ledger_balance_decrement_and_perm_fee_rejection() -> eyre::Result<()> {
    struct EvilTermPermFeeStrategy {
        pub prod: ProductionStrategy,
        pub malicious_tx: DataTransactionHeader,
    }

    #[async_trait::async_trait]
    impl BlockProdStrategy for EvilTermPermFeeStrategy {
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
            Ok(irys_actors::block_producer::MempoolTxsBundle {
                commitment_txs: vec![],
                commitment_txs_to_bill: vec![],
                submit_txs: vec![],
                one_year_txs: vec![self.malicious_tx.clone()],
                thirty_day_txs: vec![],
                publish_txs: PublishLedgerWithTxs {
                    txs: vec![],
                    proofs: None,
                    submit_start_offsets: vec![],
                    recovered_signers: vec![],
                },
                aggregated_miner_fees: LedgerExpiryBalanceDelta::default(),
                commitment_refund_events: vec![],
                unstake_refund_events: vec![],
                epoch_snapshot: irys_domain::dummy_epoch_snapshot(),
            })
        }
    }

    let num_blocks_in_epoch = 2_u64;
    let chunk_size = 32_u64;
    let num_chunks_in_partition = 10_u64;

    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.block_migration_depth = 1;
        c.epoch.num_blocks_in_epoch = num_blocks_in_epoch;
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = num_chunks_in_partition;
        c.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(0),
            one_year_epoch_length: 8,
            thirty_day_epoch_length: 2,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
    });

    // Fund two separate wallets
    let wallet_a = config.new_random_signer();
    let wallet_b = config.new_random_signer();
    config.fund_genesis_accounts(vec![&wallet_a, &wallet_b]);

    let test_node = IrysNodeTest::new_genesis(config);
    StorageSubmodulesConfig::load_for_test(test_node.cfg.base_directory.clone(), 5)?;
    let ctx = test_node.start_and_wait_for_packing("test", 30).await;

    // Mine past cascade activation
    while ctx.get_canonical_chain_height().await <= num_blocks_in_epoch {
        ctx.mine_block().await?;
    }

    // 1. Non-mutating check: OneYear tx carrying perm_fee = Some(0) is rejected
    //    in prevalidation with TermLedgerTxHasPermFee.
    {
        let evil_data = vec![42_u8; 1024];
        let price_info = ctx
            .get_data_price(DataLedger::OneYear, evil_data.len() as u64)
            .await?;
        let mut malicious_tx = wallet_a.create_transaction_with_fees(
            evil_data,
            ctx.get_anchor().await?,
            DataLedger::OneYear,
            price_info.term_fee.into(),
            None,
        )?;
        malicious_tx.header.perm_fee = Some(BoundedFee::zero());
        let malicious_tx = wallet_a.sign_transaction(malicious_tx)?;

        let block_prod_strategy = EvilTermPermFeeStrategy {
            malicious_tx: malicious_tx.header,
            prod: ProductionStrategy {
                inner: ctx.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = block_prod_strategy
            .fully_produce_new_block_without_gossip(&solution_context(&ctx.node_ctx).await?)
            .await?
            .unwrap();
        let outcome = send_block_and_read_state(&ctx.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| {
                matches!(
                    e,
                    ValidationError::PreValidation(
                        PreValidationError::TermLedgerTxHasPermFee { .. }
                    )
                )
            },
            "block with OneYear tx carrying perm_fee=Some(0) must be rejected with TermLedgerTxHasPermFee",
        );
    }

    // 2. Balance decrements: wallet_a posts 2 OneYear + 2 ThirtyDay txs;
    //    wallet_b posts 1 ThirtyDay tx.
    let pre_block = ctx.get_max_difficulty_block();
    let balance_a_before = ctx
        .get_balance(wallet_a.address(), pre_block.evm_block_hash)
        .await;
    let balance_b_before = ctx
        .get_balance(wallet_b.address(), pre_block.evm_block_hash)
        .await;
    assert!(
        balance_a_before > U256::zero(),
        "wallet_a must have a funded balance"
    );
    assert!(
        balance_b_before > U256::zero(),
        "wallet_b must have a funded balance"
    );

    let data = vec![9_u8; 96]; // 3 chunks of 32 bytes
    let data_size = data.len() as u64;
    let mut total_cost_a = U256::zero();

    // wallet_a: 2 OneYear txs
    for i in 0_u8..2 {
        let mut tx_data = data.clone();
        tx_data[0] = i;
        let price = ctx.get_data_price(DataLedger::OneYear, data_size).await?;
        let tx = wallet_a.create_transaction_with_fees(
            tx_data,
            ctx.get_anchor().await?,
            DataLedger::OneYear,
            BoundedFee::new(price.term_fee),
            None,
        )?;
        let tx = wallet_a.sign_transaction(tx)?;
        total_cost_a += tx.header.term_fee.get();
        ctx.ingest_data_tx(tx.header.clone()).await?;
        ctx.wait_for_mempool(tx.header.id, 30).await?;
    }

    // wallet_a: 2 ThirtyDay txs
    for i in 0_u8..2 {
        let mut tx_data = data.clone();
        tx_data[0] = 100 + i;
        let price = ctx.get_data_price(DataLedger::ThirtyDay, data_size).await?;
        let tx = wallet_a.create_transaction_with_fees(
            tx_data,
            ctx.get_anchor().await?,
            DataLedger::ThirtyDay,
            BoundedFee::new(price.term_fee),
            None,
        )?;
        let tx = wallet_a.sign_transaction(tx)?;
        total_cost_a += tx.header.term_fee.get();
        ctx.ingest_data_tx(tx.header.clone()).await?;
        ctx.wait_for_mempool(tx.header.id, 30).await?;
    }

    // wallet_b: 1 ThirtyDay tx
    let mut data_b = data.clone();
    data_b[0] = 42;
    let price_b = ctx.get_data_price(DataLedger::ThirtyDay, data_size).await?;
    let tx_b = wallet_b.create_transaction_with_fees(
        data_b,
        ctx.get_anchor().await?,
        DataLedger::ThirtyDay,
        BoundedFee::new(price_b.term_fee),
        None,
    )?;
    let tx_b = wallet_b.sign_transaction(tx_b)?;
    let cost_b = tx_b.header.term_fee.get();
    ctx.ingest_data_tx(tx_b.header.clone()).await?;
    ctx.wait_for_mempool(tx_b.header.id, 30).await?;

    // Mine a block to include all transactions
    let inclusion_block = ctx.mine_block().await?;

    let balance_a_after = ctx
        .get_balance(wallet_a.address(), inclusion_block.evm_block_hash)
        .await;
    let balance_b_after = ctx
        .get_balance(wallet_b.address(), inclusion_block.evm_block_hash)
        .await;

    let spent_a = balance_a_before - balance_a_after;
    let spent_b = balance_b_before - balance_b_after;

    assert_eq!(
        spent_a, total_cost_a,
        "wallet_a balance should decrease by sum of all term_fees (spent={}, expected={})",
        spent_a, total_cost_a
    );
    assert_eq!(
        spent_b, cost_b,
        "wallet_b balance should decrease by exactly the ThirtyDay term_fee (spent={}, expected={})",
        spent_b, cost_b
    );
    assert!(
        balance_a_after > U256::zero(),
        "wallet_a should still have remaining balance"
    );
    assert!(
        balance_b_after > U256::zero(),
        "wallet_b should still have remaining balance"
    );

    ctx.stop().await;
    Ok(())
}
