// This test verifies that a block containing a transaction in both the Submit and Publish
// ledgers (same-block promotion) passes full validation on a peer node. A custom
// BlockProdStrategy isolates validator acceptance from mempool selection.

use crate::utils::{BlockValidationOutcome, IrysNodeTest, solution_context};
use crate::validation::send_block_and_read_state;
use irys_actors::block_validation::{PreValidationError, ValidationError};
use irys_actors::{
    BlockProdStrategy, BlockProducerInner, ProductionStrategy, async_trait,
    block_producer::ledger_expiry::LedgerExpiryBalanceDelta,
    shadow_tx_generator::PublishLedgerWithTxs,
};
use irys_domain::BlockTreeReadGuard;
use irys_types::ingress::{CachedIngressProof, generate_ingress_proof};
use irys_types::{
    BoundedFee, DataLedger, DataTransactionHeader, IngressProofsList, IrysBlockHeader, NodeConfig,
    UnixTimestamp, UnixTimestampMs, hardfork_config::Fission,
};

#[test_log::test(tokio::test)]
async fn heavy_same_block_promotion_accepted_by_peer() -> eyre::Result<()> {
    use irys_config::StorageSubmodulesConfig;
    use irys_types::storage_pricing::ReplicaCount;

    struct SameBlockPromotionStrategy {
        pub prod: ProductionStrategy,
        pub data_tx: DataTransactionHeader,
        pub proofs: IngressProofsList,
        pub block_tree_guard: BlockTreeReadGuard,
    }

    #[async_trait::async_trait]
    impl BlockProdStrategy for SameBlockPromotionStrategy {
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
            // Include the tx in both submit and publish ledgers — same-block promotion.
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

    // 1. Configure genesis node
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing();
    genesis_config.consensus.get_mut().chunk_size = 32;
    genesis_config.consensus.get_mut().num_chunks_in_partition = 20;
    genesis_config
        .consensus
        .get_mut()
        .num_chunks_in_recall_range = 10;
    genesis_config.consensus.get_mut().num_partitions_per_slot = ReplicaCount::new(1);
    // Fission activates at the first epoch block after genesis, as on a chain
    // that schedules it later. The Submit slot assignees below depend on that.
    let activation_timestamp = crate::block_production::partition_resize::activation_after_genesis(
        genesis_config.consensus.get_mut(),
    );
    let entropy_packing_iterations = genesis_config
        .consensus
        .get_mut()
        .entropy_packing_iterations;
    genesis_config.consensus.get_mut().hardforks.fission = Some(Fission {
        entropy_packing_iterations,
        activation_timestamp,
        partition_chunks: 8,
        recall_chunks: 2,
        target_ingress_bytes_per_second: 256,
        minimum_partition_ids: 20,
        activation_difficulty: None,
    });
    genesis_config
        .consensus
        .get_mut()
        .hardforks
        .frontier
        .number_of_ingress_proofs_total = 1;
    genesis_config
        .consensus
        .get_mut()
        .hardforks
        .frontier
        .number_of_ingress_proofs_from_assignees = 1;

    let test_signer = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&test_signer]);

    let genesis_builder = IrysNodeTest::new_genesis(genesis_config.clone());
    StorageSubmodulesConfig::load_for_test(genesis_builder.temp_dir.path().to_path_buf(), 20)?;
    let genesis_node = genesis_builder
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;

    // 2. Spawn peer node for independent validation
    let peer_config = genesis_node.testing_peer_with_signer(&test_signer);
    let peer_node = IrysNodeTest::new(peer_config).start_with_name("PEER").await;

    // 3. Mine through assignment and keep the peer on the same parent.
    genesis_node.mine_blocks(8).await?;
    peer_node.wait_until_height(8, seconds_to_wait).await?;
    let parent_epoch_snapshot = genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    assert!(
        irys_actors::block_validation::submit_slot_assignees(&parent_epoch_snapshot, 0)
            .contains(&genesis_config.signer().address()),
        "the proof signer must be assigned to the same-block Submit slot"
    );

    // 4. Create a properly-priced publish data transaction via the price endpoint
    let data = vec![42_u8; 96]; // 3 chunks of 32 bytes
    let tx = genesis_node
        .post_publish_data_tx(&test_signer, data.clone())
        .await?;

    // 5. Manually generate an ingress proof signed by the genesis signer (who is staked).
    //    We can't rely on auto-generation because the tx hasn't been confirmed in submit
    //    yet — that's the whole point of same-block promotion.
    let genesis_signer = genesis_config.signer();
    let chunk_size = genesis_config.consensus_config().chunk_size as usize;
    let chunks: Vec<Vec<u8>> = data.chunks(chunk_size).map(Vec::from).collect();
    let anchor = genesis_node.get_anchor().await?;
    let manual_proof = generate_ingress_proof(
        &genesis_signer,
        tx.header.id,
        tx.header.data_root,
        tx.header.data_size,
        0,
        genesis_config
            .consensus_config()
            .data_tree_geometry()?
            .chunk_count(tx.header.data_size)?,
        chunks.iter().map(|c| Ok(c.as_slice())),
        genesis_config.consensus_config().chain_id,
        anchor,
    )?;
    let proofs_list = IngressProofsList(vec![vec![manual_proof.to_block_proof()]]);
    let mut older_tx = tx.clone();
    older_tx.header.metadata_format = 0xa5;
    let older_tx = test_signer.sign_transaction(older_tx)?;
    let older_proof = generate_ingress_proof(
        &genesis_signer,
        older_tx.header.id,
        older_tx.header.data_root,
        older_tx.header.data_size,
        0,
        genesis_config
            .consensus_config()
            .data_tree_geometry()?
            .chunk_count(older_tx.header.data_size)?,
        chunks.iter().map(|c| Ok(c.as_slice())),
        genesis_config.consensus_config().chain_id,
        anchor,
    )?;

    // 6. Build the same-block promotion strategy
    let strategy = SameBlockPromotionStrategy {
        data_tx: tx.header.clone(),
        proofs: proofs_list,
        prod: ProductionStrategy {
            inner: genesis_node.node_ctx.block_producer_inner.clone(),
        },
        block_tree_guard: genesis_node.node_ctx.block_tree_guard.clone(),
    };

    // 7. Produce the block without gossip
    let (block, _adjustment_stats, _eth_payload) = strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .unwrap();

    // Verify the block structure: tx appears in both submit and publish ledgers
    let header = block.header();
    assert!(
        header.data_ledgers[DataLedger::Submit]
            .tx_ids
            .contains(&tx.header.id),
        "Block submit ledger should contain the transaction"
    );
    assert!(
        header.data_ledgers[DataLedger::Publish]
            .tx_ids
            .contains(&tx.header.id),
        "Block publish ledger should contain the transaction"
    );

    let mut wrong_header = (**block.header()).clone();
    wrong_header.data_ledgers[DataLedger::Publish].proofs =
        Some(IngressProofsList(vec![vec![older_proof.to_block_proof()]]));
    genesis_config
        .signer()
        .sign_block_header(&mut wrong_header)?;
    let mut wrong_body = block.to_block_body();
    wrong_body.block_hash = wrong_header.block_hash;
    let wrong_block = std::sync::Arc::new(irys_types::SealedBlock::new(
        wrong_header,
        wrong_body,
        irys_types::ConsensusConfig::testing().chain_id,
    )?);
    let wrong_outcome = send_block_and_read_state(&peer_node.node_ctx, wrong_block, false).await?;
    assert!(matches!(
        wrong_outcome,
        BlockValidationOutcome::Discarded(ValidationError::PreValidation(
            PreValidationError::UnstakedIngressProofSigner { .. }
        ))
    ));

    // 8. Send block to peer node for full validation — this is the core assertion.
    //    The peer has never seen this tx before; it validates entirely from the block.
    let peer_outcome = send_block_and_read_state(&peer_node.node_ctx, block.clone(), false).await?;
    assert!(
        matches!(peer_outcome, BlockValidationOutcome::StoredOnNode(_)),
        "Peer should accept block with same-block promotion, got: {:?}",
        peer_outcome
    );

    // 9. Also validate on genesis node for completeness
    let genesis_outcome =
        send_block_and_read_state(&genesis_node.node_ctx, block.clone(), false).await?;
    assert!(
        matches!(genesis_outcome, BlockValidationOutcome::StoredOnNode(_)),
        "Genesis should accept block with same-block promotion, got: {:?}",
        genesis_outcome
    );

    peer_node.stop().await;
    genesis_node.stop().await;

    Ok(())
}

#[test_log::test(tokio::test)]
async fn heavy_same_block_promotion_uses_sealed_submit_order_for_assigned_ranges()
-> eyre::Result<()> {
    use irys_config::StorageSubmodulesConfig;
    use irys_database::{
        db::DatabaseProviderCacheExt as _,
        tables::{CompactCachedIngressProof, IngressProofs},
    };
    use irys_types::storage_pricing::ReplicaCount;

    let seconds_to_wait = 20;
    let mut config = NodeConfig::testing_with_epochs(4);
    config.consensus.get_mut().chunk_size = 32;
    config.consensus.get_mut().num_chunks_in_partition = 20;
    config.consensus.get_mut().num_chunks_in_recall_range = 10;
    config.consensus.get_mut().num_partitions_per_slot = ReplicaCount::new(1);
    config
        .consensus
        .get_mut()
        .difficulty_adjustment
        .difficulty_adjustment_interval = 6;
    let entropy_packing_iterations = config.consensus.get_mut().entropy_packing_iterations;
    config.consensus.get_mut().hardforks.fission = Some(Fission {
        entropy_packing_iterations,
        activation_timestamp: UnixTimestamp::from_secs(0),
        partition_chunks: 8,
        recall_chunks: 2,
        target_ingress_bytes_per_second: 256,
        minimum_partition_ids: 20,
        activation_difficulty: None,
    });
    config
        .consensus
        .get_mut()
        .hardforks
        .frontier
        .number_of_ingress_proofs_total = 1;
    config
        .consensus
        .get_mut()
        .hardforks
        .frontier
        .number_of_ingress_proofs_from_assignees = 1;

    let signer = config.signer();
    let genesis_builder = IrysNodeTest::new_genesis(config.clone());
    StorageSubmodulesConfig::load_for_test(genesis_builder.temp_dir.path().to_path_buf(), 20)?;
    let genesis_node = genesis_builder
        .start_and_wait_for_packing("ORDERED_PRODUCER", seconds_to_wait)
        .await;
    let peer_node = IrysNodeTest::new(genesis_node.testing_peer_with_signer(&signer))
        .start_with_name("ORDERED_VALIDATOR")
        .await;
    genesis_node.mine_blocks(8).await?;
    peer_node.wait_until_height(8, seconds_to_wait).await?;
    let parent_epoch_snapshot = genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    assert_eq!(parent_epoch_snapshot.partition_chunks(), 8);
    for slot_index in [0, 1] {
        assert!(
            irys_actors::block_validation::submit_slot_assignees(
                &parent_epoch_snapshot,
                slot_index,
            )
            .contains(&signer.address()),
            "the parent snapshot must assign the signer to touched slot {slot_index}"
        );
    }

    let (target_tx, target_data, earlier_tx) = {
        let mut nonce = 0_u16;
        loop {
            let mut target_data = vec![0_u8; 10 * 32];
            target_data[0..2].copy_from_slice(&nonce.to_be_bytes());
            let mut earlier_data = vec![1_u8; 2 * 32];
            earlier_data[0..2].copy_from_slice(&nonce.to_be_bytes());
            let target_tx = genesis_node
                .create_signed_data_tx(&signer, target_data.clone())
                .await?;
            let earlier_tx = genesis_node
                .create_signed_data_tx(&signer, earlier_data)
                .await?;
            let target_wins_fee_order = BoundedFee::cmp_fee_then_id(
                (&target_tx.header.user_fee(), &target_tx.header.id),
                (&earlier_tx.header.user_fee(), &earlier_tx.header.id),
            )
            .is_gt();
            if target_wins_fee_order && earlier_tx.header.compare_tx(&target_tx.header).is_lt() {
                break (target_tx, target_data, earlier_tx);
            }
            nonce = nonce.checked_add(1).expect("an id-order draw within u16");
        }
    };

    genesis_node
        .ingest_data_tx(target_tx.header.clone())
        .await?;
    genesis_node
        .ingest_data_tx(earlier_tx.header.clone())
        .await?;

    let proof_anchor = genesis_node.get_anchor().await?;
    let chain_id = config.consensus_config().chain_id;
    let first_proof = generate_ingress_proof(
        &signer,
        target_tx.header.id,
        target_tx.header.data_root,
        target_tx.header.data_size,
        0,
        6,
        target_data[..6 * 32].chunks(32).map(Ok::<_, eyre::Report>),
        chain_id,
        proof_anchor,
    )?;
    let second_proof = generate_ingress_proof(
        &signer,
        target_tx.header.id,
        target_tx.header.data_root,
        target_tx.header.data_size,
        6,
        10,
        target_data[6 * 32..].chunks(32).map(Ok::<_, eyre::Report>),
        chain_id,
        proof_anchor,
    )?;
    genesis_node.node_ctx.db.update_cache_eyre(|tx| {
        for proof in [&first_proof, &second_proof] {
            tx.put::<IngressProofs>(
                proof.tx_id,
                CompactCachedIngressProof(CachedIngressProof {
                    address: signer.address(),
                    proof: proof.clone(),
                }),
            )?;
        }
        Ok(())
    })?;

    let parent = genesis_node
        .get_block_by_height(genesis_node.get_canonical_chain_height().await)
        .await?;
    let selected = genesis_node.get_best_mempool_tx(parent.block_hash).await?;
    assert_eq!(
        selected
            .publish_tx
            .txs
            .iter()
            .map(|tx| tx.id)
            .collect::<Vec<_>>(),
        vec![target_tx.header.id]
    );
    let selected_ranges = selected
        .publish_tx
        .proofs
        .as_ref()
        .expect("the target has assigned proofs")
        .iter()
        .flatten()
        .map(|proof| (proof.chunk_start, proof.chunk_end))
        .collect::<Vec<_>>();
    assert_eq!(selected_ranges, vec![(0, 6), (6, 10)]);
    assert_eq!(
        selected
            .submit_tx
            .iter()
            .map(|tx| tx.id)
            .collect::<Vec<_>>(),
        vec![earlier_tx.header.id, target_tx.header.id]
    );

    genesis_node.wait_for_packing(seconds_to_wait).await;
    let block = genesis_node.mine_block().await?;
    assert!(
        block.data_ledgers[DataLedger::Publish]
            .tx_ids
            .contains(&target_tx.header.id),
        "the honest producer must include the same-block Publish"
    );
    assert_eq!(
        block.data_ledgers[DataLedger::Publish]
            .proofs
            .as_ref()
            .expect("the produced Publish ledger has proofs")
            .iter()
            .flatten()
            .map(|proof| (proof.chunk_start, proof.chunk_end))
            .collect::<Vec<_>>(),
        vec![(0, 6), (6, 10)]
    );
    // The exact produced block must be canonical on the peer, proving that it
    // accepted these offsets and assignee rules rather than another block
    // at the same height.
    let peer_block_hash = peer_node
        .wait_until_height(block.height, seconds_to_wait)
        .await?;
    assert_eq!(peer_block_hash, block.block_hash);

    peer_node.stop().await;
    genesis_node.stop().await;
    Ok(())
}
