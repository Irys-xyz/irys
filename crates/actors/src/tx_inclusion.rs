//! Submit-ledger inclusion lookups for consensus and node-local callers.
//!
//! Consensus callers resolve a tx's start offset on the candidate's own branch.
//! Node-local chunk ingress and cache pruning resolve the range on the node's
//! canonical chain without consulting `CachedDataRoots`.
//!
//! [`find_canonical_ledger_range`] uses two stages (live tree first, migrated DB
//! as backstop):
//!   1. Pre-migration walk of `block_tree` ≤ `block_migration_depth` blocks
//!      back from `max_height`, filtered to `ChainState::Onchain`.  Data
//!      flows tree → DB on migration and never back, so the tree is the
//!      live source of truth at the migration boundary.
//!   2. Migrated-metadata fallback: [`IrysDataTxMetadata`].`included_height`
//!      + `MigratedBlockHashes` — O(1) DB read once the confirming block
//!      has migrated out of the tree window.
//! [`submit_start_offsets_on_branch`] instead walks parent hashes, then uses
//! finalized metadata strictly below the walk floor. It never reads the node's
//! canonical chain.

use crate::block_ancestry::{block_header_from_tree_then_db, walk_ancestors_tree_then_db};
use irys_database::DatabaseProvider;
use irys_database::{
    block_header_by_hash, canonical_submit_height, tables::MigratedBlockHashes, tx_header_by_txid,
};
use irys_domain::{BlockTreeReadGuard, ChainState};
use irys_types::{
    BlockHash, Config, DataLedger, H256, IrysBlockHeader, IrysTransactionId, LedgerChunkOffset,
    LedgerChunkRange,
};
use nodit::interval::ii;
use reth_db::Database as _;
use reth_db::transaction::DbTx as _;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::Arc;

/// Resolve each requested tx's first Submit-ledger chunk offset on the branch
/// ending at `parent_hash`.
///
/// The candidate's own Submit txs take precedence for same-block promotion.
/// Recent ancestors are resolved by hash on the candidate's branch. Only
/// heights strictly below that walk window use finalized canonical metadata,
/// where the by-height path is branch-invariant.
pub(crate) fn submit_start_offsets_on_branch(
    tx_ids: &[H256],
    parent_hash: BlockHash,
    own_submit_txs: &[(H256, u64)],
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
    config: &Config,
) -> eyre::Result<BTreeMap<H256, u64>> {
    if tx_ids.is_empty() {
        return Ok(BTreeMap::new());
    }

    let chunk_size = config.consensus.chunk_size;
    eyre::ensure!(chunk_size > 0, "chunk_size must be positive");

    let parent = {
        let tree = block_tree.read();
        block_header_from_tree_then_db(&tree, db, &parent_hash)?
    }
    .ok_or_else(|| {
        eyre::eyre!(
            "Submit offset parent {} is missing from both the block tree and the DB",
            parent_hash
        )
    })?;
    let candidate_height = parent.height.saturating_add(1);

    let mut remaining: BTreeSet<H256> = tx_ids.iter().copied().collect();
    let mut offsets = BTreeMap::new();

    let mut own_offset = parent.data_ledgers[DataLedger::Submit].total_chunks;
    for (tx_id, data_size) in own_submit_txs {
        if remaining.remove(tx_id) {
            offsets.insert(*tx_id, own_offset);
        }
        own_offset = own_offset.saturating_add(data_size.div_ceil(chunk_size));
    }
    if remaining.is_empty() {
        return Ok(offsets);
    }

    let walk_depth = crate::block_validation::prior_inclusion_walk_depth(config);
    let walk_min_height = candidate_height.saturating_sub(walk_depth);
    let mut inclusion_blocks = Vec::new();
    walk_ancestors_tree_then_db(block_tree, db, parent_hash, walk_min_height, |header| {
        let mut included_tx_ids = Vec::new();
        for tx_id in &header.data_ledgers[DataLedger::Submit].tx_ids.0 {
            if remaining.remove(tx_id) {
                included_tx_ids.push(*tx_id);
            }
        }
        if !included_tx_ids.is_empty() {
            inclusion_blocks.push((header.clone(), included_tx_ids));
        }
        Ok(if remaining.is_empty() {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        })
    })
    .map_err(|error| {
        eyre::eyre!(
            "Submit offset walk from parent {} below candidate height {} failed: {}",
            parent_hash,
            candidate_height,
            error
        )
    })?;

    let mut sealed_sizes: BTreeMap<BlockHash, Vec<(H256, u64)>> = {
        let tree = block_tree.read();
        inclusion_blocks
            .iter()
            .filter_map(|(block, _)| {
                let submit_tx_ids = &block.data_ledgers[DataLedger::Submit].tx_ids.0;
                tree.get_sealed_block(&block.block_hash)
                    .map(|sealed| {
                        sealed
                            .transactions()
                            .get_ledger_txs(DataLedger::Submit)
                            .iter()
                            .map(|header| (header.id, header.data_size))
                            .collect::<Vec<_>>()
                    })
                    .filter(|sizes| sizes.iter().map(|(id, _)| id).eq(submit_tx_ids.iter()))
                    .map(|sizes| (block.block_hash, sizes))
            })
            .collect()
    };

    for (block, included_tx_ids) in inclusion_blocks {
        let previous_block = if block.height == 0 {
            None
        } else {
            let previous = {
                let tree = block_tree.read();
                block_header_from_tree_then_db(&tree, db, &block.previous_block_hash)?
            }
            .ok_or_else(|| {
                eyre::eyre!(
                    "block header storage inconsistent: block {} at height {} references prev {} which is missing from both the block tree and IrysBlockHeaders",
                    block.block_hash,
                    block.height,
                    block.previous_block_hash
                )
            })?;
            Some(previous)
        };
        let block_range = compute_submit_range(&block, previous_block.as_ref())?;
        let sizes = match sealed_sizes.remove(&block.block_hash) {
            Some(sizes) => sizes,
            None => db.view(|tx| submit_tx_sizes_from_db(tx, &block))??,
        };
        for tx_id in included_tx_ids {
            let range = tx_range_within(
                block_range,
                &tx_id,
                chunk_size,
                &block,
                || Ok(sizes.clone()),
            )?
            .ok_or_else(|| {
                eyre::eyre!(
                    "malformed Submit layout: tx {} is listed by block {} at height {} but has no chunk span",
                    tx_id,
                    block.block_hash,
                    block.height
                )
            })?;
            offsets.insert(tx_id, u64::from(range.start()));
        }
    }

    if !remaining.is_empty()
        && let Some(finalized_max_height) = walk_min_height.checked_sub(1)
    {
        for tx_id in remaining {
            if let Some(range) =
                lookup_via_migrated_metadata(&tx_id, finalized_max_height, chunk_size, db)?
            {
                offsets.insert(tx_id, u64::from(range.start()));
            }
        }
    }

    Ok(offsets)
}

/// Returns the Submit-ledger chunk range that this tx contributed to its
/// confirming canonical block, or `None` if the tx is not yet confirmed on
/// canonical at or before `max_height`, or if it contributed no chunks.
///
/// The range is the tx's own chunks, not the block's whole Submit delta: the
/// block's Submit txs are laid out in on-chain order, each spanning
/// `ceil(data_size / chunk_size)` chunks.
pub fn find_canonical_ledger_range(
    tx_id: &IrysTransactionId,
    max_height: u64,
    block_migration_depth: u32,
    chunk_size: u64,
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<Option<LedgerChunkRange>> {
    // Try the live block_tree first: it is the authoritative source for
    // blocks still within the migration window.  The DB (migrated path) is
    // the long-term backstop.  Preferring the tree here avoids any timing
    // edge case at the migration boundary and is more defensive against a
    // future bug in migrated-path metadata.
    //
    // Tree-path errors (storage inconsistencies surfaced by
    // `lookup_via_block_tree`) MUST NOT block the migrated-metadata
    // fallback.  In practice the tree path returns Err only on:
    //   (1) raw MDBX read failure on the parent-header lookup,
    //   (2) cross-table corruption (a canonical block's parent missing from
    //       BOTH block_tree AND IrysBlockHeaders — see `lookup_via_block_tree`
    //       line ~197), or
    //   (3) backwards total_chunks in `compute_submit_range` (data
    //       corruption).
    // None of these are recoverable by retrying via the migrated path (it
    // reads the same MDBX), but the migrated path may *coincidentally*
    // resolve `tx_id` if the tree errored on an unrelated read while
    // walking the canonical window.  In that case the caller correctly
    // gets the migrated answer; the tree-error context is logged at
    // `debug` and not propagated.  If the migrated path also fails, that
    // error wins (more actionable diagnostic).  If the migrated path
    // returns `Ok(None)` while the tree errored, we surface `Ok(None)`
    // — Vector B's canonical-DB fallback at the validator catches the
    // worst-case double-publish risk, so the producer-side asymmetry
    // here is bounded.
    match lookup_via_block_tree(
        tx_id,
        max_height,
        block_migration_depth,
        chunk_size,
        block_tree,
        db,
    ) {
        Ok(Some(range)) => return Ok(Some(range)),
        Ok(None) => {}
        Err(tree_err) => {
            tracing::debug!(
                %tx_id,
                max_height,
                error = %tree_err,
                "tx_inclusion: tree-path lookup errored; falling through to migrated-metadata"
            );
        }
    }
    lookup_via_migrated_metadata(tx_id, max_height, chunk_size, db)
}

fn lookup_via_migrated_metadata(
    tx_id: &IrysTransactionId,
    max_height: u64,
    chunk_size: u64,
    db: &DatabaseProvider,
) -> eyre::Result<Option<LedgerChunkRange>> {
    // `canonical_submit_height` enforces, inside this same MDBX snapshot:
    //   - tx metadata exists with `included_height` set
    //   - `included_height ≤ max_height`
    //   - `MigratedBlockHashes[included_height]` is `Some` (canonical)
    db.view(|tx| -> eyre::Result<Option<LedgerChunkRange>> {
        let Some(included_height) = canonical_submit_height(tx, tx_id, max_height)? else {
            return Ok(None);
        };
        // `MigratedBlockHashes[included_height]` was attested by
        // `canonical_submit_height` inside this snapshot.  A missing row on
        // re-read would mean MDBX returned a different value for the same
        // key within one snapshot — treat as corruption, matching the
        // IrysBlockHeaders / prev-header arms below.
        let block_hash = tx.get::<MigratedBlockHashes>(included_height)?.ok_or_else(|| {
            eyre::eyre!(
                "canonical metadata inconsistent: canonical_submit_height attested MigratedBlockHashes[{}] was Some, but a re-read in the same snapshot returned None",
                included_height,
            )
        })?;
        // MigratedBlockHashes attested this hash is canonical at this height;
        // a missing IrysBlockHeaders entry means the two tables disagree.
        let block = block_header_by_hash(tx, &block_hash, false)?.ok_or_else(|| {
            eyre::eyre!(
                "canonical metadata inconsistent: MigratedBlockHashes[{}] = {} but IrysBlockHeaders has no entry for that hash",
                included_height,
                block_hash
            )
        })?;
        // `included_height` for OneYear/ThirtyDay txs points at their own
        // term-ledger block, not a Submit block.  Without this guard,
        // `compute_submit_range` would return a wrong, unrelated Submit
        // delta for any such tx_id passed in.  Mirrors the same Submit-
        // membership check the tree path applies.
        let submit_txs = &block.data_ledgers[DataLedger::Submit].tx_ids.0;
        if !submit_txs.iter().any(|t| t == tx_id) {
            return Ok(None);
        }
        let prev = if block.height == 0 {
            None
        } else {
            // Non-genesis: parent must be stored (parents migrate before
            // children).  A None here would silently turn into prev_total = 0
            // and produce a wrong range, so treat it as corruption.
            Some(
                block_header_by_hash(tx, &block.previous_block_hash, false)?.ok_or_else(|| {
                    eyre::eyre!(
                        "block header storage inconsistent: block {} at height {} references prev {} which is missing from IrysBlockHeaders",
                        block.block_hash,
                        block.height,
                        block.previous_block_hash
                    )
                })?,
            )
        };
        let block_range = compute_submit_range(&block, prev.as_ref())?;
        tx_range_within(block_range, tx_id, chunk_size, &block, || {
            submit_tx_sizes_from_db(tx, &block)
        })
    })?
}

fn lookup_via_block_tree(
    tx_id: &IrysTransactionId,
    max_height: u64,
    block_migration_depth: u32,
    chunk_size: u64,
    block_tree: &BlockTreeReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<Option<LedgerChunkRange>> {
    // With saturating math, depth = 0 yields a single-block window at max_height —
    // not a useful default, but not catastrophic either. The debug_assert below
    // catches the misconfiguration in tests.
    debug_assert!(
        block_migration_depth > 0,
        "block_migration_depth must be positive"
    );
    let tree = block_tree.read();
    let (canonical, _tip_idx) = tree.get_canonical_chain();

    // Anchor the migration window to `max_height`, not the chain tip.  For
    // callers asking about a historical height (e.g. validation of a block
    // at height H using parent_height = H-1, during reorg replay), the
    // unmigrated entries we care about are the `block_migration_depth` blocks
    // ending at max_height — not the blocks at the current tip.  The old
    // tip-anchored window silently dropped canonical confirmations whenever
    // max_height was far enough below the tip that the tip-anchored slice
    // contained only blocks with `height > max_height`.
    let depth = block_migration_depth as usize;
    let Some(max_idx) = canonical
        .iter()
        .rposition(|entry| entry.header().height <= max_height)
    else {
        return Ok(None);
    };
    let start_idx = max_idx.saturating_sub(depth.saturating_sub(1));
    for entry in canonical[start_idx..=max_idx].iter().rev() {
        let block = entry.header();
        let submit_txs = &block.data_ledgers[DataLedger::Submit].tx_ids.0;
        if !submit_txs.iter().any(|t| t == tx_id) {
            continue;
        }
        // Canonical-chain entries are *almost* always `Onchain`, but during
        // reorg replay an entry can briefly be `Validated` before the
        // longest-chain walk promotes it.  Skip non-Onchain entries — both
        // states are valid in transient windows and the next canonical block
        // either confirms or evicts them.  (Originally a `debug_assert!`,
        // but the heavy reorg tests exposed that the assumption doesn't
        // hold under concurrent validation.)
        let Some((_, state)) = tree.get_block_and_status(&block.block_hash) else {
            continue;
        };
        if !matches!(state, ChainState::Onchain) {
            continue;
        }

        // A sealed tree block carries its tx headers: read the Submit sizes
        // while the guard is held. One that does not list exactly the
        // header's Submit txs reads them from storage below instead.
        let sealed_sizes: Option<Vec<(IrysTransactionId, u64)>> = tree
            .get_sealed_block(&block.block_hash)
            .map(|sealed| {
                sealed
                    .transactions()
                    .get_ledger_txs(DataLedger::Submit)
                    .iter()
                    .map(|header| (header.id, header.data_size))
                    .collect::<Vec<_>>()
            })
            .filter(|sizes| sizes.iter().map(|(id, _)| id).eq(submit_txs.iter()));

        // Release the read guard before any MDBX read below.
        let tree_prev = tree.get_block(&block.previous_block_hash).cloned();
        let block = Arc::clone(block);
        drop(tree);
        let sizes = || match sealed_sizes {
            Some(sizes) => Ok(sizes),
            None => db.view(|tx| submit_tx_sizes_from_db(tx, &block))?,
        };
        // Tree-resident parent: cheap clone, no DB I/O.
        if let Some(prev) = tree_prev {
            let block_range = compute_submit_range(block.as_ref(), Some(&prev))?;
            return tx_range_within(block_range, tx_id, chunk_size, block.as_ref(), sizes);
        }
        if block.height == 0 {
            let block_range = compute_submit_range(block.as_ref(), None)?;
            return tx_range_within(block_range, tx_id, chunk_size, block.as_ref(), sizes);
        }
        // Parent is past the tree window — fall back to the DB.  The read
        // guard was released above so the BlockTree lock is not held across
        // I/O.  Same invariant as the migrated path: a non-genesis canonical
        // block's parent must be reachable; None from both tree and DB is
        // corruption.
        let prev_hash = block.previous_block_hash;
        let from_db = db.view(|tx| block_header_by_hash(tx, &prev_hash, false))??;
        let prev = from_db.ok_or_else(|| {
            eyre::eyre!(
                "block header storage inconsistent: block {} at height {} references prev {} which is missing from both block_tree and IrysBlockHeaders",
                block.block_hash,
                block.height,
                block.previous_block_hash
            )
        })?;
        let block_range = compute_submit_range(block.as_ref(), Some(&prev))?;
        return tx_range_within(block_range, tx_id, chunk_size, block.as_ref(), sizes);
    }
    Ok(None)
}

/// The block's Submit txs as `(tx_id, data_size)`, in on-chain order, read
/// from stored tx headers. A missing header is local storage corruption.
pub(crate) fn submit_tx_sizes_from_db(
    tx: &impl reth_db::transaction::DbTx,
    block: &IrysBlockHeader,
) -> eyre::Result<Vec<(IrysTransactionId, u64)>> {
    block.data_ledgers[DataLedger::Submit]
        .tx_ids
        .0
        .iter()
        .map(|id| {
            let header = tx_header_by_txid(tx, id)?.ok_or_else(|| {
                eyre::eyre!(
                    "tx header storage inconsistent: Submit tx {} of block {} at height {} is missing",
                    id,
                    block.block_hash,
                    block.height
                )
            })?;
            Ok((*id, header.data_size))
        })
        .collect()
}

/// The part of `block_range` that `tx_id` contributed. The block's Submit txs
/// are laid out in on-chain order, each spanning `ceil(data_size /
/// chunk_size)` chunks. When `tx_id` is the block's only Submit tx it spans the
/// whole range, and `sizes` is not read.
///
/// `sizes` returns the block's Submit txs as `(tx_id, data_size)` in on-chain
/// order. `None` when the block added no Submit chunks, the tx is not one of
/// its Submit txs, or the tx spans no chunks. `Err` when `sizes` does not list
/// the header's Submit txs, or the layout runs past the block's range: both are
/// local storage corruption, since validation checks the block's chunk total.
pub(crate) fn tx_range_within(
    block_range: Option<LedgerChunkRange>,
    tx_id: &IrysTransactionId,
    chunk_size: u64,
    block: &IrysBlockHeader,
    sizes: impl FnOnce() -> eyre::Result<Vec<(IrysTransactionId, u64)>>,
) -> eyre::Result<Option<LedgerChunkRange>> {
    let Some(block_range) = block_range else {
        return Ok(None);
    };
    let submit_txs = &block.data_ledgers[DataLedger::Submit].tx_ids.0;
    if submit_txs.as_slice() == [*tx_id] {
        return Ok(Some(block_range));
    }
    if !submit_txs.contains(tx_id) {
        return Ok(None);
    }
    eyre::ensure!(chunk_size > 0, "chunk_size must be positive");
    let sizes = sizes()?;
    eyre::ensure!(
        sizes.iter().map(|(id, _)| id).eq(submit_txs.iter()),
        "Submit tx sizes for block {} at height {} do not list its {} Submit txs in order",
        block.block_hash,
        block.height,
        submit_txs.len()
    );
    let block_end = u64::from(block_range.end());
    let mut start = u64::from(block_range.start());
    for (id, data_size) in &sizes {
        let chunks = data_size.div_ceil(chunk_size);
        if id != tx_id {
            start = start.saturating_add(chunks);
            continue;
        }
        if chunks == 0 {
            return Ok(None);
        }
        let end = start.saturating_add(chunks - 1);
        eyre::ensure!(
            end <= block_end,
            "Submit layout of block {} at height {} runs past its chunk range: tx {} ends at {} > {}",
            block.block_hash,
            block.height,
            tx_id,
            end,
            block_end
        );
        return Ok(Some(LedgerChunkRange(ii(
            LedgerChunkOffset::from(start),
            LedgerChunkOffset::from(end),
        ))));
    }
    Ok(None)
}

/// Compute `[prev.submit.total_chunks, block.submit.total_chunks - 1]` as a
/// `LedgerChunkRange` (inclusive-inclusive), matching the historical
/// `get_ledger_range` semantics.  Returns `None` if the block added no
/// Submit-ledger chunks.  Returns `Err` if `block.total < prev.total` (data
/// corruption).
pub(crate) fn compute_submit_range(
    block: &IrysBlockHeader,
    prev: Option<&IrysBlockHeader>,
) -> eyre::Result<Option<LedgerChunkRange>> {
    // Locks in caller invariant: both existing callers already enforce this
    // with ok_or_else(eyre!...), so the assert won't fire today — it's
    // defense for future callers.
    debug_assert!(
        prev.is_some() || block.height == 0,
        "prev must be Some for non-genesis block"
    );
    let total = block.data_ledgers[DataLedger::Submit].total_chunks;
    let prev_total = prev
        .map(|p| p.data_ledgers[DataLedger::Submit].total_chunks)
        .unwrap_or(0);
    // Regression must be checked before any short-circuit: total < prev_total
    // is corruption regardless of whether total is zero.
    if total < prev_total {
        return Err(eyre::eyre!(
            "Block {} has total_chunks ({}) < prev block total_chunks ({}), data corruption",
            block.block_hash,
            total,
            prev_total
        ));
    }
    if total == prev_total {
        return Ok(None);
    }
    // total > prev_total ≥ 0, so total > 0 and `total - 1` cannot underflow.
    Ok(Some(LedgerChunkRange(ii(
        LedgerChunkOffset::from(prev_total),
        LedgerChunkOffset::from(total - 1),
    ))))
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_database::DatabaseProvider;
    use irys_database::{
        DatabaseProviderTestExt as _, insert_tx_header, set_data_tx_included_height,
        tables::IrysBlockHeaders,
    };
    use irys_domain::{
        BlockTree, BlockTreeReadGuard, ChainState, CommitmentSnapshot, EpochSnapshot,
        dummy_ema_snapshot,
    };
    use irys_testing_utils::IrysBlockHeaderTestExt as _;
    use irys_testing_utils::utils::{TempDirBuilder, tempfile};
    use irys_types::DataCommitment;
    use irys_types::DataRoot;
    use irys_types::{
        BlockTransactions, Config, ConsensusConfig, DataTransactionHeader, DataTransactionHeaderV1,
        DataTransactionHeaderV1WithMetadata, DataTransactionMetadata, H256, H256List,
        IrysBlockHeader, NodeConfig, SealedBlock, U256,
    };
    use reth_db::transaction::DbTxMut as _;
    use std::sync::{Arc, RwLock};

    fn open_db() -> eyre::Result<(DatabaseProvider, tempfile::TempDir)> {
        let tmp = TempDirBuilder::new().build();
        let env = DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;
        Ok((env, tmp))
    }

    /// Build a signed block header with custom Submit-ledger totals and tx_ids.
    fn make_signed_header(
        height: u64,
        previous_block_hash: H256,
        cumulative_diff: u64,
        submit_total_chunks: u64,
        submit_tx_ids: Vec<H256>,
    ) -> IrysBlockHeader {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.previous_block_hash = previous_block_hash;
        header.cumulative_diff = U256::from(cumulative_diff);
        let submit = &mut header.data_ledgers[DataLedger::Submit as usize];
        submit.total_chunks = submit_total_chunks;
        submit.tx_ids = H256List(submit_tx_ids);
        header.test_sign();
        header
    }

    fn put_block_header(db: &DatabaseProvider, header: &IrysBlockHeader) -> eyre::Result<()> {
        db.update(|tx| -> eyre::Result<()> {
            tx.put::<IrysBlockHeaders>(
                header.block_hash,
                irys_database::tables::CompactIrysBlockHeader::for_key(
                    header.clone(),
                    header.block_hash,
                )?,
            )?;
            Ok(())
        })??;
        Ok(())
    }

    fn mark_migrated(db: &DatabaseProvider, height: u64, hash: H256) -> eyre::Result<()> {
        db.update(|tx| -> eyre::Result<()> {
            tx.put::<MigratedBlockHashes>(height, hash)?;
            Ok(())
        })??;
        Ok(())
    }

    fn write_tx_with_included_height(
        db: &DatabaseProvider,
        tx_id: H256,
        data_root: H256,
        included_height: u64,
    ) -> eyre::Result<DataCommitment> {
        let mut metadata = DataTransactionMetadata::new();
        metadata.included_height = Some(included_height);
        let header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id: tx_id,
                data_root: DataRoot(data_root),
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata,
        });
        let data_commitment = header.data_commitment(&irys_types::data_tree::Geometry::TESTING);
        db.update(|tx| -> eyre::Result<()> {
            insert_tx_header(tx, &header)?;
            set_data_tx_included_height(tx, &tx_id, included_height)?;
            Ok(())
        })??;
        Ok(data_commitment)
    }

    /// Build a BlockTree with `genesis` seeded as Onchain, then add `extra` blocks
    /// via `add_common` using `SealedBlock::new_unchecked` (so we don't have to
    /// populate matching tx bodies). The last extra block becomes the tip.
    fn build_tree(genesis: IrysBlockHeader, extras: Vec<IrysBlockHeader>) -> BlockTreeReadGuard {
        // Genesis must seal successfully — it has no tx_ids in either ledger.
        let mut tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        let tip = extras.last().map(|header| header.block_hash);
        for header in extras {
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(header.clone()),
                BlockTransactions::default(),
            ));
            tree.add_common(
                header.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )
            .expect("add_common succeeds");
        }
        if let Some(tip) = tip {
            tree.mark_tip(&tip).expect("mark_tip succeeds");
        }
        BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)))
    }

    fn empty_block_tree_guard() -> BlockTreeReadGuard {
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.previous_block_hash = H256::zero();
        genesis.cumulative_diff = U256::from(0);
        genesis.test_sign();
        let tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)))
    }

    #[test_log::test(tokio::test)]
    async fn migrated_tx_returns_canonical_range() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();
        let h0 = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let h1 = make_signed_header(1, h0.block_hash, 1, 25, vec![tx_id]);

        put_block_header(&db, &h0)?;
        put_block_header(&db, &h1)?;
        mark_migrated(&db, 0, h0.block_hash)?;
        mark_migrated(&db, 1, h1.block_hash)?;

        write_tx_with_included_height(&db, tx_id, H256::random(), 1)?;

        let guard = empty_block_tree_guard();
        let range = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 5,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?
        .ok_or_else(|| eyre::eyre!("expected Some(range)"))?;

        // [10, 24] inclusive — the 15 chunks added in h1.
        assert_eq!(range.start(), LedgerChunkOffset::from(10_u64));
        assert_eq!(range.end(), LedgerChunkOffset::from(24_u64));
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn missing_metadata_and_no_block_tree_returns_none() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let guard = empty_block_tree_guard();

        let tx_id = H256::random();
        let result = find_canonical_ledger_range(
            &tx_id,
            10,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?;
        assert!(result.is_none());
        Ok(())
    }

    /// Regression: migrated lookup must error when MigratedBlockHashes points
    /// at a hash that IrysBlockHeaders has no entry for.  Earlier code returned
    /// `Ok(None)` silently and let the caller treat a tx as unconfirmed even
    /// though the canonical-height table disagreed.
    #[test_log::test(tokio::test)]
    async fn migrated_lookup_errors_when_canonical_header_missing() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();
        // Mark a hash as canonical at height 1 in MigratedBlockHashes but
        // *omit* the matching IrysBlockHeaders entry, simulating cross-table
        // inconsistency.
        let phantom_hash = H256::random();
        mark_migrated(&db, 1, phantom_hash)?;
        write_tx_with_included_height(&db, tx_id, H256::random(), 1)?;

        let guard = empty_block_tree_guard();
        let err = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 5,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )
        .expect_err("missing canonical header must surface as Err");
        let msg = err.to_string();
        assert!(
            msg.contains("canonical metadata inconsistent"),
            "unexpected error message: {msg}"
        );
        Ok(())
    }

    /// Regression: migrated lookup must error when a non-genesis block's
    /// `previous_block_hash` is missing from IrysBlockHeaders.  Otherwise
    /// `compute_submit_range` would run with `prev_total = 0` and emit a
    /// silently-wrong range starting at offset 0.
    #[test_log::test(tokio::test)]
    async fn migrated_lookup_errors_when_prev_header_missing() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();
        // Write h1 (the confirming block) but *not* h0 (its parent) to
        // IrysBlockHeaders.  Mark both heights migrated.
        let h0_phantom = H256::random();
        let h1 = make_signed_header(1, h0_phantom, 1, 25, vec![tx_id]);

        put_block_header(&db, &h1)?;
        mark_migrated(&db, 0, h0_phantom)?;
        mark_migrated(&db, 1, h1.block_hash)?;
        write_tx_with_included_height(&db, tx_id, H256::random(), 1)?;

        let guard = empty_block_tree_guard();
        let err = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 5,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )
        .expect_err("missing prev header must surface as Err");
        let msg = err.to_string();
        assert!(
            msg.contains("block header storage inconsistent"),
            "unexpected error message: {msg}"
        );
        Ok(())
    }

    /// Regression: `compute_submit_range` must flag `total < prev_total` as
    /// corruption even when `total == 0`.  An earlier shape of this function
    /// short-circuited on `total == 0` before the regression check and would
    /// have silently returned `Ok(None)` for a `prev_total = 100, total = 0`
    /// header pair.
    #[test_log::test(tokio::test)]
    async fn compute_submit_range_detects_zero_total_regression() {
        let prev = make_signed_header(
            /* height */ 0,
            H256::zero(),
            /* cumulative_diff */ 0,
            /* submit_total_chunks */ 100,
            vec![],
        );
        let block = make_signed_header(
            /* height */ 1,
            prev.block_hash,
            /* cumulative_diff */ 1,
            /* submit_total_chunks */ 0,
            vec![],
        );
        let err = compute_submit_range(&block, Some(&prev))
            .expect_err("total=0 with prev_total=100 must error as data corruption");
        let msg = err.to_string();
        assert!(
            msg.contains("data corruption"),
            "unexpected error message: {msg}"
        );
    }

    /// Happy path: genesis-style block (`prev = None`, `prev_total = 0`)
    /// with non-zero `total`.  Range is `[0, total - 1]`.
    #[test_log::test(tokio::test)]
    async fn compute_submit_range_genesis_returns_zero_anchored_range() -> eyre::Result<()> {
        let block = make_signed_header(
            /* height */ 0,
            H256::zero(),
            /* cumulative_diff */ 0,
            /* submit_total_chunks */ 10,
            vec![],
        );
        let range = compute_submit_range(&block, None)?
            .ok_or_else(|| eyre::eyre!("expected Some(range) for non-empty genesis"))?;
        assert_eq!(u64::from(range.start()), 0);
        assert_eq!(u64::from(range.end()), 9);
        Ok(())
    }

    /// Happy path: intermediate block with `total > prev_total`.  Range is
    /// `[prev_total, total - 1]`.
    #[test_log::test(tokio::test)]
    async fn compute_submit_range_intermediate_returns_delta_range() -> eyre::Result<()> {
        let prev = make_signed_header(0, H256::zero(), 0, 100, vec![]);
        let block = make_signed_header(1, prev.block_hash, 1, 250, vec![]);
        let range = compute_submit_range(&block, Some(&prev))?
            .ok_or_else(|| eyre::eyre!("expected Some(range) for non-zero delta"))?;
        assert_eq!(u64::from(range.start()), 100);
        assert_eq!(u64::from(range.end()), 249);
        Ok(())
    }

    /// Zero-delta: `total == prev_total` (no new Submit chunks in this
    /// block).  Returns `Ok(None)` — caller treats this as "tx not
    /// contributing here".
    #[test_log::test(tokio::test)]
    async fn compute_submit_range_zero_delta_returns_none() -> eyre::Result<()> {
        let prev = make_signed_header(0, H256::zero(), 0, 42, vec![]);
        let block = make_signed_header(1, prev.block_hash, 1, 42, vec![]);
        assert!(compute_submit_range(&block, Some(&prev))?.is_none());
        Ok(())
    }

    /// Zero-zero edge: both `total == 0` and `prev_total == 0` — the
    /// regression check at the top of `compute_submit_range` must let this
    /// through to the `total == prev_total` arm rather than erroring.
    #[test_log::test(tokio::test)]
    async fn compute_submit_range_zero_zero_returns_none() -> eyre::Result<()> {
        let prev = make_signed_header(0, H256::zero(), 0, 0, vec![]);
        let block = make_signed_header(1, prev.block_hash, 1, 0, vec![]);
        assert!(compute_submit_range(&block, Some(&prev))?.is_none());
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn pre_migration_tx_returns_range_via_block_tree() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();
        // h0: 5 Submit chunks (no tx) - serves as genesis with empty tx_ids.
        let h0 = make_signed_header(0, H256::zero(), 0, 5, vec![]);
        let h1 = make_signed_header(1, h0.block_hash, 1, 12, vec![tx_id]);

        let guard = build_tree(h0, vec![h1]);
        // Deliberately do NOT write IrysDataTxMetadata or MigratedBlockHashes —
        // the helper must fall back to the block_tree walk.

        let range = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 1,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?
        .ok_or_else(|| eyre::eyre!("expected Some(range) via block_tree fallback"))?;

        // [5, 11] inclusive.
        assert_eq!(range.start(), LedgerChunkOffset::from(5_u64));
        assert_eq!(range.end(), LedgerChunkOffset::from(11_u64));

        let header = submit_tx_header(tx_id, 7 * ConsensusConfig::testing().chunk_size);
        db.update(|tx| -> eyre::Result<()> {
            insert_tx_header(tx, &header)?;
            Ok(())
        })??;
        let config = Config::new_with_random_peer_id(irys_types::NodeConfig::testing());
        let latest = guard.read().get_latest_canonical_entry().clone();
        let snapshot = guard.read().canonical_epoch_snapshot();
        let placements = crate::ingress_proof_coverage::resolve_live_canonical_submit_placements(
            &[tx_id],
            7 * config.consensus.chunk_size,
            latest.block_hash(),
            latest.height(),
            &config,
            &guard,
            &db,
            &snapshot,
        )?;
        assert_eq!(placements, vec![(5, 7)]);
        let mut expired_snapshot = snapshot.as_ref().clone();
        expired_snapshot.ledgers[DataLedger::Submit].allocate_slots(2, 0);
        expired_snapshot.ledgers.expire_partitions(
            1_000_000,
            irys_types::hardfork_config::ForBlock::inactive(),
            |_| 0,
            config.consensus.num_chunks_in_partition,
        );
        let expired = crate::ingress_proof_coverage::resolve_live_canonical_submit_placements(
            &[tx_id],
            7 * config.consensus.chunk_size,
            latest.block_hash(),
            latest.height(),
            &config,
            &guard,
            &db,
            &expired_snapshot,
        )?;
        assert!(expired.is_empty());
        Ok(())
    }

    /// Regression test: the block-tree fallback must anchor its scan window
    /// to `max_height`, not the canonical-chain tip.  Build a canonical chain
    /// long enough that a tip-anchored window of `block_migration_depth`
    /// blocks contains *only* entries with `height > max_height`, then put
    /// the only `tx_id` reference at a height that is within the migration
    /// window relative to `max_height`.  A tip-anchored implementation
    /// returns `None`; the correct max-height-anchored implementation
    /// returns the canonical range.
    #[test_log::test(tokio::test)]
    async fn pre_migration_lookup_anchored_to_max_height_not_tip() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();
        // 10-block canonical chain.  Tx sits at height 2 in the Submit ledger
        // (chunks [5, 11]).  Heights 3..=9 carry no Submit txs but advance
        // the chain past block_migration_depth = 6 from height 2.
        let h0 = make_signed_header(0, H256::zero(), 0, 5, vec![]);
        let h1 = make_signed_header(1, h0.block_hash, 1, 5, vec![]);
        let h2 = make_signed_header(2, h1.block_hash, 2, 12, vec![tx_id]);
        let h3 = make_signed_header(3, h2.block_hash, 3, 12, vec![]);
        let h4 = make_signed_header(4, h3.block_hash, 4, 12, vec![]);
        let h5 = make_signed_header(5, h4.block_hash, 5, 12, vec![]);
        let h6 = make_signed_header(6, h5.block_hash, 6, 12, vec![]);
        let h7 = make_signed_header(7, h6.block_hash, 7, 12, vec![]);
        let h8 = make_signed_header(8, h7.block_hash, 8, 12, vec![]);
        let h9 = make_signed_header(9, h8.block_hash, 9, 12, vec![]);
        let guard = build_tree(h0, vec![h1, h2, h3, h4, h5, h6, h7, h8, h9]);

        // Query a historical height (3) far below the tip (9).  Migration
        // window relative to max_height=3 with depth=6 covers heights -2..=3
        // → 0..=3, which includes h2 where the tx lives.  A tip-anchored
        // window (heights 4..=9) would not.
        let range = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 3,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?
        .ok_or_else(|| {
            eyre::eyre!(
                "expected Some(range) at max_height=3 — scan must be anchored \
                 to max_height, not the canonical tip"
            )
        })?;

        // h2 added chunks 5..=11 (h1.total=5, h2.total=12).
        assert_eq!(range.start(), LedgerChunkOffset::from(5_u64));
        assert_eq!(range.end(), LedgerChunkOffset::from(11_u64));
        Ok(())
    }

    /// `max_height` below the first cached canonical height returns
    /// `Ok(None)` — the `rposition` short-circuit handles the case where the
    /// canonical chain cache has rolled past the requested height (e.g. tip
    /// is thousands of blocks ahead, cache holds only the last
    /// `block_tree_depth`).  Guards against a future refactor accidentally
    /// indexing into an out-of-range slice.
    #[test_log::test(tokio::test)]
    async fn pre_migration_lookup_max_height_below_canonical_returns_none() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();
        // Genesis sits at height 5 (no tx_ids, so the seal check passes).
        // h6 contains the tx_id.  Canonical cache therefore covers heights
        // 5..=6 — there is no entry at or below max_height=3.
        let h5 = make_signed_header(5, H256::zero(), 0, 0, vec![]);
        let h6 = make_signed_header(6, h5.block_hash, 1, 12, vec![tx_id]);
        let guard = build_tree(h5, vec![h6]);

        let result = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 3,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?;
        assert!(result.is_none());
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Tree-vs-migrated-DB precedence + Submit-membership guard
    // -----------------------------------------------------------------------

    /// Helper: build a block header whose tx_id appears in the given non-Submit
    /// ledger (e.g. OneYear or ThirtyDay) but NOT in Submit.
    fn make_signed_header_with_term_tx(
        height: u64,
        previous_block_hash: H256,
        cumulative_diff: u64,
        submit_total_chunks: u64,
        term_ledger: DataLedger,
        term_tx_id: H256,
    ) -> IrysBlockHeader {
        use irys_types::DataTransactionLedger;
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.previous_block_hash = previous_block_hash;
        header.cumulative_diff = U256::from(cumulative_diff);
        let submit = &mut header.data_ledgers[DataLedger::Submit];
        submit.total_chunks = submit_total_chunks;
        // Submit has no tx_ids — the tx lives only in the term ledger.
        submit.tx_ids = H256List(vec![]);
        // new_mock_header() only creates Publish and Submit ledgers; push the
        // requested term ledger entry before indexing into it.
        header.data_ledgers.push(DataTransactionLedger {
            ledger_id: term_ledger.into(),
            tx_root: H256::zero(),
            tx_ids: H256List(vec![term_tx_id]),
            total_chunks: 0,
            expires: Some(1000),
            proofs: None,
            required_proof_count: None,
        });
        header.test_sign();
        header
    }

    /// When the DB has a corrupt entry but the block_tree has the correct
    /// block, `find_canonical_ledger_range` must return the tree's value,
    /// proving the tree path wins.
    ///
    /// Corruption: h1 in the DB has a wrong `total_chunks` for the Submit
    /// ledger (999 instead of 25).  The block_tree holds the correct h1 with
    /// total=25, so the correct range is [10, 24].  A migrated-path-first
    /// implementation would return [10, 998] (wrong); a tree-first
    /// implementation returns [10, 24] (correct).
    #[test_log::test(tokio::test)]
    async fn tree_wins_over_corrupt_db_entry() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();

        // Correct blocks in the tree (h0: total=10, h1: total=25, adds [10,24]).
        let h0_correct = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let h1_correct = make_signed_header(1, h0_correct.block_hash, 1, 25, vec![tx_id]);

        let guard = build_tree(h0_correct.clone(), vec![h1_correct.clone()]);

        // Corrupt DB: store h1 with wrong total_chunks=999, and mark migrated.
        let mut h1_corrupt = h1_correct.clone();
        h1_corrupt.data_ledgers[DataLedger::Submit as usize].total_chunks = 999;
        // The block hash changes if we re-sign, so deliberately keep same hash
        // to simulate a silent DB corruption (no hash change).
        put_block_header(&db, &h0_correct)?;
        put_block_header(&db, &h1_corrupt)?;
        mark_migrated(&db, 0, h0_correct.block_hash)?;
        mark_migrated(&db, 1, h1_correct.block_hash)?;
        write_tx_with_included_height(&db, tx_id, H256::random(), 1)?;

        let range = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 1,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?
        .ok_or_else(|| eyre::eyre!("expected Some(range)"))?;

        // Tree path gives [10, 24]; corrupt DB path would give [10, 998].
        assert_eq!(
            u64::from(range.start()),
            10,
            "start should come from tree, not corrupt DB"
        );
        assert_eq!(
            u64::from(range.end()),
            24,
            "end should come from tree (total=25), not corrupt DB (total=999)"
        );
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Submit-membership guard on the migrated path
    // -----------------------------------------------------------------------

    /// A tx whose `included_height` points at a block where the tx lives in a
    /// non-Submit term ledger (OneYear / ThirtyDay) must return `Ok(None)` —
    /// the Submit-membership guard must fire.
    #[rstest::rstest]
    #[case::oneyear(DataLedger::OneYear)]
    #[case::thirtyday(DataLedger::ThirtyDay)]
    #[tokio::test]
    async fn migrated_term_only_tx_returns_none(#[case] ledger: DataLedger) -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();
        let h0 = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        // h1 has the tx in the term ledger only, NOT in Submit.
        let h1 = make_signed_header_with_term_tx(1, h0.block_hash, 1, 10, ledger, tx_id);

        put_block_header(&db, &h0)?;
        put_block_header(&db, &h1)?;
        mark_migrated(&db, 0, h0.block_hash)?;
        mark_migrated(&db, 1, h1.block_hash)?;
        write_tx_with_included_height(&db, tx_id, H256::random(), 1)?;

        // Empty tree so the migrated path is the only candidate.
        let guard = empty_block_tree_guard();
        let result = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 5,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?;
        assert!(
            result.is_none(),
            "{ledger:?}-only tx must not produce a Submit range"
        );
        Ok(())
    }

    /// Happy path: a Submit tx (Publish-promoted, tx in Submit ledger) must
    /// still return the correct range — the Submit-membership guard must not
    /// block a legitimate Submit inclusion.
    #[test_log::test(tokio::test)]
    async fn migrated_submit_tx_returns_correct_range_after_guard() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();
        let h0 = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let h1 = make_signed_header(1, h0.block_hash, 1, 25, vec![tx_id]);

        put_block_header(&db, &h0)?;
        put_block_header(&db, &h1)?;
        mark_migrated(&db, 0, h0.block_hash)?;
        mark_migrated(&db, 1, h1.block_hash)?;
        write_tx_with_included_height(&db, tx_id, H256::random(), 1)?;

        // Empty tree: forces the migrated path.
        let guard = empty_block_tree_guard();
        let range = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 5,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?
        .ok_or_else(|| eyre::eyre!("expected Some(range) for Submit tx"))?;

        // [10, 24] — Submit guard must not block a legitimate Submit tx.
        assert_eq!(u64::from(range.start()), 10);
        assert_eq!(u64::from(range.end()), 24);
        Ok(())
    }

    /// `find_canonical_ledger_range` derives canonical truth from
    /// `IrysDataTxMetadata` + `MigratedBlockHashes` + block headers — it
    /// never reads `CachedDataRoots`.  Pin this contract: even if the CDR
    /// for the query's `data_commitment` carries garbage in `block_set` and
    /// `txid_set`, the returned range is identical to the no-CDR case.
    ///
    /// Companion to `corrupt_cdr_does_not_affect_assigned_ingress_proofs`
    /// in `block_validation.rs`, which exercises the same contract at the
    /// validation entry point.  Both tests guard against a future refactor
    /// accidentally re-introducing a CDR read into a canonical-truth path.
    #[test_log::test(tokio::test)]
    async fn corrupt_cdr_does_not_affect_canonical_range_lookup() -> eyre::Result<()> {
        use irys_database::db::DatabaseProviderCacheExt as _;
        use irys_database::db_cache::CachedDataRoot;
        use irys_database::tables::CachedDataRoots;
        use irys_types::UnixTimestamp;

        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();
        let data_root = H256::random();

        // Identical setup to `migrated_tx_returns_canonical_range` — yields
        // a canonical range of [10, 24].
        let h0 = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let h1 = make_signed_header(1, h0.block_hash, 1, 25, vec![tx_id]);
        put_block_header(&db, &h0)?;
        put_block_header(&db, &h1)?;
        mark_migrated(&db, 0, h0.block_hash)?;
        mark_migrated(&db, 1, h1.block_hash)?;
        let data_commitment = write_tx_with_included_height(&db, tx_id, data_root, 1)?;

        // Inject a deliberately-corrupt CachedDataRoot for the same
        // data commitment.  If the helper were to consult `block_set`, the random
        // hashes resolve to nothing; if it consulted `txid_set`, the stale
        // entries would foul the lookup; if it consulted `data_size`, the
        // u64::MAX value would alias an absurd chunk range.  Any read would
        // produce a different (or Err) result than the baseline.
        db.update_cache_eyre(|tx| {
            let cdr = CachedDataRoot {
                data_size: u64::MAX,
                txid_set: vec![H256::random(), tx_id, H256::random()],
                block_set: vec![H256::random(), H256::random(), H256::random()],
                expiry_height: Some(0),
                cached_at: UnixTimestamp::from_secs(0),
                data_root: Default::default(),
            };
            tx.put::<CachedDataRoots>(data_commitment, cdr)?;
            Ok(())
        })?;
        let corrupt = db
            .view_cache_eyre(|tx| Ok(tx.get::<CachedDataRoots>(data_commitment)?))?
            .expect("corrupt cache row is stored under the header's commitment");
        assert_eq!(corrupt.data_size, u64::MAX);

        let guard = empty_block_tree_guard();
        let range = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 5,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?
        .ok_or_else(|| eyre::eyre!("expected Some(range) — corrupt CDR must not interfere"))?;

        // Identical to the baseline `migrated_tx_returns_canonical_range`.
        assert_eq!(range.start(), LedgerChunkOffset::from(10_u64));
        assert_eq!(range.end(), LedgerChunkOffset::from(24_u64));
        Ok(())
    }

    /// Migration-boundary regression: the confirming block is still in
    /// `block_tree` but its parent has aged out of the tree window and lives
    /// only in `IrysBlockHeaders`.  This is the path at
    /// `lookup_via_block_tree`'s L171-188 — Arc-clone the block, drop the
    /// read guard, then read the parent from MDBX.  Without this test,
    /// regressions in the `drop(tree)` / DB-fallback handoff would only
    /// surface as silently-wrong chunk ranges during reorg replay.
    ///
    /// Construction: build a g → h_parent → h_tx chain in the tree (so the
    /// chain's parent-pointer chain is intact at insertion time), then
    /// `test_delete` h_parent and persist it to MDBX.  The canonical chain
    /// cache truncates to `[h_tx]` once `delete_block` runs
    /// `update_longest_chain_cache`, and `tree.get_block(h_parent_hash)`
    /// now returns `None` — forcing the DB-fallback parent read.
    #[test_log::test(tokio::test)]
    async fn tree_hit_parent_in_db_returns_correct_range() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();
        // Empty genesis required by `BlockTree::new`'s seal check.
        let genesis = make_signed_header(0, H256::zero(), 0, 0, vec![]);
        // h_parent: built into the tree so `add_common` can verify the
        // parent link, then surgically removed below.
        let h_parent = make_signed_header(1, genesis.block_hash, 1, 5, vec![]);
        // h_tx: tip block, contains tx_id, Submit grows 5 → 12 → range
        // [5, 11].
        let h_tx = make_signed_header(2, h_parent.block_hash, 2, 12, vec![tx_id]);

        // The DB needs h_parent so the fallback finds it.
        put_block_header(&db, &h_parent)?;

        // Build the tree with the full chain so `add_common` can resolve
        // each parent at insertion time.
        let mut tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        for header in [&h_parent, &h_tx] {
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(header.clone()),
                BlockTransactions::default(),
            ));
            tree.add_common(
                header.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )
            .expect("add_common succeeds");
        }
        tree.mark_tip(&h_tx.block_hash).expect("mark_tip succeeds");
        // Surgically drop h_parent from the tree.  `delete_block` calls
        // `update_longest_chain_cache`, which walks back from the tip and
        // stops where the parent chain breaks — leaving canonical = [h_tx].
        tree.test_delete(&h_parent.block_hash)
            .expect("test_delete of intermediate block succeeds");
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        let range = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 2,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?
        .ok_or_else(|| {
            eyre::eyre!(
                "expected Some(range) — tree-resident block must resolve its parent via the DB fallback"
            )
        })?;

        assert_eq!(range.start(), LedgerChunkOffset::from(5_u64));
        assert_eq!(range.end(), LedgerChunkOffset::from(11_u64));
        Ok(())
    }

    /// Tree-path returns Err (parent unresolvable in tree AND DB), but the
    /// migrated path resolves the tx via `IrysDataTxMetadata` +
    /// `MigratedBlockHashes` pointing at a different, fully-stored canonical
    /// chain.  Without the orchestrator's fall-through, the tree-path Err
    /// would short-circuit the lookup and the caller would see a
    /// `BlockBoundsLookupError` even though authoritative migrated metadata
    /// can answer the query.
    ///
    /// Construction:
    ///   - Tree contains genesis_tree → h_parent_tree → h_tx_tree with
    ///     `tx_id`; h_parent_tree is then deleted from the tree and is NOT
    ///     persisted to the DB, so walking back from h_tx_tree can't resolve
    ///     its parent in either tier → `lookup_via_block_tree` errors.
    ///   - DB independently contains genesis_db → h_tx_db (with `tx_id`) +
    ///     matching `MigratedBlockHashes` entries + tx metadata
    ///     `included_height = 1` pointing at h_tx_db.  The migrated path
    ///     answers from these.
    #[test_log::test(tokio::test)]
    async fn tree_path_err_falls_through_to_migrated_metadata() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;

        let tx_id = H256::random();

        // ---- Tree side: tree-path Err setup ----
        // Note: tree-side block hashes are unrelated to DB-side block hashes —
        // they live in different stores.  The tree's parent lookup fails
        // because h_parent_tree never enters the DB.
        let genesis_tree = make_signed_header(0, H256::zero(), 0, 0, vec![]);
        let h_parent_tree = make_signed_header(1, genesis_tree.block_hash, 1, 5, vec![]);
        let h_tx_tree = make_signed_header(2, h_parent_tree.block_hash, 2, 8, vec![tx_id]);

        let mut tree = BlockTree::new(&genesis_tree, ConsensusConfig::testing());
        for header in [&h_parent_tree, &h_tx_tree] {
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(header.clone()),
                BlockTransactions::default(),
            ));
            tree.add_common(
                header.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )
            .expect("add_common succeeds");
        }
        tree.mark_tip(&h_tx_tree.block_hash)
            .expect("mark_tip succeeds");
        tree.test_delete(&h_parent_tree.block_hash)
            .expect("test_delete of intermediate block succeeds");
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        // ---- DB side: migrated-path success setup ----
        let genesis_db = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let h_tx_db = make_signed_header(1, genesis_db.block_hash, 1, 25, vec![tx_id]);
        put_block_header(&db, &genesis_db)?;
        put_block_header(&db, &h_tx_db)?;
        mark_migrated(&db, 0, genesis_db.block_hash)?;
        mark_migrated(&db, 1, h_tx_db.block_hash)?;
        write_tx_with_included_height(&db, tx_id, H256::random(), 1)?;

        let range = find_canonical_ledger_range(
            &tx_id,
            /* max_height */ 5,
            ConsensusConfig::testing().block_migration_depth,
            ConsensusConfig::testing().chunk_size,
            &guard,
            &db,
        )?
        .ok_or_else(|| {
            eyre::eyre!("expected Some(range) via migrated-path fall-through after tree Err")
        })?;

        // Range is derived from the DB chain (genesis_db total = 10,
        // h_tx_db total = 25), so [10, 24].  The tree's [5, 8] would have
        // surfaced only if the orchestrator returned the tree-path result.
        assert_eq!(u64::from(range.start()), 10);
        assert_eq!(u64::from(range.end()), 24);
        Ok(())
    }

    fn submit_tx_header(id: H256, data_size: u64) -> DataTransactionHeader {
        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id,
                data_root: irys_types::DataRoot(H256::random()),
                data_size,
                ledger_id: DataLedger::Submit as u32,
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        })
    }

    /// Store a Submit tx header with `data_size`, included at `included_height`.
    fn write_sized_submit_tx(
        db: &DatabaseProvider,
        header: &DataTransactionHeader,
        included_height: u64,
    ) -> eyre::Result<()> {
        db.update(|tx| -> eyre::Result<()> {
            insert_tx_header(tx, header)?;
            set_data_tx_included_height(tx, &header.id, included_height)?;
            Ok(())
        })??;
        Ok(())
    }

    fn range_of(
        tx_id: &H256,
        guard: &BlockTreeReadGuard,
        db: &DatabaseProvider,
    ) -> eyre::Result<Option<(u64, u64)>> {
        let consensus = ConsensusConfig::testing();
        Ok(find_canonical_ledger_range(
            tx_id,
            /* max_height */ 5,
            consensus.block_migration_depth,
            consensus.chunk_size,
            guard,
            db,
        )?
        .map(|range| (u64::from(range.start()), u64::from(range.end()))))
    }

    /// Two Submit txs in one block: [10, 24] splits into a's 5 chunks and b's
    /// 10 (b's last chunk is partial). Each tx gets its own chunks, not the
    /// block's whole Submit delta.
    fn two_tx_block() -> (H256, H256, IrysBlockHeader, IrysBlockHeader, u64) {
        let chunk = ConsensusConfig::testing().chunk_size;
        let (a, b) = (H256::random(), H256::random());
        let h0 = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let h1 = make_signed_header(1, h0.block_hash, 1, 25, vec![a, b]);
        (a, b, h0, h1, chunk)
    }

    #[test_log::test(tokio::test)]
    async fn migrated_multi_tx_block_returns_each_tx_range() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let (a, b, h0, h1, chunk) = two_tx_block();
        put_block_header(&db, &h0)?;
        put_block_header(&db, &h1)?;
        mark_migrated(&db, 0, h0.block_hash)?;
        mark_migrated(&db, 1, h1.block_hash)?;
        write_sized_submit_tx(&db, &submit_tx_header(a, 5 * chunk), 1)?;
        write_sized_submit_tx(&db, &submit_tx_header(b, 10 * chunk - 1), 1)?;

        let guard = empty_block_tree_guard();
        assert_eq!(range_of(&a, &guard, &db)?, Some((10, 14)));
        assert_eq!(range_of(&b, &guard, &db)?, Some((15, 24)));
        Ok(())
    }

    /// A tree block reads the sizes from its sealed tx bodies. No tx header
    /// is stored, so the DB cannot be the source.
    #[test_log::test(tokio::test)]
    async fn tree_multi_tx_block_reads_sizes_from_the_sealed_block() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let (a, b, h0, h1, chunk) = two_tx_block();
        let mut tree = BlockTree::new(&h0, ConsensusConfig::testing());
        let mut txs = BlockTransactions::default();
        txs.data_txs.insert(
            DataLedger::Submit,
            vec![
                submit_tx_header(a, 5 * chunk),
                submit_tx_header(b, 10 * chunk - 1),
            ],
        );
        let sealed = Arc::new(SealedBlock::new_unchecked(Arc::new(h1.clone()), txs));
        tree.add_common(
            h1.block_hash,
            &sealed,
            Arc::new(CommitmentSnapshot::default()),
            Arc::new(EpochSnapshot::default()),
            dummy_ema_snapshot(),
            ChainState::Onchain,
        )?;
        tree.mark_tip(&h1.block_hash)?;
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        assert_eq!(range_of(&a, &guard, &db)?, Some((10, 14)));
        assert_eq!(range_of(&b, &guard, &db)?, Some((15, 24)));
        Ok(())
    }

    /// A tree block whose sealed body does not list its Submit txs reads the
    /// sizes from the stored headers.
    #[test_log::test(tokio::test)]
    async fn tree_multi_tx_block_without_bodies_reads_stored_sizes() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let (a, b, h0, h1, chunk) = two_tx_block();
        write_sized_submit_tx(&db, &submit_tx_header(a, 5 * chunk), 1)?;
        write_sized_submit_tx(&db, &submit_tx_header(b, 10 * chunk - 1), 1)?;
        let guard = build_tree(h0, vec![h1]);

        assert_eq!(range_of(&a, &guard, &db)?, Some((10, 14)));
        assert_eq!(range_of(&b, &guard, &db)?, Some((15, 24)));
        Ok(())
    }

    /// A multi-tx block with a missing Submit tx header is local corruption.
    #[test_log::test(tokio::test)]
    async fn migrated_multi_tx_block_missing_header_is_err() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let (a, _b, h0, h1, chunk) = two_tx_block();
        put_block_header(&db, &h0)?;
        put_block_header(&db, &h1)?;
        mark_migrated(&db, 0, h0.block_hash)?;
        mark_migrated(&db, 1, h1.block_hash)?;
        write_sized_submit_tx(&db, &submit_tx_header(a, 5 * chunk), 1)?;

        let guard = empty_block_tree_guard();
        let err = range_of(&a, &guard, &db).expect_err("b's header is missing");
        assert!(err.to_string().contains("is missing"), "{err}");
        Ok(())
    }

    /// A layout that runs past the block's chunk total is local corruption.
    #[test_log::test(tokio::test)]
    async fn migrated_multi_tx_block_overrun_is_err() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let (a, b, h0, h1, chunk) = two_tx_block();
        put_block_header(&db, &h0)?;
        put_block_header(&db, &h1)?;
        mark_migrated(&db, 0, h0.block_hash)?;
        mark_migrated(&db, 1, h1.block_hash)?;
        write_sized_submit_tx(&db, &submit_tx_header(a, 5 * chunk), 1)?;
        write_sized_submit_tx(&db, &submit_tx_header(b, 11 * chunk), 1)?;

        let guard = empty_block_tree_guard();
        assert_eq!(range_of(&a, &guard, &db)?, Some((10, 14)));
        let err = range_of(&b, &guard, &db).expect_err("b ends past the block");
        assert!(err.to_string().contains("runs past"), "{err}");
        Ok(())
    }

    fn config_with_short_inclusion_walk() -> Config {
        let mut node_config = NodeConfig::testing();
        let consensus = node_config.consensus.get_mut();
        consensus.block_tree_depth = 2;
        consensus.mempool.tx_anchor_expiry_depth = 2;
        Config::new_with_random_peer_id(node_config)
    }

    #[test_log::test(tokio::test)]
    async fn offset_from_an_ancestor_submit_block() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let (first_tx, second_tx, genesis, submit_block, chunk_size) = two_tx_block();
        let parent = make_signed_header(
            2,
            submit_block.block_hash,
            2,
            submit_block.data_ledgers[DataLedger::Submit].total_chunks,
            vec![],
        );
        let mut tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        let mut submit_transactions = BlockTransactions::default();
        submit_transactions.data_txs.insert(
            DataLedger::Submit,
            vec![
                submit_tx_header(first_tx, 5 * chunk_size),
                submit_tx_header(second_tx, 10 * chunk_size - 1),
            ],
        );
        for (header, transactions) in [
            (&submit_block, submit_transactions),
            (&parent, BlockTransactions::default()),
        ] {
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(header.clone()),
                transactions,
            ));
            tree.add_common(
                header.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )?;
        }
        tree.mark_tip(&parent.block_hash)?;
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        let offsets = submit_start_offsets_on_branch(
            &[second_tx],
            parent.block_hash,
            &[],
            &guard,
            &db,
            &config,
        )?;

        assert_eq!(offsets.get(&second_tx), Some(&15));
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn offset_from_the_candidate_itself_for_same_block_promotion() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let chunk_size = config.consensus.chunk_size;
        let first_tx = H256::random();
        let promoted_tx = H256::random();
        let parent = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let guard = build_tree(parent.clone(), vec![]);

        let offsets = submit_start_offsets_on_branch(
            &[promoted_tx],
            parent.block_hash,
            &[
                (first_tx, 5 * chunk_size),
                (promoted_tx, 10 * chunk_size - 1),
            ],
            &guard,
            &db,
            &config,
        )?;

        assert_eq!(offsets.get(&promoted_tx), Some(&15));
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn offset_reads_the_candidates_branch_not_the_canonical_one() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let chunk_size = config.consensus.chunk_size;
        let target_tx = H256::random();
        let canonical_other_tx = H256::random();
        let candidate_other_tx = H256::random();
        for (tx_id, data_size) in [
            (target_tx, 10 * chunk_size),
            (canonical_other_tx, 5 * chunk_size),
            (candidate_other_tx, 5 * chunk_size),
        ] {
            write_sized_submit_tx(&db, &submit_tx_header(tx_id, data_size), 1)?;
        }

        let genesis = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let canonical_submit = make_signed_header(
            1,
            genesis.block_hash,
            2,
            25,
            vec![target_tx, canonical_other_tx],
        );
        let candidate_submit = make_signed_header(
            1,
            genesis.block_hash,
            1,
            25,
            vec![candidate_other_tx, target_tx],
        );
        let canonical_parent = make_signed_header(2, canonical_submit.block_hash, 4, 25, vec![]);
        let candidate_parent = make_signed_header(2, candidate_submit.block_hash, 2, 25, vec![]);

        let mut tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        for header in [
            &canonical_submit,
            &candidate_submit,
            &canonical_parent,
            &candidate_parent,
        ] {
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(header.clone()),
                BlockTransactions::default(),
            ));
            tree.add_common(
                header.block_hash,
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
                ChainState::Onchain,
            )?;
        }
        tree.mark_tip(&canonical_parent.block_hash)?;
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));

        let offsets = submit_start_offsets_on_branch(
            &[target_tx],
            candidate_parent.block_hash,
            &[],
            &guard,
            &db,
            &config,
        )?;

        assert_eq!(offsets.get(&target_tx), Some(&15));
        let snapshot = EpochSnapshot {
            config: config.clone(),
            ..Default::default()
        };
        let placements = crate::ingress_proof_coverage::resolve_live_canonical_submit_placements(
            &[target_tx],
            10 * chunk_size,
            candidate_parent.block_hash,
            candidate_parent.height,
            &config,
            &guard,
            &db,
            &snapshot,
        )?;
        assert_eq!(placements, vec![(15, 10)]);
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn offset_below_the_walk_window_uses_the_finalized_path() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let config = config_with_short_inclusion_walk();
        let (first_tx, target_tx, before_submit, submit_block, chunk_size) = two_tx_block();
        put_block_header(&db, &before_submit)?;
        put_block_header(&db, &submit_block)?;
        mark_migrated(&db, submit_block.height, submit_block.block_hash)?;
        write_sized_submit_tx(
            &db,
            &submit_tx_header(first_tx, 5 * chunk_size),
            submit_block.height,
        )?;
        write_sized_submit_tx(
            &db,
            &submit_tx_header(target_tx, 10 * chunk_size - 1),
            submit_block.height,
        )?;

        // The finalized inclusion is deliberately unreachable by hash. The
        // walk must stop at its floor before following this missing parent,
        // then resolve the older inclusion through finalized metadata.
        let walk_floor = make_signed_header(3, H256::random(), 3, 25, vec![]);
        let parent = make_signed_header(4, walk_floor.block_hash, 4, 25, vec![]);
        let guard = build_tree(walk_floor, vec![parent.clone()]);

        let offsets = submit_start_offsets_on_branch(
            &[target_tx],
            parent.block_hash,
            &[],
            &guard,
            &db,
            &config,
        )?;

        assert_eq!(offsets.get(&target_tx), Some(&15));
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn walk_reaching_genesis_does_not_use_finalized_height_zero() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let target_tx = H256::random();
        let chunk_size = config.consensus.chunk_size;

        let branch_genesis = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let canonical_genesis = make_signed_header(0, H256::zero(), 1, 5, vec![target_tx]);
        put_block_header(&db, &canonical_genesis)?;
        mark_migrated(&db, 0, canonical_genesis.block_hash)?;
        write_sized_submit_tx(&db, &submit_tx_header(target_tx, chunk_size), 0)?;
        let guard = build_tree(branch_genesis.clone(), vec![]);

        let offsets = submit_start_offsets_on_branch(
            &[target_tx],
            branch_genesis.block_hash,
            &[],
            &guard,
            &db,
            &config,
        )?;

        assert!(!offsets.contains_key(&target_tx));
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn listed_submit_tx_in_zero_delta_block_is_an_error() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let target_tx = H256::random();
        let genesis = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let malformed_submit = make_signed_header(1, genesis.block_hash, 1, 10, vec![target_tx]);
        let parent = make_signed_header(2, malformed_submit.block_hash, 2, 10, vec![]);
        write_sized_submit_tx(
            &db,
            &submit_tx_header(target_tx, config.consensus.chunk_size),
            malformed_submit.height,
        )?;
        let guard = build_tree(genesis, vec![malformed_submit, parent.clone()]);

        let error = submit_start_offsets_on_branch(
            &[target_tx],
            parent.block_hash,
            &[],
            &guard,
            &db,
            &config,
        )
        .expect_err("a listed Submit tx without a chunk span must be malformed");

        assert!(error.to_string().contains("has no chunk span"), "{error}");
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn zero_size_listed_submit_tx_is_an_error() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let target_tx = H256::random();
        let contributing_tx = H256::random();
        let chunk_size = config.consensus.chunk_size;
        let genesis = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let malformed_submit = make_signed_header(
            1,
            genesis.block_hash,
            1,
            15,
            vec![target_tx, contributing_tx],
        );
        let parent = make_signed_header(2, malformed_submit.block_hash, 2, 15, vec![]);
        write_sized_submit_tx(
            &db,
            &submit_tx_header(target_tx, 0),
            malformed_submit.height,
        )?;
        write_sized_submit_tx(
            &db,
            &submit_tx_header(contributing_tx, 5 * chunk_size),
            malformed_submit.height,
        )?;
        let guard = build_tree(genesis, vec![malformed_submit, parent.clone()]);

        let error = submit_start_offsets_on_branch(
            &[target_tx],
            parent.block_hash,
            &[],
            &guard,
            &db,
            &config,
        )
        .expect_err("a zero-size listed Submit tx must be malformed");

        assert!(error.to_string().contains("has no chunk span"), "{error}");
        Ok(())
    }

    #[test_log::test(tokio::test)]
    async fn missing_inclusion_is_absent() -> eyre::Result<()> {
        let (db, _tmp) = open_db()?;
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let missing_tx = H256::random();
        let parent = make_signed_header(0, H256::zero(), 0, 10, vec![]);
        let guard = build_tree(parent.clone(), vec![]);

        let offsets = submit_start_offsets_on_branch(
            &[missing_tx],
            parent.block_hash,
            &[],
            &guard,
            &db,
            &config,
        )?;

        assert!(!offsets.contains_key(&missing_tx));
        Ok(())
    }
}
