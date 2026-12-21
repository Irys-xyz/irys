//! Payload component configuration for the Ethereum node.
//! Original impl: https://github.com/paradigmxyz/reth/blob/2b283ae83f6c68b4c851206f8cd01491f63bb608/crates/ethereum/node/src/payload.rs#L19

use alloy_primitives::Bytes;
use reth_chainspec::{EthChainSpec as _, EthereumHardforks};
use reth_ethereum_engine_primitives::EthBuiltPayload;
use reth_ethereum_payload_builder::EthereumBuilderConfig;
use reth_ethereum_primitives::EthPrimitives;
use reth_evm::ConfigureEvm;
use reth_node_api::{FullNodeTypes, NodeTypes, PrimitivesTy};
use reth_node_builder::{
    BuilderContext, PayloadBuilderConfig as _, PayloadTypes, components::PayloadBuilderBuilder,
};
use reth_transaction_pool::{EthPooledTransaction, TransactionPool};

use crate::{IrysPayloadAttributes, IrysPayloadBuilderAttributes};

/// A basic ethereum payload service.
#[derive(Clone, Debug, Default)]
pub struct IrysPayloadBuilderBuilder;

impl<Types, Node, Pool, Evm> PayloadBuilderBuilder<Node, Pool, Evm> for IrysPayloadBuilderBuilder
where
    Types: NodeTypes<ChainSpec: EthereumHardforks, Primitives = EthPrimitives>,
    Node: FullNodeTypes<Types = Types>,
    Pool: TransactionPool<Transaction = EthPooledTransaction> + Unpin + 'static,
    Evm: ConfigureEvm<
            Primitives = PrimitivesTy<Types>,
            NextBlockEnvCtx = reth_evm::NextBlockEnvAttributes,
        > + 'static,
    Types::Payload: PayloadTypes<
            BuiltPayload = EthBuiltPayload,
            PayloadAttributes = IrysPayloadAttributes,
            PayloadBuilderAttributes = IrysPayloadBuilderAttributes,
        >,
{
    type PayloadBuilder = crate::payload::IrysPayloadBuilder<Pool, Node::Provider, Evm>;

    async fn build_payload_builder(
        self,
        ctx: &BuilderContext<Node>,
        pool: Pool,
        evm_config: Evm,
    ) -> eyre::Result<Self::PayloadBuilder> {
        let conf = ctx.payload_builder_config();
        let chain = ctx.chain_spec().chain();
        let gas_limit = conf.gas_limit_for(chain);

        Ok(crate::payload::IrysPayloadBuilder::new(
            ctx.provider().clone(),
            pool,
            evm_config,
            EthereumBuilderConfig::new()
                .with_gas_limit(gas_limit)
                .with_extra_data(Bytes::new()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pin `EthereumBuilderConfig::new()` defaults so an upstream Reth change
    /// to `extra_data` or `max_blobs_per_block` cannot silently alter built blocks.
    #[test]
    fn pinned_ethereum_builder_config_defaults() {
        let cfg = EthereumBuilderConfig::new();
        assert_eq!(cfg.extra_data, Bytes::new());
        assert_eq!(cfg.max_blobs_per_block, None);
        assert_eq!(cfg.desired_gas_limit, 30_000_000);
        assert!(cfg.await_payload_on_missing);
    }
}
