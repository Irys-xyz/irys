//! Fission hardfork: partition-resize geometry and deterministic capacity arithmetic.
//! These rules are resolved from the parent epoch snapshot, never wall-clock time.
use crate::{
    ConsensusConfig, H256, IrysBlockHeader, U256, UnixTimestamp,
    serialization::unix_timestamp_string_serde,
};
use eyre::{Result, ensure};
use serde::{Deserialize, Serialize};

/// Why a partition-resize epoch transition is invalid. Consensus errors: an
/// epoch block hitting one of these is rejected, never a node panic.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PartitionResizeError {
    /// The rollout assumes existing partitions hold entropy only; activating
    /// under live ledger data would orphan reserved offsets above the new size.
    #[error("partition resize requires empty data ledgers at activation")]
    NonEmptyLedgers,
    /// Checked arithmetic overflowed. Counts are config-bounded, so reaching
    /// this means a misconfiguration.
    #[error("partition resize arithmetic overflow: {0}")]
    Overflow(&'static str),
    #[error("chunk size must be nonzero")]
    ZeroChunkSize,
}

/// The geometry for children of a particular epoch snapshot. Network/genesis
/// configuration stays immutable; callers resolve this once from their ancestry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PartitionGeometry {
    #[serde(with = "crate::serialization::string_u64")]
    pub partition_chunks: u64,
    #[serde(with = "crate::serialization::string_u64")]
    pub recall_chunks: u64,
    #[serde(with = "crate::serialization::string_u64")]
    pub sampling_origin: u64,
}

impl PartitionGeometry {
    pub fn legacy(config: &ConsensusConfig) -> Self {
        Self {
            partition_chunks: config.num_chunks_in_partition,
            recall_chunks: config.num_chunks_in_recall_range,
            sampling_origin: 1,
        }
    }

    pub fn recall_ranges(self) -> u64 {
        self.partition_chunks.div_ceil(self.recall_chunks)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fission {
    /// Timestamp (seconds since epoch) at which this hardfork activates. Like
    /// Cascade, activation block E is the first epoch block whose timestamp
    /// meets or exceeds it. Genesis is E when its timestamp meets it.
    #[serde(with = "unix_timestamp_string_serde")]
    pub activation_timestamp: UnixTimestamp,
    pub partition_chunks: u64,
    pub recall_chunks: u64,
    pub target_ingress_bytes_per_second: u64,
    #[serde(default)]
    pub minimum_partition_ids: u64,
    /// Iterations for partitions assigned from activation on; earlier assignments keep theirs.
    pub entropy_packing_iterations: u32,
    /// Fixed genesis difficulty. It applies only when genesis is activation
    /// block E: startup refuses it when E is a later block, where it would
    /// also change E's fork-choice weight against a sibling that does not
    /// activate. Unset: the initial difficulty sized for the resized recall
    /// range.
    #[serde(default)]
    pub activation_difficulty: Option<U256>,
}

impl Fission {
    /// The proposed mainnet parameters, activating at `activation_timestamp`.
    /// There is deliberately no `Default`: an implicit activation time would be
    /// a consensus footgun.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn proposed(activation_timestamp: UnixTimestamp) -> Self {
        Self {
            activation_timestamp,
            partition_chunks: 14_500_000,
            recall_chunks: 80,
            target_ingress_bytes_per_second: 20_000_000,
            minimum_partition_ids: 0,
            entropy_packing_iterations: 66_000_000,
            activation_difficulty: None,
        }
    }

    pub fn validate(&self, config: &ConsensusConfig) -> Result<()> {
        // Echo and Fission start on different clocks, so this only checks that
        // Echo is configured. The schedule must still reach Echo's height
        // before Fission's timestamp.
        ensure!(
            config.hardforks.echo.is_some(),
            "fission requires the echo hardfork to be configured"
        );
        ensure!(
            self.partition_chunks > 0 && self.partition_chunks <= config.num_chunks_in_partition,
            "partition resize must retain a nonempty prefix of the old partition"
        );
        // Conservative chunk count ceiling matching `RelativeChunkOffset(i32)`
        // and `chunk_index_in_placement`: leaves room for `0..=i32::MAX - 1`
        // chunk offsets plus a one-past-the-end offset in `i32`.
        ensure!(
            self.partition_chunks <= u64::from(i32::MAX as u32),
            "partition offsets must fit RelativeChunkOffset (i32::MAX)"
        );
        ensure!(
            self.recall_chunks > 0 && self.partition_chunks.is_multiple_of(self.recall_chunks),
            "resized partition size must be divisible by its nonzero recall size"
        );
        ensure!(
            config
                .num_chunks_in_recall_range
                .is_multiple_of(self.recall_chunks),
            "partition resize recall reduction must be an integer factor"
        );
        ensure!(
            self.recall_chunks <= config.num_chunks_in_recall_range,
            "partition resize cannot increase the recall size"
        );
        ensure!(
            config.vdf.max_allowed_vdf_fork_steps
                >= self.partition_chunks.div_ceil(self.recall_chunks),
            "VDF cache is too small for resized sampling"
        );
        ensure!(
            config.epoch.num_blocks_in_epoch > 0
                && config.difficulty_adjustment.difficulty_adjustment_interval > 0,
            "partition resize requires nonzero epoch and difficulty intervals"
        );
        ensure!(
            self.target_ingress_bytes_per_second > 0,
            "partition resize ingress target must be nonzero"
        );
        ensure!(
            self.entropy_packing_iterations >= config.entropy_packing_iterations,
            "fission packing iterations ({}) must not be below the legacy count ({})",
            self.entropy_packing_iterations,
            config.entropy_packing_iterations
        );
        // Config validation does not reject a zero legacy count, so zero stays
        // invalid even when it is not below that count.
        ensure!(
            self.entropy_packing_iterations > 0,
            "partition resize packing iterations must be nonzero"
        );
        self.reserve_chunks(config)?;
        // `child_cumulative_diff` divides `U256::MAX - diff` by `factor`,
        // clamps `target` to at least 1, and adds `U256::MAX / target` (and
        // `next_cumulative_diff` divides `U256::MAX` by `U256::MAX - diff`
        // directly when `factor == 1`). Requiring `U256::MAX - diff >= 2 * factor`
        // ensures `target >= 2`, preventing a fixed Fission genesis difficulty
        // from saturating `cumulative_diff` to `U256::MAX` in a single increment.
        let factor = config.num_chunks_in_recall_range / self.recall_chunks;
        let min_gap = U256::from(factor) * U256::from(2);
        if let Some(diff) = self.activation_difficulty {
            ensure!(
                U256::MAX.saturating_sub(diff) >= min_gap,
                "activation_difficulty must be at least {min_gap} (2 * factor {factor}) below U256::MAX"
            );
        }
        Ok(())
    }

    /// Whether an epoch block at `height` with `timestamp` meets this fork's
    /// activation timestamp. E is the first such block on a branch, genesis
    /// included; callers track whether the fork already activated.
    pub fn is_activation_block(
        &self,
        num_blocks_in_epoch: u64,
        height: u64,
        timestamp: UnixTimestamp,
    ) -> bool {
        height.is_multiple_of(num_blocks_in_epoch) && timestamp >= self.activation_timestamp
    }

    pub fn reserve_chunks(&self, config: &ConsensusConfig) -> Result<u64, PartitionResizeError> {
        let bytes = u128::from(self.target_ingress_bytes_per_second)
            .checked_mul(u128::from(config.epoch.num_blocks_in_epoch))
            .and_then(|n| n.checked_mul(u128::from(config.difficulty_adjustment.block_time)))
            .ok_or(PartitionResizeError::Overflow("ingress reserve"))?;
        // `Config::validate` rejects `chunk_size == 0` before this can run.
        u64::try_from(bytes.div_ceil(u128::from(config.chunk_size)))
            .map_err(|_| PartitionResizeError::Overflow("ingress reserve"))
    }

    pub fn additional_slots(
        &self,
        reserved_chunks: u64,
        allocated_slots: u64,
        config: &ConsensusConfig,
    ) -> Result<u64, PartitionResizeError> {
        let required = (u128::from(reserved_chunks) + u128::from(self.reserve_chunks(config)?))
            .div_ceil(u128::from(self.partition_chunks));
        u64::try_from(required)
            .map(|required| required.saturating_sub(allocated_slots))
            .map_err(|_| PartitionResizeError::Overflow("slot requirement"))
    }

    pub fn preserved_id_floor(
        &self,
        count: u64,
        old_partition_chunks: u64,
    ) -> Result<u64, PartitionResizeError> {
        u64::try_from(
            (u128::from(count) * u128::from(old_partition_chunks))
                .div_ceil(u128::from(self.partition_chunks)),
        )
        .map_err(|_| PartitionResizeError::Overflow("partition-ID floor"))
    }

    /// Mining accepts hash >= difficulty, so there are MAX - difficulty + 1
    /// winners; widen that inclusive set, saturating at the entire 256-bit hash
    /// space.
    pub fn scaled_activation_difficulty(&self, difficulty: U256, old_recall_chunks: u64) -> U256 {
        let factor = U256::from(old_recall_chunks / self.recall_chunks);
        (U256::MAX - difficulty)
            .checked_add(U256::from(1))
            .and_then(|winners| winners.checked_mul(factor))
            .map_or(U256::zero(), |winners| {
                U256::MAX - (winners - U256::from(1))
            })
    }
}

/// Rebuilt with each branch's epoch snapshots, including during cold replay.
/// Keeping the original inventory floor prevents repeated expansion on later epochs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartitionResizeState {
    pub params: Fission,
    pub activation_height: u64,
    pub activation_hash: H256,
    pub sampling_origin: u64,
    pub preserved_id_floor: u64,
    pub reference_partition_chunks: u64,
}

impl PartitionResizeState {
    pub fn activate(
        params: Fission,
        config: &ConsensusConfig,
        block: &IrysBlockHeader,
        inventory: u64,
    ) -> Result<Self, PartitionResizeError> {
        if block.data_ledgers.iter().any(|l| l.total_chunks != 0) {
            return Err(PartitionResizeError::NonEmptyLedgers);
        }
        Ok(Self {
            params,
            activation_height: block.height,
            activation_hash: block.block_hash,
            sampling_origin: block
                .vdf_limiter_info
                .global_step_number
                .checked_add(1)
                .ok_or(PartitionResizeError::Overflow("sampling origin"))?,
            preserved_id_floor: params
                .preserved_id_floor(inventory, config.num_chunks_in_partition)?,
            reference_partition_chunks: config.num_chunks_in_partition,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mainnet_partition_resize_arithmetic() -> Result<()> {
        let config = ConsensusConfig::mainnet();
        let resize = Fission::proposed(UnixTimestamp::from_secs(0));
        resize.validate(&config)?;
        assert_eq!(
            resize.partition_chunks * config.chunk_size,
            3_801_088_000_000
        );
        assert_eq!(resize.partition_chunks / resize.recall_chunks, 181_250);
        assert_eq!(resize.reserve_chunks(&config)?, 6_591_797);
        assert_eq!(
            resize.preserved_id_floor(1000, config.num_chunks_in_partition)?,
            5210
        );
        assert_eq!(resize.additional_slots(0, 0, &config)?, 1);
        let reserve = resize.reserve_chunks(&config)?;
        assert_eq!(
            resize.additional_slots(resize.partition_chunks - reserve, 1, &config)?,
            0
        );
        assert_eq!(
            resize.additional_slots(resize.partition_chunks - reserve + 1, 1, &config)?,
            1
        );
        // Aggregate reservations only; no transaction crosses a slot in these tests.
        let reserved = 500_000_000_000_000_u64.div_ceil(config.chunk_size);
        assert_eq!(resize.additional_slots(reserved, 0, &config)?, 132);
        assert_eq!(resize.additional_slots(reserved, 200, &config)?, 0);
        Ok(())
    }

    /// Scheduled independently of Delta: Delta alone never activates Fission.
    #[test]
    fn delta_alone_never_activates_fission() {
        let mut config = ConsensusConfig::testing();
        config.epoch.num_blocks_in_epoch = 6;
        config.hardforks.fission = None;
        config.hardforks.delta = Some(crate::hardfork_config::Delta {
            activation_timestamp: UnixTimestamp::from_secs(0),
            initial_slots_per_new_ledger:
                crate::hardfork_config::Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent:
                crate::hardfork_config::Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent:
                crate::hardfork_config::Delta::default_ingress_proof_reward_pool_percent(),
            token_price_safe_range: crate::hardfork_config::Delta::default_token_price_safe_range(),
            ema_price_adjustment_interval:
                crate::hardfork_config::Delta::default_ema_price_adjustment_interval(),
        });
        let context = crate::consensus_context::EpochConsensusContext::new(&config, None);
        assert!(!context.resize_configured());
        assert!(!context.activates_at(12, UnixTimestamp::from_secs(100)));
    }

    #[test]
    fn partition_resize_difficulty_scales_inclusive_winners() {
        let resize = Fission::proposed(UnixTimestamp::from_secs(0));
        for winners in [1_u64, 2, 100, 1_000_000] {
            let diff = U256::MAX - U256::from(winners - 1);
            let new = resize.scaled_activation_difficulty(diff, 400);
            assert_eq!(U256::MAX - new + U256::from(1), U256::from(winners * 5));
        }
        for diff in [U256::zero(), U256::from(1), U256::MAX / U256::from(2)] {
            assert_eq!(resize.scaled_activation_difficulty(diff, 400), U256::zero());
        }
    }

    /// The fixed difficulty is used by the genesis builder only. Activation
    /// scaling does not use it.
    #[test]
    fn scaling_ignores_fixed_activation_difficulty() -> Result<()> {
        let config = ConsensusConfig::mainnet();
        let scaled = Fission::proposed(UnixTimestamp::from_secs(0));
        let fixed = Fission {
            activation_difficulty: Some(U256::from(12_345)),
            ..scaled
        };
        fixed.validate(&config)?;

        assert_eq!(
            fixed.scaled_activation_difficulty(U256::from(1_000_000), 400),
            scaled.scaled_activation_difficulty(U256::from(1_000_000), 400)
        );
        Ok(())
    }

    #[test]
    fn fission_proposed_packs_at_66m() {
        let fission = Fission::proposed(UnixTimestamp::from_secs(0));
        assert_eq!(fission.entropy_packing_iterations, 66_000_000);
        assert!(fission.validate(&ConsensusConfig::mainnet()).is_ok());
    }

    #[test]
    fn fission_rejects_zero_packing_iterations() {
        let fission = Fission {
            entropy_packing_iterations: 0,
            ..Fission::proposed(UnixTimestamp::from_secs(0))
        };
        assert!(fission.validate(&ConsensusConfig::mainnet()).is_err());
    }

    /// A positive count still fails when it is under the pre-Fission count.
    #[test]
    fn fission_rejects_packing_iterations_below_legacy() {
        let config = ConsensusConfig::mainnet();
        let legacy = config.entropy_packing_iterations;
        let below = legacy - 1;
        let fission = Fission {
            entropy_packing_iterations: below,
            ..Fission::proposed(UnixTimestamp::from_secs(0))
        };
        let err = fission
            .validate(&config)
            .expect_err("packing iterations below the legacy count must be rejected");
        let message = format!(
            "fission packing iterations ({below}) must not be below the legacy count ({legacy})"
        );
        assert!(err.to_string().contains(&message), "{err}");
    }

    #[test]
    fn fission_accepts_packing_iterations_equal_to_legacy() {
        let config = ConsensusConfig::mainnet();
        let fission = Fission {
            entropy_packing_iterations: config.entropy_packing_iterations,
            ..Fission::proposed(UnixTimestamp::from_secs(0))
        };
        fission
            .validate(&config)
            .expect("packing iterations equal to the legacy count must pass");
    }

    #[test]
    fn fission_accepts_packing_iterations_above_legacy() {
        let config = ConsensusConfig::mainnet();
        let fission = Fission {
            entropy_packing_iterations: config
                .entropy_packing_iterations
                .checked_add(1)
                .expect("legacy packing iterations plus 1 fits in u32"),
            ..Fission::proposed(UnixTimestamp::from_secs(0))
        };
        fission
            .validate(&config)
            .expect("packing iterations above the legacy count must pass");
    }

    #[test]
    fn fission_requires_echo_to_be_configured() {
        let fission = Fission::proposed(UnixTimestamp::from_secs(0));
        let mut config = ConsensusConfig::mainnet();
        config.hardforks.fission = Some(fission);
        let echo = config
            .hardforks
            .echo
            .take()
            .expect("mainnet configures echo");
        let err = fission
            .validate(&config)
            .expect_err("fission without echo must be rejected");
        assert!(
            err.to_string()
                .contains("fission requires the echo hardfork to be configured"),
            "{err}"
        );

        config.hardforks.echo = Some(echo);
        fission
            .validate(&config)
            .expect("the same config with echo set must pass");
    }

    #[test]
    fn fission_activation_difficulty_saturation_boundary() {
        let base_config = ConsensusConfig::mainnet();
        let base = Fission::proposed(UnixTimestamp::from_secs(0));
        assert_eq!(
            base_config.num_chunks_in_recall_range / base.recall_chunks,
            5,
            "mainnet fission must test factor = 5"
        );

        let mut previous = IrysBlockHeader::default();
        previous.cumulative_diff = U256::zero();
        let at_activation = crate::UnixTimestampMs::from_millis(0);

        for (recall_chunks, expected_factor) in [
            (base_config.num_chunks_in_recall_range, 1_u64),
            (base.recall_chunks, 5_u64),
        ] {
            let factor = base_config.num_chunks_in_recall_range / recall_chunks;
            assert_eq!(factor, expected_factor);

            let fission_template = Fission {
                recall_chunks,
                ..base
            };

            for gap in [0_u64, 1, factor, 2 * factor - 1] {
                let fission = Fission {
                    activation_difficulty: Some(U256::MAX - U256::from(gap)),
                    ..fission_template
                };
                let err = fission.validate(&base_config).expect_err(
                    "activation_difficulty within 2 * factor of U256::MAX must be rejected",
                );
                assert!(err.to_string().contains("activation_difficulty"), "{err}");
            }

            let boundary_rejected = U256::MAX - U256::from(2 * factor - 1);
            let boundary_accepted = U256::MAX - U256::from(2 * factor);

            let accepted = Fission {
                activation_difficulty: Some(boundary_accepted),
                ..fission_template
            };
            accepted
                .validate(&base_config)
                .expect("activation_difficulty at U256::MAX - 2 * factor must be accepted");

            let mut config = base_config.clone();
            config.hardforks.fission = Some(accepted);
            let ctx = crate::consensus_context::EpochConsensusContext::new(&config, None);

            // Gap 2f - 1 saturates cumulative_diff to U256::MAX in a single increment.
            assert_eq!(
                ctx.child_cumulative_diff(0, at_activation, &previous, boundary_rejected),
                U256::MAX
            );
            // Gap 2f stays strictly below U256::MAX on the first increment.
            assert!(
                ctx.child_cumulative_diff(0, at_activation, &previous, boundary_accepted)
                    < U256::MAX
            );
            if factor == 1 {
                assert_eq!(
                    crate::next_cumulative_diff(U256::zero(), boundary_rejected),
                    U256::MAX
                );
                assert!(crate::next_cumulative_diff(U256::zero(), boundary_accepted) < U256::MAX);
            }
        }
    }

    #[test]
    fn fission_partition_chunks_i32_max_boundary() {
        let max_chunks = u64::from(i32::MAX as u32);
        let base = Fission::proposed(UnixTimestamp::from_secs(0));

        let mut ok_config = ConsensusConfig::mainnet();
        ok_config.num_chunks_in_partition = max_chunks;
        ok_config.num_chunks_in_recall_range = max_chunks;
        let ok_fission = Fission {
            partition_chunks: max_chunks,
            recall_chunks: max_chunks,
            ..base
        };
        ok_fission
            .validate(&ok_config)
            .expect("partition_chunks == i32::MAX must be accepted");

        let mut err_config = ConsensusConfig::mainnet();
        err_config.num_chunks_in_partition = max_chunks + 1;
        err_config.num_chunks_in_recall_range = max_chunks + 1;
        let err_fission = Fission {
            partition_chunks: max_chunks + 1,
            recall_chunks: max_chunks + 1,
            ..base
        };
        let err = err_fission
            .validate(&err_config)
            .expect_err("partition_chunks == i32::MAX + 1 must be rejected");
        assert!(err.to_string().contains("i32::MAX"), "{err}");
    }

    #[test]
    fn partition_resize_rejects_invalid_geometry_and_overflow() {
        let config = ConsensusConfig::mainnet();
        for resize in [
            Fission {
                recall_chunks: 0,
                entropy_packing_iterations: config.entropy_packing_iterations,
                ..Fission::proposed(UnixTimestamp::from_secs(0))
            },
            Fission {
                partition_chunks: 1,
                entropy_packing_iterations: config.entropy_packing_iterations,
                ..Fission::proposed(UnixTimestamp::from_secs(0))
            },
            Fission {
                target_ingress_bytes_per_second: 0,
                entropy_packing_iterations: config.entropy_packing_iterations,
                ..Fission::proposed(UnixTimestamp::from_secs(0))
            },
            Fission {
                activation_difficulty: Some(U256::MAX),
                ..Fission::proposed(UnixTimestamp::from_secs(0))
            },
        ] {
            assert!(resize.validate(&config).is_err());
        }
        let mut huge = config;
        huge.epoch.num_blocks_in_epoch = u64::MAX;
        huge.difficulty_adjustment.block_time = u64::MAX;
        assert!(
            Fission::proposed(UnixTimestamp::from_secs(0))
                .reserve_chunks(&huge)
                .is_err()
        );
    }
}
