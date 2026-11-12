use std::collections::{BTreeMap, BTreeSet};

use irys_domain::EpochSnapshot;
use irys_types::{Config, DataTreeRoot, H256, IngressProof, IrysAddress, U256, UnixTimestamp};
use thiserror::Error;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRange {
    pub slot_index: u64,
    pub chunk_start: u32,
    pub chunk_end: u32,
}

pub fn touched_slot_ranges(
    submit_start_offset: u64,
    chunk_count: u32,
    partition_chunks: u64,
) -> Vec<SlotRange> {
    if chunk_count == 0 || partition_chunks == 0 {
        return Vec::new();
    }

    let mut ranges = Vec::new();
    let mut slot_index = submit_start_offset / partition_chunks;
    let mut chunks_remaining = u64::from(chunk_count);
    let mut chunk_start = 0_u32;
    let mut chunks_in_slot =
        (partition_chunks - submit_start_offset % partition_chunks).min(chunks_remaining);

    loop {
        let chunk_end = chunk_start + u32::try_from(chunks_in_slot).unwrap_or(chunk_count);
        if chunk_start < chunk_end {
            ranges.push(SlotRange {
                slot_index,
                chunk_start,
                chunk_end,
            });
        }
        chunks_remaining -= chunks_in_slot;
        if chunks_remaining == 0 {
            break;
        }
        let Some(next_slot_index) = slot_index.checked_add(1) else {
            return Vec::new();
        };
        slot_index = next_slot_index;
        chunk_start = chunk_end;
        chunks_in_slot = partition_chunks.min(chunks_remaining);
    }

    ranges
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyRequirement {
    pub required_copies: usize,
    pub required_assigned_copies: usize,
    pub max_proofs_per_unassigned_copy: usize,
}

pub fn required_copy_counts(
    required_total: usize,
    configured_assigned: usize,
    slot_assignees: &[BTreeSet<IrysAddress>],
    max_proofs_per_unassigned_copy: usize,
) -> CopyRequirement {
    let fewest_assignees = slot_assignees.iter().map(BTreeSet::len).min().unwrap_or(0);
    CopyRequirement {
        required_copies: required_total,
        required_assigned_copies: configured_assigned
            .min(fewest_assignees)
            .min(required_total),
        max_proofs_per_unassigned_copy,
    }
}

pub(crate) fn ingress_proof_chain_decode_limit(
    chunk_count: u32,
    partition_chunks: u64,
    max_proofs_per_unassigned_copy: usize,
) -> usize {
    let slot_chain_limit = if partition_chunks == 0 {
        0
    } else {
        u64::from(chunk_count)
            .div_ceil(partition_chunks)
            .saturating_add(1)
            .try_into()
            .unwrap_or(usize::MAX)
    };
    slot_chain_limit.max(max_proofs_per_unassigned_copy)
}

/// Exact ranges this miner must sign for canonically submitted transactions
/// that share one commitment. An empty result means generation must use the
/// widest unassigned range instead.
///
/// Keep this decision shared by hot chunk ingress and the bounded restore
/// sweep. The Submit offset accompanying each returned range identifies its
/// placement. If a later placement needs a range with the same `chunk_start`
/// or a strict containment relationship, only the earlier placement's range
/// is returned. The store can then remain stable until that transaction
/// promotes.
pub(super) fn local_assigned_ranges_for_generation(
    config: &Config,
    requirement_timestamp: UnixTimestamp,
    epoch_snapshot: &EpochSnapshot,
    local_address: IrysAddress,
    canonical_placements: &[(u64, u32)],
) -> Vec<(u64, SlotRange)> {
    let mut placements = canonical_placements.to_vec();
    placements.sort_by_key(|&(submit_start, _)| submit_start);
    let mut selected_ranges = Vec::new();

    for (submit_start, chunk_count) in placements {
        let slot_ranges =
            touched_slot_ranges(submit_start, chunk_count, epoch_snapshot.partition_chunks());
        let slot_assignees = slot_ranges
            .iter()
            .map(|range| {
                crate::block_validation::submit_slot_assignees(epoch_snapshot, range.slot_index)
            })
            .collect::<Vec<_>>();
        let requirement = required_copy_counts(
            usize::from(crate::block_validation::required_ingress_proofs_total(
                &config.consensus.hardforks,
                requirement_timestamp,
                epoch_snapshot,
            )),
            usize::from(config.number_of_ingress_proofs_from_assignees_at(requirement_timestamp)),
            &slot_assignees,
            usize::from(
                config
                    .consensus
                    .hardforks
                    .max_proofs_per_unassigned_copy_at(requirement_timestamp),
            ),
        );
        if requirement.required_assigned_copies == 0 {
            continue;
        }

        for (range, assignees) in slot_ranges.into_iter().zip(slot_assignees) {
            if assignees.contains(&local_address) {
                let conflicts_with_earlier =
                    selected_ranges
                        .iter()
                        .any(|(_, earlier): &(u64, SlotRange)| {
                            let earlier_strictly_contains = earlier.chunk_start
                                <= range.chunk_start
                                && earlier.chunk_end >= range.chunk_end
                                && *earlier != range;
                            let range_strictly_contains = range.chunk_start <= earlier.chunk_start
                                && range.chunk_end >= earlier.chunk_end
                                && range != *earlier;
                            earlier.chunk_start == range.chunk_start
                                || earlier_strictly_contains
                                || range_strictly_contains
                        });
                if !conflicts_with_earlier {
                    selected_ranges.push((submit_start, range));
                }
            }
        }
    }

    selected_ranges
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProofCopy {
    pub proof_indices: Vec<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxProofCopies<'a> {
    pub tx_id: H256,
    pub proofs: &'a [IngressProof],
    pub copies: Vec<ProofCopy>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CopyRuleError {
    #[error("chunk size must be nonzero")]
    InvalidChunkSize,
    #[error("transaction {tx_id:?} has more chunks than ingress proof ranges can encode")]
    ChunkCountTooLarge { tx_id: H256 },
    #[error("copy {copy_index} for transaction {tx_id:?} never reaches the transaction end")]
    ChainNeverReachesEnd { tx_id: H256, copy_index: usize },
    #[error("copy {copy_index} for transaction {tx_id:?} exceeds the decode limit {limit}")]
    ChainTooLong {
        tx_id: H256,
        copy_index: usize,
        limit: usize,
    },
    #[error("proof {proof_index} does not carry transaction {tx_id:?}'s data header")]
    ProofForAnotherTx { tx_id: H256, proof_index: usize },
    #[error("{count} proofs remain after the last publish transaction")]
    ProofsAfterLastTx { count: usize },
    #[error("expected {expected} copies but found {actual}")]
    WrongCopyCount { expected: usize, actual: usize },
    #[error("expected {expected} proof signers but found {actual}")]
    SignerCountMismatch { expected: usize, actual: usize },
    #[error("expected {expected} slot-assignee sets but found {actual}")]
    SlotAssigneeCountMismatch { expected: usize, actual: usize },
    #[error("copy {copy_index} refers to proof index {proof_index}, which is out of bounds")]
    ProofIndexOutOfBounds {
        copy_index: usize,
        proof_index: usize,
    },
    #[error("proof {proof_index} occurs in more than one copy")]
    ProofInMultipleCopies { proof_index: usize },
    #[error("proof {proof_index} does not occur in a copy")]
    ProofNotInAnyCopy { proof_index: usize },
    #[error("proofs {first_proof_index} and {second_proof_index} overlap for one signer")]
    OverlappingProofsForSigner {
        first_proof_index: usize,
        second_proof_index: usize,
    },
    #[error("assigned copy {copy_index} must have {expected} proofs but has {actual}")]
    AssignedCopyWrongProofCount {
        copy_index: usize,
        expected: usize,
        actual: usize,
    },
    #[error("proof {proof_index} in assigned copy {copy_index} is not slot {slot_index}'s range")]
    AssignedProofNotASlotRange {
        copy_index: usize,
        proof_index: usize,
        slot_index: u64,
    },
    #[error("proof {proof_index}'s signer is not assigned to slot {slot_index}")]
    AssignedSignerNotOnSlot { proof_index: usize, slot_index: u64 },
    #[error("unassigned copy {copy_index} is empty")]
    UnassignedCopyEmpty { copy_index: usize },
    #[error("unassigned copy {copy_index} has {actual} proofs, above the limit {limit}")]
    TooManyProofsInUnassignedCopy {
        copy_index: usize,
        actual: usize,
        limit: usize,
    },
    #[error("unassigned copy {copy_index} does not start at chunk zero")]
    ChainDoesNotStartAtZero { copy_index: usize },
    #[error("unassigned copy {copy_index} does not end at chunk {chunk_count}")]
    ChainDoesNotReachEnd { copy_index: usize, chunk_count: u32 },
    #[error("proof {proof_index} in copy {copy_index} leaves a gap")]
    GapInChain {
        copy_index: usize,
        proof_index: usize,
    },
    #[error("proof {proof_index} in copy {copy_index} is covered by its neighbours")]
    RedundantProofInChain {
        copy_index: usize,
        proof_index: usize,
    },
    #[error("proof {proof_index} in copy {copy_index} does not strictly increase both bounds")]
    StartOrEndNotIncreasing {
        copy_index: usize,
        proof_index: usize,
    },
}

pub fn split_into_copies<'a>(
    proofs: &'a [IngressProof],
    txs: &[(H256, DataTreeRoot, u64)],
    required_copies: usize,
    max_chain_len_for: impl Fn(u32) -> usize,
    chunk_size: u64,
) -> Result<Vec<TxProofCopies<'a>>, CopyRuleError> {
    if chunk_size == 0 {
        return Err(CopyRuleError::InvalidChunkSize);
    }

    let mut proof_cursor = 0_usize;
    let mut decoded = Vec::with_capacity(txs.len());
    for &(tx_id, data_tree_root, data_size) in txs {
        let chunk_count_u64 = data_size.div_ceil(chunk_size);
        let chunk_count = u32::try_from(chunk_count_u64)
            .map_err(|_| CopyRuleError::ChunkCountTooLarge { tx_id })?;
        let tx_proof_start = proof_cursor;
        let mut copies = Vec::with_capacity(required_copies);

        for copy_index in 0..required_copies {
            let mut proof_indices = Vec::new();
            let decode_limit = max_chain_len_for(chunk_count);
            loop {
                let Some(proof) = proofs.get(proof_cursor) else {
                    return Err(CopyRuleError::ChainNeverReachesEnd { tx_id, copy_index });
                };
                if proof.data_tree_root != data_tree_root || proof.data_size != data_size {
                    return Err(CopyRuleError::ProofForAnotherTx {
                        tx_id,
                        proof_index: proof_cursor,
                    });
                }

                proof_indices.push(proof_cursor - tx_proof_start);
                proof_cursor += 1;
                if proof_indices.len() > decode_limit {
                    return Err(CopyRuleError::ChainTooLong {
                        tx_id,
                        copy_index,
                        limit: decode_limit,
                    });
                }
                if proof.chunk_end == chunk_count {
                    break;
                }
            }
            copies.push(ProofCopy { proof_indices });
        }

        decoded.push(TxProofCopies {
            tx_id,
            proofs: &proofs[tx_proof_start..proof_cursor],
            copies,
        });
    }

    if proof_cursor != proofs.len() {
        return Err(CopyRuleError::ProofsAfterLastTx {
            count: proofs.len() - proof_cursor,
        });
    }
    Ok(decoded)
}

pub fn check_copy_rules(
    tx: &TxProofCopies<'_>,
    signers: &[IrysAddress],
    slot_ranges: &[SlotRange],
    slot_assignees: &[BTreeSet<IrysAddress>],
    requirement: &CopyRequirement,
) -> Result<(), CopyRuleError> {
    if tx.copies.len() != requirement.required_copies {
        return Err(CopyRuleError::WrongCopyCount {
            expected: requirement.required_copies,
            actual: tx.copies.len(),
        });
    }
    if signers.len() != tx.proofs.len() {
        return Err(CopyRuleError::SignerCountMismatch {
            expected: tx.proofs.len(),
            actual: signers.len(),
        });
    }
    if slot_assignees.len() != slot_ranges.len() {
        return Err(CopyRuleError::SlotAssigneeCountMismatch {
            expected: slot_ranges.len(),
            actual: slot_assignees.len(),
        });
    }

    let mut seen_proofs = vec![false; tx.proofs.len()];
    for (copy_index, copy) in tx.copies.iter().enumerate() {
        for &proof_index in &copy.proof_indices {
            let Some(seen) = seen_proofs.get_mut(proof_index) else {
                return Err(CopyRuleError::ProofIndexOutOfBounds {
                    copy_index,
                    proof_index,
                });
            };
            if *seen {
                return Err(CopyRuleError::ProofInMultipleCopies { proof_index });
            }
            *seen = true;
        }
    }
    if let Some(proof_index) = seen_proofs.iter().position(|seen| !seen) {
        return Err(CopyRuleError::ProofNotInAnyCopy { proof_index });
    }

    let mut ranges_by_signer = BTreeMap::<IrysAddress, Vec<(u32, u32, usize)>>::new();
    for (proof_index, (proof, signer)) in tx.proofs.iter().zip(signers).enumerate() {
        ranges_by_signer.entry(*signer).or_default().push((
            proof.chunk_start,
            proof.chunk_end,
            proof_index,
        ));
    }
    for ranges in ranges_by_signer.values_mut() {
        ranges.sort_unstable();
        for adjacent in ranges.windows(2) {
            if adjacent[1].0 < adjacent[0].1 {
                return Err(CopyRuleError::OverlappingProofsForSigner {
                    first_proof_index: adjacent[0].2,
                    second_proof_index: adjacent[1].2,
                });
            }
        }
    }

    for (copy_index, copy) in tx
        .copies
        .iter()
        .take(requirement.required_assigned_copies)
        .enumerate()
    {
        if copy.proof_indices.len() != slot_ranges.len() {
            return Err(CopyRuleError::AssignedCopyWrongProofCount {
                copy_index,
                expected: slot_ranges.len(),
                actual: copy.proof_indices.len(),
            });
        }
        for ((&proof_index, slot_range), assignees) in copy
            .proof_indices
            .iter()
            .zip(slot_ranges)
            .zip(slot_assignees)
        {
            let proof = &tx.proofs[proof_index];
            if proof.chunk_start != slot_range.chunk_start
                || proof.chunk_end != slot_range.chunk_end
            {
                return Err(CopyRuleError::AssignedProofNotASlotRange {
                    copy_index,
                    proof_index,
                    slot_index: slot_range.slot_index,
                });
            }
            if !assignees.contains(&signers[proof_index]) {
                return Err(CopyRuleError::AssignedSignerNotOnSlot {
                    proof_index,
                    slot_index: slot_range.slot_index,
                });
            }
        }
    }

    let chunk_count = slot_ranges.last().map_or(0, |range| range.chunk_end);
    for (copy_index, copy) in tx
        .copies
        .iter()
        .enumerate()
        .skip(requirement.required_assigned_copies)
    {
        if copy.proof_indices.is_empty() {
            return Err(CopyRuleError::UnassignedCopyEmpty { copy_index });
        }
        if copy.proof_indices.len() > requirement.max_proofs_per_unassigned_copy {
            return Err(CopyRuleError::TooManyProofsInUnassignedCopy {
                copy_index,
                actual: copy.proof_indices.len(),
                limit: requirement.max_proofs_per_unassigned_copy,
            });
        }

        let first = &tx.proofs[copy.proof_indices[0]];
        let last = &tx.proofs[*copy.proof_indices.last().expect("copy is nonempty")];
        if first.chunk_start != 0 {
            return Err(CopyRuleError::ChainDoesNotStartAtZero { copy_index });
        }
        if last.chunk_end != chunk_count {
            return Err(CopyRuleError::ChainDoesNotReachEnd {
                copy_index,
                chunk_count,
            });
        }

        for adjacent_indices in copy.proof_indices.windows(2) {
            let previous = &tx.proofs[adjacent_indices[0]];
            let current_index = adjacent_indices[1];
            let current = &tx.proofs[current_index];
            if current.chunk_start <= previous.chunk_start
                || current.chunk_end <= previous.chunk_end
            {
                return Err(CopyRuleError::StartOrEndNotIncreasing {
                    copy_index,
                    proof_index: current_index,
                });
            }
            if current.chunk_start > previous.chunk_end {
                return Err(CopyRuleError::GapInChain {
                    copy_index,
                    proof_index: current_index,
                });
            }
        }

        for neighbours in copy.proof_indices.windows(3) {
            if tx.proofs[neighbours[0]].chunk_end >= tx.proofs[neighbours[2]].chunk_start {
                return Err(CopyRuleError::RedundantProofInChain {
                    copy_index,
                    proof_index: neighbours[1],
                });
            }
        }
    }

    Ok(())
}

pub fn copy_rewards(
    tx: &TxProofCopies<'_>,
    data_size: u64,
    chunk_size: u64,
    pool: U256,
) -> eyre::Result<Vec<(usize, U256)>> {
    eyre::ensure!(data_size > 0, "data size must be nonzero");
    eyre::ensure!(chunk_size > 0, "chunk size must be nonzero");
    eyre::ensure!(!tx.copies.is_empty(), "at least one copy is required");

    let copy_count = U256::from(tx.copies.len());
    let copy_share = pool / copy_count;
    let pool_remainder = pool % copy_count;
    let data_size_u256 = U256::from(data_size);
    let mut rewards = vec![None; tx.proofs.len()];
    for copy in &tx.copies {
        eyre::ensure!(!copy.proof_indices.is_empty(), "copy must contain a proof");
        let mut previous_chunk_end = 0_u32;
        let mut credited_copy_bytes = 0_u64;
        let mut allocated_copy_reward = U256::from(0);
        for &proof_index in &copy.proof_indices {
            let proof = tx
                .proofs
                .get(proof_index)
                .ok_or_else(|| eyre::eyre!("proof index {proof_index} is out of bounds"))?;
            eyre::ensure!(
                rewards[proof_index].is_none(),
                "proof occurs in multiple copies"
            );

            let first_credited_chunk = proof.chunk_start.max(previous_chunk_end);
            let first_credited_byte = u64::from(first_credited_chunk)
                .checked_mul(chunk_size)
                .ok_or_else(|| eyre::eyre!("credited byte range overflow"))?;
            let credited_end_byte = u64::from(proof.chunk_end)
                .checked_mul(chunk_size)
                .ok_or_else(|| eyre::eyre!("credited byte range overflow"))?
                .min(data_size);
            let credited_bytes = credited_end_byte
                .checked_sub(first_credited_byte)
                .ok_or_else(|| eyre::eyre!("credited byte range is not increasing"))?;
            credited_copy_bytes = credited_copy_bytes
                .checked_add(credited_bytes)
                .ok_or_else(|| eyre::eyre!("credited byte total overflow"))?;

            let amount = copy_share
                .checked_mul(U256::from(credited_bytes))
                .ok_or_else(|| eyre::eyre!("ingress reward multiplication overflow"))?
                / data_size_u256;
            allocated_copy_reward = allocated_copy_reward
                .checked_add(amount)
                .ok_or_else(|| eyre::eyre!("copy reward sum overflow"))?;
            rewards[proof_index] = Some(amount);
            previous_chunk_end = proof.chunk_end;
        }
        eyre::ensure!(
            credited_copy_bytes == data_size,
            "copy credits {credited_copy_bytes} bytes instead of {data_size}"
        );
        let copy_remainder = copy_share
            .checked_sub(allocated_copy_reward)
            .ok_or_else(|| eyre::eyre!("copy reward allocation exceeds its share"))?;
        let first_proof_index = copy.proof_indices[0];
        let first_reward = rewards[first_proof_index]
            .expect("the copy's first proof has a reward")
            .checked_add(copy_remainder)
            .ok_or_else(|| eyre::eyre!("copy reward remainder overflow"))?;
        rewards[first_proof_index] = Some(first_reward);
    }

    eyre::ensure!(
        rewards.iter().all(Option::is_some),
        "every proof must occur in exactly one copy"
    );
    let first_proof_index = tx.copies[0].proof_indices[0];
    let first_reward = rewards[first_proof_index]
        .expect("the first copy's first proof has a reward")
        .checked_add(pool_remainder)
        .ok_or_else(|| eyre::eyre!("ingress reward remainder overflow"))?;
    rewards[first_proof_index] = Some(first_reward);

    let rewards = rewards
        .into_iter()
        .enumerate()
        .map(|(proof_index, amount)| (proof_index, amount.expect("all proofs have rewards")))
        .collect::<Vec<_>>();
    let total =
        rewards
            .iter()
            .try_fold(U256::from(0), |total, (_, amount)| -> eyre::Result<U256> {
                total
                    .checked_add(*amount)
                    .ok_or_else(|| eyre::eyre!("total ingress reward overflow"))
            })?;
    eyre::ensure!(total == pool, "ingress rewards do not sum to the pool");
    Ok(rewards)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use irys_domain::{EpochSnapshot, StakeEntry};
    use irys_types::{
        CommitmentStatus, Config, ConsensusConfig, DataLedger, DataTreeRoot, H256, IngressProof,
        IrysAddress, NodeConfig, U256, UnixTimestamp, ingress::IngressProofV2, irys::IrysSigner,
        partition::PartitionAssignment,
    };
    use rstest::rstest;

    use super::{
        CopyRequirement, CopyRuleError, ProofCopy, SlotRange, TxProofCopies, check_copy_rules,
        copy_rewards, ingress_proof_chain_decode_limit, local_assigned_ranges_for_generation,
        required_copy_counts, split_into_copies, touched_slot_ranges,
    };

    const CHUNK_SIZE: u64 = 10;

    fn data_tree_root(value: u8) -> DataTreeRoot {
        DataTreeRoot(H256::repeat_byte(value))
    }

    fn proof(
        data_tree_root: DataTreeRoot,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
    ) -> IngressProof {
        IngressProof::V2(IngressProofV2 {
            signature: Default::default(),
            data_tree_root,
            data_size,
            chunk_start,
            chunk_end,
            proof: H256::repeat_byte(17),
            chain_id: 1,
            anchor: H256::repeat_byte(18),
        })
    }

    fn signer() -> IrysSigner {
        IrysSigner::random_signer(&ConsensusConfig::testing())
    }

    fn signed_proof(signer: &IrysSigner, chunk_start: u32, chunk_end: u32) -> IngressProof {
        let mut proof = proof(data_tree_root(1), 100, chunk_start, chunk_end);
        signer
            .sign_ingress_proof(&mut proof)
            .expect("test ingress proof must sign");
        proof
    }

    fn addresses(values: &[IrysAddress]) -> BTreeSet<IrysAddress> {
        values.iter().copied().collect()
    }

    fn slot_ranges() -> Vec<SlotRange> {
        vec![
            SlotRange {
                slot_index: 4,
                chunk_start: 0,
                chunk_end: 2,
            },
            SlotRange {
                slot_index: 5,
                chunk_start: 2,
                chunk_end: 6,
            },
            SlotRange {
                slot_index: 6,
                chunk_start: 6,
                chunk_end: 10,
            },
        ]
    }

    fn copies(proof_indices: &[&[usize]]) -> Vec<ProofCopy> {
        proof_indices
            .iter()
            .map(|indices| ProofCopy {
                proof_indices: indices.to_vec(),
            })
            .collect()
    }

    #[test]
    fn one_slot_tx() {
        assert_eq!(
            touched_slot_ranges(2, 3, 10),
            vec![SlotRange {
                slot_index: 0,
                chunk_start: 0,
                chunk_end: 3,
            }]
        );
    }

    #[test]
    fn tx_starting_on_a_slot_boundary_uses_the_next_slot() {
        assert_eq!(
            touched_slot_ranges(10, 4, 10),
            vec![SlotRange {
                slot_index: 1,
                chunk_start: 0,
                chunk_end: 4,
            }]
        );
    }

    #[test]
    fn slot_index_overflow_returns_no_ranges() {
        assert!(touched_slot_ranges(u64::MAX, 2, 1).is_empty());
    }

    #[test]
    fn two_slot_tx_split_at_the_boundary() {
        assert_eq!(
            touched_slot_ranges(8, 4, 10),
            vec![
                SlotRange {
                    slot_index: 0,
                    chunk_start: 0,
                    chunk_end: 2,
                },
                SlotRange {
                    slot_index: 1,
                    chunk_start: 2,
                    chunk_end: 4,
                },
            ]
        );
    }

    #[test]
    fn three_slot_tx_max_size() {
        assert_eq!(
            touched_slot_ranges(3, 8, 4),
            vec![
                SlotRange {
                    slot_index: 0,
                    chunk_start: 0,
                    chunk_end: 1,
                },
                SlotRange {
                    slot_index: 1,
                    chunk_start: 1,
                    chunk_end: 5,
                },
                SlotRange {
                    slot_index: 2,
                    chunk_start: 5,
                    chunk_end: 8,
                },
            ]
        );
    }

    #[test]
    fn tx_ending_on_a_slot_boundary_touches_no_empty_slot() {
        assert_eq!(
            touched_slot_ranges(8, 2, 10),
            vec![SlotRange {
                slot_index: 0,
                chunk_start: 0,
                chunk_end: 2,
            }]
        );
    }

    #[test]
    fn assigned_copies_clamp_to_the_fewest_assignees_on_any_touched_slot() {
        let slot_assignees = vec![
            addresses(&[IrysAddress::from([1; 20]), IrysAddress::from([2; 20])]),
            addresses(&[IrysAddress::from([1; 20])]),
            addresses(&[
                IrysAddress::from([1; 20]),
                IrysAddress::from([2; 20]),
                IrysAddress::from([3; 20]),
            ]),
        ];

        assert_eq!(
            required_copy_counts(5, 3, &slot_assignees, 8),
            CopyRequirement {
                required_copies: 5,
                required_assigned_copies: 1,
                max_proofs_per_unassigned_copy: 8,
            }
        );
    }

    #[test]
    fn assigned_copies_also_clamp_to_required_total() {
        let slot_assignees = vec![addresses(&[
            IrysAddress::from([1; 20]),
            IrysAddress::from([2; 20]),
            IrysAddress::from([3; 20]),
        ])];

        assert_eq!(
            required_copy_counts(1, 3, &slot_assignees, 8),
            CopyRequirement {
                required_copies: 1,
                required_assigned_copies: 1,
                max_proofs_per_unassigned_copy: 8,
            }
        );
    }

    #[test]
    fn chain_decode_limit_uses_the_larger_slot_or_unassigned_bound() {
        assert_eq!(ingress_proof_chain_decode_limit(10, 4, 2), 4);
        assert_eq!(ingress_proof_chain_decode_limit(10, 4, 8), 8);
        assert_eq!(ingress_proof_chain_decode_limit(10, 0, 8), 8);
    }

    #[test]
    fn submit_slot_assignees_returns_distinct_miners_for_one_submit_slot() {
        let first = IrysAddress::from([1; 20]);
        let second = IrysAddress::from([2; 20]);
        let ignored = IrysAddress::from([3; 20]);
        let mut epoch_snapshot = EpochSnapshot::default();
        for (partition_byte, miner_address, ledger_id, slot_index) in [
            (1, first, DataLedger::Submit, 7),
            (2, first, DataLedger::Submit, 7),
            (3, second, DataLedger::Submit, 7),
            (4, ignored, DataLedger::Submit, 8),
            (5, ignored, DataLedger::Publish, 7),
        ] {
            let partition_hash = H256::repeat_byte(partition_byte);
            epoch_snapshot.partition_assignments.data_partitions.insert(
                partition_hash,
                PartitionAssignment {
                    partition_hash,
                    miner_address,
                    ledger_id: Some(ledger_id.into()),
                    slot_index: Some(slot_index),
                },
            );
        }

        assert_eq!(
            crate::block_validation::submit_slot_assignees(&epoch_snapshot, 7),
            addresses(&[first, second])
        );
    }

    #[test]
    fn assigned_generation_keeps_the_earliest_of_containing_placement_ranges() {
        let local_address = IrysAddress::from([1; 20]);
        let other_address = IrysAddress::from([2; 20]);
        let mut node_config = NodeConfig::testing();
        node_config.consensus.get_mut().num_chunks_in_partition = 10;
        node_config
            .consensus
            .get_mut()
            .hardforks
            .frontier
            .number_of_ingress_proofs_from_assignees = 1;
        let config = Config::new_with_random_peer_id(node_config);
        let mut epoch_snapshot = EpochSnapshot {
            config: config.clone(),
            ..EpochSnapshot::default()
        };
        for (address, id_byte) in [(local_address, 1), (other_address, 2)] {
            epoch_snapshot.commitment_state.stake_commitments.insert(
                address,
                StakeEntry {
                    id: H256::repeat_byte(id_byte),
                    commitment_status: CommitmentStatus::Active,
                    signer: address,
                    amount: U256::from(1),
                    reward_address: address,
                },
            );
        }
        for (slot_index, miner_address, partition_byte) in
            [(0, other_address, 3), (1, local_address, 4)]
        {
            let partition_hash = H256::repeat_byte(partition_byte);
            epoch_snapshot.partition_assignments.data_partitions.insert(
                partition_hash,
                PartitionAssignment {
                    partition_hash,
                    miner_address,
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(slot_index),
                },
            );
        }

        assert_eq!(epoch_snapshot.partition_chunks(), 10);
        assert_eq!(
            local_assigned_ranges_for_generation(
                &config,
                UnixTimestamp::from_secs(0),
                &epoch_snapshot,
                local_address,
                &[(7, 10), (10, 10)],
            ),
            vec![(
                7,
                SlotRange {
                    slot_index: 1,
                    chunk_start: 3,
                    chunk_end: 10,
                }
            )]
        );
    }

    #[test]
    fn whole_tx_proofs_give_one_copy_each() {
        let root = data_tree_root(1);
        let proofs = vec![proof(root, 100, 0, 10), proof(root, 100, 0, 10)];
        let decoded = split_into_copies(
            &proofs,
            &[(H256::repeat_byte(1), root, 100)],
            2,
            |_| 8,
            CHUNK_SIZE,
        )
        .unwrap();

        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].proofs.len(), 2);
        assert_eq!(decoded[0].copies, copies(&[&[0], &[1]]));
    }

    #[test]
    fn overlapping_fragments_form_one_chain() {
        let root = data_tree_root(1);
        let proofs = vec![proof(root, 100, 0, 6), proof(root, 100, 4, 10)];
        let decoded = split_into_copies(
            &proofs,
            &[(H256::repeat_byte(1), root, 100)],
            1,
            |_| 8,
            CHUNK_SIZE,
        )
        .unwrap();

        assert_eq!(decoded[0].copies, copies(&[&[0, 1]]));
    }

    #[test]
    fn chain_that_never_reaches_the_end_is_rejected() {
        let root = data_tree_root(1);
        let proofs = vec![proof(root, 100, 0, 6)];

        assert!(matches!(
            split_into_copies(
                &proofs,
                &[(H256::repeat_byte(1), root, 100)],
                1,
                |_| 8,
                CHUNK_SIZE,
            ),
            Err(CopyRuleError::ChainNeverReachesEnd { .. })
        ));
    }

    #[test]
    fn proofs_after_the_last_tx_are_rejected() {
        let root = data_tree_root(1);
        let proofs = vec![proof(root, 100, 0, 10), proof(root, 100, 0, 10)];

        assert!(matches!(
            split_into_copies(
                &proofs,
                &[(H256::repeat_byte(1), root, 100)],
                1,
                |_| 8,
                CHUNK_SIZE,
            ),
            Err(CopyRuleError::ProofsAfterLastTx { .. })
        ));
    }

    #[test]
    fn proofs_with_no_publish_txs_are_rejected() {
        let proofs = vec![proof(data_tree_root(1), 100, 0, 10)];

        assert!(matches!(
            split_into_copies(&proofs, &[], 1, |_| 8, CHUNK_SIZE),
            Err(CopyRuleError::ProofsAfterLastTx { .. })
        ));
    }

    #[test]
    fn chain_longer_than_the_decode_limit_is_rejected() {
        let root = data_tree_root(1);
        let proofs = vec![
            proof(root, 100, 0, 2),
            proof(root, 100, 1, 4),
            proof(root, 100, 3, 6),
            proof(root, 100, 5, 10),
        ];

        assert!(matches!(
            split_into_copies(
                &proofs,
                &[(H256::repeat_byte(1), root, 100)],
                1,
                |_| 3,
                CHUNK_SIZE,
            ),
            Err(CopyRuleError::ChainTooLong { .. })
        ));
    }

    #[test]
    fn chain_of_exactly_the_decode_limit_is_accepted() {
        let root = data_tree_root(1);
        let proofs = vec![
            proof(root, 100, 0, 4),
            proof(root, 100, 3, 7),
            proof(root, 100, 6, 10),
        ];

        let decoded = split_into_copies(
            &proofs,
            &[(H256::repeat_byte(1), root, 100)],
            1,
            |_| 3,
            CHUNK_SIZE,
        )
        .unwrap();
        assert_eq!(decoded[0].copies, copies(&[&[0, 1, 2]]));
    }

    #[test]
    fn proof_for_another_tx_is_rejected() {
        let root = data_tree_root(1);
        let proofs = vec![proof(data_tree_root(2), 100, 0, 10)];

        assert!(matches!(
            split_into_copies(
                &proofs,
                &[(H256::repeat_byte(1), root, 100)],
                1,
                |_| 8,
                CHUNK_SIZE,
            ),
            Err(CopyRuleError::ProofForAnotherTx { .. })
        ));
    }

    #[test]
    fn two_txs_with_one_commitment_each_get_their_own_copies() {
        let shared_root = data_tree_root(1);
        let proofs = vec![
            proof(shared_root, 100, 0, 10),
            proof(shared_root, 100, 0, 10),
        ];
        let decoded = split_into_copies(
            &proofs,
            &[
                (H256::repeat_byte(1), shared_root, 100),
                (H256::repeat_byte(2), shared_root, 100),
            ],
            1,
            |_| 8,
            CHUNK_SIZE,
        )
        .unwrap();

        assert_eq!(decoded.len(), 2);
        assert_eq!(decoded[0].tx_id, H256::repeat_byte(1));
        assert_eq!(decoded[0].proofs, &proofs[..1]);
        assert_eq!(decoded[1].tx_id, H256::repeat_byte(2));
        assert_eq!(decoded[1].proofs, &proofs[1..]);
        assert_eq!(decoded[0].copies, copies(&[&[0]]));
        assert_eq!(decoded[1].copies, copies(&[&[0]]));
    }

    #[test]
    fn three_slot_tx_three_assigned_copies_take_nine_proofs() {
        let ranges = slot_ranges();
        let signers: Vec<_> = (0..9).map(|_| signer()).collect();
        let proofs: Vec<_> = (0..3)
            .flat_map(|copy_index| {
                ranges.iter().enumerate().map({
                    let signers = &signers;
                    move |(slot_offset, range)| {
                        signed_proof(
                            &signers[copy_index * 3 + slot_offset],
                            range.chunk_start,
                            range.chunk_end,
                        )
                    }
                })
            })
            .collect();
        let proof_signers: Vec<_> = signers.iter().map(IrysSigner::address).collect();
        let slot_assignees = (0..3)
            .map(|slot_offset| {
                addresses(&[
                    signers[slot_offset].address(),
                    signers[3 + slot_offset].address(),
                    signers[6 + slot_offset].address(),
                ])
            })
            .collect::<Vec<_>>();
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1, 2], &[3, 4, 5], &[6, 7, 8]]),
        };

        check_copy_rules(
            &tx,
            &proof_signers,
            &ranges,
            &slot_assignees,
            &CopyRequirement {
                required_copies: 3,
                required_assigned_copies: 3,
                max_proofs_per_unassigned_copy: 8,
            },
        )
        .unwrap();
    }

    #[test]
    fn shared_assignees_case_promotes_as_a_a_b_and_b_c_c() {
        let ranges = slot_ranges();
        let signer_a = signer();
        let signer_b = signer();
        let signer_c = signer();
        let proofs = vec![
            signed_proof(&signer_a, 0, 2),
            signed_proof(&signer_a, 2, 6),
            signed_proof(&signer_b, 6, 10),
            signed_proof(&signer_b, 0, 2),
            signed_proof(&signer_c, 2, 6),
            signed_proof(&signer_c, 6, 10),
        ];
        let proof_signers = vec![
            signer_a.address(),
            signer_a.address(),
            signer_b.address(),
            signer_b.address(),
            signer_c.address(),
            signer_c.address(),
        ];
        let slot_assignees = vec![
            addresses(&[signer_a.address(), signer_b.address()]),
            addresses(&[signer_a.address(), signer_c.address()]),
            addresses(&[signer_b.address(), signer_c.address()]),
        ];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1, 2], &[3, 4, 5]]),
        };

        check_copy_rules(
            &tx,
            &proof_signers,
            &ranges,
            &slot_assignees,
            &CopyRequirement {
                required_copies: 2,
                required_assigned_copies: 2,
                max_proofs_per_unassigned_copy: 8,
            },
        )
        .unwrap();
    }

    #[test]
    fn assigned_proof_wider_than_its_slot_is_rejected() {
        let ranges = slot_ranges();
        let signers: Vec<_> = (0..3).map(|_| signer()).collect();
        let proofs = vec![
            signed_proof(&signers[0], 0, 3),
            signed_proof(&signers[1], 2, 6),
            signed_proof(&signers[2], 6, 10),
        ];
        let proof_signers: Vec<_> = signers.iter().map(IrysSigner::address).collect();
        let slot_assignees: Vec<_> = proof_signers
            .iter()
            .map(|address| addresses(&[*address]))
            .collect();
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1, 2]]),
        };

        assert!(matches!(
            check_copy_rules(
                &tx,
                &proof_signers,
                &ranges,
                &slot_assignees,
                &CopyRequirement {
                    required_copies: 1,
                    required_assigned_copies: 1,
                    max_proofs_per_unassigned_copy: 8,
                },
            ),
            Err(CopyRuleError::AssignedProofNotASlotRange { .. })
        ));
    }

    #[test]
    fn signer_not_on_the_slot_is_rejected() {
        let ranges = slot_ranges();
        let signers: Vec<_> = (0..4).map(|_| signer()).collect();
        let proofs = vec![
            signed_proof(&signers[0], 0, 2),
            signed_proof(&signers[1], 2, 6),
            signed_proof(&signers[2], 6, 10),
        ];
        let proof_signers = signers[..3]
            .iter()
            .map(IrysSigner::address)
            .collect::<Vec<_>>();
        let slot_assignees = vec![
            addresses(&[signers[3].address()]),
            addresses(&[signers[1].address()]),
            addresses(&[signers[2].address()]),
        ];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1, 2]]),
        };

        assert!(matches!(
            check_copy_rules(
                &tx,
                &proof_signers,
                &ranges,
                &slot_assignees,
                &CopyRequirement {
                    required_copies: 1,
                    required_assigned_copies: 1,
                    max_proofs_per_unassigned_copy: 8,
                },
            ),
            Err(CopyRuleError::AssignedSignerNotOnSlot { .. })
        ));
    }

    #[test]
    fn moved_assignee_counts_as_an_unassigned_fragment() {
        let ranges = slot_ranges();
        let assigned: Vec<_> = (0..3).map(|_| signer()).collect();
        let moved: Vec<_> = (0..2).map(|_| signer()).collect();
        let proofs = vec![
            signed_proof(&assigned[0], 0, 2),
            signed_proof(&assigned[1], 2, 6),
            signed_proof(&assigned[2], 6, 10),
            signed_proof(&moved[0], 0, 4),
            signed_proof(&moved[1], 4, 10),
        ];
        let proof_signers = assigned
            .iter()
            .chain(&moved)
            .map(IrysSigner::address)
            .collect::<Vec<_>>();
        let slot_assignees = vec![
            addresses(&[assigned[0].address(), moved[0].address()]),
            addresses(&[assigned[1].address(), moved[1].address()]),
            addresses(&[assigned[2].address()]),
        ];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1, 2], &[3, 4]]),
        };

        check_copy_rules(
            &tx,
            &proof_signers,
            &ranges,
            &slot_assignees,
            &CopyRequirement {
                required_copies: 2,
                required_assigned_copies: 1,
                max_proofs_per_unassigned_copy: 2,
            },
        )
        .unwrap();
    }

    #[test]
    fn signer_with_overlapping_proofs_is_rejected() {
        let proof_signer = signer();
        let proofs = vec![
            signed_proof(&proof_signer, 0, 6),
            signed_proof(&proof_signer, 4, 10),
        ];
        let proof_signers = vec![proof_signer.address(), proof_signer.address()];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1]]),
        };

        assert!(matches!(
            check_copy_rules(
                &tx,
                &proof_signers,
                &slot_ranges(),
                &[BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
                &CopyRequirement {
                    required_copies: 1,
                    required_assigned_copies: 0,
                    max_proofs_per_unassigned_copy: 8,
                },
            ),
            Err(CopyRuleError::OverlappingProofsForSigner { .. })
        ));
    }

    #[rstest]
    #[case(
        &[(0, 3), (4, 10)],
        CopyRuleError::GapInChain { copy_index: 0, proof_index: 1 }
    )]
    #[case(
        &[(0, 6), (2, 7), (4, 10)],
        CopyRuleError::RedundantProofInChain { copy_index: 0, proof_index: 1 }
    )]
    #[case(
        &[(0, 4), (2, 6), (4, 10)],
        CopyRuleError::RedundantProofInChain { copy_index: 0, proof_index: 1 }
    )]
    #[case(
        &[(0, 6), (0, 10)],
        CopyRuleError::StartOrEndNotIncreasing { copy_index: 0, proof_index: 1 }
    )]
    fn gap_redundant_middle_and_non_increasing_chains_are_rejected(
        #[case] proof_ranges: &[(u32, u32)],
        #[case] expected: CopyRuleError,
    ) {
        let signers: Vec<_> = proof_ranges.iter().map(|_| signer()).collect();
        let proofs = proof_ranges
            .iter()
            .zip(&signers)
            .map(|(&(start, end), signer)| signed_proof(signer, start, end))
            .collect::<Vec<_>>();
        let proof_signers = signers.iter().map(IrysSigner::address).collect::<Vec<_>>();
        let proof_indices = (0..proofs.len()).collect::<Vec<_>>();
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: vec![ProofCopy { proof_indices }],
        };

        assert_eq!(
            check_copy_rules(
                &tx,
                &proof_signers,
                &slot_ranges(),
                &[BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
                &CopyRequirement {
                    required_copies: 1,
                    required_assigned_copies: 0,
                    max_proofs_per_unassigned_copy: 8,
                },
            )
            .unwrap_err(),
            expected
        );
    }

    #[test]
    fn redundant_neighbour_strict_inequality_is_accepted() {
        let signers: Vec<_> = (0..3).map(|_| signer()).collect();
        let proofs = vec![
            signed_proof(&signers[0], 0, 4),
            signed_proof(&signers[1], 2, 6),
            signed_proof(&signers[2], 5, 10),
        ];
        let proof_signers = signers.iter().map(IrysSigner::address).collect::<Vec<_>>();
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1, 2]]),
        };

        check_copy_rules(
            &tx,
            &proof_signers,
            &slot_ranges(),
            &[BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
            &CopyRequirement {
                required_copies: 1,
                required_assigned_copies: 0,
                max_proofs_per_unassigned_copy: 3,
            },
        )
        .unwrap();
    }

    #[rstest]
    #[case(1, 10, CopyRuleError::ChainDoesNotStartAtZero { copy_index: 0 })]
    #[case(
        0,
        9,
        CopyRuleError::ChainDoesNotReachEnd { copy_index: 0, chunk_count: 10 }
    )]
    fn unassigned_chain_must_start_at_zero_and_reach_the_end(
        #[case] chunk_start: u32,
        #[case] chunk_end: u32,
        #[case] expected: CopyRuleError,
    ) {
        let proof_signer = signer();
        let proofs = vec![signed_proof(&proof_signer, chunk_start, chunk_end)];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0]]),
        };

        assert_eq!(
            check_copy_rules(
                &tx,
                &[proof_signer.address()],
                &slot_ranges(),
                &[BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
                &CopyRequirement {
                    required_copies: 1,
                    required_assigned_copies: 0,
                    max_proofs_per_unassigned_copy: 1,
                },
            )
            .unwrap_err(),
            expected
        );
    }

    #[test]
    fn adjacent_unassigned_fragments_are_accepted() {
        let signers: Vec<_> = (0..2).map(|_| signer()).collect();
        let proofs = vec![
            signed_proof(&signers[0], 0, 4),
            signed_proof(&signers[1], 4, 10),
        ];
        let proof_signers = signers.iter().map(IrysSigner::address).collect::<Vec<_>>();
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1]]),
        };

        check_copy_rules(
            &tx,
            &proof_signers,
            &slot_ranges(),
            &[BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
            &CopyRequirement {
                required_copies: 1,
                required_assigned_copies: 0,
                max_proofs_per_unassigned_copy: 2,
            },
        )
        .unwrap();
    }

    #[test]
    fn exactly_max_proofs_per_unassigned_copy_is_accepted_one_more_is_rejected() {
        let signers: Vec<_> = (0..5).map(|_| signer()).collect();
        let accepted_proofs = vec![
            signed_proof(&signers[0], 0, 6),
            signed_proof(&signers[1], 4, 10),
        ];
        let accepted_signers = signers[..2]
            .iter()
            .map(IrysSigner::address)
            .collect::<Vec<_>>();
        let accepted_tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &accepted_proofs,
            copies: copies(&[&[0, 1]]),
        };
        let requirement = CopyRequirement {
            required_copies: 1,
            required_assigned_copies: 0,
            max_proofs_per_unassigned_copy: 2,
        };

        check_copy_rules(
            &accepted_tx,
            &accepted_signers,
            &slot_ranges(),
            &[BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
            &requirement,
        )
        .unwrap();

        let rejected_proofs = vec![
            signed_proof(&signers[2], 0, 4),
            signed_proof(&signers[3], 3, 7),
            signed_proof(&signers[4], 6, 10),
        ];
        let rejected_signers = signers[2..]
            .iter()
            .map(IrysSigner::address)
            .collect::<Vec<_>>();
        let rejected_tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &rejected_proofs,
            copies: copies(&[&[0, 1, 2]]),
        };

        assert!(matches!(
            check_copy_rules(
                &rejected_tx,
                &rejected_signers,
                &slot_ranges(),
                &[BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
                &requirement,
            ),
            Err(CopyRuleError::TooManyProofsInUnassignedCopy { .. })
        ));
    }

    #[test]
    fn wrong_copy_count_is_rejected() {
        let proof_signer = signer();
        let proofs = vec![signed_proof(&proof_signer, 0, 10)];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0]]),
        };

        assert!(matches!(
            check_copy_rules(
                &tx,
                &[proof_signer.address()],
                &slot_ranges(),
                &[BTreeSet::new(), BTreeSet::new(), BTreeSet::new()],
                &CopyRequirement {
                    required_copies: 2,
                    required_assigned_copies: 0,
                    max_proofs_per_unassigned_copy: 8,
                },
            ),
            Err(CopyRuleError::WrongCopyCount { .. })
        ));
    }

    #[test]
    fn rewards_sum_to_the_pool_exactly() {
        let proofs = vec![
            proof(data_tree_root(1), 100, 0, 4),
            proof(data_tree_root(1), 100, 3, 10),
            proof(data_tree_root(1), 100, 0, 10),
        ];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1], &[2]]),
        };
        let pool = U256::from(101);
        let rewards = copy_rewards(&tx, 100, CHUNK_SIZE, pool).unwrap();

        assert_eq!(
            rewards
                .iter()
                .fold(U256::from(0), |sum, (_, amount)| sum + *amount),
            pool
        );
        assert_eq!(rewards.len(), proofs.len());
    }

    #[test]
    fn whole_tx_copies_give_the_equal_split() {
        let proofs = vec![
            proof(data_tree_root(1), 100, 0, 10),
            proof(data_tree_root(1), 100, 0, 10),
        ];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0], &[1]]),
        };

        assert_eq!(
            copy_rewards(&tx, 100, CHUNK_SIZE, U256::from(101)).unwrap(),
            vec![(0, U256::from(51)), (1, U256::from(50))]
        );
    }

    #[test]
    fn short_last_chunk_earns_fewer_bytes() {
        let proofs = vec![
            proof(data_tree_root(1), 25, 0, 2),
            proof(data_tree_root(1), 25, 2, 3),
        ];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1]]),
        };

        assert_eq!(
            copy_rewards(&tx, 25, CHUNK_SIZE, U256::from(100)).unwrap(),
            vec![(0, U256::from(80)), (1, U256::from(20))]
        );
    }

    #[test]
    fn splitting_one_copy_does_not_change_other_copies_rewards() {
        let whole_proofs = vec![
            proof(data_tree_root(1), 10, 0, 10),
            proof(data_tree_root(1), 10, 0, 10),
        ];
        let whole_tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &whole_proofs,
            copies: copies(&[&[0], &[1]]),
        };
        let split_proofs = vec![
            proof(data_tree_root(1), 10, 0, 10),
            proof(data_tree_root(1), 10, 0, 3),
            proof(data_tree_root(1), 10, 3, 10),
        ];
        let split_tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &split_proofs,
            copies: copies(&[&[0], &[1, 2]]),
        };

        let whole_rewards = copy_rewards(&whole_tx, 10, 1, U256::from(10)).unwrap();
        let split_rewards = copy_rewards(&split_tx, 10, 1, U256::from(10)).unwrap();
        assert_eq!(whole_rewards, vec![(0, U256::from(5)), (1, U256::from(5))]);
        assert_eq!(
            split_rewards,
            vec![(0, U256::from(5)), (1, U256::from(2)), (2, U256::from(3))]
        );
    }

    #[test]
    fn remainder_goes_to_the_first_proof_of_the_first_copy() {
        let proofs = vec![
            proof(data_tree_root(1), 30, 0, 1),
            proof(data_tree_root(1), 30, 1, 3),
            proof(data_tree_root(1), 30, 0, 3),
        ];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0, 1], &[2]]),
        };

        assert_eq!(
            copy_rewards(&tx, 30, CHUNK_SIZE, U256::from(10)).unwrap(),
            vec![(0, U256::from(2)), (1, U256::from(3)), (2, U256::from(5))]
        );
    }

    #[test]
    fn reward_multiplication_overflow_is_an_error() {
        let proofs = vec![proof(data_tree_root(1), 20, 0, 2)];
        let tx = TxProofCopies {
            tx_id: H256::repeat_byte(1),
            proofs: &proofs,
            copies: copies(&[&[0]]),
        };

        assert!(copy_rewards(&tx, 20, CHUNK_SIZE, U256::MAX).is_err());
    }
}
