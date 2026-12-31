use std::cmp::Reverse;

use irys_data_tree::Geometry;
use thiserror::Error;

/// A contiguous range of transaction chunks falling inside one Submit slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlotRange {
    pub slot_index: u64,
    pub chunk_start: u32,
    pub chunk_end: u32,
}

/// Proof header fields read by coverage grouping, ordering, and crediting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProofMeta<Id = [u8; 32]> {
    pub tx_id: Id,
    pub data_root: Id,
    pub data_size: u64,
    pub chunk_start: u32,
    pub chunk_end: u32,
}

/// Transaction identity and byte length expected for one proof group.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxSpec<Id = [u8; 32]> {
    pub tx_id: Id,
    pub data_root: Id,
    pub data_size: u64,
}

/// Half-open index span into a proof slice for one promoted transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProofGroupSpan {
    pub tx_index: usize,
    pub start: usize,
    pub end: usize,
}

/// Required total proof depth and per-slot assignee depth for one transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageRequirement {
    pub required_count: usize,
    pub required_assignee_counts: Vec<usize>,
}

/// Validation failure returned by partial ingress-proof coverage rules.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoverageRuleError<Id = [u8; 32], S = [u8; 20]>
where
    Id: std::fmt::Debug,
    S: std::fmt::Debug,
{
    #[error("chunk size must be nonzero")]
    InvalidChunkSize,
    #[error("transaction {tx_id:?} has more chunks than ingress proof ranges can encode")]
    ChunkCountTooLarge { tx_id: Id },
    #[error("proof {proof_index} is for another data commitment")]
    ProofForAnotherCommitment { proof_index: usize },
    #[error("proof {proof_index} names another transaction")]
    ProofForAnotherTransaction { proof_index: usize },
    #[error("transaction {tx_id:?} has invalid data size {data_size}")]
    InvalidDataSize { tx_id: Id, data_size: u64 },
    #[error("proof {proof_index} has an invalid chunk range")]
    InvalidProofRange { proof_index: usize },
    #[error("transaction {tx_id:?}'s data commitment has no proof group")]
    MissingGroup { tx_id: Id },
    #[error("{count} extra proofs or proof groups follow the last transaction's group")]
    ProofsAfterLastGroup { count: usize },
    #[error("proof group {group_index} has {actual} proofs, above the limit {limit}")]
    GroupTooLarge {
        group_index: usize,
        actual: usize,
        limit: usize,
    },
    #[error("proof {proof_index} in group {group_index} is not canonically sorted")]
    ProofsNotSorted {
        group_index: usize,
        proof_index: usize,
    },
    #[error("proofs {first_proof_index} and {second_proof_index} overlap for one signer")]
    OverlappingProofsForSigner {
        first_proof_index: usize,
        second_proof_index: usize,
    },
    #[error(
        "proof group {group_index} has {count} proofs from signer {signer:?}, above the limit {limit}"
    )]
    TooManyProofsForSigner {
        group_index: usize,
        signer: S,
        count: usize,
        limit: usize,
    },
    #[error("expected {expected} proof signers but found {actual}")]
    SignerCountMismatch { expected: usize, actual: usize },
    #[error("expected {expected} slot-assignee entries but found {actual}")]
    SlotAssigneeCountMismatch { expected: usize, actual: usize },
    #[error("slot {slot_index} has {found} eligible assignee proofs but requires {required}")]
    AssigneeRuleNotMet {
        slot_index: u64,
        found: usize,
        required: usize,
    },
    #[error("chunk {chunk_index} has {found} covering proofs but requires {required}")]
    ChunkUnderCovered {
        chunk_index: u32,
        found: usize,
        required: usize,
    },
    #[error("proof {proof_index} in group {group_index} receives no credit")]
    IdleProof {
        group_index: usize,
        proof_index: usize,
    },
    #[error("credited byte arithmetic overflowed")]
    CreditOverflow,
}

/// Split a Submit placement `[submit_start_offset, submit_start_offset + chunk_count)`
/// into per-slot contiguous chunk ranges.
pub fn touched_slot_ranges(
    submit_start_offset: u64,
    chunk_count: u32,
    partition_chunks: u64,
) -> impl Iterator<Item = SlotRange> {
    // Only unit partitions can reach the end of the slot index space
    // within a u32 chunk count. Reject the whole placement before yielding.
    let overflow = partition_chunks == 1
        && submit_start_offset
            .checked_add(u64::from(chunk_count.saturating_sub(1)))
            .is_none();
    let mut slot_index = submit_start_offset.checked_div(partition_chunks);
    let mut available = partition_chunks
        - submit_start_offset
            .checked_rem(partition_chunks)
            .unwrap_or(0);
    let mut start = 0_u32;
    std::iter::from_fn(move || {
        if overflow || start == chunk_count {
            return None;
        }
        let index = slot_index?;
        let end = start
            .saturating_add(u32::try_from(available).unwrap_or(u32::MAX))
            .min(chunk_count);
        let range = SlotRange {
            slot_index: index,
            chunk_start: start,
            chunk_end: end,
        };
        slot_index = index.checked_add(1);
        available = partition_chunks;
        start = end;
        Some(range)
    })
}

/// Clamp the configured assignee requirement to each slot's assignee count and
/// to `required_total`.
pub fn required_coverage(
    required_total: usize,
    configured_assignees: usize,
    assignee_counts: &[usize],
) -> CoverageRequirement {
    CoverageRequirement {
        required_count: required_total,
        required_assignee_counts: assignee_counts
            .iter()
            .map(|&count| configured_assignees.min(count).min(required_total))
            .collect(),
    }
}

/// Partition a block's flat proof slice into one contiguous group per
/// transaction, validating commitment binding, chunk bounds, and group size.
pub fn split_into_groups<Id: Copy + Eq + std::fmt::Debug, S: std::fmt::Debug>(
    proofs: &[ProofMeta<Id>],
    txs: &[TxSpec<Id>],
    geometry: &Geometry,
    max_proofs_per_tx: usize,
) -> Result<Vec<ProofGroupSpan>, CoverageRuleError<Id, S>> {
    let mut proof_cursor = 0_usize;
    let mut groups = Vec::with_capacity(txs.len());
    for (group_index, tx) in txs.iter().enumerate() {
        let chunk_count =
            geometry
                .chunk_count(tx.data_size)
                .map_err(|_| CoverageRuleError::InvalidDataSize {
                    tx_id: tx.tx_id,
                    data_size: tx.data_size,
                })?;
        let Some(first_proof) = proofs.get(proof_cursor) else {
            return Err(CoverageRuleError::MissingGroup { tx_id: tx.tx_id });
        };
        if first_proof.tx_id != tx.tx_id {
            return Err(CoverageRuleError::ProofForAnotherTransaction {
                proof_index: proof_cursor,
            });
        }
        if first_proof.data_root != tx.data_root || first_proof.data_size != tx.data_size {
            return Err(CoverageRuleError::ProofForAnotherCommitment {
                proof_index: proof_cursor,
            });
        }

        let group_start = proof_cursor;
        while let Some(proof) = proofs.get(proof_cursor) {
            if proof.tx_id != tx.tx_id {
                break;
            }
            if proof.data_root != tx.data_root || proof.data_size != tx.data_size {
                return Err(CoverageRuleError::ProofForAnotherCommitment {
                    proof_index: proof_cursor,
                });
            }
            if proof.chunk_start >= proof.chunk_end || proof.chunk_end > chunk_count {
                return Err(CoverageRuleError::InvalidProofRange {
                    proof_index: proof_cursor,
                });
            }
            proof_cursor += 1;
        }
        let actual = proof_cursor - group_start;
        if actual > max_proofs_per_tx {
            return Err(CoverageRuleError::GroupTooLarge {
                group_index,
                actual,
                limit: max_proofs_per_tx,
            });
        }
        groups.push(ProofGroupSpan {
            tx_index: group_index,
            start: group_start,
            end: proof_cursor,
        });
    }

    if proof_cursor != proofs.len() {
        return Err(CoverageRuleError::ProofsAfterLastGroup {
            count: proofs.len() - proof_cursor,
        });
    }
    Ok(groups)
}

/// Verify canonical `(chunk_start, signer)` ordering, per-signer proof count,
/// and disjointness of ranges signed by the same address.
pub fn check_group_order<Id: std::fmt::Debug, S: Copy + Ord + std::fmt::Debug>(
    group_index: usize,
    proofs: &[ProofMeta<Id>],
    signers: &[S],
    max_proofs_per_signer: usize,
) -> Result<(), CoverageRuleError<Id, S>> {
    if signers.len() != proofs.len() {
        return Err(CoverageRuleError::SignerCountMismatch {
            expected: proofs.len(),
            actual: signers.len(),
        });
    }

    for proof_index in 1..proofs.len() {
        let previous = (&proofs[proof_index - 1], signers[proof_index - 1]);
        let current = (&proofs[proof_index], signers[proof_index]);
        if (current.0.chunk_start, current.1) <= (previous.0.chunk_start, previous.1) {
            return Err(CoverageRuleError::ProofsNotSorted {
                group_index,
                proof_index,
            });
        }
    }

    let mut entries = Vec::with_capacity(proofs.len());
    for (proof_index, (proof, &signer)) in proofs.iter().zip(signers).enumerate() {
        entries.push((signer, proof.chunk_start, proof.chunk_end, proof_index));
    }
    entries.sort_unstable();

    let mut run_start = 0_usize;
    while run_start < entries.len() {
        let signer = entries[run_start].0;
        let mut run_end = run_start + 1;
        while run_end < entries.len() && entries[run_end].0 == signer {
            run_end += 1;
        }
        let count = run_end - run_start;
        if count > max_proofs_per_signer {
            return Err(CoverageRuleError::TooManyProofsForSigner {
                group_index,
                signer,
                count,
                limit: max_proofs_per_signer,
            });
        }
        for i in (run_start + 1)..run_end {
            if entries[i].1 < entries[i - 1].2 {
                return Err(CoverageRuleError::OverlappingProofsForSigner {
                    first_proof_index: entries[i - 1].3,
                    second_proof_index: entries[i].3,
                });
            }
        }
        run_start = run_end;
    }

    Ok(())
}

/// Partition `[0, chunk_count)` into maximal elementary half-open intervals
/// induced by proof and slot endpoints.
pub fn coverage_segments<Id>(
    chunk_count: u32,
    proofs: &[ProofMeta<Id>],
    slot_ranges: &[SlotRange],
) -> impl Iterator<Item = (u32, u32)> {
    let mut boundaries = Vec::with_capacity(2 * (proofs.len() + slot_ranges.len()));
    for proof in proofs {
        boundaries.push(proof.chunk_start);
        boundaries.push(proof.chunk_end);
    }
    for slot in slot_ranges {
        boundaries.push(slot.chunk_start);
        boundaries.push(slot.chunk_end);
    }
    boundaries.sort_unstable();

    let mut start = 0;
    boundaries
        .into_iter()
        .chain(std::iter::once(chunk_count))
        .filter_map(move |end| {
            if end <= start || end > chunk_count {
                return None;
            }
            let segment = (start, end);
            start = end;
            Some(segment)
        })
}

/// Assign credited byte counts to each proof in a transaction's group using
/// caller-supplied `credit_keys` (`SHA-256(signer || tx_id)`).
pub fn credit_tx<Id: Copy + std::fmt::Debug, S: Copy + Eq + std::fmt::Debug, K: Copy + Ord>(
    tx_id: Id,
    data_size: u64,
    chunk_size: u64,
    proofs: &[ProofMeta<Id>],
    signers: &[S],
    credit_keys: &[K],
    slot_ranges: &[SlotRange],
    slot_assignees: &[&[S]],
    requirement: &CoverageRequirement,
) -> Result<Vec<u64>, CoverageRuleError<Id, S>> {
    if chunk_size == 0 {
        return Err(CoverageRuleError::InvalidChunkSize);
    }
    if signers.len() != proofs.len() {
        return Err(CoverageRuleError::SignerCountMismatch {
            expected: proofs.len(),
            actual: signers.len(),
        });
    }
    if credit_keys.len() != proofs.len() {
        return Err(CoverageRuleError::SignerCountMismatch {
            expected: proofs.len(),
            actual: credit_keys.len(),
        });
    }
    if requirement.required_assignee_counts.len() != slot_ranges.len() {
        return Err(CoverageRuleError::SlotAssigneeCountMismatch {
            expected: slot_ranges.len(),
            actual: requirement.required_assignee_counts.len(),
        });
    }
    if slot_assignees.len() != slot_ranges.len() {
        return Err(CoverageRuleError::SlotAssigneeCountMismatch {
            expected: slot_ranges.len(),
            actual: slot_assignees.len(),
        });
    }
    for (proof_index, proof) in proofs.iter().enumerate() {
        if proof.chunk_start >= proof.chunk_end {
            return Err(CoverageRuleError::InvalidProofRange { proof_index });
        }
    }

    let chunk_count = u32::try_from(data_size.div_ceil(chunk_size))
        .map_err(|_| CoverageRuleError::ChunkCountTooLarge { tx_id })?;
    let mut credit_order = (0..proofs.len()).collect::<Vec<_>>();
    credit_order.sort_unstable_by_key(|&proof_index| {
        let proof = &proofs[proof_index];
        (
            Reverse(proof.chunk_end - proof.chunk_start),
            credit_keys[proof_index],
            proof_index,
        )
    });
    let mut eligible_by_slot = Vec::with_capacity(slot_ranges.len());
    for (slot_offset, (slot_range, assignees)) in slot_ranges.iter().zip(slot_assignees).enumerate()
    {
        let mut eligible = Vec::with_capacity(proofs.len());
        for &proof_index in &credit_order {
            let proof = &proofs[proof_index];
            if assignees.contains(&signers[proof_index])
                && proof.chunk_start <= slot_range.chunk_start
                && proof.chunk_end >= slot_range.chunk_end
            {
                eligible.push(proof_index);
            }
        }
        let required = requirement.required_assignee_counts[slot_offset];
        if eligible.len() < required {
            return Err(CoverageRuleError::AssigneeRuleNotMet {
                slot_index: slot_range.slot_index,
                found: eligible.len(),
                required,
            });
        }
        eligible_by_slot.push(eligible);
    }

    let mut credited_bytes = vec![0_u64; proofs.len()];
    let mut is_selected = vec![false; proofs.len()];
    let mut next_slot_offset = 0_usize;
    coverage_segments(chunk_count, proofs, slot_ranges).try_for_each(
        |(chunk_start, chunk_end)| {
            let mut covering_count = 0_usize;
            for proof in proofs {
                if proof.chunk_start <= chunk_start && proof.chunk_end >= chunk_end {
                    covering_count += 1;
                }
            }
            if covering_count < requirement.required_count {
                return Err(CoverageRuleError::ChunkUnderCovered {
                    chunk_index: chunk_start,
                    found: covering_count,
                    required: requirement.required_count,
                });
            }

            while slot_ranges
                .get(next_slot_offset)
                .is_some_and(|slot_range| slot_range.chunk_end <= chunk_start)
            {
                next_slot_offset += 1;
            }
            let slot_offset = slot_ranges.get(next_slot_offset).and_then(|slot_range| {
                (slot_range.chunk_start <= chunk_start && slot_range.chunk_end >= chunk_end)
                    .then_some(next_slot_offset)
            });
            is_selected.fill(false);
            let mut selected_count = 0_usize;
            if let Some(slot_offset) = slot_offset {
                let take_count = requirement.required_assignee_counts[slot_offset];
                for &proof_index in &eligible_by_slot[slot_offset][..take_count] {
                    if !is_selected[proof_index] {
                        is_selected[proof_index] = true;
                        selected_count += 1;
                    }
                }
            }

            for &proof_index in &credit_order {
                if selected_count == requirement.required_count {
                    break;
                }
                let proof = &proofs[proof_index];
                if !is_selected[proof_index]
                    && proof.chunk_start <= chunk_start
                    && proof.chunk_end >= chunk_end
                {
                    is_selected[proof_index] = true;
                    selected_count += 1;
                }
            }

            let start_byte = u64::from(chunk_start)
                .checked_mul(chunk_size)
                .ok_or(CoverageRuleError::CreditOverflow)?;
            let end_byte = u64::from(chunk_end)
                .checked_mul(chunk_size)
                .ok_or(CoverageRuleError::CreditOverflow)?
                .min(data_size);
            let segment_bytes = end_byte
                .checked_sub(start_byte)
                .ok_or(CoverageRuleError::CreditOverflow)?;
            for (proof_index, &chosen) in is_selected.iter().enumerate() {
                if chosen {
                    credited_bytes[proof_index] = credited_bytes[proof_index]
                        .checked_add(segment_bytes)
                        .ok_or(CoverageRuleError::CreditOverflow)?;
                }
            }
            Ok(())
        },
    )?;

    Ok(credited_bytes)
}

/// Reject any proof in a group that received zero credited bytes.
pub fn check_no_idle_proofs<Id: std::fmt::Debug, S: std::fmt::Debug>(
    group_index: usize,
    credited_bytes: &[u64],
) -> Result<(), CoverageRuleError<Id, S>> {
    for (proof_index, &credited) in credited_bytes.iter().enumerate() {
        if credited == 0 {
            return Err(CoverageRuleError::IdleProof {
                group_index,
                proof_index,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overflow_discards_the_entire_placement() {
        assert_eq!(touched_slot_ranges(u64::MAX, 2, 1).next(), None);
        assert_eq!(
            touched_slot_ranges(u64::MAX, u32::MAX, u64::MAX).collect::<Vec<_>>(),
            [SlotRange {
                slot_index: 1,
                chunk_start: 0,
                chunk_end: u32::MAX
            }]
        );
    }

    #[test]
    fn reversed_proof_is_rejected_before_computing_credit_order() {
        let proof = ProofMeta {
            tx_id: 0,
            data_root: 0,
            data_size: 32,
            chunk_start: 1,
            chunk_end: 0,
        };
        assert_eq!(
            credit_tx(
                0,
                32,
                32,
                &[proof],
                &[0],
                &[0],
                &[],
                &[],
                &required_coverage(1, 0, &[])
            ),
            Err(CoverageRuleError::InvalidProofRange { proof_index: 0 }),
        );
    }
}
