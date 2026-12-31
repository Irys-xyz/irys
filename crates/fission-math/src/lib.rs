//! Consensus arithmetic shared by the node and Fission verification harnesses.
#![forbid(unsafe_code)]

/// Earliest ingress proof anchor accepted at a given block height.
pub fn min_ingress_proof_anchor_height(height: u64, expiry_depth: u64) -> u64 {
    height.saturating_sub(expiry_depth)
}

/// The proof must still be usable when a transaction at the tip migrates.
pub fn min_signing_anchor_height(tip: u64, migration_depth: u64, expiry_depth: u64) -> u64 {
    min_ingress_proof_anchor_height(tip.saturating_add(migration_depth), expiry_depth)
}

/// Whether the next block is still within the anchor's inclusive lifetime.
pub fn next_block_can_include_anchor(live_tip: u64, anchor_height: u64, expiry_depth: u64) -> bool {
    live_tip.saturating_add(1) <= anchor_height.saturating_add(expiry_depth)
}

/// The reason a proof of access has inconsistent path fields.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PoaError {
    MissingLedger,
    NonCanonicalPaths,
}

/// Validate optional path lengths, reporting a missing ledger before malformed paths.
pub fn poa_fields_are_canonical(
    tx_path: Option<usize>,
    data_path: Option<usize>,
    has_ledger: bool,
) -> Result<(), PoaError> {
    match (tx_path, data_path) {
        (None, None) => Ok(()),
        _ if !has_ledger => Err(PoaError::MissingLedger),
        // A 1-tx tree has a 0-byte tx_path (depth 0). Empty data_path is not canonical.
        (Some(_), Some(1..)) => Ok(()),
        _ => Err(PoaError::NonCanonicalPaths),
    }
}

/// Whether an epoch boundary reaches the activation timestamp, including genesis.
pub fn is_activation_block(
    epoch_blocks: u64,
    height: u64,
    timestamp: u64,
    activation: u64,
) -> bool {
    height.is_multiple_of(epoch_blocks) && timestamp >= activation
}

/// Partition-resize parameters read by the arithmetic rules.
#[derive(Debug, Clone, Copy)]
pub struct Resize {
    pub partition_chunks: u64,
    pub recall_chunks: u64,
    pub target_ingress_bytes_per_second: u64,
    pub entropy_packing_iterations: u32,
    pub activation_difficulty: Option<[u64; 4]>,
}

/// Network settings used to compute the ingress reserve for one epoch.
#[derive(Debug, Clone, Copy)]
pub struct Epoch {
    pub blocks: u64,
    pub block_time: u64,
    pub chunk_size: u64,
}

/// Constraints inherited from the network configuration.
#[derive(Debug, Clone, Copy)]
pub struct Legacy {
    pub echo_configured: bool,
    pub partition_chunks: u64,
    pub recall_chunks: u64,
    pub max_vdf_steps: u64,
    pub adjustment_interval: u64,
    pub entropy_packing_iterations: u32,
}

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
    #[error("partition size must be nonzero")]
    ZeroPartitionSize,
}

/// Rejection reason for the configured resize.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ValidationError {
    #[error("fission requires the echo hardfork to be configured")]
    MissingEcho,
    #[error("partition resize must retain a nonempty prefix of the old partition")]
    InvalidPrefix,
    #[error("partition offsets must fit RelativeChunkOffset (i32::MAX)")]
    OffsetTooLarge,
    #[error("resized partition size must be divisible by its nonzero recall size")]
    InvalidRecall,
    #[error("partition resize recall reduction must be an integer factor")]
    NonIntegralReduction,
    #[error("partition resize cannot increase the recall size")]
    LargerRecall,
    #[error("VDF cache is too small for resized sampling")]
    SmallVdfCache,
    #[error("partition resize requires nonzero epoch and difficulty intervals")]
    ZeroInterval,
    #[error("difficulty_adjustment.block_time must be > 0")]
    ZeroBlockTime,
    #[error("partition resize ingress target must be nonzero")]
    ZeroIngress,
    #[error("fission packing iterations ({new}) must not be below the legacy count ({old})")]
    PackingReduction { new: u32, old: u32 },
    #[error("partition resize packing iterations must be nonzero")]
    ZeroPacking,
    #[error(transparent)]
    Arithmetic(#[from] PartitionResizeError),
    #[error(
        "activation_difficulty must be at least {min_gap} (2 * factor {factor}) below U256::MAX"
    )]
    MaximumDifficulty { min_gap: u128, factor: u64 },
}

impl Resize {
    /// Check the geometry, timing, capacity and activation limits.
    pub fn validate(&self, legacy: &Legacy, epoch: &Epoch) -> Result<(), ValidationError> {
        use ValidationError as Error;

        // Echo is height-based and Fission is timestamp-based. Only the
        // presence of an Echo schedule can be checked at startup.
        if !legacy.echo_configured {
            return Err(Error::MissingEcho);
        }
        if self.partition_chunks == 0 || self.partition_chunks > legacy.partition_chunks {
            return Err(Error::InvalidPrefix);
        }
        // RelativeChunkOffset is i32: 0..=i32::MAX-1 plus a one-past-the-end offset.
        if self.partition_chunks > u64::try_from(i32::MAX).expect("i32::MAX fits u64") {
            return Err(Error::OffsetTooLarge);
        }
        if self.recall_chunks == 0 || !self.partition_chunks.is_multiple_of(self.recall_chunks) {
            return Err(Error::InvalidRecall);
        }
        if !legacy.recall_chunks.is_multiple_of(self.recall_chunks) {
            return Err(Error::NonIntegralReduction);
        }
        if self.recall_chunks > legacy.recall_chunks {
            return Err(Error::LargerRecall);
        }
        if legacy.max_vdf_steps < self.partition_chunks.div_ceil(self.recall_chunks) {
            return Err(Error::SmallVdfCache);
        }
        if epoch.blocks == 0 || legacy.adjustment_interval == 0 {
            return Err(Error::ZeroInterval);
        }
        if epoch.block_time == 0 {
            return Err(Error::ZeroBlockTime);
        }
        if self.target_ingress_bytes_per_second == 0 {
            return Err(Error::ZeroIngress);
        }
        if self.entropy_packing_iterations < legacy.entropy_packing_iterations {
            return Err(Error::PackingReduction {
                new: self.entropy_packing_iterations,
                old: legacy.entropy_packing_iterations,
            });
        }
        // Legacy configurations may themselves specify zero iterations.
        if self.entropy_packing_iterations == 0 {
            return Err(Error::ZeroPacking);
        }
        self.reserve_chunks(epoch)?;
        // `child_cumulative_diff` divides `U256::MAX - diff` by `factor` and
        // clamps `target` to at least 1. Requiring `U256::MAX - diff >= 2 * factor`
        // keeps `target >= 2` so a fixed Fission genesis difficulty cannot
        // saturate `cumulative_diff` to `U256::MAX` in one increment.
        if let Some(diff) = self.activation_difficulty {
            type U256 = ruint::Uint<256, 4>;
            let factor = legacy.recall_chunks / self.recall_chunks;
            let min_gap = u128::from(factor).saturating_mul(2);
            let difficulty = U256::from_limbs(diff);
            if U256::MAX.saturating_sub(difficulty) < U256::from(min_gap) {
                return Err(Error::MaximumDifficulty { min_gap, factor });
            }
        }
        Ok(())
    }

    /// Chunks covering one epoch of ingress, rounded up.
    pub fn reserve_chunks(&self, epoch: &Epoch) -> Result<u64, PartitionResizeError> {
        if epoch.chunk_size == 0 {
            return Err(PartitionResizeError::ZeroChunkSize);
        }
        let bytes = u128::from(self.target_ingress_bytes_per_second) * u128::from(epoch.blocks);
        let bytes = bytes
            .checked_mul(u128::from(epoch.block_time))
            .ok_or(PartitionResizeError::Overflow("ingress reserve"))?;
        u64::try_from(bytes.div_ceil(u128::from(epoch.chunk_size)))
            .map_err(|_| PartitionResizeError::Overflow("ingress reserve"))
    }

    /// Extra slots needed to fit live reservations and one epoch of ingress.
    pub fn additional_slots(
        &self,
        reserved_chunks: u64,
        allocated_slots: u64,
        epoch: &Epoch,
    ) -> Result<u64, PartitionResizeError> {
        let total = u128::from(reserved_chunks) + u128::from(self.reserve_chunks(epoch)?);
        self.partitions_for(total, "slot requirement")
            .map(|required| required.saturating_sub(allocated_slots))
    }

    /// Minimum number of resized IDs preserving the original chunk capacity.
    pub fn preserved_id_floor(
        &self,
        count: u64,
        old_partition_chunks: u64,
    ) -> Result<u64, PartitionResizeError> {
        self.partitions_for(
            u128::from(count) * u128::from(old_partition_chunks),
            "partition-ID floor",
        )
    }

    fn partitions_for(
        &self,
        chunks: u128,
        operation: &'static str,
    ) -> Result<u64, PartitionResizeError> {
        if self.partition_chunks == 0 {
            return Err(PartitionResizeError::ZeroPartitionSize);
        }
        u64::try_from(chunks.div_ceil(u128::from(self.partition_chunks)))
            .map_err(|_| PartitionResizeError::Overflow(operation))
    }

    /// Widen the inclusive winning set by the validated recall reduction factor.
    ///
    /// # Panics
    /// The resize must have passed validation against the old recall size.
    pub fn scaled_activation_difficulty(
        &self,
        difficulty: [u64; 4],
        old_recall_chunks: u64,
    ) -> [u64; 4] {
        type U256 = ruint::Uint<256, 4>;
        let factor = U256::from(old_recall_chunks / self.recall_chunks);
        // In 256 bits, -difficulty represents MAX - difficulty + 1 winners.
        // Zero denotes the entire hash space, including a saturated product.
        U256::from_limbs(difficulty)
            .wrapping_neg()
            .checked_mul(factor)
            .map_or(U256::ZERO, U256::wrapping_neg)
            .into_limbs()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RESIZE: Resize = Resize {
        partition_chunks: 1,
        recall_chunks: 1,
        target_ingress_bytes_per_second: 1,
        entropy_packing_iterations: 1,
        activation_difficulty: None,
    };
    const EPOCH: Epoch = Epoch {
        blocks: 1,
        block_time: 1,
        chunk_size: 1,
    };

    #[test]
    fn zero_divisors_return_errors_before_validation() {
        let empty = Resize {
            partition_chunks: 0,
            ..RESIZE
        };
        assert_eq!(
            empty.preserved_id_floor(1, 1),
            Err(PartitionResizeError::ZeroPartitionSize)
        );
        assert_eq!(
            empty.additional_slots(0, 0, &EPOCH),
            Err(PartitionResizeError::ZeroPartitionSize)
        );
        assert_eq!(
            RESIZE.reserve_chunks(&Epoch {
                chunk_size: 0,
                ..EPOCH
            }),
            Err(PartitionResizeError::ZeroChunkSize)
        );
    }

    #[test]
    fn slot_and_id_counts_reject_unrepresentable_quotients() {
        assert_eq!(
            RESIZE.additional_slots(u64::MAX, 1, &EPOCH),
            Err(PartitionResizeError::Overflow("slot requirement"))
        );
        assert_eq!(
            RESIZE.preserved_id_floor(u64::MAX, 2),
            Err(PartitionResizeError::Overflow("partition-ID floor"))
        );
    }

    #[test]
    fn inclusive_winner_count_crosses_limb_boundaries_and_saturates() {
        let max = u64::MAX;
        assert_eq!(
            RESIZE.scaled_activation_difficulty([0, max, max, max], 2),
            [0, max - 1, max, max]
        );
        assert_eq!(
            RESIZE.scaled_activation_difficulty([1, 0, 0, 1 << 63], 2),
            [2, 0, 0, 0]
        );
        assert_eq!(
            RESIZE.scaled_activation_difficulty([0, 0, 0, 1 << 63], 2),
            [0; 4]
        );
    }
}
