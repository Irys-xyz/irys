use crate::anchor_validation::validate_ingress_proof_anchor_for_inclusion;
use crate::chunk_ingress_service::ChunkIngressServiceInner;
use crate::ingress_proof_coverage::{
    CoverageRequirement, IngressProofGroup, SlotRange, check_group_order, check_no_idle_proofs,
    credit_tx, ingress_proof_credit_order_key,
};
use irys_database::DatabaseProvider;
use irys_database::tables::CompactCachedIngressProof;
use irys_domain::BlockTreeReadGuard;
use irys_reth_node_bridge::IrysRethNodeAdapter;
use irys_types::ingress::CachedIngressProof;
use irys_types::{Config, H256, IngressProof, IrysAddress, IrysTransactionCommon, U256};
use reth::rpc::types::BlockId;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use tracing::{debug, warn};

pub(crate) async fn fetch_balances_for_transactions<T: IrysTransactionCommon>(
    reth_adapter: &IrysRethNodeAdapter,
    block_id: Option<BlockId>,
    txs: &[T],
) -> eyre::Result<HashMap<IrysAddress, U256>> {
    let signers: Vec<IrysAddress> = txs
        .iter()
        .map(irys_types::IrysTransactionCommon::signer)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    reth_adapter.get_balances_irys(&signers, block_id).await
}

// Helper function that verifies transaction funding and tracks cumulative fees
// Returns true if the transaction can be funded based on current account balance
// and previously included transactions in this block
pub(crate) fn check_funding<T: IrysTransactionCommon>(
    tx: &T,
    balances: &HashMap<IrysAddress, U256>,
    unfunded_address: &mut HashSet<IrysAddress>,
    fees_spent_per_address: &mut HashMap<IrysAddress, U256>,
) -> bool {
    let signer = tx.signer();

    // Skip transactions from addresses with previously unfunded transactions
    // This ensures we don't include any transactions (including pledges) from
    // addresses that couldn't afford their stake commitments
    if unfunded_address.contains(&signer) {
        return false;
    }

    let fee = tx.total_cost();
    let current_spent = *fees_spent_per_address.get(&signer).unwrap_or(&U256::zero());

    // Calculate total required balance including previously selected transactions

    // get balance state for the block we're building off of
    let balance = balances.get(&signer).copied().unwrap_or_else(U256::zero);

    let total_required = match current_spent.checked_add(fee) {
        Some(total) => total,
        None => {
            warn!(
                tx.signer = ?signer,
                tx.fee = ?fee,
                cumulative_spent = ?current_spent,
                "Cumulative fee overflow for signer — skipping transaction"
            );
            unfunded_address.insert(signer);
            return false;
        }
    };

    let has_funds = balance >= total_required;

    // Track fees for this address regardless of whether this specific transaction is included
    fees_spent_per_address
        .entry(signer)
        .and_modify(|val| *val = val.checked_add(fee).unwrap_or(U256::MAX))
        .or_insert(fee);

    // If transaction cannot be funded, mark the entire address as unfunded
    // Since stakes are processed before pledges, this prevents inclusion of
    // pledge commitments when their associated stake commitment is unfunded
    if !has_funds {
        debug!(
        tx.signer = ?signer,
        account.balance = ?balance,
        "Transaction funding check failed"
        );
        unfunded_address.insert(signer);
        return false;
    }

    has_funds
}

/// Lowest anchor height that may be included in a block at `next_block_height`.
pub(crate) fn min_ingress_proof_anchor_height(next_block_height: u64, config: &Config) -> u64 {
    next_block_height
        .saturating_sub(config.consensus.mempool.ingress_proof_anchor_expiry_depth as u64)
}

pub(super) fn same_chain_ingress_proofs(
    proofs: impl IntoIterator<Item = CompactCachedIngressProof>,
    chain_id: u64,
) -> Vec<CompactCachedIngressProof> {
    proofs
        .into_iter()
        .filter(|cached| cached.proof.chain_id == chain_id)
        .collect()
}

/// Proofs whose anchor has not expired.
///
/// A database error inside the expiry check counts as not expired. That is what
/// the promotion selector does.
pub(crate) fn unexpired_ingress_proofs(
    proofs: impl IntoIterator<Item = CompactCachedIngressProof>,
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    config: &Config,
) -> Vec<CachedIngressProof> {
    proofs
        .into_iter()
        .filter(|cached| {
            !ChunkIngressServiceInner::is_ingress_proof_expired_static(
                block_tree,
                db,
                config,
                &cached.proof,
            )
            .expired_or_invalid
        })
        .map(|cached| cached.0)
        .collect()
}

/// Keep the first proof for each stored signer. Later duplicates are counted
/// and dropped. Order of the kept proofs is the input order.
pub(crate) fn dedup_ingress_proofs_by_signer(
    proofs: Vec<CachedIngressProof>,
) -> (Vec<CachedIngressProof>, usize) {
    keep_first_per_address(proofs, |proof| proof.address)
}

/// Proofs whose anchor is valid for inclusion. A database error is returned.
/// An unknown or too-old anchor is omitted.
pub(crate) fn anchor_valid_ingress_proofs(
    proofs: Vec<CachedIngressProof>,
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    min_anchor_height: u64,
) -> eyre::Result<Vec<CachedIngressProof>> {
    let mut kept = Vec::with_capacity(proofs.len());
    for cached in proofs {
        let valid = validate_ingress_proof_anchor_for_inclusion(
            block_tree,
            db,
            min_anchor_height,
            &cached.proof,
        )?;
        if valid {
            kept.push(cached);
        }
    }
    Ok(kept)
}

/// Keep the first item for each address, in input order. Returns the kept
/// items and how many later duplicates were dropped.
pub(crate) fn keep_first_per_address<T>(
    items: Vec<T>,
    address: impl Fn(&T) -> IrysAddress,
) -> (Vec<T>, usize) {
    let before = items.len();
    let mut seen = HashSet::new();
    let kept = items
        .into_iter()
        .filter(|item| seen.insert(address(item)))
        .collect::<Vec<_>>();
    let dropped = before - kept.len();
    (kept, dropped)
}

#[derive(Debug, Clone)]
pub(crate) struct CoverageTx {
    pub tx_id: H256,
    pub data_size: u64,
    pub slot_ranges: Vec<SlotRange>,
    pub slot_assignees: Vec<BTreeSet<IrysAddress>>,
    pub requirement: CoverageRequirement,
}

fn ranges_overlap(first: &IngressProof, second: &IngressProof) -> bool {
    first.chunk_start < second.chunk_end && second.chunk_start < first.chunk_end
}

fn candidate_available(
    candidate_index: usize,
    candidates: &[(IngressProof, IrysAddress)],
    selected: &[bool],
) -> bool {
    if selected[candidate_index] {
        return true;
    }
    let (candidate, signer) = &candidates[candidate_index];
    !selected
        .iter()
        .enumerate()
        .any(|(selected_index, &is_selected)| {
            is_selected
                && candidates[selected_index].1 == *signer
                && ranges_overlap(candidate, &candidates[selected_index].0)
        })
}

fn candidate_valid_for_tx(proof: &IngressProof, tx: &CoverageTx, chunk_count: u32) -> bool {
    proof.data_size == tx.data_size
        && proof.chunk_start < proof.chunk_end
        && proof.chunk_end <= chunk_count
}

fn selected_group(
    candidates: &[(IngressProof, IrysAddress)],
    selected: &[bool],
) -> (Vec<usize>, Vec<IngressProof>, Vec<IrysAddress>) {
    let mut indices = selected
        .iter()
        .enumerate()
        .filter_map(|(index, &is_selected)| is_selected.then_some(index))
        .collect::<Vec<_>>();
    indices.sort_unstable_by_key(|&index| {
        (
            candidates[index].0.chunk_start,
            candidates[index].1,
            candidates[index].0.chunk_end,
        )
    });
    let proofs = indices
        .iter()
        .map(|&index| candidates[index].0.clone())
        .collect();
    let signers = indices.iter().map(|&index| candidates[index].1).collect();
    (indices, proofs, signers)
}

fn group_for<'a>(proofs: &'a [IngressProof], tx_indices: &[usize]) -> IngressProofGroup<'a> {
    let first = proofs
        .first()
        .expect("a selected coverage group has at least one proof");
    IngressProofGroup {
        data_tree_root: first.data_tree_root,
        data_size: first.data_size,
        proofs,
        tx_indices: tx_indices.to_vec(),
    }
}

/// Selects one validator-acceptable proof group for a data commitment.
///
/// Transactions retain their input priority. A transaction that cannot meet
/// its assignee or coverage requirement is removed, then selection restarts so
/// its partial choices cannot affect another transaction.
pub(crate) fn select_coverage(
    candidates: &[(IngressProof, IrysAddress)],
    txs: &[CoverageTx],
    chunk_size: u64,
    max_proofs_per_commitment: usize,
    max_proofs_per_signer: usize,
) -> Option<(Vec<IngressProof>, Vec<usize>)> {
    if max_proofs_per_commitment == 0 {
        return None;
    }

    let selection =
        select_coverage_without_group_cap(candidates, txs, chunk_size, max_proofs_per_signer)?;
    if selection.0.len() <= max_proofs_per_commitment {
        return Some(selection);
    }

    let mut greedy_tx_indices = Vec::new();
    let mut greedy_proofs = None;
    for tx_index in 0..txs.len() {
        let mut proposed_indices = greedy_tx_indices.clone();
        proposed_indices.push(tx_index);
        let proposed_txs = proposed_indices
            .iter()
            .map(|&index| txs[index].clone())
            .collect::<Vec<_>>();
        let Some((proposed_proofs, local_tx_indices)) = select_coverage_without_group_cap(
            candidates,
            &proposed_txs,
            chunk_size,
            max_proofs_per_signer,
        ) else {
            continue;
        };
        if !local_tx_indices.iter().copied().eq(0..proposed_txs.len())
            || proposed_proofs.len() > max_proofs_per_commitment
        {
            continue;
        }
        greedy_tx_indices = proposed_indices;
        greedy_proofs = Some(proposed_proofs);
    }
    greedy_proofs.map(|proofs| (proofs, greedy_tx_indices))
}

fn select_coverage_without_group_cap(
    candidates: &[(IngressProof, IrysAddress)],
    txs: &[CoverageTx],
    chunk_size: u64,
    max_proofs_per_signer: usize,
) -> Option<(Vec<IngressProof>, Vec<usize>)> {
    if chunk_size == 0 || max_proofs_per_signer == 0 || candidates.is_empty() {
        return None;
    }

    let mut candidate_order = (0..candidates.len()).collect::<Vec<_>>();
    candidate_order.sort_unstable_by_key(|&index| {
        let (proof, signer) = &candidates[index];
        (*signer, proof.chunk_start, proof.chunk_end, proof.id())
    });
    candidate_order.dedup_by_key(|&mut index| {
        let (proof, signer) = &candidates[index];
        (*signer, proof.chunk_start, proof.chunk_end)
    });
    let mut proof_count_by_signer = BTreeMap::<IrysAddress, usize>::new();
    candidate_order.retain(|&index| {
        let count = proof_count_by_signer
            .entry(candidates[index].1)
            .or_default();
        if *count == max_proofs_per_signer {
            false
        } else {
            *count += 1;
            true
        }
    });

    let mut active_tx_indices = (0..txs.len()).collect::<Vec<_>>();
    loop {
        if active_tx_indices.is_empty() {
            return None;
        }

        let mut selected = vec![false; candidates.len()];
        let mut failed_tx_indices = Vec::new();

        for &tx_index in &active_tx_indices {
            let tx = &txs[tx_index];
            let Ok(chunk_count) = u32::try_from(tx.data_size.div_ceil(chunk_size)) else {
                failed_tx_indices.push(tx_index);
                continue;
            };
            if chunk_count == 0
                || tx.requirement.required_count == 0
                || tx.slot_ranges.len() != tx.slot_assignees.len()
                || tx.slot_ranges.len() != tx.requirement.required_assignee_counts.len()
                || tx
                    .requirement
                    .required_assignee_counts
                    .iter()
                    .any(|&required| required > tx.requirement.required_count)
            {
                failed_tx_indices.push(tx_index);
                continue;
            }

            let mut tx_selected = selected.clone();
            let mut failed = false;
            for (slot_offset, (slot_range, assignees)) in
                tx.slot_ranges.iter().zip(&tx.slot_assignees).enumerate()
            {
                let required = tx.requirement.required_assignee_counts[slot_offset];
                while candidate_order
                    .iter()
                    .copied()
                    .filter(|&candidate_index| {
                        let (proof, signer) = &candidates[candidate_index];
                        tx_selected[candidate_index]
                            && assignees.contains(signer)
                            && proof.chunk_start <= slot_range.chunk_start
                            && proof.chunk_end >= slot_range.chunk_end
                    })
                    .count()
                    < required
                {
                    let next = candidate_order
                        .iter()
                        .copied()
                        .filter(|&candidate_index| {
                            let (proof, signer) = &candidates[candidate_index];
                            !tx_selected[candidate_index]
                                && candidate_available(candidate_index, candidates, &tx_selected)
                                && candidate_valid_for_tx(proof, tx, chunk_count)
                                && assignees.contains(signer)
                                && proof.chunk_start <= slot_range.chunk_start
                                && proof.chunk_end >= slot_range.chunk_end
                        })
                        .min_by_key(|&candidate_index| {
                            let (proof, signer) = &candidates[candidate_index];
                            (
                                Reverse(proof.chunk_end - proof.chunk_start),
                                ingress_proof_credit_order_key(*signer, tx.tx_id),
                                *signer,
                                proof.chunk_start,
                                proof.chunk_end,
                                proof.id(),
                            )
                        });
                    let Some(candidate_index) = next else {
                        failed = true;
                        break;
                    };
                    tx_selected[candidate_index] = true;
                }
                if failed {
                    break;
                }
            }
            if failed {
                failed_tx_indices.push(tx_index);
            } else {
                selected = tx_selected;
            }
        }

        for &tx_index in &active_tx_indices {
            if failed_tx_indices.contains(&tx_index) {
                continue;
            }
            let tx = &txs[tx_index];
            let chunk_count = u32::try_from(tx.data_size.div_ceil(chunk_size)).ok()?;
            let mut tx_selected = selected.clone();
            let mut chunk_start = 0_u32;
            let mut failed = false;
            while chunk_start < chunk_count {
                let mut covering = candidate_order
                    .iter()
                    .copied()
                    .filter(|&candidate_index| {
                        let proof = &candidates[candidate_index].0;
                        tx_selected[candidate_index]
                            && candidate_valid_for_tx(proof, tx, chunk_count)
                            && proof.chunk_start <= chunk_start
                            && chunk_start < proof.chunk_end
                    })
                    .collect::<Vec<_>>();
                while covering.len() < tx.requirement.required_count {
                    let next = candidate_order
                        .iter()
                        .copied()
                        .filter(|&candidate_index| {
                            let proof = &candidates[candidate_index].0;
                            !tx_selected[candidate_index]
                                && candidate_available(candidate_index, candidates, &tx_selected)
                                && candidate_valid_for_tx(proof, tx, chunk_count)
                                && proof.chunk_start <= chunk_start
                                && chunk_start < proof.chunk_end
                        })
                        .min_by_key(|&candidate_index| {
                            let (proof, signer) = &candidates[candidate_index];
                            (
                                Reverse(proof.chunk_end),
                                ingress_proof_credit_order_key(*signer, tx.tx_id),
                                *signer,
                                proof.chunk_start,
                                proof.id(),
                            )
                        });
                    let Some(candidate_index) = next else {
                        failed = true;
                        break;
                    };
                    tx_selected[candidate_index] = true;
                    covering.push(candidate_index);
                }
                if failed {
                    break;
                }
                chunk_start = covering
                    .iter()
                    .map(|&candidate_index| candidates[candidate_index].0.chunk_end)
                    .min()
                    .expect("required coverage selects at least one proof");
            }
            if failed {
                failed_tx_indices.push(tx_index);
            } else {
                selected = tx_selected;
            }
        }

        if !failed_tx_indices.is_empty() {
            active_tx_indices.retain(|index| !failed_tx_indices.contains(index));
            continue;
        }

        loop {
            let (selected_indices, proofs, signers) = selected_group(candidates, &selected);
            if proofs.is_empty() {
                return None;
            }
            let group = group_for(&proofs, &active_tx_indices);
            if check_group_order(0, &group, &signers, max_proofs_per_signer).is_err() {
                return None;
            }
            let mut credited_bytes_per_tx = Vec::with_capacity(active_tx_indices.len());
            let mut credit_failed = Vec::new();
            for &tx_index in &active_tx_indices {
                let tx = &txs[tx_index];
                match credit_tx(
                    tx.tx_id,
                    tx.data_size,
                    chunk_size,
                    &group,
                    &signers,
                    &tx.slot_ranges,
                    &tx.slot_assignees,
                    &tx.requirement,
                ) {
                    Ok(credited) => credited_bytes_per_tx.push(credited),
                    Err(_) => credit_failed.push(tx_index),
                }
            }
            if !credit_failed.is_empty() {
                active_tx_indices.retain(|index| !credit_failed.contains(index));
                break;
            }

            let idle_group_indices = (0..proofs.len())
                .filter(|&proof_index| {
                    credited_bytes_per_tx
                        .iter()
                        .all(|credited| credited[proof_index] == 0)
                })
                .collect::<Vec<_>>();
            if idle_group_indices.is_empty() {
                check_no_idle_proofs(0, &credited_bytes_per_tx).ok()?;
                return Some((proofs, active_tx_indices));
            }
            for proof_index in idle_group_indices {
                selected[selected_indices[proof_index]] = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use irys_types::{DataTreeRoot, H256, IngressProof, IrysAddress, ingress::IngressProofV2};
    use proptest::prelude::*;

    use crate::ingress_proof_coverage::{
        CoverageRequirement, IngressProofGroup, check_group_order, check_no_idle_proofs, credit_tx,
        split_into_groups, touched_slot_ranges,
    };
    use crate::tx_selector::select_coverage_with_capacity;

    use super::{
        CachedIngressProof, CompactCachedIngressProof, CoverageTx, same_chain_ingress_proofs,
        select_coverage,
    };

    const CHUNK_COUNT: u32 = 10;
    const CHUNK_SIZE: u64 = 1;

    fn address(value: u8) -> IrysAddress {
        IrysAddress::from([value; 20])
    }

    fn proof(chunk_start: u32, chunk_end: u32, marker: u8) -> IngressProof {
        IngressProof::V2(IngressProofV2 {
            signature: Default::default(),
            data_tree_root: DataTreeRoot(H256::repeat_byte(1)),
            data_size: u64::from(CHUNK_COUNT) * CHUNK_SIZE,
            chunk_start,
            chunk_end,
            proof: H256::repeat_byte(marker),
            chain_id: 1,
            anchor: H256::repeat_byte(2),
        })
    }

    fn candidate(
        signer: u8,
        chunk_start: u32,
        chunk_end: u32,
        marker: u8,
    ) -> (IngressProof, IrysAddress) {
        (proof(chunk_start, chunk_end, marker), address(signer))
    }

    fn assignees(values: &[u8]) -> BTreeSet<IrysAddress> {
        values.iter().copied().map(address).collect()
    }

    fn coverage_tx(
        tx_marker: u8,
        submit_start_offset: u64,
        required_count: usize,
        required_assignee_counts: Vec<usize>,
        slot_assignees: Vec<BTreeSet<IrysAddress>>,
    ) -> CoverageTx {
        CoverageTx {
            tx_id: H256::repeat_byte(tx_marker),
            data_size: u64::from(CHUNK_COUNT) * CHUNK_SIZE,
            slot_ranges: touched_slot_ranges(submit_start_offset, CHUNK_COUNT, 10),
            slot_assignees,
            requirement: CoverageRequirement {
                required_count,
                required_assignee_counts,
            },
        }
    }

    fn selected_signers(
        selected: &[IngressProof],
        candidates: &[(IngressProof, IrysAddress)],
    ) -> Vec<IrysAddress> {
        selected
            .iter()
            .map(|selected_proof| {
                candidates
                    .iter()
                    .find(|(candidate_proof, _)| candidate_proof == selected_proof)
                    .expect("selected proof must come from the candidates")
                    .1
            })
            .collect()
    }

    fn assert_valid_selection(
        selected: &[IngressProof],
        selected_tx_indices: &[usize],
        candidates: &[(IngressProof, IrysAddress)],
        txs: &[CoverageTx],
    ) {
        let signers = selected_signers(selected, candidates);
        let emitted_txs = selected_tx_indices
            .iter()
            .map(|&tx_index| {
                let tx = &txs[tx_index];
                (tx.tx_id, DataTreeRoot(H256::repeat_byte(1)), tx.data_size)
            })
            .collect::<Vec<_>>();
        let groups = split_into_groups(selected, &emitted_txs, 80).unwrap();
        let [group] = groups.as_slice() else {
            panic!("selection must emit exactly one proof group");
        };
        check_group_order(0, group, &signers, 8).unwrap();
        let credits = selected_tx_indices
            .iter()
            .map(|&tx_index| {
                let tx = &txs[tx_index];
                credit_tx(
                    tx.tx_id,
                    tx.data_size,
                    CHUNK_SIZE,
                    group,
                    &signers,
                    &tx.slot_ranges,
                    &tx.slot_assignees,
                    &tx.requirement,
                )
                .unwrap()
            })
            .collect::<Vec<_>>();
        check_no_idle_proofs(0, &credits).unwrap();
    }

    #[test]
    fn selects_one_wide_assignee_proof_for_two_placements() {
        let candidates = vec![candidate(3, 0, 10, 1)];
        let txs = vec![
            coverage_tx(1, 25, 1, vec![1, 1], vec![assignees(&[2]), assignees(&[3])]),
            coverage_tx(2, 30, 1, vec![1], vec![assignees(&[3])]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, CHUNK_SIZE, 80, 8).unwrap();

        assert_eq!(selected, vec![proof(0, 10, 1)]);
        assert_eq!(tx_indices, vec![1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn greedy_cover_reaches_required_count() {
        let candidates = vec![
            candidate(1, 0, 10, 1),
            candidate(2, 0, 10, 2),
            candidate(3, 0, 6, 3),
            candidate(4, 5, 10, 4),
        ];
        let txs = vec![coverage_tx(1, 0, 3, vec![0], vec![BTreeSet::new()])];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, CHUNK_SIZE, 80, 8).unwrap();

        assert_eq!(selected.len(), 4);
        assert_eq!(tx_indices, vec![0]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn keeps_proofs_credited_by_different_txs() {
        let candidates = vec![
            candidate(1, 0, 10, 1),
            candidate(2, 0, 5, 2),
            candidate(3, 5, 10, 3),
        ];
        let txs = vec![
            coverage_tx(
                1,
                5,
                1,
                vec![1, 1],
                vec![assignees(&[1, 2]), assignees(&[1, 3])],
            ),
            coverage_tx(2, 5, 1, vec![1, 1], vec![assignees(&[2]), assignees(&[3])]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, CHUNK_SIZE, 80, 8).unwrap();

        assert_eq!(
            selected,
            vec![proof(0, 10, 1), proof(0, 5, 2), proof(5, 10, 3)]
        );
        assert_eq!(tx_indices, vec![0, 1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn skips_tx_that_cannot_be_covered_and_keeps_the_other() {
        let candidates = vec![candidate(1, 0, 10, 1)];
        let txs = vec![
            coverage_tx(1, 0, 2, vec![0], vec![BTreeSet::new()]),
            coverage_tx(2, 0, 1, vec![0], vec![BTreeSet::new()]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, CHUNK_SIZE, 80, 8).unwrap();

        assert_eq!(tx_indices, vec![1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn drops_tx_failing_the_assignee_rule_and_keeps_the_other() {
        let candidates = vec![candidate(3, 0, 10, 1)];
        let txs = vec![
            coverage_tx(1, 25, 1, vec![1, 1], vec![assignees(&[2]), assignees(&[3])]),
            coverage_tx(2, 30, 1, vec![1], vec![assignees(&[3])]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, CHUNK_SIZE, 80, 8).unwrap();

        assert_eq!(selected, vec![proof(0, 10, 1)]);
        assert_eq!(tx_indices, vec![1]);
    }

    #[test]
    fn group_is_not_split_across_the_publish_limit() {
        let candidates = vec![candidate(1, 0, 10, 1), candidate(2, 0, 10, 2)];
        let txs = vec![
            coverage_tx(1, 0, 1, vec![1], vec![assignees(&[1])]),
            coverage_tx(2, 0, 1, vec![1], vec![assignees(&[2])]),
        ];

        let (all_proofs, all_tx_indices) =
            select_coverage(&candidates, &txs, CHUNK_SIZE, 80, 8).unwrap();
        assert_eq!(all_tx_indices, vec![0, 1]);
        assert_eq!(all_proofs.len(), 2);

        let (limited_proofs, limited_tx_indices) =
            select_coverage_with_capacity(&candidates, &txs, CHUNK_SIZE, 80, 8, 1).unwrap();
        assert_eq!(limited_tx_indices, vec![0]);
        assert_eq!(limited_proofs, vec![proof(0, 10, 1)]);
        assert_valid_selection(&limited_proofs, &limited_tx_indices, &candidates, &txs);
    }

    #[test]
    fn skips_an_oversized_first_tx_and_selects_a_later_tx() {
        let candidates = vec![
            candidate(1, 0, 10, 1),
            candidate(2, 0, 10, 2),
            candidate(3, 0, 10, 3),
        ];
        let txs = vec![
            coverage_tx(1, 0, 3, vec![0], vec![BTreeSet::new()]),
            coverage_tx(2, 0, 1, vec![0], vec![BTreeSet::new()]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, CHUNK_SIZE, 2, 8).unwrap();

        assert_eq!(selected, vec![proof(0, 10, 3)]);
        assert_eq!(tx_indices, vec![1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn keeps_the_existing_result_when_all_txs_fit_the_group_cap() {
        let candidates = vec![candidate(1, 0, 10, 1), candidate(2, 0, 10, 2)];
        let txs = vec![
            coverage_tx(1, 0, 1, vec![1], vec![assignees(&[1])]),
            coverage_tx(2, 0, 1, vec![1], vec![assignees(&[2])]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, CHUNK_SIZE, 2, 8).unwrap();

        assert_eq!(selected, vec![proof(0, 10, 1), proof(0, 10, 2)]);
        assert_eq!(tx_indices, vec![0, 1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn keeps_the_first_tx_when_the_next_tx_exceeds_the_group_cap() {
        let candidates = vec![candidate(1, 0, 10, 1), candidate(2, 0, 10, 2)];
        let txs = vec![
            coverage_tx(1, 0, 1, vec![1], vec![assignees(&[1])]),
            coverage_tx(2, 0, 1, vec![1], vec![assignees(&[2])]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, CHUNK_SIZE, 1, 8).unwrap();

        assert_eq!(selected, vec![proof(0, 10, 1)]);
        assert_eq!(tx_indices, vec![0]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn group_respects_the_per_signer_cap() {
        let candidates = vec![
            candidate(1, 0, 2, 1),
            candidate(1, 2, 4, 2),
            candidate(1, 4, 6, 3),
            candidate(1, 6, 10, 4),
            candidate(2, 6, 9, 5),
            candidate(3, 9, 10, 6),
        ];
        let txs = vec![coverage_tx(1, 0, 1, vec![0], vec![BTreeSet::new()])];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, CHUNK_SIZE, 80, 3).unwrap();
        let signers = selected_signers(&selected, &candidates);

        assert_eq!(
            signers
                .iter()
                .filter(|&&signer| signer == address(1))
                .count(),
            3
        );
        assert_eq!(selected.len(), 5);
        assert_eq!(tx_indices, vec![0]);
        let group = IngressProofGroup {
            data_tree_root: selected[0].data_tree_root,
            data_size: selected[0].data_size,
            proofs: &selected,
            tx_indices: tx_indices.clone(),
        };
        let credited = credit_tx(
            txs[0].tx_id,
            txs[0].data_size,
            CHUNK_SIZE,
            &group,
            &signers,
            &txs[0].slot_ranges,
            &txs[0].slot_assignees,
            &txs[0].requirement,
        )
        .unwrap();
        assert_eq!(credited, vec![2, 2, 2, 3, 1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    proptest! {
        #[test]
        fn selected_group_passes_validation(
            candidate_count in 0_usize..8,
            required_count in 1_usize..5,
            split in 1_u32..CHUNK_COUNT,
        ) {
            let mut candidates = (0..candidate_count)
                .map(|index| candidate(u8::try_from(index + 1).unwrap(), 0, CHUNK_COUNT, u8::try_from(index + 1).unwrap()))
                .collect::<Vec<_>>();
            candidates.push(candidate(20, 0, split, 20));
            candidates.push(candidate(21, split, CHUNK_COUNT, 21));
            let txs = vec![coverage_tx(
                1,
                0,
                required_count,
                vec![0],
                vec![BTreeSet::new()],
            )];

            let Some((selected, tx_indices)) = select_coverage(&candidates, &txs, CHUNK_SIZE, 80, 8) else {
                return Ok(());
            };
            assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
        }
    }

    #[test]
    fn selector_keeps_only_same_chain_proof_for_data_root() {
        let chain_id = 1_270;
        let data_tree_root = irys_types::DataTreeRoot(H256::repeat_byte(9));
        let cached_proof = |address, proof_chain_id| {
            let mut proof = irys_types::IngressProof::default();
            proof.data_tree_root = data_tree_root;
            proof.chain_id = proof_chain_id;
            CompactCachedIngressProof(CachedIngressProof { address, proof })
        };
        let foreign = cached_proof(IrysAddress::repeat_byte(1), chain_id + 1);
        let same_chain = cached_proof(IrysAddress::repeat_byte(2), chain_id);

        let selected = same_chain_ingress_proofs(vec![foreign, same_chain.clone()], chain_id);

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0, same_chain.0);
        assert_eq!(selected[0].proof.data_tree_root, data_tree_root);
    }
}
