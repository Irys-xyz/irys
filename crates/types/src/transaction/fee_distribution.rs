/// Consensus Pricing Mechanism
/// The process of promoting data from the submit ledger to the permanent ledger involves multiple phases, resulting in a staged payment model for permanent data. All transactions, whether intended for permanent (perm) or temporary (term) data, initially enter the submit ledger. The payment process for term data is consistent across all transactions, while permanent data incurs additional payments to incentivize the complete publishing process.
///
/// ## Term Data Payment Distribution
/// 1. User posts a transaction including the term_fee.
/// 2. Block producer transaction inclusion:
///   - Block producer includes the transaction in a block.
///   - Block producer's balance increases by `immediate_tx_inclusion_reward_percent` of the term_fee.
///   - The rest of the term_fee is added to the treasury (tracked in block headers).
/// 3. The user uploads data chunks associated with their transaction.
/// 4. Miners assigned to store chunks gossip them amongst themselves.
/// 5. Term ledger expiration payout:
///   - When the transaction expires from the submit ledger (when the partitions containing its
///     chunks are reset at an epoch boundary), its `term_fee_treasury` share is split equally
///     across the unique miners that stored it. The division remainder goes to the first miner.
///   - Miners continue to earn full inflation/block rewards from any blocks they produce while mining these partitions.
///
/// ## Permanent Data Payment Distribution
/// Users pay the following fees for permanent data storage:
/// - term_fee: Standard fee for term storage (distributed as with regular term data)
/// - perm_fee: Total fee for permanent storage which includes:
///   - Base permanent storage cost (`safe_minimum_number_of_years` × the Publish replica count, with the
///     `decay_rate` annual decline; see `Config::publish_replica_count_at`)
///   - PLUS the ingress proof reward pool (see `ConsensusConfig::ingress_proof_reward_pool_at`)
///
/// ### Fee Distribution
/// - term_fee: Processed identically to regular term data transactions.
/// - Ingress proof reward pool: from Delta, `Delta::ingress_proof_reward_pool_percent` of
///   term_fee in total; before Delta, one `immediate_tx_inclusion_reward_percent` share for
///   each required ingress proof. Promotion splits the pool into equal shares across the tx's
///   ingress proofs; the division remainder goes to the first proof. The pool is part of the
///   transaction's `perm_fee` field, with the base permanent storage cost.
/// - perm_fee total value: Prepaid amount covering `safe_minimum_number_of_years` x the Publish replica count with `decay_rate` annual decline in storage costs PLUS the ingress proof reward pool
use crate::ingress::IngressProof;
use crate::storage_pricing::{PRECISION_SCALE, mul_div};
pub use crate::{
    Arbitrary, Base64, BoundedFee, Compact, ConsensusConfig, H256, IrysAddress, IrysSignature,
    Node, Proof, Signature, U256, address_base58_stringify, optional_string_u64, string_u64,
};
use eyre::{OptionExt as _, ensure, eyre};
use serde::{Deserialize, Serialize};

pub enum FeeDistribution {
    PublishTransactions(PublishFeeCharges, TermFeeCharges),
}

/// Represents a single fee charge to or from an address
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeeCharge {
    /// The address involved in the charge
    pub address: IrysAddress,
    /// The amount of the charge
    pub amount: U256,
}

/// Represents the complete term fee distribution for a data transaction from a term ledger
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TermFeeCharges {
    /// Reward to the block producer who includes this tx
    pub block_producer_reward: U256,

    /// Remaining term_fee that goes to treasury
    pub term_fee_treasury: U256,
}

impl TermFeeCharges {
    pub fn new(term_fee: BoundedFee, config: &ConsensusConfig) -> eyre::Result<Self> {
        // Extract U256 for calculations - BoundedFee ensures input is validated
        let term_fee_amount = term_fee.get();

        // Calculate block producer reward using immediate_tx_inclusion_reward_percent from config
        let block_producer_reward = mul_div(
            term_fee_amount,
            config.immediate_tx_inclusion_reward_percent.amount,
            PRECISION_SCALE,
        )?;

        // The rest of the fee goes to the treasury
        let term_fee_treasury = term_fee_amount
            .checked_sub(block_producer_reward)
            .ok_or_eyre("block producer reward larger than term fee")?;

        // Validate that the sum of all the fields equals term_fee
        ensure!(
            block_producer_reward.saturating_add(term_fee_treasury) == term_fee_amount,
            "Fee distribution must equal total term_fee: {} + {} != {}",
            block_producer_reward,
            term_fee_treasury,
            term_fee_amount
        );

        Ok(Self {
            block_producer_reward,
            term_fee_treasury,
        })
    }

    /// Returns the reward for each miner, distributing any remainder to the first miner
    pub fn distribution_on_expiry(&self, miners: &[IrysAddress]) -> eyre::Result<Vec<U256>> {
        // Check for empty miners array
        ensure!(
            !miners.is_empty(),
            "Cannot distribute fees to empty miners list"
        );

        // Check for duplicate addresses
        let unique_count = miners
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len();
        ensure!(
            unique_count == miners.len(),
            "Duplicate mining addresses not allowed in fee distribution: found {} unique addresses in list of {}",
            unique_count,
            miners.len()
        );

        // When the partition expires we distribute the remainder of the term_fee
        // (which is located in term_fee_treasury) over to all the miners
        let num_miners = U256::from(miners.len());
        let base_per_miner_reward = self
            .term_fee_treasury
            .checked_div(num_miners)
            .ok_or_else(|| eyre!("Failed to calculate per-miner reward"))?;

        // Calculate remainder from integer division
        let total_base_distribution = base_per_miner_reward.saturating_mul(num_miners);
        let remainder = self
            .term_fee_treasury
            .saturating_sub(total_base_distribution);

        // Create distribution vector
        let mut rewards = vec![base_per_miner_reward; miners.len()];

        // Give the remainder to the first miner (if any)
        if remainder > U256::from(0) {
            rewards[0] = rewards[0].saturating_add(remainder);
        }

        // Validate that the sum of all the fees we're distributing equals term_fee_treasury exactly
        let total_distributed: U256 = rewards
            .iter()
            .fold(U256::from(0), |acc, reward| acc.saturating_add(*reward));

        ensure!(
            total_distributed == self.term_fee_treasury,
            "Total distributed must equal term_fee_treasury exactly: {} != {}",
            total_distributed,
            self.term_fee_treasury
        );

        Ok(rewards)
    }
}

/// Represents the complete perm fee distribution for a data transaction
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublishFeeCharges {
    /// Total rewards to be distributed among ingress proof providers
    pub ingress_proof_reward: U256,

    /// Part of perm_fee that goes to treasury for permanent storage: `perm_fee` minus the
    /// ingress proof reward pool (the storage share)
    pub perm_fee_treasury: U256,
}

impl PublishFeeCharges {
    /// `ingress_proof_reward` is the total reward of all the tx's ingress proofs, from
    /// `ConsensusConfig::ingress_proof_reward_pool_at`.
    pub fn new(perm_fee: BoundedFee, ingress_proof_reward: U256) -> eyre::Result<Self> {
        // Extract U256 for calculations - BoundedFee ensures inputs are validated
        let perm_fee_amount = perm_fee.get();

        // Validate that perm_fee is sufficient to cover ingress rewards
        // According to business rules, perm_fee = base_permanent_storage_cost + ingress_proof_rewards
        ensure!(
            perm_fee_amount >= ingress_proof_reward,
            "Permanent fee ({}) is insufficient to cover ingress proof rewards ({})",
            perm_fee_amount,
            ingress_proof_reward
        );

        // The perm_fee should include base perm storage cost + ingress rewards
        // Treasury gets the base permanent storage cost portion (perm_fee - ingress_rewards)
        let perm_fee_treasury = perm_fee_amount.saturating_sub(ingress_proof_reward);

        // Validate that treasury amount is non-zero (there should be base storage cost)
        ensure!(
            perm_fee_treasury > U256::from(0),
            "Permanent fee ({}) must include base storage cost in addition to ingress proof rewards ({})",
            perm_fee_amount,
            ingress_proof_reward
        );

        // Validate that the sum of all fields equals perm_fee
        ensure!(
            ingress_proof_reward.saturating_add(perm_fee_treasury) == perm_fee_amount,
            "Fee distribution must equal total perm_fee: {} + {} != {}",
            ingress_proof_reward,
            perm_fee_treasury,
            perm_fee_amount
        );

        Ok(Self {
            ingress_proof_reward,
            perm_fee_treasury,
        })
    }

    /// Creates one fee charge per proof from its precomputed reward amount.
    pub fn ingress_proof_rewards(
        &self,
        ingress_proofs: &[IngressProof],
        amounts: &[(usize, U256)],
    ) -> eyre::Result<Vec<FeeCharge>> {
        ensure!(
            !ingress_proofs.is_empty(),
            "Cannot distribute rewards to empty ingress proofs list"
        );
        ensure!(
            amounts.len() == ingress_proofs.len(),
            "Expected one reward amount per ingress proof, got {} amounts for {} proofs",
            amounts.len(),
            ingress_proofs.len(),
        );

        let mut rewards_by_proof = vec![None; ingress_proofs.len()];
        for &(proof_index, amount) in amounts {
            let reward = rewards_by_proof.get_mut(proof_index).ok_or_else(|| {
                eyre!(
                    "Ingress proof reward index {proof_index} is out of bounds for {} proofs",
                    ingress_proofs.len()
                )
            })?;
            ensure!(
                reward.is_none(),
                "Ingress proof reward index {proof_index} occurs more than once"
            );
            *reward = Some(amount);
        }
        ensure!(
            rewards_by_proof.iter().all(Option::is_some),
            "Every ingress proof must have one reward amount"
        );

        let total_distributed =
            amounts
                .iter()
                .try_fold(U256::from(0), |total, (_, amount)| -> eyre::Result<U256> {
                    total
                        .checked_add(*amount)
                        .ok_or_else(|| eyre!("Ingress proof reward sum overflowed"))
                })?;
        ensure!(
            total_distributed == self.ingress_proof_reward,
            "Total distributed fees must equal total allocated rewards: {} != {}",
            total_distributed,
            self.ingress_proof_reward
        );

        let mut fee_charges = Vec::with_capacity(ingress_proofs.len());
        for (proof, amount) in ingress_proofs.iter().zip(rewards_by_proof) {
            let address = proof.recover_signer()?;
            let amount = amount
                .ok_or_else(|| eyre!("Ingress proof reward amount is missing after validation"))?;
            fee_charges.push(FeeCharge { address, amount });
        }

        Ok(fee_charges)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UnixTimestamp;
    use crate::storage_pricing::Amount;
    use crate::storage_pricing::phantoms::Percentage;
    use rust_decimal_macros::dec;

    /// Ingress proof reward pool at a timestamp before any Delta activation.
    fn pre_delta_pool(config: &ConsensusConfig, term_fee: BoundedFee) -> U256 {
        config
            .ingress_proof_reward_pool_at(UnixTimestamp::from_secs(0), term_fee.get())
            .unwrap()
    }

    #[test]
    fn test_term_fee_charges_new() {
        let mut config = ConsensusConfig::testing();
        // Set block producer fee to 5%
        config.immediate_tx_inclusion_reward_percent =
            Amount::<Percentage>::percentage(dec!(0.05)).unwrap();

        let term_fee = BoundedFee::from(1000_u64);
        let charges = TermFeeCharges::new(term_fee, &config).unwrap();

        // Block producer should get 5% = 50
        assert_eq!(charges.block_producer_reward, U256::from(50));
        // Treasury should get 95% = 950
        assert_eq!(charges.term_fee_treasury, U256::from(950));
        // Total should equal term_fee
        assert_eq!(
            charges.block_producer_reward + charges.term_fee_treasury,
            term_fee.get()
        );
    }

    #[test]
    fn test_term_fee_distribution_on_expiry() {
        let config = ConsensusConfig::testing();
        let term_fee = BoundedFee::from(1000_u64);
        let charges = TermFeeCharges::new(term_fee, &config).unwrap();

        // Test with 10 miners
        let miners: Vec<IrysAddress> = (0..10).map(|_| IrysAddress::random()).collect();

        let rewards = charges.distribution_on_expiry(&miners).unwrap();

        // Check we have the right number of rewards
        assert_eq!(rewards.len(), 10);

        // Each miner should get approximately treasury / 10
        let base_per_miner = charges.term_fee_treasury / U256::from(10);

        // First 9 miners should get the base amount (or first miner gets base + remainder)
        for (i, reward) in rewards.iter().enumerate().skip(1) {
            assert_eq!(
                *reward, base_per_miner,
                "Miner {} should get base amount",
                i
            );
        }

        // Total should equal treasury exactly
        let total: U256 = rewards.iter().fold(U256::from(0), |acc, r| acc + *r);
        assert_eq!(total, charges.term_fee_treasury);
    }

    #[test]
    fn test_term_fee_distribution_with_remainder() {
        let config = ConsensusConfig::testing();
        let term_fee = BoundedFee::from(1003_u64); // Not evenly divisible by 10
        let charges = TermFeeCharges::new(term_fee, &config).unwrap();

        // Test with 10 miners
        let miners: Vec<IrysAddress> = (0..10).map(|_| IrysAddress::random()).collect();

        let rewards = charges.distribution_on_expiry(&miners).unwrap();

        // Check we have the right number of rewards
        assert_eq!(rewards.len(), 10);

        // Calculate expected values
        let base_per_miner = charges.term_fee_treasury / U256::from(10);
        let remainder = charges.term_fee_treasury % U256::from(10);

        // First miner should get base + remainder
        assert_eq!(rewards[0], base_per_miner + remainder);

        // Rest should get base amount
        for reward in &rewards[1..] {
            assert_eq!(*reward, base_per_miner);
        }

        // Total should equal treasury exactly
        let total: U256 = rewards.iter().fold(U256::from(0), |acc, r| acc + *r);
        assert_eq!(total, charges.term_fee_treasury);
    }

    #[test]
    fn test_term_fee_distribution_empty_miners() {
        let config = ConsensusConfig::testing();
        let term_fee = BoundedFee::from(1000_u64);
        let charges = TermFeeCharges::new(term_fee, &config).unwrap();

        let miners: Vec<IrysAddress> = vec![];
        let result = charges.distribution_on_expiry(&miners);

        // Should fail with empty miners
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("empty miners"));
    }

    #[test]
    fn test_term_fee_distribution_rejects_duplicates() {
        let config = ConsensusConfig::testing();
        let term_fee = BoundedFee::from(1000_u64);
        let charges = TermFeeCharges::new(term_fee, &config).unwrap();

        // Create miners list with duplicates
        let addr1 = IrysAddress::random();
        let addr2 = IrysAddress::random();
        let miners_with_duplicates = vec![addr1, addr2, addr1]; // addr1 appears twice

        let result = charges.distribution_on_expiry(&miners_with_duplicates);

        // Should fail due to duplicates
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Duplicate mining addresses not allowed")
        );
    }

    #[test]
    fn test_publish_fee_charges_new() {
        let mut config = ConsensusConfig::testing();
        // Set ingress proof fee to 5%
        config.immediate_tx_inclusion_reward_percent =
            Amount::<Percentage>::percentage(dec!(0.05)).unwrap();
        config.hardforks.frontier.number_of_ingress_proofs_total = 3;

        let term_fee = BoundedFee::from(1000_u64);
        let perm_fee = BoundedFee::from(10000_u64);

        let charges = PublishFeeCharges::new(perm_fee, pre_delta_pool(&config, term_fee)).unwrap();

        // Total ingress reward should be 3 * (5% of term_fee) = 3 * 50 = 150
        assert_eq!(charges.ingress_proof_reward, U256::from(150));

        // Treasury should get perm_fee - 150 = 10000 - 150 = 9850
        assert_eq!(charges.perm_fee_treasury, U256::from(9850));

        // Total should equal perm_fee
        assert_eq!(
            charges.ingress_proof_reward + charges.perm_fee_treasury,
            perm_fee.get()
        );
    }

    #[test]
    fn test_publish_fee_ingress_proof_rewards() {
        use crate::ingress::generate_ingress_proof;
        use crate::irys::IrysSigner;

        let mut config = ConsensusConfig::testing();
        config.immediate_tx_inclusion_reward_percent =
            Amount::<Percentage>::percentage(dec!(0.05)).unwrap();

        let term_fee = BoundedFee::from(1000_u64);
        let perm_fee = BoundedFee::from(10000_u64);
        let charges = PublishFeeCharges::new(perm_fee, pre_delta_pool(&config, term_fee)).unwrap();

        // Create some test ingress proofs
        let signer1 = IrysSigner::random_signer(&config);
        let signer2 = IrysSigner::random_signer(&config);
        let data_tree_root = crate::DataTreeRoot(H256::random());
        let anchor = H256::random();

        // Generate actual ingress proofs
        let proof1 = generate_ingress_proof(
            &signer1,
            data_tree_root,
            32,
            0,
            1,
            [vec![0_u8; 32]].iter().map(|c| Ok(c.as_slice())),
            config.chain_id,
            anchor,
        )
        .unwrap();

        let proof2 = generate_ingress_proof(
            &signer2,
            data_tree_root,
            32,
            0,
            1,
            [vec![0_u8; 32]].iter().map(|c| Ok(c.as_slice())),
            config.chain_id,
            anchor,
        )
        .unwrap();

        let proofs = vec![proof1, proof2];
        let expected_per_proof = charges.ingress_proof_reward / U256::from(2);
        let amounts = [(0, expected_per_proof), (1, expected_per_proof)];
        let fee_charges = charges.ingress_proof_rewards(&proofs, &amounts).unwrap();

        // Should have 2 fee charges
        assert_eq!(fee_charges.len(), 2);

        // Each should get half of total (75 each)
        assert_eq!(fee_charges[0].amount, expected_per_proof);
        assert_eq!(fee_charges[1].amount, expected_per_proof);

        // Addresses should match signers
        assert_eq!(fee_charges[0].address, signer1.address());
        assert_eq!(fee_charges[1].address, signer2.address());

        // Total should equal ingress_proof_reward
        let total: U256 = fee_charges
            .iter()
            .map(|fc| fc.amount)
            .fold(U256::from(0), |acc, amt| acc + amt);
        assert_eq!(total, charges.ingress_proof_reward);
    }

    #[test]
    fn test_publish_fee_insufficient_perm_fee() {
        let mut config = ConsensusConfig::testing();
        config.immediate_tx_inclusion_reward_percent =
            Amount::<Percentage>::percentage(dec!(0.05)).unwrap();
        config.hardforks.frontier.number_of_ingress_proofs_total = 3;

        let term_fee = BoundedFee::from(1000_u64);
        let perm_fee = BoundedFee::from(100_u64); // Too small to cover ingress rewards (150)

        let result = PublishFeeCharges::new(perm_fee, pre_delta_pool(&config, term_fee));

        // Should fail with insufficient fee error
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("insufficient to cover ingress proof rewards")
        );
    }

    #[test]
    fn test_publish_fee_no_base_storage_cost() {
        let mut config = ConsensusConfig::testing();
        config.immediate_tx_inclusion_reward_percent =
            Amount::<Percentage>::percentage(dec!(0.05)).unwrap();
        config.hardforks.frontier.number_of_ingress_proofs_total = 3;

        let term_fee = BoundedFee::from(1000_u64);
        // Exactly equal to ingress rewards (150), no base storage cost
        let perm_fee = BoundedFee::from(150_u64);

        let result = PublishFeeCharges::new(perm_fee, pre_delta_pool(&config, term_fee));

        // Should fail because there's no base storage cost
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("must include base storage cost")
        );
    }

    #[test]
    fn test_publish_fee_ingress_proof_rewards_with_remainder() {
        use crate::ingress::generate_ingress_proof;
        use crate::irys::IrysSigner;

        let mut config = ConsensusConfig::testing();
        config.immediate_tx_inclusion_reward_percent =
            Amount::<Percentage>::percentage(dec!(0.05)).unwrap();

        let term_fee = BoundedFee::from(1003_u64); // Not evenly divisible
        let perm_fee = BoundedFee::from(10000_u64);
        let charges = PublishFeeCharges::new(perm_fee, pre_delta_pool(&config, term_fee)).unwrap();

        // Create 3 test ingress proofs
        let signers: Vec<_> = (0..3).map(|_| IrysSigner::random_signer(&config)).collect();
        let data_tree_root = crate::DataTreeRoot(H256::random());
        let anchor = H256::random();

        let proofs: Vec<_> = signers
            .iter()
            .map(|signer| {
                generate_ingress_proof(
                    signer,
                    data_tree_root,
                    32,
                    0,
                    1,
                    [vec![0_u8; 32]].iter().map(|c| Ok(c.as_slice())),
                    config.chain_id,
                    anchor,
                )
                .unwrap()
            })
            .collect();

        // Calculate expected values
        let base_per_proof = charges.ingress_proof_reward / U256::from(3);
        let remainder = charges.ingress_proof_reward % U256::from(3);
        let amounts = [
            (0, base_per_proof + remainder),
            (1, base_per_proof),
            (2, base_per_proof),
        ];
        let fee_charges = charges.ingress_proof_rewards(&proofs, &amounts).unwrap();

        // Should have 3 fee charges
        assert_eq!(fee_charges.len(), 3);

        // First proof should get base + remainder
        assert_eq!(fee_charges[0].amount, base_per_proof + remainder);

        // Others should get base
        assert_eq!(fee_charges[1].amount, base_per_proof);
        assert_eq!(fee_charges[2].amount, base_per_proof);

        // Total should equal ingress_proof_reward exactly
        let total: U256 = fee_charges
            .iter()
            .map(|fc| fc.amount)
            .fold(U256::from(0), |acc, amt| acc + amt);
        assert_eq!(total, charges.ingress_proof_reward);
    }

    /// From Delta the N proofs split one 5% pool. 5% of 1000 is 50, and 50 / 3 leaves a
    /// remainder of 2 for the first proof.
    #[test]
    fn test_publish_fee_pool_split_across_proofs_from_delta() {
        use crate::hardfork_config::Delta;
        use crate::ingress::generate_ingress_proof;
        use crate::irys::IrysSigner;

        let mut config = ConsensusConfig::testing();
        config.immediate_tx_inclusion_reward_percent =
            Amount::<Percentage>::percentage(dec!(0.05)).unwrap();
        config.hardforks.frontier.number_of_ingress_proofs_total = 3;
        config.hardforks.delta = Some(Delta {
            activation_timestamp: UnixTimestamp::from_secs(0),
            initial_slots_per_new_ledger: Delta::default_initial_slots_per_new_ledger(),
            capacity_chunk_reward_percent: Delta::default_capacity_chunk_reward_percent(),
            ingress_proof_reward_pool_percent: Delta::default_ingress_proof_reward_pool_percent(),
        });

        let term_fee = BoundedFee::from(1000_u64);
        let perm_fee = BoundedFee::from(10000_u64);
        let pool = config
            .ingress_proof_reward_pool_at(UnixTimestamp::from_secs(0), term_fee.get())
            .unwrap();
        assert_eq!(pool, U256::from(50));
        let charges = PublishFeeCharges::new(perm_fee, pool).unwrap();
        assert_eq!(charges.perm_fee_treasury, U256::from(9950));

        let data_tree_root = crate::DataTreeRoot(H256::random());
        let anchor = H256::random();
        let proofs: Vec<_> = (0..3)
            .map(|_| {
                generate_ingress_proof(
                    &IrysSigner::random_signer(&config),
                    data_tree_root,
                    32,
                    0,
                    1,
                    [vec![0_u8; 32]].iter().map(|c| Ok(c.as_slice())),
                    config.chain_id,
                    anchor,
                )
                .unwrap()
            })
            .collect();

        let amounts: Vec<U256> = charges
            .ingress_proof_rewards(
                &proofs,
                &[
                    (0, U256::from(18)),
                    (1, U256::from(16)),
                    (2, U256::from(16)),
                ],
            )
            .unwrap()
            .into_iter()
            .map(|charge| charge.amount)
            .collect();
        assert_eq!(
            amounts,
            vec![U256::from(18), U256::from(16), U256::from(16)]
        );
    }
}
