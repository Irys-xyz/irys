//! # Irys Reth Node
//!
//! ## Shadow Transactions
//! Shadow transactions are special EVM transactions used to encode protocol-level actions such as:
//! - Block rewards (must go to the Irys block producer)
//! - Storage fee collection (balance decrements)
//! - Stake management (release, stake)
//!
//! The CL must validate that:
//! - Block rewards are paid to the correct block producer
//! - Balance increments correspond to rewards
//! - Balance decrements correspond to storage transaction fees

use std::{sync::Arc, time::SystemTime};

use alloy_eips::{eip7840::BlobParams, merge::EPOCH_SLOTS};
use alloy_primitives::TxKind;
use evm::{IrysBlockAssembler, IrysEvmFactory};
pub use reth::primitives::EthPrimitives;
use reth::{
    api::{FullNodeComponents, FullNodeTypes, NodeTypes, PayloadTypes},
    builder::{
        BuilderContext, DebugNode, Node, NodeAdapter, NodeComponentsBuilder,
        components::{ComponentsBuilder, ExecutorBuilder, PoolBuilder},
    },
    payload::EthBuiltPayload,
    primitives::SealedBlock,
    providers::{EthStorage, StateProviderFactory, providers::ProviderFactoryBuilder},
    transaction_pool::TransactionValidationTaskExecutor,
};
use reth_chainspec::{ChainSpec, ChainSpecProvider, EthChainSpec, EthereumHardforks};
use reth_engine_local::LocalPayloadAttributesBuilder;
pub use reth_ethereum_engine_primitives;
use reth_ethereum_primitives::TransactionSigned;
use reth_evm::ConfigureEvm;
use reth_evm_ethereum::RethReceiptBuilder;
use reth_node_builder::rpc::RpcAddOns;
pub use reth_node_ethereum;
use reth_node_ethereum::{
    EthEngineTypes, EthEvmConfig,
    node::{EthereumConsensusBuilder, EthereumEthApiBuilder, EthereumNetworkBuilder},
};
use reth_primitives_traits::{BlockTy, transaction::error::InvalidTransactionError};
pub use reth_provider::{BlockReaderIdExt, providers::BlockchainProvider};
use reth_tracing::tracing;
use reth_transaction_pool::{CoinbaseTipOrdering, TransactionValidationOutcome};
use reth_transaction_pool::{
    EthPoolTransaction, EthPooledTransaction, EthTransactionValidator, Pool, TransactionOrigin,
    TransactionValidator, blobstore::DiskFileBlobStore,
};
use tracing::{debug, info};

use crate::{
    payload_builder_builder::IrysPayloadBuilderBuilder,
    payload_service_builder::IyrsPayloadServiceBuilder,
};

pub mod engine;
pub mod evm;
pub mod payload;
pub mod payload_builder_builder;
pub mod payload_service_builder;
pub mod shadow_tx;
pub mod validator;

pub use engine::{IrysPayloadAttributes, IrysPayloadBuilderAttributes, IrysPayloadTypes};
pub use irys_types::chainspec::{IrysChainHardforks, IrysHardfork};
pub use shadow_tx::{IRYS_SHADOW_EXEC, SHADOW_TX_DESTINATION_ADDR};
pub use validator::{IrysEngineValidator, IrysEngineValidatorBuilder};

/// Type configuration for an Irys-Ethereum node.
#[derive(Debug, Clone, Default)]
pub struct IrysEthereumNode;

impl NodeTypes for IrysEthereumNode {
    type Primitives = EthPrimitives;
    type ChainSpec = ChainSpec;
    type Storage = EthStorage;
    type Payload = EthEngineTypes<IrysPayloadTypes>;
}

impl IrysEthereumNode {
    /// Returns a [`ComponentsBuilder`] configured for a regular Ethereum node.
    #[must_use]
    pub fn components<Node>(
        &self,
    ) -> ComponentsBuilder<
        Node,
        IrysPoolBuilder,
        IyrsPayloadServiceBuilder<IrysPayloadBuilderBuilder>,
        EthereumNetworkBuilder,
        IrysExecutorBuilder,
        EthereumConsensusBuilder,
    >
    where
        Node: FullNodeTypes<Types = Self>,
        <Node::Types as NodeTypes>::Payload: PayloadTypes<
                BuiltPayload = EthBuiltPayload,
                PayloadAttributes = IrysPayloadAttributes,
                PayloadBuilderAttributes = IrysPayloadBuilderAttributes,
            >,
    {
        ComponentsBuilder::default()
            .node_types::<Node>()
            .pool(IrysPoolBuilder::default())
            .executor(IrysExecutorBuilder)
            .payload(IyrsPayloadServiceBuilder::new(IrysPayloadBuilderBuilder))
            .network(EthereumNetworkBuilder::default())
            .consensus(EthereumConsensusBuilder::default())
    }

    #[must_use]
    pub fn provider_factory_builder() -> ProviderFactoryBuilder<Self> {
        ProviderFactoryBuilder::default()
    }
}

impl<N> Node<N> for IrysEthereumNode
where
    N: FullNodeTypes<Types = Self>,
{
    type ComponentsBuilder = ComponentsBuilder<
        N,
        IrysPoolBuilder,
        IyrsPayloadServiceBuilder<IrysPayloadBuilderBuilder>,
        EthereumNetworkBuilder,
        IrysExecutorBuilder,
        EthereumConsensusBuilder,
    >;

    type AddOns = RpcAddOns<
        NodeAdapter<N, <Self::ComponentsBuilder as NodeComponentsBuilder<N>>::Components>,
        EthereumEthApiBuilder,
        IrysEngineValidatorBuilder,
    >;

    fn components_builder(&self) -> Self::ComponentsBuilder {
        self.components()
    }

    fn add_ons(&self) -> Self::AddOns {
        RpcAddOns::default()
    }
}

impl<N: FullNodeComponents<Types = Self>> DebugNode<N> for IrysEthereumNode {
    type RpcBlock = alloy_rpc_types_eth::Block;

    fn rpc_to_primitive_block(rpc_block: Self::RpcBlock) -> reth_ethereum_primitives::Block {
        let alloy_rpc_types_eth::Block {
            header,
            transactions,
            withdrawals,
            ..
        } = rpc_block;
        reth_ethereum_primitives::Block {
            header: header.inner,
            body: reth_ethereum_primitives::BlockBody {
                transactions: transactions
                    .into_transactions()
                    .map(|tx| tx.inner.into_inner().into())
                    .collect(),
                ommers: Vec::default(),
                withdrawals,
            },
        }
    }

    fn local_payload_attributes_builder(
        chain_spec: &Self::ChainSpec,
    ) -> impl reth::api::PayloadAttributesBuilder<
        <Self::Payload as reth::api::PayloadTypes>::PayloadAttributes,
    > {
        LocalPayloadAttributesBuilder::new(Arc::new(chain_spec.clone()))
    }
}

/// A custom pool builder for Irys shadow transaction validation and pool configuration.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct IrysPoolBuilder;

/// Implement the [`PoolBuilder`] trait for the Irys pool builder
///
/// This will be used to build the transaction pool and its maintenance tasks during launch.
///
/// Original code from:
/// <https://github.com/Irys-xyz/reth-irys/blob/6c892d38bfcd6689c618386bd7ccc6fde7fbb64e/crates/ethereum/node/src/node.rs?plain=1#L453>
///
/// Notable changes from the original: we reject all shadow txs, as they are not allowed to land in a the pool.
impl<Node, Evm> PoolBuilder<Node, Evm> for IrysPoolBuilder
where
    Node: FullNodeTypes<Types = IrysEthereumNode>,
    Evm: ConfigureEvm<Primitives = EthPrimitives> + 'static,
{
    type Pool = Pool<
        TransactionValidationTaskExecutor<
            IrysShadowTxValidator<Node::Provider, EthPooledTransaction, Evm>,
        >,
        CoinbaseTipOrdering<EthPooledTransaction>,
        DiskFileBlobStore,
    >;

    async fn build_pool(
        self,
        ctx: &BuilderContext<Node>,
        evm_config: Evm,
    ) -> eyre::Result<Self::Pool> {
        let pool_config = ctx.pool_config();

        let blobs_disabled = ctx.config().txpool.disable_blobs_support
            || ctx.config().txpool.blobpool_max_count == 0;

        let blob_cache_size = if let Some(blob_cache_size) = pool_config.blob_cache_size {
            Some(blob_cache_size)
        } else {
            // get the current blob params for the current timestamp, fallback to default Cancun
            // params
            let current_timestamp = SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)?
                .as_secs();
            let blob_params = ctx
                .chain_spec()
                .blob_params_at_timestamp(current_timestamp)
                .unwrap_or_else(BlobParams::cancun);

            // Derive the blob cache size from the target blob count, to auto scale it by
            // multiplying it with the slot count for 2 epochs: 384 for pectra
            Some((blob_params.target_blob_count * EPOCH_SLOTS * 2) as u32)
        };

        let blob_store =
            reth_node_builder::components::create_blob_store_with_cache(ctx, blob_cache_size)?;

        let validator =
            TransactionValidationTaskExecutor::eth_builder(ctx.provider().clone(), evm_config)
                .set_eip4844(!blobs_disabled)
                .kzg_settings(ctx.kzg_settings()?)
                .with_max_tx_input_bytes(ctx.config().txpool.max_tx_input_bytes)
                .with_local_transactions_config(pool_config.local_transactions_config.clone())
                .set_tx_fee_cap(ctx.config().rpc.rpc_tx_fee_cap)
                .with_max_tx_gas_limit(ctx.config().txpool.max_tx_gas_limit)
                .with_minimum_priority_fee(ctx.config().txpool.minimum_priority_fee)
                .with_additional_tasks(ctx.config().txpool.additional_validation_tasks)
                .build_with_tasks(ctx.task_executor().clone(), blob_store.clone());
        let validator = TransactionValidationTaskExecutor {
            validator: Arc::new(IrysShadowTxValidator {
                eth_tx_validator: validator.validator,
            }),
            to_validation_task: validator.to_validation_task,
        };

        if validator.validator().eth_tx_validator.eip4844() {
            // initializing the KZG settings can be expensive, this should be done upfront so that
            // it doesn't impact the first block or the first gossiped blob transaction, so we
            // initialize this in the background
            let kzg_settings = validator
                .validator()
                .eth_tx_validator
                .kzg_settings()
                .clone();
            ctx.task_executor().spawn_blocking_task(async move {
                let _ = kzg_settings.get();
                tracing::debug!(target: "reth::cli", "Initialized KZG settings");
            });
        }

        let transaction_pool = reth_node_builder::components::TxPoolBuilder::new(ctx)
            .with_validator(validator)
            .build_and_spawn_maintenance_task(blob_store, pool_config)?;

        info!(target: "reth::cli", "Transaction pool initialized");
        debug!(target: "reth::cli", "Spawned txpool maintenance task");

        Ok(transaction_pool)
    }
}

#[derive(Debug)]
pub struct IrysShadowTxValidator<Client, T, Evm> {
    eth_tx_validator: Arc<EthTransactionValidator<Client, T, Evm>>,
}

impl<Client, Tx, Evm> IrysShadowTxValidator<Client, Tx, Evm>
where
    Tx: EthPoolTransaction,
{
    /// Irys-specific prefilter to reject transactions we never accept in the mempool.
    ///
    /// Returns `Ok(tx)` if the tx should continue to normal eth validation,
    /// or `Err(outcome)` if the tx is invalid for Irys-specific reasons.
    #[expect(clippy::result_large_err, reason = "to comply with reth api")]
    fn prefilter_tx(&self, tx: Tx) -> Result<Tx, TransactionValidationOutcome<Tx>> {
        let input = tx.input();
        let to = tx.to();

        match crate::shadow_tx::detect_and_decode_from_parts(to, input) {
            Ok(Some(_)) | Err(_) => {
                tracing::trace!(
                    shadow_tx.sender = ?tx.sender(),
                    shadow_tx.hash = ?tx.hash(),
                    "shadow tx submitted to the pool. Not supported. Likely via gossip post-block"
                );
                return Err(TransactionValidationOutcome::Invalid(
                    tx,
                    reth_transaction_pool::error::InvalidPoolTransactionError::Consensus(
                        InvalidTransactionError::SignerAccountHasBytecode,
                    ),
                ));
            }
            Ok(None) => {}
        }

        // once we support blobs, we can start accepting eip4844 txs
        if tx.is_eip4844() {
            return Err(TransactionValidationOutcome::Invalid(
                tx,
                reth_transaction_pool::error::InvalidPoolTransactionError::Consensus(
                    InvalidTransactionError::Eip4844Disabled,
                ),
            ));
        }

        Ok(tx)
    }
}

impl<Client, Tx, Ev> TransactionValidator for IrysShadowTxValidator<Client, Tx, Ev>
where
    Client: ChainSpecProvider<ChainSpec: EthChainSpec + EthereumHardforks> + StateProviderFactory,
    Tx: EthPoolTransaction,
    Ev: ConfigureEvm,
{
    type Transaction = Tx;
    type Block = BlockTy<Ev::Primitives>;

    async fn validate_transaction(
        &self,
        origin: TransactionOrigin,
        transaction: Self::Transaction,
    ) -> TransactionValidationOutcome<Self::Transaction> {
        let transaction = match self.prefilter_tx(transaction) {
            Ok(tx) => tx,
            Err(outcome) => return outcome,
        };

        tracing::trace!(shadow_tx.hash = ?transaction.hash(), "non shadow tx, passing to eth validator");
        self.eth_tx_validator.validate_one(origin, transaction)
    }

    fn on_new_head_block(&self, new_tip_block: &SealedBlock<Self::Block>) {
        self.eth_tx_validator.on_new_head_block(new_tip_block);
    }
}

/// A regular ethereum evm and executor builder.
#[derive(Debug, Default, Clone, Copy)]
pub struct IrysExecutorBuilder;

impl<Types, Node> ExecutorBuilder<Node> for IrysExecutorBuilder
where
    Types: NodeTypes<ChainSpec = ChainSpec, Primitives = EthPrimitives>,
    Node: FullNodeTypes<Types = Types>,
{
    type EVM = evm::IrysEvmConfig;

    async fn build_evm(self, ctx: &BuilderContext<Node>) -> eyre::Result<Self::EVM> {
        let evm_config = EthEvmConfig::new(ctx.chain_spec());

        let spec = ctx.chain_spec();
        let evm_factory = IrysEvmFactory::new();
        let evm_config = evm::IrysEvmConfig {
            inner: evm_config,
            assembler: IrysBlockAssembler::new(ctx.chain_spec()),
            executor_factory: evm::IrysBlockExecutorFactory::new(
                RethReceiptBuilder::default(),
                spec,
                evm_factory,
            ),
        };
        Ok(evm_config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    use crate::shadow_tx::{
        BLOCK_REWARD_ID, BalanceDecrement, BlockRewardIncrement, ShadowTransaction,
        TransactionPacket, UNSTAKE_ID,
    };
    use crate::test_utils::*;
    use crate::test_utils::{
        DEFAULT_PRIORITY_FEE, advance_blocks, block_reward, eth_payload_attributes_with_parent,
        get_balance, pledge, sign_tx, stake, storage_fees, unpledge, unpledge_refund, unstake,
        unstake_debit,
    };
    use alloy_consensus::{EthereumTxEnvelope, SignableTransaction as _, TxEip4844};
    use alloy_eips::Encodable2718 as _;
    use alloy_network::EthereumWallet;
    use alloy_primitives::Bytes;
    use alloy_primitives::{Address, B256, U256};
    use alloy_rpc_types_engine::ForkchoiceState;
    use alloy_signer_local::PrivateKeySigner;
    use reth::api::EngineApiMessageVersion;
    use reth::{
        providers::{AccountReader as _, BlockHashReader as _, BlockNumReader as _},
        rpc::server_types::eth::EthApiError,
    };
    use reth_e2e_test_utils::{
        NodeHelperType, transaction::TransactionTestContext, wallet::Wallet,
    };
    use reth_payload_primitives::PayloadBuilderAttributes as _;

    use reth_transaction_pool::{PoolTransaction as _, TransactionPool as _};
    use std::sync::Mutex;
    use std::time::Duration;
    use tokio::time::Instant;

    /// Ensures that stale shadow transactions are dropped from the pool after a commit or reorg event.
    ///
    /// Setup:
    /// - Create two nodes with the same block producer.
    /// - Submit a normal tx to node a, and a shadow tx to node b.
    ///
    /// Action:
    /// - Advance the block on node a.
    /// - Update forkchoice on node b to point to the new block that was created on node a.
    ///
    /// Assertion:
    /// - The shadow tx from node b is not included in the block.
    /// - The normal tx from node a is included in the block.
    #[test_log::test(tokio::test)]
    async fn heavy_long_stale_shadow_txs_dont_get_included_in_fcus() -> eyre::Result<()> {
        let ctx = TestContext::new().await?;
        let ((mut node_a, mut node_b), ctx) = ctx.get_two_nodes()?;

        // Submit normal transaction to node a
        let normal_tx_hash = create_and_submit_normal_tx(
            &mut node_a,
            0,
            U256::from(1000),
            1_000_000_000_u128,
            Address::random(),
            &ctx.normal_signer,
        )
        .await?;
        let payload_node_a = advance_block(&mut node_a, vec![]).await?;

        // Submit shadow transaction to node b
        let shadow_tx =
            ShadowTransaction::from_type_id(BLOCK_REWARD_ID, ctx.block_producer_b.address());
        let shadow_tx = sign_shadow_tx(shadow_tx, &ctx.block_producer_b, 0).await?;
        let shadow_tx_hash = *shadow_tx.hash();
        let _payload_node_b = advance_block(&mut node_b, vec![shadow_tx]).await?;

        // Update forkchoice on node b
        node_b.sync_to(payload_node_a.block().hash()).await?;

        // Assert shadow tx never touched the pool
        let pool_txs: Vec<_> = node_b
            .inner
            .pool
            .all_transactions()
            .all()
            .map(|tx| *tx.hash())
            .collect();
        assert!(
            !pool_txs.contains(&shadow_tx_hash),
            "Shadow tx should never enter the second node pool"
        );

        // Assert shadow tx never touched the pool
        let pool_txs: Vec<_> = node_a
            .inner
            .pool
            .all_transactions()
            .all()
            .map(|tx| *tx.hash())
            .collect();
        assert!(
            !pool_txs.contains(&shadow_tx_hash),
            "Shadow tx should never enter the first node pool"
        );

        // Assert shadow tx never touched the block
        assert_txs_not_in_block(
            &payload_node_a,
            &[shadow_tx_hash],
            "Shadow tx should not be in block",
        );
        // Assert normal tx is in the block
        assert_txs_in_block(
            &payload_node_a,
            &[normal_tx_hash],
            "Normal tx should be in block",
        );
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn heavy_long_block_with_shadow_txs_gets_broadcasted_between_peers() -> eyre::Result<()> {
        let ctx = TestContext::new().await?;
        let ((mut node_a, mut node_b), ctx) = ctx.get_two_nodes()?;

        let initial_balance = get_balance(&node_a.inner, ctx.block_producer_a.address());

        let amount = U256::from(7000000000000000000_u64);
        let shadow_tx = ShadowTransaction::new_v1(
            TransactionPacket::BlockReward(BlockRewardIncrement { amount }),
            alloy_primitives::FixedBytes::ZERO,
        )
        .compose(1, 0); // Block rewards must have 0 priority fee
        let shadow_tx = sign_tx(shadow_tx, &ctx.block_producer_a).await;
        let shadow_tx_hash = *shadow_tx.hash();

        // make the node advance
        let payload = advance_block(&mut node_a, vec![shadow_tx]).await?;

        let block_hash = payload.block().hash();
        let block_number = payload.block().number;
        assert_eq!(block_number, 1);

        // assert the block has been committed to the blockchain
        node_a
            .assert_new_block(shadow_tx_hash, block_hash, block_number)
            .await?;

        // only send forkchoice update to second node
        node_b.update_forkchoice(block_hash, block_hash).await?;

        // expect second node advanced via p2p gossip
        node_b
            .assert_new_block(shadow_tx_hash, block_hash, block_number)
            .await?;

        // The producer A is the beneficiary and receives the block reward (no priority fee since BlockReward has no target)
        assert_balance_change(
            &node_b,
            ctx.block_producer_a.address(),
            initial_balance,
            amount, // block reward only (no priority fee)
            true,
            "Producer A balance should increase by block reward only",
        );

        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn heavy_long_rollback_state_revert_on_fork_switch() -> eyre::Result<()> {
        let ctx = TestContext::new().await?;
        let ((mut node_a, mut node_b), ctx) = ctx.get_two_nodes()?;
        // Use the producer B address for checking rewards (it's the beneficiary for node B's blocks)
        let reward_address = ctx.block_producer_b.address();

        // Node A: advance 3 blocks, 2 shadow txs per block
        let shadow_tx = block_reward();
        let shadow_txs = vec![vec![shadow_tx; 2]; 3];

        let _block_hashes_a =
            advance_blocks(&mut node_a, shadow_txs, &ctx.block_producer_a).await?;
        let consistent_provider_a = node_a.inner.provider.consistent_provider().unwrap();
        let account_a_on_fork = consistent_provider_a
            .basic_account(&ctx.block_producer_a.address())
            .unwrap()
            .unwrap();
        let node_a_reward_balance = get_balance(&node_a.inner, reward_address);

        // Node B: advance 4 blocks, 1 shadow tx per block
        let shadow_tx = block_reward();
        let shadow_txs = vec![vec![shadow_tx; 1]; 4];
        let _block_hashes_b =
            advance_blocks(&mut node_b, shadow_txs, &ctx.block_producer_b).await?;

        // Record Node B's state after 4 blocks
        let consistent_provider_b = node_b.inner.provider.consistent_provider().unwrap();
        let block_producer_node_b_account_b = consistent_provider_b
            .basic_account(&ctx.block_producer_b.address())
            .unwrap()
            .unwrap();
        let best_block_b = consistent_provider_b.best_block_number().unwrap();
        let block_hash_b = consistent_provider_b
            .block_hash(best_block_b)
            .unwrap()
            .unwrap();
        let reward_balance_node_b = get_balance(&node_b.inner, reward_address);

        // Node A switches forkchoice to Node B's latest block
        node_a.sync_to(block_hash_b).await?;

        // Node A's state should match Node B's
        let consistent_provider_a = node_a.inner.provider.consistent_provider().unwrap();
        let account_a = consistent_provider_a
            .basic_account(&ctx.block_producer_a.address())
            .unwrap()
            .unwrap();
        let best_block_a = consistent_provider_a.best_block_number().unwrap();
        let block_hash_a = consistent_provider_a.block_hash(4).unwrap().unwrap();
        let reward_balance_post_switch_node_a = get_balance(&node_a.inner, reward_address);
        assert_ne!(
            ctx.block_producer_a.address(),
            ctx.block_producer_b.address()
        );
        assert_eq!(best_block_b, 4);
        assert_eq!(best_block_a, 4);
        assert_eq!(
            block_hash_a, block_hash_b,
            "block hashes after sync must be equal"
        );
        assert_eq!(reward_balance_post_switch_node_a, reward_balance_node_b);
        // Producer B (beneficiary for node B) starts with initial balance and gets:
        // - 4 block rewards (1 wei each) = 4 wei
        // - NO priority fees since block rewards have no target
        let expected_balance =
            U256::from_str_radix("1000000000000000000000000", 10).unwrap() + U256::from(4); // block rewards only
        assert_eq!(reward_balance_post_switch_node_a, expected_balance);
        assert_ne!(
            node_a_reward_balance, reward_balance_node_b,
            "initial rewards differ on forks produced by each chain"
        );
        assert_eq!(
            account_a_on_fork.nonce, account_a.nonce,
            "nonce should be the same for each block producer account"
        );
        assert_eq!(
            block_producer_node_b_account_b.nonce, 0,
            "nonce should be 0 for each block producer account"
        );
        assert_eq!(
            account_a.nonce, 0,
            "nonce should be 0 for each block producer account"
        );
        assert_eq!(
            best_block_a, best_block_b,
            "Canonical block height should match after forkchoice switch"
        );

        Ok(())
    }

    async fn poll_until_canonical_block(
        node: &NodeHelperType<IrysEthereumNode>,
        expected_number: u64,
        expected_hash: B256,
    ) -> eyre::Result<()> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let provider = node.inner.provider.consistent_provider()?;
            let best_num = provider.best_block_number()?;
            let hash_at_num = provider.block_hash(expected_number)?;
            if best_num == expected_number && hash_at_num == Some(expected_hash) {
                return Ok(());
            }
            if Instant::now() >= deadline {
                eyre::bail!(
                    "timed out waiting for canonical block {expected_number} ({expected_hash}); current best={best_num}, hash_at_expected={hash_at_num:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn poll_until_tx_in_pool(
        node: &NodeHelperType<IrysEthereumNode>,
        tx_hash: B256,
    ) -> eyre::Result<Vec<B256>> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let pool_txs: Vec<_> = node
                .inner
                .pool
                .all_transactions()
                .all()
                .map(|tx| *tx.hash())
                .collect();
            if pool_txs.contains(&tx_hash) {
                return Ok(pool_txs);
            }
            if Instant::now() >= deadline {
                eyre::bail!(
                    "timed out waiting for tx {tx_hash} to re-enter pool; pool={pool_txs:?}"
                );
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Tests single-node state rollback across both safe/finalized-at-genesis and
    /// safe/finalized-at-target forkchoice updates, plus shadow tx pool exclusion during reorgs
    /// and direct RPC injection.
    #[test_log::test(tokio::test)]
    async fn long_rollback_state_and_pool_exclusion() -> eyre::Result<()> {
        let parent_tracker = Arc::new(Mutex::new(B256::ZERO));
        let payload_attributes = {
            let parent_tracker = parent_tracker.clone();
            move |timestamp: u64, beneficiary: Address| {
                let parent = *parent_tracker.lock().unwrap();
                let mut attrs = eth_payload_attributes_with_parent(timestamp, parent);
                attrs.inner.suggested_fee_recipient = beneficiary;
                attrs
            }
        };

        let ctx = TestContext::new_single_node_with_custom_attributes(payload_attributes).await?;
        let (mut node, ctx) = ctx.get_single_node()?;

        let initial_balance = get_balance(&node.inner, ctx.block_producer_a.address());
        let mut block_hashes = vec![ctx.genesis_blockhash];

        // Part A: rollback with safe/finalized at genesis, then build replacement fork block 2.
        for _block_number in 1..=4 {
            let block_reward_tx = sign_shadow_tx(block_reward(), &ctx.block_producer_a, 0).await?;
            let payload = mine_block_and_validate(&mut node, vec![block_reward_tx], &[]).await?;
            block_hashes.push(payload.block().hash());
        }

        let best_block = node
            .inner
            .provider
            .consistent_provider()?
            .best_block_number()?;
        assert_eq!(best_block, 4, "Should be at block 4");
        assert_balance_change(
            &node,
            ctx.block_producer_a.address(),
            initial_balance,
            U256::from(4),
            true,
            "Balance should reflect 4 block rewards",
        );
        assert_nonce(
            &node,
            ctx.block_producer_a.address(),
            0,
            "Nonce should be 0",
        );

        let rollback_target_a = block_hashes[1];
        node.inner
            .add_ons_handle
            .beacon_engine_handle
            .fork_choice_updated(
                ForkchoiceState {
                    head_block_hash: rollback_target_a,
                    safe_block_hash: block_hashes[0],
                    finalized_block_hash: block_hashes[0],
                },
                None,
                EngineApiMessageVersion::default(),
            )
            .await?;

        *parent_tracker.lock().unwrap() = rollback_target_a;
        let fork_reward_tx = sign_shadow_tx(block_reward(), &ctx.block_producer_a, 0).await?;
        let fork_2a_payload = prepare_block(&mut node, vec![fork_reward_tx]).await?;
        let fork_2a = fork_2a_payload.block().hash();

        node.inner
            .add_ons_handle
            .beacon_engine_handle
            .fork_choice_updated(
                ForkchoiceState {
                    head_block_hash: fork_2a,
                    safe_block_hash: block_hashes[0],
                    finalized_block_hash: block_hashes[0],
                },
                None,
                EngineApiMessageVersion::default(),
            )
            .await?;

        poll_until_canonical_block(&node, 2, fork_2a).await?;
        assert_balance_change(
            &node,
            ctx.block_producer_a.address(),
            initial_balance,
            U256::from(2),
            true,
            "Part A balance should reflect rollback to block 1 + fork_2a reward",
        );
        assert_nonce(
            &node,
            ctx.block_producer_a.address(),
            0,
            "Nonce should remain 0",
        );
        assert!(
            node.inner.pool.all_transactions().all().next().is_none(),
            "Pool must remain empty after shadow-only Part A rollback"
        );

        // Part B: extend fork_2a to block 4, then rollback with safe/finalized at fork_2a and build fork_3b.
        *parent_tracker.lock().unwrap() = B256::ZERO;
        for _block_number in 3..=4 {
            let block_reward_tx = sign_shadow_tx(block_reward(), &ctx.block_producer_a, 0).await?;
            mine_block_and_validate(&mut node, vec![block_reward_tx], &[]).await?;
        }
        let best_block = node
            .inner
            .provider
            .consistent_provider()?
            .best_block_number()?;
        assert_eq!(best_block, 4, "Should be at block 4 on fork_2a");
        assert_balance_change(
            &node,
            ctx.block_producer_a.address(),
            initial_balance,
            U256::from(4),
            true,
            "Balance should reflect 4 block rewards before Part B rollback",
        );

        node.inner
            .add_ons_handle
            .beacon_engine_handle
            .fork_choice_updated(
                ForkchoiceState {
                    head_block_hash: fork_2a,
                    safe_block_hash: fork_2a,
                    finalized_block_hash: fork_2a,
                },
                None,
                EngineApiMessageVersion::default(),
            )
            .await?;

        *parent_tracker.lock().unwrap() = fork_2a;
        let fork_reward_tx = sign_shadow_tx(block_reward(), &ctx.block_producer_a, 0).await?;
        let fork_3b_payload = prepare_block(&mut node, vec![fork_reward_tx]).await?;
        let fork_3b = fork_3b_payload.block().hash();

        node.inner
            .add_ons_handle
            .beacon_engine_handle
            .fork_choice_updated(
                ForkchoiceState {
                    head_block_hash: fork_3b,
                    safe_block_hash: fork_3b,
                    finalized_block_hash: fork_3b,
                },
                None,
                EngineApiMessageVersion::default(),
            )
            .await?;

        poll_until_canonical_block(&node, 3, fork_3b).await?;
        assert_balance_change(
            &node,
            ctx.block_producer_a.address(),
            initial_balance,
            U256::from(3),
            true,
            "Part B balance should reflect rollback to fork_2a + fork_3b reward",
        );
        assert_nonce(
            &node,
            ctx.block_producer_a.address(),
            0,
            "Nonce should remain 0",
        );
        assert!(
            node.inner.pool.all_transactions().all().next().is_none(),
            "Pool must remain empty after shadow-only Part B rollback"
        );

        // Part C: mine block 4 with a shadow tx + normal tx, reorg with replacement block fork_4b,
        // wait for normal tx re-insertion to confirm pool maintenance processed the reorg, and
        // assert shadow txs never enter the pool (neither from reorg nor direct RPC injection).
        *parent_tracker.lock().unwrap() = B256::ZERO;
        let normal_tx_hash = create_and_submit_normal_tx(
            &mut node,
            0,
            U256::from(1234_u64),
            2_000_000_000_u128,
            ctx.target_account.address(),
            &ctx.normal_signer,
        )
        .await?;
        let block_reward_tx = sign_shadow_tx(block_reward(), &ctx.block_producer_a, 0).await?;
        let shadow_tx_hash = *block_reward_tx.hash();
        mine_block_and_validate(&mut node, vec![block_reward_tx], &[normal_tx_hash]).await?;

        let best_block = node
            .inner
            .provider
            .consistent_provider()?
            .best_block_number()?;
        assert_eq!(best_block, 4, "Should be at block 4 before Part C reorg");

        node.inner
            .add_ons_handle
            .beacon_engine_handle
            .fork_choice_updated(
                ForkchoiceState {
                    head_block_hash: fork_3b,
                    safe_block_hash: fork_3b,
                    finalized_block_hash: fork_3b,
                },
                None,
                EngineApiMessageVersion::default(),
            )
            .await?;

        *parent_tracker.lock().unwrap() = fork_3b;
        let fork_reward_tx = sign_shadow_tx(block_reward(), &ctx.block_producer_a, 0).await?;
        let fork_shadow_tx_hash = *fork_reward_tx.hash();
        let fork_4b_payload = prepare_block(&mut node, vec![fork_reward_tx]).await?;
        let fork_4b = fork_4b_payload.block().hash();
        assert_txs_not_in_block(
            &fork_4b_payload,
            &[normal_tx_hash],
            "Replacement block fork_4b should not contain already-mined normal tx",
        );

        node.inner
            .add_ons_handle
            .beacon_engine_handle
            .fork_choice_updated(
                ForkchoiceState {
                    head_block_hash: fork_4b,
                    safe_block_hash: fork_4b,
                    finalized_block_hash: fork_4b,
                },
                None,
                EngineApiMessageVersion::default(),
            )
            .await?;

        poll_until_canonical_block(&node, 4, fork_4b).await?;
        let pool_txs = poll_until_tx_in_pool(&node, normal_tx_hash).await?;
        assert!(
            !pool_txs.contains(&shadow_tx_hash),
            "Reverted shadow tx must never enter the pool during reorg"
        );
        assert!(
            !pool_txs.contains(&fork_shadow_tx_hash),
            "Replacement shadow tx must never enter the pool during reorg"
        );

        let future_shadow_tx = block_reward();
        let mut tx_raw = future_shadow_tx.compose(1, DEFAULT_PRIORITY_FEE);
        let signed_tx = ctx.block_producer_a.sign_transaction(&mut tx_raw).await?;
        let signed_tx = tx_raw.into_signed(signed_tx);
        let future_shadow_tx_hash = *signed_tx.hash();
        let tx_envelope = EthereumTxEnvelope::<TxEip4844>::Eip1559(signed_tx)
            .encoded_2718()
            .into();

        let tx_result = node.rpc.inject_tx(tx_envelope).await;
        assert!(
            tx_result.is_err(),
            "Shadow transaction should be rejected when submitted to pool"
        );

        let final_pool_txs: Vec<_> = node
            .inner
            .pool
            .all_transactions()
            .all()
            .map(|tx| *tx.hash())
            .collect();
        assert!(
            !final_pool_txs.contains(&shadow_tx_hash)
                && !final_pool_txs.contains(&fork_shadow_tx_hash)
                && !final_pool_txs.contains(&future_shadow_tx_hash),
            "No shadow tx may be present in the pool: {final_pool_txs:?}"
        );
        assert_eq!(
            final_pool_txs,
            vec![normal_tx_hash],
            "Only the reorged normal tx should be in the pool"
        );

        Ok(())
    }

    async fn check_external_users_cannot_submit_shadow_txs(
        node: &NodeHelperType<IrysEthereumNode>,
        ctx: &TestContext,
    ) -> eyre::Result<()> {
        let shadow_tx = block_reward();
        let mut shadow_tx_raw = shadow_tx.compose(1, DEFAULT_PRIORITY_FEE);
        let signed_tx = ctx
            .target_account
            .sign_transaction(&mut shadow_tx_raw)
            .await
            .unwrap();
        let tx = EthereumTxEnvelope::<TxEip4844>::Eip1559(shadow_tx_raw.into_signed(signed_tx))
            .encoded_2718()
            .into();

        let tx_res = node.rpc.inject_tx(tx).await;
        assert!(matches!(tx_res, Err(EthApiError::PoolError(_))));
        Ok(())
    }

    async fn check_eip4844_txs_rejected_by_mempool(
        node: &NodeHelperType<IrysEthereumNode>,
    ) -> eyre::Result<()> {
        let local_signer = PrivateKeySigner::random();
        let envelope: Bytes = TransactionTestContext::tx_with_blobs_bytes(1, local_signer)
            .await
            .expect("constructing a valid EIP-4844 tx should succeed");

        let res = node.rpc.inject_tx(envelope).await;
        assert!(
            matches!(res, Err(EthApiError::PoolError(_))),
            "expected pool error for EIP-4844, got: {res:?}"
        );
        Ok(())
    }

    async fn check_unpayable_shadow_tx_payload_is_invalid(
        node: &mut NodeHelperType<IrysEthereumNode>,
        ctx: &TestContext,
    ) -> eyre::Result<()> {
        let funded_balance = get_balance(&node.inner, ctx.normal_signer.address());

        // Build a valid block without submitting it.
        let valid_shadow_tx = sign_shadow_tx(block_reward(), &ctx.block_producer_a, 0).await?;
        node.payload.timestamp += 1;
        let base_attributes = (node.payload.attributes_generator)(node.payload.timestamp);
        let attributes = IrysPayloadBuilderAttributes {
            inner: base_attributes.inner,
            id: base_attributes.id,
            shadow_txs: vec![valid_shadow_tx],
        };
        node.payload
            .payload_builder
            .send_new_payload(attributes.clone())
            .await
            .unwrap()?;
        node.payload.expect_attr_event(attributes.clone()).await?;
        node.payload
            .wait_for_built_payload(attributes.payload_id())
            .await;
        let built_payload = node.payload.expect_built_payload().await?;

        // The payload builder skips an unpayable shadow tx, so replace the block body by hand.
        let unpayable_shadow_tx = ShadowTransaction::new_v1(
            TransactionPacket::Stake(BalanceDecrement {
                amount: funded_balance + U256::ONE,
                target: ctx.normal_signer.address(),
                irys_ref: alloy_primitives::FixedBytes::ZERO,
            }),
            alloy_primitives::FixedBytes::ZERO,
        );
        let unpayable_shadow_tx =
            sign_shadow_tx(unpayable_shadow_tx, &ctx.block_producer_a, 0).await?;
        let mut block = built_payload.block().clone().into_block();
        block.body.transactions = vec![unpayable_shadow_tx.into_consensus().into_inner()];
        block.header.transactions_root =
            alloy_consensus::proofs::calculate_transaction_root(&block.body.transactions);
        let block = reth::primitives::SealedBlock::seal_slow(block);

        let status = node
            .inner
            .add_ons_handle
            .beacon_engine_handle
            .new_payload(<IrysPayloadTypes as PayloadTypes>::block_to_payload(block))
            .await?;

        match status.status {
            alloy_rpc_types_engine::PayloadStatusEnum::Invalid { validation_error } => assert!(
                validation_error.contains("lack of funds"),
                "unexpected validation error: {validation_error}"
            ),
            other => panic!("expected INVALID payload status, got: {other:?}"),
        }

        Ok(())
    }

    async fn check_invalid_shadow_txs_skipped(
        node: &mut NodeHelperType<IrysEthereumNode>,
        ctx: &TestContext,
    ) -> eyre::Result<()> {
        let funded_balance = get_balance(&node.inner, ctx.normal_signer.address());
        assert!(
            funded_balance > U256::ZERO,
            "Funded account should have nonzero balance"
        );

        let nonexistent_address = Address::random();
        let invalid_stake = sign_shadow_tx(
            stake(nonexistent_address),
            &ctx.block_producer_a,
            DEFAULT_PRIORITY_FEE,
        )
        .await?;
        let invalid_unpledge = sign_shadow_tx(
            unpledge(nonexistent_address),
            &ctx.block_producer_a,
            DEFAULT_PRIORITY_FEE,
        )
        .await?;
        let invalid_pledge = sign_shadow_tx(
            pledge(nonexistent_address),
            &ctx.block_producer_a,
            DEFAULT_PRIORITY_FEE,
        )
        .await?;

        let decrement_amount = funded_balance + U256::from(DEFAULT_PRIORITY_FEE) + U256::ONE;
        let insufficient_stake = ShadowTransaction::new_v1(
            TransactionPacket::Stake(BalanceDecrement {
                amount: decrement_amount,
                target: ctx.normal_signer.address(),
                irys_ref: alloy_primitives::FixedBytes::ZERO,
            }),
            alloy_primitives::FixedBytes::ZERO,
        );
        let insufficient_stake = sign_shadow_tx(
            insufficient_stake,
            &ctx.block_producer_a,
            DEFAULT_PRIORITY_FEE,
        )
        .await?;

        let valid_shadow_tx = sign_shadow_tx(block_reward(), &ctx.block_producer_a, 0).await?;
        let valid_hash = *valid_shadow_tx.hash();
        let skipped_hashes = [
            *invalid_stake.hash(),
            *invalid_unpledge.hash(),
            *invalid_pledge.hash(),
            *insufficient_stake.hash(),
        ];

        let block_payload = mine_block(
            node,
            vec![
                invalid_stake,
                invalid_unpledge,
                invalid_pledge,
                insufficient_stake,
                valid_shadow_tx,
            ],
        )
        .await?;

        assert_txs_not_in_block(
            &block_payload,
            &skipped_hashes,
            "Invalid/unpayable shadow txs must be skipped",
        );
        assert_txs_in_block(
            &block_payload,
            &[valid_hash],
            "Valid block reward should be included",
        );
        assert_eq!(
            get_balance(&node.inner, ctx.normal_signer.address()),
            funded_balance,
            "Balance must not change when unpayable shadow tx is skipped"
        );

        Ok(())
    }

    async fn check_block_reward_rejects_priority_fee(
        node: &mut NodeHelperType<IrysEthereumNode>,
        ctx: &TestContext,
    ) -> eyre::Result<()> {
        let invalid_shadow_tx = block_reward();
        let invalid_shadow_tx_raw = invalid_shadow_tx.compose(1, 1_000_000_000_u128);
        let invalid_shadow_tx_pooled = sign_tx(invalid_shadow_tx_raw, &ctx.block_producer_a).await;

        let valid_tx = unstake(ctx.target_account.address());
        let valid_tx_pooled = sign_tx(valid_tx.compose(1, 0), &ctx.block_producer_a).await;

        let beneficiary = ctx.block_producer_a.address();
        let target_address = ctx.target_account.address();
        let initial_beneficiary_balance = get_balance(&node.inner, beneficiary);
        let initial_target_balance = get_balance(&node.inner, target_address);

        let block_payload = mine_block(
            node,
            vec![invalid_shadow_tx_pooled.clone(), valid_tx_pooled.clone()],
        )
        .await?;

        let invalid_tx_hash = invalid_shadow_tx_pooled.hash();
        let valid_tx_hash = valid_tx_pooled.hash();
        let block_tx_hashes: HashSet<_> = block_payload
            .block()
            .body()
            .transactions
            .iter()
            .map(|tx| *tx.hash())
            .collect();
        assert!(
            !block_tx_hashes.contains(invalid_tx_hash),
            "Block reward transaction with priority fee should not be included in block"
        );
        assert!(
            block_tx_hashes.contains(valid_tx_hash),
            "Valid unstake transaction should be included in block"
        );

        let final_beneficiary_balance = get_balance(&node.inner, beneficiary);
        let final_target_balance = get_balance(&node.inner, target_address);
        assert_eq!(
            final_beneficiary_balance, initial_beneficiary_balance,
            "Beneficiary balance should not change"
        );
        assert_eq!(
            final_target_balance - initial_target_balance,
            U256::from(1),
            "Target balance should increase by unstake amount"
        );

        let valid_shadow_tx = block_reward();
        let valid_shadow_tx_pooled =
            sign_tx(valid_shadow_tx.compose(1, 0), &ctx.block_producer_a).await;
        mine_block(node, vec![valid_shadow_tx_pooled]).await?;

        let final_balance_after_valid = get_balance(&node.inner, beneficiary);
        assert_eq!(
            final_balance_after_valid - final_beneficiary_balance,
            U256::ONE,
            "Beneficiary should receive block reward from valid shadow tx with 0 priority fee"
        );

        Ok(())
    }

    async fn check_shadow_tx_ordering_and_receipts(
        node: &mut NodeHelperType<IrysEthereumNode>,
        ctx: &TestContext,
    ) -> eyre::Result<()> {
        // Part 1: shadow transactions must appear before normal transactions.
        let start_nonce = get_nonce(&node.inner, ctx.normal_signer.address());
        let normal_tx_hashes = create_and_submit_multiple_normal_txs(
            node,
            3,
            start_nonce,
            10_000_000_000_u128,
            Address::random(),
            &ctx.normal_signer,
        )
        .await?;

        let shadow_tx = ShadowTransaction::from_type_id(UNSTAKE_ID, ctx.target_account.address());
        let shadow_tx =
            sign_shadow_tx(shadow_tx, &ctx.block_producer_a, DEFAULT_PRIORITY_FEE).await?;
        let shadow_txs = vec![shadow_tx.clone(); 2];
        let shadow_tx_hashes = shadow_txs.iter().map(|tx| *tx.hash()).collect::<Vec<_>>();

        let block_payload = mine_block_and_validate(node, shadow_txs, &normal_tx_hashes).await?;
        assert_txs_in_block(&block_payload, &shadow_tx_hashes, "Shadow transactions");
        assert_txs_in_block(&block_payload, &normal_tx_hashes, "Normal transactions");
        assert_shadow_txs_before_normal_txs(&block_payload, &shadow_tx_hashes, &normal_tx_hashes);

        // Part 2: exact execution order and receipt success across 5 shadow txs.
        let address_a = ctx.block_producer_a.address();
        let address_b = ctx.target_account.address();
        let address_c = ctx.normal_signer.address();

        let mut shadow_txs = Vec::new();
        let mut expected_tx_hashes = Vec::new();

        let block_reward_tx = sign_shadow_tx(block_reward(), &ctx.block_producer_a, 0).await?;
        expected_tx_hashes.push(*block_reward_tx.hash());
        shadow_txs.push(block_reward_tx);

        let unstake_tx = sign_shadow_tx(
            unstake(address_b),
            &ctx.block_producer_a,
            DEFAULT_PRIORITY_FEE,
        )
        .await?;
        expected_tx_hashes.push(*unstake_tx.hash());
        shadow_txs.push(unstake_tx);

        let storage_fees_tx = sign_shadow_tx(
            storage_fees(address_c),
            &ctx.block_producer_a,
            DEFAULT_PRIORITY_FEE,
        )
        .await?;
        expected_tx_hashes.push(*storage_fees_tx.hash());
        shadow_txs.push(storage_fees_tx);

        let block_reward_2_tx = sign_shadow_tx(block_reward(), &ctx.block_producer_a, 0).await?;
        expected_tx_hashes.push(*block_reward_2_tx.hash());
        shadow_txs.push(block_reward_2_tx);

        let stake_tx = sign_shadow_tx(
            stake(address_a),
            &ctx.block_producer_a,
            DEFAULT_PRIORITY_FEE,
        )
        .await?;
        expected_tx_hashes.push(*stake_tx.hash());
        shadow_txs.push(stake_tx);

        let block_payload = mine_block(node, shadow_txs).await?;
        let block_num = block_payload.block().number;
        let block_execution = node
            .inner
            .provider
            .get_state(block_num..=block_num)?
            .unwrap();
        let block_receipts = &block_execution.receipts[0];

        assert_eq!(
            block_receipts.len(),
            expected_tx_hashes.len(),
            "Should have exactly {} receipts for block {block_num}",
            expected_tx_hashes.len()
        );

        let block_tx_hashes: Vec<_> = block_payload
            .block()
            .body()
            .transactions
            .iter()
            .map(|tx| *tx.hash())
            .collect();
        assert_eq!(
            block_tx_hashes, expected_tx_hashes,
            "Block shadow transaction order must match submission order"
        );

        for (i, receipt) in block_receipts.iter().enumerate() {
            assert!(
                receipt.success,
                "Receipt at position {i} should be successful for shadow transaction {:?}",
                expected_tx_hashes[i]
            );
        }

        Ok(())
    }

    async fn check_shadow_tx_balance_effects_and_priority_fees(
        node: &mut NodeHelperType<IrysEthereumNode>,
        ctx: &TestContext,
    ) -> eyre::Result<()> {
        // 1. Incrementing shadow txs (`unstake` x5) on two funded target accounts.
        for target_addr in [ctx.block_producer_b.address(), ctx.normal_signer.address()] {
            let initial_balance = get_balance(&node.inner, target_addr);
            let initial_producer_balance = get_balance(&node.inner, ctx.block_producer_a.address());

            let tx_count = 5;
            let shadow_tx = unstake(target_addr);
            let shadow_tx_topic = shadow_tx.topic().into();
            let shadow_tx =
                sign_shadow_tx(shadow_tx, &ctx.block_producer_a, DEFAULT_PRIORITY_FEE).await?;
            let shadow_txs = vec![shadow_tx; tx_count];

            let block_payload = mine_block_and_validate(node, shadow_txs, &[]).await?;
            let block_num = block_payload.block().number;
            let block_execution = node
                .inner
                .provider
                .get_state(block_num..=block_num)?
                .unwrap();
            assert_topic_present_in_logs(block_execution, shadow_tx_topic, tx_count as u64);

            let total_priority_fees = U256::from(tx_count) * U256::from(DEFAULT_PRIORITY_FEE);
            let unstake_amount = U256::from(tx_count);
            assert_eq!(
                get_balance(&node.inner, target_addr),
                initial_balance + unstake_amount - total_priority_fees,
                "Target balance should be initial + unstake - fees"
            );
            assert_balance_change(
                node,
                ctx.block_producer_a.address(),
                initial_producer_balance,
                total_priority_fees,
                true,
                "Producer balance should increase by priority fees (as beneficiary)",
            );
            assert_nonce(
                node,
                ctx.block_producer_a.address(),
                0,
                "Producer nonce should not change",
            );
        }

        // 2. Decrementing shadow txs (`stake` x2 and `storage_fees` x2).
        for make_shadow_tx in [stake, storage_fees] {
            let target_addr = ctx.block_producer_b.address();
            let initial_balance = get_balance(&node.inner, target_addr);
            let initial_producer_balance = get_balance(&node.inner, ctx.block_producer_a.address());

            let tx_count = 2;
            let shadow_tx = make_shadow_tx(target_addr);
            let shadow_tx_topic = shadow_tx.topic().into();
            let shadow_tx =
                sign_shadow_tx(shadow_tx, &ctx.block_producer_a, DEFAULT_PRIORITY_FEE).await?;
            let shadow_txs = vec![shadow_tx; tx_count];
            let tx_hashes = shadow_txs.iter().map(|tx| *tx.hash()).collect::<Vec<_>>();
            let block_payload = mine_block_and_validate(node, shadow_txs, &[]).await?;

            let block_num = block_payload.block().number;
            let block_execution = node
                .inner
                .provider
                .get_state(block_num..=block_num)?
                .unwrap();
            assert_txs_in_block(&block_payload, &tx_hashes, "Shadow transactions");
            assert_topic_present_in_logs(block_execution, shadow_tx_topic, tx_count as u64);

            let total_priority_fees = U256::from(tx_count) * U256::from(DEFAULT_PRIORITY_FEE);
            let shadow_tx_cost = U256::from(tx_count);
            assert_balance_change(
                node,
                target_addr,
                initial_balance,
                shadow_tx_cost + total_priority_fees,
                false,
                "Target balance should be reduced by shadow tx amount plus priority fees",
            );
            assert_balance_change(
                node,
                ctx.block_producer_a.address(),
                initial_producer_balance,
                total_priority_fees,
                true,
                "Producer balance should increase by priority fees (as beneficiary)",
            );
            assert_nonce(
                node,
                ctx.block_producer_a.address(),
                0,
                "Producer nonce should not change",
            );
        }

        // 3. Priority fees go to miner/beneficiary (`block_producer_a`) when target/signer is different (`block_producer_b`).
        {
            let miner_address = ctx.block_producer_a.address();
            let target_address = ctx.block_producer_b.address();
            let initial_miner_balance = get_balance(&node.inner, miner_address);
            let initial_signer_balance = get_balance(&node.inner, target_address);

            let priority_fee_per_gas = 20_000_000_000_u128; // 20 Gwei
            let shadow_tx_pooled = sign_shadow_tx(
                stake(target_address),
                &ctx.block_producer_b,
                priority_fee_per_gas,
            )
            .await?;
            mine_block(node, vec![shadow_tx_pooled]).await?;

            let expected_priority_fee = U256::from(priority_fee_per_gas);
            assert_balance_change(
                node,
                miner_address,
                initial_miner_balance,
                expected_priority_fee,
                true,
                "Miner (block producer A) should receive priority fee",
            );
            assert_balance_change(
                node,
                target_address,
                initial_signer_balance,
                U256::ONE + expected_priority_fee,
                false,
                "Target/signer (block producer B) balance should decrease by stake amount plus priority fee",
            );
        }

        // 4. All target-bearing shadow tx types + fee-only (`unstake_debit`) + zero-fee `unpledge_refund` + exact tx order.
        // Use distinct targets for credit vs. debit variants so no two balance deltas can cancel out.
        {
            let beneficiary = ctx.block_producer_a.address();
            let debit_target = ctx.target_account.address();
            let unstake_target = ctx.normal_signer.address();
            let refund_target = Address::random();
            let initial_beneficiary_balance = get_balance(&node.inner, beneficiary);
            let initial_debit_balance = get_balance(&node.inner, debit_target);
            let initial_unstake_balance = get_balance(&node.inner, unstake_target);
            let refund_amount = U256::from(7_u64);

            let mut shadow_txs = Vec::new();
            let mut expected_tx_hashes = Vec::new();
            let mut total_expected_fee = U256::ZERO;

            let entries: [(ShadowTransaction, u128); 7] = [
                (stake(debit_target), 1_000_000_000_u128),
                (unstake(unstake_target), 2_000_000_000_u128),
                (pledge(debit_target), 3_000_000_000_u128),
                (unpledge(debit_target), 4_000_000_000_u128),
                (storage_fees(debit_target), 5_000_000_000_u128),
                (unstake_debit(debit_target), 6_000_000_000_u128),
                (unpledge_refund(refund_target, refund_amount), 0_u128),
            ];

            for (tx, fee) in entries {
                total_expected_fee += U256::from(fee);
                let pooled = sign_tx(tx.compose(1, fee), &ctx.block_producer_a).await;
                expected_tx_hashes.push(*pooled.hash());
                shadow_txs.push(pooled);
            }

            let block_payload = mine_block(node, shadow_txs).await?;
            let block_tx_hashes: Vec<_> = block_payload
                .block()
                .body()
                .transactions
                .iter()
                .map(|tx| *tx.hash())
                .collect();
            assert_eq!(
                block_tx_hashes, expected_tx_hashes,
                "All shadow tx types must appear in submitted order"
            );

            // Total fees: 1 + 2 + 3 + 4 + 5 + 6 + 0 = 21 Gwei
            assert_balance_change(
                node,
                beneficiary,
                initial_beneficiary_balance,
                total_expected_fee,
                true,
                "Beneficiary should receive all priority fees from transactions with targets",
            );

            // Debit target: -1 (stake) -1 (pledge) +0 (unpledge) -1 (storage) +0 (unstake_debit) = -3 wei, plus 19 Gwei fees.
            let debit_fees = U256::from(19_000_000_000_u128);
            assert_balance_change(
                node,
                debit_target,
                initial_debit_balance,
                U256::from(3_u64) + debit_fees,
                false,
                "Debit target should pay all debit principals (-3 wei) and its 19 Gwei priority fees",
            );

            // Unstake target: +1 wei (unstake refund) - 2 Gwei priority fee.
            assert_balance_change(
                node,
                unstake_target,
                initial_unstake_balance,
                U256::from(2_000_000_000_u128) - U256::ONE,
                false,
                "Unstake target should receive +1 wei refund minus 2 Gwei priority fee",
            );

            // Refund target: +7 wei (unpledge_refund) with 0 priority fee.
            assert_balance_change(
                node,
                refund_target,
                U256::ZERO,
                refund_amount,
                true,
                "Refund target should receive exact unpledge_refund amount with zero fee",
            );
        }

        Ok(())
    }

    async fn check_can_trace_normal_tx(
        node: &mut NodeHelperType<IrysEthereumNode>,
        ctx: &TestContext,
    ) -> eyre::Result<()> {
        let nonce = get_nonce(&node.inner, ctx.normal_signer.address());
        let normal_tx_hash = create_and_submit_normal_tx(
            node,
            nonce,
            U256::from(1000),
            1_000_000_000_u128,
            Address::random(),
            &ctx.normal_signer,
        )
        .await?;

        let payload = advance_block(node, vec![]).await?;
        assert_txs_in_block(
            &payload,
            &[normal_tx_hash],
            "expected regular tx to be included",
        );

        let debug_api = node.rpc.inner.debug_api();
        let res = debug_api
            .debug_trace_transaction(
                normal_tx_hash,
                alloy_rpc_types_trace::geth::GethDebugTracingOptions::new_tracer(
                    alloy_rpc_types_trace::geth::GethDebugBuiltInTracerType::CallTracer,
                ),
            )
            .await;

        assert!(res.is_ok(), "unexpected error tracing tx {:?}", res);
        Ok(())
    }

    #[test_log::test(tokio::test(flavor = "multi_thread", worker_threads = 2))]
    async fn long_single_node_shadow_tx_and_mempool_suite() -> eyre::Result<()> {
        let ctx = TestContext::new_single_node().await?;
        let (mut node, ctx) = ctx.get_single_node()?;

        check_external_users_cannot_submit_shadow_txs(&node, &ctx).await?;
        check_eip4844_txs_rejected_by_mempool(&node).await?;
        check_unpayable_shadow_tx_payload_is_invalid(&mut node, &ctx).await?;
        check_invalid_shadow_txs_skipped(&mut node, &ctx).await?;
        check_block_reward_rejects_priority_fee(&mut node, &ctx).await?;
        check_shadow_tx_ordering_and_receipts(&mut node, &ctx).await?;
        check_shadow_tx_balance_effects_and_priority_fees(&mut node, &ctx).await?;
        check_can_trace_normal_tx(&mut node, &ctx).await?;

        Ok(())
    }

    /// Irys has no EIP-7685 requests. A block with calls to the request predeploys (code present,
    /// Prague active) has an empty requests hash and is valid.
    #[test_log::test(tokio::test)]
    async fn long_request_predeploy_calls_give_empty_requests_hash() -> eyre::Result<()> {
        use alloy_consensus::TxEip1559;
        use alloy_eips::eip7002::{
            WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, WITHDRAWAL_REQUEST_PREDEPLOY_CODE,
        };
        use alloy_eips::eip7251::{
            CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, CONSOLIDATION_REQUEST_PREDEPLOY_CODE,
        };
        use alloy_eips::eip7685::EMPTY_REQUESTS_HASH;
        use alloy_genesis::GenesisAccount;
        use reth::providers::ReceiptProvider as _;

        let mut genesis = custom_chain().genesis.clone();
        genesis.config.prague_time = Some(0);
        for (address, code) in [
            (
                WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS,
                &WITHDRAWAL_REQUEST_PREDEPLOY_CODE,
            ),
            (
                CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS,
                &CONSOLIDATION_REQUEST_PREDEPLOY_CODE,
            ),
        ] {
            genesis.alloc.insert(
                address,
                GenesisAccount::default()
                    .with_nonce(Some(1))
                    .with_code(Some(code.clone())),
            );
        }

        let signer = EthereumWallet::from(Wallet::new(1).wallet_gen()[0].clone()).default_signer();
        let (mut nodes, _tasks, _) = setup_irys_reth(
            &[signer.address()],
            Arc::new(genesis.into()),
            false,
            eth_payload_attributes_with_beneficiary,
        )
        .await?;
        let mut node = nodes.remove(0);

        // withdrawal request: validator pubkey (48 bytes) + amount (8 bytes);
        // consolidation request: source pubkey (48 bytes) + target pubkey (48 bytes)
        let requests = [
            (WITHDRAWAL_REQUEST_PREDEPLOY_ADDRESS, 56),
            (CONSOLIDATION_REQUEST_PREDEPLOY_ADDRESS, 96),
        ];
        let mut tx_hashes = Vec::new();
        for (nonce, (predeploy, input_len)) in (0_u64..).zip(requests) {
            let tx = sign_tx(
                TxEip1559 {
                    chain_id: 1,
                    nonce,
                    gas_limit: 1_000_000,
                    max_fee_per_gas: 10_000_000_000,
                    max_priority_fee_per_gas: 1_000_000_000,
                    to: TxKind::Call(predeploy),
                    // Minimum request fee of the request predeploys (the excess is zero).
                    value: U256::from(1),
                    access_list: Default::default(),
                    input: vec![0xab; input_len].into(),
                },
                &signer,
            )
            .await;
            let outcome = node
                .inner
                .pool
                .add_transaction(TransactionOrigin::Local, tx)
                .await?;
            tx_hashes.push(outcome.hash);
        }

        let payload = advance_block(&mut node, vec![]).await?;

        assert_txs_in_block(&payload, &tx_hashes, "request predeploy calls");
        for hash in tx_hashes {
            let receipt = node
                .inner
                .provider
                .receipt_by_hash(hash)?
                .expect("receipt of included tx");
            assert!(
                receipt.success,
                "request predeploy call {hash} must succeed"
            );
        }
        assert_eq!(
            payload.block().header().requests_hash,
            Some(EMPTY_REQUESTS_HASH)
        );
        Ok(())
    }
}

#[cfg(any(feature = "test-utils", test))]
/// Test Utilities for Irys Reth node
pub mod test_utils {
    use super::*;
    use crate::shadow_tx::{ShadowTransaction, TransactionPacket};
    use alloy_consensus::EthereumTxEnvelope;
    use alloy_consensus::{SignableTransaction as _, TxEip1559, TxEip4844, TxLegacy};
    use alloy_genesis::Genesis;
    use alloy_network::EthereumWallet;
    use alloy_network::TxSigner;
    use alloy_primitives::Address;
    use alloy_primitives::{B256, FixedBytes, Signature};
    use alloy_primitives::{TxKind, U256};
    use alloy_rpc_types::engine::PayloadAttributes;
    use reth::providers::CanonStateSubscriptions;
    use reth_payload_primitives::PayloadBuilderAttributes as _;

    /// Default priority fee for shadow transactions in tests (1 Gwei)
    pub const DEFAULT_PRIORITY_FEE: u128 = 1_000_000_000;
    use reth::{
        api::PayloadAttributesBuilder,
        args::{DiscoveryArgs, NetworkArgs, RpcServerArgs},
        builder::{FullNode, NodeBuilder, NodeConfig, NodeHandle, rpc::RethRpcAddOns},
        providers::{AccountReader as _, BlockHashReader as _},
        rpc::api::eth::helpers::EthTransactions,
        tasks::Runtime,
    };
    use reth_e2e_test_utils::{NodeHelperType, node::NodeTestContext, wallet::Wallet};
    use reth_engine_local::LocalPayloadAttributesBuilder;
    use reth_primitives_traits::SignedTransaction as _;
    use reth_transaction_pool::{PoolTransaction as _, TransactionPool as _};
    use std::collections::HashSet;
    use std::sync::Arc;
    use tracing::{Level, span};

    /// Common setup for tests - creates wallets, nodes, and returns initialized context
    pub struct TestContext {
        pub nodes: Vec<NodeHelperType<IrysEthereumNode>>,
        pub block_producer_a: Arc<dyn TxSigner<Signature> + Send + Sync>,
        pub block_producer_b: Arc<dyn TxSigner<Signature> + Send + Sync>,
        pub normal_signer: Arc<dyn TxSigner<Signature> + Send + Sync>,
        pub target_account: Arc<dyn TxSigner<Signature> + Send + Sync>,
        pub genesis_blockhash: FixedBytes<32>,
        pub tasks: Runtime,
    }

    impl std::fmt::Debug for TestContext {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "TestContext")
        }
    }

    impl TestContext {
        pub async fn new() -> eyre::Result<Self> {
            Self::new_with_custom_attributes(eth_payload_attributes_with_beneficiary).await
        }

        pub async fn new_single_node() -> eyre::Result<Self> {
            Self::new_single_node_with_custom_attributes(eth_payload_attributes_with_beneficiary)
                .await
        }

        pub async fn new_with_custom_attributes(
            payload_attributes: impl Fn(u64, Address) -> IrysPayloadBuilderAttributes
            + Send
            + Sync
            + Clone
            + 'static,
        ) -> eyre::Result<Self> {
            Self::new_with_producers(2, payload_attributes).await
        }

        pub async fn new_single_node_with_custom_attributes(
            payload_attributes: impl Fn(u64, Address) -> IrysPayloadBuilderAttributes
            + Send
            + Sync
            + Clone
            + 'static,
        ) -> eyre::Result<Self> {
            Self::new_with_producers(1, payload_attributes).await
        }

        async fn new_with_producers(
            producer_count: usize,
            payload_attributes: impl Fn(u64, Address) -> IrysPayloadBuilderAttributes
            + Send
            + Sync
            + Clone
            + 'static,
        ) -> eyre::Result<Self> {
            let wallets = Wallet::new(4).wallet_gen();
            let block_producer_a = EthereumWallet::from(wallets[0].clone()).default_signer();
            let block_producer_b = EthereumWallet::from(wallets[1].clone()).default_signer();
            let normal_signer = EthereumWallet::from(wallets[2].clone()).default_signer();
            let target_account = EthereumWallet::from(wallets[3].clone()).default_signer();

            let all_producers = [block_producer_a.address(), block_producer_b.address()];
            let block_producer_addresses = &all_producers[..producer_count];
            let (nodes, tasks, ..) = setup_irys_reth(
                block_producer_addresses,
                custom_chain(),
                false,
                payload_attributes,
            )
            .await?;

            let genesis_blockhash = nodes
                .first()
                .unwrap()
                .inner
                .provider
                .consistent_provider()
                .unwrap()
                .block_hash(0)
                .unwrap()
                .unwrap();

            Ok(Self {
                tasks,
                nodes,
                block_producer_a,
                block_producer_b,
                normal_signer,
                target_account,
                genesis_blockhash,
            })
        }

        pub fn get_single_node(mut self) -> eyre::Result<(NodeHelperType<IrysEthereumNode>, Self)> {
            if self.nodes.is_empty() {
                return Err(eyre::eyre!("No nodes available"));
            }
            let node = self.nodes.remove(0);
            Ok((node, self))
        }

        pub fn get_two_nodes(
            mut self,
        ) -> eyre::Result<(
            (
                NodeHelperType<IrysEthereumNode>,
                NodeHelperType<IrysEthereumNode>,
            ),
            Self,
        )> {
            if self.nodes.len() < 2 {
                return Err(eyre::eyre!("Need at least 2 nodes"));
            }
            let second = self.nodes.pop().unwrap();
            let first = self.nodes.pop().unwrap();
            Ok(((first, second), self))
        }
    }

    /// Helper for creating and signing shadow transactions with configurable priority fee.
    pub async fn sign_shadow_tx(
        shadow_tx: ShadowTransaction,
        signer: &Arc<dyn TxSigner<Signature> + Send + Sync>,
        max_priority_fee_per_gas: u128,
    ) -> eyre::Result<EthPooledTransaction> {
        let shadow_tx_raw = shadow_tx.compose(1, max_priority_fee_per_gas);
        let shadow_pooled_tx = sign_tx(shadow_tx_raw, signer).await;
        Ok(shadow_pooled_tx)
    }

    /// Helper for creating and submitting normal transactions
    pub async fn create_and_submit_normal_tx(
        node: &mut NodeHelperType<IrysEthereumNode>,
        nonce: u64,
        value: U256,
        gas_price: u128,
        recipient: Address,
        signer: &Arc<dyn TxSigner<Signature> + Send + Sync>,
    ) -> eyre::Result<alloy_primitives::FixedBytes<32>> {
        let mut normal_tx_raw = TxLegacy {
            gas_limit: 99000,
            value,
            nonce,
            gas_price,
            chain_id: Some(1),
            input: vec![123].into(),
            to: TxKind::Call(recipient),
        };
        let signed_normal = signer.sign_transaction(&mut normal_tx_raw).await.unwrap();
        let normal_tx =
            EthereumTxEnvelope::<TxEip4844>::Legacy(normal_tx_raw.into_signed(signed_normal))
                .try_into_recovered()
                .unwrap();
        let normal_pooled_tx = EthPooledTransaction::new(normal_tx.clone(), 300);
        let outcome = node
            .inner
            .pool
            .add_transaction(
                reth_transaction_pool::TransactionOrigin::Local,
                normal_pooled_tx,
            )
            .await?;
        Ok(outcome.hash)
    }

    /// Helper for creating multiple normal transactions
    pub async fn create_and_submit_multiple_normal_txs(
        node: &mut NodeHelperType<IrysEthereumNode>,
        count: u64,
        start_nonce: u64,
        gas_price: u128,
        recipient: Address,
        signer: &Arc<dyn TxSigner<Signature> + Send + Sync>,
    ) -> eyre::Result<Vec<alloy_primitives::FixedBytes<32>>> {
        let mut tx_hashes = Vec::new();
        for i in 0..count {
            let tx_hash = create_and_submit_normal_tx(
                node,
                start_nonce + i,
                U256::from(1234_u64),
                gas_price,
                recipient,
                signer,
            )
            .await?;
            tx_hashes.push(tx_hash);
        }
        Ok(tx_hashes)
    }

    /// Helper for asserting transaction inclusion in blocks
    pub fn assert_txs_in_block(
        block_payload: &EthBuiltPayload,
        expected_txs: &[alloy_primitives::FixedBytes<32>],
        message: &str,
    ) {
        let block_txs: HashSet<_> = block_payload
            .block()
            .body()
            .transactions
            .iter()
            .map(|tx| *tx.hash())
            .collect();

        for tx_hash in expected_txs {
            assert!(
                block_txs.contains(tx_hash),
                "{message}: Transaction {tx_hash:?} not found in block"
            );
        }
    }

    /// Helper for asserting transaction exclusion from blocks
    pub fn assert_txs_not_in_block(
        block_payload: &EthBuiltPayload,
        excluded_txs: &[alloy_primitives::FixedBytes<32>],
        message: &str,
    ) {
        let block_txs: HashSet<_> = block_payload
            .block()
            .body()
            .transactions
            .iter()
            .map(|tx| *tx.hash())
            .collect();

        for tx_hash in excluded_txs {
            assert!(
                !block_txs.contains(tx_hash),
                "{message}: Transaction {tx_hash:?} should not be in block"
            );
        }
    }

    /// Helper for asserting transaction ordering in blocks
    pub fn assert_shadow_txs_before_normal_txs(
        block_payload: &EthBuiltPayload,
        shadow_txs: &[alloy_primitives::FixedBytes<32>],
        normal_txs: &[alloy_primitives::FixedBytes<32>],
    ) {
        let block_txs: Vec<_> = block_payload
            .block()
            .body()
            .transactions
            .iter()
            .map(|tx| *tx.hash())
            .collect();

        let mut last_shadow_tx_pos = 0;
        let mut first_normal_tx_pos = block_txs.len();

        for (pos, tx_hash) in block_txs.iter().enumerate() {
            if shadow_txs.contains(tx_hash) {
                last_shadow_tx_pos = last_shadow_tx_pos.max(pos);
            }
            if normal_txs.contains(tx_hash) {
                first_normal_tx_pos = first_normal_tx_pos.min(pos);
            }
        }

        assert!(
            last_shadow_tx_pos < first_normal_tx_pos,
            "Shadow transactions should appear before normal transactions. Last shadow: {last_shadow_tx_pos}, First normal: {first_normal_tx_pos}"
        );
    }

    /// Helper for asserting balance changes
    #[track_caller]
    pub fn assert_balance_change(
        node: &NodeHelperType<IrysEthereumNode>,
        address: Address,
        initial_balance: U256,
        expected_change: U256,
        is_increment: bool,
        message: &str,
    ) {
        let final_balance = get_balance(&node.inner, address);
        let expected_balance = if is_increment {
            initial_balance + expected_change
        } else {
            initial_balance - expected_change
        };

        assert_eq!(
            final_balance, expected_balance,
            "{message}: Expected balance {expected_balance}, got {final_balance}"
        );
    }

    /// Helper for asserting nonce values
    pub fn assert_nonce(
        node: &NodeHelperType<IrysEthereumNode>,
        address: Address,
        expected_nonce: u64,
        message: &str,
    ) {
        let actual_nonce = get_nonce(&node.inner, address);
        assert_eq!(
            actual_nonce, expected_nonce,
            "{message}: Expected nonce {expected_nonce}, got {actual_nonce}"
        );
    }

    /// Helper for block mining and validation
    pub async fn mine_block(
        node: &mut NodeHelperType<IrysEthereumNode>,
        shadow_txs: Vec<EthPooledTransaction>,
    ) -> eyre::Result<EthBuiltPayload> {
        let block_payload = advance_block(node, shadow_txs).await?;
        Ok(block_payload)
    }

    /// Helper for block mining and validation
    pub async fn mine_block_and_validate(
        node: &mut NodeHelperType<IrysEthereumNode>,
        shadow_txs: Vec<EthPooledTransaction>,
        expected_normal_txs: &[alloy_primitives::FixedBytes<32>],
    ) -> eyre::Result<EthBuiltPayload> {
        let expected_shadow_tx_hashes = shadow_txs.iter().map(|tx| *tx.hash()).collect::<Vec<_>>();
        let block_payload = advance_block(node, shadow_txs).await?;

        assert_txs_in_block(
            &block_payload,
            &expected_shadow_tx_hashes,
            "Shadow transactions",
        );
        assert_txs_in_block(&block_payload, expected_normal_txs, "Normal transactions");

        if !expected_shadow_tx_hashes.is_empty() && !expected_normal_txs.is_empty() {
            assert_shadow_txs_before_normal_txs(
                &block_payload,
                &expected_shadow_tx_hashes,
                expected_normal_txs,
            );
        }

        Ok(block_payload)
    }

    /// - prepare a new payload with shadow txs via attributes
    /// - DOES NOT update the forkchoice
    pub async fn prepare_block(
        node: &mut NodeHelperType<IrysEthereumNode>,
        shadow_txs: Vec<EthPooledTransaction>,
    ) -> Result<EthBuiltPayload, eyre::Error> {
        node.payload.timestamp += 1;
        // Get base attributes from generator
        let base_attributes = (node.payload.attributes_generator)(node.payload.timestamp);
        // Create attributes with shadow_txs included
        let attributes = IrysPayloadBuilderAttributes {
            inner: base_attributes.inner,
            id: base_attributes.id,
            shadow_txs,
        };
        node.payload
            .payload_builder
            .send_new_payload(attributes.clone())
            .await
            .unwrap()?;
        node.payload.expect_attr_event(attributes.clone()).await?;
        node.payload
            .wait_for_built_payload(attributes.payload_id())
            .await;
        let payload = node.payload.expect_built_payload().await?;
        node.submit_payload(payload.clone()).await?;
        Ok(payload)
    }

    pub async fn advance_block(
        node: &mut NodeHelperType<IrysEthereumNode>,
        shadow_txs: Vec<EthPooledTransaction>,
    ) -> Result<EthBuiltPayload, eyre::Error> {
        let payload = prepare_block(node, shadow_txs).await?;
        node.update_forkchoice(payload.block().hash(), payload.block().hash())
            .await?;

        Ok(payload)
    }

    pub async fn advance_blocks(
        node: &mut NodeHelperType<IrysEthereumNode>,
        shadow_txs: Vec<Vec<ShadowTransaction>>,
        signer: &Arc<dyn alloy_network::TxSigner<Signature> + Send + Sync>,
    ) -> Result<Vec<EthBuiltPayload>, eyre::Error> {
        let mut block_payloads = Vec::new();

        for shadow_txs_raw in shadow_txs {
            let mut shadow_txs = Vec::new();
            for shadow_tx in shadow_txs_raw {
                // Use the shadow tx directly since metadata fields are removed
                let updated_shadow_tx = match &shadow_tx {
                    ShadowTransaction::V1 {
                        packet,
                        solution_hash,
                    } => ShadowTransaction::new_v1(packet.clone(), *solution_hash),
                };

                // Block rewards must have 0 priority fee, others can use default
                let priority_fee = match &shadow_tx {
                    ShadowTransaction::V1 { packet, .. } => match packet {
                        TransactionPacket::BlockReward(_) => 0,
                        TransactionPacket::UnstakeDebit(_)
                        | TransactionPacket::Stake(_)
                        | TransactionPacket::StorageFees(_)
                        | TransactionPacket::Pledge(_)
                        | TransactionPacket::Unpledge(_)
                        | TransactionPacket::UnpledgeRefund(_)
                        | TransactionPacket::TermFeeReward(_)
                        | TransactionPacket::IngressProofReward(_)
                        | TransactionPacket::PermFeeRefund(_)
                        | TransactionPacket::UnstakeRefund(_)
                        | TransactionPacket::UpdateRewardAddress(_) => DEFAULT_PRIORITY_FEE,
                    },
                };

                let shadow_tx = sign_shadow_tx(updated_shadow_tx, signer, priority_fee).await?;
                shadow_txs.push(shadow_tx);
            }

            let block_payload = advance_block(node, shadow_txs).await?;
            block_payloads.push(block_payload);
        }

        Ok(block_payloads)
    }

    /// Compose a shadow tx for unstaking.
    pub fn unstake(address: Address) -> ShadowTransaction {
        ShadowTransaction::new_v1(
            TransactionPacket::UnstakeRefund(shadow_tx::BalanceIncrement {
                amount: U256::ONE,
                target: address,
                irys_ref: alloy_primitives::FixedBytes::ZERO,
            }),
            alloy_primitives::FixedBytes::ZERO,
        )
    }

    /// Compose a shadow tx for unstake-debit (fee-only via priority fee).
    pub fn unstake_debit(address: Address) -> ShadowTransaction {
        ShadowTransaction::new_v1(
            TransactionPacket::UnstakeDebit(shadow_tx::UnstakeDebit {
                target: address,
                irys_ref: alloy_primitives::FixedBytes::ZERO,
            }),
            alloy_primitives::FixedBytes::ZERO,
        )
    }

    /// Compose a shadow tx for block reward.
    pub fn block_reward() -> ShadowTransaction {
        ShadowTransaction::new_v1(
            TransactionPacket::BlockReward(shadow_tx::BlockRewardIncrement { amount: U256::ONE }),
            alloy_primitives::FixedBytes::ZERO,
        )
    }

    /// Compose a shadow tx for staking.
    pub fn stake(address: Address) -> ShadowTransaction {
        ShadowTransaction::new_v1(
            TransactionPacket::Stake(shadow_tx::BalanceDecrement {
                amount: U256::ONE,
                target: address,
                irys_ref: alloy_primitives::FixedBytes::ZERO,
            }),
            alloy_primitives::FixedBytes::ZERO,
        )
    }

    /// Compose a shadow tx for storage fees.
    pub fn storage_fees(address: Address) -> ShadowTransaction {
        ShadowTransaction::new_v1(
            TransactionPacket::StorageFees(shadow_tx::BalanceDecrement {
                amount: U256::ONE,
                target: address,
                irys_ref: alloy_primitives::FixedBytes::ZERO,
            }),
            alloy_primitives::FixedBytes::ZERO,
        )
    }

    /// Compose a shadow tx for pledge.
    pub fn pledge(address: Address) -> ShadowTransaction {
        ShadowTransaction::new_v1(
            TransactionPacket::Pledge(shadow_tx::BalanceDecrement {
                amount: U256::ONE,
                target: address,
                irys_ref: alloy_primitives::FixedBytes::ZERO,
            }),
            alloy_primitives::FixedBytes::ZERO,
        )
    }

    /// Compose a shadow tx for unpledge (fee-only via priority fee).
    pub fn unpledge(address: Address) -> ShadowTransaction {
        ShadowTransaction::new_v1(
            TransactionPacket::Unpledge(shadow_tx::UnpledgeDebit {
                target: address,
                irys_ref: alloy_primitives::FixedBytes::ZERO,
            }),
            alloy_primitives::FixedBytes::ZERO,
        )
    }

    /// Compose a shadow tx for unpledge refund (epoch-only; zero priority fee expected).
    pub fn unpledge_refund(address: Address, amount: U256) -> ShadowTransaction {
        ShadowTransaction::new_v1(
            TransactionPacket::UnpledgeRefund(shadow_tx::BalanceIncrement {
                amount,
                target: address,
                irys_ref: alloy_primitives::FixedBytes::ZERO,
            }),
            alloy_primitives::FixedBytes::ZERO,
        )
    }

    /// Assert that a log topic is present in block execution receipts at least `desired_repetitions` times.
    pub fn assert_topic_present_in_logs(
        block_execution: reth::providers::ExecutionOutcome,
        storage_fees_topic: [u8; 32],
        desired_repetitions: u64,
    ) {
        let receipts = &block_execution.receipts;
        let mut storage_fees_receipt_count = 0;
        for block_receipt in receipts {
            for receipt in block_receipt {
                if receipt.logs.iter().any(|log| {
                    log.data
                        .topics()
                        .iter()
                        .any(|topic| topic == storage_fees_topic)
                }) {
                    storage_fees_receipt_count += 1;
                }
            }
        }
        assert!(
            storage_fees_receipt_count >= desired_repetitions,
            "Expected at least {desired_repetitions} receipts, found {storage_fees_receipt_count}",
        );
    }

    /// Get the balance of an address from a node.
    pub fn get_balance<N, AddOns>(
        node: &FullNode<N, AddOns>,
        addr: Address,
    ) -> alloy_primitives::Uint<256, 4>
    where
        N: FullNodeComponents<Provider: CanonStateSubscriptions>,
        AddOns: RethRpcAddOns<N, EthApi: EthTransactions>,
        N::Types: NodeTypes<Primitives: reth::api::NodePrimitives>,
    {
        node.provider
            .basic_account(&addr)
            .map(|account_info| account_info.map_or(U256::ZERO, |acc| acc.balance))
            .unwrap_or_else(|err| {
                tracing::warn!("Failed to get signer_b balance: {}", err);
                U256::ZERO
            })
    }

    /// Get the nonce of an address from a node.
    pub fn get_nonce<N, AddOns>(node: &FullNode<N, AddOns>, addr: Address) -> u64
    where
        N: FullNodeComponents<Provider: CanonStateSubscriptions>,
        AddOns: RethRpcAddOns<N, EthApi: EthTransactions>,
        N::Types: NodeTypes<Primitives: reth::api::NodePrimitives>,
    {
        node.provider
            .basic_account(&addr)
            .map(|account_info| account_info.map_or(0, |acc| acc.nonce))
            .unwrap_or_else(|err| {
                tracing::warn!("Failed to get nonce: {}", err);
                0
            })
    }

    /// Sign a legacy transaction with the provided signer.
    pub async fn sign_tx_legacy(
        mut tx_raw: TxLegacy,
        new_signer: &Arc<dyn alloy_network::TxSigner<Signature> + Send + Sync>,
    ) -> EthPooledTransaction<alloy_consensus::EthereumTxEnvelope<TxEip4844>> {
        let signed_tx = new_signer.sign_transaction(&mut tx_raw).await.unwrap();
        let tx = alloy_consensus::EthereumTxEnvelope::Legacy(tx_raw.into_signed(signed_tx))
            .try_into_recovered()
            .unwrap();

        EthPooledTransaction::new(tx, 300)
    }

    /// Sign an EIP-1559 transaction with the provided signer.
    pub async fn sign_tx(
        mut tx_raw: TxEip1559,
        new_signer: &Arc<dyn alloy_network::TxSigner<Signature> + Send + Sync>,
    ) -> EthPooledTransaction<alloy_consensus::EthereumTxEnvelope<TxEip4844>> {
        let signed_tx = new_signer.sign_transaction(&mut tx_raw).await.unwrap();
        let tx = alloy_consensus::EthereumTxEnvelope::Eip1559(tx_raw.into_signed(signed_tx))
            .try_into_recovered()
            .unwrap();

        EthPooledTransaction::new(tx, 300)
    }

    /// Returns a custom chain spec for testing.
    pub fn custom_chain() -> Arc<ChainSpec> {
        let custom_genesis = r#"
{
  "config": {
    "chainId": 1,
    "homesteadBlock": 0,
    "daoForkSupport": true,
    "eip150Block": 0,
    "eip155Block": 0,
    "eip158Block": 0,
    "byzantiumBlock": 0,
    "constantinopleBlock": 0,
    "petersburgBlock": 0,
    "istanbulBlock": 0,
    "muirGlacierBlock": 0,
    "berlinBlock": 0,
    "londonBlock": 0,
    "arrowGlacierBlock": 0,
    "grayGlacierBlock": 0,
    "shanghaiTime": 0,
    "cancunTime": 0,
    "terminalTotalDifficulty": "0x0",
    "terminalTotalDifficultyPassed": true
  },
  "nonce": "0x0",
  "timestamp": "0x0",
  "extraData": "0x00",
  "gasLimit": "0x1c9c380",
  "difficulty": "0x0",
  "mixHash": "0x0000000000000000000000000000000000000000000000000000000000000000",
  "coinbase": "0x0000000000000000000000000000000000000000",
  "alloc": {
    "0x14dc79964da2c08b23698b3d3cc7ca32193d9955": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x15d34aaf54267db7d7c367839aaf71a00a2c6a65": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x1cbd3b2770909d4e10f157cabc84c7264073c9ec": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x23618e81e3f5cdf7f54c3d65f7fbc0abf5b21e8f": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x2546bcd3c84621e976d8185a91a922ae77ecec30": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x3c44cdddb6a900fa2b585dd299e03d12fa4293bc": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x70997970c51812dc3a010c7d01b50e0d17dc79c8": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x71be63f3384f5fb98995898a86b02fb2426c5788": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x8626f6940e2eb28930efb4cef49b2d1f2c9c1199": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x90f79bf6eb2c4f870365e785982e1f101e93b906": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x976ea74026e726554db657fa54763abd0c3a0aa9": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x9965507d1a55bcc2695c58ba16fb37d819b0a4dc": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0x9c41de96b2088cdc640c6182dfcf5491dc574a57": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0xa0ee7a142d267c1f36714e4a8f75612f20a79720": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0xbcd4042de499d14e55001ccbb24a551f3b954096": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0xbda5747bfd65f08deb54cb465eb87d40e51b197e": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0xcd3b766ccdd6ae721141f452c550ca635964ce71": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0xdd2fd4581271e230360230f9337d5c0430bf44c0": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0xdf3e18d64bc6a983f673ab319ccae4f1a57c7097": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266": {
      "balance": "0xd3c21bcecceda1000000"
    },
    "0xfabb0ac9d68b0b445fb7357272ff202c5651694a": {
      "balance": "0xd3c21bcecceda1000000"
    }
  },
  "number": "0x0"
}
"#;
        let genesis: Genesis = serde_json::from_str(custom_genesis).unwrap();
        Arc::new(genesis.into())
    }

    /// Returns payload attributes for a given timestamp.
    pub fn eth_payload_attributes(timestamp: u64) -> IrysPayloadBuilderAttributes {
        let rpc_attributes = IrysPayloadAttributes {
            inner: PayloadAttributes {
                timestamp,
                prev_randao: B256::ZERO,
                suggested_fee_recipient: Address::ZERO,
                withdrawals: Some(vec![]),
                parent_beacon_block_root: Some(B256::ZERO),
            },
            shadow_txs: vec![],
        };
        IrysPayloadBuilderAttributes::try_new(B256::ZERO, rpc_attributes, 0)
            .expect("IrysPayloadBuilderAttributes::try_new is infallible")
    }

    /// Returns payload attributes with a custom beneficiary address.
    pub fn eth_payload_attributes_with_beneficiary(
        timestamp: u64,
        beneficiary: Address,
    ) -> IrysPayloadBuilderAttributes {
        let rpc_attributes = IrysPayloadAttributes {
            inner: PayloadAttributes {
                timestamp,
                prev_randao: B256::ZERO,
                suggested_fee_recipient: beneficiary,
                withdrawals: Some(vec![]),
                parent_beacon_block_root: Some(B256::ZERO),
            },
            shadow_txs: vec![],
        };
        IrysPayloadBuilderAttributes::try_new(B256::ZERO, rpc_attributes, 0)
            .expect("IrysPayloadBuilderAttributes::try_new is infallible")
    }

    /// Returns payload attributes for a given timestamp and parent block hash.
    pub fn eth_payload_attributes_with_parent(
        timestamp: u64,
        parent_block_hash: B256,
    ) -> IrysPayloadBuilderAttributes {
        let rpc_attributes = IrysPayloadAttributes {
            inner: PayloadAttributes {
                timestamp,
                prev_randao: B256::ZERO,
                suggested_fee_recipient: Address::ZERO,
                withdrawals: Some(vec![]),
                parent_beacon_block_root: Some(B256::ZERO),
            },
            shadow_txs: vec![],
        };
        IrysPayloadBuilderAttributes::try_new(parent_block_hash, rpc_attributes, 0)
            .expect("IrysPayloadBuilderAttributes::try_new is infallible")
    }

    /// Launches and connects multiple Irys+reth nodes for integration tests.
    ///
    /// # Arguments
    /// - `num_nodes`: Addresses for allowed shadow tx origins (one per node)
    /// - `chain_spec`: Chain spec to use
    /// - `is_dev`: Whether to run in dev mode
    /// - `attributes_generator`: Function to generate payload attributes
    ///
    /// # Returns
    /// - `Vec<NodeHelperType<IrysEthereumNode>>`: Test node handles
    /// - `Runtime`: Runtime for async tasks
    /// - `Wallet`: Default wallet for test accounts
    pub async fn setup_irys_reth(
        num_nodes: &[Address],
        chain_spec: Arc<<IrysEthereumNode as NodeTypes>::ChainSpec>,
        is_dev: bool,
        attributes_generator: impl Fn(u64, Address) -> <<IrysEthereumNode as NodeTypes>::Payload as PayloadTypes>::PayloadBuilderAttributes + Send + Sync + Clone + 'static,
    ) -> eyre::Result<(Vec<NodeHelperType<IrysEthereumNode>>, Runtime, Wallet)>
    where
        LocalPayloadAttributesBuilder<<IrysEthereumNode as NodeTypes>::ChainSpec>:
            PayloadAttributesBuilder<
                <<IrysEthereumNode as NodeTypes>::Payload as PayloadTypes>::PayloadAttributes,
            >,
    {
        let tasks = Runtime::test();

        let network_config = NetworkArgs {
            discovery: DiscoveryArgs {
                disable_discovery: true,
                ..DiscoveryArgs::default()
            },
            ..NetworkArgs::default()
        };

        // Create nodes and peer them
        let mut nodes: Vec<NodeTestContext<_, _>> = Vec::with_capacity(num_nodes.len());

        for (idx, producer) in num_nodes.iter().enumerate() {
            let mut node_config = NodeConfig::new(chain_spec.clone())
                .with_network(network_config.clone())
                .with_unused_ports()
                .with_rpc(RpcServerArgs::default().with_unused_ports().with_http())
                .set_dev(is_dev);
            // Reth's default `engine.cross_block_cache_size` is 4 GiB per node,
            // which the payload processor allocates proportionally to once it
            // starts executing payloads — so every test that mines even one
            // block paid ~2.3 GB peak RSS for cache the test never used. A
            // small cap fits any test's working set and drops per-test RSS by
            // ~10×; we measured 2.3 GB → 226 MB on a single-block mining test.
            node_config.engine.cross_block_cache_size = 64;

            let span = span!(Level::INFO, "node", idx);
            let _enter = span.enter();

            let NodeHandle {
                node,
                node_exit_future: _,
            } = NodeBuilder::new(node_config.clone())
                .testing_node(tasks.clone())
                .node(IrysEthereumNode)
                .launch()
                .await?;

            // Create a closure that passes the producer address
            let node_attributes_generator = {
                let attributes_generator = attributes_generator.clone();
                let producer_address = *producer;
                move |timestamp| attributes_generator(timestamp, producer_address)
            };

            let mut node = NodeTestContext::new(node, node_attributes_generator).await?;

            // Connect each node in a chain.
            if let Some(previous_node) = nodes.last_mut() {
                previous_node.connect(&mut node).await;
            }

            // Connect last node with the first if there are more than two
            if idx + 1 == num_nodes.len()
                && num_nodes.len() > 2
                && let Some(first_node) = nodes.first_mut()
            {
                node.connect(first_node).await;
            }

            nodes.push(node);
        }

        Ok((
            nodes,
            tasks,
            Wallet::default().with_chain_id(chain_spec.chain().into()),
        ))
    }
}
