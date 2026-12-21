use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use irys_database::{
    DatabaseProvider,
    db::DatabaseProviderCacheExt as _,
    db_cache::CachedIngressChunkRootKey,
    tables::{CachedChunksIndex, CachedIngressChunkRoots},
};
use irys_domain::{BlockTreeReadGuard, EpochSnapshot, StorageModule, StorageModulesReadGuard};
use irys_types::data_tree::Geometry;
use irys_types::{
    Config, DataCommitment, DataLedger, DataRoot, H256, IngressProof, IrysAddress,
    PartitionChunkOffset, TxChunkOffset, U256, UnixTimestamp,
};
use nodit::interval::ii;
use reth_db::cursor::DbDupCursorRO as _;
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverageRequirement {
    pub required_count: usize,
    pub required_assignee_counts: Vec<usize>,
}

pub fn required_coverage(
    required_total: usize,
    configured_assignees: usize,
    slot_assignees: &[BTreeSet<IrysAddress>],
) -> CoverageRequirement {
    CoverageRequirement {
        required_count: required_total,
        required_assignee_counts: slot_assignees
            .iter()
            .map(|assignees| {
                configured_assignees
                    .min(assignees.len())
                    .min(required_total)
            })
            .collect(),
    }
}

pub(crate) fn assigned_slot_ranges_to_prove(
    config: &Config,
    requirement_timestamp: UnixTimestamp,
    epoch_snapshot: &EpochSnapshot,
    local_address: IrysAddress,
    canonical_placements: &[(u64, u32)],
) -> Vec<SlotRange> {
    let required_total = usize::from(crate::block_validation::required_ingress_proofs_total(
        &config.consensus.hardforks,
        requirement_timestamp,
        epoch_snapshot,
    ));
    let configured_assignees =
        usize::from(config.number_of_ingress_proofs_from_assignees_at(requirement_timestamp));
    let mut selected = Vec::new();

    for &(submit_start, chunk_count) in canonical_placements {
        let slot_ranges =
            touched_slot_ranges(submit_start, chunk_count, epoch_snapshot.partition_chunks());
        let slot_assignees = slot_ranges
            .iter()
            .map(|range| {
                crate::block_validation::submit_slot_assignees(epoch_snapshot, range.slot_index)
            })
            .collect::<Vec<_>>();
        let requirement = required_coverage(required_total, configured_assignees, &slot_assignees);
        for ((range, assignees), required_assignees) in slot_ranges
            .into_iter()
            .zip(slot_assignees)
            .zip(requirement.required_assignee_counts)
        {
            if required_assignees > 0 && assignees.contains(&local_address) {
                selected.push(range);
            }
        }
    }

    selected
}

#[derive(Default)]
pub(crate) struct ResolvedSubmitPlacements {
    pub(crate) promoted: BTreeMap<H256, u64>,
    pub(crate) by_tx: BTreeMap<H256, (u64, u32)>,
    pub(crate) invalid_geometry: BTreeSet<H256>,
}

fn all_submit_slots_live(
    submit_start: u64,
    chunk_count: u32,
    epoch_snapshot: &EpochSnapshot,
) -> bool {
    touched_slot_ranges(submit_start, chunk_count, epoch_snapshot.partition_chunks())
        .into_iter()
        .all(|slot_range| {
            usize::try_from(slot_range.slot_index)
                .ok()
                .and_then(|index| {
                    epoch_snapshot.ledgers[DataLedger::Submit]
                        .get_slots()
                        .get(index)
                })
                .is_none_or(|slot| !slot.is_expired)
        })
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared canonical Submit placement resolver across ingress, sweep, and cache pruning"
)]
pub(crate) fn resolve_live_submit_placements_by_tx(
    tx_sizes: &BTreeMap<H256, u64>,
    latest_hash: H256,
    latest_height: u64,
    config: &Config,
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    epoch_snapshot: &EpochSnapshot,
    allow_invalid_geometry: bool,
) -> eyre::Result<ResolvedSubmitPlacements> {
    if tx_sizes.is_empty() {
        return Ok(ResolvedSubmitPlacements::default());
    }
    let txids: Vec<H256> = tx_sizes.keys().copied().collect();
    let promoted = crate::block_producer::ledger_expiry::resolve_promotion_heights_on_branch(
        &txids,
        latest_hash,
        latest_height.saturating_add(1),
        config,
        block_tree,
        db,
    )?;
    let submit_starts = crate::tx_inclusion::submit_start_offsets_on_branch(
        &txids,
        latest_hash,
        &[],
        block_tree,
        db,
        config,
    )?;
    let geometry = config.data_tree_geometry();
    let mut by_tx = BTreeMap::new();
    let mut invalid_geometry = BTreeSet::new();
    for (&txid, &data_size) in tx_sizes {
        if promoted.contains_key(&txid) {
            continue;
        }
        let Some(&submit_start) = submit_starts.get(&txid) else {
            continue;
        };
        let chunk_count = match geometry.chunk_count(data_size) {
            Ok(count) => count,
            Err(error) if allow_invalid_geometry => {
                tracing::warn!(
                    ?txid,
                    ?error,
                    "Keeping local ingress proof with invalid geometry"
                );
                invalid_geometry.insert(txid);
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        if all_submit_slots_live(submit_start, chunk_count, epoch_snapshot) {
            by_tx.insert(txid, (submit_start, chunk_count));
        }
    }
    Ok(ResolvedSubmitPlacements {
        promoted,
        by_tx,
        invalid_geometry,
    })
}

pub(crate) fn resolve_live_canonical_submit_placements(
    txids: &[H256],
    data_size: u64,
    latest_hash: H256,
    latest_height: u64,
    config: &Config,
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    epoch_snapshot: &EpochSnapshot,
) -> eyre::Result<Vec<(u64, u32)>> {
    let _ = config.data_tree_geometry().chunk_count(data_size)?;
    let tx_sizes = txids.iter().map(|&txid| (txid, data_size)).collect();
    let resolved = resolve_live_submit_placements_by_tx(
        &tx_sizes,
        latest_hash,
        latest_height,
        config,
        block_tree,
        db,
        epoch_snapshot,
        false,
    )?;
    Ok(resolved
        .by_tx
        .into_values()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect())
}

pub(crate) fn merge_half_open_u32(mut intervals: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    intervals.sort_unstable();
    let mut merged: Vec<(u32, u32)> = Vec::new();
    for (start, end) in intervals {
        if start >= end {
            continue;
        }
        if let Some(last) = merged.last_mut()
            && start <= last.1
        {
            last.1 = last.1.max(end);
        } else {
            merged.push((start, end));
        }
    }
    merged
}

pub(crate) fn offsets_to_runs(offsets: impl IntoIterator<Item = u32>) -> Vec<(u32, u32)> {
    let mut runs = Vec::new();
    let mut start = None;
    let mut previous = None;
    for offset in offsets {
        if previous.is_some_and(|previous| offset != previous + 1) {
            runs.push((
                start.take().expect("run has a start"),
                previous.expect("run has an end") + 1,
            ));
        }
        start.get_or_insert(offset);
        previous = Some(offset);
    }
    if let (Some(start), Some(end)) = (start, previous) {
        runs.push((start, end + 1));
    }
    runs
}

pub(crate) fn range_is_held(intervals: &[(u32, u32)], chunk_start: u32, chunk_end: u32) -> bool {
    intervals
        .iter()
        .any(|&(start, end)| start <= chunk_start && end >= chunk_end)
}

pub(crate) fn cached_chunk_index_offsets<T: reth_db::transaction::DbTx>(
    tx: &T,
    data_commitment: DataCommitment,
    chunk_start: Option<u32>,
    chunk_end: Option<u32>,
    shutdown: Option<&AtomicBool>,
) -> eyre::Result<Vec<u32>> {
    let mut cursor = tx.cursor_dup_read::<CachedChunksIndex>()?;
    let mut walker = cursor.walk_dup(Some(data_commitment), chunk_start)?;
    let mut offsets = Vec::new();
    while let Some((walked, entry)) = walker.next().transpose()? {
        if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            eyre::bail!("ingress-proof scan interrupted by shutdown");
        }
        if walked != data_commitment {
            break;
        }
        let offset = u32::from(entry.index);
        if chunk_end.is_some_and(|end| offset >= end) {
            break;
        }
        offsets.push(offset);
    }
    Ok(offsets)
}

pub(crate) fn live_submit_modules(
    modules: &StorageModulesReadGuard,
    snapshot: &EpochSnapshot,
) -> Vec<Arc<StorageModule>> {
    modules
        .read()
        .iter()
        .filter(|module| {
            module.partition_assignment().is_some_and(|assignment| {
                assignment.ledger_id == Some(u32::from(DataLedger::Submit))
                    && assignment.slot_index.is_some_and(|slot| {
                        snapshot.ledgers[DataLedger::Submit]
                            .get_slots()
                            .get(slot)
                            .is_none_or(|slot| !slot.is_expired)
                    })
            })
        })
        .cloned()
        .collect()
}

/// Visits every persisted Submit-module chunk range intersecting `[chunk_start, chunk_end)`
/// across `modules` and `live_placements`.
pub(crate) fn for_each_persisted_submit_range(
    modules: &[Arc<StorageModule>],
    data_commitment: DataCommitment,
    live_placements: &[(u64, u32)],
    chunk_start: u32,
    chunk_end: u32,
    shutdown: Option<&AtomicBool>,
    mut visit: impl FnMut(
        &Arc<StorageModule>,
        u64,
        u64,
        nodit::Interval<PartitionChunkOffset>,
    ) -> eyre::Result<()>,
) -> eyre::Result<()> {
    for module in modules {
        if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            eyre::bail!("ingress-proof scan interrupted by shutdown");
        }
        let Some(assignment) = module.partition_assignment() else {
            continue;
        };
        if assignment.ledger_id != Some(u32::from(DataLedger::Submit)) {
            continue;
        }
        let Some(slot_index) = assignment
            .slot_index
            .and_then(|slot| u64::try_from(slot).ok())
        else {
            continue;
        };
        let partition_chunks = module.partition_chunks();
        let slot_start = slot_index
            .checked_mul(partition_chunks)
            .ok_or_else(|| eyre::eyre!("Submit slot offset overflow"))?;
        let slot_end = slot_start
            .checked_add(partition_chunks)
            .ok_or_else(|| eyre::eyre!("Submit slot end overflow"))?;
        for &(submit_start, placement_chunks) in live_placements {
            if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                eyre::bail!("ingress-proof scan interrupted by shutdown");
            }
            if chunk_end > placement_chunks {
                continue;
            }
            let request_start = submit_start
                .checked_add(u64::from(chunk_start))
                .ok_or_else(|| eyre::eyre!("Submit placement start overflow"))?;
            let request_end = submit_start
                .checked_add(u64::from(chunk_end))
                .ok_or_else(|| eyre::eyre!("Submit placement end overflow"))?;
            let overlap_start = request_start.max(slot_start);
            let overlap_end = request_end.min(slot_end);
            if overlap_start >= overlap_end {
                continue;
            }
            let partition_start = u32::try_from(overlap_start - slot_start)?;
            let partition_end = u32::try_from(overlap_end - slot_start - 1)?;
            for persisted in module.persisted_owned_ranges(
                data_commitment,
                irys_types::partition_chunk_offset_ii!(partition_start, partition_end),
            )? {
                visit(module, slot_start, submit_start, persisted)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn live_submit_module_intervals(
    modules: &[Arc<StorageModule>],
    data_commitment: DataCommitment,
    live_placements: &[(u64, u32)],
    chunk_start: u32,
    chunk_end: u32,
    shutdown: Option<&AtomicBool>,
) -> eyre::Result<Vec<(u32, u32)>> {
    let mut intervals = Vec::new();
    for_each_persisted_submit_range(
        modules,
        data_commitment,
        live_placements,
        chunk_start,
        chunk_end,
        shutdown,
        |_module, slot_start, submit_start, persisted| {
            let global_start = slot_start + u64::from(persisted.start().0);
            let global_end = slot_start + u64::from(persisted.end().0) + 1;
            intervals.push((
                u32::try_from(global_start - submit_start)?,
                u32::try_from(global_end - submit_start)?,
            ));
            Ok(())
        },
    )?;
    Ok(merge_half_open_u32(intervals))
}

pub(crate) fn held_upload_intervals(
    db: &DatabaseProvider,
    modules: &[Arc<StorageModule>],
    data_commitment: DataCommitment,
    placements: &[(u64, u32)],
    chunk_start: u32,
    chunk_end: u32,
    shutdown: Option<&AtomicBool>,
) -> eyre::Result<Vec<(u32, u32)>> {
    let mut intervals = live_submit_module_intervals(
        modules,
        data_commitment,
        placements,
        chunk_start,
        chunk_end,
        shutdown,
    )?;
    let offsets = db.view_cache_eyre(|tx| {
        cached_chunk_index_offsets(
            tx.inner(),
            data_commitment,
            Some(chunk_start),
            Some(chunk_end),
            shutdown,
        )
    })?;
    intervals.extend(offsets_to_runs(offsets));
    Ok(merge_half_open_u32(intervals))
}

/// True when some cached body in `[chunk_start, chunk_end)` is not yet durable in a storage module.
pub(crate) fn cached_bodies_unpersisted_in_range(
    db: &DatabaseProvider,
    modules: &StorageModulesReadGuard,
    data_commitment: DataCommitment,
    chunk_start: Option<u32>,
    chunk_end: Option<u32>,
    shutdown: Option<&AtomicBool>,
) -> eyre::Result<bool> {
    let offsets: BTreeSet<TxChunkOffset> = db
        .view_cache_eyre(|tx| {
            cached_chunk_index_offsets(
                tx.inner(),
                data_commitment,
                chunk_start,
                chunk_end,
                shutdown,
            )
        })?
        .into_iter()
        .map(TxChunkOffset::from)
        .collect();
    if offsets.is_empty() {
        return Ok(false);
    }
    // clone: do not hold the module-list lock while reading storage metadata.
    let modules = modules.read().clone();
    let mut placed = BTreeSet::new();
    let mut unpersisted = BTreeSet::new();
    for module in &modules {
        if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            eyre::bail!("ingress-proof scan interrupted by shutdown");
        }
        let status = module.chunk_placement_status(data_commitment, &offsets)?;
        placed.extend(status.placed);
        unpersisted.extend(status.unpersisted);
    }
    Ok(!unpersisted.is_empty() || offsets.iter().any(|offset| !placed.contains(offset)))
}

pub(crate) fn live_submit_modules_hold_proof_range(
    modules: &[Arc<StorageModule>],
    data_commitment: DataCommitment,
    data_size: u64,
    live_placements: &[(u64, u32)],
    chunk_start: u32,
    chunk_end: u32,
) -> eyre::Result<bool> {
    if chunk_start >= chunk_end || data_size == 0 {
        return Ok(false);
    }
    let Some(module) = modules.first() else {
        return Ok(false);
    };
    if chunk_end > module.config.data_tree_geometry().chunk_count(data_size)? {
        return Ok(false);
    }
    let intervals = live_submit_module_intervals(
        modules,
        data_commitment,
        live_placements,
        chunk_start,
        chunk_end,
        None,
    )?;
    Ok(range_is_held(&intervals, chunk_start, chunk_end))
}

/// Walks `CachedIngressChunkRoots` for `(data_commitment, address)` over `[start, end)`.
pub(crate) fn cached_ingress_chunk_roots_in_range<T: reth_db::transaction::DbTx>(
    tx: &T,
    data_commitment: DataCommitment,
    address: IrysAddress,
    start: u32,
    end: u32,
    shutdown: Option<&AtomicBool>,
) -> eyre::Result<BTreeMap<u32, H256>> {
    let key = CachedIngressChunkRootKey {
        data_commitment,
        address,
    };
    let mut cursor = tx.cursor_dup_read::<CachedIngressChunkRoots>()?;
    let mut walker = cursor.walk_dup(Some(key), Some(start))?;
    let mut leaves = BTreeMap::new();
    while let Some((walked_key, cached_leaf)) = walker.next().transpose()? {
        if shutdown.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            eyre::bail!("ingress-proof scan interrupted by shutdown");
        }
        let offset = u32::from(cached_leaf.tx_offset);
        if walked_key != key || offset >= end {
            break;
        }
        leaves.insert(offset, cached_leaf.signer_chunk_root);
    }
    Ok(leaves)
}

pub(super) fn held_ingress_chunk_roots(
    db: &DatabaseProvider,
    modules: &[Arc<StorageModule>],
    data_commitment: DataCommitment,
    data_size: u64,
    local_address: IrysAddress,
    canonical_placements: &[(u64, u32)],
    geometry: &Geometry,
    load_ranges: &[(u32, u32)],
) -> eyre::Result<BTreeMap<u32, H256>> {
    let chunk_size = geometry.chunk_size();
    eyre::ensure!(
        data_size > 0 && chunk_size > 0,
        "invalid ingress-proof geometry"
    );
    let chunk_count = u32::try_from(data_size.div_ceil(chunk_size))?;
    let mut persisted = BTreeSet::new();
    for &(start, end) in load_ranges {
        eyre::ensure!(start < end && end <= chunk_count, "invalid held-leaf range");
        for (held_start, held_end) in live_submit_module_intervals(
            modules,
            data_commitment,
            canonical_placements,
            start,
            end,
            None,
        )? {
            persisted.extend(held_start..held_end);
        }
    }
    db.view_cache_eyre(|tx| {
        let mut held = persisted;
        let mut leaves = BTreeMap::new();
        for &(start, end) in load_ranges {
            held.extend(cached_chunk_index_offsets(
                tx.inner(),
                data_commitment,
                Some(start),
                Some(end),
                None,
            )?);
            leaves.extend(
                cached_ingress_chunk_roots_in_range(
                    tx.inner(),
                    data_commitment,
                    local_address,
                    start,
                    end,
                    None,
                )?
                .into_iter()
                .filter(|(offset, _)| held.contains(offset)),
            );
        }
        Ok(leaves)
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IngressProofGroup<'a> {
    pub tx_id: H256,
    pub tx_index: usize,
    pub data_root: DataRoot,
    pub data_size: u64,
    pub proofs: Cow<'a, [IngressProof]>,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CoverageRuleError {
    #[error("chunk size must be nonzero")]
    InvalidChunkSize,
    #[error("transaction {tx_id:?} has more chunks than ingress proof ranges can encode")]
    ChunkCountTooLarge { tx_id: H256 },
    #[error("proof {proof_index} is for another data commitment")]
    ProofForAnotherCommitment { proof_index: usize },
    #[error("proof {proof_index} names another transaction")]
    ProofForAnotherTransaction { proof_index: usize },
    #[error("transaction {tx_id:?} has invalid data size {data_size}")]
    InvalidDataSize { tx_id: H256, data_size: u64 },
    #[error("proof {proof_index} has an invalid chunk range")]
    InvalidProofRange { proof_index: usize },
    #[error("transaction {tx_id:?}'s data commitment has no proof group")]
    MissingGroup { tx_id: H256 },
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
        signer: IrysAddress,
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

pub fn split_into_groups<'a>(
    proofs: &'a [IngressProof],
    txs: &[(H256, DataRoot, u64)],
    geometry: &Geometry,
    max_proofs_per_tx: usize,
) -> Result<Vec<IngressProofGroup<'a>>, CoverageRuleError> {
    let mut proof_cursor = 0_usize;
    let mut groups = Vec::with_capacity(txs.len());
    for (group_index, &(tx_id, data_root, data_size)) in txs.iter().enumerate() {
        let chunk_count = geometry
            .chunk_count(data_size)
            .map_err(|_| CoverageRuleError::InvalidDataSize { tx_id, data_size })?;
        let Some(first_proof) = proofs.get(proof_cursor) else {
            return Err(CoverageRuleError::MissingGroup { tx_id });
        };
        if first_proof.tx_id != tx_id {
            return Err(CoverageRuleError::ProofForAnotherTransaction {
                proof_index: proof_cursor,
            });
        }
        if first_proof.data_root != data_root || first_proof.data_size != data_size {
            return Err(CoverageRuleError::ProofForAnotherCommitment {
                proof_index: proof_cursor,
            });
        }

        let group_start = proof_cursor;
        while let Some(proof) = proofs.get(proof_cursor) {
            if proof.tx_id != tx_id {
                break;
            }
            if proof.data_root != data_root || proof.data_size != data_size {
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
        groups.push(IngressProofGroup {
            tx_id,
            tx_index: group_index,
            data_root,
            data_size,
            proofs: Cow::Borrowed(&proofs[group_start..proof_cursor]),
        });
    }

    if proof_cursor != proofs.len() {
        return Err(CoverageRuleError::ProofsAfterLastGroup {
            count: proofs.len() - proof_cursor,
        });
    }
    Ok(groups)
}

pub fn check_group_order(
    group_index: usize,
    group: &IngressProofGroup<'_>,
    signers: &[IrysAddress],
    max_proofs_per_signer: usize,
) -> Result<(), CoverageRuleError> {
    if signers.len() != group.proofs.len() {
        return Err(CoverageRuleError::SignerCountMismatch {
            expected: group.proofs.len(),
            actual: signers.len(),
        });
    }

    for proof_index in 1..group.proofs.len() {
        let previous = (&group.proofs[proof_index - 1], signers[proof_index - 1]);
        let current = (&group.proofs[proof_index], signers[proof_index]);
        if (current.0.chunk_start, current.1) <= (previous.0.chunk_start, previous.1) {
            return Err(CoverageRuleError::ProofsNotSorted {
                group_index,
                proof_index,
            });
        }
    }

    let mut ranges_by_signer = BTreeMap::<IrysAddress, Vec<(u32, u32, usize)>>::new();
    for (proof_index, (proof, signer)) in group.proofs.iter().zip(signers).enumerate() {
        ranges_by_signer.entry(*signer).or_default().push((
            proof.chunk_start,
            proof.chunk_end,
            proof_index,
        ));
    }
    for (signer, ranges) in &mut ranges_by_signer {
        if ranges.len() > max_proofs_per_signer {
            return Err(CoverageRuleError::TooManyProofsForSigner {
                group_index,
                signer: *signer,
                count: ranges.len(),
                limit: max_proofs_per_signer,
            });
        }
        ranges.sort_unstable();
        for adjacent in ranges.windows(2) {
            if adjacent[1].0 < adjacent[0].1 {
                return Err(CoverageRuleError::OverlappingProofsForSigner {
                    first_proof_index: adjacent[0].2,
                    second_proof_index: adjacent[1].2,
                });
            }
        }
    }

    Ok(())
}

pub fn ingress_proof_credit_order_key(signer: IrysAddress, tx_id: H256) -> [u8; 32] {
    let mut input = [0_u8; 52];
    input[..20].copy_from_slice(signer.as_slice());
    input[20..].copy_from_slice(&tx_id.0);
    irys_types::hash_sha256(&input)
}

pub(crate) fn coverage_segments(
    chunk_count: u32,
    group: &IngressProofGroup<'_>,
    slot_ranges: &[SlotRange],
) -> Vec<(u32, u32)> {
    if chunk_count == 0 {
        return Vec::new();
    }

    let mut boundaries = Vec::with_capacity(2 + group.proofs.len() * 2 + slot_ranges.len() * 2);
    boundaries.extend([0, chunk_count]);
    for proof in group.proofs.iter() {
        if proof.chunk_start <= chunk_count {
            boundaries.push(proof.chunk_start);
        }
        if proof.chunk_end <= chunk_count {
            boundaries.push(proof.chunk_end);
        }
    }
    for slot_range in slot_ranges {
        if slot_range.chunk_start <= chunk_count {
            boundaries.push(slot_range.chunk_start);
        }
        if slot_range.chunk_end <= chunk_count {
            boundaries.push(slot_range.chunk_end);
        }
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
        .windows(2)
        .filter_map(|bounds| (bounds[0] < bounds[1]).then_some((bounds[0], bounds[1])))
        .collect()
}

pub fn credit_tx(
    tx_id: H256,
    data_size: u64,
    chunk_size: u64,
    group: &IngressProofGroup<'_>,
    signers: &[IrysAddress],
    slot_ranges: &[SlotRange],
    slot_assignees: &[BTreeSet<IrysAddress>],
    requirement: &CoverageRequirement,
) -> Result<Vec<u64>, CoverageRuleError> {
    if chunk_size == 0 {
        return Err(CoverageRuleError::InvalidChunkSize);
    }
    if signers.len() != group.proofs.len() {
        return Err(CoverageRuleError::SignerCountMismatch {
            expected: group.proofs.len(),
            actual: signers.len(),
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

    let chunk_count = u32::try_from(data_size.div_ceil(chunk_size))
        .map_err(|_| CoverageRuleError::ChunkCountTooLarge { tx_id })?;
    let credit_keys = signers
        .iter()
        .map(|&signer| ingress_proof_credit_order_key(signer, tx_id))
        .collect::<Vec<_>>();
    let mut credit_order = (0..group.proofs.len()).collect::<Vec<_>>();
    credit_order.sort_unstable_by_key(|&proof_index| {
        let proof = &group.proofs[proof_index];
        (
            Reverse(proof.chunk_end - proof.chunk_start),
            credit_keys[proof_index],
            proof_index,
        )
    });
    let mut eligible_by_slot = Vec::with_capacity(slot_ranges.len());
    for (slot_offset, (slot_range, assignees)) in slot_ranges.iter().zip(slot_assignees).enumerate()
    {
        let eligible = credit_order
            .iter()
            .copied()
            .filter(|&proof_index| {
                let proof = &group.proofs[proof_index];
                assignees.contains(&signers[proof_index])
                    && proof.chunk_start <= slot_range.chunk_start
                    && proof.chunk_end >= slot_range.chunk_end
            })
            .collect::<Vec<_>>();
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

    let mut credited_bytes = vec![0_u64; group.proofs.len()];
    let mut next_slot_offset = 0_usize;
    for (chunk_start, chunk_end) in coverage_segments(chunk_count, group, slot_ranges) {
        let covering_count = group
            .proofs
            .iter()
            .filter(|proof| proof.chunk_start <= chunk_start && proof.chunk_end >= chunk_end)
            .count();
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
        let mut selected = Vec::with_capacity(requirement.required_count);
        let mut is_selected = vec![false; group.proofs.len()];
        if let Some(slot_offset) = slot_offset {
            for &proof_index in eligible_by_slot[slot_offset]
                .iter()
                .take(requirement.required_assignee_counts[slot_offset])
            {
                selected.push(proof_index);
                is_selected[proof_index] = true;
            }
        }

        for &proof_index in &credit_order {
            let proof = &group.proofs[proof_index];
            if selected.len() == requirement.required_count {
                break;
            }
            if !is_selected[proof_index]
                && proof.chunk_start <= chunk_start
                && proof.chunk_end >= chunk_end
            {
                selected.push(proof_index);
                is_selected[proof_index] = true;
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
        for proof_index in selected {
            credited_bytes[proof_index] = credited_bytes[proof_index]
                .checked_add(segment_bytes)
                .ok_or(CoverageRuleError::CreditOverflow)?;
        }
    }

    Ok(credited_bytes)
}

pub fn check_no_idle_proofs(
    group_index: usize,
    credited_bytes: &[u64],
) -> Result<(), CoverageRuleError> {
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

pub fn coverage_rewards(
    credited_bytes: &[u64],
    required_count: usize,
    data_size: u64,
    pool: U256,
) -> eyre::Result<Vec<U256>> {
    let expected_bytes = u128::try_from(required_count)?
        .checked_mul(u128::from(data_size))
        .ok_or_else(|| eyre::eyre!("required credited byte total overflow"))?;
    eyre::ensure!(
        expected_bytes > 0,
        "required credited byte total must be nonzero"
    );
    let actual_bytes = credited_bytes.iter().try_fold(0_u128, |sum, &bytes| {
        sum.checked_add(u128::from(bytes))
            .ok_or_else(|| eyre::eyre!("credited byte total overflow"))
    })?;
    eyre::ensure!(
        actual_bytes == expected_bytes,
        "credited bytes total {actual_bytes} does not equal required total {expected_bytes}"
    );

    let denominator = U256::from(expected_bytes);
    let mut rewards = Vec::with_capacity(credited_bytes.len());
    let mut allocated = U256::from(0);
    for &bytes in credited_bytes {
        let reward = pool
            .checked_mul(U256::from(bytes))
            .ok_or_else(|| eyre::eyre!("ingress reward multiplication overflow"))?
            / denominator;
        allocated = allocated
            .checked_add(reward)
            .ok_or_else(|| eyre::eyre!("ingress reward sum overflow"))?;
        rewards.push(reward);
    }

    let remainder = pool
        .checked_sub(allocated)
        .ok_or_else(|| eyre::eyre!("ingress reward allocation exceeds the pool"))?;
    // The remainder is less than one base unit per credited proof. It goes to the
    // first credited proof in list order (chunk_start, signer) on purpose: a fixed
    // rule that producer and validators derive the same way.
    let first_credited = credited_bytes
        .iter()
        .position(|&bytes| bytes > 0)
        .ok_or_else(|| eyre::eyre!("at least one proof must receive credit"))?;
    rewards[first_credited] = rewards[first_credited]
        .checked_add(remainder)
        .ok_or_else(|| eyre::eyre!("ingress reward remainder overflow"))?;
    let total = rewards
        .iter()
        .try_fold(U256::from(0), |sum, reward| -> eyre::Result<U256> {
            sum.checked_add(*reward)
                .ok_or_else(|| eyre::eyre!("total ingress reward overflow"))
        })?;
    eyre::ensure!(total == pool, "ingress rewards do not sum to the pool");
    Ok(rewards)
}

#[cfg(test)]
mod tests {
    use std::cmp::Reverse;
    use std::collections::BTreeSet;
    use std::sync::{Arc, RwLock};

    use irys_domain::{EpochSnapshot, StorageModule, StorageModuleInfo, StorageModulesReadGuard};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{
        Config, DataLedger, DataRoot, H256, IngressProof, IrysAddress, NodeConfig,
        PartitionChunkOffset, U256, ingress::IngressProofV2, partition::PartitionAssignment,
        partition_chunk_offset_ie,
    };
    use proptest::prelude::*;

    use super::{
        CoverageRequirement, CoverageRuleError, IngressProofGroup, SlotRange, check_group_order,
        check_no_idle_proofs, coverage_rewards, coverage_segments, credit_tx,
        ingress_proof_credit_order_key, live_submit_modules, required_coverage,
        touched_slot_ranges,
    };

    fn split_test_groups<'a>(
        proofs: &'a [IngressProof],
        txs: &[(H256, DataRoot, u64)],
        max: usize,
    ) -> Result<Vec<IngressProofGroup<'a>>, CoverageRuleError> {
        super::split_into_groups(
            proofs,
            txs,
            &irys_types::data_tree::Geometry::new(1, 1).unwrap(),
            max,
        )
    }

    fn data_root(value: u8) -> DataRoot {
        DataRoot(H256::repeat_byte(value))
    }

    fn proof(
        data_root: DataRoot,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
    ) -> IngressProof {
        IngressProof::V2(IngressProofV2 {
            signature: Default::default(),
            tx_id: H256::zero(),
            data_root,
            data_size,
            chunk_start,
            chunk_end,
            ingress_root: irys_types::IngressRoot(H256::repeat_byte(17)),
            chain_id: 1,
            anchor: H256::repeat_byte(18),
        })
    }

    fn proof_for_tx(
        tx_id: H256,
        data_root: DataRoot,
        data_size: u64,
        chunk_start: u32,
        chunk_end: u32,
    ) -> IngressProof {
        let mut proof = proof(data_root, data_size, chunk_start, chunk_end);
        proof.tx_id = tx_id;
        proof
    }

    fn address(value: u8) -> IrysAddress {
        IrysAddress::from([value; 20])
    }

    fn addresses(values: &[IrysAddress]) -> BTreeSet<IrysAddress> {
        values.iter().copied().collect()
    }

    fn group(proofs: &[IngressProof]) -> IngressProofGroup<'_> {
        IngressProofGroup {
            tx_id: H256::zero(),
            tx_index: 0,
            data_root: data_root(1),
            data_size: 10,
            proofs: proofs.into(),
        }
    }

    #[test]
    fn live_submit_modules_treat_unknown_future_slots_as_live() -> eyre::Result<()> {
        let temp = TempDirBuilder::new().prefix("future-submit-slot").build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = temp.path().to_path_buf();
        node_config.consensus.get_mut().num_chunks_in_partition = 10;
        let config = Config::new_with_random_peer_id(node_config);
        let mut built = Vec::new();
        for (id, slot_index) in [(0, 0), (1, 3)] {
            built.push(Arc::new(StorageModule::new(
                &StorageModuleInfo {
                    id,
                    partition_assignment: Some(PartitionAssignment {
                        partition_hash: H256::random(),
                        miner_address: config.node_config.miner_address(),
                        ledger_id: Some(DataLedger::Submit.into()),
                        slot_index: Some(slot_index),
                        packing: irys_types::partition_packing::PartitionPacking::legacy(
                            &config.consensus,
                        ),
                    }),
                    submodules: vec![(
                        partition_chunk_offset_ie!(0, 10),
                        format!("chunks_{id}").into(),
                    )],
                },
                &config,
            )?));
        }
        let modules = StorageModulesReadGuard::new(Arc::new(RwLock::new(built)));
        assert_eq!(
            live_submit_modules(&modules, &EpochSnapshot::default()).len(),
            2
        );
        let mut snapshot = EpochSnapshot::default();
        snapshot.ledgers[DataLedger::Submit].allocate_slots(2, 0);
        snapshot.ledgers.expire_partitions(
            1_000_000,
            irys_types::hardfork_config::ForBlock::inactive(),
            |_| 0,
            config.consensus.num_chunks_in_partition,
        );
        let live = live_submit_modules(&modules, &snapshot);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].partition_assignment().unwrap().slot_index, Some(3));
        Ok(())
    }

    fn two_slot_ranges() -> Vec<SlotRange> {
        touched_slot_ranges(25, 10, 10)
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
    fn required_coverage_clamps_per_slot() {
        let a = address(1);
        let b = address(2);
        assert_eq!(
            required_coverage(
                3,
                2,
                &[addresses(&[a]), addresses(&[a, b]), BTreeSet::new()]
            ),
            CoverageRequirement {
                required_count: 3,
                required_assignee_counts: vec![1, 2, 0],
            }
        );
        assert_eq!(
            required_coverage(1, 2, &[addresses(&[a, b])]),
            CoverageRequirement {
                required_count: 1,
                required_assignee_counts: vec![1],
            }
        );
    }

    #[test]
    fn wider_assignee_proof_meets_the_assignee_rule() {
        let a = address(1);
        let m = address(2);
        let proofs = vec![
            proof(data_root(1), 10, 0, 5),
            proof(data_root(1), 10, 0, 10),
        ];
        let credited = credit_tx(
            H256::repeat_byte(1),
            10,
            1,
            &group(&proofs),
            &[a, m],
            &two_slot_ranges(),
            &[addresses(&[a]), addresses(&[m])],
            &CoverageRequirement {
                required_count: 1,
                required_assignee_counts: vec![1, 1],
            },
        )
        .unwrap();
        assert_eq!(credited, vec![5, 5]);
    }

    #[test]
    fn assignee_priority_applies_only_in_its_own_slot() {
        let a = address(1);
        let m = address(3);
        let x = address(2);
        let tx_id = H256::repeat_byte(1);
        let key_a = ingress_proof_credit_order_key(a, tx_id);
        let key_m = ingress_proof_credit_order_key(m, tx_id);
        let key_x = ingress_proof_credit_order_key(x, tx_id);
        assert!(key_x < key_m);
        assert!(key_m < key_a);
        let proofs = vec![
            proof(data_root(1), 10, 0, 5),
            proof(data_root(1), 10, 0, 10),
            proof(data_root(1), 10, 0, 10),
        ];
        let credited = credit_tx(
            tx_id,
            10,
            1,
            &group(&proofs),
            &[a, m, x],
            &two_slot_ranges(),
            &[addresses(&[a]), addresses(&[m])],
            &CoverageRequirement {
                required_count: 2,
                required_assignee_counts: vec![1, 1],
            },
        )
        .unwrap();

        assert_eq!(credited, vec![5, 5, 10]);
    }

    #[test]
    fn assignee_proof_not_containing_the_slot_does_not_count() {
        let m = address(2);
        let x = address(3);
        let proofs = vec![
            proof(data_root(1), 10, 6, 10),
            proof(data_root(1), 10, 0, 10),
        ];
        assert_eq!(
            credit_tx(
                H256::repeat_byte(1),
                10,
                1,
                &group(&proofs),
                &[m, x],
                &two_slot_ranges(),
                &[BTreeSet::new(), addresses(&[m])],
                &CoverageRequirement {
                    required_count: 1,
                    required_assignee_counts: vec![0, 1],
                },
            ),
            Err(CoverageRuleError::AssigneeRuleNotMet {
                slot_index: 3,
                found: 0,
                required: 1,
            })
        );
    }

    #[test]
    fn non_assignee_does_not_count() {
        let m = address(2);
        let x = address(3);
        let proofs = vec![proof(data_root(1), 10, 0, 10)];
        assert_eq!(
            credit_tx(
                H256::repeat_byte(1),
                10,
                1,
                &group(&proofs),
                &[x],
                &two_slot_ranges(),
                &[BTreeSet::new(), addresses(&[m])],
                &CoverageRequirement {
                    required_count: 1,
                    required_assignee_counts: vec![0, 1],
                },
            ),
            Err(CoverageRuleError::AssigneeRuleNotMet {
                slot_index: 3,
                found: 0,
                required: 1,
            })
        );
    }

    #[test]
    fn one_proof_counts_for_two_slots() {
        let m = address(2);
        let proofs = vec![proof(data_root(1), 10, 0, 10)];
        let credited = credit_tx(
            H256::repeat_byte(1),
            10,
            1,
            &group(&proofs),
            &[m],
            &two_slot_ranges(),
            &[addresses(&[m]), addresses(&[m])],
            &CoverageRequirement {
                required_count: 1,
                required_assignee_counts: vec![1, 1],
            },
        )
        .unwrap();
        assert_eq!(credited, vec![10]);
    }

    #[test]
    fn chunk_under_covered_reports_first_chunk() {
        let a = address(1);
        let b = address(2);
        let proofs = vec![
            proof(data_root(1), 10, 0, 10),
            proof(data_root(1), 10, 0, 7),
        ];
        assert_eq!(
            credit_tx(
                H256::repeat_byte(1),
                10,
                1,
                &group(&proofs),
                &[a, b],
                &touched_slot_ranges(0, 10, 10),
                &[BTreeSet::new()],
                &CoverageRequirement {
                    required_count: 2,
                    required_assignee_counts: vec![0],
                },
            ),
            Err(CoverageRuleError::ChunkUnderCovered {
                chunk_index: 7,
                found: 1,
                required: 2,
            })
        );
    }

    #[test]
    fn credit_takes_assignees_first_then_credit_order() {
        let m = address(10);
        let x = address(20);
        let y = address(21);
        let tx_id = H256::repeat_byte(6);
        let proofs = vec![
            proof(data_root(1), 10, 0, 10),
            proof(data_root(1), 10, 0, 10),
            proof(data_root(1), 10, 0, 10),
        ];
        let credited = credit_tx(
            tx_id,
            10,
            1,
            &group(&proofs),
            &[m, x, y],
            &touched_slot_ranges(30, 10, 10),
            &[addresses(&[m])],
            &CoverageRequirement {
                required_count: 2,
                required_assignee_counts: vec![1],
            },
        )
        .unwrap();
        assert_eq!(credited, vec![10, 10, 0]);
    }

    #[test]
    fn credit_order_key_is_consensus_pinned() {
        assert_eq!(
            ingress_proof_credit_order_key(address(42), H256::repeat_byte(99)),
            [
                0xae, 0x7c, 0x40, 0x05, 0x78, 0x67, 0x74, 0x08, 0xb1, 0x28, 0x96, 0x3a, 0x0b, 0x6a,
                0xd9, 0x10, 0x6a, 0xe9, 0x70, 0x62, 0xa1, 0x00, 0xb2, 0x8c, 0xba, 0xa2, 0xad, 0x8f,
                0x84, 0x84, 0x2f, 0x7f,
            ]
        );
    }

    #[test]
    fn widest_proof_prevents_an_adjacent_narrow_proof_from_receiving_credit() {
        let tx_id = H256::repeat_byte(7);
        let first = address(30);
        let second = address(31);
        let (high_ranked, low_ranked) = if ingress_proof_credit_order_key(first, tx_id)
            < ingress_proof_credit_order_key(second, tx_id)
        {
            (first, second)
        } else {
            (second, first)
        };
        let proofs = vec![
            proof(data_root(1), 10, 0, 10),
            proof(data_root(1), 10, 0, 1),
        ];
        let credited = credit_tx(
            tx_id,
            10,
            1,
            &group(&proofs),
            &[low_ranked, high_ranked],
            &touched_slot_ranges(0, 10, 10),
            &[BTreeSet::new()],
            &CoverageRequirement {
                required_count: 1,
                required_assignee_counts: vec![0],
            },
        )
        .unwrap();

        assert_eq!(credited, vec![10, 0]);
        assert_eq!(
            check_no_idle_proofs(0, &credited),
            Err(CoverageRuleError::IdleProof {
                group_index: 0,
                proof_index: 1,
            })
        );
    }

    #[test]
    fn widest_eligible_assignee_proof_receives_credit_first() {
        let tx_id = H256::repeat_byte(8);
        let first = address(32);
        let second = address(33);
        let (high_ranked, low_ranked) = if ingress_proof_credit_order_key(first, tx_id)
            < ingress_proof_credit_order_key(second, tx_id)
        {
            (first, second)
        } else {
            (second, first)
        };
        let proofs = vec![
            proof(data_root(1), 10, 0, 10),
            proof(data_root(1), 10, 0, 2),
        ];
        let signers = [low_ranked, high_ranked];
        let ranges = touched_slot_ranges(8, 10, 10);
        let credited = credit_tx(
            tx_id,
            10,
            1,
            &group(&proofs),
            &signers,
            &ranges,
            &[addresses(&signers), BTreeSet::new()],
            &CoverageRequirement {
                required_count: 1,
                required_assignee_counts: vec![1, 0],
            },
        )
        .unwrap();

        assert_eq!(credited, vec![10, 0]);
    }

    #[test]
    fn narrow_proof_receives_credit_where_wide_coverage_is_below_required() {
        let proofs = vec![
            proof(data_root(1), 10, 0, 10),
            proof(data_root(1), 10, 0, 7),
            proof(data_root(1), 10, 7, 10),
        ];
        let credited = credit_tx(
            H256::repeat_byte(9),
            10,
            1,
            &group(&proofs),
            &[address(34), address(35), address(36)],
            &touched_slot_ranges(0, 10, 10),
            &[BTreeSet::new()],
            &CoverageRequirement {
                required_count: 2,
                required_assignee_counts: vec![0],
            },
        )
        .unwrap();

        assert_eq!(credited, vec![10, 7, 3]);
    }

    fn rotating_tx_ids(x: IrysAddress, y: IrysAddress) -> (H256, H256) {
        let first = H256::repeat_byte(0);
        let first_order =
            ingress_proof_credit_order_key(x, first) < ingress_proof_credit_order_key(y, first);
        let second = (1..=u8::MAX)
            .map(H256::repeat_byte)
            .find(|&tx_id| {
                (ingress_proof_credit_order_key(x, tx_id)
                    < ingress_proof_credit_order_key(y, tx_id))
                    != first_order
            })
            .expect("credit order must rotate in the deterministic test inputs");
        (first, second)
    }

    #[test]
    fn equal_widths_fall_back_to_credit_key() {
        let x = address(20);
        let y = address(21);
        let (first_tx_id, second_tx_id) = rotating_tx_ids(x, y);
        let proofs = vec![
            proof(data_root(1), 10, 0, 10),
            proof(data_root(1), 10, 0, 10),
        ];
        let group = group(&proofs);
        let ranges = touched_slot_ranges(0, 10, 10);
        let requirement = CoverageRequirement {
            required_count: 1,
            required_assignee_counts: vec![0],
        };
        let first = credit_tx(
            first_tx_id,
            10,
            1,
            &group,
            &[x, y],
            &ranges,
            &[BTreeSet::new()],
            &requirement,
        )
        .unwrap();
        let second = credit_tx(
            second_tx_id,
            10,
            1,
            &group,
            &[x, y],
            &ranges,
            &[BTreeSet::new()],
            &requirement,
        )
        .unwrap();
        assert_ne!(first, second);
    }

    #[test]
    fn credited_bytes_sum_to_required_times_size_with_short_last_chunk() {
        let proofs = vec![proof(data_root(1), 10, 0, 3), proof(data_root(1), 10, 0, 3)];
        let credited = credit_tx(
            H256::repeat_byte(1),
            10,
            4,
            &group(&proofs),
            &[address(1), address(2)],
            &touched_slot_ranges(0, 3, 10),
            &[BTreeSet::new()],
            &CoverageRequirement {
                required_count: 2,
                required_assignee_counts: vec![0],
            },
        )
        .unwrap();
        assert_eq!(credited.iter().sum::<u64>(), 20);
    }

    #[test]
    fn proof_credited_only_in_second_tx_is_not_idle() {
        let x = address(20);
        let y = address(21);
        let proofs = vec![
            proof(data_root(1), 10, 0, 10),
            proof(data_root(1), 10, 5, 10),
        ];
        let group = group(&proofs);
        let first_ranges = touched_slot_ranges(30, 10, 10);
        let second_ranges = touched_slot_ranges(25, 10, 10);
        let first = credit_tx(
            H256::repeat_byte(1),
            10,
            1,
            &group,
            &[x, y],
            &first_ranges,
            &[addresses(&[x])],
            &CoverageRequirement {
                required_count: 1,
                required_assignee_counts: vec![1],
            },
        )
        .unwrap();
        let second = credit_tx(
            H256::repeat_byte(2),
            10,
            1,
            &group,
            &[x, y],
            &second_ranges,
            &[addresses(&[x]), addresses(&[y])],
            &CoverageRequirement {
                required_count: 1,
                required_assignee_counts: vec![1, 1],
            },
        )
        .unwrap();
        assert_eq!(first_ranges.len(), 1);
        assert_eq!(second_ranges.len(), 2);
        assert_eq!(first, vec![10, 0]);
        assert_eq!(second, vec![5, 5]);
        assert_eq!(
            check_no_idle_proofs(0, &first),
            Err(CoverageRuleError::IdleProof {
                group_index: 0,
                proof_index: 1,
            })
        );
        check_no_idle_proofs(0, &second).unwrap();
    }

    #[test]
    fn groups_follow_first_tx_order() {
        let first_root = data_root(2);
        let second_root = data_root(1);
        let proofs = vec![
            proof_for_tx(H256::repeat_byte(1), first_root, 10, 0, 10),
            proof_for_tx(H256::repeat_byte(2), second_root, 20, 0, 10),
            proof_for_tx(H256::repeat_byte(3), first_root, 10, 0, 10),
        ];
        let groups = split_test_groups(
            &proofs,
            &[
                (H256::repeat_byte(1), first_root, 10),
                (H256::repeat_byte(2), second_root, 20),
                (H256::repeat_byte(3), first_root, 10),
            ],
            80,
        )
        .unwrap();
        assert_eq!(groups.len(), 3);
        assert_eq!(groups[0].data_root, first_root);
        assert_eq!(groups[0].tx_index, 0);
        assert_eq!(groups[1].data_root, second_root);
        assert_eq!(groups[1].tx_index, 1);
        assert_eq!(groups[2].tx_index, 2);
    }

    #[test]
    fn repeated_group_is_rejected() {
        let first_root = data_root(1);
        let second_root = data_root(2);
        let proofs = vec![
            proof_for_tx(H256::repeat_byte(1), first_root, 10, 0, 10),
            proof_for_tx(H256::repeat_byte(2), second_root, 10, 0, 10),
            proof_for_tx(H256::repeat_byte(1), first_root, 10, 0, 10),
        ];
        assert_eq!(
            split_test_groups(
                &proofs,
                &[
                    (H256::repeat_byte(1), first_root, 10),
                    (H256::repeat_byte(2), second_root, 10),
                ],
                80,
            ),
            Err(CoverageRuleError::ProofsAfterLastGroup { count: 1 })
        );
    }

    #[test]
    fn missing_group_is_rejected() {
        let first_root = data_root(1);
        let second_root = data_root(2);
        let proofs = vec![proof_for_tx(H256::repeat_byte(1), first_root, 10, 0, 10)];
        assert_eq!(
            split_test_groups(
                &proofs,
                &[
                    (H256::repeat_byte(1), first_root, 10),
                    (H256::repeat_byte(2), second_root, 10),
                ],
                80,
            ),
            Err(CoverageRuleError::MissingGroup {
                tx_id: H256::repeat_byte(2),
            })
        );
    }

    #[test]
    fn proof_of_another_commitment_is_rejected() {
        let proofs = vec![proof_for_tx(H256::repeat_byte(1), data_root(2), 10, 0, 10)];
        assert_eq!(
            split_test_groups(&proofs, &[(H256::repeat_byte(1), data_root(1), 10)], 80,),
            Err(CoverageRuleError::ProofForAnotherCommitment { proof_index: 0 })
        );
    }

    #[test]
    fn proofs_after_last_group_are_rejected() {
        let root = data_root(1);
        let proofs = vec![
            proof_for_tx(H256::repeat_byte(1), root, 10, 0, 10),
            proof_for_tx(H256::repeat_byte(2), data_root(2), 10, 0, 10),
        ];
        assert_eq!(
            split_test_groups(&proofs, &[(H256::repeat_byte(1), root, 10)], 80,),
            Err(CoverageRuleError::ProofsAfterLastGroup { count: 1 })
        );
    }

    #[test]
    fn group_of_limit_accepted_one_more_rejected() {
        let root = data_root(1);
        let at_limit = (0..80)
            .map(|_| proof_for_tx(H256::repeat_byte(1), root, 10, 0, 10))
            .collect::<Vec<_>>();
        assert_eq!(
            split_test_groups(&at_limit, &[(H256::repeat_byte(1), root, 10)], 80,).unwrap()[0]
                .proofs
                .len(),
            80
        );
        let over_limit = (0..81)
            .map(|_| proof_for_tx(H256::repeat_byte(1), root, 10, 0, 10))
            .collect::<Vec<_>>();
        assert_eq!(
            split_test_groups(&over_limit, &[(H256::repeat_byte(1), root, 10)], 80,),
            Err(CoverageRuleError::GroupTooLarge {
                group_index: 0,
                actual: 81,
                limit: 80,
            })
        );
    }

    #[test]
    fn two_txs_with_one_commitment_have_independent_groups() {
        let root = data_root(1);
        let proofs = vec![
            proof_for_tx(H256::repeat_byte(1), root, 10, 0, 10),
            proof_for_tx(H256::repeat_byte(2), root, 10, 0, 10),
        ];
        let groups = split_test_groups(
            &proofs,
            &[
                (H256::repeat_byte(1), root, 10),
                (H256::repeat_byte(2), root, 10),
            ],
            80,
        )
        .unwrap();
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].tx_index, 0);
        assert_eq!(groups[1].tx_index, 1);
    }

    #[test]
    fn unsorted_group_is_rejected() {
        let proofs = vec![
            proof(data_root(1), 10, 5, 10),
            proof(data_root(1), 10, 0, 5),
        ];
        assert_eq!(
            check_group_order(7, &group(&proofs), &[address(1), address(2)], 8),
            Err(CoverageRuleError::ProofsNotSorted {
                group_index: 7,
                proof_index: 1,
            })
        );
    }

    #[test]
    fn equal_start_sorted_by_signer_is_accepted() {
        let proofs = vec![
            proof(data_root(1), 10, 0, 5),
            proof(data_root(1), 10, 0, 10),
        ];
        check_group_order(0, &group(&proofs), &[address(1), address(2)], 8).unwrap();
    }

    #[test]
    fn overlapping_proofs_of_one_signer_are_rejected() {
        let signer = address(1);
        let proofs = vec![
            proof(data_root(1), 10, 0, 6),
            proof(data_root(1), 10, 5, 10),
        ];
        assert_eq!(
            check_group_order(0, &group(&proofs), &[signer, signer], 8),
            Err(CoverageRuleError::OverlappingProofsForSigner {
                first_proof_index: 0,
                second_proof_index: 1,
            })
        );
    }

    #[test]
    fn signer_proof_cap_is_enforced_per_group() {
        let signer = address(1);
        let proofs = (0..9)
            .map(|chunk_start| proof(data_root(1), 10, chunk_start, chunk_start + 1))
            .collect::<Vec<_>>();

        assert_eq!(
            check_group_order(0, &group(&proofs), &[signer; 9], 8),
            Err(CoverageRuleError::TooManyProofsForSigner {
                group_index: 0,
                signer,
                count: 9,
                limit: 8,
            })
        );
    }

    #[test]
    fn signer_proof_cap_accepts_exactly_the_limit() {
        let signer = address(1);
        let proofs = (0..8)
            .map(|chunk_start| proof(data_root(1), 10, chunk_start, chunk_start + 1))
            .collect::<Vec<_>>();

        check_group_order(0, &group(&proofs), &[signer; 8], 8).unwrap();
    }

    #[test]
    fn signer_proof_cap_counts_each_signer_separately() {
        let first = address(1);
        let second = address(2);
        let mut proofs = Vec::new();
        let mut signers = Vec::new();
        for chunk_start in 0..8 {
            proofs.push(proof(data_root(1), 10, chunk_start, chunk_start + 1));
            signers.push(first);
            proofs.push(proof(data_root(1), 10, chunk_start, chunk_start + 1));
            signers.push(second);
        }

        check_group_order(0, &group(&proofs), &signers, 8).unwrap();
    }

    #[test]
    fn rewards_sum_to_pool_and_remainder_goes_to_first_credited() {
        assert_eq!(
            coverage_rewards(&[0, 7, 13], 2, 10, U256::from(101)).unwrap(),
            vec![U256::from(0), U256::from(36), U256::from(65)]
        );
    }

    #[test]
    fn whole_range_proofs_give_the_equal_split() {
        assert_eq!(
            coverage_rewards(&[10, 10], 2, 10, U256::from(100)).unwrap(),
            vec![U256::from(50), U256::from(50)]
        );
    }

    #[test]
    fn credit_of_max_size_tx_is_segment_based() {
        let chunk_count = 20_971_520_u32;
        let data_size = u64::from(chunk_count);
        let mut proofs = Vec::with_capacity(80);
        for proof_index in 0..80_u32 {
            let (chunk_start, chunk_end) = if proof_index < 10 {
                (0, chunk_count)
            } else {
                (proof_index, chunk_count - proof_index)
            };
            proofs.push(proof(data_root(1), data_size, chunk_start, chunk_end));
        }
        let signers = (1..=80).map(address).collect::<Vec<_>>();
        let group = IngressProofGroup {
            tx_id: H256::repeat_byte(1),
            tx_index: 0,
            data_root: data_root(1),
            data_size,
            proofs: proofs.as_slice().into(),
        };
        let ranges = touched_slot_ranges(0, chunk_count, 14_500_000);
        let requirement = CoverageRequirement {
            required_count: 10,
            required_assignee_counts: vec![0; ranges.len()],
        };
        let credited = credit_tx(
            H256::repeat_byte(1),
            data_size,
            1,
            &group,
            &signers,
            &ranges,
            &vec![BTreeSet::new(); ranges.len()],
            &requirement,
        )
        .unwrap();
        assert_eq!(credited.iter().sum::<u64>(), data_size * 10);
        assert!(coverage_segments(chunk_count, &group, &ranges).len() <= 2 * 80 + 3);
    }

    proptest! {
        #[test]
        fn credit_tx_conserves_bytes(
            chunk_count in 2_u32..40,
            required_count in 1_usize..6,
            split_seed in any::<u32>(),
            extra_ranges in proptest::collection::vec((0_u32..40, 0_u32..40), 0..6),
            tx_byte in any::<u8>(),
            assignee_seed in any::<u8>(),
            chunk_size in 1_u64..8,
            last_chunk_seed in any::<u64>(),
        ) {
            let last_chunk_bytes = last_chunk_seed % chunk_size + 1;
            let data_size = u64::from(chunk_count - 1) * chunk_size + last_chunk_bytes;
            let mut entries = Vec::new();
            for layer in 0..required_count {
                let layer = u32::try_from(layer).unwrap();
                let split = split_seed.wrapping_add(layer.wrapping_mul(17))
                    % (chunk_count - 1)
                    + 1;
                for (chunk_start, chunk_end) in [(0, split), (split, chunk_count)] {
                    let signer = address(u8::try_from(entries.len() + 1).unwrap());
                    entries.push((
                        proof(data_root(1), data_size, chunk_start, chunk_end),
                        signer,
                    ));
                }
            }
            for (index, (first, second)) in extra_ranges.into_iter().enumerate() {
                let first = first % chunk_count;
                let second = second % chunk_count;
                let chunk_start = first.min(second);
                let chunk_end = first.max(second) + 1;
                entries.push((
                    proof(data_root(1), data_size, chunk_start, chunk_end),
                    address(u8::try_from(required_count * 2 + index + 1).unwrap()),
                ));
            }
            entries.sort_by_key(|(proof, signer)| (proof.chunk_start, *signer));
            let (proofs, signers): (Vec<_>, Vec<_>) = entries.into_iter().unzip();
            let group = IngressProofGroup {
                tx_id: H256::repeat_byte(1),
                tx_index: 0,
                data_root: data_root(1),
                data_size,
                proofs: proofs.as_slice().into(),
            };
            let ranges = touched_slot_ranges(0, chunk_count, 10);
            let slot_assignees = ranges.iter().enumerate()
                .map(|(slot_offset, _)| {
                    signers.iter().enumerate()
                        .filter_map(|(proof_index, &signer)| {
                            let selection = proof_index
                                .wrapping_add(slot_offset)
                                .wrapping_add(usize::from(assignee_seed));
                            (selection % 3 != 0).then_some(signer)
                        })
                        .collect::<BTreeSet<_>>()
                })
                .collect::<Vec<_>>();
            let required_assignee_counts = ranges.iter().zip(&slot_assignees)
                .map(|(slot_range, assignees)| {
                    group.proofs.iter().zip(&signers)
                        .filter(|(proof, signer)| {
                            assignees.contains(*signer)
                                && proof.chunk_start <= slot_range.chunk_start
                                && proof.chunk_end >= slot_range.chunk_end
                        })
                        .count()
                        .min(required_count)
                })
                .collect::<Vec<_>>();
            let requirement = CoverageRequirement {
                required_count,
                required_assignee_counts,
            };
            let tx_id = H256::repeat_byte(tx_byte);
            let credited = credit_tx(
                tx_id,
                data_size,
                chunk_size,
                &group,
                &signers,
                &ranges,
                &slot_assignees,
                &requirement,
            ).unwrap();

            let credit_keys = signers.iter()
                .map(|&signer| ingress_proof_credit_order_key(signer, tx_id))
                .collect::<Vec<_>>();
            let mut expected = vec![0_u64; group.proofs.len()];
            for chunk_index in 0..chunk_count {
                let slot_offset = ranges.iter()
                    .position(|range| {
                        range.chunk_start <= chunk_index && chunk_index < range.chunk_end
                    })
                    .unwrap();
                let slot_range = ranges[slot_offset];
                let mut eligible_assignees = group.proofs.iter().enumerate()
                    .filter_map(|(proof_index, proof)| {
                        (slot_assignees[slot_offset].contains(&signers[proof_index])
                            && proof.chunk_start <= slot_range.chunk_start
                            && proof.chunk_end >= slot_range.chunk_end)
                            .then_some(proof_index)
                    })
                    .collect::<Vec<_>>();
                eligible_assignees.sort_unstable_by_key(|&proof_index| {
                    let proof = &group.proofs[proof_index];
                    (
                        Reverse(proof.chunk_end - proof.chunk_start),
                        credit_keys[proof_index],
                        proof_index,
                    )
                });
                let mut selected = eligible_assignees.into_iter()
                    .take(requirement.required_assignee_counts[slot_offset])
                    .collect::<Vec<_>>();

                let mut covering = group.proofs.iter().enumerate()
                    .filter_map(|(proof_index, proof)| {
                        (proof.chunk_start <= chunk_index && chunk_index < proof.chunk_end)
                            .then_some(proof_index)
                    })
                    .collect::<Vec<_>>();
                covering.sort_unstable_by_key(|&proof_index| {
                    let proof = &group.proofs[proof_index];
                    (
                        Reverse(proof.chunk_end - proof.chunk_start),
                        credit_keys[proof_index],
                        proof_index,
                    )
                });
                for proof_index in covering {
                    if selected.len() == required_count {
                        break;
                    }
                    if !selected.contains(&proof_index) {
                        selected.push(proof_index);
                    }
                }
                prop_assert_eq!(selected.len(), required_count);

                let chunk_start_byte = u64::from(chunk_index) * chunk_size;
                let chunk_end_byte = (u64::from(chunk_index + 1) * chunk_size).min(data_size);
                let chunk_bytes = chunk_end_byte - chunk_start_byte;
                for proof_index in selected {
                    expected[proof_index] += chunk_bytes;
                }
            }

            prop_assert_eq!(
                credited.iter().sum::<u64>(),
                u64::try_from(required_count).unwrap() * data_size
            );
            prop_assert_eq!(credited, expected);
        }
    }
}
