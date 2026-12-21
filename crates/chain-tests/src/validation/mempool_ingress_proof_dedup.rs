use crate::utils::IrysNodeTest;
use irys_database::db::{DatabaseProviderCacheExt as _, IrysDatabaseExt as _};
use irys_types::DataRoot;
use irys_types::ingress::generate_ingress_proof;
use irys_types::{
    DataTransactionHeader, DataTransactionHeaderV1, H256, IrysTransactionCommon as _, NodeConfig,
    U256,
};
use reth_db::transaction::DbTxMut as _;
use tracing::info;

/// Pre-populates the DB with two data roots:
/// - data_root_1: 3 ingress proofs (2 from signer A with different anchors, 1 from signer B) → dedup to 2
/// - data_root_2: 2 ingress proofs (1 from signer A, 1 from signer B) → no dedup needed
#[test_log::test(tokio::test)]
async fn mempool_dedup_ingress_proof_signers() -> eyre::Result<()> {
    let num_blocks_in_epoch = 4;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    let chunk_size = 256_usize;
    genesis_config.consensus.get_mut().chunk_size = chunk_size as u64;
    // Keep the synthetic height-0 Submit inclusion below the branch walk
    // window. V2 selection resolves offsets by hash inside that window and
    // consults migrated metadata only for finalized heights below it.
    genesis_config.consensus.get_mut().block_migration_depth = 1;
    genesis_config.consensus.get_mut().block_tree_depth = 3;
    genesis_config
        .consensus
        .get_mut()
        .mempool
        .tx_anchor_expiry_depth = 3;
    genesis_config
        .consensus
        .get_mut()
        .hardforks
        .frontier
        .number_of_ingress_proofs_total = 2;
    genesis_config
        .consensus
        .get_mut()
        .hardforks
        .frontier
        .number_of_ingress_proofs_from_assignees = 0;

    let signer_a = genesis_config.signer();
    let signer_b = genesis_config.new_random_signer();
    genesis_config.fund_genesis_accounts(vec![&signer_b]);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config)
        .start_and_wait_for_packing("GENESIS", 20)
        .await;

    genesis_node
        .post_stake_commitment_with_signer(&signer_b)
        .await?;
    genesis_node.mine_until_next_epoch().await?;

    let epoch_snapshot = genesis_node
        .node_ctx
        .block_tree_guard
        .read()
        .canonical_epoch_snapshot();
    let total_staked = epoch_snapshot.commitment_state.stake_commitments.len();
    info!(
        signer_a = ?signer_a.address(),
        signer_b = ?signer_b.address(),
        total_staked,
        "Checking staking status before proof creation"
    );
    assert!(
        epoch_snapshot.is_staked(signer_a.address()),
        "Signer A (genesis) should be staked"
    );
    assert!(
        epoch_snapshot.is_staked(signer_b.address()),
        "Signer B should be staked after mining to next epoch"
    );

    genesis_node.wait_until_block_index_height(3, 20).await?;
    let anchor = genesis_node
        .get_block_by_height_from_index(2, false)?
        .block_hash;
    let anchor2 = genesis_node
        .get_block_by_height_from_index(3, false)?
        .block_hash;
    assert_ne!(anchor, anchor2, "need two distinct anchors");

    let chain_id = genesis_node.node_ctx.config.consensus.chain_id;
    let mk_chunks = |cs: Vec<Vec<u8>>| cs.into_iter().map(Ok);

    let data_bytes_1 = vec![0_u8; chunk_size * 2];
    let chunks_1: Vec<Vec<u8>> = data_bytes_1.chunks(chunk_size).map(Vec::from).collect();
    let data_root_1 = signer_a
        .create_transaction(data_bytes_1.clone(), anchor)?
        .header
        .data_root
        .0;

    let data_tx_1 = DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
        tx: DataTransactionHeaderV1 {
            id: H256::zero(),
            anchor,
            signer: signer_a.address(),
            data_root: DataRoot(data_root_1),
            data_size: data_bytes_1.len() as u64,
            prefix_size: 0,
            term_fee: U256::from(1000).into(),
            perm_fee: Some(U256::from(1000).into()),
            ledger_id: 0,
            metadata_format: 0,
            chain_id,
            signature: Default::default(),
        },
        metadata: irys_types::DataTransactionMetadata::new(),
    })
    .sign(&signer_a)?;
    let geometry = genesis_node.node_ctx.config.data_tree_geometry();
    let data_commitment_1 = data_tx_1.data_commitment(&geometry);

    let proof_1a1 = generate_ingress_proof(
        &signer_a,
        data_tx_1.id,
        data_tx_1.data_root,
        data_tx_1.data_size,
        0,
        geometry.chunk_count(data_tx_1.data_size)?,
        mk_chunks(chunks_1.clone()),
        chain_id,
        anchor,
    )?;
    let proof_1a2 = generate_ingress_proof(
        &signer_a,
        data_tx_1.id,
        data_tx_1.data_root,
        data_tx_1.data_size,
        0,
        geometry.chunk_count(data_tx_1.data_size)?,
        mk_chunks(chunks_1.clone()),
        chain_id,
        anchor2,
    )?;
    let proof_1b = generate_ingress_proof(
        &signer_b,
        data_tx_1.id,
        data_tx_1.data_root,
        data_tx_1.data_size,
        0,
        geometry.chunk_count(data_tx_1.data_size)?,
        mk_chunks(chunks_1),
        chain_id,
        anchor,
    )?;

    let data_bytes_2 = vec![1_u8; chunk_size * 2];
    let chunks_2: Vec<Vec<u8>> = data_bytes_2.chunks(chunk_size).map(Vec::from).collect();
    let data_root_2 = signer_a
        .create_transaction(data_bytes_2.clone(), anchor)?
        .header
        .data_root
        .0;
    assert_ne!(data_root_1, data_root_2);

    let data_tx_2 = DataTransactionHeader::V1(irys_types::DataTransactionHeaderV1WithMetadata {
        tx: DataTransactionHeaderV1 {
            id: H256::zero(),
            anchor,
            signer: signer_a.address(),
            data_root: DataRoot(data_root_2),
            data_size: data_bytes_2.len() as u64,
            prefix_size: 0,
            term_fee: U256::from(1000).into(),
            perm_fee: Some(U256::from(1000).into()),
            ledger_id: 0,
            metadata_format: 0,
            chain_id,
            signature: Default::default(),
        },
        metadata: irys_types::DataTransactionMetadata::new(),
    })
    .sign(&signer_a)?;

    let proof_2a = generate_ingress_proof(
        &signer_a,
        data_tx_2.id,
        data_tx_2.data_root,
        data_tx_2.data_size,
        0,
        geometry.chunk_count(data_tx_2.data_size)?,
        mk_chunks(chunks_2.clone()),
        chain_id,
        anchor,
    )?;
    let proof_2b = generate_ingress_proof(
        &signer_b,
        data_tx_2.id,
        data_tx_2.data_root,
        data_tx_2.data_size,
        0,
        geometry.chunk_count(data_tx_2.data_size)?,
        mk_chunks(chunks_2),
        chain_id,
        anchor,
    )?;

    // Store both data txs and all proofs in the DB.
    // We also set included_height metadata AND plant a synthetic canonical block
    // at height 0 carrying both txs in its Submit ledger (repointing
    // `MigratedBlockHashes[0]`), so the tx selector's canonical DB fallback
    // (`canonical_submit_height`, now content-verified) finds them as prior
    // submit inclusions. Genesis carries no data txs, so a bare metadata + MBH
    // hint no longer suffices. The selector reads this via the fallback only;
    // the by-hash tree fold is unaffected (it follows parent pointers).
    use irys_types::DataLedger;
    crate::utils::plant_canonical_block(
        &genesis_node.node_ctx.db,
        0,
        vec![(DataLedger::Submit, vec![data_tx_1.id, data_tx_2.id], 4)],
    )?;

    {
        use irys_database::tables::{CompactTxHeader, IrysDataTxHeaders};
        genesis_node.node_ctx.db.update_eyre(|tx| {
            tx.put::<IrysDataTxHeaders>(
                data_tx_1.id,
                CompactTxHeader::for_key(data_tx_1.clone(), data_tx_1.id)?,
            )?;
            irys_database::db_index::set_data_tx_included_height(tx, &data_tx_1.id, 0)?;
            tx.put::<IrysDataTxHeaders>(
                data_tx_2.id,
                CompactTxHeader::for_key(data_tx_2.clone(), data_tx_2.id)?,
            )?;
            irys_database::db_index::set_data_tx_included_height(tx, &data_tx_2.id, 0)?;
            Ok(())
        })?;
    }
    {
        use irys_database::tables::{CompactCachedIngressProof, IngressProofs};
        use irys_types::ingress::CachedIngressProof;
        genesis_node.node_ctx.db.update_cache_eyre(|tx| {
            // Insert data_root_1 proofs directly to bypass store_external_ingress_proof_checked dedup
            irys_database::cache_data_root(tx, &data_tx_1, None, &geometry)?;
            for (proof, address) in [
                (&proof_1a1, signer_a.address()),
                (&proof_1a2, signer_a.address()),
                (&proof_1b, signer_b.address()),
            ] {
                tx.put::<IngressProofs>(
                    proof.tx_id,
                    CompactCachedIngressProof(CachedIngressProof {
                        address,
                        proof: proof.clone(),
                    }),
                )?;
            }
            irys_database::cache_data_root(tx, &data_tx_2, None, &geometry)?;
            for (proof, address) in [
                (&proof_2a, signer_a.address()),
                (&proof_2b, signer_b.address()),
            ] {
                irys_database::store_external_ingress_proof_checked(
                    tx,
                    proof,
                    address,
                    &geometry,
                    Some(u64::MAX),
                    0,
                    0,
                    |_| Ok(Some(0)),
                )?;
            }
            Ok(())
        })?;
        genesis_node.node_ctx.db.view_cache_eyre(|tx| {
            let stored_1 = irys_database::ingress_proofs_by_tx(tx, data_tx_1.id)?;
            assert_eq!(
                stored_1.len(),
                3,
                "expected 3 ingress proofs for data_root_1"
            );
            let stored_2 = irys_database::ingress_proofs_by_tx(tx, data_tx_2.id)?;
            assert_eq!(
                stored_2.len(),
                2,
                "expected 2 ingress proofs for data_root_2"
            );
            Ok(())
        })?;
    }

    // Both txs should appear as publish candidates
    let (_submit, publish, _commit) = genesis_node
        .wait_for_mempool_best_txs_shape(0, 2, 0, 20)
        .await?;

    let proofs = publish.proofs.expect("publish txs should have proofs");

    let full_proofs = proofs
        .iter()
        .zip(&publish.txs)
        .flat_map(|(group, tx)| {
            group.iter().map(|proof| {
                proof.to_ingress_proof(tx, genesis_node.node_ctx.config.consensus.chain_id)
            })
        })
        .collect::<Vec<_>>();
    assert_eq!(
        full_proofs.len(),
        4,
        "expected 4 total proofs, got {}",
        full_proofs.len()
    );

    let signers: Vec<_> = full_proofs
        .iter()
        .map(|p| p.recover_signer(&geometry).unwrap())
        .collect();
    let signer_a_count = signers.iter().filter(|&&s| s == signer_a.address()).count();
    let signer_b_count = signers.iter().filter(|&&s| s == signer_b.address()).count();
    assert_eq!(
        signer_a_count, 2,
        "signer A should have 1 proof per data root"
    );
    assert_eq!(
        signer_b_count, 2,
        "signer B should have 1 proof per data root"
    );

    // Block validation path: a signer's proofs for one commitment must never
    // overlap, and each group is sorted by (chunk_start, signer). An evil block
    // carrying proof_1a1 and proof_1a2 (both [0, 2) from signer A) has equal
    // sort keys and is rejected before the overlap scan runs.
    {
        use crate::utils::solution_context;
        use irys_actors::{
            BlockProdStrategy, BlockProducerInner, ProductionStrategy, async_trait,
            block_discovery::{
                BlockDiscoveryError, BlockDiscoveryFacade as _, BlockDiscoveryFacadeImpl,
            },
            block_producer::ledger_expiry::LedgerExpiryBalanceDelta,
            block_validation::PreValidationError,
            ingress_proof_coverage::CoverageRuleError,
            shadow_tx_generator::PublishLedgerWithTxs,
        };
        use irys_types::{
            IngressProofsList, IrysBlockHeader, SealedBlock, ingress::CachedIngressProof,
        };
        use std::sync::Arc;

        struct EvilDupProofStrategy {
            pub prod: ProductionStrategy,
            pub data_tx: DataTransactionHeader,
            pub duplicate_proofs: Vec<CachedIngressProof>,
        }

        #[async_trait::async_trait]
        impl BlockProdStrategy for EvilDupProofStrategy {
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
                let proofs = IngressProofsList(vec![
                    self.duplicate_proofs
                        .iter()
                        .map(|p| p.proof.to_block_proof())
                        .collect(),
                ]);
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
                        recovered_signers: vec![
                            proofs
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

        assert_eq!(proof_1a1.data_commitment(&geometry)?, data_commitment_1);
        assert_eq!(proof_1a2.data_commitment(&geometry)?, data_commitment_1);
        assert_eq!(proof_1a1.recover_signer(&geometry)?, signer_a.address());
        assert_eq!(proof_1a2.recover_signer(&geometry)?, signer_a.address());

        let duplicate_proofs = vec![
            CachedIngressProof {
                address: signer_a.address(),
                proof: proof_1a1,
            },
            CachedIngressProof {
                address: signer_a.address(),
                proof: proof_1a2,
            },
        ];

        let block_prod_strategy = EvilDupProofStrategy {
            data_tx: data_tx_1.clone(),
            duplicate_proofs,
            prod: ProductionStrategy {
                inner: genesis_node.node_ctx.block_producer_inner.clone(),
            },
        };
        let (block, _adjustment_stats, _eth_payload) = block_prod_strategy
            .fully_produce_new_block_without_gossip(
                &solution_context(&genesis_node.node_ctx).await?,
            )
            .await?
            .unwrap();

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
                    PreValidationError::IngressProofCoverageRule {
                        rule: CoverageRuleError::ProofsNotSorted { group_index: 0, .. },
                        ..
                    }
                ))
            ),
            "expected canonical group ordering to reject equal keys, got: {result:?}",
        );

        // Distinct starts make the group canonical, so the overlap scan must now
        // reject [0, 2) and [1, 2) from the same signer.
        let overlapping_proofs = IngressProofsList(vec![vec![
            generate_ingress_proof(
                &signer_a,
                data_tx_1.id,
                data_tx_1.data_root,
                data_tx_1.data_size,
                0,
                2,
                data_bytes_1.chunks(chunk_size).map(Ok),
                chain_id,
                anchor,
            )?
            .to_block_proof(),
            generate_ingress_proof(
                &signer_a,
                data_tx_1.id,
                data_tx_1.data_root,
                data_tx_1.data_size,
                1,
                2,
                data_bytes_1.chunks(chunk_size).skip(1).map(Ok),
                chain_id,
                anchor,
            )?
            .to_block_proof(),
        ]]);
        let mut overlapping_header = (**block.header()).clone();
        overlapping_header.data_ledgers[DataLedger::Publish].proofs = Some(overlapping_proofs);
        genesis_node
            .node_ctx
            .config
            .irys_signer()
            .sign_block_header(&mut overlapping_header)?;
        let mut overlapping_body = block.to_block_body();
        overlapping_body.block_hash = overlapping_header.block_hash;
        let overlapping_block = Arc::new(SealedBlock::new(
            overlapping_header,
            overlapping_body,
            irys_types::ConsensusConfig::testing().chain_id,
        )?);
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
    }

    genesis_node.stop().await;
    Ok(())
}
