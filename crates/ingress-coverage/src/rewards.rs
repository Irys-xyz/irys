use ruint::Uint;
use thiserror::Error;

/// Failure returned when splitting an ingress-proof reward pool by credited bytes.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[repr(u8)]
pub enum RewardError {
    #[error("required credited byte total overflow")]
    ExpectedTotalOverflow,
    #[error("required credited byte total must be nonzero")]
    ExpectedTotalZero,
    #[error("credited byte total overflow")]
    ActualTotalOverflow,
    #[error("credited bytes total {actual} does not equal required total {expected}")]
    TotalMismatch { actual: u128, expected: u128 },
    #[error("ingress reward multiplication overflow")]
    MultiplicationOverflow,
    #[error("ingress reward sum overflow")]
    SumOverflow,
    #[error("ingress reward allocation exceeds the pool")]
    AllocationExceedsPool,
    #[error("at least one proof must receive credit")]
    NoCreditedProof,
    #[error("ingress reward remainder overflow")]
    RemainderOverflow,
    #[error("total ingress reward overflow")]
    FinalTotalOverflow,
    #[error("ingress rewards do not sum to the pool")]
    FinalTotalMismatch,
}

/// Split `pool` proportionally to `credited_bytes`, adding the integer-division
/// remainder to the first proof with nonzero credit.
pub fn coverage_rewards<const BITS: usize, const LIMBS: usize>(
    credited_bytes: &[u64],
    required_count: usize,
    data_size: u64,
    pool: Uint<BITS, LIMBS>,
) -> Result<Vec<Uint<BITS, LIMBS>>, RewardError> {
    let Ok(required_u128) = u128::try_from(required_count) else {
        return Err(RewardError::ExpectedTotalOverflow);
    };
    let Some(expected_bytes) = required_u128.checked_mul(u128::from(data_size)) else {
        return Err(RewardError::ExpectedTotalOverflow);
    };
    if expected_bytes == 0 {
        return Err(RewardError::ExpectedTotalZero);
    }
    let mut actual_bytes = 0_u128;
    for &bytes in credited_bytes {
        let Some(next) = actual_bytes.checked_add(u128::from(bytes)) else {
            return Err(RewardError::ActualTotalOverflow);
        };
        actual_bytes = next;
    }
    if actual_bytes != expected_bytes {
        return Err(RewardError::TotalMismatch {
            actual: actual_bytes,
            expected: expected_bytes,
        });
    }

    let Some(denominator) = Uint::<BITS, LIMBS>::checked_from_limbs_slice(
        Uint::<128, 2>::from(expected_bytes).as_limbs(),
    ) else {
        return Err(RewardError::ExpectedTotalOverflow);
    };
    let mut rewards = Vec::with_capacity(credited_bytes.len());
    let mut allocated = Uint::<BITS, LIMBS>::ZERO;
    for &bytes in credited_bytes {
        let Some(weight) = Uint::<BITS, LIMBS>::checked_from_limbs_slice(&[bytes]) else {
            return Err(RewardError::MultiplicationOverflow);
        };
        let Some(numerator) = pool.checked_mul(weight) else {
            return Err(RewardError::MultiplicationOverflow);
        };
        let reward = numerator / denominator;
        let Some(next_allocated) = allocated.checked_add(reward) else {
            return Err(RewardError::SumOverflow);
        };
        allocated = next_allocated;
        rewards.push(reward);
    }

    let Some(remainder) = pool.checked_sub(allocated) else {
        return Err(RewardError::AllocationExceedsPool);
    };
    // Remainder is below one base unit per credited proof; assigning it to the
    // first credited proof keeps producer and validators deterministic.
    let Some(first_credited) = credited_bytes.iter().position(|&bytes| bytes > 0) else {
        return Err(RewardError::NoCreditedProof);
    };
    let Some(with_remainder) = rewards[first_credited].checked_add(remainder) else {
        return Err(RewardError::RemainderOverflow);
    };
    rewards[first_credited] = with_remainder;
    let mut total = Uint::<BITS, LIMBS>::ZERO;
    for reward in &rewards {
        let Some(next_total) = total.checked_add(*reward) else {
            return Err(RewardError::FinalTotalOverflow);
        };
        total = next_total;
    }
    if total != pool {
        return Err(RewardError::FinalTotalMismatch);
    }
    Ok(rewards)
}

/// Split a 256-bit reward pool represented as four little-endian `u64` limbs.
pub fn coverage_rewards_u256_limbs(
    credited_bytes: &[u64],
    required_count: usize,
    data_size: u64,
    pool: [u64; 4],
) -> Result<Vec<[u64; 4]>, RewardError> {
    let rewards = coverage_rewards(
        credited_bytes,
        required_count,
        data_size,
        Uint::<256, 4>::from_limbs(pool),
    )?;
    Ok(rewards.into_iter().map(Uint::into_limbs).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_width_pool_preserves_limb_order_and_carries_the_remainder() {
        let pool = [1, 0, 0, 1];
        let half = [0, 0, 1 << 63, 0];
        assert_eq!(
            coverage_rewards_u256_limbs(&[0, 1, 1], 2, 1, pool),
            Ok(vec![[0; 4], [1, 0, 1 << 63, 0], half]),
        );
    }

    #[test]
    fn rejects_overflow_before_dividing_the_weighted_pool() {
        assert_eq!(
            coverage_rewards_u256_limbs(&[2], 1, 2, [u64::MAX; 4]),
            Err(RewardError::MultiplicationOverflow),
        );
    }
}
