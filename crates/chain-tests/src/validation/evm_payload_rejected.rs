use std::sync::Arc;

use super::send_block_and_read_state;
use crate::utils::{IrysNodeTest, assert_validation_error, solution_context};
use alloy_consensus::proofs::{calculate_transaction_root, calculate_withdrawals_root};
use alloy_consensus::transaction::SignerRecoverable as _;
use alloy_consensus::{EthereumTxEnvelope, SignableTransaction as _, TxEip1559, TxEip4844};
use alloy_eips::eip4895::{Withdrawal, Withdrawals};
use alloy_network::TxSignerSync as _;
use alloy_primitives::Signature as AlloySignature;
use alloy_primitives::{B256, Bytes, U256};
use alloy_signer_local::PrivateKeySigner;
use irys_actors::BlockProdStrategy as _;
use irys_actors::ProductionStrategy;
use irys_actors::block_validation::ValidationError;
use irys_chain::IrysNodeCtx;
use irys_types::{
    BlockBody, BlockTransactions, IrysAddress, IrysBlockHeader, NodeConfig,
    SealedBlock as IrysSealedBlock,
};
use reth::api::Block as _;
use reth::core::primitives::SealedBlock;
use reth_ethereum_primitives::Block;

// Produces a valid block, then returns its header and evm payload (sealed block).
async fn produce_block(
    genesis_node: &IrysNodeTest<IrysNodeCtx>,
) -> eyre::Result<(
    Arc<IrysBlockHeader>,
    BlockTransactions,
    reth::payload::EthBuiltPayload,
)> {
    let block_prod_strategy = ProductionStrategy {
        inner: genesis_node.node_ctx.block_producer_inner.clone(),
    };

    let (block, _adjustment_stats, eth_payload) = block_prod_strategy
        .fully_produce_new_block_without_gossip(&solution_context(&genesis_node.node_ctx).await?)
        .await?
        .ok_or_else(|| eyre::eyre!("no block produced"))?;

    let header = block.header().clone();
    let transactions = block.transactions().as_ref().clone();
    Ok((header, transactions, eth_payload))
}

// Mutates the sealed block's header in-place via unseal/modify/seal, returns the new sealed block.
// The header's transactions and withdrawals roots are recomputed from the mutated body: the
// payload cache only accepts a body that matches its header, so the payload reaches validation.
fn mutate_header<F>(sealed: &SealedBlock<Block>, mutator: F) -> SealedBlock<Block>
where
    F: FnOnce(&mut Block),
{
    let mut block = sealed.clone().unseal();
    mutator(&mut block);
    block.header.transactions_root = calculate_transaction_root(&block.body.transactions);
    block.header.withdrawals_root = block
        .body
        .withdrawals
        .as_ref()
        .map(|withdrawals| calculate_withdrawals_root(withdrawals));
    block.seal_slow()
}

// Insert a sealed block directly into the execution payload cache so that
// validation uses the cached payload rather than submitting to the engine.
async fn inject_payload_into_cache(node_ctx: &IrysNodeCtx, sealed: SealedBlock<Block>) {
    node_ctx
        .block_pool
        .add_execution_payload_to_cache(sealed)
        .await
        .expect("payload body matches its header");
}

// Replaces `irys_block`'s EVM payload with the one `mutator` builds, re-signs the
// Irys header over the mutated payload, and checks that validation rejects the block.
async fn assert_mutated_payload_rejected(
    genesis_node: &IrysNodeTest<IrysNodeCtx>,
    signer: &irys_types::irys::IrysSigner,
    irys_block: &IrysBlockHeader,
    eth_payload: &reth::payload::EthBuiltPayload,
    mutator: impl FnOnce(&IrysNodeTest<IrysNodeCtx>, &mut Block),
    expected_error: impl Fn(&ValidationError) -> bool,
    message: &str,
) -> eyre::Result<()> {
    let mutated = mutate_header(eth_payload.block(), |blk| mutator(genesis_node, blk));

    // Register mutated payload in local cache so validation can fetch it
    inject_payload_into_cache(&genesis_node.node_ctx, mutated.clone()).await;

    // Update irys block header with new evm block hash and resign
    let mut header = irys_block.clone();
    header.evm_block_hash = mutated.hash();
    // Clear tx_ids in ledgers to match the empty body (keep ledger structure intact)
    for ledger in header.data_ledgers.iter_mut() {
        ledger.tx_ids.0.clear();
    }
    for ledger in header.system_ledgers.iter_mut() {
        ledger.tx_ids.0.clear();
    }
    signer.sign_block_header(&mut header)?;

    // Create new SealedBlock with mutated header and matching body.block_hash
    let body = BlockBody {
        block_hash: header.block_hash,
        data_transactions: vec![],
        commitment_transactions: vec![],
    };
    let sealed_block = Arc::new(IrysSealedBlock::new(header, body)?);

    // Send block for validation
    let outcome = send_block_and_read_state(&genesis_node.node_ctx, sealed_block, true).await?;
    assert_validation_error(outcome, expected_error, message);

    Ok(())
}

// A normal transaction whose signature does not recover.
fn unrecoverable_transaction(
    genesis_node: &IrysNodeTest<IrysNodeCtx>,
) -> EthereumTxEnvelope<TxEip4844> {
    let tx = TxEip1559 {
        chain_id: genesis_node.node_ctx.config.consensus.chain_id,
        gas_limit: 21_000,
        max_fee_per_gas: 1_000_000_000_000_u128,
        ..Default::default()
    };
    let unrecoverable = AlloySignature::new(U256::ZERO, U256::ONE, false);
    let env = EthereumTxEnvelope::Eip1559(tx.into_signed(unrecoverable));
    assert!(env.recover_signer().is_err());
    env
}

// Changes the unsigned fields of the block's first shadow transaction and signs it again with the
// miner's key, so that only the changed field is wrong.
fn change_shadow_transaction(
    signer: &irys_types::irys::IrysSigner,
    block: &mut Block,
    mutate: fn(&mut TxEip1559),
) {
    let shadow_tx = &mut block.body.transactions[0];
    let mut tx = shadow_tx
        .as_eip1559()
        .expect("a shadow transaction is EIP-1559")
        .tx()
        .clone();
    mutate(&mut tx);
    let signature = PrivateKeySigner::from(signer.signer.clone())
        .sign_transaction_sync(&mut tx)
        .expect("the miner can sign");
    *shadow_tx = EthereumTxEnvelope::Eip1559(tx.into_signed(signature));
}

/// Validates that malformed EVM payloads (`blob_gas_used`, `excess_blob_gas`,
/// `withdrawals`, EIP-4844 `versioned_hashes`, non-empty EIP-7685 `requests_hash`,
/// unrecoverable transaction signature, EVM gas limit above the maximum, more transactions than
/// the gas limit allows, non-canonical shadow transaction envelope) and spoofed `reward_address`
/// vs EVM coinbase are all rejected by full validation.
#[test_log::test(tokio::test)]
async fn evm_payload_and_coinbase_rejected() -> eyre::Result<()> {
    let num_blocks_in_epoch = 4;
    let seconds_to_wait = 20;
    let mut genesis_config = NodeConfig::testing_with_epochs(num_blocks_in_epoch);
    genesis_config.consensus.get_mut().chunk_size = 32;
    // One block can reach this maximum. Reth's default target would go above it.
    let reth = &mut genesis_config.consensus.get_mut().reth;
    reth.max_gas_limit = reth.gas_limit + 1_000;
    let max_gas_limit = reth.max_gas_limit;

    let signer = genesis_config.signer().clone();
    let configured_reward = genesis_config.reward_address;
    let spoofed_reward = IrysAddress::random();
    eyre::ensure!(
        configured_reward != spoofed_reward,
        "test requires distinct spoofed reward address"
    );

    let genesis_node = IrysNodeTest::new_genesis(genesis_config)
        .start_and_wait_for_packing("GENESIS", seconds_to_wait)
        .await;
    genesis_node.mine_block().await?;

    let (irys_block, transactions, eth_payload) = produce_block(&genesis_node).await?;
    assert_eq!(
        eth_payload.block().header().gas_limit,
        max_gas_limit,
        "the producer must build to the configured maximum gas limit"
    );

    // 1. Mutate: set blob_gas_used in the EVM header to non-zero
    assert_mutated_payload_rejected(
        &genesis_node,
        &signer,
        &irys_block,
        &eth_payload,
        |_node, blk| {
            blk.header.blob_gas_used = Some(131072);
            blk.header.excess_blob_gas = blk.header.excess_blob_gas.or(Some(0));
        },
        |e| matches!(e, ValidationError::ShadowTransactionInvalid(_)),
        "block with blob_gas_used should be rejected",
    )
    .await?;

    // 2. Mutate: set excess_blob_gas in the EVM header to non-zero
    assert_mutated_payload_rejected(
        &genesis_node,
        &signer,
        &irys_block,
        &eth_payload,
        |_node, blk| {
            blk.header.excess_blob_gas = Some(1);
            blk.header.blob_gas_used = blk.header.blob_gas_used.or(Some(0));
        },
        |e| matches!(e, ValidationError::ShadowTransactionInvalid(_)),
        "block with excess_blob_gas should be rejected",
    )
    .await?;

    // 3. Mutate: set a non-empty withdrawals list in the EVM body
    assert_mutated_payload_rejected(
        &genesis_node,
        &signer,
        &irys_block,
        &eth_payload,
        |genesis_node, blk| {
            let w = Withdrawal {
                index: 0,
                validator_index: 0,
                address: genesis_node
                    .node_ctx
                    .config
                    .node_config
                    .reward_address
                    .into(),
                amount: 1,
            };
            blk.body.withdrawals = Some(Withdrawals::new(vec![w]));
        },
        |e| matches!(e, ValidationError::ShadowTransactionInvalid(_)),
        "block with withdrawals should be rejected",
    )
    .await?;

    // 4. Mutate: append an EIP-4844 transaction that carries blob_versioned_hashes (non-empty)
    assert_mutated_payload_rejected(
        &genesis_node,
        &signer,
        &irys_block,
        &eth_payload,
        |genesis_node, blk| {
            let tx_eip4844 = TxEip4844 {
                chain_id: genesis_node.node_ctx.config.consensus.chain_id,
                nonce: 0,
                max_fee_per_gas: 1_000_000_000_u128,
                max_priority_fee_per_gas: 0,
                gas_limit: 100_000,
                to: genesis_node
                    .node_ctx
                    .config
                    .node_config
                    .reward_address
                    .into(),
                value: U256::ZERO,
                input: Bytes::new(),
                access_list: Default::default(),
                blob_versioned_hashes: vec![B256::with_last_byte(0xAB)],
                max_fee_per_blob_gas: 1,
            };
            let sig = AlloySignature::test_signature().with_parity(true);
            let env = EthereumTxEnvelope::<TxEip4844>::Eip4844(tx_eip4844.into_signed(sig));
            blk.body.transactions.push(env);
        },
        |e| matches!(e, ValidationError::ShadowTransactionInvalid(_)),
        "block with versioned_hashes should be rejected",
    )
    .await?;

    // 5. Mutate: set an EIP-7685 requests hash that is not the hash of an empty request list
    assert_mutated_payload_rejected(
        &genesis_node,
        &signer,
        &irys_block,
        &eth_payload,
        |_node, blk| {
            blk.header.requests_hash = Some(B256::with_last_byte(1));
        },
        |e| {
            matches!(e, ValidationError::ShadowTransactionInvalid(msg)
                if msg.contains("EIP-7685 requests hash"))
        },
        "block with a non-empty requests hash should be rejected",
    )
    .await?;

    // 6. Mutate: append a normal transaction whose signature does not recover
    assert_mutated_payload_rejected(
        &genesis_node,
        &signer,
        &irys_block,
        &eth_payload,
        |genesis_node, blk| {
            blk.body
                .transactions
                .push(unrecoverable_transaction(genesis_node));
        },
        |e| {
            matches!(e, ValidationError::ShadowTransactionInvalid(msg)
                if msg.contains("signature"))
        },
        "block with an unrecoverable transaction signature should be rejected",
    )
    .await?;

    // 7. Mutate: set an EVM gas limit above the maximum
    assert_mutated_payload_rejected(
        &genesis_node,
        &signer,
        &irys_block,
        &eth_payload,
        |_node, blk| blk.header.gas_limit = max_gas_limit + 1,
        |e| {
            matches!(e, ValidationError::ShadowTransactionInvalid(msg)
                if msg.contains("EVM gas limit"))
        },
        "block with an EVM gas limit above the maximum should be rejected",
    )
    .await?;

    // 8. Mutate: two normal transactions with a gas limit that is one too low for both. With one
    // more gas, the number is allowed and validation continues to the signatures.
    for (gas_limit, expected) in [(41_999, "normal transactions"), (42_000, "signature")] {
        assert_mutated_payload_rejected(
            &genesis_node,
            &signer,
            &irys_block,
            &eth_payload,
            |genesis_node, blk| {
                blk.header.gas_limit = gas_limit;
                let tx = unrecoverable_transaction(genesis_node);
                blk.body.transactions.extend([tx.clone(), tx]);
            },
            |e| {
                matches!(e, ValidationError::ShadowTransactionInvalid(msg)
                    if msg.contains(expected))
            },
            "the gas limit must limit the number of normal transactions",
        )
        .await?;
    }

    // 9. Mutate: a shadow transaction with the correct packet, fee and signer, but another field
    // that is not canonical
    let mutations: [fn(&mut TxEip1559); 3] = [
        |tx| tx.nonce = 1,
        |tx| tx.gas_limit += 1,
        |tx| tx.access_list.0.push(Default::default()),
    ];
    for mutate in mutations {
        assert_mutated_payload_rejected(
            &genesis_node,
            &signer,
            &irys_block,
            &eth_payload,
            |_node, blk| change_shadow_transaction(&signer, blk, mutate),
            |e| {
                matches!(e, ValidationError::ShadowTransactionInvalid(msg)
                    if msg.contains("Shadow transaction envelope mismatch"))
            },
            "block with a non-canonical shadow transaction should be rejected",
        )
        .await?;
    }

    // 10. Spoof header `reward_address` while keeping original EVM coinbase
    // (absorbed from reward_address_coinbase.rs).
    let coinbase = eth_payload.block().header().beneficiary;
    assert_eq!(
        IrysAddress::from(coinbase),
        irys_block.reward_address,
        "honest production binds coinbase to header reward_address"
    );
    assert_eq!(
        irys_block.reward_address, configured_reward,
        "produced header should use registered/config reward_address"
    );

    let mut header = (*irys_block).clone();
    header.reward_address = spoofed_reward;
    signer.sign_block_header(&mut header)?;

    assert_ne!(
        IrysAddress::from(coinbase),
        header.reward_address,
        "test setup: header reward_address must diverge from EVM coinbase"
    );

    let body = BlockBody {
        block_hash: header.block_hash,
        data_transactions: transactions.all_data_txs().cloned().collect(),
        commitment_transactions: transactions.all_system_txs().cloned().collect(),
    };
    let mismatched = Arc::new(IrysSealedBlock::new(header, body)?);

    inject_payload_into_cache(&genesis_node.node_ctx, eth_payload.block().clone()).await;

    let outcome = send_block_and_read_state(&genesis_node.node_ctx, mismatched, true).await?;
    assert_validation_error(
        outcome,
        |e| match e {
            ValidationError::ShadowTransactionInvalid(msg) => {
                msg.contains("EVM coinbase") && msg.contains("reward_address")
            }
            _ => false,
        },
        "spoofed header reward_address must be rejected (coinbase != declared)",
    );

    genesis_node.stop().await;
    Ok(())
}
