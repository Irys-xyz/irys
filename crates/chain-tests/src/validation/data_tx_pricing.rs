use super::send_block_and_read_state;
use crate::utils::{
    IrysNodeTest, assert_validation_error, gossip_data_tx_to_node, solution_context,
};
use irys_actors::{
    BlockProdStrategy, BlockProducerInner, ProductionStrategy, async_trait,
    block_producer::ledger_expiry::LedgerExpiryBalanceDelta,
    block_validation::{PreValidationError, ValidationError},
    shadow_tx_generator::PublishLedgerWithTxs,
};
use irys_domain::BlockTreeReadGuard;
use irys_types::IngressProofsList;
use irys_types::storage_pricing::{
    Amount, calculate_perm_fee_from_config, calculate_term_fee_from_config,
};
use irys_types::{
    Config, DataLedger, DataTransactionHeader, IrysBlockHeader, NodeConfig, OracleConfig, U256,
    UnixTimestamp,
};
use rust_decimal_macros::dec;
use std::sync::Arc;

/// Copy every producer handle. `AtomicU32` is not `Clone`, so the streak starts at zero.
/// These tests build a one-shot producer and never share a streak with the node.
fn cloned_producer_inner(source: &BlockProducerInner, config: Config) -> BlockProducerInner {
    BlockProducerInner {
        config,
        db: source.db.clone(),
        block_discovery: source.block_discovery.clone(),
        mining_broadcaster: source.mining_broadcaster.clone(),
        service_senders: source.service_senders.clone(),
        reward_curve: source.reward_curve.clone(),
        vdf_steps_guard: source.vdf_steps_guard.clone(),
        block_tree_guard: source.block_tree_guard.clone(),
        mempool_guard: source.mempool_guard.clone(),
        price_oracle: source.price_oracle.clone(),
        reth_payload_builder: source.reth_payload_builder.clone(),
        reth_provider: source.reth_provider.clone(),
        consensus_engine_handle: source.consensus_engine_handle.clone(),
        block_index: source.block_index.clone(),
        reth_node_adapter: source.reth_node_adapter.clone(),
        chunk_ingress_state: source.chunk_ingress_state.clone(),
        tx_path_fail_streak: std::sync::atomic::AtomicU32::new(0),
        recall_window_cache: Arc::clone(&source.recall_window_cache),
    }
}

/// Ensures that during full block validation, data transaction pricing rejects
/// both insufficient `perm_fee` (default validator config) and insufficient `term_fee`.
#[test_log::test(tokio::test)]
async fn block_insufficient_fees_get_rejected() -> eyre::Result<()> {
    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
        pub malicious_tx: DataTransactionHeader,
    }

    #[async_trait::async_trait]
    impl BlockProdStrategy for EvilBlockProdStrategy {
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
                submit_txs: vec![self.malicious_tx.clone()],
                one_year_txs: vec![],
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

    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing();
    genesis_config.consensus.get_mut().chunk_size = 32;

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.mine_block().await?;

    let genesis_block_prod = &genesis_node.node_ctx.block_producer_inner;
    let mut evil_config = genesis_node.node_ctx.config.node_config.clone();
    zero_ingress_proof_reward(evil_config.consensus.get_mut());

    // 1. Insufficient perm_fee (50% of expected) -> PreValidation(InsufficientPermFee) | ShadowTransactionInvalid
    {
        let data = vec![42_u8; 1024];
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await?;

        let insufficient_perm_fee = price_info.perm_fee / U256::from(2);
        let malicious_tx = test_signer.create_transaction_with_fees(
            data,
            genesis_node.get_anchor().await?,
            DataLedger::Publish,
            price_info.term_fee.into(),
            Some(insufficient_perm_fee.into()),
        )?;
        let malicious_tx = test_signer.sign_transaction(malicious_tx)?;

        let block_prod_strategy = EvilBlockProdStrategy {
            malicious_tx: malicious_tx.header.clone(),
            prod: ProductionStrategy {
                inner: Arc::new(cloned_producer_inner(
                    genesis_block_prod,
                    Config::new_with_random_peer_id(evil_config.clone()),
                )),
            },
        };
        let (block, _, _) = block_prod_strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();

        gossip_data_tx_to_node(&genesis_node, &malicious_tx.header).await?;
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| {
                matches!(
                    e,
                    ValidationError::PreValidation(PreValidationError::InsufficientPermFee { .. })
                        | ValidationError::ShadowTransactionInvalid(_)
                )
            },
            "block with insufficient perm_fee should be rejected",
        );
    }

    // 2. Insufficient term_fee (50% of expected) -> PreValidation(InsufficientTermFee)
    {
        let data = vec![7_u8; 2048];
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await?;

        let wrong_term_fee = price_info.term_fee / U256::from(2);
        let malicious_tx = test_signer.create_transaction_with_fees(
            data,
            genesis_node.get_anchor().await?,
            DataLedger::Publish,
            wrong_term_fee.into(),
            Some(price_info.perm_fee.into()),
        )?;
        let malicious_tx = test_signer.sign_transaction(malicious_tx)?;

        let block_prod_strategy = EvilBlockProdStrategy {
            malicious_tx: malicious_tx.header.clone(),
            prod: ProductionStrategy {
                inner: Arc::new(cloned_producer_inner(
                    genesis_block_prod,
                    Config::new_with_random_peer_id(evil_config),
                )),
            },
        };
        let (block, _, _) = block_prod_strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();

        gossip_data_tx_to_node(&genesis_node, &malicious_tx.header).await?;
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| {
                matches!(
                    e,
                    ValidationError::PreValidation(PreValidationError::InsufficientTermFee { .. })
                )
            },
            "block with insufficient term_fee should be rejected",
        );
    }

    genesis_node.stop().await;
    Ok(())
}

/// Deterministic companion to `block_insufficient_fees_get_rejected`.
///
/// Configures the **validator's** consensus with zero ingress proof reward so
/// the shadow-tx path cannot reject a non-zero-but-insufficient perm_fee, making
/// `data_txs_are_valid` (`PreValidation(InsufficientPermFee)`) the sole rejection path.
#[test_log::test(tokio::test)]
async fn block_insufficient_perm_fee_pre_validation_only() -> eyre::Result<()> {
    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
        pub malicious_tx: DataTransactionHeader,
    }

    #[async_trait::async_trait]
    impl BlockProdStrategy for EvilBlockProdStrategy {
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
                submit_txs: vec![self.malicious_tx.clone()],
                one_year_txs: vec![],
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

    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing();
    genesis_config.consensus.get_mut().chunk_size = 32;
    zero_ingress_proof_reward(genesis_config.consensus.get_mut());

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.mine_block().await?;

    let data = vec![42_u8; 1024];
    let data_size = data.len() as u64;
    let price_info = genesis_node
        .get_data_price(DataLedger::Publish, data_size)
        .await?;

    let insufficient_perm_fee = price_info.perm_fee / U256::from(2);
    let malicious_tx = test_signer.create_transaction_with_fees(
        data,
        genesis_node.get_anchor().await?,
        DataLedger::Publish,
        price_info.term_fee.into(),
        Some(insufficient_perm_fee.into()),
    )?;
    let malicious_tx = test_signer.sign_transaction(malicious_tx)?;

    let genesis_block_prod = &genesis_node.node_ctx.block_producer_inner;
    let evil_config = genesis_node.node_ctx.config.node_config.clone();

    let block_prod_strategy = EvilBlockProdStrategy {
        malicious_tx: malicious_tx.header.clone(),
        prod: ProductionStrategy {
            inner: Arc::new(cloned_producer_inner(
                genesis_block_prod,
                Config::new_with_random_peer_id(evil_config),
            )),
        },
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    gossip_data_tx_to_node(&genesis_node, &malicious_tx.header).await?;
    let outcome =
        send_block_and_read_state(&genesis_node.node_ctx, Arc::clone(&block), false).await?;
    assert_validation_error(
        outcome,
        |e| {
            matches!(
                e,
                ValidationError::PreValidation(PreValidationError::InsufficientPermFee { .. })
            )
        },
        "block with insufficient perm_fee should be rejected by pre-validation only",
    );

    genesis_node.stop().await;
    Ok(())
}

/// Combines EMA pricing checks across intervals on a single Mock-oracle node:
/// 1. `ema_for_public_pricing()` diverges from `genesis_price` after two intervals.
/// 2. A tx promoted in a future EMA interval (different price) is accepted.
/// 3. A tx promoted in the same block with an underpaid `perm_fee` after an EMA
///    interval change is rejected (`InsufficientPermFee | ShadowTransactionInvalid`).
#[test_log::test(tokio::test)]
async fn ema_price_change_promotion_pricing() -> eyre::Result<()> {
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing();
    genesis_config.consensus.get_mut().chunk_size = 32;

    let price_adjustment_interval = 2_u64;
    crate::utils::set_ema_price_adjustment_interval(
        genesis_config.consensus.get_mut(),
        price_adjustment_interval,
    );

    genesis_config.oracles = vec![OracleConfig::Mock {
        initial_price: Amount::token(dec!(1.0)).expect("valid token amount"),
        incremental_change: Amount::token(dec!(0.01)).expect("valid token amount"),
        smoothing_interval: 1000,
        poll_interval_ms: 100,
        initial_direction_up: false,
    }];

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.mine_two_ema_intervals(2).await?;
    let block = genesis_node
        .ema_mine_until_tip_in_last_quarter(price_adjustment_interval)
        .await?;

    // Verify EMA used for public pricing diverged from genesis price
    let tip_ema_snapshot = genesis_node
        .get_ema_snapshot(&block.block_hash)
        .expect("EMA snapshot for tip must exist");
    assert_ne!(
        tip_ema_snapshot.ema_for_public_pricing(),
        genesis_node.node_ctx.config.consensus.genesis.genesis_price,
        "EMA for pricing should differ from genesis after two intervals"
    );

    // 1. Future-EMA promotion: submit at height N, promote in a later interval -> accepted
    {
        let data = vec![42_u8; 96]; // 3 chunks of 32 bytes
        let data_size = data.len() as u64;

        let replica_count = genesis_node
            .node_ctx
            .config
            .publish_replica_count_at(UnixTimestamp::from_secs(0));
        let expected_term_fee = calculate_term_fee_from_config(
            data_size,
            &genesis_node.node_ctx.config.consensus,
            replica_count,
            tip_ema_snapshot.ema_for_public_pricing(),
            UnixTimestamp::from_secs(0),
        )?;
        let expected_perm_fee = calculate_perm_fee_from_config(
            data_size,
            &genesis_node.node_ctx.config.consensus,
            replica_count,
            genesis_node
                .node_ctx
                .config
                .ingress_proof_reward_pool_at(UnixTimestamp::from_secs(0), expected_term_fee)?,
            tip_ema_snapshot.ema_for_public_pricing(),
            UnixTimestamp::from_secs(0),
        )?;

        let tx = test_signer.create_transaction_with_fees(
            data,
            genesis_node.get_anchor().await?,
            DataLedger::Publish,
            expected_term_fee.into(),
            Some(expected_perm_fee.amount.into()),
        )?;
        let tx = test_signer.sign_transaction(tx)?;

        genesis_node.post_data_tx_raw(&tx.header).await;
        let submit_block = genesis_node.mine_block().await?;
        let submit_ledger = &submit_block.data_ledgers[DataLedger::Submit];
        assert!(
            submit_ledger.tx_ids.0.contains(&tx.header.id),
            "Transaction should be in submit ledger"
        );

        let submit_ema_price = genesis_node
            .get_ema_snapshot(&submit_block.block_hash)
            .expect("EMA snapshot for submit block must exist")
            .ema_for_public_pricing();

        genesis_node.mine_blocks(3).await?;

        genesis_node.upload_chunks(&tx).await?;
        genesis_node
            .wait_for_ingress_proofs_no_mining(vec![tx.header.id], 20)
            .await?;
        let promote_block = genesis_node.mine_block().await?;

        let publish_ledger = &promote_block.data_ledgers[DataLedger::Publish];
        assert!(
            publish_ledger.tx_ids.0.contains(&tx.header.id),
            "Transaction should be in publish ledger after promotion"
        );

        let promote_ema_price = genesis_node
            .get_ema_snapshot(&promote_block.block_hash)
            .expect("EMA snapshot for promote block must exist")
            .ema_for_public_pricing();
        assert!(
            promote_ema_price < submit_ema_price,
            "EMA price should have decreased from submit (height {}, price {:?}) to promotion (height {}, price {:?})",
            submit_block.height,
            submit_ema_price,
            promote_block.height,
            promote_ema_price
        );
    }

    // 2. Same-block promotion with underpaid perm_fee after EMA interval change -> rejected
    {
        struct EvilSameBlockPromoteStrategy {
            pub prod: ProductionStrategy,
            pub data_tx: DataTransactionHeader,
            pub proofs: IngressProofsList,
            pub block_tree_guard: BlockTreeReadGuard,
        }

        #[async_trait::async_trait]
        impl BlockProdStrategy for EvilSameBlockPromoteStrategy {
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
                    submit_txs: vec![self.data_tx.clone()],
                    one_year_txs: vec![],
                    thirty_day_txs: vec![],
                    publish_txs: PublishLedgerWithTxs {
                        txs: vec![self.data_tx.clone()],
                        proofs: Some(self.proofs.clone()),
                        submit_start_offsets: vec![0],
                        recovered_signers: vec![
                            self.proofs
                                .0
                                .iter()
                                .flatten()
                                .map(|proof| {
                                    proof
                                        .to_ingress_proof(&self.data_tx, self.data_tx.chain_id)
                                        .recover_signer(&self.inner().config.data_tree_geometry())
                                        .expect("valid test proof")
                                })
                                .collect(),
                        ],
                    },
                    aggregated_miner_fees: LedgerExpiryBalanceDelta::default(),
                    commitment_refund_events: vec![],
                    unstake_refund_events: vec![],
                    epoch_snapshot: self.block_tree_guard.read().canonical_epoch_snapshot(),
                })
            }
        }

        let last_quarter_block = genesis_node
            .ema_mine_until_tip_in_last_quarter(price_adjustment_interval)
            .await?;
        let data = vec![42_u8; 96];
        let data_size = data.len() as u64;

        let price_before_the_interval = genesis_node
            .get_ema_snapshot(&last_quarter_block.block_hash)
            .unwrap();
        let replica_count = genesis_node
            .node_ctx
            .config
            .publish_replica_count_at(UnixTimestamp::from_secs(0));
        let term_fee = calculate_term_fee_from_config(
            data_size,
            &genesis_node.node_ctx.config.consensus,
            replica_count,
            price_before_the_interval.ema_for_public_pricing(),
            UnixTimestamp::from_secs(0),
        )?
        .checked_mul(U256::from(2))
        .unwrap();

        let ingress_proof_reward_pool = genesis_node
            .node_ctx
            .config
            .ingress_proof_reward_pool_at(UnixTimestamp::from_secs(0), term_fee)?;
        let required_perm_fee = calculate_perm_fee_from_config(
            data_size,
            &genesis_node.node_ctx.config.consensus,
            replica_count,
            ingress_proof_reward_pool,
            price_before_the_interval.ema_for_public_pricing(),
            UnixTimestamp::from_secs(0),
        )?;
        let storage_part = required_perm_fee.amount - ingress_proof_reward_pool;
        let insufficient_perm_fee = ingress_proof_reward_pool + storage_part / U256::from(2);

        let tx = test_signer.create_transaction_with_fees(
            data,
            genesis_node.get_anchor().await?,
            DataLedger::Publish,
            term_fee.into(),
            Some(insufficient_perm_fee.into()),
        )?;
        let tx = test_signer.sign_transaction(tx)?;

        gossip_data_tx_to_node(&genesis_node, &tx.header).await?;
        genesis_node.upload_chunks(&tx).await?;

        let genesis_signer = genesis_config.signer();
        let chunk_size = genesis_config.consensus_config().chunk_size as usize;
        let data_for_proof = tx.data.as_ref().expect("tx should have data").0.clone();
        let chunks_for_proof: Vec<Vec<u8>> =
            data_for_proof.chunks(chunk_size).map(Vec::from).collect();
        let manual_proof = irys_types::ingress::generate_ingress_proof(
            &genesis_signer,
            tx.header.id,
            tx.header.data_root,
            tx.header.data_size,
            0,
            genesis_node
                .node_ctx
                .config
                .data_tree_geometry()
                .chunk_count(tx.header.data_size)?,
            chunks_for_proof.iter().map(|c| Ok(c.as_slice())),
            genesis_config.consensus_config().chain_id,
            genesis_node.get_anchor().await?,
        )?;

        let block_prod_strategy = EvilSameBlockPromoteStrategy {
            data_tx: tx.header,
            proofs: IngressProofsList(vec![vec![manual_proof.to_block_proof()]]),
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
            block_tree_guard: genesis_node.node_ctx.block_tree_guard.clone(),
        };
        let (promote_block, _, _) = block_prod_strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();

        let outcome =
            send_block_and_read_state(&genesis_node.node_ctx, promote_block, false).await?;
        assert_validation_error(
            outcome,
            |e| {
                matches!(
                    e,
                    ValidationError::PreValidation(PreValidationError::InsufficientPermFee { .. })
                        | ValidationError::ShadowTransactionInvalid(_)
                )
            },
            "block with insufficient perm_fee should be rejected",
        );
    }

    genesis_node.stop().await;
    Ok(())
}

/// Sets the ingress proof reward of a Publish tx to zero, so `PublishFeeCharges`
/// accepts any `perm_fee`. Before Delta the reward comes from
/// `immediate_tx_inclusion_reward_percent`. From Delta it is a pool of
/// `Delta::ingress_proof_reward_pool_percent` of the term fee.
fn zero_ingress_proof_reward(consensus: &mut irys_types::ConsensusConfig) {
    consensus.immediate_tx_inclusion_reward_percent = Amount::new(U256::from(0));
    if let Some(delta) = consensus.hardforks.delta.as_mut() {
        delta.ingress_proof_reward_pool_percent = Amount::new(U256::from(0));
    }
}
