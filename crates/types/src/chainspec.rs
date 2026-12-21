//! Irys-specific hardfork utilities and ChainSpec helpers.
//!
//! ## Adding new hardforks
//! 1. Add an entry to the `hardfork!()` macro call. This creates an enum entry.
//! 2. Add the hardfork parameters to `IrysHardforkConfig` in `hardfork_config.rs`
//! 3. If this hardfork maps to any Ethereum hardforks, add a corresponding entry to `ethereum_hardfork_mapping()`

use std::sync::Arc;

use alloy_eips::BlobScheduleBlobParams;
use alloy_genesis::{ChainConfig, Genesis};
use alloy_primitives::{Address, B256, U256};
#[cfg(feature = "db")]
use reth_chainspec::{
    BaseFeeParams, BaseFeeParamsKind, Chain, ChainHardforks, ChainSpec, EthereumHardfork,
    ForkCondition, hardfork, make_genesis_header,
};
use reth_primitives_traits::SealedHeader;

use crate::config::consensus::{GenesisEvmState, IrysRethConfig};
use crate::hardfork_config::IrysHardforkConfig;

hardfork!(
    #[derive(serde::Serialize, serde::Deserialize)]
    IrysHardfork { Frontier, Aurora }
);

/// Hardfork schedule wrapper used across Irys components.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IrysChainHardforks {
    inner: ChainHardforks,
}

impl IrysChainHardforks {
    /// Create a new hardfork schedule from the Irys hardfork configuration.
    pub fn new(config: &IrysHardforkConfig) -> Self {
        let mut hardforks = ChainHardforks::default();
        let mut forks = vec![
            // frontier always enabled from timestamp 0
            (IrysHardfork::Frontier, ForkCondition::ZERO_TIMESTAMP),
        ];

        // Conditionally add Aurora hardfork if configured
        if let Some(ref fork) = config.aurora {
            forks.push((
                IrysHardfork::Aurora,
                ForkCondition::Timestamp(fork.activation_timestamp.as_secs()),
            ));
        }

        for (fork, condition) in forks {
            hardforks.insert(fork, condition);
            for (corresponding_eth_hf, fork_condition) in fork.ethereum_hardfork_mapping() {
                hardforks.insert(*corresponding_eth_hf, *fork_condition);
            }
        }

        Self { inner: hardforks }
    }

    /// Returns a reference to the underlying [`ChainHardforks`].
    pub fn as_chain_hardforks(&self) -> &ChainHardforks {
        &self.inner
    }

    /// Consumes the wrapper and returns the underlying [`ChainHardforks`].
    pub fn into_chain_hardforks(self) -> ChainHardforks {
        self.inner
    }

    /// Returns a mutable reference to the inner [`ChainHardforks`].
    pub fn inner_mut(&mut self) -> &mut ChainHardforks {
        &mut self.inner
    }
}

impl IrysHardfork {
    /// Find which relevant Ethereum hardforks (for evm compatibility) are enabled by a given irys hardfork
    pub fn ethereum_hardfork_mapping(&self) -> &'static [(EthereumHardfork, ForkCondition)] {
        match self {
            Self::Frontier => &[
                (EthereumHardfork::Frontier, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::Homestead, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::Dao, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::Tangerine, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::SpuriousDragon, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::Byzantium, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::Constantinople, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::Petersburg, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::Istanbul, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::MuirGlacier, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::Berlin, ForkCondition::ZERO_BLOCK),
                (EthereumHardfork::London, ForkCondition::ZERO_BLOCK),
                // PoW -> PoS hardfork; allows us to properly use the Engine API to drive consensus
                (
                    EthereumHardfork::Paris,
                    ForkCondition::TTD {
                        activation_block_number: 0,
                        fork_block: Some(0),
                        total_difficulty: U256::ZERO,
                    },
                ),
                // all hardforks after Paris use timestamps
                (EthereumHardfork::Shanghai, ForkCondition::ZERO_TIMESTAMP),
                (EthereumHardfork::Cancun, ForkCondition::ZERO_TIMESTAMP),
                (EthereumHardfork::Prague, ForkCondition::ZERO_TIMESTAMP),
            ],
            Self::Aurora => &[],
        }
    }
}

/// Build a reth `ChainSpec` from Irys configuration.
pub fn irys_chain_spec(
    chain_id: u64,
    reth_config: &IrysRethConfig,
    hardforks: &IrysHardforkConfig,
    timestamp: u64,
) -> eyre::Result<Arc<ChainSpec>> {
    /// Prune delete limit (matches Ethereum mainnet)
    const MAINNET_PRUNE_DELETE_LIMIT: usize = 20000;

    // Build hardfork schedule from Irys hardfork config
    let chain_hardforks = IrysChainHardforks::new(hardforks);

    // Genesis EVM state is specified either inline (`alloc`) or by a pinned
    // state root (loaded out-of-band via `init-state`). These are mutually
    // exclusive by construction (see `GenesisEvmState`).
    let (alloc, pinned_state_root) = match &reth_config.genesis_evm_state {
        GenesisEvmState::Alloc(alloc) => (alloc.clone(), None),
        GenesisEvmState::StateRoot(root) => (Default::default(), Some(*root)),
    };

    // Construct Genesis internally with sensible defaults
    // All Ethereum hardfork fields default to None (we manage hardforks separately)
    let genesis = Genesis {
        config: ChainConfig {
            chain_id,
            // All hardfork fields default to None - Irys manages hardforks via IrysChainHardforks
            ..Default::default()
        },
        gas_limit: reth_config.gas_limit,
        alloc,
        timestamp,
        nonce: 0,
        difficulty: U256::ZERO,
        mix_hash: B256::ZERO,
        coinbase: Address::ZERO,
        extra_data: Default::default(),
        // These fields should always be None for genesis
        base_fee_per_gas: None,
        excess_blob_gas: None,
        blob_gas_used: None,
        number: None,
        parent_hash: None,
    };

    let mut genesis_header = make_genesis_header(&genesis, &chain_hardforks.inner);
    // When the genesis state is supplied out-of-band via `init-state`, the dumped
    // state root is pinned here so that init-state, the genesis node, and peers
    // all reconstruct the identical genesis header (and thus genesis block hash).
    if let Some(state_root) = pinned_state_root {
        genesis_header.state_root = state_root;
    }
    let header_hash = genesis_header.hash_slow();

    let chainspec = ChainSpec {
        chain: Chain::from_id(chain_id),
        genesis,
        paris_block_and_final_difficulty: Some((0, U256::from(0))),
        hardforks: chain_hardforks.inner,
        deposit_contract: None,
        base_fee_params: BaseFeeParamsKind::Constant(BaseFeeParams::ethereum()),
        prune_delete_limit: MAINNET_PRUNE_DELETE_LIMIT,
        genesis_header: SealedHeader::new(genesis_header, header_hash),
        // Blobs are useful for when other L2s will be built on top of irys, so irys can be treated as a data availability layer
        // But it requires irys to gossip blob sidecars.
        blob_params: BlobScheduleBlobParams::mainnet(),
    };

    Ok(Arc::new(chainspec))
}

#[cfg(test)]
mod tests {
    use super::irys_chain_spec;
    use crate::config::consensus::{ConsensusConfig, GenesisEvmState, IrysRethConfig};
    use alloy_primitives::B256;
    use std::collections::BTreeMap;

    /// A pinned `GenesisEvmState::StateRoot` (e.g. an `init-state` dump root)
    /// must be reflected in the genesis header so a booting node reconstructs
    /// the same genesis block that `init-state` wrote — instead of re-deriving
    /// the root from an inline `alloc`.
    #[test]
    fn pinned_genesis_state_root_overrides_header_root() {
        let consensus = ConsensusConfig::testing();
        let hardforks = consensus.hardforks.clone();
        let gas_limit = consensus.reth.gas_limit;

        // Baseline: empty inline alloc -> empty-state-trie genesis root.
        let inline = IrysRethConfig {
            gas_limit,
            max_gas_limit: consensus.reth.max_gas_limit,
            genesis_evm_state: GenesisEvmState::Alloc(BTreeMap::new()),
        };
        let inline_spec = irys_chain_spec(1, &inline, &hardforks, 0).unwrap();

        // Pin a state root that differs from the empty-trie root.
        let pinned = B256::repeat_byte(0xAB);
        let pinned_cfg = IrysRethConfig {
            gas_limit,
            max_gas_limit: consensus.reth.max_gas_limit,
            genesis_evm_state: GenesisEvmState::StateRoot(pinned),
        };
        let pinned_spec = irys_chain_spec(1, &pinned_cfg, &hardforks, 0).unwrap();

        assert_eq!(pinned_spec.genesis_header.state_root, pinned);
        assert_ne!(pinned_spec.genesis_hash(), inline_spec.genesis_hash());
    }

    /// Operators configure a state-preserving reset by pinning the dumped root
    /// in TOML, so the `StateRoot` variant must round-trip through the config.
    #[test]
    fn state_root_variant_toml_roundtrip() {
        let toml = "\
gas_limit = 30000000

[genesis_evm_state]
state_root = \"0x1111111111111111111111111111111111111111111111111111111111111111\"
";
        let cfg: IrysRethConfig = toml::from_str(toml).unwrap();
        assert_eq!(cfg.genesis_state_root(), Some(B256::repeat_byte(0x11)));
        assert!(cfg.alloc().is_none());
    }

    /// Pin Alloy / Reth default EIP-1559 gas limit, base fee params, and EIP-7892
    /// blob schedule so upstream upgrades cannot silently drift consensus parameters.
    #[test]
    fn pinned_upstream_chainspec_defaults() {
        use alloy_eips::{
            BlobScheduleBlobParams,
            eip1559::{BaseFeeParams, ETHEREUM_BLOCK_GAS_LIMIT_30M},
            eip7840::BlobParams,
        };

        assert_eq!(ETHEREUM_BLOCK_GAS_LIMIT_30M, 30_000_000);

        let base_fee = BaseFeeParams::ethereum();
        assert_eq!(base_fee.max_change_denominator, 8);
        assert_eq!(base_fee.elasticity_multiplier, 2);

        let blobs = BlobScheduleBlobParams::mainnet();
        assert_eq!(
            blobs.cancun,
            BlobParams {
                target_blob_count: 3,
                max_blob_count: 6,
                update_fraction: 3_338_477,
                min_blob_fee: 1,
                max_blobs_per_tx: 6,
                blob_base_cost: 0,
            }
        );
        assert_eq!(
            blobs.prague,
            BlobParams {
                target_blob_count: 6,
                max_blob_count: 9,
                update_fraction: 5_007_716,
                min_blob_fee: 1,
                max_blobs_per_tx: 9,
                blob_base_cost: 0,
            }
        );
        assert_eq!(
            blobs.osaka,
            BlobParams {
                target_blob_count: 6,
                max_blob_count: 9,
                update_fraction: 5_007_716,
                min_blob_fee: 1,
                max_blobs_per_tx: 6,
                blob_base_cost: 8_192,
            }
        );
        assert!(blobs.scheduled.is_empty());
    }

    /// Pin every consensus-relevant genesis header field and the exact genesis block hash
    /// produced by `irys_chain_spec` (via Reth's `make_genesis_header`) for a fixed config.
    #[test]
    fn pinned_irys_chain_spec_genesis_header_and_hash() {
        use alloy_eips::eip1559::ETHEREUM_BLOCK_GAS_LIMIT_30M;
        use alloy_primitives::{Address, B64, Bloom, Bytes, U256, b256};

        let consensus = ConsensusConfig::testing();
        let reth_cfg = IrysRethConfig {
            gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
            max_gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
            genesis_evm_state: GenesisEvmState::Alloc(BTreeMap::new()),
        };
        let spec = irys_chain_spec(1270, &reth_cfg, &consensus.hardforks, 0).unwrap();
        let header = spec.genesis_header.header();

        assert_eq!(header.parent_hash, B256::ZERO);
        assert_eq!(
            header.ommers_hash,
            b256!("0x1dcc4de8dec75d7aab85b567b6ccd41ad312451b948a7413f0a142fd40d49347")
        );
        assert_eq!(header.beneficiary, Address::ZERO);
        assert_eq!(
            header.state_root,
            b256!("0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421")
        );
        assert_eq!(
            header.transactions_root,
            b256!("0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421")
        );
        assert_eq!(
            header.receipts_root,
            b256!("0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421")
        );
        assert_eq!(header.logs_bloom, Bloom::ZERO);
        assert_eq!(header.difficulty, U256::ZERO);
        assert_eq!(header.number, 0);
        assert_eq!(header.gas_limit, 30_000_000);
        assert_eq!(header.gas_used, 0);
        assert_eq!(header.timestamp, 0);
        assert_eq!(header.extra_data, Bytes::new());
        assert_eq!(header.mix_hash, B256::ZERO);
        assert_eq!(header.nonce, B64::ZERO);
        assert_eq!(header.base_fee_per_gas, Some(1_000_000_000));
        assert_eq!(
            header.withdrawals_root,
            Some(b256!(
                "0x56e81f171bcc55a6ff8345e692c0f86e5b48e01b996cadc001622fb5e363b421"
            ))
        );
        assert_eq!(header.blob_gas_used, Some(0));
        assert_eq!(header.excess_blob_gas, Some(0));
        assert_eq!(header.parent_beacon_block_root, Some(B256::ZERO));
        assert_eq!(
            header.requests_hash,
            Some(b256!(
                "0xe3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
            ))
        );

        assert_eq!(
            spec.genesis_hash(),
            b256!("0x053651de1bc19978a3cbb4d999a67e40c667942f9bacd899d30b77120013f5ca")
        );
    }
}
