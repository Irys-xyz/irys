use crate::utils::*;
use actix_web::{http::StatusCode, test};
use alloy_core::primitives::U256;
use alloy_genesis::GenesisAccount;
use irys_actors::mempool_service::TxIngressError;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_types::{
    Base64, BoundedFee, CommitmentTransaction, CommitmentTypeV1, ConsensusConfig, DataLedger,
    DataTransactionHeader, H256, IrysTransactionCommon as _, NodeConfig, TxChunkOffset,
    UnixTimestamp, UnpackedChunk, hardfork_config::Cascade, irys::IrysSigner,
    storage_pricing::calculate_term_fee_from_config,
};
use rust_decimal_macros::dec;

/// Consolidated single-node ingress & preheader validation suite on default `NodeConfig::testing()`.
///
/// Ordering is significant to prevent cross-case state interference on the shared node:
/// - Phase A: read-only / rejected data & commitment checks (zero mempool or chunk-cache mutations)
/// - Phase B: preheader rejections asserting `chunk_cache_count == 0` BEFORE cache fill
/// - Phase C: valid & signature ingress checks (each valid commitment uses a distinct signer)
/// - Phase D: fills the 64-chunk preheader cache (`preheader_rejects_when_cache_full`)
/// - Phase E: mines 1 block (`staked_stake_and_pledge_tampered_id_rejected_on_ingress`)
#[test_log::test(tokio::test)]
async fn test_api_and_mempool_ingress_validation() -> eyre::Result<()> {
    let mut genesis_config = NodeConfig::testing();
    let unfunded_zero = genesis_config.new_random_signer();
    let unfunded_one = genesis_config.new_random_signer();
    let data_signer = genesis_config.new_random_signer();
    let commit_invalid_signer = genesis_config.new_random_signer();
    let commit_valid_signers: Vec<IrysSigner> =
        (0..7).map(|_| genesis_config.new_random_signer()).collect();
    let preheader_signer = genesis_config.new_random_signer();

    genesis_config.consensus.extend_genesis_accounts(vec![
        (
            unfunded_zero.address(),
            GenesisAccount {
                balance: U256::ZERO,
                ..Default::default()
            },
        ),
        (
            unfunded_one.address(),
            GenesisAccount {
                balance: U256::from(1),
                ..Default::default()
            },
        ),
    ]);

    let mut funded_signers: Vec<&IrysSigner> =
        vec![&data_signer, &commit_invalid_signer, &preheader_signer];
    funded_signers.extend(commit_valid_signers.iter());
    genesis_config.fund_genesis_accounts(funded_signers);

    let genesis_node = IrysNodeTest::new_genesis(genesis_config.clone())
        .start()
        .await;
    let app = genesis_node.start_public_api().await;
    let consensus = genesis_config.consensus_config();

    // ─── Phase A: Read-only / rejected data & commitment checks ───

    // 1. Rejects underpriced term fee (EMA pricing check)
    {
        let data = vec![42_u8; 96];
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await
            .expect("Failed to get price");
        let insufficient_term_fee = BoundedFee::new((price_info.term_fee * 9) / 10);
        let tx = data_signer
            .create_publish_transaction(
                data,
                genesis_node.get_anchor().await?,
                price_info.perm_fee.into(),
                insufficient_term_fee,
            )
            .expect("Expect to create a storage transaction");
        let tx = data_signer
            .sign_transaction(tx)
            .expect("to sign the storage transaction");
        match genesis_node.ingest_data_tx(tx.header.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::FundMisalignment(msg))) => {
                assert!(
                    msg.contains("Insufficient term fee"),
                    "Expected 'Insufficient term fee' error, got: {msg}"
                );
            }
            Ok(_) => panic!("Expected transaction to be rejected but it was accepted"),
            Err(e) => panic!(
                "Expected TxIngressError::FundMisalignment with 'Insufficient term fee', got: {e:?}"
            ),
        }
    }

    // 2. Rejects underpriced perm fee (EMA pricing check)
    {
        let data = vec![42_u8; 96];
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await
            .expect("Failed to get price");
        let insufficient_perm_fee = BoundedFee::new((price_info.perm_fee * 9) / 10);
        let tx = data_signer
            .create_publish_transaction(
                data,
                genesis_node.get_anchor().await?,
                insufficient_perm_fee,
                price_info.term_fee.into(),
            )
            .expect("Expect to create a storage transaction");
        let tx = data_signer
            .sign_transaction(tx)
            .expect("to sign the storage transaction");
        match genesis_node.ingest_data_tx(tx.header.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::FundMisalignment(msg))) => {
                assert!(
                    msg.contains("Insufficient perm fee"),
                    "Expected 'Insufficient perm fee' error, got: {msg}"
                );
            }
            Ok(_) => panic!("Expected transaction to be rejected but it was accepted"),
            Err(e) => panic!(
                "Expected TxIngressError::FundMisalignment with 'Insufficient perm fee', got: {e:?}"
            ),
        }
    }

    // 3. Rejects insufficient funds (balance == 1)
    {
        let data = vec![42_u8; 96];
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await
            .expect("Failed to get price");
        let required_cost_u256: U256 = (price_info.perm_fee + price_info.term_fee).into();
        assert!(
            U256::from(1) < required_cost_u256,
            "Balance should be insufficient for the transaction"
        );
        let tx = unfunded_one
            .create_publish_transaction(
                data,
                genesis_node.get_anchor().await?,
                price_info.perm_fee.into(),
                price_info.term_fee.into(),
            )
            .expect("Expect to create a storage transaction");
        let tx = unfunded_one
            .sign_transaction(tx)
            .expect("to sign the storage transaction");
        match genesis_node.ingest_data_tx(tx.header.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::Unfunded(_))) => {}
            Ok(_) => {
                panic!(
                    "Expected transaction to be rejected due to insufficient funds but it was accepted"
                );
            }
            Err(e) => panic!("Expected TxIngressError::Unfunded, got: {e:?}"),
        }
    }

    // 4. Rejects zero balance (balance == 0)
    {
        let data = vec![42_u8; 32];
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await
            .expect("Failed to get price");
        let tx = unfunded_zero
            .create_publish_transaction(
                data,
                genesis_node.get_anchor().await?,
                price_info.perm_fee.into(),
                price_info.term_fee.into(),
            )
            .expect("Expect to create a storage transaction");
        let tx = unfunded_zero
            .sign_transaction(tx)
            .expect("to sign the storage transaction");
        match genesis_node.ingest_data_tx(tx.header.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::Unfunded(_))) => {}
            Ok(_) => {
                panic!(
                    "Expected transaction to be rejected due to zero balance but it was accepted"
                );
            }
            Err(e) => panic!("Expected TxIngressError::Unfunded, got: {e:?}"),
        }
    }

    // 5. Rejects Submit ledger target
    {
        let data = vec![42_u8; 96];
        let anchor = genesis_node.get_anchor().await?;
        let tx = data_signer
            .create_transaction_with_fees(
                data,
                anchor,
                DataLedger::Submit,
                BoundedFee::new(U256::from(1000).into()),
                None,
            )
            .expect("to create transaction");
        let tx = data_signer
            .sign_transaction(tx)
            .expect("to sign transaction");
        match genesis_node.ingest_data_tx(tx.header.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::InvalidLedger(ledger_id))) => {
                assert_eq!(ledger_id, DataLedger::Submit as u32);
            }
            Ok(_) => panic!("Expected transaction targeting Submit ledger to be rejected"),
            Err(e) => panic!("Expected TxIngressError::InvalidLedger for Submit, got: {e:?}"),
        }
    }

    // 6. Rejects zero-size data tx
    {
        let mut header = DataTransactionHeader::new(&consensus);
        header.data_size = 0;
        header.ledger_id = DataLedger::Publish as u32;
        header.anchor = genesis_node.get_anchor().await?;
        let header = header.sign(&data_signer)?;
        match genesis_node.ingest_data_tx(header.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::ZeroDataSize(txid))) => {
                assert_eq!(txid, header.id());
            }
            other => panic!("expected ZeroDataSize rejection, got: {other:?}"),
        }
    }

    // 7. Rejects prefix_size > data_size
    {
        let mut header = DataTransactionHeader::new(&consensus);
        header.data_size = 100;
        header.prefix_size = 101;
        header.ledger_id = DataLedger::Publish as u32;
        header.anchor = genesis_node.get_anchor().await?;
        let header = header.sign(&data_signer)?;
        match genesis_node.ingest_data_tx(header.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::PrefixSizeExceedsDataSize(txid))) => {
                assert_eq!(txid, header.id());
            }
            other => panic!("expected PrefixSizeExceedsDataSize rejection, got: {other:?}"),
        }
    }

    // 8. Rejects oversize data tx (> max_data_tx_chunks)
    {
        let max_chunks = consensus.mempool.max_data_tx_chunks;
        let oversize_bytes = (max_chunks + 1) * consensus.chunk_size;
        let mut header = DataTransactionHeader::new(&consensus);
        header.data_size = oversize_bytes;
        header.ledger_id = DataLedger::Publish as u32;
        header.anchor = genesis_node.get_anchor().await?;
        let header = header.sign(&data_signer)?;
        match genesis_node.ingest_data_tx(header.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::DataSizeExceedsMax {
                tx_id,
                chunks,
                max_chunks: reported_max,
            })) => {
                assert_eq!(tx_id, header.id());
                assert_eq!(chunks, max_chunks + 1);
                assert_eq!(reported_max, max_chunks);
            }
            other => panic!("expected DataSizeExceedsMax rejection, got: {other:?}"),
        }
    }

    // 9. Rejects data tx with foreign chain_id
    {
        let mut header = DataTransactionHeader::new(&consensus);
        header.data_size = 100;
        header.ledger_id = DataLedger::Publish as u32;
        header.anchor = genesis_node.get_anchor().await?;
        header.chain_id = consensus.chain_id + 1;
        let header = header.sign(&data_signer)?;
        match genesis_node.ingest_data_tx(header.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::ChainIdMismatch {
                tx_id,
                expected,
                actual,
            })) => {
                assert_eq!(tx_id, header.id());
                assert_eq!(expected, consensus.chain_id);
                assert_eq!(actual, consensus.chain_id + 1);
            }
            other => panic!("expected ChainIdMismatch rejection, got: {other:?}"),
        }
    }

    // 10. Rejects commitment tx with foreign chain_id
    {
        let mut stake_tx =
            CommitmentTransaction::new_stake(&consensus, genesis_node.get_anchor().await?);
        stake_tx.set_chain_id(consensus.chain_id + 1);
        commit_invalid_signer.sign_commitment(&mut stake_tx)?;
        match genesis_node.ingest_commitment_tx(stake_tx.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::ChainIdMismatch {
                tx_id,
                expected,
                actual,
            })) => {
                assert_eq!(tx_id, stake_tx.id());
                assert_eq!(expected, consensus.chain_id);
                assert_eq!(actual, consensus.chain_id + 1);
            }
            other => panic!("expected ChainIdMismatch rejection, got: {other:?}"),
        }
    }

    // 11. Rejects unstaked pledge with tampered tx id (InvalidSignature)
    {
        let mut pledge_tx_invalid = new_pledge_tx(
            &H256::zero(),
            &commit_invalid_signer,
            &consensus,
            genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
        )
        .await;
        let mut bytes = pledge_tx_invalid.id().to_fixed_bytes();
        bytes[1] ^= 0x01;
        pledge_tx_invalid.set_id(H256::from(bytes));
        let res = genesis_node
            .ingest_commitment_tx(pledge_tx_invalid)
            .await
            .expect_err("expected failure for tampered unstaked pledge id");
        assert!(
            matches!(
                res,
                AddTxError::TxIngress(TxIngressError::InvalidSignature(_))
            ),
            "Expected InvalidSignature for pledge with invalid id, got: {res:?}"
        );
    }

    // 12. Rejects stake txs with invalid fee or value (4 cases)
    {
        let required_fee = consensus.mempool.commitment_fee;
        let required_value = consensus.stake_value.amount;
        let stake_modifiers: [(&str, fn(&mut CommitmentTransaction, u64, irys_types::U256)); 4] = [
            ("invalid_fee_less_than_required", |tx, fee, _| {
                tx.set_fee(fee / 2);
            }),
            ("invalid_fee_zero", |tx, _, _| {
                tx.set_fee(0);
            }),
            ("invalid_value_less_than_required", |tx, _, val| {
                tx.set_value(val / irys_types::U256::from(2));
            }),
            ("invalid_value_more_than_required", |tx, _, val| {
                tx.set_value(val + irys_types::U256::from(10000));
            }),
        ];
        for (name, tx_modifier) in stake_modifiers {
            let mut stake_tx =
                CommitmentTransaction::new_stake(&consensus, genesis_node.get_anchor().await?);
            tx_modifier(&mut stake_tx, required_fee, required_value);
            commit_invalid_signer.sign_commitment(&mut stake_tx)?;
            let res = genesis_node
                .ingest_commitment_tx(stake_tx)
                .await
                .expect_err(&format!("expected failure for {name}"));
            assert!(
                matches!(
                    res,
                    AddTxError::TxIngress(TxIngressError::CommitmentValidationError(_))
                ),
                "case {name}: expected CommitmentValidationError, got: {res:?}"
            );
        }
    }

    // 13. Rejects pledge txs with invalid fee or value (5 cases)
    {
        let required_fee = consensus.mempool.commitment_fee;
        let pledge_cases: [(
            &str,
            u64,
            fn(&mut CommitmentTransaction, &ConsensusConfig, u64, u64),
        ); 5] = [
            ("invalid_fee_less_than_required", 0, |tx, _, _, fee| {
                tx.set_fee(fee / 2);
            }),
            ("invalid_fee_zero", 0, |tx, _, _, _| {
                tx.set_fee(0);
            }),
            ("invalid_value_too_low", 0, |tx, cfg, count, _| {
                let expected = CommitmentTransaction::calculate_pledge_value_at_count(cfg, count);
                tx.set_value(expected / irys_types::U256::from(2));
            }),
            ("invalid_value_too_high", 1, |tx, cfg, count, _| {
                let expected = CommitmentTransaction::calculate_pledge_value_at_count(cfg, count);
                tx.set_value(expected * irys_types::U256::from(2));
            }),
            ("invalid_value_wrong_count", 2, |tx, cfg, _, _| {
                tx.set_value(CommitmentTransaction::calculate_pledge_value_at_count(
                    cfg, 0,
                ));
            }),
        ];
        for (name, pledge_count, tx_modifier) in pledge_cases {
            let mut pledge_tx = CommitmentTransaction::new_pledge(
                &consensus,
                genesis_node.get_anchor().await?,
                &pledge_count,
                commit_invalid_signer.address(),
            )
            .await;
            tx_modifier(&mut pledge_tx, &consensus, pledge_count, required_fee);
            commit_invalid_signer.sign_commitment(&mut pledge_tx)?;
            let res = genesis_node
                .ingest_commitment_tx(pledge_tx)
                .await
                .expect_err(&format!("expected failure for {name}"));
            assert!(
                matches!(
                    res,
                    AddTxError::TxIngress(TxIngressError::CommitmentValidationError(_))
                ),
                "case {name}: expected CommitmentValidationError, got: {res:?}"
            );
        }
    }

    // ─── Phase B: Preheader checks asserting chunk_cache_count == 0 BEFORE cache fill ───

    // 14. Preheader rejects oversized data_path (> 64 KiB)
    {
        let chunk_size = consensus.chunk_size as usize;
        let data = vec![7_u8; chunk_size];
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await
            .expect("Failed to get price");
        let tx = preheader_signer.create_publish_transaction(
            data.clone(),
            genesis_node.get_anchor().await?,
            price_info.perm_fee.into(),
            price_info.term_fee.into(),
        )?;
        let tx = preheader_signer.sign_transaction(tx)?;

        let oversized_path = vec![0_u8; 70_000];
        let chunk = UnpackedChunk {
            data_tree_root: tx.header.data_tree_root,
            data_size: tx.header.data_size,
            data_path: Base64(oversized_path),
            bytes: Base64(data),
            tx_offset: TxChunkOffset::from(0_u32),
        };
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/v1/chunk")
                .set_json(&chunk)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        genesis_node.wait_for_http_chunk_idle(10).await?;
        genesis_node.wait_for_chunk_cache_count(0, 3).await?;

        post_data_tx(&app, &tx).await;
        genesis_node.wait_for_chunk_cache_count(0, 3).await?;
    }

    // 15. Preheader rejects oversized bytes (> chunk_size)
    {
        let chunk_size = consensus.chunk_size as usize;
        let oversized_bytes = vec![9_u8; chunk_size + 1];
        let tx_data = vec![1_u8; chunk_size];
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, tx_data.len() as u64)
            .await
            .expect("Failed to get price");
        let tx = preheader_signer.create_publish_transaction(
            tx_data,
            genesis_node.get_anchor().await?,
            price_info.perm_fee.into(),
            price_info.term_fee.into(),
        )?;
        let tx = preheader_signer.sign_transaction(tx)?;

        let chunk = UnpackedChunk {
            data_tree_root: tx.header.data_tree_root,
            data_size: tx.header.data_size,
            data_path: Base64(vec![]),
            bytes: Base64(oversized_bytes),
            tx_offset: TxChunkOffset::from(0_u32),
        };
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/v1/chunk")
                .set_json(&chunk)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        genesis_node.wait_for_http_chunk_idle(10).await?;
        genesis_node.wait_for_chunk_cache_count(0, 3).await?;

        post_data_tx(&app, &tx).await;
        genesis_node.wait_for_chunk_cache_count(0, 3).await?;
    }

    // ─── Phase C: Valid & signature ingress checks ───

    // 16. Data tx signature validation on ingress (tampered id rejected, valid accepted)
    {
        let valid_tx = genesis_node
            .create_signed_data_tx(&data_signer, b"hello".to_vec())
            .await
            .unwrap();
        let mut invalid_header = valid_tx.header.clone();
        let mut bytes = invalid_header.id.to_fixed_bytes();
        bytes[0] ^= 0x01;
        invalid_header.id = H256::from(bytes);

        let res = genesis_node
            .ingest_data_tx(invalid_header)
            .await
            .expect_err("expected failure for tampered data tx id");
        assert!(
            matches!(
                res,
                AddTxError::TxIngress(TxIngressError::InvalidSignature(_))
            ),
            "Expected InvalidSignature but got: {res:?}"
        );

        genesis_node.ingest_data_tx(valid_tx.header.clone()).await?;
        genesis_node
            .wait_for_mempool(valid_tx.header.id, 10)
            .await?;
    }

    // 17. Accepts data tx with exact required fees
    {
        let data = vec![42_u8; 96];
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await
            .expect("Failed to get price");
        let tx = data_signer
            .create_publish_transaction(
                data,
                genesis_node.get_anchor().await?,
                price_info.perm_fee.into(),
                price_info.term_fee.into(),
            )
            .expect("Expect to create a storage transaction");
        let tx = data_signer
            .sign_transaction(tx)
            .expect("to sign the storage transaction");
        let result = genesis_node.ingest_data_tx(tx.header.clone()).await;
        assert!(
            result.is_ok(),
            "Expected transaction with exact fees to be accepted, got: {:?}",
            result.err()
        );
        genesis_node
            .wait_for_mempool(tx.header.id, 10)
            .await
            .expect("Transaction should be in mempool");
    }

    // 18. Accepts data tx with higher than required fees (150%)
    {
        let data = vec![43_u8; 96];
        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, data.len() as u64)
            .await
            .expect("Failed to get price");
        let higher_perm_fee = BoundedFee::new((price_info.perm_fee * 15) / 10);
        let higher_term_fee = BoundedFee::new((price_info.term_fee * 15) / 10);
        let tx = data_signer
            .create_publish_transaction(
                data,
                genesis_node.get_anchor().await?,
                higher_perm_fee,
                higher_term_fee,
            )
            .expect("Expect to create a storage transaction");
        let tx = data_signer
            .sign_transaction(tx)
            .expect("to sign the storage transaction");
        let result = genesis_node.ingest_data_tx(tx.header.clone()).await;
        assert!(
            result.is_ok(),
            "Expected transaction with higher fees to be accepted, got: {:?}",
            result.err()
        );
        genesis_node
            .wait_for_mempool(tx.header.id, 10)
            .await
            .expect("Transaction should be in mempool");
    }

    // 19. Accepts stake and pledge commitment txs with exact and higher fees (6 distinct signers)
    {
        let required_fee = consensus.mempool.commitment_fee;
        let commitment_cases = [
            (CommitmentTypeV1::Stake, 2_u64),
            (CommitmentTypeV1::Stake, 3_u64),
            (CommitmentTypeV1::Stake, 1_u64),
            (
                CommitmentTypeV1::Pledge {
                    pledge_count_before_executing: 0,
                },
                2_u64,
            ),
            (
                CommitmentTypeV1::Pledge {
                    pledge_count_before_executing: 1,
                },
                3_u64,
            ),
            (
                CommitmentTypeV1::Pledge {
                    pledge_count_before_executing: 0,
                },
                1_u64,
            ),
        ];
        for (idx, (commitment_type, fee_multiplier)) in commitment_cases.into_iter().enumerate() {
            let signer = &commit_valid_signers[idx];
            let mut commitment_tx = match commitment_type {
                CommitmentTypeV1::Stake => {
                    CommitmentTransaction::new_stake(&consensus, genesis_node.get_anchor().await?)
                }
                CommitmentTypeV1::Pledge {
                    pledge_count_before_executing: count,
                } => {
                    CommitmentTransaction::new_pledge(
                        &consensus,
                        genesis_node.get_anchor().await?,
                        &{ count },
                        signer.address(),
                    )
                    .await
                }
                _ => unreachable!(),
            };
            commitment_tx.set_fee(required_fee * fee_multiplier);
            signer.sign_commitment(&mut commitment_tx)?;
            genesis_node
                .ingest_commitment_tx(commitment_tx.clone())
                .await?;
            genesis_node
                .wait_for_mempool_commitment_txs(vec![commitment_tx.id()], 10)
                .await?;
        }
    }

    // ─── Phase D: Preheader cache full rejection (must run AFTER Phase B) ───

    {
        let preheader_cap: u32 = 64;
        let chunk_size = consensus.chunk_size as usize;
        let tx_data = vec![5_u8; chunk_size * (preheader_cap as usize + 1)];
        let chunk_bytes = vec![5_u8; chunk_size];

        let price_info = genesis_node
            .get_data_price(DataLedger::Publish, tx_data.len() as u64)
            .await
            .expect("Failed to get price");
        let tx = preheader_signer.create_publish_transaction(
            tx_data,
            genesis_node.get_anchor().await?,
            price_info.perm_fee.into(),
            price_info.term_fee.into(),
        )?;
        let tx = preheader_signer.sign_transaction(tx)?;
        let data_commitment = tx
            .header
            .data_commitment(&genesis_node.node_ctx.config.data_tree_geometry());

        for offset in 0..preheader_cap {
            let tx_offset = TxChunkOffset::from(offset);
            let chunk = UnpackedChunk {
                data_tree_root: tx.header.data_tree_root,
                data_size: tx.header.data_size,
                data_path: tx.chunk_proof(tx_offset)?,
                bytes: Base64(chunk_bytes.clone()),
                tx_offset,
            };
            let resp = test::call_service(
                &app,
                test::TestRequest::post()
                    .uri("/v1/chunk")
                    .set_json(&chunk)
                    .to_request(),
            )
            .await;
            assert_eq!(resp.status(), StatusCode::OK);
        }
        for offset in 0..preheader_cap {
            genesis_node
                .wait_until_chunk_accepted(
                    tx.header.data_tree_root,
                    tx.header.data_size,
                    TxChunkOffset::from(offset),
                    10,
                )
                .await?;
        }

        let overflow_offset = TxChunkOffset::from(preheader_cap);
        let overflow_chunk = UnpackedChunk {
            data_tree_root: tx.header.data_tree_root,
            data_size: tx.header.data_size,
            data_path: tx.chunk_proof(overflow_offset)?,
            bytes: Base64(chunk_bytes),
            tx_offset: overflow_offset,
        };
        let resp = test::call_service(
            &app,
            test::TestRequest::post()
                .uri("/v1/chunk")
                .set_json(&overflow_chunk)
                .to_request(),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::OK);

        genesis_node.wait_for_http_chunk_idle(10).await?;
        assert!(
            !genesis_node
                .node_ctx
                .chunk_ingress_state
                .pending_contains(data_commitment, TxChunkOffset::from(preheader_cap))
                .await,
            "overflow pre-header chunk must not remain parked"
        );
        let overflow_cached = genesis_node.node_ctx.db.view_cache_eyre(|db_tx| {
            irys_database::cached_chunk_by_chunk_offset(
                db_tx,
                data_commitment,
                TxChunkOffset::from(preheader_cap),
            )
        })?;
        assert!(
            overflow_cached.is_none(),
            "overflow pre-header chunk must not be cached"
        );
    }

    // ─── Phase E: Staked stake/pledge tampered id rejection with non-pending anchor (mines 1 block, MUST run LAST) ───

    {
        let signer = &commit_valid_signers[6];
        let stake_anchor = genesis_node.get_anchor().await?;
        let stake_tx = new_stake_tx(&stake_anchor, signer, &consensus);
        let mut stake_tx_invalid = stake_tx.clone();
        let mut bytes = stake_tx_invalid.id().to_fixed_bytes();
        bytes[0] ^= 0x01;
        stake_tx_invalid.set_id(H256::from(bytes));

        let res = genesis_node
            .ingest_commitment_tx(stake_tx_invalid)
            .await
            .expect_err("expected failure for tampered stake id");
        assert!(
            matches!(
                res,
                AddTxError::TxIngress(TxIngressError::InvalidSignature(_))
            ),
            "Expected InvalidSignature but got: {res:?}"
        );

        genesis_node.ingest_commitment_tx(stake_tx.clone()).await?;

        let pledge_tx = new_pledge_tx(
            &stake_anchor,
            signer,
            &consensus,
            genesis_node.node_ctx.mempool_pledge_provider.as_ref(),
        )
        .await;

        // Mine 1 block so stake_anchor is non-pending
        genesis_node.mine_block().await?;

        let mut pledge_tx_invalid = pledge_tx.clone();
        let mut bytes = pledge_tx_invalid.id().to_fixed_bytes();
        bytes[1] ^= 0x01;
        pledge_tx_invalid.set_id(H256::from(bytes));
        let res = genesis_node
            .ingest_commitment_tx(pledge_tx_invalid)
            .await
            .expect_err("expected failure for tampered pledge id");
        assert!(
            matches!(
                res,
                AddTxError::TxIngress(TxIngressError::InvalidSignature(_))
            ),
            "Expected InvalidSignature but got: {res:?}"
        );

        genesis_node.ingest_commitment_tx(pledge_tx.clone()).await?;
        genesis_node
            .wait_for_mempool_commitment_txs(vec![stake_tx.id(), pledge_tx.id()], 10)
            .await?;
    }

    genesis_node.stop().await;
    Ok(())
}

/// Consolidated Cascade 0-block mempool ingress validation:
/// - Term ledgers (OneYear, ThirtyDay) accepted post-Cascade with correct term_fee
/// - OneYear with `perm_fee` (both `Some(1)` and `Some(0)`) rejected
/// - OneYear with insufficient `term_fee` rejected
/// - Publish tx priced at pre-Cascade rate rejected; post-Cascade rate accepted
#[test_log::test(tokio::test)]
async fn test_cascade_mempool_ingress_validation() -> eyre::Result<()> {
    let num_blocks_in_epoch = 4_u64;

    let mut config = NodeConfig::testing().with_consensus(|c| {
        c.epoch.num_blocks_in_epoch = num_blocks_in_epoch;
        // Disable minimum term fee so the cost-basis difference is observable on Publish;
        // 96 bytes for OneYear still produces term_fee > 0.
        c.minimum_term_fee_usd = irys_types::storage_pricing::Amount::token(dec!(0)).unwrap();
        c.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(0),
            one_year_epoch_length: 365,
            thirty_day_epoch_length: 30,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
    });

    let signer_term = config.new_random_signer();
    let signer_publish = config.new_random_signer();
    config.fund_genesis_accounts(vec![&signer_term, &signer_publish]);

    let ctx = IrysNodeTest::new_genesis(config).start().await;

    // ─── Part 1: Term ledger ingress boundary ───
    {
        let data = vec![7_u8; 96];
        let data_size = data.len() as u64;

        let one_year_price = ctx.get_data_price(DataLedger::OneYear, data_size).await?;
        let one_year_ok_tx = signer_term.create_transaction_with_fees(
            data.clone(),
            ctx.get_anchor().await?,
            DataLedger::OneYear,
            one_year_price.term_fee.into(),
            None,
        )?;
        let one_year_ok_tx = signer_term.sign_transaction(one_year_ok_tx)?;
        let one_year_ok_result = ctx.ingest_data_tx(one_year_ok_tx.header.clone()).await;
        assert!(
            one_year_ok_result.is_ok(),
            "Expected post-Cascade OneYear tx to be accepted, got: {:?}",
            one_year_ok_result
        );

        let thirty_day_price = ctx.get_data_price(DataLedger::ThirtyDay, data_size).await?;
        let thirty_day_ok_tx = signer_term.create_transaction_with_fees(
            data.clone(),
            ctx.get_anchor().await?,
            DataLedger::ThirtyDay,
            thirty_day_price.term_fee.into(),
            None,
        )?;
        let thirty_day_ok_tx = signer_term.sign_transaction(thirty_day_ok_tx)?;
        let thirty_day_ok_result = ctx.ingest_data_tx(thirty_day_ok_tx.header.clone()).await;
        assert!(
            thirty_day_ok_result.is_ok(),
            "Expected post-Cascade ThirtyDay tx to be accepted, got: {:?}",
            thirty_day_ok_result
        );

        // OneYear must not have perm_fee (1)
        let one_year_with_perm_tx = signer_term.create_transaction_with_fees(
            data.clone(),
            ctx.get_anchor().await?,
            DataLedger::OneYear,
            one_year_price.term_fee.into(),
            Some(BoundedFee::new(U256::from(1).into())),
        )?;
        let one_year_with_perm_tx = signer_term.sign_transaction(one_year_with_perm_tx)?;
        match ctx
            .ingest_data_tx(one_year_with_perm_tx.header.clone())
            .await
        {
            Err(AddTxError::TxIngress(TxIngressError::FundMisalignment(msg))) => {
                assert!(
                    msg.contains("must not have a perm_fee"),
                    "Expected perm_fee rejection message, got: {msg}"
                );
            }
            Ok(_) => panic!("Expected OneYear tx with perm_fee to be rejected"),
            Err(e) => panic!("Expected FundMisalignment for OneYear tx with perm_fee, got: {e:?}"),
        }

        // OneYear with perm_fee = Some(0) must ALSO be rejected at ingress (NC-0042 M2)
        let one_year_zero_perm_tx = signer_term.create_transaction_with_fees(
            data.clone(),
            ctx.get_anchor().await?,
            DataLedger::OneYear,
            one_year_price.term_fee.into(),
            Some(BoundedFee::zero()),
        )?;
        let one_year_zero_perm_tx = signer_term.sign_transaction(one_year_zero_perm_tx)?;
        match ctx
            .ingest_data_tx(one_year_zero_perm_tx.header.clone())
            .await
        {
            Err(AddTxError::TxIngress(TxIngressError::FundMisalignment(msg))) => {
                assert!(
                    msg.contains("must not have a perm_fee"),
                    "Expected perm_fee rejection message for perm_fee=Some(0), got: {msg}"
                );
            }
            Ok(_) => panic!("Expected OneYear tx with perm_fee=Some(0) to be rejected"),
            Err(e) => {
                panic!("Expected FundMisalignment for OneYear tx with perm_fee=Some(0), got: {e:?}")
            }
        }

        // OneYear with insufficient term_fee should fail
        assert!(
            one_year_price.term_fee > irys_types::U256::from(0),
            "Expected OneYear term fee to be greater than zero after Cascade activation"
        );
        let insufficient_one_year_term_fee =
            BoundedFee::new(one_year_price.term_fee - irys_types::U256::from(1));
        let one_year_insufficient_term_tx = signer_term.create_transaction_with_fees(
            data,
            ctx.get_anchor().await?,
            DataLedger::OneYear,
            insufficient_one_year_term_fee,
            None,
        )?;
        let one_year_insufficient_term_tx =
            signer_term.sign_transaction(one_year_insufficient_term_tx)?;
        match ctx
            .ingest_data_tx(one_year_insufficient_term_tx.header.clone())
            .await
        {
            Err(AddTxError::TxIngress(TxIngressError::FundMisalignment(msg))) => {
                assert!(
                    msg.contains("Insufficient term fee"),
                    "Expected insufficient term fee message, got: {msg}"
                );
            }
            Ok(_) => panic!("Expected OneYear tx with insufficient term_fee to be rejected"),
            Err(e) => {
                panic!(
                    "Expected FundMisalignment for OneYear tx with insufficient term_fee, got: {e:?}"
                )
            }
        }
    }

    // ─── Part 2: Rejects Publish tx with pre-Cascade pricing, accepts post-Cascade pricing ───
    {
        let data_size = ctx.node_ctx.config.consensus.chunk_size * 100;
        let replica_count = ctx
            .node_ctx
            .config
            .publish_replica_count_at(UnixTimestamp::from_secs(0));
        let post_cascade_term_fee = calculate_term_fee_from_config(
            data_size,
            &ctx.node_ctx.config.consensus,
            replica_count,
            ctx.node_ctx.config.consensus.genesis.genesis_price,
            UnixTimestamp::from_secs(0),
        )?;

        let under_priced_term_fee = post_cascade_term_fee / U256::from(2);
        let data = vec![7_u8; data_size as usize];
        let under_priced_tx = signer_publish.create_transaction_with_fees(
            data.clone(),
            ctx.get_anchor().await?,
            DataLedger::Publish,
            BoundedFee::new(under_priced_term_fee),
            Some(BoundedFee::default()),
        )?;
        let under_priced_tx = signer_publish.sign_transaction(under_priced_tx)?;

        match ctx.ingest_data_tx(under_priced_tx.header.clone()).await {
            Err(AddTxError::TxIngress(TxIngressError::FundMisalignment(msg))) => {
                assert!(
                    msg.contains("Insufficient term fee"),
                    "Expected 'Insufficient term fee' error, got: {msg}"
                );
            }
            Ok(_) => panic!("Expected under-priced Publish tx to be rejected"),
            Err(e) => panic!("Expected FundMisalignment for under-priced tx, got: {e:?}"),
        }

        let price_info = ctx.get_data_price(DataLedger::Publish, data_size).await?;
        let post_priced_tx = signer_publish.create_transaction_with_fees(
            data,
            ctx.get_anchor().await?,
            DataLedger::Publish,
            price_info.term_fee.into(),
            Some(price_info.perm_fee.into()),
        )?;
        let post_priced_tx = signer_publish.sign_transaction(post_priced_tx)?;

        let result = ctx.ingest_data_tx(post_priced_tx.header.clone()).await;
        assert!(
            result.is_ok(),
            "Post-Cascade-priced Publish tx should be accepted, got: {:?}",
            result
        );
    }

    ctx.stop().await;
    Ok(())
}
