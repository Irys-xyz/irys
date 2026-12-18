use crate::anchor_validation::validate_ingress_proof_anchor_for_inclusion;
use crate::block_validation::{required_ingress_proofs_total, submit_slot_assignees};
use crate::chunk_ingress_service::ChunkIngressServiceInner;
use crate::ingress_proof_coverage::{
    CoverageRequirement, IngressProofGroup, SlotRange, check_group_order, check_no_idle_proofs,
    credit_tx, ingress_proof_credit_order_key, required_coverage, touched_slot_ranges,
};
use irys_database::DatabaseProvider;
use irys_database::tables::CompactCachedIngressProof;
use irys_domain::{BlockTreeReadGuard, EpochSnapshot};
use irys_reth_node_bridge::IrysRethNodeAdapter;
use irys_types::ingress::CachedIngressProof;
use irys_types::{
    Config, DataTransactionHeader, H256, IngressProof, IrysAddress, IrysTransactionCommon, U256,
    UnixTimestamp,
};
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
#[cfg(test)]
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
    geometry: &irys_types::data_tree::Geometry,
) -> eyre::Result<Vec<CachedIngressProof>> {
    let mut kept = Vec::with_capacity(proofs.len());
    for cached in proofs {
        let valid = validate_ingress_proof_anchor_for_inclusion(
            block_tree,
            db,
            min_anchor_height,
            &cached.proof,
            geometry,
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

pub(crate) struct PublishCoverageInput {
    pub candidates: Vec<(IngressProof, IrysAddress)>,
    pub coverage_tx: CoverageTx,
    pub max_proofs_per_tx: usize,
    pub max_proofs_per_signer: usize,
}

impl PublishCoverageInput {
    pub(crate) fn select(
        &self,
        geometry: &irys_types::data_tree::Geometry,
    ) -> Option<Vec<IngressProof>> {
        select_coverage(
            &self.candidates,
            &self.coverage_tx,
            self.max_proofs_per_tx,
            self.max_proofs_per_signer,
            geometry,
        )
    }
}

/// Builds the proof candidates and coverage rule used for Publish promotion.
pub(crate) fn build_publish_coverage_input(
    tx_header: &DataTransactionHeader,
    stored_proofs: Vec<CompactCachedIngressProof>,
    submit_start_offset: Option<u64>,
    next_block_height: u64,
    requirement_timestamp: UnixTimestamp,
    epoch_snapshot: &EpochSnapshot,
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    config: &Config,
) -> eyre::Result<Option<PublishCoverageInput>> {
    if config.consensus.chunk_size == 0 {
        return Ok(None);
    }
    let Ok(chunk_count) = u32::try_from(tx_header.data_size.div_ceil(config.consensus.chunk_size))
    else {
        return Ok(None);
    };
    let slot_ranges = submit_start_offset
        .map(|start| touched_slot_ranges(start, chunk_count, epoch_snapshot.partition_chunks()))
        .unwrap_or_default();
    if submit_start_offset.is_some() && slot_ranges.is_empty() {
        return Ok(None);
    }
    let slot_assignees = slot_ranges
        .iter()
        .map(|range| submit_slot_assignees(epoch_snapshot, range.slot_index))
        .collect::<Vec<_>>();
    let requirement = required_coverage(
        usize::from(required_ingress_proofs_total(
            &config.consensus.hardforks,
            requirement_timestamp,
            epoch_snapshot,
        )),
        usize::from(config.number_of_ingress_proofs_from_assignees_at(requirement_timestamp)),
        &slot_assignees,
    );

    // Direct cache rows can bypass external ingest's chain-id check.
    let stored_proofs = same_chain_ingress_proofs(stored_proofs, config.consensus.chain_id);
    let non_expired = unexpired_ingress_proofs(stored_proofs, block_tree, db, config);
    let geometry = config.data_tree_geometry();
    // Ingress proof anchors have a maximum age but no minimum age.
    let anchor_valid = anchor_valid_ingress_proofs(
        non_expired,
        block_tree,
        db,
        min_ingress_proof_anchor_height(next_block_height, config),
        &geometry,
    )?;
    let data_commitment = tx_header.data_commitment(&geometry);
    let candidates = anchor_valid
        .into_iter()
        .filter_map(|cached| {
            let valid_range = cached.proof.chunk_start < cached.proof.chunk_end
                && cached.proof.chunk_end <= chunk_count;
            match cached.proof.data_commitment(&geometry) {
                Ok(proof_commitment)
                    if proof_commitment == data_commitment
                        && valid_range
                        && epoch_snapshot.is_staked(cached.address) =>
                {
                    Some((cached.proof, cached.address))
                }
                Ok(_) => None,
                Err(error) => {
                    warn!(
                        tx.id = ?tx_header.id,
                        proof.id = ?cached.proof.id(&geometry),
                        %error,
                        "Stored ingress proof is invalid; skipping it"
                    );
                    None
                }
            }
        })
        .collect();

    Ok(Some(PublishCoverageInput {
        candidates,
        coverage_tx: CoverageTx {
            tx_id: tx_header.id,
            data_size: tx_header.data_size,
            slot_ranges,
            slot_assignees,
            requirement,
        },
        max_proofs_per_tx: usize::from(
            config
                .consensus
                .hardforks
                .max_ingress_proofs_per_tx_at(requirement_timestamp),
        ),
        max_proofs_per_signer: usize::from(
            config
                .consensus
                .hardforks
                .max_ingress_proofs_per_signer_per_tx_at(requirement_timestamp),
        ),
    }))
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
    proof.tx_id == tx.tx_id
        && proof.data_size == tx.data_size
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

fn group_for<'a>(proofs: &'a [IngressProof], tx_index: usize) -> IngressProofGroup<'a> {
    let first = proofs
        .first()
        .expect("a selected coverage group has at least one proof");
    IngressProofGroup {
        tx_id: first.tx_id,
        tx_index,
        data_root: first.data_root,
        data_size: first.data_size,
        proofs: proofs.into(),
    }
}

/// Selects one validator-acceptable proof group for a data commitment.
///
/// Transactions retain their input priority. A transaction that cannot meet
/// its assignee or coverage requirement is removed, then selection restarts so
/// its partial choices cannot affect another transaction.
pub(crate) fn select_coverage(
    candidates: &[(IngressProof, IrysAddress)],
    tx: &CoverageTx,
    max_proofs_per_tx: usize,
    max_proofs_per_signer: usize,
    geometry: &irys_types::data_tree::Geometry,
) -> Option<Vec<IngressProof>> {
    if max_proofs_per_tx == 0 {
        return None;
    }
    // Geometry::new rejects a zero chunk size, so the value is at least 1.
    let chunk_size = geometry.chunk_size();
    if max_proofs_per_signer == 0 || candidates.is_empty() {
        return None;
    }

    let mut candidate_order = (0..candidates.len()).collect::<Vec<_>>();
    candidate_order.sort_by_cached_key(|&index| {
        let (proof, signer) = &candidates[index];
        (
            *signer,
            Reverse(proof.chunk_end - proof.chunk_start),
            proof.chunk_start,
            proof.chunk_end,
            proof.id(geometry),
        )
    });
    // One proof per signer and range stays. The selections below need no
    // tie-break after the signer and the range.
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

    let chunk_count = u32::try_from(tx.data_size.div_ceil(chunk_size)).ok()?;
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
        return None;
    }

    let mut selected = vec![false; candidates.len()];
    for (slot_offset, (slot_range, assignees)) in
        tx.slot_ranges.iter().zip(&tx.slot_assignees).enumerate()
    {
        let required = tx.requirement.required_assignee_counts[slot_offset];
        while candidate_order
            .iter()
            .copied()
            .filter(|&candidate_index| {
                let (proof, signer) = &candidates[candidate_index];
                selected[candidate_index]
                    && assignees.contains(signer)
                    && proof.chunk_start <= slot_range.chunk_start
                    && proof.chunk_end >= slot_range.chunk_end
            })
            .count()
            < required
        {
            let candidate_index = candidate_order
                .iter()
                .copied()
                .filter(|&candidate_index| {
                    let (proof, signer) = &candidates[candidate_index];
                    !selected[candidate_index]
                        && candidate_available(candidate_index, candidates, &selected)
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
                    )
                })?;
            selected[candidate_index] = true;
        }
    }

    let mut chunk_start = 0_u32;
    while chunk_start < chunk_count {
        let mut covering = candidate_order
            .iter()
            .copied()
            .filter(|&candidate_index| {
                let proof = &candidates[candidate_index].0;
                selected[candidate_index]
                    && candidate_valid_for_tx(proof, tx, chunk_count)
                    && proof.chunk_start <= chunk_start
                    && chunk_start < proof.chunk_end
            })
            .collect::<Vec<_>>();
        while covering.len() < tx.requirement.required_count {
            let candidate_index = candidate_order
                .iter()
                .copied()
                .filter(|&candidate_index| {
                    let proof = &candidates[candidate_index].0;
                    !selected[candidate_index]
                        && candidate_available(candidate_index, candidates, &selected)
                        && candidate_valid_for_tx(proof, tx, chunk_count)
                        && proof.chunk_start <= chunk_start
                        && chunk_start < proof.chunk_end
                })
                .min_by_key(|&candidate_index| {
                    let (proof, signer) = &candidates[candidate_index];
                    (
                        Reverse(proof.chunk_end),
                        Reverse(proof.chunk_end - proof.chunk_start),
                        ingress_proof_credit_order_key(*signer, tx.tx_id),
                        *signer,
                        proof.chunk_start,
                    )
                })?;
            selected[candidate_index] = true;
            covering.push(candidate_index);
        }
        chunk_start = covering
            .iter()
            .map(|&candidate_index| candidates[candidate_index].0.chunk_end)
            .min()
            .expect("required coverage selects at least one proof");
    }

    loop {
        let (selected_indices, proofs, signers) = selected_group(candidates, &selected);
        if proofs.is_empty() || proofs.len() > max_proofs_per_tx {
            return None;
        }
        let group = group_for(&proofs, 0);
        check_group_order(0, &group, &signers, max_proofs_per_signer).ok()?;
        let credited_bytes = credit_tx(
            tx.tx_id,
            tx.data_size,
            chunk_size,
            &group,
            &signers,
            &tx.slot_ranges,
            &tx.slot_assignees,
            &tx.requirement,
        )
        .ok()?;
        let idle_group_indices = (0..proofs.len())
            .filter(|&proof_index| credited_bytes[proof_index] == 0)
            .collect::<Vec<_>>();
        if idle_group_indices.is_empty() {
            check_no_idle_proofs(0, &credited_bytes).ok()?;
            return Some(proofs);
        }
        for proof_index in idle_group_indices {
            selected[selected_indices[proof_index]] = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use irys_types::{
        DataRoot, DataTransactionHeader, H256, IngressProof, IrysAddress, ingress::IngressProofV2,
    };
    use proptest::prelude::*;
    use rstest::rstest;

    use super::{
        CachedIngressProof, CompactCachedIngressProof, CoverageTx, ingress_proof_credit_order_key,
        same_chain_ingress_proofs, select_coverage as select_single_coverage,
    };
    use crate::ingress_proof_coverage::{
        CoverageRequirement, IngressProofGroup, check_group_order, check_no_idle_proofs, credit_tx,
        split_into_groups, touched_slot_ranges,
    };
    use crate::tx_selector::{PublishCoverageGroup, select_publish_coverage_groups};

    const CHUNK_COUNT: u32 = 10;
    const CHUNK_SIZE: u64 = 1;

    fn selection_geometry() -> irys_types::data_tree::Geometry {
        irys_types::data_tree::Geometry::new(1, 1).expect("chunk size 1 and one segment is valid")
    }

    fn select_coverage(
        candidates: &[(IngressProof, IrysAddress)],
        txs: &[CoverageTx],
        max_proofs: usize,
        max_proofs_per_signer: usize,
    ) -> Option<(Vec<IngressProof>, Vec<usize>)> {
        let geometry = selection_geometry();
        let mut selected = Vec::new();
        let mut tx_indices = Vec::new();
        for (tx_index, tx) in txs.iter().enumerate() {
            let Some(proofs) = select_single_coverage(
                candidates,
                tx,
                max_proofs,
                max_proofs_per_signer,
                &geometry,
            ) else {
                continue;
            };
            if selected.len() + proofs.len() > max_proofs {
                continue;
            }
            selected.extend(proofs);
            tx_indices.push(tx_index);
        }
        (!selected.is_empty()).then_some((selected, tx_indices))
    }

    fn address(value: u8) -> IrysAddress {
        IrysAddress::from([value; 20])
    }

    fn proof_for_tx(tx_marker: u8, chunk_start: u32, chunk_end: u32, marker: u8) -> IngressProof {
        IngressProof::V2(IngressProofV2 {
            signature: Default::default(),
            tx_id: H256::repeat_byte(tx_marker),
            data_root: DataRoot(H256::repeat_byte(1)),
            data_size: u64::from(CHUNK_COUNT) * CHUNK_SIZE,
            chunk_start,
            chunk_end,
            ingress_root: irys_types::IngressRoot(H256::repeat_byte(marker)),
            chain_id: 1,
            anchor: H256::repeat_byte(2),
        })
    }

    fn proof(chunk_start: u32, chunk_end: u32, marker: u8) -> IngressProof {
        proof_for_tx(1, chunk_start, chunk_end, marker)
    }

    fn candidate(
        signer: u8,
        chunk_start: u32,
        chunk_end: u32,
        marker: u8,
    ) -> (IngressProof, IrysAddress) {
        (proof(chunk_start, chunk_end, marker), address(signer))
    }

    fn candidate_for_tx(
        tx_marker: u8,
        signer: u8,
        chunk_start: u32,
        chunk_end: u32,
        marker: u8,
    ) -> (IngressProof, IrysAddress) {
        (
            proof_for_tx(tx_marker, chunk_start, chunk_end, marker),
            address(signer),
        )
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
                (tx.tx_id, DataRoot(H256::repeat_byte(1)), tx.data_size)
            })
            .collect::<Vec<_>>();
        let groups = split_into_groups(
            selected,
            &emitted_txs,
            &irys_types::data_tree::Geometry::new(1, 1).unwrap(),
            80,
        )
        .unwrap();
        let mut signer_start = 0;
        for (group_index, (group, &tx_index)) in groups.iter().zip(selected_tx_indices).enumerate()
        {
            let signer_end = signer_start + group.proofs.len();
            let group_signers = &signers[signer_start..signer_end];
            check_group_order(group_index, group, group_signers, 8).unwrap();
            let tx = &txs[tx_index];
            let credits = credit_tx(
                tx.tx_id,
                tx.data_size,
                CHUNK_SIZE,
                group,
                group_signers,
                &tx.slot_ranges,
                &tx.slot_assignees,
                &tx.requirement,
            )
            .unwrap();
            check_no_idle_proofs(group_index, &credits).unwrap();
            signer_start = signer_end;
        }
    }

    #[test]
    fn selects_one_wide_assignee_proof_for_two_placements() {
        let candidates = vec![candidate_for_tx(2, 3, 0, 10, 1)];
        let txs = vec![
            coverage_tx(1, 25, 1, vec![1, 1], vec![assignees(&[2]), assignees(&[3])]),
            coverage_tx(2, 30, 1, vec![1], vec![assignees(&[3])]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, 80, 8).unwrap();

        assert_eq!(selected, vec![proof_for_tx(2, 0, 10, 1)]);
        assert_eq!(tx_indices, vec![1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn same_range_keeps_the_smaller_proof_id() {
        let geometry = selection_geometry();
        let first = proof(0, 10, 1);
        let second = proof(0, 10, 2);
        let (smaller, larger) = if first.id(&geometry) < second.id(&geometry) {
            (first, second)
        } else {
            (second, first)
        };
        let tx = coverage_tx(1, 0, 1, vec![1], vec![assignees(&[1])]);
        for order in [
            vec![smaller.clone(), larger.clone()],
            vec![larger, smaller.clone()],
        ] {
            let candidates = order
                .into_iter()
                .map(|proof| (proof, address(1)))
                .collect::<Vec<_>>();
            let (selected, _) = select_coverage(&candidates, std::slice::from_ref(&tx), 80, 8)
                .expect("one proof covers the range");
            assert_eq!(selected, vec![smaller.clone()]);
        }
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

        let (selected, tx_indices) = select_coverage(&candidates, &txs, 80, 8).unwrap();

        assert_eq!(selected.len(), 4);
        assert_eq!(tx_indices, vec![0]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn per_signer_cap_keeps_the_widest_range_first() {
        let candidates = vec![candidate(1, 0, 1, 1), candidate(1, 0, 10, 2)];
        let txs = vec![coverage_tx(1, 0, 1, vec![0], vec![BTreeSet::new()])];
        let (selected, tx_indices) = select_coverage(&candidates, &txs, 80, 1).expect("coverage");
        assert_eq!(selected, vec![proof(0, 10, 2)]);
        assert_eq!(tx_indices, vec![0]);
    }

    fn two_segment_priority_tx(assignee: u8) -> CoverageTx {
        CoverageTx {
            tx_id: H256::repeat_byte(1),
            data_size: u64::from(CHUNK_COUNT) * CHUNK_SIZE,
            slot_ranges: vec![
                crate::ingress_proof_coverage::SlotRange {
                    slot_index: 0,
                    chunk_start: 0,
                    chunk_end: 4,
                },
                crate::ingress_proof_coverage::SlotRange {
                    slot_index: 1,
                    chunk_start: 4,
                    chunk_end: 10,
                },
            ],
            slot_assignees: vec![assignees(&[assignee]), BTreeSet::new()],
            requirement: CoverageRequirement {
                required_count: 1,
                required_assignee_counts: vec![1, 0],
            },
        }
    }

    #[test]
    fn greedy_cover_prefers_the_largest_end_before_width() {
        let candidates = vec![
            candidate(3, 0, 4, 1),
            candidate(1, 0, 7, 2),
            candidate(2, 4, 10, 3),
        ];
        let txs = vec![two_segment_priority_tx(3)];
        let (selected, _) = select_coverage(&candidates, &txs, 80, 8).expect("coverage");
        assert!(selected.contains(&proof(4, 10, 3)));
        assert!(!selected.contains(&proof(0, 7, 2)));
    }

    #[test]
    fn greedy_cover_prefers_width_when_ends_match() {
        let tx = two_segment_priority_tx(3);
        let mut signers = [address(1), address(2)];
        signers.sort_by_key(|signer| ingress_proof_credit_order_key(*signer, tx.tx_id));
        let candidates = vec![
            candidate(3, 0, 4, 1),
            (proof(4, 10, 2), signers[0]),
            (proof(0, 10, 3), signers[1]),
        ];
        let (selected, _) =
            select_coverage(&candidates, std::slice::from_ref(&tx), 80, 8).expect("coverage");
        assert!(selected.contains(&proof(0, 10, 3)));
        assert!(!selected.contains(&proof(4, 10, 2)));
    }

    #[test]
    fn greedy_cover_uses_the_credit_key_after_range_priority() {
        let tx = coverage_tx(1, 0, 1, vec![0], vec![BTreeSet::new()]);
        let mut signers = [address(1), address(2)];
        signers.sort_by_key(|signer| ingress_proof_credit_order_key(*signer, tx.tx_id));
        let candidates = vec![(proof(0, 10, 1), signers[1]), (proof(0, 10, 2), signers[0])];
        let (selected, _) =
            select_coverage(&candidates, std::slice::from_ref(&tx), 80, 8).expect("coverage");
        assert_eq!(selected_signers(&selected, &candidates), vec![signers[0]]);
    }

    fn n10_slot_local_coverage(
        tx_marker: u8,
        slots: u32,
    ) -> (CoverageTx, Vec<(IngressProof, IrysAddress)>) {
        let chunk_count = slots * CHUNK_COUNT;
        let tx = CoverageTx {
            tx_id: H256::repeat_byte(tx_marker),
            data_size: u64::from(chunk_count) * CHUNK_SIZE,
            slot_ranges: touched_slot_ranges(0, chunk_count, CHUNK_COUNT as u64),
            slot_assignees: vec![BTreeSet::new(); slots as usize],
            requirement: CoverageRequirement {
                required_count: 10,
                required_assignee_counts: vec![0; slots as usize],
            },
        };
        let mut candidates = Vec::new();
        for slot in 0..slots {
            let start = slot * CHUNK_COUNT;
            let end = start + CHUNK_COUNT;
            for signer in 1..=10 {
                let mut candidate = candidate_for_tx(
                    tx_marker,
                    signer,
                    start,
                    end,
                    u8::try_from(slot * 10 + u32::from(signer)).expect("proof marker"),
                );
                candidate.0.data_size = tx.data_size;
                candidates.push(candidate);
            }
        }
        (tx, candidates)
    }

    fn n10_publish_group(tx_marker: u8, slots: u32) -> PublishCoverageGroup {
        let (coverage_tx, candidates) = n10_slot_local_coverage(tx_marker, slots);
        let mut tx_header = DataTransactionHeader::default();
        tx_header.id = coverage_tx.tx_id;
        tx_header.data_root = DataRoot(H256::repeat_byte(1));
        tx_header.data_size = coverage_tx.data_size;
        PublishCoverageGroup {
            input: super::PublishCoverageInput {
                candidates,
                coverage_tx,
                max_proofs_per_tx: 80,
                max_proofs_per_signer: 8,
            },
            tx_header,
            submit_start_offset: 0,
        }
    }

    #[test]
    fn block_proof_budget_defers_whole_n10_groups() {
        let two_slot = select_publish_coverage_groups(
            (1..=110)
                .map(|marker| n10_publish_group(marker, 2))
                .collect(),
            usize::MAX,
            2_200,
            &selection_geometry(),
        )
        .expect("two-slot publish selection");
        let proof_group_sizes =
            |proofs: &[Vec<IngressProof>]| proofs.iter().map(Vec::len).collect::<Vec<_>>();
        assert_eq!(two_slot.txs.len(), 110);
        assert_eq!(proof_group_sizes(&two_slot.proofs), [20; 110]);

        let mut groups = (1..=74)
            .map(|marker| n10_publish_group(marker, 3))
            .collect::<Vec<_>>();
        groups.push(n10_publish_group(100, 1));
        let three_slot =
            select_publish_coverage_groups(groups, usize::MAX, 2_200, &selection_geometry())
                .expect("three-slot publish selection");
        assert_eq!(three_slot.txs.len(), 74);
        // The last tx has one slot, so its group has another size.
        let mut expected_sizes = vec![30; 73];
        expected_sizes.push(10);
        assert_eq!(proof_group_sizes(&three_slot.proofs), expected_sizes);
        assert!(
            !three_slot
                .txs
                .iter()
                .any(|tx| tx.id == H256::repeat_byte(74))
        );
        assert!(
            three_slot
                .txs
                .iter()
                .any(|tx| tx.id == H256::repeat_byte(100))
        );
        assert_eq!(
            three_slot
                .proofs
                .iter()
                .flatten()
                .filter(|proof| proof.tx_id == H256::repeat_byte(100))
                .count(),
            10
        );
    }

    #[test]
    fn keeps_proofs_credited_by_different_txs() {
        let candidates = vec![
            candidate(1, 0, 10, 1),
            candidate_for_tx(2, 2, 0, 5, 2),
            candidate_for_tx(2, 3, 5, 10, 3),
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

        let (selected, tx_indices) = select_coverage(&candidates, &txs, 80, 8).unwrap();

        assert_eq!(
            selected,
            vec![
                proof(0, 10, 1),
                proof_for_tx(2, 0, 5, 2),
                proof_for_tx(2, 5, 10, 3),
            ]
        );
        assert_eq!(tx_indices, vec![0, 1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn skips_tx_that_cannot_be_covered_and_keeps_the_other() {
        let candidates = vec![candidate_for_tx(2, 1, 0, 10, 1)];
        let txs = vec![
            coverage_tx(1, 0, 2, vec![0], vec![BTreeSet::new()]),
            coverage_tx(2, 0, 1, vec![0], vec![BTreeSet::new()]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, 80, 8).unwrap();

        assert_eq!(tx_indices, vec![1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn drops_tx_failing_the_assignee_rule_and_keeps_the_other() {
        let candidates = vec![candidate_for_tx(2, 3, 0, 10, 1)];
        let txs = vec![
            coverage_tx(1, 25, 1, vec![1, 1], vec![assignees(&[2]), assignees(&[3])]),
            coverage_tx(2, 30, 1, vec![1], vec![assignees(&[3])]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, 80, 8).unwrap();

        assert_eq!(selected, vec![proof_for_tx(2, 0, 10, 1)]);
        assert_eq!(tx_indices, vec![1]);
    }

    /// A 10-chunk tx crosses two Submit slots.
    /// Offset 5 maps chunks `[0, 5)` to slot 0 and `[5, 10)` to slot 1.
    /// Offset 8 maps chunks `[0, 2)` to slot 0 and `[2, 10)` to slot 1.
    /// Proof `[0, 5)` contains slot 0 at both offsets.
    /// Proof `[5, 10)` contains slot 1 only at offset 5.
    #[rstest]
    #[case::at_submit_offset_5(5, true)]
    #[case::at_submit_offset_8(8, false)]
    fn partial_range_proof_coverage_uses_the_current_submit_placement(
        #[case] submit_start_offset: u64,
        #[case] promotable: bool,
    ) {
        let candidates = vec![candidate(1, 0, 5, 1), candidate(2, 5, 10, 2)];
        let tx = coverage_tx(
            1,
            submit_start_offset,
            1,
            vec![1, 1],
            vec![assignees(&[1]), assignees(&[2])],
        );
        assert_eq!(tx.slot_ranges.len(), 2);

        let selected = select_coverage(&candidates, std::slice::from_ref(&tx), 80, 8);
        let Some((selected, tx_indices)) = selected else {
            assert!(!promotable);
            return;
        };
        assert!(promotable);
        assert_eq!(selected, vec![proof(0, 5, 1), proof(5, 10, 2)]);
        assert_eq!(tx_indices, vec![0]);
        assert_valid_selection(
            &selected,
            &tx_indices,
            &candidates,
            std::slice::from_ref(&tx),
        );
        assert!(select_coverage(&candidates[..1], std::slice::from_ref(&tx), 80, 8).is_none());
    }

    #[test]
    fn group_is_not_split_across_the_publish_limit() {
        let candidates = vec![candidate(1, 0, 10, 1), candidate_for_tx(2, 2, 0, 10, 2)];
        let txs = vec![
            coverage_tx(1, 0, 1, vec![1], vec![assignees(&[1])]),
            coverage_tx(2, 0, 1, vec![1], vec![assignees(&[2])]),
        ];

        let (all_proofs, all_tx_indices) = select_coverage(&candidates, &txs, 80, 8).unwrap();
        assert_eq!(all_tx_indices, vec![0, 1]);
        assert_eq!(all_proofs.len(), 2);

        let (limited_proofs, limited_tx_indices) =
            select_coverage(&candidates, &txs[..1], 80, 8).unwrap();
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
            candidate_for_tx(2, 4, 0, 10, 4),
        ];
        let txs = vec![
            coverage_tx(1, 0, 3, vec![0], vec![BTreeSet::new()]),
            coverage_tx(2, 0, 1, vec![0], vec![BTreeSet::new()]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, 2, 8).unwrap();

        assert_eq!(selected, vec![proof_for_tx(2, 0, 10, 4)]);
        assert_eq!(tx_indices, vec![1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn keeps_the_existing_result_when_all_txs_fit_the_group_cap() {
        let candidates = vec![candidate(1, 0, 10, 1), candidate_for_tx(2, 2, 0, 10, 2)];
        let txs = vec![
            coverage_tx(1, 0, 1, vec![1], vec![assignees(&[1])]),
            coverage_tx(2, 0, 1, vec![1], vec![assignees(&[2])]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, 2, 8).unwrap();

        assert_eq!(selected, vec![proof(0, 10, 1), proof_for_tx(2, 0, 10, 2)]);
        assert_eq!(tx_indices, vec![0, 1]);
        assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
    }

    #[test]
    fn keeps_the_first_tx_when_the_next_tx_exceeds_the_group_cap() {
        let candidates = vec![candidate(1, 0, 10, 1), candidate_for_tx(2, 2, 0, 10, 2)];
        let txs = vec![
            coverage_tx(1, 0, 1, vec![1], vec![assignees(&[1])]),
            coverage_tx(2, 0, 1, vec![1], vec![assignees(&[2])]),
        ];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, 1, 8).unwrap();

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
            candidate(2, 4, 9, 5),
            candidate(3, 9, 10, 6),
        ];
        let txs = vec![coverage_tx(1, 0, 1, vec![0], vec![BTreeSet::new()])];

        let (selected, tx_indices) = select_coverage(&candidates, &txs, 80, 3).unwrap();
        let signers = selected_signers(&selected, &candidates);

        assert_eq!(
            signers
                .iter()
                .filter(|&&signer| signer == address(1))
                .count(),
            3
        );
        assert_eq!(selected.len(), 4);
        assert_eq!(tx_indices, vec![0]);
        let group = IngressProofGroup {
            tx_id: txs[0].tx_id,
            tx_index: 0,
            data_root: selected[0].data_root,
            data_size: selected[0].data_size,
            proofs: selected.as_slice().into(),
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
        assert_eq!(credited, vec![2, 2, 5, 1]);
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

            let selected = select_coverage(&candidates, &txs, 80, 8);
            if candidate_count + 1 < required_count {
                return Ok(());
            }
            let (selected, tx_indices) = selected
                .expect("enough candidates to cover every chunk must produce a selection");
            assert_valid_selection(&selected, &tx_indices, &candidates, &txs);
        }
    }

    #[test]
    fn selector_keeps_only_same_chain_proof_for_data_root() {
        let chain_id = 1_270;
        let data_root = irys_types::DataRoot(H256::repeat_byte(9));
        let cached_proof = |address, proof_chain_id| {
            let mut proof = irys_types::IngressProof::default();
            proof.data_root = data_root;
            proof.chain_id = proof_chain_id;
            CompactCachedIngressProof(CachedIngressProof { address, proof })
        };
        let foreign = cached_proof(IrysAddress::repeat_byte(1), chain_id + 1);
        let same_chain = cached_proof(IrysAddress::repeat_byte(2), chain_id);

        let selected = same_chain_ingress_proofs(vec![foreign, same_chain.clone()], chain_id);

        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].0, same_chain.0);
        assert_eq!(selected[0].proof.data_root, data_root);
    }
}
