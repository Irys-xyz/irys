mod anchor_canonical_reorg;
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
mod reorg_submit_expiry;
mod rocks_v1_data_poa;
mod same_block_promotion;
mod slow_path_submit_expiry;
mod zero_oracle_price;

use std::sync::Arc;

use crate::utils::{
    BlockValidationOutcome, IrysNodeTest, assert_validation_error, gossip_commitment_to_node,
    read_block_from_state, solution_context,
};
use irys_actors::block_validation::ValidationError;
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
    CommitmentTransaction, DataTransaction, DataTransactionHeader, DataTransactionHeaderV1,
    DataTransactionLedger, H256, H256List, IngressProofsList, IrysBlockHeader,
    IrysTransactionCommon as _, NodeConfig, SealedBlock, SystemTransactionLedger, UnixTimestampMs,
};
use irys_types::{DataLedger, SendTraced as _, SystemLedger};

/// Shared test-setup result used by the Submit/Publish expiry validation tests
/// (`promote_after_submit_expiry.rs`). Sets up a two-node topology and initial
/// Submit data-tx posting step.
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
        // EXACT-equality assertion in `promote_after_submit_expiry.rs`:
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
) -> eyre::Result<()> {
    node_ctx
        .service_senders
        .validation_service
        .send_traced(
            irys_actors::validation_service::ValidationServiceMessage::ValidateBlock {
                block,
                skip_vdf_validation: false,
            },
        )
        .map_err(|e| eyre::eyre!("failed to send block to validation service: {e}"))?;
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
                recovered_signers: vec![
                    self.proofs
                        .0
                        .iter()
                        .flatten()
                        .map(|proof| {
                            proof
                                .to_ingress_proof(&self.publish_tx, self.publish_tx.chain_id)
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

struct EvilCommitmentsStrategy {
    pub prod: ProductionStrategy,
    pub commitments: Vec<CommitmentTransaction>,
    pub bill: bool,
}

#[async_trait::async_trait]
impl BlockProdStrategy for EvilCommitmentsStrategy {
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
        let commitments = self.commitments.clone();
        Ok(irys_actors::block_producer::MempoolTxsBundle {
            commitment_txs: commitments.clone(),
            commitment_txs_to_bill: if self.bill { commitments } else { vec![] },
            submit_txs: vec![],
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

/// Validates 12 commitment, ledger-metadata, direct-validation, and DB submit-inclusion
/// rejections sequentially on a single `testing_with_epochs(4)` node:
///  1. Invalid stake value (`CommitmentValueInvalid`)
///  2. Stake fee below minimum (`CommitmentFeeInsufficient`)
///  3. Invalid pledge value (`CommitmentValueInvalid`)
///  4. Unpledge targeting unowned partition by a pledged miner (`UnpledgePartitionNotOwned`)
///  5. Unpledge with corrupted refund value (`CommitmentValueInvalid`)
///  6. Unstake while account has active pledges (`HasActivePledges`)
///  7. Unstake for never-staked account (`Unstaked`)
///  8. Term ledger metadata injected while Cascade inactive (`InvalidLedgerId`)
///  9. Wrong commitment ordering (`[pledge, stake]` -> `CommitmentWrongOrder`)
/// 10. Unpledge with invalid pledge count (`InvalidPledgeCount`)
/// 11. Direct-to-`validation_service` block missing from `block_tree` (`ValidationCancelled(BlockMissing)`)
/// 12. Publish tx whose DB `included_height > parent_height` (`PublishTxMissingPriorSubmit`)
///     (Note: case 12 writes synthetic `MigratedBlockHashes` DB rows and must stay last.)
#[test_log::test(tokio::test)]
async fn block_commitment_and_metadata_validation_rejections() -> eyre::Result<()> {
    use irys_database::{
        db::IrysDatabaseExt as _, db_index::set_data_tx_included_height, insert_tx_header,
        tables::MigratedBlockHashes,
    };
    use irys_domain::CommitmentSnapshotStatus;
    use irys_types::{CommitmentTypeV2, PledgeDataProvider as _, U256};
    use reth_db::transaction::DbTxMut as _;

    let num_blocks_in_epoch = 4;
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;
    genesis_config.consensus.get_mut().hardforks.cascade = None;
    assert!(
        genesis_config
            .consensus_config()
            .hardforks
            .cascade
            .is_none()
    );

    let test_signer = genesis_config.new_random_signer();
    let evil_signer = genesis_config.new_random_signer();
    let pledged_evil_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer, &evil_signer, &pledged_evil_signer]);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.mine_block().await?;

    let consensus_config = &genesis_node.node_ctx.config.consensus;
    let genesis_signer = genesis_node.cfg.signer();
    let genesis_addr = genesis_signer.address();

    // Give `pledged_evil_signer` a real stake + pledge so case 4 exercises
    // `UnpledgePartitionNotOwned` for an otherwise-eligible pledged miner.
    {
        let mut stake =
            CommitmentTransaction::new_stake(consensus_config, genesis_node.get_anchor().await?);
        pledged_evil_signer.sign_commitment(&mut stake)?;
        genesis_node.post_commitment_tx(&stake).await?;
        genesis_node
            .wait_for_mempool(stake.id(), seconds_to_wait)
            .await?;

        let mut pledge = CommitmentTransaction::new_pledge(
            consensus_config,
            genesis_node.get_anchor().await?,
            genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
            pledged_evil_signer.address(),
        )
        .await;
        pledged_evil_signer.sign_commitment(&mut pledge)?;
        genesis_node.post_commitment_tx(&pledge).await?;
        genesis_node
            .wait_for_mempool(pledge.id(), seconds_to_wait)
            .await?;

        let _ = genesis_node.mine_until_next_epoch().await?;
        let pledged_count = genesis_node
            .node_ctx
            .mempool_pledge_provider
            .as_ref()
            .pledge_count(pledged_evil_signer.address())
            .await;
        assert_eq!(
            pledged_count, 1,
            "pledged_evil_signer must hold 1 active pledge before case 4"
        );
    }

    // 1. Invalid stake value -> CommitmentValueInvalid
    {
        let mut invalid_stake = CommitmentTransaction::new(consensus_config);
        invalid_stake.set_commitment_type(CommitmentTypeV2::Stake);
        invalid_stake.set_anchor(genesis_node.get_anchor().await?);
        invalid_stake.set_signer(genesis_addr);
        invalid_stake.set_fee(consensus_config.mempool.commitment_fee);
        invalid_stake.set_value(U256::from(1_000_000));
        genesis_signer.sign_commitment(&mut invalid_stake)?;

        let strategy = EvilCommitmentsStrategy {
            commitments: vec![invalid_stake],
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| matches!(e, ValidationError::CommitmentValueInvalid { .. }),
            "block with invalid stake value should be rejected",
        );
    }

    // 2. Stake fee below minimum -> CommitmentFeeInsufficient
    {
        let mut invalid_stake = CommitmentTransaction::new(consensus_config);
        invalid_stake.set_commitment_type(CommitmentTypeV2::Stake);
        invalid_stake.set_anchor(genesis_node.get_anchor().await?);
        invalid_stake.set_signer(genesis_addr);
        invalid_stake.set_fee(consensus_config.mempool.commitment_fee - 1);
        invalid_stake.set_value(consensus_config.stake_value.amount);
        genesis_signer.sign_commitment(&mut invalid_stake)?;

        let strategy = EvilCommitmentsStrategy {
            commitments: vec![invalid_stake],
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| matches!(e, ValidationError::CommitmentFeeInsufficient { .. }),
            "block with stake fee below minimum should be rejected",
        );
    }

    // 3. Invalid pledge value -> CommitmentValueInvalid
    {
        let mut invalid_pledge = CommitmentTransaction::new(consensus_config);
        invalid_pledge.set_commitment_type(CommitmentTypeV2::Pledge {
            pledge_count_before_executing: 0,
        });
        invalid_pledge.set_anchor(genesis_node.get_anchor().await?);
        invalid_pledge.set_signer(genesis_addr);
        invalid_pledge.set_fee(consensus_config.mempool.commitment_fee);
        invalid_pledge.set_value(U256::from(1_000_000));
        genesis_signer.sign_commitment(&mut invalid_pledge)?;

        let strategy = EvilCommitmentsStrategy {
            commitments: vec![invalid_pledge],
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| matches!(e, ValidationError::CommitmentValueInvalid { .. }),
            "block with invalid pledge value should be rejected",
        );
    }

    let genesis_assignments = genesis_node.get_partition_assignments(genesis_addr);
    eyre::ensure!(
        genesis_assignments.len() >= 3,
        "genesis node must expose at least three partitions"
    );

    // 4. Unpledge partition not owned by an otherwise-eligible pledged miner -> UnpledgePartitionNotOwned
    {
        let stolen_partition_hash = genesis_assignments[0].partition_hash;
        let mut invalid_unpledge = CommitmentTransaction::new_unpledge(
            consensus_config,
            genesis_node.get_anchor().await?,
            genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
            pledged_evil_signer.address(),
            stolen_partition_hash,
        )
        .await;
        pledged_evil_signer.sign_commitment(&mut invalid_unpledge)?;

        let strategy = EvilCommitmentsStrategy {
            commitments: vec![invalid_unpledge.clone()],
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .ok_or_else(|| eyre::eyre!("Block producer strategy returned no block"))?;

        let _ = gossip_commitment_to_node(&genesis_node, &invalid_unpledge).await;
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| matches!(e, ValidationError::UnpledgePartitionNotOwned { .. }),
            "genesis node should discard block with unpledge referencing unowned partition",
        );
    }

    // 5. Unpledge with invalid refund value -> CommitmentValueInvalid
    {
        let mut unpledge_tx = CommitmentTransaction::new_unpledge(
            consensus_config,
            genesis_node.get_anchor().await?,
            genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
            genesis_addr,
            genesis_assignments[0].partition_hash,
        )
        .await;
        unpledge_tx.set_value(unpledge_tx.value().saturating_add(U256::from(1_u64)));
        genesis_signer.sign_commitment(&mut unpledge_tx)?;

        let strategy = EvilCommitmentsStrategy {
            commitments: vec![unpledge_tx],
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .ok_or_else(|| eyre::eyre!("Block producer strategy returned no block"))?;
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| matches!(e, ValidationError::CommitmentValueInvalid { .. }),
            "block containing invalid unpledge refund amount should be rejected",
        );
    }

    // 6. Unstake with active pledges (shrunk 2 nodes -> 1 node) -> HasActivePledges
    {
        let pledge_count = genesis_node
            .node_ctx
            .mempool_pledge_provider
            .as_ref()
            .pledge_count(genesis_addr)
            .await;
        eyre::ensure!(
            pledge_count > 0,
            "genesis miner must have pledge_count > 0 for this test"
        );
        let mut invalid_unstake =
            CommitmentTransaction::new_unstake(consensus_config, genesis_node.get_anchor().await?);
        invalid_unstake.set_signer(genesis_addr);
        genesis_signer.sign_commitment(&mut invalid_unstake)?;

        let strategy = EvilCommitmentsStrategy {
            commitments: vec![invalid_unstake.clone()],
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .ok_or_else(|| eyre::eyre!("Block producer strategy returned no block"))?;
        let _ = gossip_commitment_to_node(&genesis_node, &invalid_unstake).await;
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| {
                matches!(
                    e,
                    ValidationError::CommitmentSnapshotRejected {
                        status: CommitmentSnapshotStatus::HasActivePledges,
                        ..
                    }
                )
            },
            "Expected CommitmentSnapshotRejected with HasActivePledges status",
        );
    }

    // 7. Unstake for never-staked account -> Unstaked
    {
        let never_staked_addr = evil_signer.address();
        let head_height = genesis_node.get_canonical_chain_height().await;
        let head_block = genesis_node.get_block_by_height(head_height).await?;
        let balance = genesis_node
            .get_balance(never_staked_addr, head_block.evm_block_hash)
            .await;
        eyre::ensure!(
            balance > U256::from(0_u64),
            "user must have balance (was funded in genesis)"
        );
        let epoch_snapshot = genesis_node
            .node_ctx
            .block_tree_guard
            .read()
            .canonical_epoch_snapshot();
        eyre::ensure!(
            !epoch_snapshot
                .commitment_state
                .stake_commitments
                .contains_key(&never_staked_addr),
            "user must not be staked (never submitted stake commitment)"
        );

        let mut invalid_unstake =
            CommitmentTransaction::new_unstake(consensus_config, genesis_node.get_anchor().await?);
        invalid_unstake.set_signer(never_staked_addr);
        evil_signer.sign_commitment(&mut invalid_unstake)?;

        let strategy = EvilCommitmentsStrategy {
            commitments: vec![invalid_unstake.clone()],
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .ok_or_else(|| eyre::eyre!("Block producer strategy returned no block"))?;
        let _ = gossip_commitment_to_node(&genesis_node, &invalid_unstake).await;
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| {
                matches!(
                    e,
                    ValidationError::CommitmentSnapshotRejected {
                        status: CommitmentSnapshotStatus::Unstaked,
                        ..
                    }
                )
            },
            "Expected CommitmentSnapshotRejected with Unstaked status",
        );
    }

    // 8. Term ledger metadata injected while Cascade inactive -> PreValidationError::InvalidLedgerId
    {
        let block_prod_strategy = ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        };
        let (block, _, _) = block_prod_strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();
        assert_eq!(block.header().data_ledgers.len(), 2);

        let mut header = (**block.header()).clone();
        let block_chunks = matches!(header, IrysBlockHeader::V2(_)).then_some(0);
        header.data_ledgers.push(DataTransactionLedger {
            ledger_id: DataLedger::OneYear as u32,
            tx_root: H256::zero(),
            tx_ids: H256List::default(),
            total_chunks: 0,
            expires: Some(365),
            proofs: None,
            required_proof_count: None,
            block_chunks,
        });
        header.data_ledgers.push(DataTransactionLedger {
            ledger_id: DataLedger::ThirtyDay as u32,
            tx_root: H256::zero(),
            tx_ids: H256List::default(),
            total_chunks: 0,
            expires: Some(30),
            proofs: None,
            required_proof_count: None,
            block_chunks,
        });
        genesis_signer.sign_block_header(&mut header)?;
        let mut tampered_body = block.to_block_body();
        tampered_body.block_hash = header.block_hash;
        let tampered_block = Arc::new(
            SealedBlock::new(
                header,
                tampered_body,
                irys_types::ConsensusConfig::testing().chain_id,
            )
            .unwrap(),
        );

        let block_discovery = BlockDiscoveryFacadeImpl::new(
            genesis_node
                .node_ctx
                .service_senders
                .block_discovery
                .clone(),
        );
        let result = block_discovery.handle_block(tampered_block, false).await;
        assert!(
            matches!(
                result,
                Err(BlockDiscoveryError::BlockValidationError(
                    PreValidationError::InvalidLedgerId { .. }
                ))
            ),
            "block with OneYear/ThirtyDay ledgers should be rejected when Cascade is not active, got: {:?}",
            result
        );
    }

    // 9. Wrong commitment order ([pledge, stake]) -> CommitmentWrongOrder
    {
        let mut stake =
            CommitmentTransaction::new_stake(consensus_config, genesis_node.get_anchor().await?);
        stake.set_fee(consensus_config.mempool.commitment_fee * 2);
        test_signer.sign_commitment(&mut stake)?;

        let mut pledge = CommitmentTransaction::new_pledge(
            consensus_config,
            genesis_node.get_anchor().await?,
            genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
            genesis_addr,
        )
        .await;
        genesis_signer.sign_commitment(&mut pledge)?;

        let strategy = EvilCommitmentsStrategy {
            commitments: vec![pledge.clone(), stake.clone()],
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();

        let mut header = (**block.header()).clone();
        header.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment as u32,
            tx_ids: H256List(vec![pledge.id(), stake.id()]),
        }];
        genesis_signer.sign_block_header(&mut header)?;
        let mut tampered_body = block.to_block_body();
        tampered_body.block_hash = header.block_hash;
        let block = Arc::new(SealedBlock::new(
            header,
            tampered_body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);

        gossip_commitment_to_node(&genesis_node, &pledge).await?;
        gossip_commitment_to_node(&genesis_node, &stake).await?;

        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| matches!(e, ValidationError::CommitmentWrongOrder { .. }),
            "block with wrong commitment order should be rejected",
        );
    }

    // 10. Unpledge with invalid pledge count -> CommitmentSnapshotRejected(InvalidPledgeCount)
    // (Run after pledge-dependent checks because gossiping count=3 unpledge updates mempool_pledge_provider.)
    {
        let anchor = genesis_node.get_anchor().await?;
        let target_counts = [3_u64, 2, 4];
        let mut unpledge_txs = Vec::with_capacity(target_counts.len());
        for (idx, assignment) in genesis_assignments
            .iter()
            .take(target_counts.len())
            .enumerate()
        {
            let mut tx = CommitmentTransaction::new_unpledge(
                consensus_config,
                anchor,
                genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
                genesis_addr,
                assignment.partition_hash,
            )
            .await;
            let count = target_counts[idx];
            tx.set_commitment_type(CommitmentTypeV2::Unpledge {
                pledge_count_before_executing: count,
                partition_hash: assignment.partition_hash,
            });
            tx.set_value(CommitmentTransaction::calculate_pledge_value_at_count(
                consensus_config,
                count
                    .checked_sub(1)
                    .ok_or_else(|| eyre::eyre!("pledge count must be greater than zero"))?,
            ));
            genesis_signer.sign_commitment(&mut tx)?;
            unpledge_txs.push(tx);
        }
        for tx in &unpledge_txs {
            let _ = gossip_commitment_to_node(&genesis_node, tx).await;
        }
        let strategy = EvilCommitmentsStrategy {
            commitments: unpledge_txs,
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .ok_or_else(|| eyre::eyre!("Block producer strategy returned no block"))?;
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| {
                matches!(
                    e,
                    ValidationError::CommitmentSnapshotRejected {
                        status: CommitmentSnapshotStatus::InvalidPledgeCount,
                        ..
                    }
                )
            },
            "block containing invalid unpledge count should be rejected",
        );
    }

    // 11. Direct-to-`validation_service` block missing from `block_tree` -> ValidationCancelled(BlockMissing)
    {
        let strategy = ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        };
        let (uninserted_block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .ok_or_else(|| eyre::eyre!("ProductionStrategy returned no block"))?;

        let uninserted_hash = uninserted_block.header().block_hash;
        let event_rx = genesis_node
            .node_ctx
            .service_senders
            .subscribe_block_state_updates();
        let outcome = read_block_from_state(&genesis_node.node_ctx, &uninserted_hash, event_rx);
        send_block_to_block_validation(&genesis_node.node_ctx, uninserted_block)?;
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
            "block sent directly to validation_service without entering block_tree should cancel with BlockMissing",
        );
    }

    // 12. Publish tx whose DB submit inclusion height exceeds parent height -> PublishTxMissingPriorSubmit
    // (Writes synthetic MigratedBlockHashes DB rows, so this case must stay last.)
    {
        struct EvilPublishOneProofStrategy {
            pub prod: ProductionStrategy,
            pub publish_tx: DataTransactionHeader,
            pub proofs: IngressProofsList,
        }

        #[async_trait::async_trait]
        impl BlockProdStrategy for EvilPublishOneProofStrategy {
            fn inner(&self) -> &BlockProducerInner {
                &self.prod.inner
            }
            async fn get_mempool_txs(
                &self,
                prev_block_header: &IrysBlockHeader,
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
                        recovered_signers: vec![
                            self.proofs
                                .0
                                .iter()
                                .flatten()
                                .map(|proof| {
                                    proof
                                        .to_ingress_proof(
                                            &self.publish_tx,
                                            self.publish_tx.chain_id,
                                        )
                                        .recover_signer(&self.inner().config.data_tree_geometry())
                                        .expect("valid test proof")
                                })
                                .collect(),
                        ],
                    },
                    aggregated_miner_fees: LedgerExpiryBalanceDelta::default(),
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

        let mut fake_tx =
            DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1::new(consensus_config),
                metadata: Default::default(),
            });
        // The Publish ledger decoder needs one proof group per commitment, so
        // the tx carries a real data root and a whole-tx proof.
        let data = vec![0_u8; 32];
        let anchor = genesis_node.get_anchor().await?;
        fake_tx.data_size = data.len() as u64;
        fake_tx.data_root = genesis_signer
            .create_transaction(data.clone(), anchor)?
            .header
            .data_root;
        fake_tx.perm_fee = Some(U256::from(1_000).into());
        fake_tx.anchor = anchor;
        let fake_tx = fake_tx.sign(&genesis_signer)?;
        let fake_tx_id = fake_tx.id();
        let proof = irys_types::ingress::generate_ingress_proof(
            &genesis_signer,
            fake_tx.id,
            fake_tx.data_root,
            fake_tx.data_size,
            0,
            1,
            std::iter::once(Ok(data.as_slice())),
            consensus_config.chain_id,
            anchor,
        )?;

        let fake_block_hash = H256::random();
        genesis_node.node_ctx.db.update_eyre(|tx| {
            insert_tx_header(tx, &fake_tx)?;
            set_data_tx_included_height(tx, &fake_tx_id, 100)?;
            tx.put::<MigratedBlockHashes>(100, fake_block_hash)?;
            Ok(())
        })?;

        let strategy = EvilPublishOneProofStrategy {
            publish_tx: fake_tx,
            proofs: IngressProofsList(vec![vec![proof.to_block_proof()]]),
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();
        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, true).await?;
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
    }

    genesis_node.stop().await;
    Ok(())
}

/// Validates all three epoch-block commitment-snapshot mismatch rejections
/// (`PreValidationError::InvalidEpochSnapshot`) on one `testing_with_epochs(2)` node:
///  1. Missing expected commitment (`vec![]`)
///  2. Extra unpledge not included in the epoch (`vec![legitimate_unpledge, extra_unpledge]`)
///  3. Wrong commitment not in the snapshot (`vec![wrong_stake]`)
#[test_log::test(tokio::test)]
async fn block_epoch_snapshot_mismatch_gets_rejected() -> eyre::Result<()> {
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

    let genesis_signer = genesis_node.cfg.signer();
    let genesis_addr = genesis_signer.address();
    let assignments = genesis_node.get_partition_assignments(genesis_addr);
    eyre::ensure!(
        assignments.len() >= 2,
        "genesis node must expose at least two partitions for epoch snapshot mismatch test"
    );

    let consensus = &genesis_node.node_ctx.config.consensus;
    let mut legitimate_unpledge = CommitmentTransaction::new_unpledge(
        consensus,
        genesis_node.get_anchor().await?,
        genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
        genesis_addr,
        assignments[0].partition_hash,
    )
    .await;
    genesis_signer.sign_commitment(&mut legitimate_unpledge)?;

    genesis_node
        .post_commitment_tx(&legitimate_unpledge)
        .await?;
    genesis_node
        .wait_for_mempool(legitimate_unpledge.id(), seconds_to_wait)
        .await?;
    let inclusion_block = genesis_node.mine_block().await?;
    assert_ne!(
        inclusion_block.height % num_blocks_in_epoch as u64,
        0,
        "Inclusion block must not be an epoch block"
    );

    // 1. Missing expected commitment (`vec![]`) -> InvalidEpochSnapshot
    {
        let strategy = EvilCommitmentsStrategy {
            commitments: vec![],
            bill: false,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();
        assert_eq!(
            block.header().height % num_blocks_in_epoch as u64,
            0,
            "Block must be an epoch block"
        );
        let err = send_block_to_block_tree(&genesis_node.node_ctx, block, false)
            .await
            .expect_err("block with missing commitments should be rejected");
        let err = err.downcast::<PreValidationError>()?;
        assert!(matches!(
            err,
            PreValidationError::InvalidEpochSnapshot { .. }
        ));
    }

    // 2. Extra unpledge (`vec![legitimate_unpledge, extra_unpledge]`) -> InvalidEpochSnapshot
    {
        let mut extra_unpledge = CommitmentTransaction::new_unpledge(
            consensus,
            genesis_node.get_anchor().await?,
            genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
            genesis_addr,
            assignments[1].partition_hash,
        )
        .await;
        genesis_signer.sign_commitment(&mut extra_unpledge)?;
        let _ = gossip_commitment_to_node(&genesis_node, &extra_unpledge).await;

        let mut commitments = vec![legitimate_unpledge, extra_unpledge];
        commitments.sort();
        let strategy = EvilCommitmentsStrategy {
            commitments,
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .ok_or_else(|| eyre::eyre!("Block producer strategy returned no block"))?;
        assert_eq!(
            block.header().height % num_blocks_in_epoch as u64,
            0,
            "Malicious block must be at epoch boundary"
        );
        let err = send_block_to_block_tree(&genesis_node.node_ctx, block, false)
            .await
            .expect_err("epoch block with extra unpledge should be rejected");
        let err = err
            .downcast::<PreValidationError>()
            .expect("should be PreValidationError");
        assert!(
            matches!(err, PreValidationError::InvalidEpochSnapshot { .. }),
            "epoch block with extra unpledge should be rejected during pre-validation, got: {:?}",
            err
        );
    }

    // 3. Wrong commitment (`vec![wrong_stake]`) -> InvalidEpochSnapshot
    {
        let mut wrong_commitment =
            CommitmentTransaction::new_stake(consensus, genesis_node.get_anchor().await?);
        wrong_commitment.set_signer(test_signer.address());
        test_signer.sign_commitment(&mut wrong_commitment)?;

        let strategy = EvilCommitmentsStrategy {
            commitments: vec![wrong_commitment],
            bill: false,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();
        assert_eq!(
            block.header().height % num_blocks_in_epoch as u64,
            0,
            "Block must be an epoch block"
        );
        let err = send_block_to_block_tree(&genesis_node.node_ctx, block, false)
            .await
            .expect_err("block with wrong commitment should be rejected");
        let err = err.downcast::<PreValidationError>()?;
        assert!(matches!(
            err,
            PreValidationError::InvalidEpochSnapshot { .. }
        ));
    }

    genesis_node.stop().await;
    Ok(())
}

/// Validates `last_epoch_hash` rules (mid-epoch and first-after-epoch) alongside
/// fee-descending unstake commitment ordering (`[low_fee, high_fee]` rejected with
/// `CommitmentWrongOrder`, shrunk 3 nodes -> 1 node) and valid first-after-epoch acceptance.
#[test_log::test(tokio::test)]
async fn block_last_epoch_hash_and_unstake_order_validation() -> eyre::Result<()> {
    let num_blocks_in_epoch = 4;
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;

    let signer1 = genesis_config.new_random_signer();
    let signer2 = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&signer1, &signer2]);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // Stake signer1 and signer2 with 0 pledges so both can unstake after epoch activation
    let stake1 = genesis_node
        .post_stake_commitment_with_signer(&signer1)
        .await?;
    let stake2 = genesis_node
        .post_stake_commitment_with_signer(&signer2)
        .await?;
    genesis_node
        .wait_for_mempool(stake1.id(), seconds_to_wait)
        .await?;
    genesis_node
        .wait_for_mempool(stake2.id(), seconds_to_wait)
        .await?;

    // Mine block 1 (height = 1) including both stakes
    genesis_node.mine_block().await?;

    // 1. Mid-epoch invalid last_epoch_hash -> PreValidationError::LastEpochHashMismatch
    let block_discovery = BlockDiscoveryFacadeImpl::new(
        genesis_node
            .node_ctx
            .service_senders
            .block_discovery
            .clone(),
    );
    {
        let block_prod_strategy = ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        };
        let (block, _, _) = block_prod_strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();
        let mut header = (**block.header()).clone();
        header.last_epoch_hash = H256::random();
        genesis_config.signer().sign_block_header(&mut header)?;
        let mut tampered_body = block.to_block_body();
        tampered_body.block_hash = header.block_hash;
        let block = Arc::new(
            SealedBlock::new(
                header,
                tampered_body,
                irys_types::ConsensusConfig::testing().chain_id,
            )
            .unwrap(),
        );

        let result = block_discovery.handle_block(block, false).await;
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
    }

    // Mine up to the next epoch boundary (height % N == 0) so signer1 & signer2 stakes activate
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

    // 2. First-after-epoch invalid last_epoch_hash -> PreValidationError::LastEpochHashMismatch
    {
        let block_prod_strategy = ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        };
        let (block_after_epoch, _, _) = block_prod_strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();
        assert_eq!(
            block_after_epoch.header().height % num_blocks_in_epoch_u64,
            1,
            "Must be first block after an epoch boundary"
        );

        let prev = genesis_node
            .get_block_by_hash(&block_after_epoch.header().previous_block_hash)
            .expect("prev header");
        let mut header = (**block_after_epoch.header()).clone();
        header.last_epoch_hash = prev.last_epoch_hash;
        genesis_config.signer().sign_block_header(&mut header)?;
        let mut tampered_body = block_after_epoch.to_block_body();
        tampered_body.block_hash = header.block_hash;
        let block_after_epoch = Arc::new(
            SealedBlock::new(
                header,
                tampered_body,
                irys_types::ConsensusConfig::testing().chain_id,
            )
            .unwrap(),
        );

        let result = block_discovery.handle_block(block_after_epoch, false).await;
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
    }

    // 3. Wrong unstake fee ordering ([low fee, high fee], shrunk 3 -> 1 node) -> CommitmentWrongOrder
    {
        let consensus_config = &genesis_node.node_ctx.config.consensus;
        let base_fee = consensus_config.mempool.commitment_fee;

        let mut unstake_high_fee =
            CommitmentTransaction::new_unstake(consensus_config, genesis_node.get_anchor().await?);
        unstake_high_fee.set_signer(signer1.address());
        unstake_high_fee.set_fee(base_fee * 2);
        signer1.sign_commitment(&mut unstake_high_fee)?;

        let mut unstake_low_fee =
            CommitmentTransaction::new_unstake(consensus_config, genesis_node.get_anchor().await?);
        unstake_low_fee.set_signer(signer2.address());
        unstake_low_fee.set_fee(base_fee);
        signer2.sign_commitment(&mut unstake_low_fee)?;

        let strategy = EvilCommitmentsStrategy {
            commitments: vec![unstake_low_fee.clone(), unstake_high_fee.clone()],
            bill: true,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _, _) = strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();

        let mut header = (**block.header()).clone();
        header.system_ledgers = vec![SystemTransactionLedger {
            ledger_id: SystemLedger::Commitment as u32,
            tx_ids: H256List(vec![unstake_low_fee.id(), unstake_high_fee.id()]),
        }];
        genesis_config.signer().sign_block_header(&mut header)?;
        let mut tampered_body = block.to_block_body();
        tampered_body.block_hash = header.block_hash;
        let block = Arc::new(SealedBlock::new(
            header,
            tampered_body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);

        gossip_commitment_to_node(&genesis_node, &unstake_low_fee).await?;
        gossip_commitment_to_node(&genesis_node, &unstake_high_fee).await?;

        let outcome = send_block_and_read_state(&genesis_node.node_ctx, block, false).await?;
        assert_validation_error(
            outcome,
            |e| matches!(e, ValidationError::CommitmentWrongOrder { .. }),
            "block with unstakes in wrong fee order should be rejected",
        );
    }

    // 4. Positive case: mine a valid first-after-epoch block and expect it to be stored
    {
        let valid_block_after_epoch = genesis_node.mine_block().await?;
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
    }

    genesis_node.stop().await;
    Ok(())
}
