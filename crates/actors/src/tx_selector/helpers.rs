use crate::anchor_validation::validate_ingress_proof_anchor_for_inclusion;
use crate::chunk_ingress_service::ChunkIngressServiceInner;
use crate::ingress_proof_copies::{CopyRequirement, SlotRange};
use irys_database::DatabaseProvider;
use irys_database::tables::CompactCachedIngressProof;
use irys_domain::BlockTreeReadGuard;
use irys_reth_node_bridge::IrysRethNodeAdapter;
use irys_types::ingress::CachedIngressProof;
use irys_types::{Config, IngressProof, IrysAddress, IrysTransactionCommon, U256};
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

fn select_unassigned_copy_with_backtracking(
    candidates: &[(IrysAddress, IngressProof)],
    widest_first: &[usize],
    copies: &mut [Vec<usize>],
    selected_candidates: &mut [bool],
    selected_ranges_by_signer: &mut BTreeMap<IrysAddress, Vec<(u32, u32)>>,
    copy_index: usize,
    requirement: &CopyRequirement,
    chunk_count: u32,
) -> bool {
    if copies[copy_index]
        .last()
        .is_some_and(|&candidate_index| candidates[candidate_index].1.chunk_end == chunk_count)
    {
        return true;
    }
    if copies[copy_index].len() >= requirement.max_proofs_per_unassigned_copy {
        return false;
    }

    for candidate_index in widest_first.iter().copied() {
        if selected_candidates[candidate_index] {
            continue;
        }
        let (signer, proof) = &candidates[candidate_index];
        if proof.chunk_start >= proof.chunk_end || proof.chunk_end > chunk_count {
            continue;
        }
        if selected_ranges_by_signer.get(signer).is_some_and(|ranges| {
            ranges.iter().any(|&(chunk_start, chunk_end)| {
                proof.chunk_start < chunk_end && chunk_start < proof.chunk_end
            })
        }) {
            continue;
        }

        if let Some(&previous_index) = copies[copy_index].last() {
            let previous = &candidates[previous_index].1;
            if proof.chunk_start <= previous.chunk_start || proof.chunk_end <= previous.chunk_end {
                continue;
            }
            if proof.chunk_start > previous.chunk_end {
                continue;
            }
            if copies[copy_index]
                .iter()
                .rev()
                .nth(1)
                .is_some_and(|&before_previous_index| {
                    candidates[before_previous_index].1.chunk_end >= proof.chunk_start
                })
            {
                continue;
            }
        } else if proof.chunk_start != 0 {
            continue;
        }

        copies[copy_index].push(candidate_index);
        selected_candidates[candidate_index] = true;
        selected_ranges_by_signer
            .entry(*signer)
            .or_default()
            .push((proof.chunk_start, proof.chunk_end));

        if select_unassigned_copy_with_backtracking(
            candidates,
            widest_first,
            copies,
            selected_candidates,
            selected_ranges_by_signer,
            copy_index,
            requirement,
            chunk_count,
        ) {
            return true;
        }

        copies[copy_index].pop();
        selected_candidates[candidate_index] = false;
        let signer_ranges = selected_ranges_by_signer
            .get_mut(signer)
            .expect("the selected signer range was inserted");
        signer_ranges.pop();
        if signer_ranges.is_empty() {
            selected_ranges_by_signer.remove(signer);
        }
    }

    false
}

/// Selects a validator-acceptable flat proof list, with assigned copies first.
pub(crate) fn select_copies(
    candidates: &[(IrysAddress, IngressProof)],
    slot_ranges: &[SlotRange],
    slot_assignees: &[BTreeSet<IrysAddress>],
    requirement: &CopyRequirement,
    chunk_count: u32,
) -> Option<Vec<IngressProof>> {
    if chunk_count == 0 || slot_ranges.len() != slot_assignees.len() {
        return None;
    }

    let mut copies = vec![Vec::new(); requirement.required_copies];
    let mut selected_candidates = vec![false; candidates.len()];
    let mut selected_ranges_by_signer = BTreeMap::<IrysAddress, Vec<(u32, u32)>>::new();

    for (slot_range, assignees) in slot_ranges.iter().zip(slot_assignees) {
        let mut candidate_by_signer = BTreeMap::new();
        for (candidate_index, (signer, proof)) in candidates.iter().enumerate() {
            if proof.chunk_start == slot_range.chunk_start
                && proof.chunk_end == slot_range.chunk_end
                && assignees.contains(signer)
                && !selected_ranges_by_signer.get(signer).is_some_and(|ranges| {
                    ranges.iter().any(|&(chunk_start, chunk_end)| {
                        proof.chunk_start < chunk_end && chunk_start < proof.chunk_end
                    })
                })
            {
                candidate_by_signer
                    .entry(*signer)
                    .or_insert(candidate_index);
            }
        }
        let slot_candidates = candidate_by_signer.into_values().collect::<Vec<_>>();
        if slot_candidates.len() < requirement.required_assigned_copies {
            return None;
        }

        for (copy_index, candidate_index) in slot_candidates
            .into_iter()
            .take(requirement.required_assigned_copies)
            .enumerate()
        {
            let (signer, proof) = &candidates[candidate_index];
            copies[copy_index].push(candidate_index);
            selected_candidates[candidate_index] = true;
            selected_ranges_by_signer
                .entry(*signer)
                .or_default()
                .push((proof.chunk_start, proof.chunk_end));
        }
    }

    let mut widest_first = (0..candidates.len()).collect::<Vec<_>>();
    widest_first.sort_by_key(|&candidate_index| {
        let (signer, proof) = &candidates[candidate_index];
        (
            Reverse(proof.chunk_end.saturating_sub(proof.chunk_start)),
            *signer,
            proof.chunk_start,
            proof.chunk_end,
            candidate_index,
        )
    });

    for copy_index in requirement.required_assigned_copies..requirement.required_copies {
        if !select_unassigned_copy_with_backtracking(
            candidates,
            &widest_first,
            &mut copies,
            &mut selected_candidates,
            &mut selected_ranges_by_signer,
            copy_index,
            requirement,
            chunk_count,
        ) {
            return None;
        }
    }

    Some(
        copies
            .into_iter()
            .flatten()
            .map(|candidate_index| candidates[candidate_index].1.clone())
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use irys_types::{DataTreeRoot, H256, IngressProof, IrysAddress, ingress::IngressProofV2};
    use proptest::prelude::*;

    use crate::ingress_proof_copies::{
        CopyRequirement, SlotRange, check_copy_rules, split_into_copies,
    };

    use super::select_copies;

    const CHUNK_COUNT: u32 = 10;
    const CHUNK_SIZE: u64 = 10;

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
    ) -> (IrysAddress, IngressProof) {
        (address(signer), proof(chunk_start, chunk_end, marker))
    }

    fn slot_ranges() -> Vec<SlotRange> {
        vec![
            SlotRange {
                slot_index: 3,
                chunk_start: 0,
                chunk_end: 4,
            },
            SlotRange {
                slot_index: 4,
                chunk_start: 4,
                chunk_end: CHUNK_COUNT,
            },
        ]
    }

    fn assignees(values: &[u8]) -> BTreeSet<IrysAddress> {
        values.iter().copied().map(address).collect()
    }

    fn selected_signers(
        selected: &[IngressProof],
        candidates: &[(IrysAddress, IngressProof)],
    ) -> Vec<IrysAddress> {
        selected
            .iter()
            .map(|selected_proof| {
                candidates
                    .iter()
                    .find(|(_, candidate_proof)| candidate_proof == selected_proof)
                    .expect("selected proof must come from the candidates")
                    .0
            })
            .collect()
    }

    #[test]
    fn selects_assigned_copies_one_assignee_per_slot() {
        let ranges = slot_ranges();
        let slot_assignees = vec![assignees(&[1, 2]), assignees(&[1, 3])];
        let candidates = vec![
            candidate(1, 0, 4, 1),
            candidate(2, 0, 4, 2),
            candidate(1, 4, 10, 3),
            candidate(3, 4, 10, 4),
        ];
        let requirement = CopyRequirement {
            required_copies: 1,
            required_assigned_copies: 1,
            max_proofs_per_unassigned_copy: 4,
        };

        let selected = select_copies(
            &candidates,
            &ranges,
            &slot_assignees,
            &requirement,
            CHUNK_COUNT,
        )
        .expect("one assigned copy can be formed");

        assert_eq!(
            selected
                .iter()
                .map(|proof| (proof.chunk_start, proof.chunk_end))
                .collect::<Vec<_>>(),
            vec![(0, 4), (4, 10)]
        );
    }

    #[test]
    fn shared_assignees_case_forms_two_copies() {
        let ranges = vec![
            SlotRange {
                slot_index: 1,
                chunk_start: 0,
                chunk_end: 3,
            },
            SlotRange {
                slot_index: 2,
                chunk_start: 3,
                chunk_end: 7,
            },
            SlotRange {
                slot_index: 3,
                chunk_start: 7,
                chunk_end: 10,
            },
        ];
        let slot_assignees = vec![assignees(&[1, 2]), assignees(&[1, 3]), assignees(&[2, 3])];
        let candidates = vec![
            candidate(1, 0, 3, 1),
            candidate(2, 0, 3, 2),
            candidate(1, 3, 7, 3),
            candidate(3, 3, 7, 4),
            candidate(2, 7, 10, 5),
            candidate(3, 7, 10, 6),
        ];
        let requirement = CopyRequirement {
            required_copies: 2,
            required_assigned_copies: 2,
            max_proofs_per_unassigned_copy: 4,
        };

        let selected = select_copies(
            &candidates,
            &ranges,
            &slot_assignees,
            &requirement,
            CHUNK_COUNT,
        )
        .expect("two assigned copies can be formed");
        let decoded = split_into_copies(
            &selected,
            &[(
                H256::repeat_byte(9),
                DataTreeRoot(H256::repeat_byte(1)),
                100,
            )],
            2,
            |_| 4,
            CHUNK_SIZE,
        )
        .unwrap();
        let signers = selected_signers(&selected, &candidates);

        check_copy_rules(
            &decoded[0],
            &signers,
            &ranges,
            &slot_assignees,
            &requirement,
        )
        .unwrap();
        assert_eq!(
            signers,
            vec![
                address(1),
                address(1),
                address(2),
                address(2),
                address(3),
                address(3),
            ]
        );
    }

    #[test]
    fn fills_unassigned_copies_with_fragments_within_the_limit() {
        let ranges = slot_ranges();
        let candidates = vec![candidate(1, 0, 6, 1), candidate(2, 5, 10, 2)];
        let requirement = CopyRequirement {
            required_copies: 1,
            required_assigned_copies: 0,
            max_proofs_per_unassigned_copy: 2,
        };

        let selected = select_copies(
            &candidates,
            &ranges,
            &[BTreeSet::new(), BTreeSet::new()],
            &requirement,
            CHUNK_COUNT,
        )
        .expect("the fragments form one copy");

        assert_eq!(selected, vec![proof(0, 6, 1), proof(5, 10, 2)]);
    }

    #[test]
    fn backtracks_when_the_second_widest_fragment_cannot_finish_the_copy() {
        let ranges = slot_ranges();
        let candidates = vec![
            candidate(1, 0, 8, 1),
            candidate(2, 7, 9, 2),
            candidate(3, 8, 10, 3),
        ];
        let requirement = CopyRequirement {
            required_copies: 1,
            required_assigned_copies: 0,
            max_proofs_per_unassigned_copy: 2,
        };

        let selected = select_copies(
            &candidates,
            &ranges,
            &[BTreeSet::new(), BTreeSet::new()],
            &requirement,
            CHUNK_COUNT,
        )
        .expect("the widest first fragment and the third candidate form a complete copy");

        assert_eq!(selected, vec![proof(0, 8, 1), proof(8, 10, 3)]);
    }

    #[test]
    fn skips_a_tx_whose_copies_cannot_be_formed() {
        let ranges = slot_ranges();
        let candidates = vec![candidate(1, 0, 6, 1), candidate(2, 7, 10, 2)];
        let requirement = CopyRequirement {
            required_copies: 1,
            required_assigned_copies: 0,
            max_proofs_per_unassigned_copy: 2,
        };

        assert!(
            select_copies(
                &candidates,
                &ranges,
                &[BTreeSet::new(), BTreeSet::new()],
                &requirement,
                CHUNK_COUNT,
            )
            .is_none()
        );
    }

    proptest! {
        #[test]
        fn selected_list_passes_check_copy_rules(
            chunk_count in 2_u32..20,
            required_copies in 1_usize..5,
            required_assigned_draw in 0_usize..5,
            split_draw in 1_u32..20,
            inject_complete_set in any::<bool>(),
            fragments in prop::collection::vec((any::<bool>(), 0_u8..100), 0..30),
        ) {
            let split = split_draw.min(chunk_count - 1);
            let data_size = u64::from(chunk_count) * CHUNK_SIZE;
            let ranges = vec![
                SlotRange { slot_index: 0, chunk_start: 0, chunk_end: split },
                SlotRange { slot_index: 1, chunk_start: split, chunk_end: chunk_count },
            ];
            let required_assigned_copies = required_assigned_draw.min(required_copies);
            let assigned_signers = (0..required_assigned_copies)
                .map(|index| address(100 + u8::try_from(index).unwrap()))
                .collect::<BTreeSet<_>>();
            let slot_assignees = vec![assigned_signers.clone(), assigned_signers];
            let requirement = CopyRequirement {
                required_copies,
                required_assigned_copies,
                max_proofs_per_unassigned_copy: 2,
            };
            let mut candidates = Vec::new();
            if inject_complete_set {
                for copy_index in 0..required_assigned_copies {
                    let signer = 100 + u8::try_from(copy_index).unwrap();
                    for (range_index, range) in ranges.iter().enumerate() {
                        let marker = u8::try_from(1 + copy_index * 2 + range_index).unwrap();
                        let mut fragment = proof(range.chunk_start, range.chunk_end, marker);
                        fragment.data_size = data_size;
                        candidates.push((address(signer), fragment));
                    }
                }
                for copy_index in required_assigned_copies..required_copies {
                    for (range_index, range) in ranges.iter().enumerate() {
                        let marker = u8::try_from(40 + copy_index * 2 + range_index).unwrap();
                        let signer = 150 + u8::try_from(copy_index * 2 + range_index).unwrap();
                        let mut fragment = proof(range.chunk_start, range.chunk_end, marker);
                        fragment.data_size = data_size;
                        candidates.push((address(signer), fragment));
                    }
                }
            }
            for (index, (first_fragment, signer)) in fragments.into_iter().enumerate() {
                let range = &ranges[usize::from(!first_fragment)];
                let marker = u8::try_from(80 + index).unwrap_or(u8::MAX);
                let mut fragment = proof(range.chunk_start, range.chunk_end, marker);
                fragment.data_size = data_size;
                candidates.push((address(signer), fragment));
            }

            let selected = select_copies(
                &candidates,
                &ranges,
                &slot_assignees,
                &requirement,
                chunk_count,
            );
            if inject_complete_set {
                prop_assert!(selected.is_some(), "an injected complete set must be selected");
            }
            let Some(selected) = selected else {
                return Ok(());
            };
            let decoded = split_into_copies(
                &selected,
                &[(H256::repeat_byte(9), DataTreeRoot(H256::repeat_byte(1)), data_size)],
                required_copies,
                |_| 2,
                CHUNK_SIZE,
            )
            .unwrap();
            let signers = selected_signers(&selected, &candidates);

            prop_assert_eq!(
                check_copy_rules(
                    &decoded[0],
                    &signers,
                    &ranges,
                    &slot_assignees,
                    &requirement,
                ),
                Ok(())
            );
        }
    }
}
