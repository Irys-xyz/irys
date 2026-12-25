//! Pure consensus and reward-split arithmetic for partial ingress proofs.
//!
//! Kept free of `irys-types`, Reth, Alloy, database, and async dependencies so
//! both `irys-actors` and standalone Kani proofs compile the same code.

#![forbid(unsafe_code)]

mod coverage;
mod rewards;

pub use coverage::{
    CoverageRequirement, CoverageRuleError, ProofGroupSpan, ProofMeta, SlotRange, TxSpec,
    check_group_order, check_no_idle_proofs, coverage_segments, credit_tx, required_coverage,
    split_into_groups, touched_slot_ranges,
};
pub use rewards::{RewardError, coverage_rewards, coverage_rewards_u256_limbs};
