mod anchor_canonical_reorg;
mod cascade_block_rejection;
mod cascade_ledger_shape;
mod cascade_submit_expiry_promotion;
mod cascade_term_balance;
mod cascade_term_expiry;
mod commitment_replay;
mod data_tx_pricing;
mod delta_capacity_reward;
mod duplicate_stake;
mod evm_payload_rejected;
mod ingress_proof_reanchor_dedup;
mod ingress_proof_validation;
mod invalid_perm_fee_refund;
mod ledger_expiry_with_unstake;
mod mempool_gossip_shape;
mod mempool_ingress_proof_dedup;
mod mid_epoch_promotability;
mod poa_cases;
mod poa_ownership;
mod promote_after_activation_straddle;
mod promote_after_submit_expiry;
mod publish_after_submit_expiry_filtered;
mod reorg_submit_expiry;
mod reward_address_coinbase;
mod rocks_v1_data_poa;
mod same_block_promotion;
mod slow_path_submit_expiry;
mod unpledge_partition;
mod unstake_edge_cases;
mod zero_oracle_price;

use irys_types::DataTreeRoot;
use std::sync::Arc;

use crate::utils::{
    BlockValidationOutcome, IrysNodeTest, assert_validation_error, gossip_commitment_to_node,
    read_block_from_state, solution_context,
};
use irys_actors::block_validation::ValidationError;
use irys_actors::validation_service::ValidationServiceMessage;
use irys_actors::{
    BlockProdStrategy, BlockProducerInner, ProductionStrategy, async_trait,
    block_discovery::{BlockDiscoveryError, BlockDiscoveryFacade as _, BlockDiscoveryFacadeImpl},
    block_producer::ledger_expiry::LedgerExpiryBalanceDelta,
    block_tree_service::BlockTreeServiceMessage,
    block_validation::PreValidationError,
    shadow_tx_generator::PublishLedgerWithTxs,
};
use irys_chain::IrysNodeCtx;
use irys_domain::BlockTreeReadGuard;
use irys_types::{
    BlockBody, CommitmentTransaction, DataTransaction, DataTransactionHeader,
    DataTransactionHeaderV1, H256, H256List, IngressProofsList, IrysBlockHeader,
    IrysTransactionCommon as _, NodeConfig, SealedBlock, SystemTransactionLedger, UnixTimestampMs,
};
use irys_types::{DataLedger, SendTraced as _, SystemLedger};

/// Shared test-setup result used by both the §4b producer test and the §4c
/// validator test. Both tests require the same config, two-node topology, and
/// initial data-tx posting step; only what they do *after* the data block differs.
pub(super) struct ExpiryTestSetup {
    pub genesis_config: NodeConfig,
    pub genesis_node: IrysNodeTest<IrysNodeCtx>,
    pub peer_node: IrysNodeTest<IrysNodeCtx>,
    /// The txs posted to the Submit ledger (each with embedded data bytes).
    pub txs: Vec<DataTransaction>,
    /// The signer used to post the data txs and to fund the genesis accounts.
    pub user_signer: irys_types::irys::IrysSigner,
    /// `num_blocks_in_epoch * submit_ledger_epoch_length` — the height at which
    /// the genesis Submit slot expires and the expiry epoch block is produced.
    pub blocks_per_cycle: u64,
    /// Number of blocks per epoch (= 5 in both tests).
    pub num_blocks_in_epoch: u64,
    pub seconds_to_wait: usize,
}

/// Builds the common two-node expiry setup used by both §4b and §4c tests:
///   - config: 5-block epochs, 2-epoch Submit ledger, 32-byte chunks, 10-chunk partitions
///   - starts genesis + peer nodes
///   - posts `num_chunks_in_partition + 2` single-chunk data txs to overflow one partition
///     (forces a 2nd Submit slot so the genesis slot is non-last and can expire)
///   - mines the first data block so the txs land in the Submit ledger
///
/// Both tests diverge after this point.
///
/// `block_migration_depth` is a parameter so the slow-path test
/// (`slow_path_submit_expiry.rs`) can set it high enough that an expired tx's
/// Submit inclusion is still UN-migrated at the verdict block, forcing
/// `resolve_submit_inclusion`'s by-hash slow path. The §4b/§4c tests pass `1`
/// (immediate migration → fast path).
pub(super) async fn submit_expiry_two_node_setup(
    block_migration_depth: u32,
) -> eyre::Result<ExpiryTestSetup> {
    let num_blocks_in_epoch: usize = 5;
    let submit_ledger_epoch_length: u64 = 2;
    let chunk_size: u64 = 32;
    let num_chunks_in_partition: u64 = 10;
    let blocks_per_cycle = num_blocks_in_epoch as u64 * submit_ledger_epoch_length;
    let seconds_to_wait = 40_usize;

    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    {
        let c = genesis_config.consensus.get_mut();
        c.chunk_size = chunk_size;
        c.num_chunks_in_partition = num_chunks_in_partition;
        c.block_migration_depth = block_migration_depth;
        c.epoch.submit_ledger_epoch_length = submit_ledger_epoch_length;
        // One ingress proof from the genesis signer makes a tx promotable — keeps
        // both tests single-node on the promotion side.
        c.hardforks.frontier.number_of_ingress_proofs_total = 1;
        // Pin Cascade OFF. This is the precondition for the `refunded == expired`
        // EXACT-equality assertion in `publish_after_submit_expiry_filtered.rs`:
        // pre-Cascade, Pipeline A's §4b drop set and Pipeline B's refund set are
        // identical. Under Cascade the §4b filter set is a strict SUPERSET of the
        // refund set (written-slot / last-write anchoring excludes rescued slots
        // from refunds but not from the promotion filter), so the exact equality
        // no longer holds. `ConsensusConfig::testing()` already defaults this to
        // None, but we pin it explicitly so a default change can't silently break
        // that assertion. The Cascade-active §4b/§4c path is covered separately by
        // `cascade_submit_expiry_promotion.rs`.
        c.hardforks.cascade = None;
    }

    let user_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&user_signer]);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    let peer_config = genesis_node.testing_peer_with_signer(&user_signer);
    let peer_node = IrysNodeTest::new(peer_config).start_with_name("PEER").await;

    // Post enough single-chunk txs to overflow one partition (forces a 2nd Submit slot
    // so genesis slot 0 is non-last and expires at blocks_per_cycle).
    let num_txs = (num_chunks_in_partition + 2) as usize;
    let anchor = genesis_node.get_anchor().await?;
    let mut txs = Vec::with_capacity(num_txs);
    for i in 0..num_txs {
        let data = vec![100 + i as u8; chunk_size as usize];
        let tx = genesis_node.post_data_tx(anchor, data, &user_signer).await;
        genesis_node
            .wait_for_mempool(tx.header.id, seconds_to_wait)
            .await?;
        txs.push(tx);
    }
    genesis_node.mine_block().await?;

    // Wait for the peer to sync to the genesis node's canonical height before
    // returning — downstream tests that exercise the validator path on peer_node
    // race if we hand back an unsynced peer.
    let genesis_height = genesis_node.get_canonical_chain_height().await;
    peer_node
        .wait_until_height(genesis_height, seconds_to_wait)
        .await?;

    Ok(ExpiryTestSetup {
        genesis_config,
        genesis_node,
        peer_node,
        txs,
        user_signer,
        blocks_per_cycle,
        num_blocks_in_epoch: num_blocks_in_epoch as u64,
        seconds_to_wait,
    })
}

// Helper function to send a block directly to the block tree service for validation
pub(crate) async fn send_block_to_block_tree(
    node_ctx: &IrysNodeCtx,
    block: Arc<SealedBlock>,
    skip_vdf_validation: bool,
) -> eyre::Result<()> {
    let (response_tx, response_rx) = tokio::sync::oneshot::channel();

    node_ctx.service_senders.block_tree.send_traced(
        BlockTreeServiceMessage::BlockPreValidated {
            block,
            skip_vdf_validation,
            response: response_tx,
        },
    )?;

    response_rx.await??;
    Ok(())
}

/// Subscribes to block state updates, sends the block to the block tree for validation,
/// and waits for the validation outcome.
///
/// This avoids a race condition where the block could be validated and discarded before
/// the event subscription is created, causing the discard event to be missed.
pub(crate) async fn send_block_and_read_state(
    node_ctx: &IrysNodeCtx,
    block: Arc<SealedBlock>,
    skip_vdf_validation: bool,
) -> eyre::Result<BlockValidationOutcome> {
    let event_rx = node_ctx.service_senders.subscribe_block_state_updates();
    send_block_to_block_tree(node_ctx, block.clone(), skip_vdf_validation).await?;
    Ok(read_block_from_state(node_ctx, &block.header().block_hash, event_rx).await)
}

fn send_block_to_block_validation(
    node_ctx: &IrysNodeCtx,
    block: Arc<SealedBlock>,
) -> Result<(), PreValidationError> {
    node_ctx
        .service_senders
        .validation_service
        .send_traced(ValidationServiceMessage::ValidateBlock {
            block,
            skip_vdf_validation: false,
        })
        .unwrap();
    Ok(())
}

/// Rounds `height` UP to the next `num_blocks_in_epoch` boundary, returning
/// `height` unchanged when it already sits on a boundary. Shared by the expiry
/// tests, which repeatedly compute "the epoch block that will process this write".
pub(crate) fn next_epoch_boundary(height: u64, num_blocks_in_epoch: u64) -> u64 {
    height.div_ceil(num_blocks_in_epoch) * num_blocks_in_epoch
}

/// True iff `e` is the NC-0042 expiry rejection: a `ShadowTransactionInvalid`
/// whose message carries the "NC-0042" marker. The expiry-promotion tests match
/// on it so they assert the block was rejected for the expiry rule specifically,
/// not for an unrelated shadow-tx error.
pub(crate) fn is_nc_0042_expiry_rejection(e: &ValidationError) -> bool {
    matches!(e, ValidationError::ShadowTransactionInvalid(msg) if msg.contains("NC-0042"))
}

/// "Evil" block-production strategy shared by the Submit/Publish expiry tests:
/// forces a single data tx into the Publish ledger with the given ingress
/// proofs, leaving every other bundle field empty. No refund is scheduled in the
/// bundle, so the in-constructor defence-in-depth guard does NOT fire during
/// production — the block is built and must be caught at validation time, which
/// is exactly what these tests exercise.
pub(crate) struct EvilPublishStrategy {
    pub prod: ProductionStrategy,
    /// The tx illegally promoted into Publish (an expired / non-promotable Submit tx).
    pub publish_tx: DataTransactionHeader,
    pub proofs: IngressProofsList,
    pub block_tree_guard: BlockTreeReadGuard,
}

#[async_trait::async_trait]
impl BlockProdStrategy for EvilPublishStrategy {
    fn inner(&self) -> &BlockProducerInner {
        &self.prod.inner
    }

    async fn get_mempool_txs(
        &self,
        _prev_block_header: &IrysBlockHeader,
        _block_timestamp: UnixTimestampMs,
    ) -> Result<
        irys_actors::block_producer::MempoolTxsBundle,
        irys_actors::tx_selector::TxSelectorError,
    > {
        Ok(irys_actors::block_producer::MempoolTxsBundle {
            commitment_txs: vec![],
            commitment_txs_to_bill: vec![],
            submit_txs: vec![],
            one_year_txs: vec![],
            thirty_day_txs: vec![],
            publish_txs: PublishLedgerWithTxs {
                txs: vec![self.publish_tx.clone()],
                proofs: Some(self.proofs.clone()),
                submit_start_offsets: vec![0],
            },
            aggregated_miner_fees: LedgerExpiryBalanceDelta::default(),
            commitment_refund_events: vec![],
            unstake_refund_events: vec![],
            epoch_snapshot: self.block_tree_guard.read().canonical_epoch_snapshot(),
        })
    }
}

// This test creates a malicious block producer that includes a stake commitment with invalid value.
// The assertion will fail (block will be discarded) because stake commitments must have exact stake_value
// from the consensus config.
#[test_log::test(tokio::test)]
async fn block_invalid_stake_value_gets_rejected() -> eyre::Result<()> {
    use irys_types::CommitmentTypeV2;
    use irys_types::U256;

    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
        pub invalid_stake: CommitmentTransaction,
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
            let invalid_stake = self.invalid_stake.clone();
            Ok(irys_actors::block_producer::MempoolTxsBundle {
                commitment_txs: vec![invalid_stake.clone()],
                commitment_txs_to_bill: vec![invalid_stake],
                submit_txs: vec![],
                one_year_txs: vec![],
                thirty_day_txs: vec![],
                publish_txs: PublishLedgerWithTxs {
                    txs: vec![],
                    proofs: None,
                    submit_start_offsets: vec![],
                },
                aggregated_miner_fees: LedgerExpiryBalanceDelta {
                    reward_balance_increment: std::collections::BTreeMap::new(),
                    user_perm_fee_refunds: Vec::new(),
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

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.mine_block().await?;

    // Create a pledge commitment with invalid value
    let consensus_config = &genesis_node.node_ctx.config.consensus;
    let mut invalid_pledge = CommitmentTransaction::new(consensus_config);
    invalid_pledge.set_commitment_type(CommitmentTypeV2::Stake);
    invalid_pledge.set_anchor(genesis_node.get_anchor().await?);
    invalid_pledge.set_signer(genesis_config.signer().address());
    invalid_pledge.set_fee(consensus_config.mempool.commitment_fee);
    invalid_pledge.set_value(U256::from(1_000_000)); // Invalid!

    // Sign the commitment
    genesis_config
        .signer()
        .sign_commitment(&mut invalid_pledge)?;

    // Create block with evil strategy
    let block_prod_strategy = EvilBlockProdStrategy {
        invalid_stake: invalid_pledge.clone(),
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // Send block directly to block tree service for validation
    // Note: We do NOT gossip the invalid commitment to mempool because mempool validation
    // would reject it. We're testing block validation, not mempool validation.
    let outcome = send_block_and_read_state(&genesis_node.node_ctx, block.clone(), false).await?;
    assert_validation_error(
        outcome,
        |e| matches!(e, ValidationError::CommitmentValueInvalid { .. }),
        "block with invalid stake value should be rejected",
    );

    genesis_node.stop().await;

    Ok(())
}

// A malicious block producer includes a stake commitment with a fee below the minimum commitment fee.
// The block is rejected because block validation applies the same fee rule as mempool ingress.
#[test_log::test(tokio::test)]
async fn block_stake_fee_below_minimum_gets_rejected() -> eyre::Result<()> {
    use irys_types::CommitmentTypeV2;

    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
        pub invalid_stake: CommitmentTransaction,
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
            let invalid_stake = self.invalid_stake.clone();
            Ok(irys_actors::block_producer::MempoolTxsBundle {
                commitment_txs: vec![invalid_stake.clone()],
                commitment_txs_to_bill: vec![invalid_stake],
                submit_txs: vec![],
                one_year_txs: vec![],
                thirty_day_txs: vec![],
                publish_txs: PublishLedgerWithTxs {
                    txs: vec![],
                    proofs: None,
                    submit_start_offsets: vec![],
                },
                aggregated_miner_fees: LedgerExpiryBalanceDelta {
                    reward_balance_increment: std::collections::BTreeMap::new(),
                    user_perm_fee_refunds: Vec::new(),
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

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.mine_block().await?;

    // Create a stake commitment with a fee below the minimum
    let consensus_config = &genesis_node.node_ctx.config.consensus;
    let mut invalid_stake_commitment = CommitmentTransaction::new(consensus_config);
    invalid_stake_commitment.set_commitment_type(CommitmentTypeV2::Stake);
    invalid_stake_commitment.set_anchor(genesis_node.get_anchor().await?);
    invalid_stake_commitment.set_signer(genesis_config.signer().address());
    invalid_stake_commitment.set_fee(consensus_config.mempool.commitment_fee - 1); // Below minimum!
    invalid_stake_commitment.set_value(consensus_config.stake_value.amount); // Valid value

    // Sign the commitment
    genesis_config
        .signer()
        .sign_commitment(&mut invalid_stake_commitment)?;

    // Create block with evil strategy
    let block_prod_strategy = EvilBlockProdStrategy {
        invalid_stake: invalid_stake_commitment.clone(),
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // Send block directly to block tree service for validation
    // Note: We do NOT gossip the invalid commitment to mempool because mempool validation
    // would reject it. We're testing block validation, not mempool validation.
    let outcome = send_block_and_read_state(&genesis_node.node_ctx, block.clone(), false).await?;
    assert_validation_error(
        outcome,
        |e| matches!(e, ValidationError::CommitmentFeeInsufficient { .. }),
        "block with stake fee below minimum should be rejected",
    );

    genesis_node.stop().await;

    Ok(())
}

// This test creates a malicious block producer that includes a pledge commitment with invalid value.
// The assertion will fail (block will be discarded) because pledge commitments must have value
// calculated using calculate_pledge_value_at_count().
#[test_log::test(tokio::test)]
async fn block_invalid_pledge_value_gets_rejected() -> eyre::Result<()> {
    use irys_types::CommitmentTypeV2;
    use irys_types::U256;

    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
        pub invalid_pledge: CommitmentTransaction,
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
            let invalid_pledge = self.invalid_pledge.clone();
            Ok(irys_actors::block_producer::MempoolTxsBundle {
                commitment_txs: vec![invalid_pledge.clone()],
                commitment_txs_to_bill: vec![invalid_pledge],
                submit_txs: vec![],
                one_year_txs: vec![],
                thirty_day_txs: vec![],
                publish_txs: PublishLedgerWithTxs {
                    txs: vec![],
                    proofs: None,
                    submit_start_offsets: vec![],
                },
                aggregated_miner_fees: LedgerExpiryBalanceDelta {
                    reward_balance_increment: std::collections::BTreeMap::new(),
                    user_perm_fee_refunds: Vec::new(),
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

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.mine_block().await?;

    // Create a pledge commitment with invalid value
    let consensus_config = &genesis_node.node_ctx.config.consensus;
    let pledge_count = 0;
    let mut invalid_pledge = CommitmentTransaction::new(consensus_config);
    invalid_pledge.set_commitment_type(CommitmentTypeV2::Pledge {
        pledge_count_before_executing: pledge_count,
    });
    invalid_pledge.set_anchor(genesis_node.get_anchor().await?);
    invalid_pledge.set_signer(genesis_config.signer().address());
    invalid_pledge.set_fee(consensus_config.mempool.commitment_fee);
    invalid_pledge.set_value(U256::from(1_000_000)); // Invalid! Should use calculate_pledge_value_at_count

    // Sign the commitment
    genesis_config
        .signer()
        .sign_commitment(&mut invalid_pledge)?;

    // Create block with evil strategy
    let block_prod_strategy = EvilBlockProdStrategy {
        invalid_pledge: invalid_pledge.clone(),
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // Send block directly to block tree service for validation
    // Note: We do NOT gossip the invalid commitment to mempool because mempool validation
    // would reject it. We're testing block validation, not mempool validation.
    let outcome =
        send_block_and_read_state(&genesis_node.node_ctx, Arc::clone(&block), false).await?;
    assert_validation_error(
        outcome,
        |e| matches!(e, ValidationError::CommitmentValueInvalid { .. }),
        "block with invalid pledge value should be rejected",
    );

    genesis_node.stop().await;

    Ok(())
}

// This test creates a malicious block producer that includes commitments in wrong order.
// The assertion will fail (block will be discarded) because stake commitments must come before pledge commitments.
#[test_log::test(tokio::test)]
async fn block_wrong_commitment_order_gets_rejected() -> eyre::Result<()> {
    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
        pub commitments: Vec<CommitmentTransaction>,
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
            let commitments = self.commitments.clone();
            Ok(irys_actors::block_producer::MempoolTxsBundle {
                commitment_txs: commitments.clone(),
                commitment_txs_to_bill: commitments,
                submit_txs: vec![],
                one_year_txs: vec![],
                thirty_day_txs: vec![],
                publish_txs: PublishLedgerWithTxs {
                    txs: vec![],
                    proofs: None,
                    submit_start_offsets: vec![],
                },
                aggregated_miner_fees: LedgerExpiryBalanceDelta {
                    reward_balance_increment: std::collections::BTreeMap::new(),
                    user_perm_fee_refunds: Vec::new(),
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

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.mine_block().await?;

    // Create a stake commitment from an unstaked signer (the genesis miner is
    // already staked, and a signer has at most one stake)
    let consensus_config = &genesis_node.node_ctx.config.consensus;
    let miner_address = genesis_config.signer().address();
    let mut stake =
        CommitmentTransaction::new_stake(consensus_config, genesis_node.get_anchor().await?);
    stake.set_fee(consensus_config.mempool.commitment_fee * 2); // Higher fee
    test_signer.sign_commitment(&mut stake)?;

    // Create a pledge commitment
    let _pledge_count = 0;
    let mut pledge = CommitmentTransaction::new_pledge(
        consensus_config,
        genesis_node.get_anchor().await?,
        genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
        miner_address,
    )
    .await;
    genesis_config.signer().sign_commitment(&mut pledge)?;

    // Create block with commitments in WRONG order (pledge before stake)
    let block_prod_strategy = EvilBlockProdStrategy {
        commitments: vec![pledge.clone(), stake.clone()], // Wrong order!
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // Manually set the commitment IDs in wrong order in the block
    let mut header = (**block.header()).clone();
    header.system_ledgers = vec![SystemTransactionLedger {
        ledger_id: SystemLedger::Commitment as u32,
        tx_ids: H256List(vec![pledge.id(), stake.id()]), // Wrong order!
    }];
    genesis_config.signer().sign_block_header(&mut header)?;

    // Reconstruct SealedBlock with wrong header order
    let mut tampered_body = block.to_block_body();
    tampered_body.block_hash = header.block_hash;
    let block = Arc::new(SealedBlock::new(header, tampered_body)?);

    // Gossip both commitments to the node's mempool
    gossip_commitment_to_node(&genesis_node, &pledge).await?;
    gossip_commitment_to_node(&genesis_node, &stake).await?;

    // Send block directly to block tree service for validation
    let outcome = send_block_and_read_state(&genesis_node.node_ctx, block.clone(), false).await?;
    assert_validation_error(
        outcome,
        |e| matches!(e, ValidationError::CommitmentWrongOrder { .. }),
        "block with wrong commitment order should be rejected",
    );

    genesis_node.stop().await;

    Ok(())
}

// This test validates fee-based ordering for two Unstake commitments.
// Creates 2 peers with assignments, unpledges all their partitions, mines to next
// epoch to clear pledges. Each peer then creates an unstake with different fees.
// The evil block swaps the order (low fee before high fee), violating the
// canonical fee-descending ordering.
#[test_log::test(tokio::test)]
async fn spiky_heavy4_block_unstake_wrong_order_gets_rejected() -> eyre::Result<()> {
    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
        pub commitments: Vec<CommitmentTransaction>,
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
            let commitments = self.commitments.clone();
            Ok(irys_actors::block_producer::MempoolTxsBundle {
                commitment_txs: commitments.clone(),
                commitment_txs_to_bill: commitments,
                submit_txs: vec![],
                one_year_txs: vec![],
                thirty_day_txs: vec![],
                publish_txs: PublishLedgerWithTxs {
                    txs: vec![],
                    proofs: None,
                    submit_start_offsets: vec![],
                },
                aggregated_miner_fees: LedgerExpiryBalanceDelta {
                    reward_balance_increment: std::collections::BTreeMap::new(),
                    user_perm_fee_refunds: Vec::new(),
                },
                commitment_refund_events: vec![],
                unstake_refund_events: vec![],
                epoch_snapshot: irys_domain::dummy_epoch_snapshot(),
            })
        }
    }

    // Setup network with short epochs
    let num_blocks_in_epoch = 4;
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;

    // Create and fund 2 peer signers BEFORE starting genesis node
    let test_signer = genesis_config.new_random_signer();
    let peer1_signer = genesis_config.new_random_signer();
    let peer2_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer, &peer1_signer, &peer2_signer]);

    // Start genesis node
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // Create 2 peers with assignments (both auto-stake and auto-pledge)
    let peer1_node = genesis_node
        .testing_peer_with_assignments(&peer1_signer)
        .await?;
    let peer2_node = genesis_node
        .testing_peer_with_assignments(&peer2_signer)
        .await?;

    let consensus_config = &peer1_node.node_ctx.config.consensus;

    // Unpledge all partitions for both peers
    for (peer_node, peer_signer) in [(&peer1_node, &peer1_signer), (&peer2_node, &peer2_signer)] {
        let partitions: Vec<_> = {
            let sms = peer_node.node_ctx.storage_modules_guard.read();
            sms.iter()
                .filter_map(|sm| sm.partition_assignment())
                .collect()
        };
        for assignment in &partitions {
            let mut unpledge = CommitmentTransaction::new_unpledge(
                consensus_config,
                peer_node.get_anchor().await?,
                peer_node.node_ctx.mempool_pledge_provider.as_ref(),
                peer_signer.address(),
                assignment.partition_hash,
            )
            .await;
            peer_signer.sign_commitment(&mut unpledge)?;
            genesis_node.post_commitment_tx(&unpledge).await?;
        }
    }

    // Mine a block to include unpledges
    genesis_node.mine_block().await?;

    // Mine to next epoch to process unpledge refunds and clear pledges
    genesis_node.mine_until_next_epoch().await?;

    // Wait for epoch processing
    tokio::time::sleep(tokio::time::Duration::from_secs(2)).await;

    let base_fee = consensus_config.mempool.commitment_fee;

    // Peer 1: Create unstake with HIGH fee (should come FIRST)
    let mut unstake_high_fee =
        CommitmentTransaction::new_unstake(consensus_config, peer1_node.get_anchor().await?);
    unstake_high_fee.set_signer(peer1_signer.address());
    unstake_high_fee.set_fee(base_fee * 2); // HIGH fee
    peer1_signer.sign_commitment(&mut unstake_high_fee)?;

    // Peer 2: Create unstake with LOW fee (should come SECOND)
    let mut unstake_low_fee =
        CommitmentTransaction::new_unstake(consensus_config, peer2_node.get_anchor().await?);
    unstake_low_fee.set_signer(peer2_signer.address());
    unstake_low_fee.set_fee(base_fee); // LOW fee
    peer2_signer.sign_commitment(&mut unstake_low_fee)?;

    // Create evil block with WRONG order: [low fee, high fee]
    // Canonical order should be: [high fee, low fee]
    // Genesis produces it: both peers unpledged every partition, so neither
    // has a partition it may mine.
    let block_prod_strategy = EvilBlockProdStrategy {
        commitments: vec![unstake_low_fee.clone(), unstake_high_fee.clone()], // WRONG!
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // Manually override commitment order in block
    let mut header = (**block.header()).clone();
    header.system_ledgers = vec![SystemTransactionLedger {
        ledger_id: SystemLedger::Commitment as u32,
        tx_ids: H256List(vec![unstake_low_fee.id(), unstake_high_fee.id()]), // WRONG order!
    }];
    genesis_config.signer().sign_block_header(&mut header)?;

    let mut tampered_body = block.to_block_body();
    tampered_body.block_hash = header.block_hash;
    let block = Arc::new(SealedBlock::new(header, tampered_body)?);

    // Gossip both commitments to genesis node
    gossip_commitment_to_node(&genesis_node, &unstake_low_fee).await?;
    gossip_commitment_to_node(&genesis_node, &unstake_high_fee).await?;

    // Validate the malicious block on genesis node
    let outcome = send_block_and_read_state(&genesis_node.node_ctx, block.clone(), false).await?;
    assert_validation_error(
        outcome,
        |e| matches!(e, ValidationError::CommitmentWrongOrder { .. }),
        "block with unstakes in wrong fee order should be rejected",
    );

    peer1_node.stop().await;
    peer2_node.stop().await;
    genesis_node.stop().await;

    Ok(())
}

// This test creates a malicious block producer that includes wrong commitments in an epoch block.
// The assertion will fail (block will be discarded) because epoch blocks must contain exactly
// the commitments from the parent's snapshot.
#[test_log::test(tokio::test)]
async fn block_epoch_commitment_mismatch_gets_rejected() -> eyre::Result<()> {
    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
        pub wrong_commitment: CommitmentTransaction,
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
                commitment_txs: vec![self.wrong_commitment.clone()],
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
                    reward_balance_increment: std::collections::BTreeMap::new(),
                    user_perm_fee_refunds: Vec::new(),
                },
                commitment_refund_events: vec![],
                unstake_refund_events: vec![],
                epoch_snapshot: irys_domain::dummy_epoch_snapshot(),
            })
        }
    }

    // Configure a test network with 2 blocks per epoch so we can quickly reach epoch blocks
    let num_blocks_in_epoch = 2;
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;
    genesis_config.consensus.get_mut().block_migration_depth = 1;

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // Create a different commitment that's NOT in the snapshot
    let consensus_config = &genesis_node.node_ctx.config.consensus;
    let mut wrong_commitment =
        CommitmentTransaction::new_stake(consensus_config, genesis_node.get_anchor().await?);
    wrong_commitment.set_signer(test_signer.address());
    test_signer.sign_commitment(&mut wrong_commitment)?;
    genesis_node.mine_block().await?;

    // Now mine block 2 (epoch block) with wrong commitment
    let block_prod_strategy = EvilBlockProdStrategy {
        wrong_commitment: wrong_commitment.clone(),
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
    };

    let (block, _adj_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // Ensure this is an epoch block
    assert_eq!(
        block.header().height % num_blocks_in_epoch as u64,
        0,
        "Block must be an epoch block"
    );

    // Send block directly to block tree service for validation
    let err = send_block_to_block_tree(&genesis_node.node_ctx, block.clone(), false)
        .await
        .expect_err("block with wrong commitment should be rejected");

    let err = err.downcast::<PreValidationError>()?;
    assert!(matches!(
        err,
        PreValidationError::InvalidEpochSnapshot { .. }
    ));

    genesis_node.stop().await;

    Ok(())
}

// This test ensures that blocks with incorrect `last_epoch_hash` are rejected during validation.
// Firstly verify rejection of malformed/incorrect last_epoch_hash
// Secondly verify the first-after-epoch rule
#[test_log::test(tokio::test)]
async fn block_with_invalid_last_epoch_hash_gets_rejected() -> eyre::Result<()> {
    let num_blocks_in_epoch = 4;
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // Mine an initial block so we can tamper with the next block
    genesis_node.mine_block().await?;

    let block_prod_strategy = ProductionStrategy {
        inner: genesis_node.node_ctx.block_producer_inner.clone(),
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();
    // Tamper with last_epoch_hash to make it invalid
    let mut header = (**block.header()).clone();
    header.last_epoch_hash = H256::random(); // Use random hash to ensure it's invalid
    genesis_config.signer().sign_block_header(&mut header)?;
    let mut tampered_body = block.to_block_body();
    tampered_body.block_hash = header.block_hash;
    let block = Arc::new(SealedBlock::new(header, tampered_body).unwrap());

    // Send the malformed block for validation via BlockDiscovery (includes prevalidation)
    let block_discovery = BlockDiscoveryFacadeImpl::new(
        genesis_node
            .node_ctx
            .service_senders
            .block_discovery
            .clone(),
    );
    let result = block_discovery.handle_block(block.clone(), false).await;
    assert!(
        matches!(
            result,
            Err(BlockDiscoveryError::BlockValidationError(
                PreValidationError::LastEpochHashMismatch { .. }
            ))
        ),
        "block with invalid last_epoch_hash should fail prevalidation, got: {:?}",
        result
    );

    // Additionally verify the first-after-epoch rule (height % num_blocks_in_epoch == 1)
    // Step 1: Mine up to the next epoch boundary (height % N == 0)
    let current_height = genesis_node.get_canonical_chain_height().await;
    let num_blocks_in_epoch_u64: u64 = num_blocks_in_epoch.try_into()?;
    let blocks_until_boundary = (num_blocks_in_epoch_u64
        - (current_height % num_blocks_in_epoch_u64))
        % num_blocks_in_epoch_u64;
    if blocks_until_boundary > 0 {
        genesis_node
            .mine_blocks(blocks_until_boundary as usize)
            .await?;
    }

    // Step 2: Produce the first block after the epoch boundary
    let block_prod_strategy = ProductionStrategy {
        inner: genesis_node.node_ctx.block_producer_inner.clone(),
    };

    let (block_after_epoch, _adjustment_stats2, _eth_payload2) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // ensure we're testing the intended height
    assert_eq!(
        block_after_epoch.header().height % num_blocks_in_epoch_u64,
        1,
        "Must be first block after an epoch boundary"
    );

    // Step 3: Tamper with last_epoch_hash to be the previous block's last_epoch_hash
    // (invalid for first-after-epoch; should be previous block's block_hash)
    let prev = genesis_node
        .get_block_by_hash(&block_after_epoch.header().previous_block_hash)
        .expect("prev header");

    let mut header = (**block_after_epoch.header()).clone();
    header.last_epoch_hash = prev.last_epoch_hash;
    genesis_config.signer().sign_block_header(&mut header)?;
    let mut tampered_body = block_after_epoch.to_block_body();
    tampered_body.block_hash = header.block_hash;
    let block_after_epoch = Arc::new(SealedBlock::new(header, tampered_body).unwrap());

    // Step 4: Send and expect prevalidation rejection via BlockDiscovery
    let block_discovery = BlockDiscoveryFacadeImpl::new(
        genesis_node
            .node_ctx
            .service_senders
            .block_discovery
            .clone(),
    );
    let result = block_discovery
        .handle_block(block_after_epoch.clone(), false)
        .await;
    assert!(
        matches!(
            result,
            Err(BlockDiscoveryError::BlockValidationError(
                PreValidationError::LastEpochHashMismatch { .. }
            ))
        ),
        "first block after epoch with invalid last_epoch_hash should fail prevalidation, got: {:?}",
        result
    );

    // Positive case: mine a valid first-after-epoch block and expect it to be stored
    let valid_block_after_epoch = genesis_node.mine_block().await?;

    // ensure we're still testing the intended height
    assert_eq!(
        valid_block_after_epoch.height % num_blocks_in_epoch_u64,
        1,
        "Must be first block after an epoch boundary"
    );

    let event_rx = genesis_node
        .node_ctx
        .service_senders
        .subscribe_block_state_updates();
    let outcome = read_block_from_state(
        &genesis_node.node_ctx,
        &valid_block_after_epoch.block_hash,
        event_rx,
    )
    .await;
    assert!(matches!(outcome, BlockValidationOutcome::StoredOnNode(_)));

    genesis_node.stop().await;

    Ok(())
}

// A signer's proofs for one commitment must never overlap. Disjoint ranges from
// one signer are valid, and each group is sorted by (chunk_start, signer).
#[test_log::test(tokio::test)]
async fn block_duplicate_ingress_proof_signers_gets_rejected() -> eyre::Result<()> {
    use irys_actors::block_discovery::{BlockDiscoveryFacade as _, BlockDiscoveryFacadeImpl};
    use irys_actors::ingress_proof_coverage::CoverageRuleError;
    use irys_database::db::{DatabaseProviderCacheExt as _, IrysDatabaseExt as _};
    use irys_types::{
        IngressProofsList, U256,
        ingress::{CachedIngressProof, generate_ingress_proof},
    };
    use reth_db::transaction::DbTxMut as _;

    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
        pub data_tx: DataTransactionHeader,
        pub duplicate_proofs: Vec<CachedIngressProof>,
    }

    #[async_trait::async_trait]
    impl BlockProdStrategy for EvilBlockProdStrategy {
        fn inner(&self) -> &BlockProducerInner {
            &self.prod.inner
        }

        async fn get_mempool_txs(
            &self,
            prev_block_header: &IrysBlockHeader,
            _block_timestamp: irys_types::UnixTimestampMs,
        ) -> Result<
            irys_actors::block_producer::MempoolTxsBundle,
            irys_actors::tx_selector::TxSelectorError,
        > {
            // Create publish ledger with duplicate proofs from the same signer for one transaction
            // This tests that each transaction must have unique signers
            let proofs = IngressProofsList(
                self.duplicate_proofs
                    .iter()
                    .map(|p| p.proof.clone())
                    .collect(),
            );

            let epoch_snapshot = self
                .inner()
                .block_tree_guard
                .read()
                .get_epoch_snapshot(&prev_block_header.block_hash)
                .expect("forged producer parent must have an epoch snapshot");

            Ok(irys_actors::block_producer::MempoolTxsBundle {
                commitment_txs: vec![],
                commitment_txs_to_bill: vec![],
                submit_txs: vec![],
                one_year_txs: vec![],
                thirty_day_txs: vec![],
                publish_txs: PublishLedgerWithTxs {
                    txs: vec![self.data_tx.clone()],
                    proofs: Some(proofs),
                    submit_start_offsets: vec![0],
                },
                aggregated_miner_fees: LedgerExpiryBalanceDelta {
                    reward_balance_increment: std::collections::BTreeMap::new(),
                    user_perm_fee_refunds: Vec::new(),
                },
                commitment_refund_events: vec![],
                unstake_refund_events: vec![],
                epoch_snapshot,
            })
        }
    }

    // Configure a test network
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing();
    genesis_config.consensus.get_mut().chunk_size = 256;
    // Reduce epoch length for faster testing
    genesis_config.consensus.get_mut().epoch.num_blocks_in_epoch = 3;
    // Set to expect 2 proofs per transaction so we can test duplicate signers
    genesis_config
        .consensus
        .get_mut()
        .hardforks
        .frontier
        .number_of_ingress_proofs_total = 2;

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // Stake the test_signer so they can sign ingress proofs
    genesis_node
        .post_stake_commitment_with_signer(&test_signer)
        .await?;

    // Mine to next epoch so the stake is in the snapshot
    genesis_node.mine_until_next_epoch().await?;

    // Create test data
    let chunk_size = 256_usize;
    let data_bytes = vec![0_u8; chunk_size * 3];
    let chunks: Vec<Vec<u8>> = data_bytes.chunks(chunk_size).map(Vec::from).collect();
    let anchor = genesis_node.get_anchor().await?;

    // Generate data root
    let data_root = test_signer
        .create_transaction(data_bytes.clone(), anchor)?
        .header
        .data_tree_root
        .0;

    // Create data transaction header and sign it
    let data_tx = DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
        tx: DataTransactionHeaderV1 {
            id: H256::zero(),
            anchor,
            signer: test_signer.address(),
            data_tree_root: DataTreeRoot(data_root),
            data_size: data_bytes.len() as u64,
            prefix_size: 0,
            prefix_hash: H256::zero(),
            term_fee: U256::from(1000).into(),
            perm_fee: Some(U256::from(1000).into()), // Increased to cover 2 ingress proofs + base storage
            ledger_id: DataLedger::Publish.into(),
            metadata_format: 0,
            chain_id: 1,
            signature: Default::default(),
        },
        metadata: irys_types::DataTransactionMetadata::with_promoted_height(1),
    })
    .sign(&test_signer)?;
    let geometry = genesis_node.node_ctx.config.data_tree_geometry();
    let data_commitment = data_tx.data_commitment(&geometry);

    // Generate two ingress proofs from the SAME signer (duplicate!)
    let chain_id = 1_u64;
    let proof1 = generate_ingress_proof(
        &test_signer,
        data_tx.data_tree_root,
        data_tx.data_size,
        0,
        geometry.chunk_count(data_tx.data_size)?,
        chunks.clone().into_iter().map(Ok),
        chain_id,
        anchor,
    )?;

    // IMPORTANT: Create a second proof with the same signer but make it slightly different
    // so it's not an identical proof (which might be filtered out elsewhere)
    // We'll use the same data but the proof generation creates a different proof hash
    let proof2 = generate_ingress_proof(
        &test_signer,
        data_tx.data_tree_root,
        data_tx.data_size,
        0,
        geometry.chunk_count(data_tx.data_size)?,
        chunks.into_iter().map(Ok),
        chain_id,
        anchor,
    )?;

    // Verify both proofs have the same data commitment and can recover the same signer
    assert_eq!(proof1.data_commitment(&geometry)?, data_commitment);
    assert_eq!(proof2.data_commitment(&geometry)?, data_commitment);
    assert_eq!(proof1.recover_signer()?, test_signer.address());
    assert_eq!(proof2.recover_signer()?, test_signer.address());

    // Create cached proofs with the same address (duplicate signers!)
    let duplicate_proofs = vec![
        CachedIngressProof {
            address: test_signer.address(),
            proof: proof1,
        },
        CachedIngressProof {
            address: test_signer.address(), // Same address!
            proof: proof2,
        },
    ];

    // First, add the data transaction and ingress proofs to the database so discovery can find them.
    // Consensus tables (IrysDataTxHeaders) and cache tables (CachedDataRoots, IngressProofs)
    // are in separate envs — write them in two separate transactions.
    {
        use irys_database::tables::{CompactTxHeader, IrysDataTxHeaders};
        genesis_node.node_ctx.db.update_eyre(|tx| {
            tx.put::<IrysDataTxHeaders>(data_tx.id, CompactTxHeader(data_tx.clone()))?;
            Ok(())
        })?;
    }
    {
        genesis_node.node_ctx.db.update_cache_eyre(|tx| {
            irys_database::cache_data_root(tx, &data_tx, None, &geometry)?;
            for cached_proof in &duplicate_proofs {
                irys_database::store_external_ingress_proof_checked(
                    tx,
                    &cached_proof.proof,
                    cached_proof.address,
                    &geometry,
                    Some(u64::MAX),
                    0,
                    0,
                    |_| Ok(Some(0)),
                )?;
            }
            Ok(())
        })?;
    }

    // Create block with evil strategy
    let block_prod_strategy = EvilBlockProdStrategy {
        data_tx: data_tx.clone(),
        duplicate_proofs,
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // Send block to discovery service for prevalidation
    let block_discovery = BlockDiscoveryFacadeImpl::new(
        genesis_node
            .node_ctx
            .service_senders
            .block_discovery
            .clone(),
    );

    // Equal (chunk_start, signer) keys are non-canonical before the overlap
    // scan runs.
    let result = block_discovery.handle_block(block.clone(), false).await;

    assert!(
        matches!(
            result,
            Err(BlockDiscoveryError::BlockValidationError(
                PreValidationError::IngressProofCoverageRule {
                    rule: CoverageRuleError::ProofsNotSorted { group_index: 0, .. },
                    ..
                }
            ))
        ),
        "expected canonical group ordering to reject equal keys, got: {result:?}",
    );

    // Distinct starts make the group canonical, so the overlap scan must now
    // reject [0, 2) and [1, 3) from the same signer.
    let overlapping_proofs = IngressProofsList(vec![
        generate_ingress_proof(
            &test_signer,
            data_tx.data_tree_root,
            data_tx.data_size,
            0,
            2,
            data_bytes.chunks(chunk_size).take(2).map(Ok),
            chain_id,
            anchor,
        )?,
        generate_ingress_proof(
            &test_signer,
            data_tx.data_tree_root,
            data_tx.data_size,
            1,
            3,
            data_bytes.chunks(chunk_size).skip(1).map(Ok),
            chain_id,
            anchor,
        )?,
    ]);
    let mut overlapping_header = (**block.header()).clone();
    overlapping_header.data_ledgers[DataLedger::Publish].proofs = Some(overlapping_proofs);
    genesis_node
        .node_ctx
        .config
        .irys_signer()
        .sign_block_header(&mut overlapping_header)?;
    let mut overlapping_body = block.to_block_body();
    overlapping_body.block_hash = overlapping_header.block_hash;
    let overlapping_block = Arc::new(SealedBlock::new(overlapping_header, overlapping_body)?);
    let result = block_discovery.handle_block(overlapping_block, false).await;
    assert!(
        matches!(
            result,
            Err(BlockDiscoveryError::BlockValidationError(
                PreValidationError::IngressProofCoverageRule {
                    rule: CoverageRuleError::OverlappingProofsForSigner { .. },
                    ..
                }
            ))
        ),
        "expected the no-overlap-per-signer rule, got: {result:?}",
    );

    genesis_node.stop().await;

    Ok(())
}

// This test creates a malicious block producer that omits expected commitments from an epoch block.
// The assertion will fail (block will be discarded) because epoch blocks must contain all
// commitments from the parent's snapshot.
#[test_log::test(tokio::test)]
async fn block_epoch_missing_commitments_gets_rejected() -> eyre::Result<()> {
    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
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
                submit_txs: vec![],
                one_year_txs: vec![],
                thirty_day_txs: vec![],
                publish_txs: PublishLedgerWithTxs {
                    txs: vec![],
                    proofs: None,
                    submit_start_offsets: vec![],
                },
                aggregated_miner_fees: LedgerExpiryBalanceDelta {
                    reward_balance_increment: std::collections::BTreeMap::new(),
                    user_perm_fee_refunds: Vec::new(),
                },
                commitment_refund_events: vec![],
                unstake_refund_events: vec![],
                epoch_snapshot: irys_domain::dummy_epoch_snapshot(),
            })
        }
    }

    // Configure a test network with 2 blocks per epoch
    let num_blocks_in_epoch = 2;
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;
    genesis_config.consensus.get_mut().block_migration_depth = 1;

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);
    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // Post a valid stake commitment to be included in the epoch
    let pledge_tx = genesis_node.post_pledge_commitment(None).await?;
    genesis_node
        .wait_for_mempool(pledge_tx.id(), seconds_to_wait)
        .await?;

    // Mine block 1 to include the commitment
    genesis_node.mine_block().await?;

    // Now mine block 2 (epoch block) WITHOUT expected commitments
    let block_prod_strategy = EvilBlockProdStrategy {
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // Ensure this is an epoch block
    assert_eq!(
        block.header().height % num_blocks_in_epoch as u64,
        0,
        "Block must be an epoch block"
    );
    dbg!(&block);

    let err = send_block_to_block_tree(&genesis_node.node_ctx, block.clone(), false)
        .await
        .expect_err("block with missing commitments should be rejected");

    let err = err.downcast::<PreValidationError>()?;
    assert!(matches!(
        err,
        PreValidationError::InvalidEpochSnapshot { .. }
    ));

    genesis_node.stop().await;

    Ok(())
}

/// Peer mines a block on top of common state with genesis, with gossip disabled.
/// The test sends the block directly to the genesis validation service, so the block
/// never enters the genesis block tree.
///
/// Expectation: the VDF task finds the block missing from the block tree, and its
/// validation is cancelled with `BlockMissing`
#[test_log::test(tokio::test)]
async fn heavy_block_validation_cancels_a_block_missing_from_the_tree() -> eyre::Result<()> {
    let num_blocks_in_epoch = 2;
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().block_tree_depth = 3;
    genesis_config.consensus.get_mut().block_migration_depth = 1;
    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    let peer_node = genesis_node
        .testing_peer_with_assignments(&test_signer)
        .await?;
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;
    peer_node.gossip_disable();
    let (header, _payload, txs) = peer_node.mine_block_without_gossip().await?;
    let event_rx = genesis_node
        .node_ctx
        .service_senders
        .subscribe_block_state_updates();
    let outcome = read_block_from_state(&genesis_node.node_ctx, &header.block_hash, event_rx);

    let body = BlockBody {
        block_hash: header.block_hash,
        commitment_transactions: txs.all_system_txs().cloned().collect(),
        data_transactions: txs.all_data_txs().cloned().collect(),
    };
    let sealed_block = Arc::new(SealedBlock::new(Arc::clone(&header), body)?);

    // send directly to validation service, otherwise (if we send to block tree) block producer of genesis
    // node will wait for this block to be validated for quite a while until it starts mining
    send_block_to_block_validation(&genesis_node.node_ctx, sealed_block)?;

    genesis_node.mine_blocks_without_gossip(3).await?;

    let outcome = outcome.await;

    assert_validation_error(
        outcome,
        |e| {
            matches!(
                e,
                ValidationError::ValidationCancelled {
                    reason: irys_actors::block_validation::ValidationCancelReason::BlockMissing
                }
            )
        },
        "block missing from the tree should be cancelled with BlockMissing",
    );
    genesis_node.stop().await;
    peer_node.stop().await;

    Ok(())
}

/// A publish tx in a block must have a prior Submit ledger inclusion.
/// The DB fallback (`canonical_submit_height`) constrains results to the canonical chain
/// at or below the parent height. This test plants a tx header in the DB at a height far beyond
/// the parent, then builds a block containing that tx in the Publish ledger.
/// The validator must reject it with `PublishTxMissingPriorSubmit`.
#[test_log::test(tokio::test)]
async fn publish_tx_rejected_when_db_submit_inclusion_exceeds_parent_height() -> eyre::Result<()> {
    use irys_database::{
        db::IrysDatabaseExt as _, db_index::set_data_tx_included_height, insert_tx_header,
        tables::MigratedBlockHashes,
    };
    use irys_types::ingress::generate_ingress_proof;
    use reth_db::transaction::DbTxMut as _;

    struct EvilBlockProdStrategy {
        pub prod: ProductionStrategy,
        pub publish_tx: DataTransactionHeader,
        pub proofs: IngressProofsList,
    }

    #[async_trait::async_trait]
    impl BlockProdStrategy for EvilBlockProdStrategy {
        fn inner(&self) -> &BlockProducerInner {
            &self.prod.inner
        }
        async fn get_mempool_txs(
            &self,
            prev_block_header: &IrysBlockHeader,
            _block_timestamp: irys_types::UnixTimestampMs,
        ) -> Result<
            irys_actors::block_producer::MempoolTxsBundle,
            irys_actors::tx_selector::TxSelectorError,
        > {
            Ok(irys_actors::block_producer::MempoolTxsBundle {
                commitment_txs: vec![],
                commitment_txs_to_bill: vec![],
                submit_txs: vec![],
                one_year_txs: vec![],
                thirty_day_txs: vec![],
                publish_txs: PublishLedgerWithTxs {
                    txs: vec![self.publish_tx.clone()],
                    proofs: Some(self.proofs.clone()),
                    submit_start_offsets: vec![0],
                },
                aggregated_miner_fees: LedgerExpiryBalanceDelta {
                    reward_balance_increment: std::collections::BTreeMap::new(),
                    user_perm_fee_refunds: Vec::new(),
                },
                commitment_refund_events: vec![],
                unstake_refund_events: vec![],
                epoch_snapshot: self
                    .inner()
                    .block_tree_guard
                    .read()
                    .get_epoch_snapshot(&prev_block_header.block_hash)
                    .expect("forged producer parent must have an epoch snapshot"),
            })
        }
    }

    // 1. Start a single-node test network
    let mut genesis_config = NodeConfig::testing();
    genesis_config.consensus.get_mut().chunk_size = 32;

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", 20)
        .await;
    // Mine one block so the chain is at height 1 (parent_height for next block = 1)
    genesis_node.mine_block().await?;

    // 2. Create a properly-signed data transaction header for the Publish ledger
    let consensus = &genesis_node.node_ctx.config.consensus;
    let signer = genesis_config.signer();
    let mut fake_tx = DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
        tx: DataTransactionHeaderV1::new(consensus),
        metadata: Default::default(),
    });
    let data = vec![0_u8; 32];
    let anchor = genesis_node.get_anchor().await?;
    fake_tx.data_size = data.len() as u64;
    fake_tx.data_tree_root = signer
        .create_transaction(data.clone(), anchor)?
        .header
        .data_tree_root;
    fake_tx.perm_fee = Some(irys_types::U256::from(1_000).into());
    fake_tx.anchor = anchor;
    let fake_tx = fake_tx.sign(&signer)?;
    let fake_tx_id = fake_tx.id();
    let proof = generate_ingress_proof(
        &signer,
        fake_tx.data_tree_root,
        fake_tx.data_size,
        0,
        1,
        std::iter::once(Ok(data.as_slice())),
        consensus.chain_id,
        anchor,
    )?;

    // 3. Plant the tx in the validator's DB with included_height = 100 and a
    //    MigratedBlockHashes entry at height 100 — so it passes the "is migrated" check
    //    but fails the "included_height <= parent_height" check (parent is at height 1).
    let fake_block_hash = H256::random();
    genesis_node.node_ctx.db.update_eyre(|tx| {
        insert_tx_header(tx, &fake_tx)?;
        set_data_tx_included_height(tx, &fake_tx_id, 100)?;
        tx.put::<MigratedBlockHashes>(100, fake_block_hash)?;
        Ok(())
    })?;

    // 4. Build a block using the evil strategy that puts the tx in the Publish ledger
    let block_prod_strategy = EvilBlockProdStrategy {
        publish_tx: fake_tx,
        proofs: IngressProofsList(vec![proof]),
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
    };

    let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // 5. Send block for validation (skip VDF since we crafted the solution)
    let outcome = send_block_and_read_state(&genesis_node.node_ctx, block.clone(), true).await?;

    // 6. Assert the block is rejected because the DB fallback rejects the tx
    //    (included_height 100 > parent_height 1)
    assert_validation_error(
        outcome,
        |e| {
            matches!(
                e,
                ValidationError::PreValidation(
                    PreValidationError::PublishTxMissingPriorSubmit { .. }
                )
            )
        },
        "publish tx with DB submit inclusion beyond parent height should be rejected",
    );

    genesis_node.stop().await;

    Ok(())
}
