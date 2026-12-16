//! Configurable hardfork parameters.

use crate::{
    DataLedger, DataTransactionLedger, IrysBlockHeader, UnixTimestamp, VersionDiscriminant,
    serialization::unix_timestamp_string_serde,
    storage_pricing::{
        Amount,
        phantoms::{CostPerGb, Percentage, Usd},
    },
};
// Fission's parameters live beside the partition-resize arithmetic they drive.
pub use crate::partition_resize::Fission;
use rust_decimal_macros::dec;
use serde::{Deserialize, Serialize};
use std::marker::PhantomData;
use std::num::NonZeroU64;

/// Configurable hardfork schedule - part of ConsensusConfig.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct IrysHardforkConfig {
    /// Frontier parameters (always active from genesis)
    pub frontier: FrontierParams,

    /// Aurora hardfork - enables canonical RLP encoding on Commitment tx. None means disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aurora: Option<Aurora>,

    /// Borealis hardfork - enables UpdateRewardAddress commitment transactions.
    /// Activation is epoch-aligned: enabled for all blocks in an epoch if the epoch block's
    /// timestamp >= activation_timestamp. None means disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub borealis: Option<Borealis>,

    /// Cascade hardfork - enables OneYear and ThirtyDay term data ledgers.
    /// Activation is epoch-aligned: enabled for all blocks in an epoch if the epoch block's
    /// timestamp >= activation_timestamp. None means disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cascade: Option<Cascade>,

    /// Delta hardfork. WIP: unset in every preset. Resolved at each block's own
    /// timestamp. See [`Delta`] for the changes it carries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delta: Option<Delta>,

    /// Echo hardfork - requires the PoA partition to belong to the block miner.
    /// Active for blocks at or above `activation_height`. None means disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub echo: Option<Echo>,
    /// Fission hardfork (partition resize) - shrinks partitions and the HDD recall range,
    /// switches slot allocation to a target-based rule, and expands the
    /// partition-ID supply byte-preservingly. Activation block E is the first
    /// epoch block whose timestamp meets `activation_timestamp` (Cascade's
    /// convention), genesis included; E is mined under the old geometry and its
    /// children under the new one. Scheduled independently of Delta. None means
    /// disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fission: Option<Fission>,
}

/// Parameters for Frontier hardfork (genesis defaults).
///
/// These are the parameters active from block 0.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FrontierParams {
    /// Number of ingress proofs required for promotion. Each promoted tx
    /// carries this many, clamped to the number of `Active` stakes in the
    /// parent epoch snapshot (at least 1): proof signers are distinct stakers,
    /// so a network with fewer stakes could never promote. The clamp applies to
    /// every block; no hardfork gates it. The reward pool is split across the
    /// proofs carried, so the clamp does not change fees.
    pub number_of_ingress_proofs_total: u8,

    /// Maximum number of proofs in one transaction's proof group.
    #[serde(default = "default_max_ingress_proofs_per_tx")]
    pub max_ingress_proofs_per_tx: u16,

    /// Maximum number of proofs from one signer in one transaction's proof group.
    #[serde(default = "default_max_ingress_proofs_per_signer_per_tx")]
    pub max_ingress_proofs_per_signer_per_tx: u16,

    /// Maximum number of ingress proofs encoded in one block.
    #[serde(default = "default_max_ingress_proofs_per_block")]
    pub max_ingress_proofs_per_block: u16,

    /// Number of ingress proofs required from assignees
    pub number_of_ingress_proofs_from_assignees: u8,
}

/// Maximum number of ingress proofs one signer can retain per transaction.
pub const MAX_STORED_INGRESS_PROOFS_PER_SIGNER: u8 = 8;

fn default_max_ingress_proofs_per_tx() -> u16 {
    80
}

fn default_max_ingress_proofs_per_signer_per_tx() -> u16 {
    u16::from(MAX_STORED_INGRESS_PROOFS_PER_SIGNER)
}

fn default_max_ingress_proofs_per_block() -> u16 {
    2_200
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Aurora {
    #[serde(with = "unix_timestamp_string_serde")]
    pub activation_timestamp: UnixTimestamp,
    pub minimum_commitment_tx_version: u8,
}

/// Echo hardfork - see `IrysHardforkConfig::echo`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Echo {
    pub activation_height: u64,
}

#[cfg(test)]
impl Echo {
    /// Echo active from genesis (height 0).
    pub fn from_genesis() -> Option<Self> {
        Some(Self {
            activation_height: 0,
        })
    }
}

/// Borealis hardfork - enables UpdateRewardAddress commitment transactions.
///
/// Activation is epoch-aligned: the feature is enabled for all blocks in an epoch
/// if that epoch's epoch block has a timestamp >= activation_timestamp.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Borealis {
    /// Timestamp (seconds since epoch) at which this hardfork activates.
    /// The actual activation happens at the first epoch boundary where the
    /// epoch block's timestamp meets or exceeds this value.
    #[serde(with = "unix_timestamp_string_serde")]
    pub activation_timestamp: UnixTimestamp,
}

/// Cascade hardfork - enables OneYear and ThirtyDay term data ledgers.
///
/// Activation is epoch-aligned: enabled for all blocks in an epoch if the epoch block's
/// timestamp >= activation_timestamp. None means disabled.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Cascade {
    /// Timestamp (seconds since epoch) at which this hardfork activates.
    /// The actual activation happens at the first epoch boundary where the
    /// epoch block's timestamp meets or exceeds this value.
    #[serde(with = "unix_timestamp_string_serde")]
    pub activation_timestamp: UnixTimestamp,
    /// Epoch length for the OneYear term ledger (default: 365 epochs).
    #[serde(default = "Cascade::default_one_year_epoch_length")]
    pub one_year_epoch_length: u64,
    /// Epoch length for the ThirtyDay term ledger (default: 30 epochs).
    #[serde(default = "Cascade::default_thirty_day_epoch_length")]
    pub thirty_day_epoch_length: u64,
    /// Override for annual cost per GB in USD when Cascade is active.
    /// Default: $0.028/GB/year (raised from $0.01 to make term fees economically viable).
    #[serde(
        default = "Cascade::default_annual_cost_per_gb",
        deserialize_with = "crate::serde_utils::token_amount",
        serialize_with = "crate::serde_utils::serializes_token_amount"
    )]
    pub annual_cost_per_gb: Amount<(CostPerGb, Usd)>,
}

impl Cascade {
    fn default_one_year_epoch_length() -> u64 {
        365
    }
    fn default_thirty_day_epoch_length() -> u64 {
        30
    }
    pub fn default_annual_cost_per_gb() -> Amount<(CostPerGb, Usd)> {
        Amount::token(dec!(0.028)).expect("valid token amount")
    }
}

/// Delta hardfork. WIP and not deployed. It accumulates consensus changes that
/// need a hardfork.
///
/// Changes carried by Delta:
/// - A data ledger that becomes active mid-chain gets its first slots in the
///   epoch that activates it.
/// - A capacity (entropy) PoA, that is, any PoA that is not a data PoA, receives
///   `capacity_chunk_reward_percent` of the full block reward; the treasury gets
///   the remainder.
/// - The solution hash is `sha256(seed || offset_le || poa_chunk)`, not
///   `sha256(poa_chunk || offset_le || seed)`. See
///   [`crate::compute_solution_hash`].
/// - Publish storage fees (term and perm) pay for `num_partitions_per_slot`
///   replicas, not `number_of_ingress_proofs_total`. See
///   `Config::publish_replica_count_at`.
/// - The treasury is credited the full `perm_fee` of a Publish tx at inclusion, not
///   `perm_fee` minus the ingress proof reward. Promotion and refund later pay out
///   of that credit.
/// - Term fees (Publish, Submit, OneYear, ThirtyDay) pay for the full ledger `epoch_length`,
///   not the epochs left in the current height cycle. Publish uses the Submit epoch length.
/// - The required `perm_fee` of a Publish tx adds the ingress proof rewards on the
///   tx's own `term_fee`, not on the expected term fee. The fee split takes the
///   rewards from the tx's own `term_fee`, so this keeps the storage share funded.
/// - The ingress proofs of a Publish tx share one reward pool of
///   `ingress_proof_reward_pool_percent` x `term_fee`, not
///   `immediate_tx_inclusion_reward_percent` x `term_fee` for each proof. The required
///   `perm_fee` and the fee split use this pool. See
///   `ConsensusConfig::ingress_proof_reward_pool_at`.
///
/// A hardfork that adds a data ledger activates it inside `perform_epoch_tasks`,
/// but the epoch block's own header cannot list it: the producer derives the
/// header ledger set from the parent epoch snapshot, which still predates the
/// activation. Slot allocation skips any ledger absent from the header, so
/// without this fork the ledger stays slotless — and therefore unassigned and
/// unstorable — until the following epoch.
///
/// Resolved at each block's own timestamp. Every change except ledger seeding
/// acts from the first block, of any kind, whose timestamp is >=
/// `activation_timestamp`. Ledger seeding waits for the first epoch block whose
/// timestamp is >= `activation_timestamp`. None means disabled.
///
/// The treasury rules assume Delta is active from genesis. A Publish tx included
/// before activation and promoted or refunded after it keeps the pre-Delta
/// treasury shortfall.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Delta {
    /// Timestamp (seconds since epoch) at which this hardfork activates.
    /// Ledger seeding happens at the first epoch block whose timestamp meets or
    /// exceeds this value. Every other change happens at the first block of any
    /// kind whose timestamp meets or exceeds this value.
    #[serde(with = "unix_timestamp_string_serde")]
    pub activation_timestamp: UnixTimestamp,
    /// Slots allocated to a data ledger in the epoch it becomes active
    /// (default: 1, matching the per-ledger allocation at genesis init).
    /// Non-zero: seeding zero slots is what this fork exists to prevent.
    #[serde(default = "Delta::default_initial_slots_per_new_ledger")]
    pub initial_slots_per_new_ledger: NonZeroU64,
    /// Share of the full reward-curve amount that the miner of a non-data
    /// (capacity/entropy) PoA gets (default: 0.5). The rest goes to the
    /// treasury and counts as emitted. Must be <= 1.0.
    #[serde(
        default = "Delta::default_capacity_chunk_reward_percent",
        deserialize_with = "crate::serde_utils::percentage_amount",
        serialize_with = "crate::serde_utils::serializes_percentage_amount"
    )]
    pub capacity_chunk_reward_percent: Amount<Percentage>,
    /// The ingress proofs of a Publish tx share one reward pool. The pool is this percent
    /// of the tx's `term_fee`, split across its proofs (default: 0.05). Must be <= 1.0.
    #[serde(
        default = "Delta::default_ingress_proof_reward_pool_percent",
        deserialize_with = "crate::serde_utils::percentage_amount",
        serialize_with = "crate::serde_utils::serializes_percentage_amount"
    )]
    pub ingress_proof_reward_pool_percent: Amount<Percentage>,
    /// Largest change of a block's oracle price against its parent's oracle price
    /// (default: 0.1, i.e. ±10%). Replaces `ConsensusConfig::token_price_safe_range`
    /// from the first block whose timestamp meets `activation_timestamp`.
    /// Must be <= 1.0. A positive bound permits at least one atomic unit of
    /// upward movement when percentage rounding would otherwise trap the price.
    /// Oracle prices and calculated EMA prices remain at least one atomic unit.
    #[serde(
        default = "Delta::default_token_price_safe_range",
        deserialize_with = "crate::serde_utils::percentage_amount",
        serialize_with = "crate::serde_utils::serializes_percentage_amount"
    )]
    pub token_price_safe_range: Amount<Percentage>,
    /// Number of blocks in an EMA price interval (default: 20). Replaces
    /// `EmaConfig::price_adjustment_interval` from the first block whose timestamp
    /// meets `activation_timestamp`. Must be > 0.
    ///
    /// From Delta the EMA update also uses the median of every oracle price in the
    /// interval, not the oracle price of one earlier block. See
    /// [`EmaSampling`].
    #[serde(default = "Delta::default_ema_price_adjustment_interval")]
    pub ema_price_adjustment_interval: u64,
}

/// Which oracle price an EMA update takes once the two bootstrap intervals are over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmaSampling {
    /// Before Delta: the oracle price of one block, the predecessor of the previous
    /// EMA recalculation block. Its producer decides the whole update.
    PreviousIntervalBlock,
    /// From Delta: the median of the oracle prices of every block in the interval,
    /// the new block included (the lower middle price for an even count). A
    /// minority of producers cannot move it outside the prices the other
    /// producers reported.
    IntervalMedian,
}

/// The oracle price and EMA rules in force for one block, resolved at that block's
/// own timestamp. See [`crate::ConsensusConfig::ema_rules_at`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EmaRules {
    /// Largest change of the block's oracle price against its parent's.
    pub token_price_safe_range: Amount<Percentage>,
    /// Number of blocks in an EMA price interval.
    pub price_adjustment_interval: u64,
    /// Which oracle price an EMA update takes after the bootstrap. The other
    /// Delta rules that have no parameter of their own travel with
    /// [`EmaSampling::IntervalMedian`]: see [`Self::is_bootstrap_block`] and
    /// [`Self::keeps_prices_positive`].
    pub sampling: EmaSampling,
    /// Number of blocks from genesis that recalculate the EMA on every block:
    /// two base intervals (`EmaConfig::price_adjustment_interval`). It does not
    /// change at Delta, so a longer Delta interval cannot restart the bootstrap
    /// on a chain that already finished it.
    pub bootstrap_blocks: u64,
}

impl EmaRules {
    /// True when the block at `height` recalculates the EMA: every block of the
    /// bootstrap, then the last block of each interval.
    pub fn is_ema_recalculation_block(&self, height: u64) -> bool {
        height < self.bootstrap_blocks
            || height
                .saturating_add(1)
                .is_multiple_of(self.price_adjustment_interval)
    }

    /// True when the EMA update of the block at `height` is a bootstrap update,
    /// which takes the block's own oracle price.
    ///
    /// From Delta this matches [`Self::is_ema_recalculation_block`]: the blocks
    /// below `bootstrap_blocks`. Before Delta the check was keyed on the parent's
    /// height, so the block at `bootstrap_blocks` is also a bootstrap update.
    /// That historical rule must stay as it is.
    pub fn is_bootstrap_block(&self, height: u64) -> bool {
        let keyed_height = match self.sampling {
            EmaSampling::IntervalMedian => height,
            EmaSampling::PreviousIntervalBlock => height.saturating_sub(1),
        };
        keyed_height < self.bootstrap_blocks
    }

    /// True from Delta: oracle prices and calculated EMAs stay at least one
    /// atomic unit, and a positive safe range always permits a one-unit upward
    /// step. Before Delta the percentage arithmetic rounds down unchanged.
    pub fn keeps_prices_positive(&self) -> bool {
        self.sampling == EmaSampling::IntervalMedian
    }
}

impl Delta {
    pub fn default_token_price_safe_range() -> Amount<Percentage> {
        Amount::percentage(dec!(0.1)).expect("valid percentage")
    }

    pub const fn default_ema_price_adjustment_interval() -> u64 {
        20
    }

    pub fn default_capacity_chunk_reward_percent() -> Amount<Percentage> {
        Amount::percentage(dec!(0.5)).expect("valid percentage")
    }

    pub fn default_ingress_proof_reward_pool_percent() -> Amount<Percentage> {
        Amount::percentage(dec!(0.05)).expect("valid percentage")
    }

    pub const fn default_initial_slots_per_new_ledger() -> NonZeroU64 {
        NonZeroU64::MIN
    }
}

/// The resolved activation state of a hardfork, carrying that fork's parameters
/// while it is active.
///
/// Consensus code takes this instead of a bare `bool`. Which timestamp a fork is
/// resolved against decides the activation boundary — a block's own timestamp
/// and its epoch block's timestamp disagree for a whole epoch after an
/// epoch-aligned fork activates — so the resolution happens once, where the
/// state is built, and the state travels to its call sites as a named type that
/// cannot be confused with an unrelated flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activation<T> {
    Active(T),
    Inactive,
}

impl<T> From<Option<T>> for Activation<T> {
    fn from(params: Option<T>) -> Self {
        match params {
            Some(params) => Self::Active(params),
            None => Self::Inactive,
        }
    }
}

/// Fork `T`'s activation state resolved at **one block's own timestamp**.
///
/// On an epoch block this is also the value that governs the epoch that block
/// opens, so it is what epoch processing (slot touch, expiry) and anything that
/// must agree with epoch processing takes. On an ordinary block it is just that
/// block's own status — which is what the expiry-policy gates read, and which
/// can flip mid-epoch, before epoch processing has applied the new rules.
///
/// It is NOT interchangeable with [`ForEpoch`]: for the whole epoch in which an
/// epoch-aligned fork activates, a block's own status is already active while
/// its governing epoch block's is not. Distinct types so the two cannot be
/// swapped at a call site.
#[derive(Debug, PartialEq, Eq)]
pub struct ForBlock<T> {
    active: bool,
    _fork: PhantomData<T>,
}

/// Fork `T`'s activation state resolved at the **epoch block governing a
/// block's epoch** — the epoch-aligned status, which lags a block's own status
/// throughout the activation epoch. See [`ForBlock`].
#[derive(Debug, PartialEq, Eq)]
pub struct ForEpoch<T> {
    active: bool,
    _fork: PhantomData<T>,
}

macro_rules! impl_fork_scope {
    ($scope:ident) => {
        // Hand-written so the scope stays `Copy` regardless of whether the fork's
        // parameter type is: the scope holds only activeness plus a phantom.
        impl<T> Clone for $scope<T> {
            fn clone(&self) -> Self {
                *self
            }
        }

        impl<T> Copy for $scope<T> {}

        impl<T> $scope<T> {
            #[must_use]
            pub const fn new(active: bool) -> Self {
                Self {
                    active,
                    _fork: PhantomData,
                }
            }

            #[must_use]
            pub const fn active() -> Self {
                Self::new(true)
            }

            #[must_use]
            pub const fn inactive() -> Self {
                Self::new(false)
            }

            #[must_use]
            pub const fn is_active(self) -> bool {
                self.active
            }
        }
    };
}

impl_fork_scope!(ForBlock);
impl_fork_scope!(ForEpoch);

/// Result of looking up a data ledger in a block header via
/// [`IrysHardforkConfig::classify_data_ledger`].
///
/// A block in the block tree has already passed validation
/// (`extract_data_ledgers`), which requires it to carry exactly the ledger set
/// its epoch activation state allows. So [`Self::UnexpectedAbsent`] is not
/// reachable for validated blocks and exists only as defense in depth.
#[derive(Debug)]
pub enum DataLedgerLookup<'a> {
    /// The ledger is present in the block.
    Present(&'a DataTransactionLedger),
    /// The ledger is legitimately absent — a Cascade term ledger
    /// (OneYear/ThirtyDay) on a block whose epoch predates Cascade activation.
    ExpectedAbsent,
    /// The ledger is absent where consensus normally requires it.
    UnexpectedAbsent,
}

impl IrysHardforkConfig {
    /// Get the number of ingress proofs required at a specific timestamp (in seconds).
    /// Only Frontier sets this value, so the timestamp does not change the result.
    pub fn number_of_ingress_proofs_total_at(&self, _timestamp: UnixTimestamp) -> u8 {
        self.frontier.number_of_ingress_proofs_total
    }

    /// Get the maximum number of ingress proofs per transaction at a specific timestamp.
    /// Only Frontier sets this value, so the timestamp does not change the result.
    pub fn max_ingress_proofs_per_tx_at(&self, _timestamp: UnixTimestamp) -> u16 {
        self.frontier.max_ingress_proofs_per_tx
    }

    /// Get the maximum number of ingress proofs per signer and transaction at a specific timestamp.
    /// Only Frontier sets this value, so the timestamp does not change the result.
    pub fn max_ingress_proofs_per_signer_per_tx_at(&self, _timestamp: UnixTimestamp) -> u16 {
        self.frontier.max_ingress_proofs_per_signer_per_tx
    }

    /// Get the maximum number of ingress proofs per block at a specific timestamp.
    /// Only Frontier sets this value, so the timestamp does not change the result.
    pub fn max_ingress_proofs_per_block_at(&self, _timestamp: UnixTimestamp) -> u16 {
        self.frontier.max_ingress_proofs_per_block
    }

    /// Get the number of ingress proofs from assignees required at a specific timestamp (in seconds).
    /// Only Frontier sets this value, so the timestamp does not change the result.
    pub fn number_of_ingress_proofs_from_assignees_at(&self, _timestamp: UnixTimestamp) -> u8 {
        self.frontier.number_of_ingress_proofs_from_assignees
    }

    #[must_use]
    pub fn aurora_at(&self, timestamp: UnixTimestamp) -> Option<&Aurora> {
        self.aurora
            .as_ref()
            .filter(|f| timestamp >= f.activation_timestamp)
    }

    /// Get the Cascade hardfork config if it is active at the given timestamp
    /// (in seconds). Raw timestamp check — epoch alignment is the caller's
    /// concern (pass an epoch block's timestamp for epoch-aligned semantics).
    #[must_use]
    pub fn cascade_at(&self, timestamp: UnixTimestamp) -> Option<&Cascade> {
        self.cascade
            .as_ref()
            .filter(|f| timestamp >= f.activation_timestamp)
    }

    /// Check if the Cascade hardfork is active at the given timestamp (in seconds).
    #[must_use]
    pub fn is_cascade_active_at(&self, timestamp: UnixTimestamp) -> bool {
        self.cascade_at(timestamp).is_some()
    }

    /// Check if the Echo hardfork is active at the given block height.
    #[must_use]
    pub fn is_echo_active_at_height(&self, height: u64) -> bool {
        self.echo
            .as_ref()
            .is_some_and(|f| height >= f.activation_height)
    }

    /// Cascade's activation state at a block's OWN timestamp (in seconds).
    ///
    /// This is the value epoch processing uses (the epoch block's own timestamp
    /// decides the epoch it opens), and therefore the value everything that must
    /// stay in lockstep with epoch processing must use — never the epoch-aligned
    /// [`ForEpoch`] state, which lags for the whole activation epoch.
    #[must_use]
    pub fn cascade_for_block(&self, timestamp: UnixTimestamp) -> ForBlock<Cascade> {
        ForBlock::new(self.is_cascade_active_at(timestamp))
    }

    /// Delta's activation state at a block's OWN timestamp (in seconds), with
    /// its parameters while active.
    ///
    /// Named like [`Self::cascade_for_block`] because the scope is the same — a
    /// block's own timestamp decides activation. It carries the fork's parameters
    /// rather than a [`ForBlock`] tag because epoch processing needs them.
    #[must_use]
    pub fn delta_for_block(&self, timestamp: UnixTimestamp) -> Activation<Delta> {
        self.delta
            .filter(|f| timestamp >= f.activation_timestamp)
            .into()
    }

    /// Check if the Borealis hardfork is active at the given timestamp (in seconds).
    #[must_use]
    pub fn is_borealis_active_at(&self, timestamp: UnixTimestamp) -> bool {
        self.borealis
            .as_ref()
            .is_some_and(|f| timestamp >= f.activation_timestamp)
    }

    /// Whether a data ledger may legitimately be absent from a block.
    ///
    /// Only the Cascade term ledgers (OneYear/ThirtyDay) qualify, and only before
    /// Cascade activates. This uses the block's own `timestamp` as a proxy,
    /// whereas the authoritative ledger-set check (`extract_data_ledgers`) is
    /// epoch-aligned (`cascade_for_epoch`). In the window between
    /// Cascade's activation timestamp and the next epoch boundary the two can
    /// disagree, so callers treat an "unexpected" absence as a warning — the
    /// block's shape is already validated upstream — and degrade gracefully
    /// rather than aborting.
    #[must_use]
    pub fn ledger_absence_expected(&self, ledger_id: u32, timestamp: UnixTimestamp) -> bool {
        matches!(
            DataLedger::try_from(ledger_id),
            Ok(DataLedger::OneYear | DataLedger::ThirtyDay)
        ) && !self.is_cascade_active_at(timestamp)
    }

    /// Look up `ledger_id` in `block`, classifying a missing entry as either an
    /// expected pre-activation gap or an invariant violation. This is the single
    /// source of truth shared by the data-sync orchestrator and the block-tree
    /// guard, so the "expected vs unexpected" predicate cannot drift between the
    /// two layers — the kind of cross-layer drift that caused the 2026-06-11
    /// genesis incident.
    #[must_use]
    pub fn classify_data_ledger<'a>(
        &self,
        block: &'a IrysBlockHeader,
        ledger_id: u32,
    ) -> DataLedgerLookup<'a> {
        match block
            .data_ledgers
            .iter()
            .find(|dl| dl.ledger_id == ledger_id)
        {
            Some(dl) => DataLedgerLookup::Present(dl),
            None if self.ledger_absence_expected(ledger_id, block.timestamp_secs()) => {
                DataLedgerLookup::ExpectedAbsent
            }
            None => DataLedgerLookup::UnexpectedAbsent,
        }
    }

    /// Check if a commitment transaction version is valid at a given timestamp.
    /// Returns true if no hardfork is active or if version meets minimum requirement.
    #[must_use]
    pub fn is_commitment_version_valid(&self, version: u8, timestamp: UnixTimestamp) -> bool {
        self.aurora_at(timestamp)
            .is_none_or(|aurora| version >= aurora.minimum_commitment_tx_version)
    }

    /// Get the minimum required commitment transaction version at a given timestamp.
    /// Returns None if no version requirement is active.
    #[must_use]
    pub fn minimum_commitment_version_at(&self, timestamp: UnixTimestamp) -> Option<u8> {
        self.aurora_at(timestamp)
            .map(|aurora| aurora.minimum_commitment_tx_version)
    }

    /// Check if `timestamp` is within `tolerance_millis` of an activation that changes the
    /// allowed commitment versions. In this window, nodes with different clocks can apply
    /// different version rules.
    #[must_use]
    pub fn is_near_commitment_version_change(
        &self,
        timestamp: UnixTimestamp,
        tolerance_millis: u128,
    ) -> bool {
        self.aurora.as_ref().is_some_and(|aurora| {
            let distance_secs = timestamp
                .as_secs()
                .abs_diff(aurora.activation_timestamp.as_secs());
            u128::from(distance_secs) * 1000 <= tolerance_millis
        })
    }

    /// Retain only commitment transactions that meet the minimum version requirement.
    /// Removes transactions that don't meet the minimum version requirement at the given timestamp.
    pub fn retain_valid_commitment_versions<T: VersionDiscriminant>(
        &self,
        commitments: &mut Vec<T>,
        timestamp: UnixTimestamp,
    ) {
        if let Some(min_version) = self.minimum_commitment_version_at(timestamp) {
            commitments.retain(|tx| tx.version() >= min_version);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn test_frontier_params() {
        let config = IrysHardforkConfig {
            frontier: FrontierParams {
                number_of_ingress_proofs_total: 5,
                max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                max_ingress_proofs_per_block: 2_200,
                max_ingress_proofs_per_signer_per_tx: default_max_ingress_proofs_per_signer_per_tx(
                ),
                number_of_ingress_proofs_from_assignees: 2,
            },
            aurora: None,
            borealis: None,
            cascade: None,
            delta: None,
            echo: None,
            fission: None,
        };

        assert_eq!(
            config.number_of_ingress_proofs_total_at(UnixTimestamp::from_secs(0)),
            5
        );
        assert_eq!(
            config.number_of_ingress_proofs_from_assignees_at(UnixTimestamp::from_secs(0)),
            2
        );

        // Same params at any timestamp since no next fork
        assert_eq!(
            config.number_of_ingress_proofs_total_at(UnixTimestamp::from_secs(1_000_000)),
            5
        );
    }

    #[test]
    fn test_aurora_params() {
        let config = IrysHardforkConfig {
            frontier: FrontierParams {
                number_of_ingress_proofs_total: 5,
                max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                max_ingress_proofs_per_block: 2_200,
                max_ingress_proofs_per_signer_per_tx: default_max_ingress_proofs_per_signer_per_tx(
                ),
                number_of_ingress_proofs_from_assignees: 2,
            },
            aurora: Some(Aurora {
                activation_timestamp: UnixTimestamp::from_secs(1500),
                minimum_commitment_tx_version: 2,
            }),
            borealis: None,
            cascade: None,
            delta: None,
            echo: None,
            fission: None,
        };

        // Before activation timestamp
        let aurora = config.aurora_at(UnixTimestamp::from_secs(1499));
        assert!(aurora.is_none());

        // At activation timestamp
        let aurora = config.aurora_at(UnixTimestamp::from_secs(1500));
        assert_eq!(aurora, config.aurora.as_ref());

        // After activation timestamp
        let aurora = config.aurora_at(UnixTimestamp::from_secs(1501));
        assert_eq!(aurora, config.aurora.as_ref());
    }

    #[test]
    fn test_cascade_at() {
        let config = IrysHardforkConfig {
            frontier: FrontierParams {
                number_of_ingress_proofs_total: 5,
                max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                max_ingress_proofs_per_block: 2_200,
                max_ingress_proofs_per_signer_per_tx: default_max_ingress_proofs_per_signer_per_tx(
                ),
                number_of_ingress_proofs_from_assignees: 2,
            },
            aurora: None,
            borealis: None,
            cascade: Some(Cascade {
                activation_timestamp: UnixTimestamp::from_secs(1500),
                one_year_epoch_length: 365,
                thirty_day_epoch_length: 30,
                annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
            }),
            delta: None,
            echo: None,
            fission: None,
        };

        // Before activation timestamp
        assert!(config.cascade_at(UnixTimestamp::from_secs(1499)).is_none());
        assert!(!config.is_cascade_active_at(UnixTimestamp::from_secs(1499)));

        // At activation timestamp
        assert_eq!(
            config.cascade_at(UnixTimestamp::from_secs(1500)),
            config.cascade.as_ref()
        );
        assert!(config.is_cascade_active_at(UnixTimestamp::from_secs(1500)));

        // After activation timestamp
        assert_eq!(
            config.cascade_at(UnixTimestamp::from_secs(1501)),
            config.cascade.as_ref()
        );
        assert!(config.is_cascade_active_at(UnixTimestamp::from_secs(1501)));

        // No cascade configured
        let no_cascade = IrysHardforkConfig {
            cascade: None,
            delta: None,
            fission: None,
            ..config
        };
        assert!(
            no_cascade
                .cascade_at(UnixTimestamp::from_secs(2000))
                .is_none()
        );
        assert!(!no_cascade.is_cascade_active_at(UnixTimestamp::from_secs(2000)));
    }

    #[test]
    fn test_ledger_absence_expected() {
        let config = IrysHardforkConfig {
            frontier: FrontierParams {
                number_of_ingress_proofs_total: 5,
                max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                max_ingress_proofs_per_block: 2_200,
                max_ingress_proofs_per_signer_per_tx: default_max_ingress_proofs_per_signer_per_tx(
                ),
                number_of_ingress_proofs_from_assignees: 2,
            },
            aurora: None,
            borealis: None,
            cascade: Some(Cascade {
                activation_timestamp: UnixTimestamp::from_secs(1500),
                one_year_epoch_length: 365,
                thirty_day_epoch_length: 30,
                annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
            }),
            delta: None,
            echo: None,
            fission: None,
        };

        let before = UnixTimestamp::from_secs(1499);
        let at = UnixTimestamp::from_secs(1500);

        // Cascade term ledgers may be legitimately absent only before activation.
        assert!(config.ledger_absence_expected(DataLedger::OneYear as u32, before));
        assert!(config.ledger_absence_expected(DataLedger::ThirtyDay as u32, before));
        assert!(!config.ledger_absence_expected(DataLedger::OneYear as u32, at));
        assert!(!config.ledger_absence_expected(DataLedger::ThirtyDay as u32, at));

        // Publish/Submit are never Cascade-gated: their absence is never expected.
        assert!(!config.ledger_absence_expected(DataLedger::Publish as u32, before));
        assert!(!config.ledger_absence_expected(DataLedger::Submit as u32, before));

        // With Cascade unconfigured the term ledgers never exist, so their
        // absence is always expected (never an invariant violation).
        let no_cascade = IrysHardforkConfig {
            cascade: None,
            delta: None,
            fission: None,
            ..config
        };
        assert!(no_cascade.ledger_absence_expected(DataLedger::OneYear as u32, at));
        assert!(!no_cascade.ledger_absence_expected(DataLedger::Publish as u32, at));
    }

    #[test]
    fn test_classify_data_ledger() {
        // Mock header carries Publish + Submit only (no term ledgers).
        let block = IrysBlockHeader::new_mock_header();
        let genesis_secs = block.timestamp_secs().as_secs();

        let make = |activation_secs: u64| IrysHardforkConfig {
            frontier: FrontierParams {
                number_of_ingress_proofs_total: 5,
                max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                max_ingress_proofs_per_block: 2_200,
                max_ingress_proofs_per_signer_per_tx: default_max_ingress_proofs_per_signer_per_tx(
                ),
                number_of_ingress_proofs_from_assignees: 2,
            },
            aurora: None,
            borealis: None,
            cascade: Some(Cascade {
                activation_timestamp: UnixTimestamp::from_secs(activation_secs),
                one_year_epoch_length: 365,
                thirty_day_epoch_length: 30,
                annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
            }),
            delta: None,
            echo: None,
            fission: None,
        };

        // Cascade active at the block's timestamp.
        let active = make(1);
        assert!(matches!(
            active.classify_data_ledger(&block, DataLedger::Publish as u32),
            DataLedgerLookup::Present(_)
        ));
        // Term ledger missing while Cascade is active → invariant violation.
        assert!(matches!(
            active.classify_data_ledger(&block, DataLedger::OneYear as u32),
            DataLedgerLookup::UnexpectedAbsent
        ));

        // Cascade configured but not yet active at the block's timestamp →
        // a missing term ledger is an expected pre-activation gap.
        let pre_activation = make(genesis_secs + 1_000_000);
        assert!(matches!(
            pre_activation.classify_data_ledger(&block, DataLedger::OneYear as u32),
            DataLedgerLookup::ExpectedAbsent
        ));
    }

    #[test]
    fn test_is_borealis_active_at() {
        let config = IrysHardforkConfig {
            frontier: FrontierParams {
                number_of_ingress_proofs_total: 5,
                max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                max_ingress_proofs_per_block: 2_200,
                max_ingress_proofs_per_signer_per_tx: default_max_ingress_proofs_per_signer_per_tx(
                ),
                number_of_ingress_proofs_from_assignees: 2,
            },
            aurora: None,
            borealis: Some(Borealis {
                activation_timestamp: UnixTimestamp::from_secs(1500),
            }),
            cascade: None,
            delta: None,
            echo: None,
            fission: None,
        };

        assert!(!config.is_borealis_active_at(UnixTimestamp::from_secs(1499)));
        assert!(config.is_borealis_active_at(UnixTimestamp::from_secs(1500)));
        assert!(config.is_borealis_active_at(UnixTimestamp::from_secs(1501)));

        let no_borealis = IrysHardforkConfig {
            borealis: None,
            ..config
        };
        assert!(!no_borealis.is_borealis_active_at(UnixTimestamp::from_secs(2000)));
    }

    #[test]
    fn test_delta_for_block_activation_boundary() {
        let config = IrysHardforkConfig {
            frontier: FrontierParams {
                number_of_ingress_proofs_total: 5,
                max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                max_ingress_proofs_per_block: 2_200,
                max_ingress_proofs_per_signer_per_tx: default_max_ingress_proofs_per_signer_per_tx(
                ),
                number_of_ingress_proofs_from_assignees: 0,
            },
            aurora: None,
            borealis: None,
            cascade: None,
            delta: Some(Delta {
                activation_timestamp: UnixTimestamp::from_secs(1500),
                initial_slots_per_new_ledger: NonZeroU64::new(2).expect("non-zero"),
                capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
                ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(
                ),
                token_price_safe_range: Delta::default_token_price_safe_range(),
                ema_price_adjustment_interval: Delta::default_ema_price_adjustment_interval(),
            }),
            echo: None,
            fission: None,
        };

        assert_eq!(
            config.delta_for_block(UnixTimestamp::from_secs(1499)),
            Activation::Inactive
        );
        let Activation::Active(delta) = config.delta_for_block(UnixTimestamp::from_secs(1500))
        else {
            panic!("delta must be active at its activation timestamp");
        };
        assert_eq!(delta.initial_slots_per_new_ledger.get(), 2);
        assert!(matches!(
            config.delta_for_block(UnixTimestamp::from_secs(1501)),
            Activation::Active(_)
        ));

        // Unconfigured means never active.
        let no_delta = IrysHardforkConfig {
            delta: None,
            fission: None,
            ..config
        };
        assert_eq!(
            no_delta.delta_for_block(UnixTimestamp::from_secs(u64::MAX)),
            Activation::Inactive
        );
    }

    #[test]
    fn is_echo_active_at_height_resolves_at_the_height() {
        let mut config = crate::ConsensusConfig::testing().hardforks;
        config.echo = None;
        assert!(!config.is_echo_active_at_height(u64::MAX));

        config.echo = Some(Echo {
            activation_height: 2_779_313,
        });
        assert!(!config.is_echo_active_at_height(2_779_312));
        assert!(config.is_echo_active_at_height(2_779_313));
        assert!(config.is_echo_active_at_height(2_779_314));
    }

    #[test]
    fn test_delta_toml_defaults_initial_slots() {
        let toml_str = "
            [frontier]
            number_of_ingress_proofs_total = 5
            number_of_ingress_proofs_from_assignees = 0

            [delta]
            activation_timestamp = \"2026-09-01T00:00:00+00:00\"
        ";
        let config: IrysHardforkConfig = toml::from_str(toml_str).unwrap();
        let delta = config.delta.expect("delta must parse");
        assert_eq!(delta.initial_slots_per_new_ledger.get(), 1);
        assert_eq!(
            delta.ingress_proof_reward_pool_percent,
            Delta::default_ingress_proof_reward_pool_percent()
        );
        // The oracle price bound narrows to 10% and the EMA interval doubles to 20 blocks.
        assert_eq!(
            delta.token_price_safe_range,
            Amount::percentage(dec!(0.1)).unwrap()
        );
        assert_eq!(delta.ema_price_adjustment_interval, 20);
    }

    #[test]
    fn ingress_proof_caps_default_when_absent_from_toml() {
        let config: IrysHardforkConfig = toml::from_str(
            "
            [frontier]
            number_of_ingress_proofs_total = 5
            number_of_ingress_proofs_from_assignees = 0
            ",
        )
        .unwrap();

        assert_eq!(config.frontier.max_ingress_proofs_per_tx, 80);
        assert_eq!(
            config.max_ingress_proofs_per_tx_at(UnixTimestamp::from_secs(0)),
            80
        );
        assert_eq!(config.frontier.max_ingress_proofs_per_signer_per_tx, 8);
        assert_eq!(
            config.max_ingress_proofs_per_signer_per_tx_at(UnixTimestamp::from_secs(0)),
            8
        );
        assert_eq!(config.frontier.max_ingress_proofs_per_block, 2_200);
        assert_eq!(
            config.max_ingress_proofs_per_block_at(UnixTimestamp::from_secs(0)),
            2_200
        );
    }

    /// The table documented in docs/partition-resize-operations.md parses, and
    /// Fission is independent of Delta.
    #[test]
    fn test_fission_toml_parses_without_delta() {
        let toml_str = "
            [frontier]
            number_of_ingress_proofs_total = 5
            number_of_ingress_proofs_from_assignees = 0

            [fission]
            activation_timestamp = \"2027-01-01T00:00:00+00:00\"
            partition_chunks = 14500000
            recall_chunks = 80
            target_ingress_bytes_per_second = 20000000
            minimum_partition_ids = 0
            entropy_packing_iterations = 66000000
        ";
        let config: IrysHardforkConfig = toml::from_str(toml_str).unwrap();
        assert!(config.delta.is_none());
        let fission = config.fission.expect("fission must parse");
        assert_eq!(
            fission,
            Fission::proposed(UnixTimestamp::from_secs(1_798_761_600))
        );
    }

    /// `entropy_packing_iterations` is required: a `[fission]` table that omits
    /// it does not parse, and one that sets it does.
    #[test]
    fn fission_toml_requires_packing_iterations() {
        let without = "
            [frontier]
            number_of_ingress_proofs_total = 5
            number_of_ingress_proofs_from_assignees = 0

            [fission]
            activation_timestamp = \"2027-01-01T00:00:00+00:00\"
            partition_chunks = 14500000
            recall_chunks = 80
            target_ingress_bytes_per_second = 20000000
            minimum_partition_ids = 0
        ";
        assert!(toml::from_str::<IrysHardforkConfig>(without).is_err());

        let with = "
            [frontier]
            number_of_ingress_proofs_total = 5
            number_of_ingress_proofs_from_assignees = 0

            [fission]
            activation_timestamp = \"2027-01-01T00:00:00+00:00\"
            partition_chunks = 14500000
            recall_chunks = 80
            target_ingress_bytes_per_second = 20000000
            minimum_partition_ids = 0
            entropy_packing_iterations = 66000000
        ";
        let config: IrysHardforkConfig = toml::from_str(with).expect("fission with iterations");
        assert_eq!(
            config.fission.expect("fission").entropy_packing_iterations,
            66_000_000
        );
    }

    /// The optional fixed activation value parses as a decimal string.
    #[test]
    fn test_fission_toml_parses_fixed_activation_difficulty() {
        let toml_str = "
            [frontier]
            number_of_ingress_proofs_total = 5
            number_of_ingress_proofs_from_assignees = 0

            [fission]
            activation_timestamp = \"2027-01-01T00:00:00+00:00\"
            partition_chunks = 14500000
            recall_chunks = 80
            target_ingress_bytes_per_second = 20000000
            minimum_partition_ids = 0
            entropy_packing_iterations = 66000000
            activation_difficulty = \"1000000\"
        ";
        let config: IrysHardforkConfig = toml::from_str(toml_str).unwrap();
        let fission = config.fission.expect("fission must parse");
        assert_eq!(
            fission,
            Fission {
                activation_difficulty: Some(crate::U256::from(1_000_000_u64)),
                ..Fission::proposed(UnixTimestamp::from_secs(1_798_761_600))
            }
        );
    }

    #[test]
    fn test_toml_serialization() {
        let config = IrysHardforkConfig {
            frontier: FrontierParams {
                number_of_ingress_proofs_total: 1,
                max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                max_ingress_proofs_per_block: 2_200,
                max_ingress_proofs_per_signer_per_tx: default_max_ingress_proofs_per_signer_per_tx(
                ),
                number_of_ingress_proofs_from_assignees: 0,
            },
            aurora: None,
            borealis: None,
            cascade: None,
            delta: None,
            echo: Echo::from_genesis(),
            fission: None,
        };

        let toml_str = toml::to_string_pretty(&config).unwrap();
        let parsed: IrysHardforkConfig = toml::from_str(&toml_str).unwrap();
        assert_eq!(config, parsed);
    }

    #[test]
    fn test_toml_deserialization_complete() {
        // Full config with all fields specified
        let toml_str = "
            [frontier]
            number_of_ingress_proofs_total = 5
            number_of_ingress_proofs_from_assignees = 2
        ";
        let config: IrysHardforkConfig = toml::from_str(toml_str).unwrap();

        assert_eq!(config.frontier.number_of_ingress_proofs_total, 5);
        assert_eq!(config.frontier.number_of_ingress_proofs_from_assignees, 2);
        assert!(config.delta.is_none());
        // Omitting [echo] leaves Echo disabled (consistent with other optional hardforks).
        assert!(config.echo.is_none());
    }

    #[test]
    fn test_toml_echo_none_roundtrip_stays_none() {
        let mut consensus = crate::ConsensusConfig::testing();
        consensus.hardforks.echo = None;
        let original_hash = consensus.keccak256_hash();

        let toml_str = toml::to_string_pretty(&consensus).unwrap();
        let parsed: crate::ConsensusConfig = toml::from_str(&toml_str).unwrap();

        assert!(parsed.hardforks.echo.is_none());
        assert_eq!(parsed, consensus);
        assert_eq!(parsed.keccak256_hash(), original_hash);
    }

    #[test]
    fn test_toml_echo_activation_height_is_kept() {
        let toml_str = "
            [frontier]
            number_of_ingress_proofs_total = 5
            number_of_ingress_proofs_from_assignees = 2

            [echo]
            activation_height = 2779313
        ";
        let config: IrysHardforkConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(
            config.echo,
            Some(Echo {
                activation_height: 2_779_313
            })
        );
    }

    proptest! {
        /// Property: aurora_at returns None for timestamps before activation
        #[test]
        fn aurora_inactive_before_activation(
            activation_ts in 1_u64..u64::MAX,
            query_offset in 1_u64..10000_u64,
            min_version in 1_u8..=255_u8,
        ) {
            let query_ts = activation_ts.saturating_sub(query_offset);
            // Skip if query_ts >= activation_ts (would be at or after activation)
            prop_assume!(query_ts < activation_ts);

            let config = IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 1,
                    max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx:
                        default_max_ingress_proofs_per_signer_per_tx(),
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: Some(Aurora {
                    activation_timestamp: UnixTimestamp::from_secs(activation_ts),
                    minimum_commitment_tx_version: min_version,
                }),
                borealis: None,
                cascade: None,
                delta: None,
                echo: None,
                fission: None,
            };

            prop_assert!(config.aurora_at(UnixTimestamp::from_secs(query_ts)).is_none());
        }

        /// Property: aurora_at returns Some for timestamps at or after activation
        #[test]
        fn aurora_active_at_and_after_activation(
            activation_ts in 0_u64..u64::MAX / 2,
            query_offset in 0_u64..10000_u64,
            min_version in 1_u8..=255_u8,
        ) {
            let query_ts = activation_ts.saturating_add(query_offset);

            let config = IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 1,
                    max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx:
                        default_max_ingress_proofs_per_signer_per_tx(),
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: Some(Aurora {
                    activation_timestamp: UnixTimestamp::from_secs(activation_ts),
                    minimum_commitment_tx_version: min_version,
                }),
                borealis: None,
                cascade: None,
                delta: None,
                echo: None,
                fission: None,
            };

            let result = config.aurora_at(UnixTimestamp::from_secs(query_ts));
            prop_assert!(result.is_some());
            prop_assert_eq!(result.unwrap().minimum_commitment_tx_version, min_version);
        }

        /// Property: aurora_at always returns None when aurora is not configured
        #[test]
        fn aurora_disabled_always_none(query_ts in 0_u64..u64::MAX) {
            let config = IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 1,
                    max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx:
                        default_max_ingress_proofs_per_signer_per_tx(),
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: None,
                borealis: None,
                cascade: None,
                delta: None,
                echo: None,
                fission: None,
            };

            prop_assert!(config.aurora_at(UnixTimestamp::from_secs(query_ts)).is_none());
        }

        /// Property: version validation is correct across boundaries
        /// V1 (version=1) should be rejected when aurora is active and min_version >= 2
        #[test]
        fn version_validation_property(
            activation_ts in 1000_u64..u64::MAX / 2,
            time_offset in 0_i64..2000_i64,
            tx_version in 1_u8..=3_u8,
            min_version in 1_u8..=3_u8,
        ) {
            let query_ts = if time_offset >= 0 {
                activation_ts.saturating_add(time_offset as u64)
            } else {
                activation_ts.saturating_sub(time_offset.unsigned_abs())
            };

            let config = IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 1,
                    max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx:
                        default_max_ingress_proofs_per_signer_per_tx(),
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: Some(Aurora {
                    activation_timestamp: UnixTimestamp::from_secs(activation_ts),
                    minimum_commitment_tx_version: min_version,
                }),
                borealis: None,
                cascade: None,
                delta: None,
                echo: None,
                fission: None,
            };

            let aurora = config.aurora_at(UnixTimestamp::from_secs(query_ts));
            let is_active = query_ts >= activation_ts;
            let version_accepted = aurora.is_none_or(|a| tx_version >= a.minimum_commitment_tx_version);

            // If aurora is active, version must meet minimum; otherwise always accepted
            if is_active {
                prop_assert_eq!(version_accepted, tx_version >= min_version);
            } else {
                prop_assert!(version_accepted);
            }
        }
    }

    mod commitment_version_helpers {
        use super::*;
        use rstest::rstest;

        fn config_with_aurora(activation_secs: u64, min_version: u8) -> IrysHardforkConfig {
            IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 1,
                    max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx:
                        default_max_ingress_proofs_per_signer_per_tx(),
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: Some(Aurora {
                    activation_timestamp: UnixTimestamp::from_secs(activation_secs),
                    minimum_commitment_tx_version: min_version,
                }),
                borealis: None,
                cascade: None,
                delta: None,
                echo: None,
                fission: None,
            }
        }

        fn config_without_aurora() -> IrysHardforkConfig {
            IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 1,
                    max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx:
                        default_max_ingress_proofs_per_signer_per_tx(),
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: None,
                borealis: None,
                cascade: None,
                delta: None,
                echo: None,
                fission: None,
            }
        }

        #[rstest]
        #[case::before_activation_v1_valid(999, 1, true)]
        #[case::before_activation_v2_valid(999, 2, true)]
        #[case::at_activation_v1_invalid(1000, 1, false)]
        #[case::at_activation_v2_valid(1000, 2, true)]
        #[case::after_activation_v1_invalid(1001, 1, false)]
        #[case::after_activation_v2_valid(1001, 2, true)]
        #[case::after_activation_v3_valid(1001, 3, true)]
        fn test_is_commitment_version_valid(
            #[case] timestamp_secs: u64,
            #[case] version: u8,
            #[case] expected_valid: bool,
        ) {
            let config = config_with_aurora(1000, 2);
            assert_eq!(
                config
                    .is_commitment_version_valid(version, UnixTimestamp::from_secs(timestamp_secs)),
                expected_valid
            );
        }

        #[rstest]
        #[case::v1_always_valid_without_aurora(0, 1, true)]
        #[case::v1_valid_at_max_time(u64::MAX, 1, true)]
        fn test_is_commitment_version_valid_no_aurora(
            #[case] timestamp_secs: u64,
            #[case] version: u8,
            #[case] expected_valid: bool,
        ) {
            let config = config_without_aurora();
            assert_eq!(
                config
                    .is_commitment_version_valid(version, UnixTimestamp::from_secs(timestamp_secs)),
                expected_valid
            );
        }

        #[rstest]
        #[case::before_activation_no_minimum(999, None)]
        #[case::at_activation_minimum_2(1000, Some(2))]
        #[case::after_activation_minimum_2(1001, Some(2))]
        fn test_minimum_commitment_version_at(
            #[case] timestamp_secs: u64,
            #[case] expected: Option<u8>,
        ) {
            let config = config_with_aurora(1000, 2);
            assert_eq!(
                config.minimum_commitment_version_at(UnixTimestamp::from_secs(timestamp_secs)),
                expected
            );
        }

        #[test]
        fn retain_valid_commitment_versions_filters_below_minimum() {
            struct TestTx(u8);
            impl VersionDiscriminant for TestTx {
                fn version(&self) -> u8 {
                    self.0
                }
            }

            let config = config_with_aurora(1000, 2);
            let mut txs = vec![TestTx(1), TestTx(2), TestTx(3), TestTx(1)];

            config.retain_valid_commitment_versions(&mut txs, UnixTimestamp::from_secs(1001));
            let versions: Vec<u8> = txs.iter().map(|t| t.0).collect();
            assert_eq!(versions, vec![2, 3]);

            let mut txs_before = vec![TestTx(1), TestTx(2)];
            config.retain_valid_commitment_versions(&mut txs_before, UnixTimestamp::from_secs(999));
            let versions_before: Vec<u8> = txs_before.iter().map(|t| t.0).collect();
            assert_eq!(versions_before, vec![1, 2]);
        }
    }

    mod cascade_tests {
        use super::*;

        fn base_config() -> IrysHardforkConfig {
            IrysHardforkConfig {
                frontier: FrontierParams {
                    number_of_ingress_proofs_total: 1,
                    max_ingress_proofs_per_tx: default_max_ingress_proofs_per_tx(),
                    max_ingress_proofs_per_block: 2_200,
                    max_ingress_proofs_per_signer_per_tx:
                        default_max_ingress_proofs_per_signer_per_tx(),
                    number_of_ingress_proofs_from_assignees: 0,
                },
                aurora: None,
                borealis: None,
                cascade: None,
                delta: None,
                echo: None,
                fission: None,
            }
        }

        #[test]
        fn test_cascade_serde_toml_roundtrip() {
            let config = IrysHardforkConfig {
                cascade: Some(Cascade {
                    activation_timestamp: UnixTimestamp::from_secs(5000),
                    one_year_epoch_length: 365,
                    thirty_day_epoch_length: 30,
                    annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
                }),
                delta: None,
                echo: Echo::from_genesis(),
                fission: None,
                ..base_config()
            };
            let toml_str = toml::to_string_pretty(&config).unwrap();
            assert!(toml_str.contains("[cascade]"));
            assert!(toml_str.contains("activation_timestamp"));

            let deserialized: IrysHardforkConfig = toml::from_str(&toml_str).unwrap();
            assert_eq!(deserialized, config);
        }

        #[test]
        fn test_cascade_serde_default_epoch_lengths() {
            let toml_str = r#"
                [frontier]
                number_of_ingress_proofs_total = 1
                number_of_ingress_proofs_from_assignees = 0

                [cascade]
                activation_timestamp = "1970-01-01T00:16:40+00:00"
            "#;
            let config: IrysHardforkConfig = toml::from_str(toml_str).unwrap();
            let cascade = config.cascade.unwrap();
            assert_eq!(cascade.activation_timestamp, UnixTimestamp::from_secs(1000));
            assert_eq!(cascade.one_year_epoch_length, 365);
            assert_eq!(cascade.thirty_day_epoch_length, 30);
            // Default annual_cost_per_gb should be $0.028
            let expected = Amount::token(dec!(0.028)).unwrap();
            assert_eq!(cascade.annual_cost_per_gb, expected);
        }

        #[test]
        fn test_cascade_serde_custom_annual_cost() {
            let toml_str = r#"
                [frontier]
                number_of_ingress_proofs_total = 1
                number_of_ingress_proofs_from_assignees = 0

                [cascade]
                activation_timestamp = "1970-01-01T00:33:20+00:00"
                annual_cost_per_gb = 0.05
            "#;
            let config: IrysHardforkConfig = toml::from_str(toml_str).unwrap();
            let cascade = config.cascade.as_ref().unwrap();
            assert_eq!(cascade.activation_timestamp, UnixTimestamp::from_secs(2000));
            let expected = Amount::token(dec!(0.05)).unwrap();
            assert_eq!(cascade.annual_cost_per_gb, expected);

            // Roundtrip
            let toml_out = toml::to_string_pretty(&config).unwrap();
            let reparsed: IrysHardforkConfig = toml::from_str(&toml_out).unwrap();
            assert_eq!(reparsed, config);
        }
    }
}
