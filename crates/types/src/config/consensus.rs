use crate::hardfork_config::{
    Activation, Aurora, Borealis, Cascade, Delta, Echo, EmaRules, EmaSampling, Fission,
    FrontierParams, IrysHardforkConfig,
};
use crate::storage_pricing::{PRECISION_SCALE, ReplicaCount, mul_div};
use crate::{
    H256, IrysAddress,
    storage_pricing::{
        Amount,
        phantoms::{
            CostPerChunk, CostPerChunkDurationAdjusted, CostPerGb, DecayRate, Irys, IrysPrice,
            Percentage, Usd,
        },
    },
};
use crate::{UnixTimestamp, serde_utils, unix_timestamp_string_serde};
use alloy_core::hex::FromHex as _;
use alloy_eips::eip1559::{ETHEREUM_BLOCK_GAS_LIMIT_30M, ETHEREUM_BLOCK_GAS_LIMIT_36M};
use alloy_genesis::GenesisAccount;
use alloy_primitives::{Address, B256, U256};
use eyre::Result;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde::de::value::StringDeserializer;
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, hash::Hasher, path::PathBuf};

/// # Consensus Configuration
///
/// Defines the core parameters that govern the Irys network consensus rules.
/// These parameters determine how the network operates, including pricing,
/// storage requirements, and data validation mechanisms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConsensusConfig {
    /// Unique identifier for the blockchain network
    pub chain_id: u64,

    /// Reth-specific configuration
    pub reth: IrysRethConfig,

    /// Settings for the transaction memory pool
    pub mempool: MempoolConsensusConfig,

    /// Controls how mining difficulty adjusts over time
    pub difficulty_adjustment: DifficultyAdjustmentConfig,

    /// Defines the acceptable range of token price fluctuation between consecutive blocks
    /// This helps prevent price manipulation and ensures price stability
    #[serde(
        deserialize_with = "serde_utils::percentage_amount",
        serialize_with = "serde_utils::serializes_percentage_amount"
    )]
    pub token_price_safe_range: Amount<Percentage>,

    /// Genesis-specific config values
    pub genesis: GenesisConfig,

    /// Expected genesis hash (when joining existing networks)
    #[serde(default)]
    pub expected_genesis_hash: Option<H256>,

    /// The annual cost in USD for storing 1GB of data on the Irys network
    /// Used as the foundation for calculating storage fees
    #[serde(
        deserialize_with = "serde_utils::token_amount",
        serialize_with = "serde_utils::serializes_token_amount"
    )]
    pub annual_cost_per_gb: Amount<(CostPerGb, Usd)>,

    /// Annual rate at which storage costs are expected to decrease
    /// Accounts for technological improvements making storage cheaper over time
    #[serde(
        deserialize_with = "serde_utils::percentage_amount",
        serialize_with = "serde_utils::serializes_percentage_amount"
    )]
    pub decay_rate: Amount<DecayRate>,

    /// Configuration for the Verifiable Delay Function used in consensus
    pub vdf: VdfConsensusConfig,

    /// Configuration for block rewards
    pub block_reward_config: BlockRewardConfig,

    /// Size of each data chunk in bytes
    pub chunk_size: u64,

    /// Segments per chunk in the data tree (spec §2). A power of two, 1 to 256, dividing `chunk_size`.
    /// Defaults to 4 KiB segments at the standard chunk size (see `default_segments_per_chunk`).
    #[serde(default = "default_segments_per_chunk")]
    pub segments_per_chunk: u32,

    /// Defines how many blocks must pass before a block is marked as finalized
    pub block_migration_depth: u32,

    /// Number of blocks to retain in the block tree from chain head
    pub block_tree_depth: u64,

    /// Number of chunks that make up a single partition
    pub num_chunks_in_partition: u64,

    /// Number of chunks that can be recalled in each partition by a mining step
    pub num_chunks_in_recall_range: u64,

    /// Number of replica partitions in each storage slot (all data ledgers)
    pub num_partitions_per_slot: ReplicaCount,

    /// Packing iteration count for partitions assigned before Fission.
    ///
    /// Epoch replay stamps those partitions with this count. A storage-module
    /// file with no recorded count is backfilled from it. Do not change this
    /// value on a live chain. The packed bytes and the historical PoA of every
    /// pre-Fission partition depend on it. A later fork stores its own count,
    /// for example `Fission.entropy_packing_iterations`.
    pub entropy_packing_iterations: u32,

    /// Cache management configuration
    pub epoch: EpochConfig,

    /// Configuration for Exponential Moving Average price calculations
    pub ema: EmaConfig,

    /// Hardfork configuration with parameters for each fork.
    pub hardforks: IrysHardforkConfig,

    /// Enable full ingress proof verification against actual chunks during block validation.
    /// When enabled, nodes will reconstruct the data_root from locally available chunks and
    /// verify ingress proofs, enforcing data availability at validation time.
    /// Defaults to `false` to preserve current behavior.
    #[serde(default = "default_disable_full_ingress_proof_validation")]
    pub enable_full_ingress_proof_validation: bool,

    /// Target number of years data should be preserved on the network
    /// Determines long-term storage pricing and incentives
    pub safe_minimum_number_of_years: u64,

    /// Fee required to stake a mining address in Irys tokens
    ///
    /// Changing `stake_value`, `pledge_base_value` or `pledge_decay` on a live chain
    /// needs a hardfork gate. Validation prices every commitment with the current
    /// values, including the copy an epoch block must list again, and refunds use
    /// them too. An ungated change rejects old blocks on replay, can leave no valid
    /// epoch block, and refunds a different amount than the user paid.
    #[serde(
        deserialize_with = "serde_utils::token_amount",
        serialize_with = "serde_utils::serializes_token_amount"
    )]
    pub stake_value: Amount<Irys>,

    /// Base fee required for pledging a partition in Irys tokens
    #[serde(
        deserialize_with = "serde_utils::token_amount",
        serialize_with = "serde_utils::serializes_token_amount"
    )]
    pub pledge_base_value: Amount<Irys>,

    /// Decay rate for pledge fees - subsequent pledges become cheaper
    #[serde(
        deserialize_with = "serde_utils::percentage_amount",
        serialize_with = "serde_utils::serializes_percentage_amount"
    )]
    pub pledge_decay: Amount<Percentage>,

    /// This is the fee that is used for immediate tx inclusion fees:
    /// miner receives: `tx.term_fee * immediate_tx_inclusion_reward_percent`
    ///
    /// Before Delta each ingress proof also gets this share of `tx.term_fee`. From Delta the
    /// ingress proofs share a pool of `tx.term_fee * Delta::ingress_proof_reward_pool_percent`.
    /// See `ingress_proof_reward_pool_at`.
    ///
    /// Both of these reward distribution mechanisms are opaque to the user,
    /// the user will only ever see `term_fee` and `perm_fee`.
    #[serde(
        deserialize_with = "serde_utils::percentage_amount",
        serialize_with = "serde_utils::serializes_percentage_amount"
    )]
    pub immediate_tx_inclusion_reward_percent: Amount<Percentage>,

    /// Minimum term fee in USD that must be paid for term storage
    /// If calculated fee is below this threshold, it will be rounded up
    #[serde(
        deserialize_with = "serde_utils::token_amount",
        serialize_with = "serde_utils::serializes_token_amount"
    )]
    pub minimum_term_fee_usd: Amount<(CostPerChunkDurationAdjusted, Usd)>,

    /// Maximum future drift
    #[serde(
        default = "default_max_future_timestamp_drift_millis",
        deserialize_with = "serde_utils::u128_millis_from_u64",
        serialize_with = "serde_utils::u128_millis_to_u64"
    )]
    /// Tolerance for future block timestamps due to clock drift (ms)
    pub max_future_timestamp_drift_millis: u128,
}

/// Default for `max_future_timestamp_drift_millis` when the field is not
/// present in the provided TOML. This keeps legacy configurations working.
fn default_max_future_timestamp_drift_millis() -> u128 {
    15_000
}

/// Default for `enable_full_ingress_proof_validation` when the field is not
/// present in the provided TOML. This preserves current behavior.
fn default_disable_full_ingress_proof_validation() -> bool {
    false
}

/// Segment size a config gets when it omits `segments_per_chunk`.
pub const DEFAULT_SEGMENT_SIZE: u64 = 4 * 1024;

/// `segments_per_chunk` for a config that omits it: 4 KiB segments at the standard
/// 256 KiB chunk, so 64.
///
/// Intent: configs written before the data tree geometry existed (custom consensus
/// blocks in deployed config files) keep loading, with the segment size the presets
/// use. A serde default cannot read `chunk_size`, so the value is fixed for the
/// standard chunk. A config with another chunk size that omits the field gets 64 and
/// fails `Config::validate` if 64 does not divide its chunk, rather than loading with
/// some other segment size. The default is a plain value, so omitting the field and
/// writing 64 give the same consensus config hash.
fn default_segments_per_chunk() -> u32 {
    u32::try_from(ConsensusConfig::CHUNK_SIZE / DEFAULT_SEGMENT_SIZE)
        .expect("256 KiB / 4 KiB fits in u32")
}

/// # Consensus Configuration Source
///
/// Specifies where the node should obtain its consensus rules from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub enum ConsensusOptions {
    /// Load consensus configuration from a file at the specified path
    Path(PathBuf),

    /// Use predefined testnet consensus parameters
    Testnet,

    /// Use predefined testing consensus parameters
    Testing,

    /// Use predefined mainnet consensus parameters
    Mainnet,

    /// Use custom consensus parameters defined elsewhere
    Custom(ConsensusConfig),
}

impl ConsensusOptions {
    pub fn extend_genesis_accounts(
        &mut self,
        accounts: impl IntoIterator<Item = (IrysAddress, GenesisAccount)>,
    ) {
        let config = self.get_mut();
        config
            .reth
            .extend_accounts(accounts.into_iter().map(|a| (a.0.into(), a.1)));
    }

    pub fn get_mut(&mut self) -> &mut ConsensusConfig {
        let Self::Custom(config) = self else {
            panic!("only support mutating custom configs");
        };

        config
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BlockRewardConfig {
    #[serde(
        deserialize_with = "serde_utils::token_amount",
        serialize_with = "serde_utils::serializes_token_amount"
    )]
    /// The total number of tokens emitted by inflation
    pub inflation_cap: Amount<Irys>,
    /// The number of seconds in each emission half life, determines inflation curve
    pub half_life_secs: u64,
}

/// Specifies the genesis EVM state.
///
/// `Alloc` and `StateRoot` are mutually exclusive *by construction*: a network's
/// genesis EVM state is described **either** by an inline account allocation
/// **or** by a pinned state root — never both.
///
/// Rule for both variants: the genesis state must not hold an empty account (nonce 0, balance 0,
/// no code) at the EIP-7002 or EIP-7251 request predeploy address
/// (`0x00000961Ef480Eb55e80D19ad83579A64c007002`, `0x0000BBdDc7CE488642fb579F8B00f3a590007251`).
/// Irys makes no post-block system call to those addresses, so such an account stays in state. An
/// executor that makes the Ethereum system calls deletes it at block 1 (EIP-161) and gets a
/// different state root.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GenesisEvmState {
    /// Inline account allocations (address -> balance/code/storage). Use when
    /// the genesis state is small enough to embed directly in config.
    Alloc(BTreeMap<Address, GenesisAccount>),
    /// Pinned genesis EVM state root. Use when the genesis state is loaded
    /// out-of-band via `init-state` from a state dump (too large for `alloc`).
    /// The dumped root must be a pinned consensus value so that every node — the
    /// one that ran `init-state`, the genesis node, and peers — reconstructs the
    /// identical genesis header instead of re-deriving the root from `alloc`.
    StateRoot(B256),
}

impl Default for GenesisEvmState {
    fn default() -> Self {
        Self::Alloc(BTreeMap::new())
    }
}

/// # Reth Configuration
///
/// Minimal configuration needed for reth integration.
/// The full `alloy_genesis::Genesis` is constructed at runtime from these fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IrysRethConfig {
    /// Gas limit for genesis block (defaults to Ethereum 30M)
    #[serde(default = "default_gas_limit")]
    pub gas_limit: u64,

    /// The highest EVM gas limit that a block can have, at every height. The block producer moves
    /// the gas limit from the genesis value to this value.
    ///
    /// Do not set this below the gas limit of an existing chain: validation then rejects its old
    /// blocks and each possible next block.
    ///
    /// TODO: remove this maximum from block validation after the update to Reth 2.5 or later.
    /// Those versions check a gas limit above twice the parent's before they execute the block.
    /// Older versions check it only after execution. Without the maximum, more blocks are valid,
    /// so the removal needs a hardfork activation.
    #[serde(default = "default_max_gas_limit")]
    pub max_gas_limit: u64,

    /// How the genesis EVM state is specified — inline `alloc` or a pinned state
    /// root. Defaults to an empty inline allocation.
    #[serde(default)]
    pub genesis_evm_state: GenesisEvmState,
}

fn default_gas_limit() -> u64 {
    ETHEREUM_BLOCK_GAS_LIMIT_30M
}

fn default_max_gas_limit() -> u64 {
    ETHEREUM_BLOCK_GAS_LIMIT_36M
}

impl IrysRethConfig {
    /// The inline genesis allocation, or `None` when the genesis state is pinned
    /// via a state root.
    pub fn alloc(&self) -> Option<&BTreeMap<Address, GenesisAccount>> {
        match &self.genesis_evm_state {
            GenesisEvmState::Alloc(alloc) => Some(alloc),
            GenesisEvmState::StateRoot(_) => None,
        }
    }

    /// The pinned genesis EVM state root, or `None` when the genesis state is
    /// specified inline via `alloc`.
    pub fn genesis_state_root(&self) -> Option<B256> {
        match &self.genesis_evm_state {
            GenesisEvmState::StateRoot(root) => Some(*root),
            GenesisEvmState::Alloc(_) => None,
        }
    }

    /// Mutable access to the inline genesis allocation.
    ///
    /// Panics if the genesis state is pinned via a state root, since inline
    /// allocations and a pinned state root are mutually exclusive.
    pub fn alloc_mut(&mut self) -> &mut BTreeMap<Address, GenesisAccount> {
        match &mut self.genesis_evm_state {
            GenesisEvmState::Alloc(alloc) => alloc,
            GenesisEvmState::StateRoot(_) => {
                panic!("cannot mutate `alloc`: genesis state is pinned via a state root")
            }
        }
    }

    /// Extend the genesis allocations with additional accounts
    pub fn extend_accounts(
        &mut self,
        accounts: impl IntoIterator<Item = (Address, GenesisAccount)>,
    ) {
        self.alloc_mut().extend(accounts);
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GenesisConfig {
    /// The timestamp in milliseconds used for the genesis block
    #[serde(
        deserialize_with = "serde_utils::u128_millis_from_u64",
        serialize_with = "serde_utils::u128_millis_to_u64"
    )]
    pub timestamp_millis: u128,

    /// Address that signs the genesis block
    pub miner_address: IrysAddress,

    /// Address that receives the genesis block reward
    pub reward_address: IrysAddress,

    /// The initial last_epoch_hash used by the genesis block
    pub last_epoch_hash: H256,

    /// The initial VDF seed used by the genesis block
    /// Must be explicitly set for deterministic VDF output at genesis.
    pub vdf_seed: H256,

    /// The initial next VDF seed used after the first reset boundary.
    /// If not set in config, defaults to the same value as `vdf_seed`.
    #[serde(default)]
    pub vdf_next_seed: Option<H256>,

    /// The initial price of the Irys token at genesis in USD
    /// Sets the baseline for all future pricing calculations
    #[serde(
        deserialize_with = "serde_utils::token_amount",
        serialize_with = "serde_utils::serializes_token_amount"
    )]
    pub genesis_price: Amount<(IrysPrice, Usd)>,

    /// Number of fully packed partitions to use for initial difficulty
    /// calculation at genesis. Used by `genesis_builder::initial_packed_partitions_from_config`
    /// with fallback chain: this field > `epoch.num_capacity_partitions` > total pledges.
    ///
    /// Set this explicitly for custom networks or tests requiring exact genesis difficulty.
    /// If unset, the builder falls back to other consensus values.
    ///
    /// `skip_serializing_if` preserves the legacy canonical representation when
    /// this optional value is unset. See [`ConsensusConfig::keccak256_hash`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_packed_partitions: Option<f64>,
}

impl PartialEq for GenesisConfig {
    fn eq(&self, other: &Self) -> bool {
        self.timestamp_millis == other.timestamp_millis
            && self.miner_address == other.miner_address
            && self.reward_address == other.reward_address
            && self.last_epoch_hash == other.last_epoch_hash
            && self.vdf_seed == other.vdf_seed
            && self.vdf_next_seed == other.vdf_next_seed
            && self.genesis_price == other.genesis_price
            && self.initial_packed_partitions.map(f64::to_bits)
                == other.initial_packed_partitions.map(f64::to_bits)
    }
}

impl Eq for GenesisConfig {}

impl std::hash::Hash for GenesisConfig {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.timestamp_millis.hash(state);
        self.miner_address.hash(state);
        self.reward_address.hash(state);
        self.last_epoch_hash.hash(state);
        self.vdf_seed.hash(state);
        self.vdf_next_seed.hash(state);
        self.genesis_price.hash(state);
        self.initial_packed_partitions.map(f64::to_bits).hash(state);
    }
}

/// # Epoch Configuration
///
/// Controls the timing and parameters for network epochs.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct EpochConfig {
    /// Scaling factor for the capacity projection curve
    /// Affects how network capacity is calculated and projected
    pub capacity_scalar: u64,

    /// Number of blocks in a single epoch
    pub num_blocks_in_epoch: u64,

    /// Number of epochs before a submit ledger partition expires
    pub submit_ledger_epoch_length: u64,

    /// Optional configuration for capacity provisioning at genesis
    pub num_capacity_partitions: Option<u64>,

    /// Number of epochs before a publish ledger partition expires.
    /// `None` = never expire (mainnet). `Some(n)` = expire after n epochs (testnet).
    /// `skip_serializing_if` preserves the legacy canonical representation for
    /// mainnet when this optional value is unset. See
    /// [`ConsensusConfig::keccak256_hash`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub publish_ledger_epoch_length: Option<u64>,
}

/// # EMA (Exponential Moving Average) Configuration
///
/// Controls how token prices are smoothed over time to reduce volatility.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EmaConfig {
    /// Number of blocks between EMA price recalculations
    /// Lower values make prices more responsive, higher values provide more stability
    pub price_adjustment_interval: u64,
}

/// # VDF (Verifiable Delay Function) Configuration
///
/// Settings for the time-delay proof mechanism used in consensus.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct VdfConsensusConfig {
    /// VDF reset frequency in global steps
    /// Formula: blocks_between_resets × vdf_steps_per_block
    /// Example: 50 blocks × 12 steps = 600 global steps
    /// At 12s/block target, resets occur every ~10 minutes
    pub reset_frequency: usize,

    /// Maximum number of threads to use for parallel VDF verification
    /// This is part of the NodeConfig
    // pub parallel_verification_thread_limit: usize,

    /// Number of checkpoints to include in each VDF step
    pub num_checkpoints_in_vdf_step: usize,

    /// Minimum number of steps to store in FIFO VecDeque to allow for network forks
    pub max_allowed_vdf_fork_steps: u64,

    /// Target number of SHA-1 operations per second for VDF calibration
    pub sha_1s_difficulty: u64,
}

/// # Difficulty Adjustment Configuration
///
/// Controls how mining difficulty changes over time to maintain target block times.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DifficultyAdjustmentConfig {
    /// Target time between blocks in seconds
    pub block_time: u64,

    /// Number of blocks between difficulty adjustments
    pub difficulty_adjustment_interval: u64,

    /// Maximum factor by which difficulty can increase in a single adjustment
    pub max_difficulty_adjustment_factor: Decimal,

    /// Minimum factor by which difficulty can decrease in a single adjustment
    pub min_difficulty_adjustment_factor: Decimal,
}

/// # Mempool Configuration
///
/// Controls how unconfirmed transactions are managed before inclusion in blocks.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MempoolConsensusConfig {
    /// Maximum number of data transactions that can be included in a single block.
    /// Counts the term ledgers (Submit, OneYear, ThirtyDay). The Publish ledger
    /// has its own cap.
    pub max_data_txs_per_block: u64,

    /// Maximum number of transactions in the Publish ledger of one block.
    #[serde(default = "default_max_publish_txs_per_block")]
    pub max_publish_txs_per_block: u64,

    /// Maximum size of a single data transaction, expressed in chunks.
    /// A data tx is rejected (at mempool ingress and consensus prevalidation) when
    /// `ceil(data_size / chunk_size)` exceeds this value. On mainnet this is
    /// 20_971_520 chunks = 5 TiB at the 256 KiB chunk size.
    pub max_data_tx_chunks: u64,

    /// Maximum number of commitment transactions allowed in a single block
    pub max_commitment_txs_per_block: u64,

    /// The number of blocks a given anchor (tx or block hash) is valid for.
    /// The anchor must be included within the last X blocks otherwise the transaction it anchors will drop.
    pub tx_anchor_expiry_depth: u8,

    /// The number of blocks a given anchor (tx or block hash) is valid for.
    /// The anchor must be included within the last X blocks otherwise the ingress proof it anchors will drop.
    pub ingress_proof_anchor_expiry_depth: u16,

    /// The number of blocks a given anchor is valid for when anchoring a
    /// COMMITMENT transaction. Typically longer than `tx_anchor_expiry_depth`
    /// (though this is not enforced by `Config::validate`) so custody
    /// workflows (multisig coordination) have time to broadcast a signed
    /// commitment. Unlike `tx_anchor_expiry_depth` it is NOT capped at
    /// `block_tree_depth`: commitment anchors below the reorg floor are
    /// resolved from the finalized block index, like ingress-proof anchors.
    pub commitment_anchor_expiry_depth: u16,

    /// Fee required for commitment transactions (stake, unstake, pledge, unpledge)
    pub commitment_fee: u64,
}

fn default_max_publish_txs_per_block() -> u64 {
    110
}

/// Recursively sort all object keys in a JSON value for deterministic serialization.
fn sort_json_keys(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: BTreeMap<String, serde_json::Value> = map
                .into_iter()
                .map(|(k, v)| (k, sort_json_keys(v)))
                .collect();
            serde_json::Value::Object(
                sorted
                    .into_iter()
                    .collect::<serde_json::Map<String, serde_json::Value>>(),
            )
        }
        serde_json::Value::Array(arr) => {
            serde_json::Value::Array(arr.into_iter().map(sort_json_keys).collect())
        }
        other => other,
    }
}

impl ConsensusConfig {
    /// Sets the Fission partition and recall sizes to the legacy sizes, so a
    /// test that changes the legacy geometry keeps Fission valid and does not
    /// resize at activation. No effect when Fission is not configured.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn match_fission_geometry(&mut self) {
        if let Some(fission) = &mut self.hardforks.fission {
            fission.partition_chunks = self.num_chunks_in_partition;
            fission.recall_chunks = self.num_chunks_in_recall_range;
        }
    }

    /// The data tree geometry (spec §2) from `chunk_size` and `segments_per_chunk`.
    pub fn data_tree_geometry(&self) -> Result<irys_data_tree::Geometry> {
        Ok(irys_data_tree::Geometry::new(
            self.chunk_size,
            self.segments_per_chunk,
        )?)
    }

    /// Produce a deterministic Keccak256 hash of this consensus config.
    ///
    /// Uses canonical JSON serialization with alphabetically sorted keys.
    /// This ensures platform-independent and deterministic hashing across the network.
    ///
    /// The hash is advisory, a debugging aid. V2 peers exchange it during the
    /// handshake, and a mismatch only logs. It does not reject the peer. Both
    /// sides compare it:
    /// - outbound: `PeerNetworkService::announce_yourself_to_address` in
    ///   `crates/p2p/src/peer_network_service.rs`
    /// - inbound: the V2 handshake handler in `crates/p2p/src/server.rs`
    ///
    /// Every set value is serialized, so the hash shows every config
    /// difference. An unset optional field (`skip_serializing_if =
    /// "Option::is_none"`) is left out, and setting it changes the hash. Do not
    /// skip a set value (e.g. skip-if-default) to keep the hash stable. A
    /// change to what is serialized changes the hash snapshots in the tests
    /// below.
    pub fn keccak256_hash(&self) -> H256 {
        // Serialize to canonical JSON value (camelCase keys, u64/i64 as strings)
        let json_value = crate::canonical::to_canonical(self)
            .expect("ConsensusConfig should serialize to canonical JSON");

        // Sort all keys recursively for deterministic ordering
        let sorted_value = sort_json_keys(json_value);

        // Serialize to compact JSON string (no extra whitespace)
        let json_string = serde_json::to_string(&sorted_value)
            .expect("Sorted JSON value should serialize to string");

        // Hash the canonical JSON string
        H256(alloy_primitives::keccak256(json_string.as_bytes()).0)
    }

    // This is hardcoded here to be used just by C packing related stuff as it is also hardcoded right now in C sources
    // TODO: get rid of this hardcoded variable? Otherwise altering the `chunk_size` in the configs may have
    // discrepancies when using GPU mining
    pub const CHUNK_SIZE: u64 = 256 * 1024;

    // 20TB, with ~10% overhead, aligned to the nearest recall range (400 chunks)
    pub const CHUNKS_PER_PARTITION_20TB: u64 = 75_534_400;

    /// Seconds in a non-leap year (`epochs_per_year` / `Config::validate` epoch-length cap).
    pub const SECONDS_PER_YEAR: u64 = 365 * 24 * 60 * 60;

    /// Calculate the number of epochs in one year based on network parameters.
    ///
    /// Requires `Config::validate()`: non-zero block/epoch sizes and epoch ≤ one year.
    pub fn epochs_per_year(&self) -> u64 {
        let seconds_per_epoch =
            self.difficulty_adjustment.block_time * self.epoch.num_blocks_in_epoch;
        Self::SECONDS_PER_YEAR / seconds_per_epoch
    }

    /// Convert years to epochs based on network parameters
    pub fn years_to_epochs(&self, years: u64) -> u64 {
        years * self.epochs_per_year()
    }

    /// Compute cost per chunk per epoch from annual cost per GB
    pub fn cost_per_chunk_per_epoch(&self) -> Result<Amount<(CostPerChunk, Usd)>> {
        Self::compute_cost_per_chunk_per_epoch(
            self.annual_cost_per_gb,
            self.chunk_size,
            self.epochs_per_year(),
        )
    }

    /// Compute cost per chunk per epoch using the effective annual cost at a given timestamp.
    /// Returns the Cascade override if active, otherwise uses the base value.
    pub fn cost_per_chunk_per_epoch_at(
        &self,
        timestamp: UnixTimestamp,
    ) -> Result<Amount<(CostPerChunk, Usd)>> {
        let annual_cost = self.effective_annual_cost_per_gb(timestamp);
        Self::compute_cost_per_chunk_per_epoch(annual_cost, self.chunk_size, self.epochs_per_year())
    }

    /// Total ingress proof reward of a Publish tx at a given timestamp. Promotion splits it into
    /// equal shares across the tx's ingress proofs; the remainder goes to the first proof. From
    /// Delta it is `term_fee` x `Delta::ingress_proof_reward_pool_percent`. Before Delta it is
    /// one `immediate_tx_inclusion_reward_percent` share of `term_fee` for each required ingress
    /// proof.
    pub fn ingress_proof_reward_pool_at(
        &self,
        timestamp: UnixTimestamp,
        term_fee: crate::U256,
    ) -> Result<crate::U256> {
        Ok(match self.hardforks.delta_for_block(timestamp) {
            Activation::Active(delta) => mul_div(
                term_fee,
                delta.ingress_proof_reward_pool_percent.amount,
                PRECISION_SCALE,
            )?,
            Activation::Inactive => mul_div(
                term_fee,
                self.immediate_tx_inclusion_reward_percent.amount,
                PRECISION_SCALE,
            )?
            .saturating_mul(crate::U256::from(
                self.hardforks.number_of_ingress_proofs_total_at(timestamp),
            )),
        })
    }

    /// The oracle price and EMA rules for a block with the given timestamp.
    ///
    /// From Delta the oracle price bound, the EMA interval length and the EMA
    /// sampling rule come from the fork. Before it they are
    /// `token_price_safe_range`, `ema.price_adjustment_interval` and the single
    /// earlier block. The bootstrap is two base intervals on either side of it.
    pub fn ema_rules_at(&self, timestamp: UnixTimestamp) -> EmaRules {
        let bootstrap_blocks = self.ema.price_adjustment_interval.saturating_mul(2);
        match self.hardforks.delta_for_block(timestamp) {
            Activation::Active(delta) => EmaRules {
                token_price_safe_range: delta.token_price_safe_range,
                price_adjustment_interval: delta.ema_price_adjustment_interval,
                sampling: EmaSampling::IntervalMedian,
                bootstrap_blocks,
            },
            Activation::Inactive => EmaRules {
                token_price_safe_range: self.token_price_safe_range,
                price_adjustment_interval: self.ema.price_adjustment_interval,
                sampling: EmaSampling::PreviousIntervalBlock,
                bootstrap_blocks,
            },
        }
    }

    /// Number of latest blocks that always suffice to rebuild the EMA snapshot of
    /// the latest one (`create_ema_snapshot_from_chain_history`).
    ///
    /// The rebuild looks back over two interval boundaries and to the EMA
    /// recalculation block before the older one. Consecutive boundaries are one
    /// interval apart. Across Delta activation, where the interval length
    /// changes, they are less than the two lengths added together apart.
    pub fn ema_snapshot_history_depth(&self) -> u64 {
        let base_interval = self.ema.price_adjustment_interval;
        let longest_boundary_gap = self.hardforks.delta.map_or(base_interval, |delta| {
            base_interval.saturating_add(delta.ema_price_adjustment_interval)
        });
        longest_boundary_gap.saturating_mul(3)
    }

    /// Returns the effective annual cost per GB at a given timestamp.
    /// If Cascade is active at this timestamp, returns the Cascade override; otherwise the base value.
    pub fn effective_annual_cost_per_gb(
        &self,
        timestamp: UnixTimestamp,
    ) -> Amount<(CostPerGb, Usd)> {
        if let Some(cascade) = self.hardforks.cascade_at(timestamp) {
            return cascade.annual_cost_per_gb;
        }
        self.annual_cost_per_gb
    }

    fn compute_cost_per_chunk_per_epoch(
        annual_cost_per_gb: Amount<(CostPerGb, Usd)>,
        chunk_size: u64,
        epochs_per_year: u64,
    ) -> Result<Amount<(CostPerChunk, Usd)>> {
        const BYTES_PER_GB: u64 = 1024 * 1024 * 1024;
        let chunks_per_gb = BYTES_PER_GB / chunk_size;

        // Convert annual_cost_per_gb to cost_per_chunk_per_epoch
        // annual_cost_per_gb / chunks_per_gb / epochs_per_year
        let annual_decimal = annual_cost_per_gb.token_to_decimal()?;
        let cost_per_chunk_per_year = annual_decimal / Decimal::from(chunks_per_gb);
        let cost_per_chunk_per_epoch = cost_per_chunk_per_year / Decimal::from(epochs_per_year);

        Amount::token(cost_per_chunk_per_epoch)
    }

    pub fn mainnet() -> Self {
        const IRYS_MAINNET_CHAIN_ID: u64 = 3282;
        const IRYS_BLOCK_TIME: u64 = 12;

        // block reward params
        const HALF_LIFE_YEARS: u128 = 4;
        const SECS_PER_YEAR: u128 = 365 * 24 * 60 * 60;
        const INFLATION_CAP: u128 = 1_300_000_000;

        Self {
            chain_id: IRYS_MAINNET_CHAIN_ID,
            // The annual cost in USD for storing 1GB of data on the Irys network Used as the foundation for calculating storage fees
            annual_cost_per_gb: Amount::token(dec!(0.01)).unwrap(), // 0.01$
            // Annual rate at which storage costs are expected to decrease Accounts for technological improvements making storage cheaper over time
            decay_rate: Amount::percentage(dec!(0.01)).unwrap(), // 1%
            // Target number of years data should be preserved on the network Determines long-term storage pricing and incentives
            safe_minimum_number_of_years: 200,
            // Size of each data chunk in bytes
            chunk_size: 256 * 1024, // 256KiB
            // 256 KiB chunk / 64 segments = 4 KiB segments (spec §2)
            segments_per_chunk: 64,
            // Defines the number of confirmations before a block is migrated to the index
            block_migration_depth: 6,
            // Number of blocks to retain in the block tree from chain head
            block_tree_depth: 100,
            // Configures how mining difficulty changes over time to maintain target block times
            difficulty_adjustment: DifficultyAdjustmentConfig {
                // Target time between blocks in seconds
                block_time: IRYS_BLOCK_TIME,
                // Number of blocks between difficulty adjustments
                difficulty_adjustment_interval: 2000,
                // Maximum factor by which difficulty can increase in a single adjustment
                max_difficulty_adjustment_factor: dec!(4),
                // Minimum factor by which difficulty can decrease in a single adjustment
                min_difficulty_adjustment_factor: dec!(0.25),
            },
            // Configures inflation parameters
            block_reward_config: BlockRewardConfig {
                // The total number of tokens emitted by inflation
                inflation_cap: Amount::token(rust_decimal::Decimal::from(INFLATION_CAP)).unwrap(),
                // The number of seconds in each emission half life, determines inflation curve
                half_life_secs: (HALF_LIFE_YEARS * SECS_PER_YEAR).try_into().unwrap(),
            },
            // Reth config
            reth: IrysRethConfig {
                gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                max_gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_36M,
                genesis_evm_state: GenesisEvmState::Alloc({
                    let mut map = BTreeMap::new();
                    map.insert(
                        Address::from_slice(
                            hex::decode("3f0b21c8641c8cB28A9381fEa4F619B8d11dD35c")
                                .unwrap()
                                .as_slice(),
                        ),
                        GenesisAccount {
                            // 10 billion IRYS
                            balance: U256::from(10 * 1_000_000_000_u128)
                                * U256::from(1_000_000_000_000_000_000_u128),
                            ..Default::default()
                        },
                    );
                    map
                }),
            },
            genesis: GenesisConfig {
                // CONSENSUS-FROZEN — do not edit. Baked into keccak256_hash /
                // expected_genesis_hash. miner_address is overwritten at signing;
                // genesis reward_amount is 0 (chainspec).
                // The timestamp in milliseconds used for the genesis block
                timestamp_millis: 1763749823171,
                // Address that signs the genesis block
                miner_address: IrysAddress::from_hex("faf11d0e472d0b2dc4dab8d4817d0854e3f9e03e")
                    .unwrap(),
                // Address that receives the genesis block reward
                reward_address: IrysAddress::from_hex("faf11d0e472d0b2dc4dab8d4817d0854e3f9e03e")
                    .unwrap(),
                // The initial last_epoch_hash used by the genesis block
                last_epoch_hash: H256::from_base58("4eiVupeZoaBgxyDMacRHnvbbzodLRTEcGUG3yjXpAE4i"),
                // The initial VDF seed used by the genesis block Must be explicitly set for deterministic VDF output at genesis.
                vdf_seed: H256::from_base58("3peqVpX6VF8GjEsSeFk6XPN19bSn7fQbjgT6PJMkpzDo"),
                // The initial next VDF seed used after the first reset boundary. If not set in config, defaults to the same value as vdf_seed
                vdf_next_seed: None,
                // The initial price of the Irys token at genesis in USD Sets the baseline for all future pricing calculations
                genesis_price: Amount::token(dec!(0.15)).expect("valid token amount"),
                // Initial packed partitions for genesis difficulty (unset by default)
                initial_packed_partitions: None,
            },
            mempool: MempoolConsensusConfig {
                // Maximum number of data transactions that can be included in a single block
                max_data_txs_per_block: 100,
                // Above the term-ledger cap so a burst of ingress proofs can clear.
                max_publish_txs_per_block: 110,
                // Maximum size of a single data transaction: 20_971_520 chunks = 5 TiB at 256 KiB chunks
                max_data_tx_chunks: 20_971_520,
                // Maximum number of commitment transactions allowed in a single block
                max_commitment_txs_per_block: 100,
                // The number of blocks a given anchor (tx or block hash) is valid for. The anchor must be included within the last X blocks otherwise the transaction it anchors will drop.
                tx_anchor_expiry_depth: 20,
                // The number of blocks a given anchor (tx or block hash) is valid for. The anchor must be included within the last X blocks otherwise the ingress proof it anchors will drop.
                ingress_proof_anchor_expiry_depth: 200,
                // The number of blocks a given anchor is valid for when anchoring a commitment transaction.
                commitment_anchor_expiry_depth: 7200,
                // Fee required for commitment transactions (stake, unstake, pledge, unpledge)
                commitment_fee: 62500000000000000,
            },
            epoch: EpochConfig {
                // Scaling factor for the capacity projection curve Affects how network capacity is calculated and projected
                capacity_scalar: 100,
                // Number of blocks in a single epoch
                num_blocks_in_epoch: 60_u64.div_ceil(IRYS_BLOCK_TIME) * 60 * 24, // Number of blocks in a day (7,200)
                // Number of epochs before a submit ledger partition expires
                submit_ledger_epoch_length: 5,
                // Optional configuration for capacity provisioning at genesis
                num_capacity_partitions: None,
                // Publish ledger never expires on mainnet
                publish_ledger_epoch_length: None,
            },
            // Number of blocks between EMA price recalculations Lower values make prices more responsive, higher values provide more stability
            ema: EmaConfig {
                price_adjustment_interval: 10,
            },
            // Defines the acceptable range of token price fluctuation between consecutive blocks This helps prevent price manipulation and ensures price stability
            token_price_safe_range: Amount::percentage(dec!(1)).expect("valid percentage"),
            // Settings for the time-delay proof mechanism used in consensus.
            vdf: VdfConsensusConfig {
                // Reset VDF every ~50 blocks (50 blocks × 12 steps/block = 600 global steps)
                // With 12s target block time, this resets approximately every 10 minutes
                reset_frequency: 50 * 12,
                // Number of checkpoints to include in each VDF step
                num_checkpoints_in_vdf_step: 25,
                // Minimum number of steps to store in FIFO VecDeque to allow for network forks
                // num_chunks_in_partition / num_chunks_in_recall_range + some safety buffer for forks
                max_allowed_vdf_fork_steps: 190_000,
                // Target number of SHA-256 operations per second for the VDF
                sha_1s_difficulty: 13_000_000,
            },
            // Number of chunks that make up a single partition
            num_chunks_in_partition: 75_534_400, //  ~20 TB,
            // Number of chunks that can be recalled in each partition by a mining step
            num_chunks_in_recall_range: 400,
            // Number of replica partitions in each storage slot
            num_partitions_per_slot: ReplicaCount::new(10),
            // Number of iterations for Matrix (entropy) packing algorithm
            entropy_packing_iterations: 1_000_000,
            // Toggles full ingress proof validation on or off
            enable_full_ingress_proof_validation: false,
            // Fee required to stake a mining address in Irys tokens
            stake_value: Amount::token(dec!(400_000)).expect("valid token amount"),
            // Base fee required for pledging a partition in Irys tokens
            pledge_base_value: Amount::token(dec!(14_000)).expect("valid token amount"),
            // Decay rate for pledge fees - subsequent pledges become cheaper
            pledge_decay: Amount::percentage(dec!(0.9)).expect("valid percentage"),
            // Percentage of the storage fee used to reward the miner for inclusion
            immediate_tx_inclusion_reward_percent: Amount::percentage(dec!(0.05))
                .expect("valid percentage"),
            // Minimum term fee in USD that must be paid for term storage If calculated fee is below this threshold, it will be rounded up
            minimum_term_fee_usd: Amount::token(dec!(0.01)).expect("valid token amount"), // $0.01 USD minimum,
            // Tolerance for future block timestamps due to clock drift (ms)
            max_future_timestamp_drift_millis: 15_000,
            // Expected genesis block hash (when joining existing networks)
            expected_genesis_hash: Some(H256::from_base58(
                "2Pgf5vJvvFifTnyJy9gTg31Yba2HFh2hC6imqsmJqdF7",
            )),
            // Hardfork configuration - mainnet values
            hardforks: IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 10,
                    max_ingress_proofs_per_tx: 80,
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx: 8,
                    number_of_ingress_proofs_from_assignees: 0,
                },
                // Aurora hardfork - deprecates V1 commitment transactions
                aurora: Some(Aurora {
                    activation_timestamp: unix_timestamp_string_serde::deserialize(
                        StringDeserializer::<serde::de::value::Error>::new(
                            "2026-06-23T12:00:00+00:00".to_owned(),
                        ),
                    )
                    .unwrap(),
                    minimum_commitment_tx_version: 2,
                }),
                // Borealis hardfork - enables UpdateRewardAddress commitment transactions
                borealis: Some(Borealis {
                    activation_timestamp: unix_timestamp_string_serde::deserialize(
                        StringDeserializer::<serde::de::value::Error>::new(
                            "2026-06-30T12:00:00+00:00".to_owned(),
                        ),
                    )
                    .unwrap(),
                }),
                cascade: Some(Cascade {
                    activation_timestamp: unix_timestamp_string_serde::deserialize(
                        StringDeserializer::<serde::de::value::Error>::new(
                            "2026-08-03T12:00:00+00:00".to_owned(),
                        ),
                    )
                    .unwrap(),
                    one_year_epoch_length: 365,
                    thirty_day_epoch_length: 30,
                    annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
                }),
                // Delta hardfork - 2026-12-03T12:00:00+00:00
                delta: Some(Delta {
                    activation_timestamp: unix_timestamp_string_serde::deserialize(
                        StringDeserializer::<serde::de::value::Error>::new(
                            "2026-12-03T12:00:00+00:00".to_owned(),
                        ),
                    )
                    .unwrap(),
                    initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
                    capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
                    ingress_proof_reward_pool_percent:
                        Delta::default_ingress_proof_reward_pool_percent(),
                    token_price_safe_range: Delta::default_token_price_safe_range(),
                    ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
                }),
                // Echo hardfork - PoA ownership from the first block after height 2779312
                echo: Some(Echo {
                    activation_height: 2779313,
                }),
                // Fission hardfork (partition resize) - not scheduled yet
                fission: None,
            },
        }
    }

    pub fn testing() -> Self {
        const DEFAULT_BLOCK_TIME: u64 = 1;
        const CHUNK_SIZE: u64 = 32;
        const SHA1_DIFFICULTY: u64 = 1_000;
        const TEST_NUM_CHUNKS_IN_PARTITION: u64 = 10;
        const TEST_NUM_CHUNKS_IN_RECALL_RANGE: u64 = 2;

        // block reward params
        const HALF_LIFE_YEARS: u128 = 4;
        const SECS_PER_YEAR: u128 = 365 * 24 * 60 * 60;
        const INFLATION_CAP: u128 = 100_000_000;
        Self {
            chain_id: 1270,
            annual_cost_per_gb: Amount::token(dec!(0.01)).unwrap(), // 0.01$
            decay_rate: Amount::percentage(dec!(0.01)).unwrap(),    // 1%
            safe_minimum_number_of_years: 200,
            genesis: GenesisConfig {
                timestamp_millis: 0,
                miner_address: IrysAddress::ZERO,
                reward_address: IrysAddress::ZERO,
                last_epoch_hash: H256::zero(),
                vdf_seed: H256::zero(),
                vdf_next_seed: None,
                genesis_price: Amount::token(dec!(1)).expect("valid token amount"),
                initial_packed_partitions: None,
            },
            expected_genesis_hash: None,
            token_price_safe_range: Amount::percentage(dec!(1)).expect("valid percentage"),
            chunk_size: CHUNK_SIZE,
            // 32 B chunk / 4 segments = 8 B segments (spec §2)
            segments_per_chunk: 4,
            num_chunks_in_partition: TEST_NUM_CHUNKS_IN_PARTITION,
            num_chunks_in_recall_range: TEST_NUM_CHUNKS_IN_RECALL_RANGE,
            num_partitions_per_slot: ReplicaCount::new(1),
            block_migration_depth: 6,
            block_tree_depth: 50,
            entropy_packing_iterations: 1000,
            stake_value: Amount::token(dec!(20000)).expect("valid token amount"),
            pledge_base_value: Amount::token(dec!(950)).expect("valid token amount"),
            pledge_decay: Amount::percentage(dec!(0.9)).expect("valid percentage"),
            mempool: MempoolConsensusConfig {
                max_data_txs_per_block: 100,
                max_publish_txs_per_block: 110,
                max_data_tx_chunks: 20_971_520,
                max_commitment_txs_per_block: 100,
                tx_anchor_expiry_depth: 20,
                ingress_proof_anchor_expiry_depth: 200,
                commitment_anchor_expiry_depth: 100,
                commitment_fee: 100,
            },
            vdf: VdfConsensusConfig {
                // Reset VDF every ~100 blocks. This is not tied to real-world time due to the low sha1_difficulty for this testing config.
                reset_frequency: 100 * 12,
                num_checkpoints_in_vdf_step: 25,
                max_allowed_vdf_fork_steps: 60_000,
                sha_1s_difficulty: SHA1_DIFFICULTY,
            },

            epoch: EpochConfig {
                capacity_scalar: 100,
                num_blocks_in_epoch: 100,
                submit_ledger_epoch_length: 5,
                num_capacity_partitions: None,
                // Publish ledger never expires in testing config
                publish_ledger_epoch_length: None,
            },

            difficulty_adjustment: DifficultyAdjustmentConfig {
                block_time: DEFAULT_BLOCK_TIME,
                difficulty_adjustment_interval: (24_u64 * 60 * 60 * 1000)
                    .div_ceil(DEFAULT_BLOCK_TIME)
                    * 14,
                max_difficulty_adjustment_factor: dec!(4),
                min_difficulty_adjustment_factor: dec!(0.25),
            },
            ema: EmaConfig {
                price_adjustment_interval: 10,
            },
            reth: IrysRethConfig {
                gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                max_gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_36M,
                genesis_evm_state: GenesisEvmState::Alloc({
                    let mut map = BTreeMap::new();
                    map.insert(
                        Address::from_slice(
                            hex::decode("64f1a2829e0e698c18e7792d6e74f67d89aa0a32")
                                .unwrap()
                                .as_slice(),
                        ),
                        GenesisAccount {
                            balance: U256::from(99999000000000000000000_u128),
                            ..Default::default()
                        },
                    );
                    map.insert(
                        Address::from_slice(
                            hex::decode("A93225CBf141438629f1bd906A31a1c5401CE924")
                                .unwrap()
                                .as_slice(),
                        ),
                        GenesisAccount {
                            balance: U256::from(99999000000000000000000_u128),
                            ..Default::default()
                        },
                    );
                    map
                }),
            },
            block_reward_config: BlockRewardConfig {
                inflation_cap: Amount::token(rust_decimal::Decimal::from(INFLATION_CAP)).unwrap(),
                half_life_secs: (HALF_LIFE_YEARS * SECS_PER_YEAR).try_into().unwrap(),
            },
            immediate_tx_inclusion_reward_percent: Amount::percentage(dec!(0.05))
                .expect("valid percentage"),
            minimum_term_fee_usd: Amount::token(dec!(0.01)).expect("valid token amount"), // $0.01 USD minimum
            enable_full_ingress_proof_validation: false,
            max_future_timestamp_drift_millis: 15_000,
            // Hardfork configuration - testnet uses 1 proof for easier testing
            hardforks: IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 1,
                    max_ingress_proofs_per_tx: 80,
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx: 8,
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: Some(Aurora {
                    activation_timestamp: UnixTimestamp::from_secs(1768476600),
                    minimum_commitment_tx_version: 2,
                }),
                // Borealis hardfork - enabled from genesis for testing
                borealis: Some(Borealis {
                    activation_timestamp: UnixTimestamp::from_secs(0),
                }),
                // Cascade hardfork - enabled from genesis for testing
                cascade: Some(Cascade {
                    activation_timestamp: UnixTimestamp::from_secs(0),
                    one_year_epoch_length: 365,
                    thirty_day_epoch_length: 30,
                    annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
                }),
                // Delta hardfork - enabled from genesis for testing
                delta: Some(Delta {
                    activation_timestamp: UnixTimestamp::from_secs(0),
                    initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
                    capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
                    ingress_proof_reward_pool_percent:
                        Delta::default_ingress_proof_reward_pool_percent(),
                    token_price_safe_range: Delta::default_token_price_safe_range(),
                    ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
                }),
                // Echo hardfork - enabled from genesis for testing
                echo: Some(Echo {
                    activation_height: 0,
                }),
                // Fission hardfork - enabled from genesis for testing. The
                // geometry and the packing iterations equal the legacy values, so
                // genesis does not resize or change the entropy.
                // The ingress target sizes the reserve to one partition per epoch:
                // 3 B/s * 100 blocks * 1 s / 32 B chunks = 10 chunks.
                fission: Some(Fission {
                    activation_timestamp: UnixTimestamp::from_secs(0),
                    partition_chunks: TEST_NUM_CHUNKS_IN_PARTITION,
                    recall_chunks: TEST_NUM_CHUNKS_IN_RECALL_RANGE,
                    target_ingress_bytes_per_second: 3,
                    minimum_partition_ids: 0,
                    entropy_packing_iterations: 1000,
                    activation_difficulty: None,
                }),
            },
        }
    }

    pub fn testnet() -> Self {
        const BLOCK_TIME: u64 = 10;
        const INFLATION_CAP: u128 = 100_000_000;
        const HALF_LIFE_YEARS: u128 = 4;
        const SECS_PER_YEAR: u128 = 365 * 24 * 60 * 60;

        Self {
            chain_id: 1270,
            annual_cost_per_gb: Amount::token(dec!(0.01)).unwrap(), // 0.01$
            decay_rate: Amount::percentage(dec!(0.01)).unwrap(),    // 1%
            safe_minimum_number_of_years: 200,

            expected_genesis_hash: Some(H256::from_base58(
                "DoAEJ8R2CZw6QUFVXzAoPNXjGL8m6uQFEBGweagrUMMP", // spellchecker:disable-line
            )),
            token_price_safe_range: Amount::percentage(dec!(1)).expect("valid percentage"),
            chunk_size: Self::CHUNK_SIZE,
            // 256 KiB chunk / 64 segments = 4 KiB segments (spec §2)
            segments_per_chunk: 64,
            num_chunks_in_partition: Self::CHUNKS_PER_PARTITION_20TB,
            num_chunks_in_recall_range: 400,
            num_partitions_per_slot: ReplicaCount::new(10),
            block_migration_depth: 6,
            block_tree_depth: 50,
            entropy_packing_iterations: 1000,
            stake_value: Amount::token(dec!(20000)).expect("valid token amount"),
            pledge_base_value: Amount::token(dec!(950)).expect("valid token amount"),
            pledge_decay: Amount::percentage(dec!(0.9)).expect("valid percentage"),
            immediate_tx_inclusion_reward_percent: Amount::percentage(dec!(0.05))
                .expect("valid percentage"),
            minimum_term_fee_usd: Amount::token(dec!(0.01)).expect("valid token amount"), // $0.01 USD minimum
            enable_full_ingress_proof_validation: false,
            max_future_timestamp_drift_millis: 15_000,

            genesis: GenesisConfig {
                timestamp_millis: 1781823141172,
                miner_address: IrysAddress::from_hex("0x577b412bc03804496a1f787280c66dcd82873375")
                    .unwrap(),
                reward_address: IrysAddress::from_hex("0x577b412bc03804496a1f787280c66dcd82873375")
                    .unwrap(),
                last_epoch_hash: H256::from_base58("6mZBRJGrxbYZsLLQqwZEFEAsdvNvx4Hd7RVVBAD69f7Y"),
                vdf_seed: H256::zero(),
                vdf_next_seed: None,
                genesis_price: Amount::token(dec!(1)).expect("valid token amount"),
                initial_packed_partitions: Some(0.01),
            },

            mempool: MempoolConsensusConfig {
                max_data_txs_per_block: 100,
                max_publish_txs_per_block: 110,
                max_data_tx_chunks: 20_971_520,
                max_commitment_txs_per_block: 100,
                tx_anchor_expiry_depth: 50,
                ingress_proof_anchor_expiry_depth: 200,
                commitment_anchor_expiry_depth: 8640,
                commitment_fee: 100,
            },
            vdf: VdfConsensusConfig {
                reset_frequency: 1200,
                num_checkpoints_in_vdf_step: 25,
                max_allowed_vdf_fork_steps: 190_735,
                sha_1s_difficulty: 10_000_000,
            },

            epoch: EpochConfig {
                capacity_scalar: 100,
                num_blocks_in_epoch: 360,
                submit_ledger_epoch_length: 5,
                num_capacity_partitions: None,
                // 168 epochs * ~1hr/epoch = ~7 days
                publish_ledger_epoch_length: Some(168),
            },

            difficulty_adjustment: DifficultyAdjustmentConfig {
                block_time: BLOCK_TIME,
                difficulty_adjustment_interval: 2000,
                max_difficulty_adjustment_factor: dec!(4),
                min_difficulty_adjustment_factor: dec!(0.25),
            },
            ema: EmaConfig {
                price_adjustment_interval: 10,
            },
            reth: IrysRethConfig {
                gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_30M,
                max_gas_limit: ETHEREUM_BLOCK_GAS_LIMIT_36M,
                genesis_evm_state: GenesisEvmState::StateRoot(
                    B256::from_hex(
                        "0x7d4ce97c69022a80f58bcd5613cd522b2420b243fdcdb6b1662bac9849b88a24",
                    )
                    .expect("valid genesis state root"),
                ),
            },
            block_reward_config: BlockRewardConfig {
                inflation_cap: Amount::token(rust_decimal::Decimal::from(INFLATION_CAP)).unwrap(),
                half_life_secs: (HALF_LIFE_YEARS * SECS_PER_YEAR).try_into().unwrap(),
            },

            // Hardfork configuration
            hardforks: IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 3,
                    max_ingress_proofs_per_tx: 80,
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx: 8,
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: Some(Aurora {
                    activation_timestamp: unix_timestamp_string_serde::deserialize(
                        StringDeserializer::<serde::de::value::Error>::new(
                            "2026-02-03T12:00:00+00:00".to_owned(),
                        ),
                    )
                    .unwrap(),
                    minimum_commitment_tx_version: 2,
                }),
                // Borealis hardfork - controlled activation on testnet
                borealis: Some(Borealis {
                    activation_timestamp: unix_timestamp_string_serde::deserialize(
                        StringDeserializer::<serde::de::value::Error>::new(
                            "2026-05-22T08:00:00+00:00".to_owned(),
                        ),
                    )
                    .unwrap(),
                }),

                cascade: Some(Cascade {
                    activation_timestamp: unix_timestamp_string_serde::deserialize(
                        StringDeserializer::<serde::de::value::Error>::new(
                            "2026-07-06T19:30:00+00:00".to_owned(),
                        ),
                    )
                    .unwrap(),
                    one_year_epoch_length: 120,  // ~5 days
                    thirty_day_epoch_length: 10, // 10 hrs
                    annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
                }),
                // Delta hardfork - 2026-11-17T12:00:00+00:00
                delta: Some(Delta {
                    activation_timestamp: unix_timestamp_string_serde::deserialize(
                        StringDeserializer::<serde::de::value::Error>::new(
                            "2026-11-17T12:00:00+00:00".to_owned(),
                        ),
                    )
                    .unwrap(),
                    initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
                    capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
                    ingress_proof_reward_pool_percent:
                        Delta::default_ingress_proof_reward_pool_percent(),
                    token_price_safe_range: Delta::default_token_price_safe_range(),
                    ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
                }),
                // Echo hardfork - enabled from genesis
                echo: Some(Echo {
                    activation_height: 0,
                }),
                // Fission hardfork (partition resize) - not scheduled yet
                fission: None,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hardfork_config::{Activation, Delta};

    #[test]
    fn test_consensus_hash_differs_on_change() {
        let config_a = ConsensusConfig::testing();
        let mut config_b = ConsensusConfig::testing();
        config_b.chunk_size += 1;
        assert_ne!(
            config_a.keccak256_hash(),
            config_b.keccak256_hash(),
            "configs differing by one field should produce different hashes"
        );
    }

    #[test]
    fn non_default_capacity_reward_changes_consensus_hash() {
        let delta = |percent| {
            Some(Delta {
                activation_timestamp: UnixTimestamp::from_secs(1500),
                initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
                capacity_chunk_reward_percent: Amount::percentage(percent).unwrap(),
                ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(
                ),
                token_price_safe_range: Delta::default_token_price_safe_range(),
                ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
            })
        };
        let mut config_a = ConsensusConfig::testing();
        let mut config_b = ConsensusConfig::testing();
        config_a.hardforks.delta = delta(dec!(0.5));
        config_b.hardforks.delta = delta(dec!(0.25));
        assert_ne!(config_a.keccak256_hash(), config_b.keccak256_hash());
    }

    #[test]
    fn setting_delta_changes_consensus_hash() {
        let mut without_delta = ConsensusConfig::testing();
        without_delta.hardforks.delta = None;
        let mut with_delta = ConsensusConfig::testing();
        with_delta.hardforks.delta = Some(Delta {
            activation_timestamp: UnixTimestamp::from_secs(1500),
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        assert_ne!(without_delta.keccak256_hash(), with_delta.keccak256_hash());
    }

    #[test]
    fn test_consensus_hash_independent_instances() {
        let config_a = ConsensusConfig::testing();
        let config_b = ConsensusConfig::testing();
        assert_eq!(
            config_a.keccak256_hash(),
            config_b.keccak256_hash(),
            "independently constructed configs should produce identical hashes"
        );
    }

    #[test]
    fn test_genesis_and_peer_consensus_hash_match() {
        let mut genesis_config = ConsensusConfig::testing();
        assert!(genesis_config.expected_genesis_hash.is_none());

        let fake_hash = H256::from_base58("5VoHFxVrC4WM7VHDwUJrFWZ2yVJXkY3JHEsR2U9bQxXH");

        let mut peer_config = ConsensusConfig::testing();
        peer_config.expected_genesis_hash = Some(fake_hash);

        // Simulate what Genesis node does at runtime
        genesis_config.expected_genesis_hash = Some(fake_hash);

        assert_eq!(
            genesis_config.keccak256_hash(),
            peer_config.keccak256_hash(),
            "Genesis and Peer nodes with same expected_genesis_hash must have matching consensus hashes"
        );
    }

    /// Pins mainnet genesis inputs and snapshots `keccak256_hash` (signing key
    /// is private, so a full rebuild golden is impossible).
    #[test]
    fn test_mainnet_genesis_constants_are_frozen() {
        let config = ConsensusConfig::mainnet();

        assert_eq!(config.chain_id, 3282);
        assert_eq!(
            config.expected_genesis_hash,
            Some(H256::from_base58(
                "2Pgf5vJvvFifTnyJy9gTg31Yba2HFh2hC6imqsmJqdF7"
            )),
            "mainnet expected_genesis_hash is consensus-frozen"
        );

        assert_eq!(config.genesis.timestamp_millis, 1763749823171);
        let genesis_signer =
            IrysAddress::from_hex("faf11d0e472d0b2dc4dab8d4817d0854e3f9e03e").unwrap();
        assert_eq!(config.genesis.miner_address, genesis_signer);
        assert_eq!(config.genesis.reward_address, genesis_signer);
        assert_eq!(
            config.genesis.last_epoch_hash,
            H256::from_base58("4eiVupeZoaBgxyDMacRHnvbbzodLRTEcGUG3yjXpAE4i")
        );
        assert_eq!(
            config.genesis.vdf_seed,
            H256::from_base58("3peqVpX6VF8GjEsSeFk6XPN19bSn7fQbjgT6PJMkpzDo")
        );
        assert_eq!(config.genesis.vdf_next_seed, None);

        // Intentional consensus config or canonical encoding changes must
        // update this snapshot.
        assert_eq!(
            config.keccak256_hash(),
            H256::from_base58("7YPYAWqE5hBx6EFoJ5KAZyMk9HWsobgerJbpPzN5oTsp"), // spellchecker:disable-line
            "mainnet consensus-config hash snapshot changed"
        );
    }

    /// Pins the testnet genesis hash and snapshots `keccak256_hash`.
    #[test]
    fn test_testnet_genesis_constants_are_frozen() {
        let config = ConsensusConfig::testnet();
        assert_eq!(
            config.expected_genesis_hash,
            Some(H256::from_base58(
                "DoAEJ8R2CZw6QUFVXzAoPNXjGL8m6uQFEBGweagrUMMP" // spellchecker:disable-line
            )),
            "testnet expected_genesis_hash is consensus-frozen"
        );
        assert_eq!(
            config.keccak256_hash(),
            H256::from_base58("32wnadWpfcGna2grujCfNDFB7A8oTJn3YjEBAakpfTwg"), // spellchecker:disable-line
            "testnet consensus-config hash snapshot changed"
        );
    }

    /// Pins the mainnet Aurora/Borealis activation times so an accidental edit
    /// or merge that shifts a hardfork boundary fails CI. These are consensus
    /// values — any change is a protocol change.
    #[test]
    fn test_mainnet_hardfork_activation_times() {
        use crate::hardfork_config::Cascade;

        let config = ConsensusConfig::mainnet();

        // Aurora — 2026-06-23T12:00:00+00:00
        let aurora_ts = UnixTimestamp::from_secs(1782216000);
        let aurora = config
            .hardforks
            .aurora
            .as_ref()
            .expect("mainnet Aurora must be configured");
        assert_eq!(aurora.activation_timestamp, aurora_ts);
        assert_eq!(aurora.minimum_commitment_tx_version, 2);
        // Inactive one second before the boundary, active at it.
        assert!(
            config
                .hardforks
                .aurora_at(UnixTimestamp::from_secs(1782216000 - 1))
                .is_none()
        );
        assert!(config.hardforks.aurora_at(aurora_ts).is_some());

        // Borealis — 2026-06-30T12:00:00+00:00 (epoch-aligned at runtime; pin the
        // configured activation timestamp).
        assert_eq!(
            config
                .hardforks
                .borealis
                .as_ref()
                .expect("mainnet Borealis must be configured")
                .activation_timestamp,
            UnixTimestamp::from_secs(1782820800)
        );

        // Cascade — 2026-08-03T12:00:00+00:00 (epoch-aligned at runtime; pin the
        // configured activation timestamp and its term-ledger / cost constants).
        let cascade_ts = UnixTimestamp::from_secs(1785758400);
        let cascade = config
            .hardforks
            .cascade
            .as_ref()
            .expect("mainnet Cascade must be configured");
        assert_eq!(cascade.activation_timestamp, cascade_ts);
        assert_eq!(cascade.one_year_epoch_length, 365);
        assert_eq!(cascade.thirty_day_epoch_length, 30);
        assert_eq!(
            cascade.annual_cost_per_gb,
            Cascade::default_annual_cost_per_gb()
        );
        // Inactive one second before the boundary, active at it and after.
        assert!(
            !config
                .hardforks
                .is_cascade_active_at(UnixTimestamp::from_secs(1785758400 - 1))
        );
        assert!(config.hardforks.cascade_at(cascade_ts).is_some());
        assert!(
            config
                .hardforks
                .is_cascade_active_at(UnixTimestamp::from_secs(1785758400 + 1))
        );

        // Delta — 2026-12-03T12:00:00+00:00. Pin the activation timestamp and its
        // parameters; any change also moves the canonical config hash pinned by
        // `test_mainnet_genesis_constants_are_frozen`.
        let delta_ts = UnixTimestamp::from_secs(1796299200);
        let delta = config
            .hardforks
            .delta
            .as_ref()
            .expect("mainnet Delta must be configured");
        assert_eq!(delta.activation_timestamp, delta_ts);
        assert_eq!(
            delta.initial_slots_per_new_ledger,
            Delta::default_initial_slots_per_new_ledger()
        );
        assert_eq!(
            delta.capacity_chunk_reward_percent,
            Delta::default_capacity_chunk_reward_percent()
        );
        assert_eq!(
            delta.ingress_proof_reward_pool_percent,
            Delta::default_ingress_proof_reward_pool_percent()
        );
        assert_eq!(
            delta.token_price_safe_range,
            Delta::default_token_price_safe_range()
        );
        assert_eq!(
            delta.ema_price_adjustment_interval,
            Delta::default_ema_price_adjustment_interval()
        );
        // Inactive one second before the boundary, active at it.
        assert_eq!(
            config
                .hardforks
                .delta_for_block(UnixTimestamp::from_secs(1796299200 - 1)),
            Activation::Inactive
        );
        assert!(matches!(
            config.hardforks.delta_for_block(delta_ts),
            Activation::Active(_)
        ));
        // Fission (partition resize) — unscheduled, like Delta: scheduling it moves the
        // canonical config hash too.
        assert!(
            config.hardforks.fission.is_none(),
            "mainnet Fission is unscheduled"
        );
    }

    /// Pins the testnet hardfork schedule: the Borealis and Delta activation
    /// times (controlled rollouts) and the forks that must stay unscheduled.
    #[test]
    fn test_testnet_hardfork_activation_times() {
        let config = ConsensusConfig::testnet();

        // Borealis — 2026-05-22T08:00:00+00:00 (epoch-aligned at runtime).
        assert_eq!(
            config
                .hardforks
                .borealis
                .as_ref()
                .expect("testnet Borealis must be configured")
                .activation_timestamp,
            UnixTimestamp::from_secs(1779436800)
        );

        // Delta — 2026-11-17T12:00:00+00:00. Pin the activation timestamp and its
        // parameters; any change also moves the canonical config hash pinned by
        // `test_testnet_genesis_constants_are_frozen`.
        let delta_ts = UnixTimestamp::from_secs(1794916800);
        let delta = config
            .hardforks
            .delta
            .as_ref()
            .expect("testnet Delta must be configured");
        assert_eq!(delta.activation_timestamp, delta_ts);
        assert_eq!(
            delta.initial_slots_per_new_ledger,
            Delta::default_initial_slots_per_new_ledger()
        );
        assert_eq!(
            delta.capacity_chunk_reward_percent,
            Delta::default_capacity_chunk_reward_percent()
        );
        assert_eq!(
            delta.ingress_proof_reward_pool_percent,
            Delta::default_ingress_proof_reward_pool_percent()
        );
        assert_eq!(
            delta.token_price_safe_range,
            Delta::default_token_price_safe_range()
        );
        assert_eq!(
            delta.ema_price_adjustment_interval,
            Delta::default_ema_price_adjustment_interval()
        );
        // Inactive one second before the boundary, active at it.
        assert_eq!(
            config
                .hardforks
                .delta_for_block(UnixTimestamp::from_secs(1794916800 - 1)),
            Activation::Inactive
        );
        assert!(matches!(
            config.hardforks.delta_for_block(delta_ts),
            Activation::Active(_)
        ));
        // Fission (partition resize) — unscheduled, like Delta: scheduling it moves the
        // canonical config hash too.
        assert!(
            config.hardforks.fission.is_none(),
            "testnet Fission is unscheduled"
        );
    }

    /// Delta carries the oracle price bound, the EMA interval length and the EMA
    /// sampling rule. They apply from the first block whose timestamp meets the
    /// activation timestamp.
    #[test]
    fn test_ema_rules_switch_at_delta() {
        let mut config = ConsensusConfig::testing();
        config.token_price_safe_range = Amount::percentage(dec!(1)).unwrap();
        config.ema.price_adjustment_interval = 10;

        let base_rules = EmaRules {
            token_price_safe_range: Amount::percentage(dec!(1)).unwrap(),
            price_adjustment_interval: 10,
            sampling: EmaSampling::PreviousIntervalBlock,
            bootstrap_blocks: 20,
        };
        config.hardforks.delta = None;
        assert_eq!(
            config.ema_rules_at(UnixTimestamp::from_secs(u64::MAX)),
            base_rules
        );
        assert_eq!(config.ema_snapshot_history_depth(), 30);

        config.hardforks.delta = Some(Delta {
            activation_timestamp: UnixTimestamp::from_secs(1_000),
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
        });
        assert_eq!(
            config.ema_rules_at(UnixTimestamp::from_secs(999)),
            base_rules
        );
        assert_eq!(
            config.ema_rules_at(UnixTimestamp::from_secs(1_000)),
            EmaRules {
                token_price_safe_range: Amount::percentage(dec!(0.1)).unwrap(),
                price_adjustment_interval: 20,
                sampling: EmaSampling::IntervalMedian,
                // Still two base intervals: Delta does not restart the bootstrap.
                bootstrap_blocks: 20,
            }
        );
        // Boundaries across activation are up to 10 + 20 blocks apart.
        assert_eq!(config.ema_snapshot_history_depth(), 90);
    }

    #[test]
    fn test_effective_annual_cost_pre_cascade() {
        let mut config = ConsensusConfig::testing();
        config.hardforks.cascade = None;
        // No Cascade configured — should return base value at any timestamp
        assert_eq!(
            config.effective_annual_cost_per_gb(UnixTimestamp::from_secs(0)),
            config.annual_cost_per_gb
        );
        assert_eq!(
            config.effective_annual_cost_per_gb(UnixTimestamp::from_secs(u64::MAX)),
            config.annual_cost_per_gb
        );
    }

    #[test]
    fn test_effective_annual_cost_post_cascade() {
        use crate::hardfork_config::Cascade;

        let mut config = ConsensusConfig::testing();
        config.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(1000),
            one_year_epoch_length: 365,
            thirty_day_epoch_length: 30,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });

        // Before activation — base value
        assert_eq!(
            config.effective_annual_cost_per_gb(UnixTimestamp::from_secs(999)),
            config.annual_cost_per_gb
        );

        // At and after activation — Cascade override
        let cascade_cost = config
            .hardforks
            .cascade
            .as_ref()
            .unwrap()
            .annual_cost_per_gb;
        assert_eq!(
            config.effective_annual_cost_per_gb(UnixTimestamp::from_secs(1000)),
            cascade_cost
        );
        assert_eq!(
            config.effective_annual_cost_per_gb(UnixTimestamp::from_secs(1001)),
            cascade_cost
        );
        assert_ne!(
            cascade_cost, config.annual_cost_per_gb,
            "Cascade should differ from base"
        );
    }

    #[test]
    fn test_effective_annual_cost_custom_value() {
        use crate::hardfork_config::Cascade;

        let mut config = ConsensusConfig::testing();
        let custom_cost = Amount::token(dec!(0.05)).unwrap();
        config.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(500),
            one_year_epoch_length: 365,
            thirty_day_epoch_length: 30,
            annual_cost_per_gb: custom_cost,
        });

        assert_eq!(
            config.effective_annual_cost_per_gb(UnixTimestamp::from_secs(499)),
            config.annual_cost_per_gb
        );
        assert_eq!(
            config.effective_annual_cost_per_gb(UnixTimestamp::from_secs(500)),
            custom_cost
        );
    }

    #[test]
    fn test_cost_per_chunk_per_epoch_at_differs_with_cascade() {
        use crate::hardfork_config::Cascade;

        let mut config = ConsensusConfig::testing();
        config.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(1000),
            one_year_epoch_length: 365,
            thirty_day_epoch_length: 30,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });

        let pre = config
            .cost_per_chunk_per_epoch_at(UnixTimestamp::from_secs(999))
            .unwrap();
        let post = config
            .cost_per_chunk_per_epoch_at(UnixTimestamp::from_secs(1000))
            .unwrap();

        // Cascade default ($0.028) is 2.8x the base ($0.01), so post > pre
        assert!(
            post.amount > pre.amount,
            "post-Cascade cost ({}) should exceed pre-Cascade cost ({})",
            post.amount,
            pre.amount
        );

        // Verify pre-Cascade matches the non-height-aware method
        let base = config.cost_per_chunk_per_epoch().unwrap();
        assert_eq!(pre, base);
    }

    #[test]
    fn test_consensus_hash_regression() {
        let config = ConsensusConfig::testing();
        let expected_hash = H256::from_base58("DYRZBErVAj1upA9RwAZL4vvEBDRZ6335CkoWhzLbVJtM");
        assert_eq!(
            config.keccak256_hash(),
            expected_hash,
            "consensus-config hash snapshot changed; update it for intentional config changes"
        );
    }

    #[test]
    fn delta_defaults_capacity_reward_to_half() {
        let delta: Delta =
            toml::from_str("activation_timestamp = \"2026-09-01T00:00:00+00:00\"").unwrap();
        assert_eq!(
            delta.capacity_chunk_reward_percent,
            Amount::percentage(dec!(0.5)).unwrap()
        );
    }

    mod sort_json_keys_tests {
        use super::*;
        use proptest::prelude::*;
        use serde_json::{Map, Value};

        fn arb_json() -> impl Strategy<Value = Value> {
            let leaf = prop_oneof![
                any::<bool>().prop_map(Value::Bool),
                any::<i64>().prop_map(|n| Value::Number(n.into())),
                ".*".prop_map(Value::String),
                Just(Value::Null),
            ];

            leaf.prop_recursive(4, 64, 8, |inner| {
                prop_oneof![
                    proptest::collection::vec(inner.clone(), 0..8).prop_map(Value::Array),
                    proptest::collection::btree_map("[a-z]{1,8}", inner, 0..8).prop_map(|m| {
                        Value::Object(m.into_iter().collect::<Map<String, Value>>())
                    }),
                ]
            })
        }

        proptest! {
            #[test]
            fn sort_json_keys_is_idempotent(value in arb_json()) {
                let sorted_once = sort_json_keys(value);
                let sorted_twice = sort_json_keys(sorted_once.clone()); // clone: proptest comparison requires both values
                prop_assert_eq!(sorted_once, sorted_twice);
            }
        }
    }
}
