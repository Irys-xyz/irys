# General chain configuration notes

## EVM - Gas Limit

The genesis block has a gas limit of 30 million (`reth.gas_limit`). The block producer raises the limit in small steps to the target of 36 million (`reth.max_gas_limit`). Validation rejects a block with a higher limit.\
As the network matures, we plan to increase this maximum up to 60+ million gas per block. An increase needs a hardfork activation. There is currently no per-transaction gas limit, the only effective gas limit is that enforced by the block.\
The gas limit is configured here: [crates/types/src/config/consensus.rs](../../crates/types/src/config/consensus.rs)
