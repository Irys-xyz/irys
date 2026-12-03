use crate::{H256, VDFLimiterInfo};

/// A consistent snapshot of the canonical chain for the VDF loop: the tip's VDF limiter
/// info (its `seed`, `next_seed`, `output`, and tip step), plus the reset seed pinned by
/// the canonical block with the greatest `global_step_number <= requested_step_number`,
/// so the loop reads the tip and per-step seed from one provider snapshot under one
/// canonical-chain read.
#[derive(Debug, Clone)]
pub struct CanonicalVdfSnapshot {
    pub vdf_info: VDFLimiterInfo,
    /// Reset seed for the next boundary above `step_number`: `next_seed` of the
    /// canonical block whose VDF range ends at or before that step. Using the tip's
    /// `next_seed` alone is wrong when the local loop is behind the tip across one
    /// or more reset boundaries.
    pub reset_seed_for_step: H256,
}

/// A trait that is used to provide access to blocks by their hash. Used to avoid circular dependencies,
/// such as between VDF and the block index.
pub trait BlockProvider {
    /// A consistent canonical snapshot for the current VDF loop step. `step_number` is the
    /// loop's current global step; implementations return the canonical tip info and the
    /// reset seed pinned by the canonical block whose VDF range ends at or before
    /// `step_number`.
    ///
    /// During partition-recovery catch-up this lets the loop apply the seed pinned for the
    /// boundary it is actually about to cross.
    fn canonical_vdf_snapshot(&self, step_number: u64) -> Option<CanonicalVdfSnapshot>;
}
