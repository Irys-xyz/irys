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

use crate::config::consensus::{GenesisConfig, GenesisEvmState, IrysRethConfig};
use crate::hardfork_config::{Cascade, IrysHardforkConfig};
use crate::{
    DataLedger, DataTransactionLedger, H256, H256List, IrysBlockHeader, IrysBlockHeaderV1,
    IrysSignature, PoaData, U256 as IrysU256, UnixTimestampMs, VDFLimiterInfo,
    partition::PartitionHash,
};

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

/// Builds the unsigned genesis block header.
///
/// `cascade` must be `Some` only when the Cascade hardfork is active at the
/// genesis timestamp — callers filter via `IrysHardforkConfig::cascade_at`.
/// When present, the OneYear and ThirtyDay term ledgers are included in the
/// genesis header.
pub fn build_unsigned_irys_genesis_block(
    config: &GenesisConfig,
    evm_block_hash: B256,
    number_of_ingress_proofs_total: u8,
    cascade: Option<&Cascade>,
) -> eyre::Result<IrysBlockHeader> {
    let mut data_ledgers = vec![
        DataTransactionLedger {
            ledger_id: DataLedger::Publish.into(),
            tx_root: H256::zero(),
            tx_ids: H256List::new(),
            total_chunks: 0,
            expires: None,
            proofs: None,
            required_proof_count: Some(number_of_ingress_proofs_total),
        },
        DataTransactionLedger {
            ledger_id: DataLedger::Submit.into(),
            tx_root: H256::zero(),
            tx_ids: H256List::new(),
            total_chunks: 0,
            expires: None,
            proofs: None,
            required_proof_count: None,
        },
    ];
    // Include OneYear/ThirtyDay ledgers when Cascade is active at genesis.
    // The caller passes the cascade config only in that case (filtered via
    // IrysHardforkConfig::cascade_at against the resolved genesis timestamp).
    if let Some(cascade) = cascade {
        data_ledgers.push(DataTransactionLedger {
            ledger_id: DataLedger::OneYear.into(),
            tx_root: H256::zero(),
            tx_ids: H256List::new(),
            total_chunks: 0,
            expires: Some(cascade.one_year_epoch_length),
            proofs: None,
            required_proof_count: None,
        });
        data_ledgers.push(DataTransactionLedger {
            ledger_id: DataLedger::ThirtyDay.into(),
            tx_root: H256::zero(),
            tx_ids: H256List::new(),
            total_chunks: 0,
            expires: Some(cascade.thirty_day_epoch_length),
            proofs: None,
            required_proof_count: None,
        });
    }
    Ok(IrysBlockHeader::V1(IrysBlockHeaderV1 {
        block_hash: H256::zero(),
        signature: IrysSignature::default(),
        height: 0,
        diff: IrysU256::from(0),
        cumulative_diff: IrysU256::from(0),
        solution_hash: H256::zero(),
        last_diff_timestamp: UnixTimestampMs::from_millis(0),
        previous_solution_hash: H256::zero(),
        last_epoch_hash: config.last_epoch_hash,
        chunk_hash: H256::zero(),
        previous_block_hash: H256::zero(),
        previous_cumulative_diff: IrysU256::from(0),
        poa: PoaData {
            partition_chunk_offset: 0,
            partition_hash: PartitionHash::zero(),
            chunk: None,
            ledger_id: None,
            tx_path: None,
            data_path: None,
        },
        reward_address: config.reward_address,
        reward_amount: IrysU256::from(0),
        miner_address: config.miner_address,
        timestamp: UnixTimestampMs::from_millis(config.timestamp_millis),
        system_ledgers: vec![],
        data_ledgers,
        evm_block_hash,
        vdf_limiter_info: VDFLimiterInfo {
            output: H256::zero(),
            global_step_number: 0,
            seed: config.vdf_seed,
            next_seed: config.vdf_next_seed.unwrap_or(config.vdf_seed),
            prev_output: H256::zero(),
            last_step_checkpoints: H256List::new(),
            steps: H256List::new(),
            vdf_difficulty: None,
            next_vdf_difficulty: None,
        },
        oracle_irys_price: config.genesis_price,
        ema_irys_price: config.genesis_price,
        treasury: IrysU256::zero(),
    }))
}

#[cfg(test)]
mod tests {
    use super::{build_unsigned_irys_genesis_block, irys_chain_spec};
    use crate::config::consensus::{
        ConsensusConfig, GenesisConfig, GenesisEvmState, IrysRethConfig,
    };
    use crate::hardfork_config::Cascade;
    use crate::{
        Amount, DataLedger, Decimal, H256, IrysAddress, IrysBlockHeader, Signable as _,
        UnixTimestamp, UnixTimestampMs,
    };
    use alloy_primitives::B256;
    use alloy_rlp::{Decodable as _, Encodable as _};
    use std::collections::BTreeMap;

    fn test_genesis_config() -> GenesisConfig {
        GenesisConfig {
            timestamp_millis: 0,
            miner_address: IrysAddress::ZERO,
            reward_address: IrysAddress::ZERO,
            last_epoch_hash: H256::zero(),
            vdf_seed: H256::zero(),
            vdf_next_seed: None,
            genesis_price: Amount::token(Decimal::new(15, 2)).expect("valid token amount"),
            initial_packed_partitions: None,
        }
    }

    #[test]
    fn genesis_publish_ledger_requires_configured_proof_count() -> eyre::Result<()> {
        let block = build_unsigned_irys_genesis_block(&test_genesis_config(), B256::ZERO, 5, None)?;
        let ledger_proof_counts: Vec<_> = block
            .data_ledgers
            .iter()
            .map(|ledger| (ledger.ledger_id, ledger.required_proof_count))
            .collect();
        assert_eq!(
            ledger_proof_counts
                .iter()
                .find(|(id, _)| *id == u32::from(DataLedger::Publish))
                .map(|(_, count)| *count),
            Some(Some(5))
        );
        assert!(
            ledger_proof_counts
                .iter()
                .filter(|(id, _)| *id != u32::from(DataLedger::Publish))
                .all(|(_, count)| count.is_none())
        );
        Ok(())
    }

    #[test]
    fn genesis_block_has_two_data_ledgers() -> eyre::Result<()> {
        let config = test_genesis_config();
        let block = build_unsigned_irys_genesis_block(&config, B256::ZERO, 5, None)?;
        assert_eq!(block.data_ledgers.len(), 2);
        let submit_ledger = block
            .data_ledgers
            .iter()
            .find(|l| l.ledger_id == u32::from(DataLedger::Submit))
            .expect("submit ledger should exist");
        assert_eq!(submit_ledger.required_proof_count, None);
        Ok(())
    }

    #[test]
    fn mainnet_genesis_empty_data_ledgers_preserve_encoding() -> eyre::Result<()> {
        let config = ConsensusConfig::mainnet();
        let timestamp = UnixTimestamp::from_secs(
            u64::try_from(config.genesis.timestamp_millis / 1000)
                .expect("mainnet genesis timestamp fits in seconds"),
        );
        let reth_chain_spec = irys_chain_spec(
            config.chain_id,
            &config.reth,
            &config.hardforks,
            timestamp.as_secs(),
        )?;
        let mut block = build_unsigned_irys_genesis_block(
            &config.genesis,
            reth_chain_spec.genesis_hash(),
            config
                .hardforks
                .number_of_ingress_proofs_total_at(timestamp),
            config.hardforks.cascade_at(timestamp),
        )?;
        block.timestamp = UnixTimestampMs::from_millis(config.genesis.timestamp_millis);
        block.last_diff_timestamp = UnixTimestampMs::from_millis(config.genesis.timestamp_millis);

        assert_eq!(block.data_ledgers.len(), 2);
        for (ledger, expected_id) in block
            .data_ledgers
            .iter()
            .zip([DataLedger::Publish, DataLedger::Submit])
        {
            assert_eq!(ledger.ledger_id, u32::from(expected_id));
            assert!(ledger.tx_ids.is_empty());
            assert_eq!(ledger.tx_root, H256::zero());
            assert_eq!(ledger.total_chunks, 0);
            assert!(ledger.proofs.is_none());
        }

        let mut encoded = Vec::new();
        block.encode(&mut encoded);
        let mut encoded_slice = encoded.as_slice();
        let decoded = IrysBlockHeader::decode(&mut encoded_slice)?;
        assert!(encoded_slice.is_empty());
        assert_eq!(decoded, block);

        // The unsigned mainnet header signing preimage is consensus-frozen.
        assert_eq!(
            H256(block.signature_hash()),
            H256::from_base58("26zRCnE9qZyFeK1GkNEaU3kMzXbAgH4KjqXrdwhL66mv") // spellchecker:disable-line
        );
        Ok(())
    }

    #[test]
    fn test_genesis_block_with_active_cascade_has_four_ledgers() {
        // The activation timestamp no longer gates the builder — the caller
        // passes the cascade config only when it is active at genesis.
        let cascade = Cascade {
            activation_timestamp: UnixTimestamp::from_secs(1000),
            one_year_epoch_length: 365,
            thirty_day_epoch_length: 30,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        };
        let block = build_unsigned_irys_genesis_block(
            &ConsensusConfig::testing().genesis,
            B256::ZERO,
            2,
            Some(&cascade),
        )
        .unwrap();
        assert_eq!(block.data_ledgers.len(), 4);
        assert_eq!(block.data_ledgers[0].ledger_id, DataLedger::Publish as u32);
        assert_eq!(block.data_ledgers[1].ledger_id, DataLedger::Submit as u32);
        assert_eq!(block.data_ledgers[2].ledger_id, DataLedger::OneYear as u32);
        assert_eq!(
            block.data_ledgers[3].ledger_id,
            DataLedger::ThirtyDay as u32
        );
        assert_eq!(block.data_ledgers[2].expires, Some(365));
        assert_eq!(block.data_ledgers[3].expires, Some(30));
        assert!(block.data_ledgers[2].proofs.is_none());
        assert!(block.data_ledgers[3].required_proof_count.is_none());
    }

    #[test]
    fn test_genesis_block_without_cascade_has_two_ledgers() {
        let block = build_unsigned_irys_genesis_block(
            &ConsensusConfig::testing().genesis,
            B256::ZERO,
            2,
            None,
        )
        .unwrap();
        assert_eq!(block.data_ledgers.len(), 2);
        assert_eq!(block.data_ledgers[0].ledger_id, DataLedger::Publish as u32);
        assert_eq!(block.data_ledgers[1].ledger_id, DataLedger::Submit as u32);
    }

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
