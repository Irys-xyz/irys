//! # Ledger Expiry Fee Distribution
//!
//! This module calculates and distributes fees to miners when data ledgers expire at epoch boundaries.
//! The primary challenge is handling transactions that span partition boundaries, requiring careful
//! filtering to ensure miners are compensated only for data they actually store.
//!
//! ## The Partition Boundary Problem
//!
//! Transactions don't align perfectly with partition boundaries. When a transaction's data size
//! doesn't divide evenly into the partition's chunk capacity, it can span multiple partitions:
//!
//! ```text
//! Partition A (chunks 0-99)   | Partition B (chunks 100-199) | Partition C (chunks 200-299)
//! ----------------------------| -----------------------------| ----------------------------
//! [Tx1: chunks 0-49]          |                              |
//! [Tx2: chunks 50-149] <------|---------> Spans A & B        |
//!                             | [Tx3: chunks 150-199]        |
//!                             | [Tx4: chunks 180-250] <------|---------> Spans B & C
//!                             |                              | [Tx5: chunks 251-299]
//! ```
//!
//! When Partition B expires, we must:
//! - Exclude Tx2 (starts in partition A - not fully contained)
//! - Include Tx3 (fully within partition B)
//! - Include Tx4 (starts in partition B - fully owned by B)
//! - Ignore Tx1 and Tx5 (not in partition B range)
//!
//! ## Detection Strategy
//!
//! 1. **Identify Boundary Blocks**: Find the earliest and latest blocks containing chunks
//!    from the expired partition. These blocks may contain transactions that extend beyond
//!    the partition boundaries.
//!
//! 2. **Track Middle Blocks**: All blocks between the boundaries contain only transactions
//!    fully within the partition range - these can be included wholesale.
//!
//! ## Filtering Logic
//!
//! ### Earliest Block
//! - Skip transactions that start before the partition boundary
//! - Include the first transaction fully contained within the partition
//! - Include all subsequent transactions in the block
//!
//! ### Latest Block
//! - Include all transactions that start within the partition
//! - Stop processing when a transaction begins after the partition end
//!
//! ### Middle Blocks
//! - Include all transactions (guaranteed to be within partition range)
//!
//! ## Algorithm Steps
//!
//! 1. **Collect Expired Partitions**: Identify which partitions have expired and their miners
//! 2. **Find Block Range**: Determine earliest, latest, and middle blocks containing partition data
//! 3. **Process Boundary Blocks**: Filter transactions at partition boundaries
//! 4. **Process Middle Blocks**: Include all transactions from middle blocks
//! 5. **Fetch Transaction Data**: Retrieve full transaction details
//! 6. **Calculate Fees**: Distribute fees proportionally among miners who stored the data

use crate::block_ancestry::{block_header_from_tree_then_db, walk_ancestors_tree_then_db};
use crate::block_discovery::get_data_tx_in_parallel;
use crate::mempool_guard::MempoolReadGuard;
use crate::shadow_tx_generator::RollingHash;
use eyre::{OptionExt as _, ensure, eyre};
use irys_database::DatabaseProvider;
use irys_database::{
    canonical_promoted_height, canonical_submit_height, db::IrysDatabaseExt as _,
    reth_db::transaction::DbTx as _, tables::MigratedBlockHashes,
};
use irys_domain::{BlockIndex, BlockTreeReadGuard, EpochSnapshot};
use irys_types::partition_resize::PartitionGeometry;
use irys_types::{
    BlockHeight, BlockIndexItem, Config, DataLedger, DataTransactionHeader, H256, IrysAddress,
    IrysBlockHeader, IrysTransactionId, LedgerChunkOffset, LedgerChunkRange, SealedBlock, U256,
    fee_distribution::TermFeeCharges,
    hardfork_config::{Activation, Cascade, ForBlock, ForEpoch},
    ledger_chunk_offset_ii,
};
use nodit::{InclusiveInterval as _, interval::ii};
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;
use std::sync::Arc;

/// Errors from the ledger-expiry fee calculation.
#[derive(Debug, thiserror::Error)]
pub enum LedgerExpiryError {
    /// The txs attributed to miners and the tx headers come from the same block
    /// reads, so a difference is a local bug: every attempt computes it again.
    #[error("the expired {ledger:?} txs attributed to miners do not match the tx headers read")]
    AttributedTxHeadersMismatch { ledger: DataLedger },
    /// The selected chunk sum does not fit in `u64`, or the parent total
    /// cannot hold that sum. A later selection can add fewer chunks.
    /// The producer drops the solution.
    #[error("{ledger:?} total_chunks overflow")]
    TotalChunksOverflow { ledger: DataLedger },
    /// Any other failure.
    #[error(transparent)]
    Other(#[from] eyre::Report),
}

/// Calculates the aggregated fees owed to miners when data ledgers expire.
///
/// This function processes expired partitions at epoch boundaries, determines which miners
/// stored the data, and calculates the appropriate fee distributions based on the term fees
/// paid by users when submitting transactions.
///
/// # Parameters
/// - `ledger_type`: The type of ledger to process (e.g., Submit, or future expiring ledgers)
///
/// # Returns
/// LedgerExpiryBalanceDelta containing reward address to fee mappings and user refunds
#[tracing::instrument(skip_all, fields(block.height = block_height, ledger.type = ?ledger_type))]
pub async fn calculate_expired_ledger_fees(
    parent_epoch_snapshot: &EpochSnapshot,
    parent_block_header: &IrysBlockHeader,
    block_height: u64,
    ledger_type: DataLedger,
    config: &Config,
    block_index: BlockIndex,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
    expect_txs_to_be_promoted: bool,
    // `ledger_type`'s cumulative `total_chunks` at the block being produced/validated.
    // Used to exclude slots written this epoch from the expiring set (they are
    // rescued by the `last_height` touch and must not be settled here).
    new_total_chunks: u64,
    // Cascade status of the epoch block being produced/validated (its own
    // timestamp — NOT the parent snapshot's). Gates ONLY the write-window
    // exclusion, mirroring the Cascade-gated `touch_active_ledger_slots`. The
    // slot-keyed minerless-slot refund (empty-`partitions` expired slots) is
    // unconditional, so for such a slot the settled set differs from pre-Cascade
    // master.
    cascade_for_block: ForBlock<Cascade>,
) -> Result<LedgerExpiryBalanceDelta, LedgerExpiryError> {
    // Fee distribution is only implemented for Submit ledger. Publish expiry
    // simply resets partitions without fee redistribution.
    assert_ne!(
        ledger_type,
        DataLedger::Publish,
        "fee distribution not supported for Publish ledger"
    );

    // Step 1: Collect expired partitions
    let expired_slots = collect_expired_partitions(
        parent_epoch_snapshot,
        block_height,
        ledger_type,
        new_total_chunks,
        cascade_for_block,
    )?;

    tracing::info!(
        "Ledger expiry check at block {}: found {} expired slots for {:?} ledger",
        block_height,
        expired_slots.len(),
        ledger_type
    );

    if expired_slots.is_empty() {
        tracing::debug!(
            "No expired partitions for {:?} ledger at block {}",
            ledger_type,
            block_height
        );
        return Ok(LedgerExpiryBalanceDelta::default());
    }

    // Step 2: Find block ranges
    let geometry = parent_epoch_snapshot.geometry();
    let block_range = match find_block_range(
        expired_slots,
        geometry,
        &block_index,
        ledger_type,
        parent_block_header.ledger_total_chunks(ledger_type),
        parent_block_header.block_hash,
        block_tree_guard,
        db,
    )? {
        Some(br) => br,
        None => {
            // Check to see if there were no chunks uploaded to this ledger slot!
            // If there wasn't, there aren't any fees to distribute
            return Ok(LedgerExpiryBalanceDelta::default());
        }
    };

    // Steps 3-5: Process boundary + middle blocks → tx → miners
    let (tx_to_miners, tx_headers) = collect_tx_to_miners_from_range(
        block_range,
        ledger_type,
        config.consensus.chunk_size,
        geometry,
        block_tree_guard,
        mempool_guard,
        db,
    )
    .await?;

    // Step 6: Transactions (read with steps 3-5)
    let all_tx_ids: Vec<_> = tx_to_miners.keys().copied().collect();

    // NC-0042 P0: resolve which of these txs were promoted **on this block's own
    // branch** before computing refunds. The refund-suppression decision must
    // never read `DataTransactionHeader::promoted_height` from the fetched header
    // — the header can be the node-local mempool copy (for a migrated block,
    // `get_data_tx_in_parallel` prefers it), where `promoted_height` is set at
    // block confirmation within the reorg window
    // (`mempool_service::apply_block_confirmed_updates`) and is therefore
    // branch-variant: two forks contesting the slot-expiry boundary would
    // disagree about whether a tx was promoted → divergent refund sets →
    // consensus fork. `resolve_promoted_on_branch` answers purely from the
    // block's parent ancestry (by-hash), mirroring `resolve_submit_inclusion`.
    // Only the Submit ledger refunds (`expect_txs_to_be_promoted`); for term
    // ledgers the walk is skipped entirely.
    let promoted_on_branch = if expect_txs_to_be_promoted {
        resolve_promoted_on_branch(
            &all_tx_ids,
            parent_block_header.block_hash,
            block_height,
            config,
            block_tree_guard,
            db,
        )?
    } else {
        BTreeSet::new()
    };

    // The headers come from the same block reads as steps 3-5, so a block that is
    // still in the block tree is not read from the mempool here either.
    // No sort here: `aggregate_balance_deltas` sorts by `compare_tx` (it owns the
    // "refunds sorted by tx_id" determinism invariant), so a sort at this site is
    // redundant.
    let transactions: Vec<DataTransactionHeader> = tx_headers.into_values().collect();

    // Step 7: Calculate fees
    tracing::debug!(
        "Processing {} transactions for fee distribution to {} unique miners",
        transactions.len(),
        tx_to_miners
            .values()
            .flat_map(|v| v.iter())
            .collect::<std::collections::HashSet<_>>()
            .len()
    );

    let fees = aggregate_balance_deltas(
        transactions,
        &tx_to_miners,
        parent_epoch_snapshot,
        config,
        expect_txs_to_be_promoted,
        &promoted_on_branch,
    )?;

    let total_fees = fees
        .reward_balance_increment
        .values()
        .fold(U256::from(0), |acc, (fee, _)| acc.saturating_add(*fee));

    tracing::info!(
        "Calculated fees for {} reward addresses, total fees: {}",
        fees.reward_balance_increment.len(),
        total_fees
    );

    Ok(fees)
}

/// Producer/validator-shared orchestration of [`calculate_expired_ledger_fees`]
/// across the expiring data ledgers: always the Submit ledger (promotion expected
/// → perm-fee refunds for unpromoted txs), plus — only when Cascade is active for
/// the epoch — the OneYear and ThirtyDay term ledgers (no promotion). Returns the
/// merged delta.
///
/// This is the single home for the three-call pattern so producer↔validator parity
/// is **mechanical, not hand-maintained**: both sides pass the same
/// `cascade_for_block` (the block's OWN timestamp — gates the write-window
/// exclusion to match `touch_active_ledger_slots`; a distinct type from the
/// epoch-lagging state, so the two cannot be swapped) and `cascade_for_epoch`
/// (gates whether the term ledgers settle at all). The ONLY legitimate difference —
/// each ledger's cumulative `total_chunks` at this block — is supplied by
/// `new_total_chunks`: the producer computes `parent + chunks_added`; the validator
/// reads the same value from the header after prevalidation has checked it equals
/// that formula.
pub async fn calculate_all_expired_ledger_fees(
    parent_epoch_snapshot: &EpochSnapshot,
    parent_block_header: &IrysBlockHeader,
    block_height: u64,
    config: &Config,
    block_index: &BlockIndex,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
    cascade_for_block: ForBlock<Cascade>,
    cascade_for_epoch: ForEpoch<Cascade>,
    new_total_chunks: impl Fn(DataLedger) -> u64,
) -> Result<LedgerExpiryBalanceDelta, LedgerExpiryError> {
    let mut result = calculate_expired_ledger_fees(
        parent_epoch_snapshot,
        parent_block_header,
        block_height,
        DataLedger::Submit,
        config,
        block_index.clone(),
        block_tree_guard,
        mempool_guard,
        db,
        true, // Submit: expect promotion — refund the perm fee for unpromoted txs
        new_total_chunks(DataLedger::Submit),
        cascade_for_block,
    )
    .await?;

    // Term ledgers (no promotion) only settle once Cascade is active for the epoch.
    if cascade_for_epoch.is_active() {
        for ledger in [DataLedger::OneYear, DataLedger::ThirtyDay] {
            let delta = calculate_expired_ledger_fees(
                parent_epoch_snapshot,
                parent_block_header,
                block_height,
                ledger,
                config,
                block_index.clone(),
                block_tree_guard,
                mempool_guard,
                db,
                false, // term ledgers: no promotion expected
                new_total_chunks(ledger),
                cascade_for_block,
            )
            .await?;
            result.merge(delta)?;
        }
    }

    Ok(result)
}

/// Boundary + middle block processing (algorithm steps 3-5): maps every tx in the
/// expired chunk ranges to the miners who stored it.
///
/// Shared by [`calculate_expired_ledger_fees`] (fee/refund distribution) and
/// [`expired_submit_tx_ids`] (NC-0042 non-promotability set) so the two cannot
/// disagree about which txs an expired slot contains — the structural flaw the
/// cycle-math approximation introduced (see NC-0042 §4b).
///
/// Also returns the header of each attributed tx (same keys as the miner map),
/// read once from its block by [`ledger_tx_headers_of_block`].
async fn collect_tx_to_miners_from_range(
    block_range: BlockRange,
    ledger_type: DataLedger,
    chunk_size: u64,
    geometry: PartitionGeometry,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
) -> Result<
    (
        BTreeMap<IrysTransactionId, Arc<Vec<IrysAddress>>>,
        BTreeMap<IrysTransactionId, DataTransactionHeader>,
    ),
    LedgerExpiryError,
> {
    let same_block = block_range.min_block.block_hash == block_range.max_block.block_hash;
    tracing::info!(
        "Processing boundary blocks: min_block height={}, max_block height={}, same_block={}",
        block_range.min_block.height,
        block_range.max_block.height,
        same_block
    );

    // Per-tx attribution is keyed on the slot containing each tx's START offset
    // (NC-0042 R4), so every block — boundary or middle — is processed against the
    // same un-merged `slot_miners` map rather than a per-block miner union.
    let slot_miners = &block_range.slot_miners;

    // Process the earliest boundary. For the sole-block case (min == max), process
    // it as BOTH earliest and latest so both ends of the expired range are trimmed.
    // (Trimming only the start — the old behavior — over-included the next slot's
    // txs, which diverged from the exact per-candidate promotion filter; NC-0042 §4b.)
    let (earliest_miners, earliest_headers) = process_block_txs(
        block_range.min_block.block_hash,
        block_range.min_block.base,
        block_range.min_block.chunk_range,
        true,       // is_earliest
        same_block, // is_latest only when this is also the sole (max) block
        ledger_type,
        chunk_size,
        geometry,
        slot_miners,
        block_tree_guard,
        mempool_guard,
        db,
    )
    .await?;

    // Middle (fully-interior) blocks: no trim (they lie entirely within the
    // expired range), but still attributed per-slot by tx start offset — a middle
    // block can straddle a slot boundary too. The boundary blocks share the same
    // global range, so reuse it for the (unused) trim arguments.
    let (middle_miners, middle_headers) = process_middle_blocks(
        &block_range.middle_blocks,
        block_range.min_block.chunk_range,
        ledger_type,
        chunk_size,
        geometry,
        slot_miners,
        block_tree_guard,
        mempool_guard,
        db,
    )
    .await?;

    let mut tx_to_miners = BTreeMap::new();
    let mut tx_headers = BTreeMap::new();
    tx_to_miners.extend(earliest_miners);
    tx_headers.extend(earliest_headers.into_iter().map(|tx| (tx.id, tx)));

    // Different blocks: process the latest boundary separately and extend.
    if !same_block {
        let (latest_miners, latest_headers) = process_block_txs(
            block_range.max_block.block_hash,
            block_range.max_block.base,
            block_range.max_block.chunk_range,
            false, // is_earliest
            true,  // is_latest — max block trims only the end
            ledger_type,
            chunk_size,
            geometry,
            slot_miners,
            block_tree_guard,
            mempool_guard,
            db,
        )
        .await?;
        tracing::info!(
            "Collected transactions: earliest={}, latest={}, middle={}",
            tx_to_miners.len(),
            latest_miners.len(),
            middle_miners.len(),
        );
        tx_to_miners.extend(latest_miners);
        tx_headers.extend(latest_headers.into_iter().map(|tx| (tx.id, tx)));
    } else {
        tracing::info!(
            "Collected transactions: earliest={}, middle={}",
            tx_to_miners.len(),
            middle_miners.len(),
        );
    }

    tx_to_miners.extend(middle_miners);
    tx_headers.extend(middle_headers.into_iter().map(|tx| (tx.id, tx)));

    // The fee step pays each header's tx from the miner map, so a tx in the miner
    // map with no header would get no fee and no error.
    if !tx_to_miners.keys().eq(tx_headers.keys()) {
        return Err(LedgerExpiryError::AttributedTxHeadersMismatch {
            ledger: ledger_type,
        });
    }

    Ok((tx_to_miners, tx_headers))
}

/// NC-0042 §4b/§4c: the set of Submit-ledger transaction ids whose storage has
/// **expired as of `block_height`** — i.e. txs whose Submit storage is already
/// expired at this block height, so they are perm-fee-refunded (now or at the
/// next epoch settlement) and therefore must never be promoted.
///
/// Near-expiry is not disqualifying by itself: a tx may still be promoted even
/// if its lowest slot is close to expiry, because its storage can span later
/// slots and remains promotable until it has actually expired.
///
/// It is derived from the *same* expired-partition → block → tx walk that
/// `calculate_expired_ledger_fees` uses for refunds, so the "is this tx
/// refunded?" and "may this tx be promoted?" decisions cannot diverge.
///
/// Unlike the refund pipeline (which keys on *newly* expiring slots, acting once
/// per slot), this keys on [`EpochSnapshot::get_all_expired_term_slot_indexes`]
/// (inclusive of slots that expired at an earlier epoch), so a tx remains
/// non-promotable for every block at-or-after its slot's expiry — covering both
/// the same-block (epoch) collision and the cross-block double-pay.
///
/// Miners are irrelevant here (no fee attribution), so a sentinel miner is used
/// purely to satisfy the boundary-filter's non-empty-miners requirement; the
/// returned value is the tx-id set only.
///
/// # Retained as a test-only oracle
///
/// Production no longer materializes this whole-history set on every block — it
/// was O(expired-partition history) per produced/validated block. The producer
/// filter and validator check now use the per-candidate `is_submit_storage_expired`
/// (O(candidate txs) per block). This walk is kept as the **differential-test
/// oracle**: a tx is in this set iff `is_submit_storage_expired` returns `true`
/// for it, and that equivalence is asserted against real chain state.
#[cfg(any(test, feature = "test-utils"))]
#[tracing::instrument(skip_all, fields(block.height = block_height))]
pub async fn expired_submit_tx_ids(
    parent_epoch_snapshot: &EpochSnapshot,
    parent_block_header: &IrysBlockHeader,
    block_height: u64,
    config: &Config,
    // Cascade status of the block being produced/validated (its OWN timestamp),
    // NOT the parent epoch snapshot's. Must mirror exactly what production passes
    // to `expired_submit_range`, so this differential-test oracle stays faithful
    // at the activation epoch boundary (NC-0042) — previously this derived it from
    // `parent_epoch_snapshot.epoch_block.timestamp_secs()`, which lags the block.
    cascade_for_block: ForBlock<Cascade>,
    block_index: BlockIndex,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<std::collections::BTreeSet<IrysTransactionId>> {
    let slot_indexes = parent_epoch_snapshot.get_all_expired_term_slot_indexes(
        DataLedger::Submit,
        block_height,
        cascade_for_block,
        parent_block_header.ledger_total_chunks(DataLedger::Submit),
    );
    if slot_indexes.is_empty() {
        return Ok(std::collections::BTreeSet::new());
    }

    // Miners are irrelevant here — only the tx-id keys are read. The walk
    // includes a slot's txs whenever the slot is present in the map (an empty
    // miner list works too — see the minerless-slot settlement path); the
    // sentinel address is never read.
    let expired_slots: BTreeMap<SlotIndex, Vec<IrysAddress>> = slot_indexes
        .into_iter()
        .map(|i| (SlotIndex::new(i as u64), vec![IrysAddress::ZERO]))
        .collect();

    let geometry = parent_epoch_snapshot.geometry();
    let block_range = match find_block_range(
        expired_slots,
        geometry,
        &block_index,
        DataLedger::Submit,
        parent_block_header.ledger_total_chunks(DataLedger::Submit),
        parent_block_header.block_hash,
        block_tree_guard,
        db,
    )? {
        Some(br) => br,
        // No chunks were ever uploaded into the expired slot ranges.
        None => return Ok(std::collections::BTreeSet::new()),
    };

    let (tx_to_miners, _) = collect_tx_to_miners_from_range(
        block_range,
        DataLedger::Submit,
        config.consensus.chunk_size,
        geometry,
        block_tree_guard,
        mempool_guard,
        db,
    )
    .await?;

    Ok(tx_to_miners.into_keys().collect())
}

/// Test-only convenience that combines [`expired_submit_range`] (computed once)
/// with [`submit_tx_expired`] (per candidate) into a single per-`txid` verdict.
///
/// Production does NOT call this: both the producer (`tx_selector`) and the
/// validator (`block_validation`) hoist `expired_submit_range` out of their
/// candidate loops and call `submit_tx_expired` directly. The branch-determinism
/// rationale lives on those two functions. Kept here as the differential-test
/// counterpart to the [`expired_submit_tx_ids`] walk oracle.
#[cfg(any(test, feature = "test-utils"))]
#[tracing::instrument(level = "debug", skip_all, fields(tx.id = %txid, block.height = block_height))]
pub async fn is_submit_storage_expired(
    txid: IrysTransactionId,
    block_height: u64,
    parent_epoch_snapshot: &EpochSnapshot,
    parent_block_header: &IrysBlockHeader,
    config: &Config,
    // The block-under-test's own Cascade status — see `expired_submit_tx_ids`.
    cascade_for_block: ForBlock<Cascade>,
    block_index: &BlockIndex,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<bool> {
    let Some(range) = expired_submit_range(
        block_height,
        parent_epoch_snapshot,
        parent_block_header,
        cascade_for_block,
    )?
    else {
        return Ok(false);
    };
    submit_tx_expired(
        txid,
        &range,
        config,
        block_index,
        block_tree_guard,
        mempool_guard,
        db,
    )
    .await
}

/// Block-level inputs for the §4b/§4c Submit-expiry check, computed once per
/// block and reused across every publish candidate via [`submit_tx_expired`].
///
/// Every field is a pure function of the block's **own parent** — never this
/// node's canonical tip or migration-lagged block index — so the verdict is
/// identical across nodes (NC-0042 F2 branch-determinism).
#[derive(Debug, Clone, Copy)]
pub struct ExpiredSubmitRange {
    /// The block being produced/validated (caps the canonical Submit lookup).
    block_height: u64,
    /// Exclusive end of the expired chunk range `[0, range_end)`, bounded by the
    /// parent header's recorded Submit total.
    range_end: u64,
    /// The block's own parent hash — root of the branch-correct ancestry walk
    /// used to resolve a candidate's Submit inclusion. Never the node's tip.
    parent_block_hash: H256,
}

/// Computes the [`ExpiredSubmitRange`] for `block_height`, or `None` if no Submit
/// storage has expired as of this block (nothing to filter).
///
/// `range_end` is bounded by the **parent header's** recorded Submit total only —
/// a pure function of the block's own parent, identical on every node regardless
/// of that node's migration-lagged block-index tip (NC-0042 F2). The branch-
/// correct mapping from a candidate's inclusion to a chunk offset happens later,
/// per candidate, in [`submit_tx_expired`]. `cascade_for_block` MUST be the
/// Cascade status of the block being produced/validated; pre-Cascade replay
/// keeps the old allocation-anchored unwritten-slot expiry behavior.
pub fn expired_submit_range(
    block_height: u64,
    parent_epoch_snapshot: &EpochSnapshot,
    parent_block_header: &IrysBlockHeader,
    cascade_for_block: ForBlock<Cascade>,
) -> eyre::Result<Option<ExpiredSubmitRange>> {
    let parent_total = parent_block_header.ledger_total_chunks(DataLedger::Submit);
    let slot_indexes = parent_epoch_snapshot.get_all_expired_term_slot_indexes(
        DataLedger::Submit,
        block_height,
        cascade_for_block,
        parent_total,
    );
    let Some(&max_expired_slot) = slot_indexes.iter().max() else {
        return Ok(None);
    };

    // Expired Submit slots must be a prefix of the written data. Post-Cascade
    // only fully-written slots expire (the write frontier's slot stays live),
    // unwritten preallocated slots never expire, and Submit data is append-only,
    // so once a higher slot has written data, later writes cannot return to keep
    // a lower slot live while that higher written slot expires. If this guard
    // ever fires, the promotion filter would over-approximate real expired txs
    // and must fail loud rather than silently diverge.
    if let Some((i, &slot)) = slot_indexes
        .iter()
        .enumerate()
        .find(|&(i, &slot)| slot != i)
    {
        eyre::bail!(
            "expired Submit slot set {slot_indexes:?} is not a contiguous prefix from 0 \
             (slot {slot} at position {i}) — the [0, range_end) promotion-filter \
             assumption is violated; refusing to over-approximate (NC-0042)"
        );
    }

    // End of the expired chunk range = end of the highest expired slot, clamped
    // to data actually written *as of the parent*. Expired slots form a prefix
    // from slot 0, so the range is `[0, range_end)`. Bounding by the parent
    // header (not this node's block-index tip) is what makes the verdict
    // branch-deterministic.
    let p = parent_epoch_snapshot.partition_chunks();
    // Fail loud on a zero partition size rather than silently disabling the
    // §4b/§4c filter: with `p == 0`, `range_end` would collapse to 0 and this
    // function would return `Ok(None)` (no candidate filtered), while the refund
    // walk (`filter_transactions_by_chunk_range`) bails — an asymmetric silent
    // bypass. `Config::validate` also rejects `p == 0`; this guards any path that
    // bypassed validation (NC-0042).
    if p == 0 {
        eyre::bail!("num_chunks_in_partition must be non-zero for Submit-expiry range math");
    }
    // `max_expired_slot` is a slot index (usize); the checked conversion documents
    // the invariant and `saturating_add` keeps the lone `+1` from wrapping.
    let max_expired_slot = u64::try_from(max_expired_slot)
        .map_err(|_| eyre::eyre!("expired Submit slot index does not fit in u64"))?;
    let range_end = max_expired_slot
        .saturating_add(1)
        .saturating_mul(p)
        .min(parent_total);
    if range_end == 0 {
        return Ok(None);
    }

    Ok(Some(ExpiredSubmitRange {
        block_height,
        range_end,
        parent_block_hash: parent_block_header.block_hash,
    }))
}

/// Per-candidate verdict against a precomputed [`ExpiredSubmitRange`]: is
/// `txid`'s Submit storage expired as of `range.block_height`?
///
/// Branch-correct: `txid`'s Submit inclusion is resolved from the block's **own
/// parent ancestry** (migrated inclusions via `canonical_submit_height`, branch-
/// invariant for the already-expired inclusions this acts on — below the reorg
/// floor; see `resolve_submit_inclusion`; un-migrated inclusions via a by-hash
/// parent walk — never the node's canonical tip or migration-lagged index). The verdict
/// is then a pure offset comparison: expired iff the candidate's Submit start
/// offset is `< range_end`. A candidate with no resolvable Submit inclusion on
/// this branch yields `false`.
#[tracing::instrument(level = "debug", skip_all, fields(tx.id = %txid))]
pub async fn submit_tx_expired(
    txid: IrysTransactionId,
    range: &ExpiredSubmitRange,
    config: &Config,
    block_index: &BlockIndex,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<bool> {
    let Some(inc) =
        resolve_submit_inclusion(txid, range, config, block_index, block_tree_guard, db)?
    else {
        // No Submit inclusion resolvable on this branch → cannot have expired.
        return Ok(false);
    };

    // Offset verdict against the expired range `[0, range_end)`. The block span
    // decides outright unless `range_end` falls strictly inside the inclusion
    // block, in which case the candidate's exact start offset settles it.
    match submit_span_verdict(inc.base, inc.total, range.range_end) {
        Some(verdict) => Ok(verdict),
        None => {
            // An un-migrated inclusion block was found in the block tree by the
            // walk; use the sealed block taken under that same tree lock.
            let headers = match &inc.sealed_block {
                Some(sealed_block) => {
                    ledger_tx_headers_of_sealed_block(sealed_block, DataLedger::Submit)?
                }
                None => {
                    ledger_tx_headers_of_block(
                        inc.block_hash,
                        DataLedger::Submit,
                        block_tree_guard,
                        mempool_guard,
                        db,
                    )
                    .await?
                }
            };
            let ordered: Vec<(IrysTransactionId, u64)> =
                headers.iter().map(|h| (h.id, h.data_size)).collect();
            let start_offset =
                submit_tx_start_offset(txid, &ordered, inc.base, config.consensus.chunk_size);
            Ok(start_offset.is_some_and(|offset| offset < range.range_end))
        }
    }
}

/// Pure block-span decision: given an inclusion block's `[base, total)` Submit
/// chunk span and the expired range end, is the candidate expired?
/// `Some(true)`  → the whole block lies before `range_end`.
/// `Some(false)` → the block starts at/after `range_end`.
/// `None`        → `range_end` falls strictly inside the block; the caller must
///                  consult the candidate's exact start offset.
fn submit_span_verdict(base: u64, total: u64, range_end: u64) -> Option<bool> {
    if total <= range_end {
        Some(true)
    } else if base >= range_end {
        Some(false)
    } else {
        None
    }
}

/// A candidate's branch-correct Submit inclusion: the block that introduced it
/// into the Submit ledger, with the cumulative chunk offsets bracketing it.
struct SubmitInclusion {
    /// Hash of the inclusion block.
    block_hash: H256,
    /// Cumulative Submit chunks *before* the inclusion block (its start offset).
    base: u64,
    /// Cumulative Submit chunks *through* the inclusion block.
    total: u64,
    /// The inclusion block as stored in the block tree, taken under the tree
    /// lock of the ancestry walk. `None` when the canonical index resolved the
    /// inclusion (migrated block).
    sealed_block: Option<Arc<SealedBlock>>,
}

/// Resolves `txid`'s Submit inclusion along the **block's own parent ancestry**
/// (`range.parent_block_hash`) — never the node's canonical tip.
///
/// Fast path: `canonical_submit_height` resolves migrated inclusions in O(1)
/// from the canonical index / `MigratedBlockHashes`. Migrated rows are only
/// branch-invariant BELOW the reorg floor — a deep reorg can rewrite
/// them up to `block_tree_depth` deep. This is safe HERE because
/// `submit_tx_expired` only acts on *expired* Submit slots, and `Config::validate`
/// requires a slot's lifetime (`submit_ledger_epoch_length * num_blocks_in_epoch`)
/// to exceed `block_tree_depth`, so any expired tx's inclusion sits below the
/// reorg floor and the height is authoritative on every branch. (See the
/// fork-awareness note above `canonical_metadata_height` in `database.rs`.)
///
/// Slow path (only when the inclusion is un-migrated, i.e. the fast path returns
/// `None`): walk the parent chain by hash up to `tx_anchor_expiry_depth` blocks
/// (config-asserted `>= block_migration_depth`, so the walk covers the entire
/// un-migrated window) looking for `txid` in each block's Submit `tx_ids`. The
/// inclusion block's predecessor total comes from the tree, or — if the
/// predecessor is below the tree window — from the canonical index, gated by
/// `MigratedBlockHashes` so a side-fork ancestor can never be mistaken for the
/// canonical block at that height (the C1 guard). No `get_canonical_chain` or
/// height→hash tree lookup is ever used.
fn resolve_submit_inclusion(
    txid: IrysTransactionId,
    range: &ExpiredSubmitRange,
    config: &Config,
    block_index: &BlockIndex,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<Option<SubmitInclusion>> {
    // Fast path: migrated inclusion (branch-invariant below the reorg floor, where
    // the slot-lifetime invariant keeps expired txs — see the doc above). Capped at
    // the parent — Submit inclusion is strictly before the block being evaluated.
    let max_height = range.block_height.saturating_sub(1);
    if let Some(h) = db.view_eyre(|tx| canonical_submit_height(tx, &txid, max_height))? {
        let item = block_index
            .get_item(h)
            .ok_or_eyre("canonical_submit_height returned a height absent from the block index")?;
        let total = ledger_total_of_index_item(&item, DataLedger::Submit);
        let base = if h == 0 {
            0
        } else {
            block_index
                .get_item(h - 1)
                .map(|i| ledger_total_of_index_item(&i, DataLedger::Submit))
                .ok_or_eyre(
                    "migrated predecessor must be indexed \
                     (below the reorg floor → finalized)",
                )?
        };
        return Ok(Some(SubmitInclusion {
            block_hash: item.block_hash,
            base,
            total,
            sealed_block: None,
        }));
    }

    // Slow path: un-migrated inclusion — walk the parent ancestry by hash. The
    // walk logic lives in the pure `walk_submit_inclusion` so the branch-
    // correctness rules (by-hash traversal, C1 side-fork guard) are unit-testable
    // with in-memory maps; here we back it with the live tree, the block index,
    // and `MigratedBlockHashes`.
    let max_walk = config.consensus.mempool.tx_anchor_expiry_depth as u64;
    let tree = block_tree_guard.read();
    let resolved = walk_submit_inclusion(
        range.parent_block_hash,
        max_walk,
        |hash| {
            tree.get_block(hash).map(|header| WalkBlock {
                height: header.height,
                prev_hash: header.previous_block_hash,
                submit_total: header.ledger_total_chunks(DataLedger::Submit),
                includes_txid: block_includes_ledger_tx(header, DataLedger::Submit, &txid),
            })
        },
        |height| {
            block_index
                .get_item(height)
                .map(|item| ledger_total_of_index_item(&item, DataLedger::Submit))
        },
        // C1 gate input: is `hash` the canonical block at `height` per
        // `MigratedBlockHashes`? (shared with `assert_canonical_via_mbh`.)
        |hash, height| is_canonical_at(db, hash, height),
    )?;
    Ok(resolved.map(|(block_hash, base, total)| SubmitInclusion {
        block_hash,
        base,
        total,
        sealed_block: tree.get_sealed_block(&block_hash),
    }))
}

/// Dependency-free view of a block needed by [`walk_submit_inclusion`].
#[derive(Clone, Copy)]
struct WalkBlock {
    height: u64,
    prev_hash: H256,
    /// Cumulative Submit chunks through this block.
    submit_total: u64,
    /// Whether this block's Submit ledger includes the candidate txid.
    includes_txid: bool,
}

/// Pure branch-correct ancestry walk — the testable core of
/// [`resolve_submit_inclusion`]'s slow path. Walks the parent chain **by hash**
/// from `parent_hash` (never the node's canonical tip) for at most `max_walk`
/// steps, looking for the block that includes the candidate. When found, the
/// predecessor's cumulative Submit total (the inclusion's `base` offset) comes
/// from the tree if present, otherwise from the canonical index — but only after
/// `is_canonical_at` confirms the predecessor hash is the canonical block at that
/// height (the **C1 side-fork guard**, so a side-fork ancestor's chunks are never
/// misattributed; `block_tree_depth > block_migration_depth` guarantees such a
/// predecessor is indexed). Returns `(block_hash, base, total)`.
fn walk_submit_inclusion(
    parent_hash: H256,
    max_walk: u64,
    header_by_hash: impl Fn(&H256) -> Option<WalkBlock>,
    index_submit_total_at: impl Fn(u64) -> Option<u64>,
    is_canonical_at: impl Fn(H256, u64) -> eyre::Result<bool>,
) -> eyre::Result<Option<(H256, u64, u64)>> {
    let mut cursor = parent_hash;
    let mut steps = 0_u64;
    while steps <= max_walk {
        let Some(block) = header_by_hash(&cursor) else {
            break; // fell out of the retained tree window
        };
        if block.includes_txid {
            let total = block.submit_total;
            // Predecessor total, branch-correct.
            let base = if block.height == 0 {
                0
            } else if let Some(prev) = header_by_hash(&block.prev_hash) {
                prev.submit_total
            } else {
                // Predecessor below the tree window → canonical index, C1-gated.
                let prev_height = block.height - 1;
                if !is_canonical_at(block.prev_hash, prev_height)? {
                    return Err(c1_non_canonical_ancestor_err(prev_height, block.prev_hash));
                }
                index_submit_total_at(prev_height).ok_or_eyre(
                    "Submit-expiry walk: predecessor below block_tree window must be \
                     indexed (block_tree_depth > block_migration_depth)",
                )?
            };
            return Ok(Some((cursor, base, total)));
        }
        cursor = block.prev_hash;
        steps += 1;
    }
    Ok(None)
}

/// Whether `header` includes `txid` in `ledger`'s per-block `tx_ids`.
///
/// For `Submit` this is plain membership. For `Publish` it is the **branch-correct
/// promotion signal**: a tx's promotion is recorded by adding its id to the
/// promoting block's Publish ledger (`mempool_service` derives the mempool
/// `promoted_height` from exactly this set), so Publish membership on a branch is
/// the branch-correct "was this tx promoted here?" answer.
fn block_includes_ledger_tx(
    header: &IrysBlockHeader,
    ledger: DataLedger,
    txid: &IrysTransactionId,
) -> bool {
    header
        .get_data_ledger_tx_ids_ordered(ledger)
        .is_some_and(|ids| ids.contains(txid))
}

/// Branch-correct set of `candidate_txids` that were **promoted on the
/// block-being-settled's own branch** — the refund-suppression analogue of
/// [`resolve_submit_inclusion`] and the fix for the NC-0042 P0 consensus-fork
/// vector.
///
/// The fetched [`DataTransactionHeader::promoted_height`] is node-local mempool
/// state: it is set at block confirmation *within the reorg window*
/// (`mempool_service::apply_block_confirmed_updates`) and cleared only on reorg,
/// so it is **branch-variant**. Gating a perm-fee refund on it lets two forks
/// contesting a slot-expiry boundary compute different refund sets — a divergent
/// shadow-tx/treasury set → consensus fork. The answer here is instead a pure
/// function of the block's **own parent ancestry** (`parent_block_hash`), never
/// the node's canonical tip or live mempool.
///
/// Primary path — branch walk: from `parent_block_hash`, walk the parent chain
/// **by hash** (retained tree first, DB fallback for tree-evicted headers — as in
/// the validator's `get_previous_tx_inclusions`) over the full reorg window
/// ([`prior_inclusion_walk_depth`] = `max(tx_anchor_expiry_depth,
/// block_tree_depth)`), marking any candidate found in a block's Publish ledger
/// as promoted. Walking the entire reorg window guarantees every branch-variant
/// (recent) promotion is resolved here by-hash on this block's own branch.
///
/// Finalized fallback — [`canonical_promoted_height`]: for candidates NOT found
/// by the walk, consult the MBH-verified canonical promotion height, capped
/// strictly **below the walked window**. Below the reorg floor
/// `MigratedBlockHashes` is branch-invariant (see `canonical_metadata_height` in
/// `irys_database`), so an old finalized promotion (one made long before expiry,
/// outside the reorg window) resolves identically on every node/branch.
pub(crate) fn resolve_promoted_on_branch(
    candidate_txids: &[IrysTransactionId],
    parent_block_hash: H256,
    block_height: u64,
    config: &Config,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<BTreeSet<IrysTransactionId>> {
    Ok(resolve_promotion_heights_on_branch(
        candidate_txids,
        parent_block_hash,
        block_height,
        config,
        block_tree_guard,
        db,
    )?
    .into_keys()
    .collect())
}

/// [`resolve_promoted_on_branch`], keeping the height of the Publish block
/// that promoted each tx.
pub(crate) fn resolve_promotion_heights_on_branch(
    candidate_txids: &[IrysTransactionId],
    parent_block_hash: H256,
    block_height: u64,
    config: &Config,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<BTreeMap<IrysTransactionId, u64>> {
    // No candidates → nothing to resolve; skip the tree/DB ancestry walk entirely.
    if candidate_txids.is_empty() {
        return Ok(BTreeMap::new());
    }

    let walk_depth = crate::block_validation::prior_inclusion_walk_depth(config);
    let walk_min_height = block_height.saturating_sub(walk_depth);

    let mut remaining: BTreeSet<IrysTransactionId> = candidate_txids.iter().copied().collect();
    let mut promoted: BTreeMap<IrysTransactionId, u64> = BTreeMap::new();

    // Primary path: by-hash parent walk over the reorg window. An in-window
    // ancestor missing from BOTH the tree and the DB is a local inconsistency
    // and fails loud (classified NodeFault upstream), never a silent
    // under-suppression that could diverge from a healthy node.
    walk_ancestors_tree_then_db(
        block_tree_guard,
        db,
        parent_block_hash,
        walk_min_height,
        |header| {
            remaining.retain(|txid| {
                if block_includes_ledger_tx(header, DataLedger::Publish, txid) {
                    promoted.insert(*txid, header.height);
                    false
                } else {
                    true
                }
            });
            Ok(if remaining.is_empty() {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            })
        },
    )
    .map_err(|err| {
        eyre!(
            "expiry promotion walk from parent {parent_block_hash} below height \
             {block_height} failed: {err}"
        )
    })?;

    // Finalized fallback: a promotion older than the walked window is below the
    // reorg floor, where MBH (and thus `canonical_promoted_height`) is
    // branch-invariant. Cap strictly below the window so a reorg-mutable height
    // can never be trusted here — the walk already covered that band by hash.
    // (The validator's sibling fallback in `data_txs_are_valid` caps the same
    // way — strictly below its own walk window, not just at the reorg floor.
    // Keep the two cap forms in sync when the walk depth or reorg ceiling
    // changes.)
    if !remaining.is_empty() {
        let max_height = walk_min_height.saturating_sub(1);
        db.view_eyre(|tx| {
            for txid in &remaining {
                if let Some(height) = canonical_promoted_height(tx, txid, max_height)? {
                    promoted.insert(*txid, height);
                }
            }
            Ok(())
        })?;
    }

    Ok(promoted)
}

/// Cumulative chunk total for `ledger` from a migrated block-index item
/// (`0` if the ledger is absent — pre-Cascade / inactive).
fn ledger_total_of_index_item(item: &BlockIndexItem, ledger: DataLedger) -> u64 {
    item.ledgers
        .iter()
        .find(|l| l.ledger == ledger)
        .map(|l| l.total_chunks)
        .unwrap_or(0)
}

/// Is `hash` the canonical block at `height` per `MigratedBlockHashes`? The
/// single C1 read, shared by the pure walk (`walk_submit_inclusion`, via a
/// closure) and `assert_canonical_via_mbh`. (`block_tree_depth >
/// block_migration_depth` guarantees a predecessor below the tree window is
/// indexed, so `false` here means a genuinely non-canonical ancestor.)
fn is_canonical_at(db: &DatabaseProvider, hash: H256, height: u64) -> eyre::Result<bool> {
    let canonical = db.view_eyre(|tx| Ok(tx.get::<MigratedBlockHashes>(height)?))?;
    Ok(canonical == Some(hash))
}

/// Unified C1 side-fork error: the expiry walk reached a block that is not the
/// canonical block at `height` — i.e. it descended onto a side-fork ancestor off
/// the validated block's own branch. Shared by the pure walk
/// (`walk_submit_inclusion`) and [`assert_canonical_via_mbh`].
fn c1_non_canonical_ancestor_err(height: u64, hash: H256) -> eyre::Report {
    eyre::eyre!(
        "expiry walk reached a non-canonical ancestor at height {height} \
         (supplied {hash}) — off the validated block's branch (C1 guard)"
    )
}

/// C1 side-fork guard: confirm `hash` is the canonical block at `height` per
/// `MigratedBlockHashes` before trusting a height-keyed (canonical-only) index
/// lookup for it. Without this, a walk that descended onto a side-fork ancestor
/// below the block-tree window would attribute the canonical block's chunks to
/// the wrong block.
fn assert_canonical_via_mbh(db: &DatabaseProvider, hash: H256, height: u64) -> eyre::Result<()> {
    if !is_canonical_at(db, hash, height)? {
        return Err(c1_non_canonical_ancestor_err(height, hash));
    }
    Ok(())
}

/// Branch-correct resolution of the canonical block that introduced chunk
/// `offset` in `ledger`, as a pure function of the block's **own parent
/// ancestry** (`parent_hash`) — never the node's canonical tip or migration-
/// lagged index frontier (NC-0042 R1). Returns `(height, block_hash, base,
/// block_total)` where `base` is the cumulative `ledger` total *before* the block
/// (its start offset) and `block_total` is the cumulative total *through* it.
/// `base` is resolved from the same branch-correct ancestry as the block itself,
/// so a boundary block's start offset never falls back to the migrated-only index
/// (NC-0042 R1: that fallback errored on an un-migrated boundary predecessor).
///
/// Fast path: offsets below the migrated index tip resolve via the index binary
/// search (finalized ⇒ branch-invariant, O(log n)). Slow path: offsets in the
/// un-migrated tail are resolved by walking the parent chain BY HASH (`get_block`
/// + `previous_block_hash`); a predecessor below the block-tree window is read
/// from the index only after the `MigratedBlockHashes` C1 check confirms it is
/// canonical at that height. No `get_canonical_chain` or height→hash tree lookup
/// is ever used for the forky region. The fast/slow split is branch-safe for the
/// offsets this is called with: callers only resolve *expired* partitions, which
/// the slot-lifetime > `block_tree_depth` config invariant keeps below the reorg
/// floor, so a migrated offset's block is finalized and shared by every branch
/// (migrated rows above the floor are reorg-mutable, but expired
/// offsets never reach there); an un-migrated offset's block is on the parent's
/// own chain.
fn resolve_ledger_offset_to_block(
    offset: u64,
    parent_hash: H256,
    ledger: DataLedger,
    block_tree_guard: &BlockTreeReadGuard,
    block_index: &BlockIndex,
    db: &DatabaseProvider,
) -> eyre::Result<(BlockHeight, H256, u64, u64)> {
    // Fast path: migrated region (index binary search). Branch-invariant for the
    // expired offsets this is called with — kept below the reorg floor by the
    // slot-lifetime > block_tree_depth config invariant; see the doc above.
    let index_tip_total = block_index
        .get_latest_item()
        .map(|item| ledger_total_of_index_item(&item, ledger))
        .unwrap_or(0);
    if offset < index_tip_total {
        return resolve_offset_via_index(block_index, ledger, offset);
    }

    // Slow path: un-migrated tail — walk the parent ancestry by hash.
    let tree = block_tree_guard.read();
    let mut cursor = parent_hash;
    while let Some(header) = tree.get_block(&cursor) {
        let total = header.ledger_total_chunks(ledger);
        let prev_total = if header.height == 0 {
            0
        } else if let Some(prev) = tree.get_block(&header.previous_block_hash) {
            prev.ledger_total_chunks(ledger)
        } else {
            // Predecessor below the tree window → canonical index, C1-gated.
            let prev_height = header.height - 1;
            assert_canonical_via_mbh(db, header.previous_block_hash, prev_height)?;
            block_index
                .get_item(prev_height)
                .map(|i| ledger_total_of_index_item(&i, ledger))
                .ok_or_eyre(
                    "expiry walk: predecessor below block_tree window must be indexed \
                     (block_tree_depth > block_migration_depth)",
                )?
        };
        if (prev_total..total).contains(&offset) {
            return Ok((header.height, cursor, prev_total, total));
        }
        cursor = header.previous_block_hash;
    }

    // Walked off the retained tree window without matching → the offset is below
    // it, hence finalized/migrated; resolve from the index (branch-invariant).
    resolve_offset_via_index(block_index, ledger, offset)
}

/// Resolve `offset` to its introducing block via the **finalized block index**,
/// returning `(height, block_hash, base, total)`.
///
/// [`BlockIndex::get_block_bounds`] anchors at the latest indexed height.
/// When a probed block lacks an entry for `ledger`, the search uses
/// `total_chunks = 0` and keeps searching. That tolerance is required for ledgers
/// introduced after genesis — `OneYear`/`ThirtyDay` at a **mid-chain Cascade
/// activation**: a pre-activation block carries only `Publish`+`Submit`, so once
/// a term slot ages into the migrated index and expires, a strict lookup would
/// error the instant the search probes a pre-activation height, bubbling out of
/// both the producer and validator epoch-block expiry walk → a deterministic
/// chain stall. Only called for offsets below the migrated index tip (finalized ⇒
/// branch-invariant), so anchoring at the latest indexed height is branch-safe.
/// `base` (the predecessor's total) comes straight from the bounds, which compute
/// it the same way the old `migrated_predecessor_total` did (0 at genesis or when
/// the predecessor predates the ledger's introduction).
fn resolve_offset_via_index(
    block_index: &BlockIndex,
    ledger: DataLedger,
    offset: u64,
) -> eyre::Result<(BlockHeight, H256, u64, u64)> {
    let bounds = block_index.get_block_bounds(ledger, LedgerChunkOffset::from(offset))?;
    Ok((
        bounds.height,
        bounds.block_hash,
        bounds.start_chunk_offset,
        bounds.end_chunk_offset,
    ))
}

/// Reconstructs `target`'s Submit-ledger **start chunk offset**: the cumulative
/// chunk offset at the end of the previous block (`base_chunks`) plus the chunks
/// of every Submit tx ordered before `target` in its inclusion block — exactly
/// as `filter_transactions_by_chunk_range` accumulates `current_offset`.
/// `block_submit_txs` is that block's Submit txs as `(tx_id, data_size)` in
/// on-chain order. `None` if `target` is not in the block.
fn submit_tx_start_offset(
    target: IrysTransactionId,
    block_submit_txs: &[(IrysTransactionId, u64)],
    base_chunks: u64,
    chunk_size: u64,
) -> Option<u64> {
    if chunk_size == 0 {
        return None;
    }
    let mut offset = base_chunks;
    for (id, data_size) in block_submit_txs {
        if *id == target {
            return Some(offset);
        }
        offset = offset.saturating_add(data_size.div_ceil(chunk_size));
    }
    None
}

/// Fetches a block header from the block tree or database, acquiring the read guard
/// for a single lookup. For walks that hold the guard across many lookups, call
/// [`block_header_from_tree_then_db`] directly with the held guard.
#[tracing::instrument(level = "trace", skip_all, fields(block.hash = %block_hash))]
fn get_block_by_hash(
    block_hash: H256,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<IrysBlockHeader> {
    block_header_from_tree_then_db(&block_tree_guard.read(), db, &block_hash)?
        .ok_or_eyre("block not found in db")
}

/// `ledger`'s tx headers of block `block_hash`, in the block's ledger order.
///
/// A block in the block tree is read from its stored [`SealedBlock`]. The DB has
/// a block's tx headers only after migration, and the mempool copy can be
/// evicted, so neither is a reliable source for an un-migrated block. A block
/// that is not in the tree is migrated; its txs are read from the mempool and
/// DB, and an id absent from both is an error.
async fn ledger_tx_headers_of_block(
    block_hash: H256,
    ledger: DataLedger,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<Vec<DataTransactionHeader>> {
    // The tree lock is released at the end of this statement, before any await.
    let sealed_block = block_tree_guard.read().get_sealed_block(&block_hash);
    if let Some(sealed_block) = sealed_block {
        return ledger_tx_headers_of_sealed_block(&sealed_block, ledger);
    }
    let block = get_block_by_hash(block_hash, block_tree_guard, db)?;
    let tx_ids = block
        .get_data_ledger_tx_ids_ordered(ledger)
        .ok_or_else(|| eyre!("{ledger:?} ledger is required in block {block_hash}"))?;
    // `get_data_tx_in_parallel` returns the headers in the order of the input ids.
    // Boxed: the validation and production futures nest this call deeply, and
    // without the box their type layout exceeds the compiler's recursion limit.
    Box::pin(get_data_tx_in_parallel(tx_ids.to_vec(), mempool_guard, db)).await
}

/// `ledger`'s tx headers of a sealed block, in the header's ledger order.
///
/// These are the same txs that the mempool or DB holds for these ids:
/// `SealedBlock::new` pairs each body tx with the header's tx id list, in header
/// order, and checks each tx signature. A data tx id is the hash of its
/// signature, and the signature covers every consensus field (`data_size`, fees,
/// signer), so one id has one set of these fields. Only the node-local metadata
/// (`included_height`, `promoted_height`) can differ, and the expiry paths do
/// not read it.
fn ledger_tx_headers_of_sealed_block(
    sealed_block: &SealedBlock,
    ledger: DataLedger,
) -> eyre::Result<Vec<DataTransactionHeader>> {
    let header = sealed_block.header();
    let tx_ids = header
        .get_data_ledger_tx_ids_ordered(ledger)
        .ok_or_else(|| {
            eyre!(
                "{ledger:?} ledger is required in block {}",
                header.block_hash
            )
        })?;
    let txs = sealed_block.transactions().get_ledger_txs(ledger);
    // `SealedBlock::new` makes this hold; check it, because the offsets computed
    // from this list are consensus values.
    ensure!(
        txs.iter().map(|tx| tx.id).eq(tx_ids.iter().copied()),
        "block {} body {ledger:?} txs do not match the header tx ids",
        header.block_hash,
    );
    Ok(txs.to_vec())
}

/// Collects all expired partitions for the specified ledger type and their miners
#[tracing::instrument(skip_all, fields(block_height, target_ledger_type))]
fn collect_expired_partitions(
    parent_epoch_snapshot: &EpochSnapshot,
    block_height: u64,
    target_ledger_type: DataLedger,
    new_total_chunks: u64,
    cascade_for_block: ForBlock<Cascade>,
) -> eyre::Result<BTreeMap<SlotIndex, Vec<IrysAddress>>> {
    let partition_assignments = &parent_epoch_snapshot.partition_assignments;
    // Window-excluded (Cascade only): settle exactly the slots that actually
    // recycle, so a slot written in its expiry epoch (rescued by the last_height
    // touch) is not paid here and then again when it later recycles. Pre-Cascade
    // the touch is gated off, so an inactive block state disables the exclusion
    // and settlement matches the original master set.
    //
    // Slot-keyed, NOT partition-keyed: a slot whose replicas were all unpledged
    // before expiry (and never backfilled) recycles with an empty `partitions`
    // vec. It must still settle — its unpromoted txs are refunded — even though
    // there are no miners to pay term fees to. A partition-keyed walk would
    // never see the slot, stranding the refunds while the slot's txs stay
    // promotion-blocked forever (`get_all_expired_slot_indexes`).
    let expiring_slots = parent_epoch_snapshot.get_expiring_slot_partitions(
        block_height,
        target_ledger_type,
        new_total_chunks,
        cascade_for_block,
    );
    let mut expired_ledger_slot_indexes = BTreeMap::new();

    tracing::debug!(
        "collect_expired_partitions: block_height={}, target_ledger={:?}, found {} expiring slots",
        block_height,
        target_ledger_type,
        expiring_slots.len()
    );

    for (slot_index, partition_hashes) in expiring_slots {
        let slot_index = SlotIndex::new(slot_index as u64);

        // Store miner_address (not reward_address) to preserve unique miner identities
        // for correct fee distribution. Reward address resolution is deferred to
        // aggregate_balance_deltas to ensure pooled miners (sharing a reward address)
        // are counted individually for fee splitting.
        let mut miners = Vec::with_capacity(partition_hashes.len());
        for partition_hash in partition_hashes {
            let partition = partition_assignments
                .get_assignment(partition_hash)
                .ok_or_eyre("could not get expired partition")?;

            tracing::info!(
                "Found expired partition for {:?} ledger at slot_index={}, miner={:?}",
                target_ledger_type,
                slot_index.0,
                partition.miner_address
            );
            miners.push(partition.miner_address);
        }

        expired_ledger_slot_indexes.insert(slot_index, miners);
    }

    Ok(expired_ledger_slot_indexes)
}

/// Finds all blocks containing data in the expired chunk ranges
fn find_block_range(
    expired_slots: BTreeMap<SlotIndex, Vec<IrysAddress>>,
    geometry: PartitionGeometry,
    block_index: &BlockIndex,
    ledger_type: DataLedger,
    parent_total_chunks: u64,
    parent_block_hash: H256,
    block_tree_guard: &BlockTreeReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<Option<BlockRange>> {
    // Per-block branch-correct base offset (hash → base). Miner attribution is
    // per-slot (`slot_miners` below), NOT per-block: a block straddling two
    // expired slots with different miners must split the txs by their start
    // offset, not pay every tx to the union of both slots' miners (NC-0042 R4).
    let mut block_bases: BTreeMap<H256, u64> = BTreeMap::new();
    // Slot index → its miners (un-merged), for per-tx attribution by start offset.
    let mut slot_miners: BTreeMap<SlotIndex, Arc<Vec<IrysAddress>>> = BTreeMap::new();

    // Bound the expired chunk range by the *parent header's* recorded ledger size
    // only — a pure function of the block being built/validated, identical on every
    // node regardless of that node's migration-lagged index tip (NC-0042 R1). Each
    // offset is then mapped to its block branch-correctly via
    // `resolve_ledger_offset_to_block` (parent-ancestry walk by hash for the
    // un-migrated tail, finalized index below it, C1-gated), so the whole
    // enumeration is a pure function of the parent's canonical ancestry.
    //
    // Previously this clamped to `min(index_tip, parent)` and resolved via the
    // migrated-only index, leaving expired chunks in the un-migrated tail invisible
    // — an epoch-block consensus-fork vector AND a stranded-refund accounting gap
    // (the now-exact §4b filter drops a tail tx that this walk never refunded).
    let max_chunk_offset_across_all_partitions = LedgerChunkOffset::from(parent_total_chunks);

    // Track min and max blocks as we iterate. Keyed by hash (not block-index item)
    // so un-migrated tail blocks — which have no index entry yet — are representable.
    let mut min_height: Option<(BlockHeight, H256, u64)> = None;
    let mut max_height: Option<(BlockHeight, H256, u64)> = None;
    // The boundary trim must span the UNION of all expired slots, not one slot's
    // range. When several expired slots share a block (small partitions), trimming
    // to a single slot's range would drop the others — under-refunding / halving
    // fee distribution (NC-0042). Expired slots are a contiguous prefix from slot
    // 0, so the union is `[lowest start, highest end)`.
    let mut global_start: Option<u64> = None;
    let mut global_end: Option<u64> = None;

    for (slot_index, miners) in expired_slots {
        // Per-slot miners (un-merged) — the attribution source keyed by tx start
        // offset's slot, instead of a per-block union (NC-0042 R4).
        slot_miners.insert(slot_index, Arc::new(miners));
        let chunk_range = slot_index.compute_chunk_range(
            geometry.partition_chunks,
            max_chunk_offset_across_all_partitions,
        );
        global_start =
            Some(global_start.map_or(*chunk_range.start(), |s| s.min(*chunk_range.start())));
        global_end = Some(global_end.map_or(*chunk_range.end(), |e| e.max(*chunk_range.end())));

        let mut chunk_offset = *chunk_range.start();
        while chunk_offset < *chunk_range.end() {
            // Branch-correct: resolve the offset against the parent's own ancestry
            // (tree-then-index, C1-gated), not the migrated-only index.
            let (height, block_hash, block_base, block_total) = resolve_ledger_offset_to_block(
                chunk_offset,
                parent_block_hash,
                ledger_type,
                block_tree_guard,
                block_index,
                db,
            )?;

            // Update min_height if this is the first block or a lower height.
            // Carry the block's branch-correct base (start offset) so boundary
            // trimming reads it from the parent ancestry, never re-deriving it
            // from the migrated-only index (NC-0042 R1 — the un-migrated boundary
            // predecessor errored / could diverge there).
            if min_height.as_ref().is_none_or(|(h, _, _)| height < *h) {
                min_height = Some((height, block_hash, block_base));
            }

            // Update max_height if this is the first block or a higher height
            if max_height.as_ref().is_none_or(|(h, _, _)| height > *h) {
                max_height = Some((height, block_hash, block_base));
            }

            // Record the block's branch-correct base offset (the same for every
            // offset that resolves to it). Miners are NOT merged here — each tx is
            // attributed to its own start-offset slot in `slot_miners` (NC-0042 R4).
            block_bases.entry(block_hash).or_insert(block_base);

            // Advance to the first chunk of the NEXT block. `block_total` is the
            // exclusive end of this block's chunks (offsets `[base, block_total)`),
            // so it is exactly the next block's first offset. The old `+ 1` here
            // skipped that boundary chunk, so a block whose first chunk landed on a
            // slot boundary was never resolved — silently dropping its expired txs
            // from the refund/fee walk (NC-0042). A well-formed index always has
            // `block_total > chunk_offset` (the offset lies within this block);
            // fail loud on a corrupted index instead of spinning forever on a
            // non-advancing probe.
            ensure!(
                block_total > chunk_offset,
                "non-advancing block-index probe in {:?} ledger: block at height {} \
                 resolved for chunk offset {} has cumulative total {} (must exceed \
                 the probed offset) — corrupted ledger index",
                ledger_type,
                height,
                chunk_offset,
                block_total,
            );
            chunk_offset = block_total.min(*chunk_range.end());
        }
    }

    // Double check to see if there were any chunks added to this partition requiring rewards
    // (This should cause the min_height and max_height to be the same resulting in no fee distribution)
    if min_height.is_none() && max_height.is_none() {
        return Ok(None);
    }

    // Extract min and max block data - these must exist if we have expired slots
    let (min_height, min_hash, min_base) =
        min_height.expect("min_height must be populated after iterating expired slots");
    let (max_height, max_hash, max_base) =
        max_height.expect("max_height must be populated after iterating expired slots");

    // Both boundary blocks trim against the full expired span [global_start,
    // global_end): the earliest skips txs starting before it, the latest breaks at
    // its end, and a sole block (min == max) does both. Using the union — not a
    // single slot's range — is what keeps a block holding several expired slots
    // from being trimmed down to one (the multi-slot under-count bug).
    let global_range = LedgerChunkRange(ledger_chunk_offset_ii!(
        global_start.expect("global_start populated when expired slots exist"),
        global_end.expect("global_end populated when expired slots exist")
    ));
    let min_block = BoundaryBlock {
        height: min_height,
        block_hash: min_hash,
        base: min_base,
        chunk_range: global_range,
    };

    let max_block = BoundaryBlock {
        height: max_height,
        block_hash: max_hash,
        base: max_base,
        chunk_range: global_range,
    };

    // The boundaries are processed explicitly; drop them so `block_bases` holds
    // only the fully-interior ("middle") blocks.
    block_bases.remove(&min_block.block_hash);
    block_bases.remove(&max_block.block_hash);

    Ok(Some(BlockRange {
        min_block,
        max_block,
        middle_blocks: block_bases,
        slot_miners,
    }))
}

/// Processes transactions from one block (boundary or middle), attributing each
/// in-range tx to the miners of the slot containing its start offset.
///
/// For boundary blocks, `is_earliest` and `is_latest` trim transactions outside
/// `chunk_range`; middle blocks pass `(false, false)` because they lie entirely
/// within the expired range. `base` is the block's branch-correct start offset
/// carried from [`find_block_range`]'s parent-ancestry resolution (never
/// re-derived from the migrated-only index — NC-0042 R1).
#[expect(clippy::too_many_arguments)]
async fn process_block_txs(
    block_hash: H256,
    base: u64,
    chunk_range: LedgerChunkRange,
    is_earliest: bool,
    is_latest: bool,
    ledger_type: DataLedger,
    chunk_size: u64,
    geometry: PartitionGeometry,
    slot_miners: &BTreeMap<SlotIndex, Arc<Vec<IrysAddress>>>,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<(
    BTreeMap<IrysTransactionId, Arc<Vec<IrysAddress>>>,
    Vec<DataTransactionHeader>,
)> {
    let ledger_data_txs =
        ledger_tx_headers_of_block(block_hash, ledger_type, block_tree_guard, mempool_guard, db)
            .await?;
    let filtered_txs = filter_transactions_by_chunk_range(
        &ledger_data_txs,
        LedgerChunkOffset::from(base),
        chunk_range,
        is_earliest,
        is_latest,
        chunk_size,
        geometry.partition_chunks,
        slot_miners,
    )?;
    let filtered_headers = ledger_data_txs
        .into_iter()
        .filter(|tx| filtered_txs.contains_key(&tx.id))
        .collect();
    Ok((filtered_txs, filtered_headers))
}

/// Filters transactions based on their chunk positions relative to partition boundaries.
///
/// This is the core logic for handling transaction overlaps at partition boundaries.
/// Transactions are processed sequentially, tracking their cumulative chunk positions.
///
/// # Boundary Handling
///
/// The two trims are independent so the **sole** boundary block (the whole
/// expired range packed into one block, `min == max`) can apply both at once:
/// - **Start trim** (`is_earliest`): skips transactions that start before the
///   partition boundary.
/// - **End trim** (`is_latest`): stops at the first transaction starting at or
///   after the partition end.
///
/// A multi-block range sets exactly one (`min` block → start trim, `max` block →
/// end trim). A sole block sets **both** — omitting the end trim there would
/// over-include the next slot's txs (NC-0042 §4b: keeps Pipeline B's refund set
/// exact, matching the per-candidate promotion filter `submit_tx_expired`).
///
/// # Returns
///
/// Mapping of tx ID to the miners who stored it. Fails loud (`Err`) if an
/// in-range tx maps to a non-expired slot — an unreachable state that would mean
/// the refund walk diverged from the per-candidate promotion filter (NC-0042).
#[tracing::instrument(level = "trace", skip_all, fields(
    chunk.prev_max_offset = %prev_max_offset,
    chunk.partition_start = %partition_range.start(),
    chunk.partition_end = %partition_range.end(),
    tx.count = transactions.len(),
    boundary.is_earliest = is_earliest,
    boundary.is_latest = is_latest
))]
fn filter_transactions_by_chunk_range(
    transactions: &[DataTransactionHeader],
    prev_max_offset: LedgerChunkOffset,
    partition_range: LedgerChunkRange,
    is_earliest: bool,
    is_latest: bool,
    chunk_size: u64,
    num_chunks_in_partition: u64,
    slot_miners: &BTreeMap<SlotIndex, Arc<Vec<IrysAddress>>>,
) -> eyre::Result<BTreeMap<IrysTransactionId, Arc<Vec<IrysAddress>>>> {
    // `data_size.div_ceil(chunk_size)` below panics on a zero divisor. `chunk_size`
    // is a genesis-fixed consensus constant (never 0 in a real config), but guard
    // it loudly and deterministically rather than risk a producer/validator panic —
    // matching the `chunk_size == 0` guard in `submit_tx_start_offset`.
    if chunk_size == 0 {
        eyre::bail!("chunk_size must be non-zero for ledger-expiry chunk math");
    }
    // `*tx_start / num_chunks_in_partition` below would panic or yield all-slot-0
    // on a zero divisor. Guard loudly so a misconfigured partition size fails
    // deterministically rather than silently misattributing every tx to slot 0.
    if num_chunks_in_partition == 0 {
        eyre::bail!("num_chunks_in_partition must be non-zero for ledger-expiry chunk math");
    }

    let mut current_offset = prev_max_offset;
    let mut tx_to_miners = BTreeMap::new();

    tracing::info!(
        "Filtering {} transactions: is_earliest={}, prev_max_offset={}, partition_range=[{}, {}]",
        transactions.len(),
        is_earliest,
        *prev_max_offset,
        *partition_range.start(),
        *partition_range.end()
    );

    for (idx, tx) in transactions.iter().enumerate() {
        let chunks = tx.data_size.div_ceil(chunk_size);
        let tx_start = current_offset;
        // saturating: a malformed/huge data_size must not wrap the cumulative
        // offset in release builds (the comparisons below would then misclassify).
        let tx_end = LedgerChunkOffset::from((*current_offset).saturating_add(chunks));

        tracing::debug!(
            "Tx {}: id={}, data_size={}, chunks={}, tx_start={}, tx_end={}",
            idx,
            tx.id,
            tx.data_size,
            chunks,
            *tx_start,
            *tx_end
        );

        // Start trim (earliest boundary): skip transactions that start before
        // the partition; we only include transactions starting within it.
        if is_earliest && tx_start < partition_range.start() {
            tracing::debug!("  Skipping (starts before partition)");
            current_offset = tx_end;
            continue;
        }
        // End trim (latest boundary): stop at the first transaction that starts
        // at or after the partition end (one starting exactly at the end belongs
        // to the next partition). Independent of the start trim so a sole block
        // (min == max) applies both.
        if is_latest && tx_start >= partition_range.end() {
            tracing::debug!("  Breaking (starts at or after partition end)");
            break;
        }

        // Per-slot attribution: the slot containing this tx's START offset owns it
        // (the module's ownership rule). NOT a per-block miner union — that
        // cross-paid adjacent expired slots owned by different miners when they
        // shared a block (NC-0042 R4). Expired slots tile [global_start,
        // global_end) contiguously, so an in-range tx always maps to a present
        // slot. The `None` arm is therefore unreachable; if it ever fires the
        // refund walk has diverged from the per-candidate promotion filter
        // (`submit_tx_expired`) — fail loud rather than silently under-refund,
        // which in consensus code would strand a refund and break Pipeline A ≡ B.
        let slot = SlotIndex::new(*tx_start / num_chunks_in_partition);
        match slot_miners.get(&slot) {
            Some(miners) => {
                tracing::debug!("  Including transaction (slot {})", slot.0);
                tx_to_miners.insert(tx.id, Arc::clone(miners));
            }
            None => eyre::bail!(
                "tx {} start offset {} maps to non-expired slot {} \
                 (expired slots must tile the range contiguously) — refund \
                 walk diverged from the promotion filter (NC-0042)",
                tx.id,
                *tx_start,
                slot.0,
            ),
        }
        current_offset = tx_end;
    }

    tracing::info!("Filtered to {} transactions", tx_to_miners.len());
    Ok(tx_to_miners)
}

/// Processes all middle (fully-interior) blocks. Unlike the boundaries these need
/// no trim — every tx lies within the expired range — but they DO need per-slot
/// attribution: a middle block can straddle a slot boundary, so each tx is paid to
/// the miners of the slot containing its start offset, computed from the block's
/// branch-correct base offset (NC-0042 R4 — previously every middle-block tx was
/// paid to the per-block miner union).
///
/// Returns the attributed txs' miners and their headers.
async fn process_middle_blocks(
    middle_blocks: &BTreeMap<H256, u64>,
    global_range: LedgerChunkRange,
    ledger_type: DataLedger,
    chunk_size: u64,
    geometry: PartitionGeometry,
    slot_miners: &BTreeMap<SlotIndex, Arc<Vec<IrysAddress>>>,
    block_tree_guard: &BlockTreeReadGuard,
    mempool_guard: &MempoolReadGuard,
    db: &DatabaseProvider,
) -> eyre::Result<(
    BTreeMap<IrysTransactionId, Arc<Vec<IrysAddress>>>,
    Vec<DataTransactionHeader>,
)> {
    let mut tx_to_miners = BTreeMap::new();
    let mut tx_headers = Vec::new();

    for (&block_hash, &base) in middle_blocks {
        // No trim (`is_earliest = is_latest = false`): a middle block lies entirely
        // within the expired range. `global_range` is passed only for logging
        // parity. Each tx is attributed by the slot containing its start offset.
        let (filtered, headers) = process_block_txs(
            block_hash,
            base,
            global_range,
            false,
            false,
            ledger_type,
            chunk_size,
            geometry,
            slot_miners,
            block_tree_guard,
            mempool_guard,
            db,
        )
        .await?;
        tx_headers.extend(headers);
        tx_to_miners.extend(filtered);
    }

    Ok((tx_to_miners, tx_headers))
}

/// Represents balance changes resulting from ledger expiry at epoch boundaries.
///
/// This struct tracks two types of balance adjustments:
/// - Miner rewards for storing expired data (term fees distributed to storage providers)
/// - User refunds for permanent fees when transactions were not promoted to permanent storage
#[derive(Debug, Default, Clone)]
pub struct LedgerExpiryBalanceDelta {
    /// Rewards for miners who stored the expired data, keyed by reward/payout address.
    /// The tuple contains (total_reward, rolling_hash_of_tx_ids).
    pub reward_balance_increment: BTreeMap<IrysAddress, (U256, RollingHash)>,

    /// Refunds of permanent fees for users whose transactions were not promoted.
    /// Sorted by transaction ID. Each tuple contains (transaction_id, refund_amount, user_address).
    pub user_perm_fee_refunds: Vec<(IrysTransactionId, U256, IrysAddress)>,
}

impl LedgerExpiryBalanceDelta {
    /// Merge another delta into this one, combining reward increments and refund lists.
    /// Fails if a reward address's summed fee overflows, leaving `self` unchanged.
    pub fn merge(&mut self, other: Self) -> eyre::Result<()> {
        for (addr, (fee, _)) in &other.reward_balance_increment {
            if let Some((current_fee, _)) = self.reward_balance_increment.get(addr) {
                current_fee
                    .checked_add(*fee)
                    .ok_or_else(|| eyre!("expiry reward sum overflow for {addr}"))?;
            }
        }
        for (addr, (fee, hash)) in other.reward_balance_increment {
            let (current_fee, current_hash) =
                self.reward_balance_increment.entry(addr).or_default();
            *current_fee = current_fee
                .checked_add(fee)
                .ok_or_else(|| eyre!("expiry reward sum overflow for {addr}"))?;
            current_hash.xor_assign(hash.0);
        }
        self.user_perm_fee_refunds
            .extend(other.user_perm_fee_refunds);
        Ok(())
    }
}

/// Calculates and aggregates fees for each miner
///
/// # Parameters
/// - `transactions`: The transactions to process
/// - `tx_to_miners`: Mapping of transaction IDs to miner addresses that stored them
/// - `epoch_snapshot`: Used to resolve miner addresses to reward addresses at payout time
/// - `config`: Node configuration
/// - `expect_txs_to_be_promoted`: Whether transactions are expected to be promoted
/// - `promoted_on_branch`: tx ids that were promoted on the block-being-settled's
///   own branch (resolved branch-correctly by [`resolve_promoted_on_branch`]). A
///   perm-fee refund is suppressed iff the tx is in this set. Pre-computed (rather
///   than read from `DataTransactionHeader::promoted_height`) because the fetched
///   header's `promoted_height` is node-local mempool state and branch-variant.
fn aggregate_balance_deltas(
    mut transactions: Vec<DataTransactionHeader>,
    tx_to_miners: &BTreeMap<IrysTransactionId, Arc<Vec<IrysAddress>>>,
    epoch_snapshot: &EpochSnapshot,
    config: &Config,
    expect_txs_to_be_promoted: bool,
    promoted_on_branch: &BTreeSet<IrysTransactionId>,
) -> eyre::Result<LedgerExpiryBalanceDelta> {
    // Fission is active for children of an epoch snapshot that has activated
    // it. Producer and validator both pass the parent epoch snapshot, so both
    // resolve the same state.
    let fission = epoch_snapshot.consensus_context().fission();
    let mut balance_delta = LedgerExpiryBalanceDelta::default();
    transactions.sort_by(irys_types::DataTransactionHeader::compare_tx); // This ensures refunds will be sorted by tx_id

    for data_tx in transactions.iter() {
        let miners_that_stored_this_tx = tx_to_miners
            .get(&data_tx.id)
            .ok_or_else(|| eyre!("Missing miner list for transaction {}", data_tx.id))?;

        // process miner balance increments for storing the term tx
        // (skipped when the expired slot has NO miners — every replica unpledged
        // before expiry. There is no one to distribute term fees to, so they
        // stay in the treasury; the user perm-fee refunds below still settle.)
        if !miners_that_stored_this_tx.is_empty() {
            // Deduplicate miners - each address should only get one share.
            // BTreeSet ensures deterministic iteration order across all nodes,
            // which is critical because the fee remainder is assigned to the
            // first miner in the list.
            let unique_miners: Vec<IrysAddress> = miners_that_stored_this_tx
                .iter()
                .copied()
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect();

            let fee_charges = TermFeeCharges::new(data_tx.term_fee, &config.consensus)?;
            let fee_distribution_per_miner = fee_charges.distribution_on_expiry(&unique_miners)?;

            let mut reward_addresses_hashed_for_tx = BTreeSet::new();

            for (miner, fee) in unique_miners.iter().zip(fee_distribution_per_miner) {
                // Resolve miner_address to reward_address at payout time.
                // This ensures pooled miners (multiple miner addresses sharing a reward address)
                // are counted individually for fee splitting, then aggregated at payout.
                let reward_addr = epoch_snapshot.resolve_reward_address(*miner);
                let (current_fee, hash) = balance_delta
                    .reward_balance_increment
                    .entry(reward_addr)
                    .or_default();
                *current_fee = current_fee
                    .checked_add(fee)
                    .ok_or_else(|| eyre!("expiry reward sum overflow for {reward_addr}"))?;
                // XOR the rolling hash with the transaction ID. Before Fission
                // every miner's share does this, so an even number of miners
                // with one reward address cancels the tx id. From Fission the
                // tx id goes in once per (reward address, tx).
                //
                // The hash is written out big-endian (`RollingHash::to_bytes`).
                // Before Fission the tx id is read little-endian, so a single
                // tx's `irys_ref` is the tx id byte-reversed. From Fission it
                // is read big-endian, as the ingress proof reward hash does, so
                // `irys_ref` is a plain XOR of the tx ids.
                let (add_tx_id_to_hash, tx_id_in_hash) = match fission {
                    Activation::Active(_) => (
                        reward_addresses_hashed_for_tx.insert(reward_addr),
                        U256::from_be_bytes(data_tx.id.0),
                    ),
                    Activation::Inactive => (true, U256::from_le_bytes(data_tx.id.0)),
                };
                if add_tx_id_to_hash {
                    hash.xor_assign(tx_id_in_hash);
                }
            }
        }

        if !expect_txs_to_be_promoted {
            continue;
        }

        // process refunds of perm fee if the tx was not promoted **on this
        // branch**. Promotion is resolved branch-correctly upstream
        // (`resolve_promoted_on_branch`); we must NOT consult
        // `data_tx.promoted_height()` here — it is node-local mempool state and
        // would fork the refund set across competing branches (NC-0042 P0).
        if !promoted_on_branch.contains(&data_tx.id) {
            // Only process refund if perm_fee exists (should always be present if tx is expected to be promoted)
            let perm_fee = data_tx
                .perm_fee
                .ok_or_eyre("unpromoted tx should have the prem fee present")?;
            // Add refund to the vector (already sorted by tx_id due to transaction sorting)
            balance_delta
                .user_perm_fee_refunds
                .push((data_tx.id, perm_fee.get(), data_tx.signer));
        } else {
            tracing::debug!(
                tx.id = ?data_tx.id,
                "Tx was promoted on this branch, no refund needed",
            );
        }
    }

    Ok(balance_delta)
}

/// Represents a slot index in the partition system
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct SlotIndex(u64);

impl SlotIndex {
    fn new(value: u64) -> Self {
        Self(value)
    }

    fn compute_chunk_range(
        &self,
        chunks_per_partition: u64,
        max_offset: LedgerChunkOffset,
    ) -> LedgerChunkRange {
        let start =
            LedgerChunkOffset::from(self.0.saturating_mul(chunks_per_partition)).min(max_offset);
        // saturating_add for parity with the saturating_mul above; the following
        // .min(max_offset) clamps to real on-chain totals, so saturation can never
        // change a reachable result (overflow needs totals near u64::MAX).
        let end = LedgerChunkOffset::from((*start).saturating_add(chunks_per_partition));
        let end = end.min(max_offset);
        LedgerChunkRange(ledger_chunk_offset_ii!(start, end))
    }
}

/// Encapsulates information about a boundary block
#[derive(Debug, Clone)]
struct BoundaryBlock {
    height: BlockHeight,
    block_hash: H256,
    /// The block's branch-correct Submit start offset (cumulative chunks *before*
    /// it), resolved from the parent ancestry in [`find_block_range`]. Used as the
    /// boundary trim's starting `current_offset` instead of an index lookup, so a
    /// boundary block in the un-migrated tail is handled correctly (NC-0042 R1).
    base: u64,
    chunk_range: LedgerChunkRange,
}

/// Tracks the range of blocks containing expired partition data
struct BlockRange {
    min_block: BoundaryBlock,
    max_block: BoundaryBlock,
    /// Fully-interior blocks (strictly between the boundaries): hash → branch-
    /// correct base offset. Attributed per-slot by tx start offset just like the
    /// boundary blocks, so a middle block straddling a slot boundary splits
    /// correctly across miners.
    middle_blocks: BTreeMap<H256, u64>,
    /// Slot index → the miners that stored it (un-merged). A tx is attributed to
    /// the miners of the slot containing its START offset — the module's ownership
    /// rule. Keeping this per-slot (not a per-block union) is what stops adjacent
    /// expired slots owned by different miners from cross-paying when they share a
    /// block (NC-0042 R4).
    slot_miners: BTreeMap<SlotIndex, Arc<Vec<IrysAddress>>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_database::{
        DatabaseProviderTestExt as _, insert_block_header, insert_tx_header,
        set_data_tx_included_height, set_data_tx_promoted_height,
    };
    use irys_domain::{
        BlockTree, CommitmentSnapshot, CommitmentState, PartitionAssignments, StakeEntry,
        dummy_ema_snapshot,
    };
    use irys_testing_utils::{IrysBlockHeaderTestExt as _, utils::TempDirBuilder};
    use irys_types::{
        BlockBody, BlockTransactions, CommitmentStatus, ConsensusConfig, DataTransactionHeaderV1,
        DataTransactionHeaderV1WithMetadata, DataTransactionLedger, DataTransactionMetadata,
        H256List, IrysTransactionCommon as _, LedgerIndexItem, NodeConfig, UnixTimestamp,
        hardfork_config::Cascade, irys::IrysSigner,
    };
    use reth_db::transaction::DbTxMut as _;
    use std::sync::RwLock;

    fn test_db() -> eyre::Result<(
        DatabaseProvider,
        irys_testing_utils::utils::tempfile::TempDir,
    )> {
        let dir = TempDirBuilder::new().build();
        let db = DatabaseProvider::for_testing(dir.path(), &dir.path().join("cache"))?;
        Ok((db, dir))
    }

    /// Shared fixture: an otherwise-empty `EpochSnapshot` seeded from `config`.
    fn empty_epoch_snapshot(config: &Config) -> EpochSnapshot {
        EpochSnapshot {
            partition_resize: None,
            ledgers: irys_database::Ledgers::new(&config.consensus, ForBlock::inactive()),
            partition_assignments: PartitionAssignments::new(),
            all_active_partitions: Vec::new(),
            unassigned_partitions: Vec::new(),
            config: config.clone(),
            commitment_state: CommitmentState::default(),
            epoch_block: IrysBlockHeader::default(),
            previous_epoch_block: None,
            expired_partition_infos: None,
            epoch_height: 0,
        }
    }

    fn mk_tx(
        id: H256,
        data_size: u64,
        term_fee: U256,
        perm_fee: Option<U256>,
        signer: IrysAddress,
    ) -> DataTransactionHeader {
        DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
            tx: DataTransactionHeaderV1 {
                id,
                signer,
                data_size,
                term_fee: term_fee.into(),
                perm_fee: perm_fee.map(Into::into),
                ..Default::default()
            },
            metadata: DataTransactionMetadata::new(),
        })
    }

    fn submit_epoch_header(height: u64, total_chunks: u64) -> IrysBlockHeader {
        let mut h = IrysBlockHeader::new_mock_header();
        h.height = height;
        h.timestamp = irys_types::UnixTimestampMs::from_millis((height as u128) * 1000);
        h.data_ledgers[DataLedger::Submit].total_chunks = total_chunks;
        h.data_ledgers[DataLedger::Submit].tx_ids = H256List::new();
        h
    }

    fn ledger_entry(id: DataLedger, total_chunks: u64, tx_ids: Vec<H256>) -> DataTransactionLedger {
        DataTransactionLedger {
            ledger_id: id as u32,
            tx_root: H256::zero(),
            tx_ids: H256List(tx_ids),
            total_chunks,
            expires: None,
            proofs: None,
            required_proof_count: None,
            block_chunks: None,
        }
    }

    fn mock_ledger_header(
        height: u64,
        publish_ids: Vec<H256>,
        submit_total: u64,
        submit_ids: Vec<H256>,
    ) -> IrysBlockHeader {
        let mut h = IrysBlockHeader::new_mock_header();
        h.height = height;
        h.data_ledgers = vec![
            ledger_entry(DataLedger::Publish, 0, publish_ids),
            ledger_entry(DataLedger::Submit, submit_total, submit_ids),
        ];
        h
    }

    fn build_chain_tree(
        headers: &mut [IrysBlockHeader],
        txs_by_idx: &[(usize, DataLedger, Vec<DataTransactionHeader>)],
    ) -> eyre::Result<BlockTreeReadGuard> {
        let genesis = &mut headers[0];
        genesis.cumulative_diff = 0.into();
        genesis.test_sign();
        let mut prev = genesis.block_hash;
        let mut tree = BlockTree::new(genesis, ConsensusConfig::testing());
        tree.mark_tip(&prev)?;
        for (idx, h) in headers.iter_mut().enumerate().skip(1) {
            h.previous_block_hash = prev;
            h.cumulative_diff = h.height.into();
            h.test_sign();
            prev = h.block_hash;
            let mut body = BlockTransactions::default();
            for (target_idx, ledger, txs) in txs_by_idx {
                if *target_idx == idx {
                    body.data_txs.insert(*ledger, txs.clone());
                }
            }
            let sealed = Arc::new(SealedBlock::new_unchecked(Arc::new(h.clone()), body));
            tree.add_block(
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
            )?;
        }
        Ok(BlockTreeReadGuard::new(Arc::new(RwLock::new(tree))))
    }

    fn genesis_guard() -> (BlockTreeReadGuard, H256) {
        let mut genesis = IrysBlockHeader::new_mock_header();
        genesis.height = 0;
        genesis.cumulative_diff = 0.into();
        genesis.test_sign();
        let hash = genesis.block_hash;
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &genesis,
            ConsensusConfig::testing(),
        ))));
        (guard, hash)
    }

    fn push_submit_index(block_index: &BlockIndex, items: &[(H256, u64)]) -> eyre::Result<()> {
        for (height, &(block_hash, submit_total)) in items.iter().enumerate() {
            block_index.push_item(
                &BlockIndexItem {
                    block_hash,
                    num_ledgers: 2,
                    ledgers: vec![
                        LedgerIndexItem {
                            total_chunks: 0,
                            tx_root: H256::random(),
                            ledger: DataLedger::Publish,
                        },
                        LedgerIndexItem {
                            total_chunks: submit_total,
                            tx_root: H256::random(),
                            ledger: DataLedger::Submit,
                        },
                    ],
                },
                height as u64,
            )?;
        }
        Ok(())
    }

    fn run_epochs(
        epoch: &mut EpochSnapshot,
        steps: &[(u64, u64)],
    ) -> eyre::Result<IrysBlockHeader> {
        let mut prev: Option<IrysBlockHeader> = None;
        for &(height, total_chunks) in steps {
            let mut hdr = submit_epoch_header(height, total_chunks);
            hdr.test_sign();
            epoch.perform_epoch_tasks(&prev, &hdr, vec![])?;
            prev = Some(hdr);
        }
        Ok(prev.expect("at least one epoch step"))
    }

    /// Shared fixture: a `Config` with Cascade active from genesis and small
    /// chunk/partition sizes so tests can drive slot boundaries with tiny data sizes.
    fn config_with_cascade() -> Config {
        let mut node_config = NodeConfig::testing();
        let c = node_config.consensus.get_mut();
        c.chunk_size = 1;
        c.num_chunks_in_partition = 10;
        c.hardforks.cascade = Some(Cascade {
            activation_timestamp: UnixTimestamp::from_secs(0),
            one_year_epoch_length: 365,
            thirty_day_epoch_length: 30,
            annual_cost_per_gb: Cascade::default_annual_cost_per_gb(),
        });
        Config::new_with_random_peer_id(node_config)
    }

    fn stake_miners(snapshot: &mut EpochSnapshot, pairs: &[(IrysAddress, IrysAddress)]) {
        for &(miner, reward_address) in pairs {
            snapshot.commitment_state.stake_commitments.insert(
                miner,
                StakeEntry {
                    id: H256::random(),
                    commitment_status: CommitmentStatus::Active,
                    signer: miner,
                    amount: U256::from(10_000_u64),
                    reward_address,
                },
            );
        }
    }

    // === Fee aggregation, Fission rolling-hash behavior & balance-delta merging ===

    #[test]
    fn aggregate_balance_deltas_dedup_pooling_slot_attribution_refunds_and_overflow() {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let empty_snap = EpochSnapshot::default();

        // 1. Duplicate miners are deduplicated; total distributed equals treasury slices (95%).
        let tx1 = mk_tx(
            H256::random(),
            100,
            U256::from(1000),
            None,
            IrysAddress::ZERO,
        );
        let tx2 = mk_tx(
            H256::random(),
            200,
            U256::from(2000),
            None,
            IrysAddress::ZERO,
        );
        let (m1, m2) = (IrysAddress::random(), IrysAddress::random());
        let map = BTreeMap::from([
            (tx1.id, Arc::new(vec![m1, m2, m1])),
            (tx2.id, Arc::new(vec![m1, m2])),
        ]);
        let res = aggregate_balance_deltas(
            vec![tx1, tx2],
            &map,
            &empty_snap,
            &config,
            false,
            &BTreeSet::new(),
        )
        .unwrap();
        let expected_each = U256::from(950 / 2 + 1900 / 2);
        assert_eq!(res.reward_balance_increment[&m1].0, expected_each);
        assert_eq!(res.reward_balance_increment[&m2].0, expected_each);
        let total: U256 = res
            .reward_balance_increment
            .values()
            .fold(U256::zero(), |a, (f, _)| a + *f);
        assert_eq!(total, U256::from(950 + 1900));

        // 2. Pooled miners sharing a reward address split 3 ways (2x pool, 1x independent).
        let tx = mk_tx(
            H256::random(),
            100,
            U256::from(3000),
            None,
            IrysAddress::ZERO,
        );
        let (pm1, pm2, pm3, pool) = (
            IrysAddress::random(),
            IrysAddress::random(),
            IrysAddress::random(),
            IrysAddress::random(),
        );
        let mut snap = EpochSnapshot::default();
        stake_miners(&mut snap, &[(pm1, pool), (pm2, pool), (pm3, pm3)]);
        let map = BTreeMap::from([(tx.id, Arc::new(vec![pm1, pm2, pm3]))]);
        let res = aggregate_balance_deltas(vec![tx], &map, &snap, &config, false, &BTreeSet::new())
            .unwrap();
        assert_eq!(res.reward_balance_increment.len(), 2);
        assert_eq!(res.reward_balance_increment[&pool].0, U256::from(1900));
        assert_eq!(res.reward_balance_increment[&pm3].0, U256::from(950));

        // 3. Per-slot distinct miners receive only their own slot's treasury slices.
        let (ma, mb) = (
            IrysAddress::repeat_byte(0xAA),
            IrysAddress::repeat_byte(0xBB),
        );
        let txs = [
            mk_tx(
                H256::repeat_byte(1),
                100,
                U256::from(1000),
                None,
                IrysAddress::ZERO,
            ),
            mk_tx(
                H256::repeat_byte(2),
                100,
                U256::from(2000),
                None,
                IrysAddress::ZERO,
            ),
            mk_tx(
                H256::repeat_byte(3),
                100,
                U256::from(4000),
                None,
                IrysAddress::ZERO,
            ),
            mk_tx(
                H256::repeat_byte(4),
                100,
                U256::from(8000),
                None,
                IrysAddress::ZERO,
            ),
        ];
        let map = BTreeMap::from([
            (txs[0].id, Arc::new(vec![ma])),
            (txs[1].id, Arc::new(vec![ma])),
            (txs[2].id, Arc::new(vec![mb])),
            (txs[3].id, Arc::new(vec![mb])),
        ]);
        let res = aggregate_balance_deltas(
            txs.to_vec(),
            &map,
            &empty_snap,
            &config,
            false,
            &BTreeSet::new(),
        )
        .unwrap();
        let treasury = |fee: u64| {
            TermFeeCharges::new(U256::from(fee).into(), &config.consensus)
                .unwrap()
                .distribution_on_expiry(&[IrysAddress::ZERO])
                .unwrap()[0]
        };
        assert_eq!(res.reward_balance_increment.len(), 2);
        assert_eq!(
            res.reward_balance_increment[&ma].0,
            treasury(1000) + treasury(2000)
        );
        assert_eq!(
            res.reward_balance_increment[&mb].0,
            treasury(4000) + treasury(8000)
        );

        // 4. NC-0042 P0: refunds follow `promoted_on_branch`, ignoring stale header `promoted_height`.
        let signer = IrysAddress::random();
        let mut tx = mk_tx(
            H256::random(),
            100,
            U256::from(1000),
            Some(U256::from(777)),
            signer,
        );
        tx.set_promoted_height(Some(5));
        let map = BTreeMap::from([(tx.id, Arc::new(vec![IrysAddress::random()]))]);
        let res = aggregate_balance_deltas(
            vec![tx.clone()],
            &map,
            &empty_snap,
            &config,
            true,
            &BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(
            res.user_perm_fee_refunds,
            vec![(tx.id, irys_types::BoundedFee::from(777_u64).get(), signer)]
        );

        // 5. Overflowing per-tx reward sum returns Err instead of saturating.
        let mut nc = NodeConfig::testing();
        nc.consensus.get_mut().immediate_tx_inclusion_reward_percent =
            irys_types::storage_pricing::Amount::new(U256::zero());
        let zero_imm_cfg = Config::new_with_random_peer_id(nc);
        let snap = empty_epoch_snapshot(&zero_imm_cfg);
        let ov1 = mk_tx(
            H256::repeat_byte(1),
            100,
            U256::MAX,
            None,
            IrysAddress::ZERO,
        );
        let ov2 = mk_tx(
            H256::repeat_byte(2),
            100,
            U256::one(),
            None,
            IrysAddress::ZERO,
        );
        let miners = Arc::new(vec![ma]);
        let map = BTreeMap::from([(ov1.id, Arc::clone(&miners)), (ov2.id, miners)]);
        let err = aggregate_balance_deltas(
            vec![ov1, ov2],
            &map,
            &snap,
            &zero_imm_cfg,
            false,
            &BTreeSet::new(),
        )
        .expect_err("reward sum overflow must return Err");
        assert!(
            err.to_string().contains("expiry reward sum overflow"),
            "{err}"
        );
    }

    fn term_fee_reward_deltas_for_txs(
        config: &Config,
        miner_reward_addresses: &[(IrysAddress, IrysAddress)],
        fission_activated: bool,
        tx_id_offsets: &[usize],
    ) -> (Vec<H256>, Vec<U256>, LedgerExpiryBalanceDelta) {
        let term_fee = U256::from(3000);
        let expired_txs: Vec<DataTransactionHeader> = tx_id_offsets
            .iter()
            .map(|&offset| {
                mk_tx(
                    H256(std::array::from_fn(|i| u8::try_from(i + offset).unwrap())),
                    100,
                    term_fee,
                    None,
                    IrysAddress::ZERO,
                )
            })
            .collect();
        let mut snap = empty_epoch_snapshot(config);
        stake_miners(&mut snap, miner_reward_addresses);
        if fission_activated {
            snap = crate::test_helpers::with_fission_activated(snap);
        }
        let miners: Vec<IrysAddress> = miner_reward_addresses.iter().map(|&(m, _)| m).collect();
        let unique: Vec<IrysAddress> = miners
            .iter()
            .copied()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        let per_miner_fees = TermFeeCharges::new(term_fee.into(), &config.consensus)
            .unwrap()
            .distribution_on_expiry(&unique)
            .unwrap();
        let miners_arc = Arc::new(miners);
        let tx_to_miners: BTreeMap<_, _> = expired_txs
            .iter()
            .map(|tx| (tx.id, Arc::clone(&miners_arc)))
            .collect();
        let tx_ids = expired_txs.iter().map(|tx| tx.id).collect();
        let deltas = aggregate_balance_deltas(
            expired_txs,
            &tx_to_miners,
            &snap,
            config,
            false,
            &BTreeSet::new(),
        )
        .unwrap();
        (tx_ids, per_miner_fees, deltas)
    }

    #[rstest::rstest]
    #[case::fission_active(true, false)]
    #[case::fission_inactive_unscheduled(false, false)]
    #[case::fission_inactive_pending(false, true)]
    fn fission_rolling_hash_activation_and_shared_reward_dedup(
        #[case] fission_activated: bool,
        #[case] fission_scheduled: bool,
    ) {
        let mut nc = NodeConfig::testing();
        if fission_scheduled {
            let params = crate::test_helpers::fission_params_for_testing(nc.consensus.get_mut());
            nc.consensus.get_mut().hardforks.fission = Some(params);
        }
        let config = Config::new_with_random_peer_id(nc);
        let (ma, mb, me) = (
            IrysAddress::repeat_byte(0xAA),
            IrysAddress::repeat_byte(0xBB),
            IrysAddress::repeat_byte(0xEE),
        );
        let (shared, ind) = (
            IrysAddress::repeat_byte(0xCC),
            IrysAddress::repeat_byte(0xDD),
        );

        // Single miner: BE after Fission, byte-reversed LE before Fission.
        let (tx_ids, fees, deltas) =
            term_fee_reward_deltas_for_txs(&config, &[(ma, ma)], fission_activated, &[1]);
        let (amount, hash) = deltas.reward_balance_increment[&ma];
        assert_eq!(amount, fees[0]);
        let mut expected_ref = tx_ids[0].0;
        if !fission_activated {
            expected_ref.reverse();
        }
        assert_eq!(hash.to_bytes(), expected_ref);

        // Two miners sharing one reward address:
        // - Before Fission (unscheduled or pending): XOR cancels to 0.
        // - After Fission: tx id hashed once per (reward_addr, tx) in BE; independent miner unaffected;
        //   multiple txs XOR both ids once each.
        if fission_activated {
            let (tx_ids, fees, deltas) = term_fee_reward_deltas_for_txs(
                &config,
                &[(ma, shared), (mb, shared), (me, ind)],
                true,
                &[1],
            );
            assert_eq!(deltas.reward_balance_increment.len(), 2);
            let (s_amt, s_hash) = deltas.reward_balance_increment[&shared];
            assert_eq!(
                (s_amt, H256(s_hash.to_bytes())),
                (fees[0] + fees[1], tx_ids[0])
            );
            let (i_amt, i_hash) = deltas.reward_balance_increment[&ind];
            assert_eq!((i_amt, H256(i_hash.to_bytes())), (fees[2], tx_ids[0]));

            let (tx_ids, _, multi) = term_fee_reward_deltas_for_txs(
                &config,
                &[(ma, shared), (mb, shared)],
                true,
                &[1, 101],
            );
            let expected = U256::from_be_bytes(tx_ids[0].0) ^ U256::from_be_bytes(tx_ids[1].0);
            assert_eq!(
                multi.reward_balance_increment[&shared].1.to_bytes(),
                expected.to_be_bytes()
            );
        } else {
            let (_, fees, deltas) =
                term_fee_reward_deltas_for_txs(&config, &[(ma, shared), (mb, shared)], false, &[1]);
            assert_eq!(deltas.reward_balance_increment.len(), 1);
            let (amount, hash) = deltas.reward_balance_increment[&shared];
            assert_eq!(amount, fees[0] + fees[1]);
            assert_eq!(hash.0, U256::zero());
        }
    }

    #[test]
    fn balance_delta_merge_combines_extends_handles_empty_and_rejects_overflow() {
        // 1. Empty merge stays empty.
        let mut empty = LedgerExpiryBalanceDelta::default();
        empty.merge(LedgerExpiryBalanceDelta::default()).unwrap();
        assert!(
            empty.reward_balance_increment.is_empty() && empty.user_perm_fee_refunds.is_empty()
        );

        // 2. Combines overlapping rewards, XORs hashes, preserves disjoint addresses, extends refunds.
        let (addr1, addr2) = (IrysAddress::random(), IrysAddress::random());
        let mut d1 = LedgerExpiryBalanceDelta::default();
        d1.reward_balance_increment
            .insert(addr1, (U256::from(100), RollingHash(U256::from(1))));
        d1.user_perm_fee_refunds
            .push((H256::random(), U256::from(1), IrysAddress::random()));
        let mut d2 = LedgerExpiryBalanceDelta::default();
        d2.reward_balance_increment
            .insert(addr1, (U256::from(50), RollingHash(U256::from(2))));
        d2.reward_balance_increment
            .insert(addr2, (U256::from(200), RollingHash(U256::from(4))));
        d2.user_perm_fee_refunds
            .push((H256::random(), U256::from(2), IrysAddress::random()));
        d1.merge(d2).unwrap();
        assert_eq!(d1.reward_balance_increment[&addr1].0, U256::from(150));
        assert_eq!(d1.reward_balance_increment[&addr1].1.0, U256::from(1 ^ 2));
        assert_eq!(d1.reward_balance_increment[&addr2].0, U256::from(200));
        assert_eq!(d1.reward_balance_increment[&addr2].1.0, U256::from(4));
        assert_eq!(d1.user_perm_fee_refunds.len(), 2);

        // 3. Overflow rejects atomically without mutating receiver.
        let (early, ov) = (
            IrysAddress::repeat_byte(0x11),
            IrysAddress::repeat_byte(0xAA),
        );
        let mut lhs = LedgerExpiryBalanceDelta::default();
        lhs.reward_balance_increment
            .insert(early, (U256::from(10), RollingHash(U256::from(4))));
        lhs.reward_balance_increment
            .insert(ov, (U256::MAX, RollingHash(U256::from(1))));
        let mut rhs = LedgerExpiryBalanceDelta::default();
        rhs.reward_balance_increment
            .insert(early, (U256::from(7), RollingHash(U256::from(2))));
        rhs.reward_balance_increment
            .insert(ov, (U256::one(), RollingHash(U256::from(2))));
        rhs.user_perm_fee_refunds
            .push((H256::repeat_byte(9), U256::from(5), early));
        assert!(lhs.merge(rhs).is_err());
        assert_eq!(lhs.reward_balance_increment[&early].0, U256::from(10));
        assert_eq!(lhs.reward_balance_increment[&early].1.0, U256::from(4));
        assert_eq!(lhs.reward_balance_increment[&ov].0, U256::MAX);
        assert_eq!(lhs.reward_balance_increment[&ov].1.0, U256::from(1));
        assert!(lhs.user_perm_fee_refunds.is_empty());
    }

    // === Pure NC-0042 offset, span verdict, filter guards & ancestry walk ===

    #[test]
    fn pure_offset_span_verdict_and_filter_guards() {
        let (a, b, absent) = (H256::random(), H256::random(), H256::random());
        assert_eq!(submit_tx_start_offset(a, &[(a, 2), (b, 5)], 8, 1), Some(8));
        assert_eq!(submit_tx_start_offset(b, &[(a, 2), (b, 5)], 8, 1), Some(10));
        assert_eq!(
            submit_tx_start_offset(b, &[(a, 15), (b, 5)], 0, 10),
            Some(2)
        );
        assert_eq!(submit_tx_start_offset(absent, &[(a, 3)], 0, 1), None);
        assert_eq!(submit_tx_start_offset(a, &[(a, 3)], 0, 0), None);

        assert_eq!(submit_span_verdict(4, 9, 10), Some(true));
        assert_eq!(submit_span_verdict(4, 10, 10), Some(true));
        assert_eq!(submit_span_verdict(10, 14, 10), Some(false));
        assert_eq!(submit_span_verdict(20, 25, 10), Some(false));
        assert_eq!(submit_span_verdict(8, 12, 10), None);

        // Fail-loud guards in `filter_transactions_by_chunk_range`.
        let tx = mk_tx(H256::random(), 100, U256::zero(), None, IrysAddress::ZERO);
        let range = LedgerChunkRange(ledger_chunk_offset_ii!(0, 100));
        let empty_slots = BTreeMap::new();
        let err = filter_transactions_by_chunk_range(
            std::slice::from_ref(&tx),
            LedgerChunkOffset::from(0_u64),
            range,
            false,
            false,
            1,
            10,
            &empty_slots,
        )
        .expect_err("non-expired slot must bail");
        assert!(err.to_string().contains("non-expired slot"), "{err}");

        let one_slot = BTreeMap::from([(SlotIndex::new(0), Arc::new(vec![IrysAddress::ZERO]))]);
        let err = filter_transactions_by_chunk_range(
            &[tx],
            LedgerChunkOffset::from(0_u64),
            range,
            false,
            false,
            0,
            10,
            &one_slot,
        )
        .expect_err("chunk_size == 0 must bail");
        assert!(err.to_string().contains("chunk_size"), "{err}");
    }

    #[test]
    fn walk_submit_inclusion_branch_resolution_and_c1_guard() {
        let mk_tree = |rows: &[(H256, u64, H256, u64, bool)]| {
            rows.iter()
                .map(|&(hash, height, prev_hash, submit_total, includes_txid)| {
                    (
                        hash,
                        WalkBlock {
                            height,
                            prev_hash,
                            submit_total,
                            includes_txid,
                        },
                    )
                })
                .collect::<std::collections::HashMap<_, _>>()
        };
        let no_idx = |_: u64| -> Option<u64> { panic!("unexpected index lookup") };
        let no_c1 = |_: H256, _: u64| -> eyre::Result<bool> { panic!("unexpected C1 check") };

        let (h0, h1, h2, h3) = (
            H256::random(),
            H256::random(),
            H256::random(),
            H256::random(),
        );

        // 1. In-tree predecessor provides base without consulting index or C1.
        let t = mk_tree(&[
            (h2, 2, h1, 20, false),
            (h1, 1, h0, 15, true),
            (h0, 0, H256::zero(), 8, false),
        ]);
        assert_eq!(
            walk_submit_inclusion(h2, 100, |h| t.get(h).copied(), no_idx, no_c1).unwrap(),
            Some((h1, 8, 15))
        );

        // 2. Genesis inclusion has base 0 without predecessor lookup.
        let t = mk_tree(&[(h0, 0, H256::zero(), 5, true)]);
        assert_eq!(
            walk_submit_inclusion(h0, 100, |h| t.get(h).copied(), no_idx, no_c1).unwrap(),
            Some((h0, 0, 5))
        );

        // 3. Tree-bottom predecessor below window uses canonical index gated by C1.
        let (h_bot, h_below) = (H256::random(), H256::random());
        let t = mk_tree(&[(h_bot, 5, h_below, 30, true)]);
        assert_eq!(
            walk_submit_inclusion(
                h_bot,
                100,
                |h| t.get(h).copied(),
                |height| (height == 4).then_some(25),
                |hash, height| Ok(hash == h_below && height == 4),
            )
            .unwrap(),
            Some((h_bot, 25, 30))
        );
        // C1 rejects non-canonical side-fork predecessor.
        let err = walk_submit_inclusion(
            h_bot,
            100,
            |h| t.get(h).copied(),
            |_| Some(25),
            |_, _| Ok(false),
        )
        .unwrap_err();
        assert!(err.to_string().contains("non-canonical ancestor"), "{err}");

        // 4. Absent tx and max_walk depth cap return None.
        let t = mk_tree(&[
            (h2, 2, h1, 20, false),
            (h1, 1, h0, 15, false),
            (h0, 0, H256::zero(), 8, false),
        ]);
        assert_eq!(
            walk_submit_inclusion(h2, 100, |h| t.get(h).copied(), no_idx, no_c1).unwrap(),
            None
        );

        let t = mk_tree(&[
            (h3, 3, h2, 30, false),
            (h2, 2, h1, 20, false),
            (h1, 1, h0, 15, true), // depth 2 from h3 > max_walk=1
            (h0, 0, H256::zero(), 8, false),
        ]);
        assert_eq!(
            walk_submit_inclusion(h3, 1, |h| t.get(h).copied(), no_idx, no_c1).unwrap(),
            None
        );
    }

    // === Block range resolution, unmigrated tail & per-slot straddle attribution ===

    #[test]
    fn find_block_range_parent_bound_and_preactivation_term_index() -> eyre::Result<()> {
        let mut nc = NodeConfig::testing();
        nc.consensus.get_mut().num_chunks_in_partition = 10;
        let config = Config::new_with_random_peer_id(nc);
        let geom = PartitionGeometry::legacy(&config.consensus);
        let slot0 = || BTreeMap::from([(SlotIndex::new(0), vec![IrysAddress::ZERO])]);

        // 1. Range is bounded by parent_total (not index tip): totals 0,4,7,12,15.
        let (db, _dir) = test_db()?;
        let idx = BlockIndex::new_for_testing(db.clone());
        let rows: Vec<_> = [0_u64, 4, 7, 12, 15]
            .into_iter()
            .map(|t| (H256::random(), t))
            .collect();
        push_submit_index(&idx, &rows)?;
        let (guard, parent_hash) = genesis_guard();

        for (parent_total, exp_min, exp_max) in [(7, 1, 2), (15, 1, 3), (20, 1, 3)] {
            let range = find_block_range(
                slot0(),
                geom,
                &idx,
                DataLedger::Submit,
                parent_total,
                parent_hash,
                &guard,
                &db,
            )?
            .expect("slot 0 holds data");
            assert_eq!(
                (range.min_block.height, range.max_block.height),
                (exp_min, exp_max)
            );
        }

        // 2. Mid-chain Cascade: OneYear offset resolves across pre-activation 2-ledger index items.
        let (db2, _dir2) = test_db()?;
        let idx2 = BlockIndex::new_for_testing(db2.clone());
        push_submit_index(
            &idx2,
            &[
                (H256::random(), 0),
                (H256::random(), 5),
                (H256::random(), 8),
            ],
        )?;
        for (i, one_year_total) in [5_u64, 12, 18].into_iter().enumerate() {
            idx2.push_item(
                &BlockIndexItem {
                    block_hash: H256::random(),
                    num_ledgers: 4,
                    ledgers: vec![
                        LedgerIndexItem {
                            total_chunks: 0,
                            tx_root: H256::random(),
                            ledger: DataLedger::Publish,
                        },
                        LedgerIndexItem {
                            total_chunks: 8,
                            tx_root: H256::random(),
                            ledger: DataLedger::Submit,
                        },
                        LedgerIndexItem {
                            total_chunks: one_year_total,
                            tx_root: H256::random(),
                            ledger: DataLedger::OneYear,
                        },
                        LedgerIndexItem {
                            total_chunks: 0,
                            tx_root: H256::random(),
                            ledger: DataLedger::ThirtyDay,
                        },
                    ],
                },
                3 + i as u64,
            )?;
        }
        let range = find_block_range(
            slot0(),
            geom,
            &idx2,
            DataLedger::OneYear,
            18,
            parent_hash,
            &guard,
            &db2,
        )?
        .expect("OneYear slot 0 holds data");
        assert_eq!((range.min_block.height, range.max_block.height), (3, 4));
        Ok(())
    }

    #[tokio::test]
    async fn find_block_range_unmigrated_tail_and_per_slot_straddle_attribution() -> eyre::Result<()>
    {
        // 1. NC-0042 R1: slot 1 [10,20) extends past migrated index tip (14) into unmigrated tree tail (18, 22).
        let mut nc = NodeConfig::testing();
        nc.consensus.get_mut().num_chunks_in_partition = 10;
        let config = Config::new_with_random_peer_id(nc);
        let geom = PartitionGeometry::legacy(&config.consensus);

        let mut headers: Vec<_> = [0_u64, 8, 14, 18, 22]
            .into_iter()
            .enumerate()
            .map(|(h, t)| mock_ledger_header(h as u64, vec![], t, vec![]))
            .collect();
        let guard = build_chain_tree(&mut headers, &[])?;
        let (db, _dir) = test_db()?;
        let idx = BlockIndex::new_for_testing(db.clone());
        push_submit_index(
            &idx,
            &[
                (headers[0].block_hash, 0),
                (headers[1].block_hash, 8),
                (headers[2].block_hash, 14),
            ],
        )?;
        let range = find_block_range(
            BTreeMap::from([(SlotIndex::new(1), vec![IrysAddress::ZERO])]),
            geom,
            &idx,
            DataLedger::Submit,
            22,
            headers[4].block_hash,
            &guard,
            &db,
        )?
        .expect("slot 1 holds data");
        assert_eq!((range.min_block.height, range.min_block.base), (2, 8));
        assert_eq!(
            (
                range.max_block.height,
                range.max_block.block_hash,
                range.max_block.base
            ),
            (4, headers[4].block_hash, 18)
        );
        let (tx_to_miners, _) = collect_tx_to_miners_from_range(
            range,
            DataLedger::Submit,
            config.consensus.chunk_size,
            geom,
            &guard,
            &MempoolReadGuard::stub(),
            &db,
        )
        .await?;
        assert!(tx_to_miners.is_empty());

        // 2. NC-0042 R4: a single block straddling expired slot 0 (miner A) and slot 1 (miner B)
        // attributes each tx strictly to its start-offset slot's miner, not the block union.
        let mut nc2 = NodeConfig::testing();
        nc2.consensus.get_mut().chunk_size = 1;
        nc2.consensus.get_mut().num_chunks_in_partition = 4;
        let config2 = Config::new_with_random_peer_id(nc2);
        let geom2 = PartitionGeometry::legacy(&config2.consensus);
        let txs: Vec<_> = (1_u8..=4)
            .map(|b| {
                let mut id = [0_u8; 32];
                id[0] = b;
                mk_tx(H256::from(id), 2, U256::zero(), None, IrysAddress::ZERO)
            })
            .collect();
        let tx_ids: Vec<H256> = txs.iter().map(|t| t.id).collect();
        let mut headers2 = vec![
            mock_ledger_header(0, vec![], 0, vec![]),
            mock_ledger_header(1, vec![], 8, tx_ids.clone()),
        ];
        let guard2 = build_chain_tree(&mut headers2, &[(1, DataLedger::Submit, txs.clone())])?;
        let (db2, _dir2) = test_db()?;
        db2.update_eyre(|wtx| {
            for t in &txs {
                insert_tx_header(wtx, t)?;
            }
            Ok(())
        })?;
        let idx2 = BlockIndex::new_for_testing(db2.clone());
        push_submit_index(
            &idx2,
            &[(headers2[0].block_hash, 0), (headers2[1].block_hash, 8)],
        )?;
        let (ma, mb) = (
            IrysAddress::repeat_byte(0xAA),
            IrysAddress::repeat_byte(0xBB),
        );
        let range2 = find_block_range(
            BTreeMap::from([(SlotIndex::new(0), vec![ma]), (SlotIndex::new(1), vec![mb])]),
            geom2,
            &idx2,
            DataLedger::Submit,
            8,
            headers2[1].block_hash,
            &guard2,
            &db2,
        )?
        .expect("straddle slots hold data");
        let (tx_to_miners, _) = collect_tx_to_miners_from_range(
            range2,
            DataLedger::Submit,
            config2.consensus.chunk_size,
            geom2,
            &guard2,
            &MempoolReadGuard::stub(),
            &db2,
        )
        .await?;
        assert_eq!(tx_to_miners[&tx_ids[0]].as_slice(), &[ma]);
        assert_eq!(tx_to_miners[&tx_ids[1]].as_slice(), &[ma]);
        assert_eq!(tx_to_miners[&tx_ids[2]].as_slice(), &[mb]);
        assert_eq!(tx_to_miners[&tx_ids[3]].as_slice(), &[mb]);
        Ok(())
    }

    #[tokio::test]
    async fn unmigrated_submit_inclusion_slow_path_tree_reads_and_order_checks() -> eyre::Result<()>
    {
        use crate::mempool_service::{AtomicMempoolState, create_state};
        use irys_types::MempoolConfig;

        // 1. Slow path resolves unmigrated Submit inclusion from BlockTree with correct (base, total).
        let target = H256::random();
        let mut headers = [
            mock_ledger_header(0, vec![], 5, vec![]),
            mock_ledger_header(1, vec![], 12, vec![target]),
            mock_ledger_header(2, vec![], 20, vec![]),
        ];
        let guard = build_chain_tree(&mut headers, &[])?;
        let (db, _dir) = test_db()?;
        let idx = BlockIndex::new_for_testing(db.clone());
        let default_cfg = Config::new_with_random_peer_id(NodeConfig::testing());
        let range = ExpiredSubmitRange {
            block_height: 3,
            range_end: 12,
            parent_block_hash: headers[2].block_hash,
        };
        let inc = resolve_submit_inclusion(target, &range, &default_cfg, &idx, &guard, &db)?
            .expect("slow path resolves unmigrated inclusion");
        assert_eq!(
            (inc.block_hash, inc.base, inc.total),
            (headers[1].block_hash, 5, 12)
        );
        assert_eq!(submit_span_verdict(inc.base, inc.total, 12), Some(true));
        assert_eq!(submit_span_verdict(inc.base, inc.total, 5), Some(false));

        // 2. Sealed unmigrated inclusion block (body in reverse order -> stored in header order):
        // - `submit_tx_expired` reads exact start offsets from tree when DB & mempool are empty.
        // - Tree tx headers match mempool & DB copies on signed fields and header order.
        // - Body-order mismatch in `SealedBlock::new_unchecked` returns Err.
        let mut nc = NodeConfig::testing();
        nc.consensus.get_mut().chunk_size = 1;
        let config = Config::new_with_random_peer_id(nc);
        let consensus = ConsensusConfig::testing();
        let signer = IrysSigner::random_signer(&consensus);
        let signed = |data_size: u64| -> eyre::Result<DataTransactionHeader> {
            let mut tx = DataTransactionHeader::new(&consensus);
            tx.data_size = data_size;
            tx.sign(&signer)
        };
        let first = signed(3)?;
        let second = signed(4)?;

        let mut genesis = mock_ledger_header(0, vec![], 5, vec![]);
        genesis.cumulative_diff = 0.into();
        genesis.test_sign();
        let mut inclusion = mock_ledger_header(1, vec![], 12, vec![first.id, second.id]);
        inclusion.previous_block_hash = genesis.block_hash;
        inclusion.cumulative_diff = 1.into();
        inclusion.test_sign();
        let mut parent = mock_ledger_header(2, vec![], 12, vec![]);
        parent.previous_block_hash = inclusion.block_hash;
        parent.cumulative_diff = 2.into();
        parent.test_sign();

        let sealed_inc = Arc::new(SealedBlock::new(
            inclusion.clone(),
            BlockBody {
                block_hash: inclusion.block_hash,
                data_transactions: vec![second.clone(), first.clone()],
                commitment_transactions: vec![],
            },
            irys_types::ConsensusConfig::testing().chain_id,
        )?);
        let sealed_parent = Arc::new(SealedBlock::new(
            parent.clone(),
            BlockBody {
                block_hash: parent.block_hash,
                ..Default::default()
            },
            irys_types::ConsensusConfig::testing().chain_id,
        )?);
        let mut tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        tree.mark_tip(&genesis.block_hash)?;
        for s in [&sealed_inc, &sealed_parent] {
            tree.add_block(
                s,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
            )?;
        }
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));
        let (db, _dir) = test_db()?;
        let idx = BlockIndex::new_for_testing(db.clone());
        let empty_mp = MempoolReadGuard::stub();

        // h1 spans [5, 12): first @ 5, second @ 8.
        for (range_end, exp_first, exp_second) in
            [(6, true, false), (8, true, false), (9, true, true)]
        {
            let r = ExpiredSubmitRange {
                block_height: 3,
                range_end,
                parent_block_hash: parent.block_hash,
            };
            for (tx, expected) in [(&first, exp_first), (&second, exp_second)] {
                assert_eq!(
                    submit_tx_expired(tx.id, &r, &config, &idx, &guard, &empty_mp, &db).await?,
                    expected
                );
            }
        }

        // Parity with mempool & DB copies.
        db.update_eyre(|wtx| {
            insert_tx_header(wtx, &first)?;
            insert_tx_header(wtx, &second)?;
            Ok(())
        })?;
        let mut mp_state = create_state(&MempoolConfig::testing(), &[]);
        for tx in [&first, &second] {
            let mut copy = tx.clone();
            copy.set_metadata(DataTransactionMetadata::with_included_height(1));
            mp_state
                .bounded_insert_data_tx(copy)
                .map_err(|e| eyre!("mempool insert: {e:?}"))?;
        }
        let mp = MempoolReadGuard::new(AtomicMempoolState::new(mp_state));
        let ordered_ids = vec![first.id, second.id];
        let from_sealed = ledger_tx_headers_of_sealed_block(&sealed_inc, DataLedger::Submit)?;
        let from_tree = ledger_tx_headers_of_block(
            inclusion.block_hash,
            DataLedger::Submit,
            &guard,
            &empty_mp,
            &db,
        )
        .await?;
        let from_mp = get_data_tx_in_parallel(ordered_ids.clone(), &mp, &db).await?;
        let from_db = get_data_tx_in_parallel(ordered_ids, &empty_mp, &db).await?;
        let id_sz = |txs: &[DataTransactionHeader]| -> Vec<_> {
            txs.iter().map(|t| (t.id, t.data_size)).collect()
        };
        assert_eq!(id_sz(&from_sealed), vec![(first.id, 3), (second.id, 4)]);
        for other in [&from_tree, &from_mp, &from_db] {
            assert_eq!(id_sz(&from_sealed), id_sz(other));
            assert!(
                from_sealed
                    .iter()
                    .zip(other.iter())
                    .all(|(a, b)| a.eq_tx(b))
            );
        }

        // Reordered body in unchecked sealed block is rejected.
        let reordered = SealedBlock::new_unchecked(
            Arc::clone(sealed_inc.header()),
            BlockTransactions {
                data_txs: [(DataLedger::Submit, vec![second, first])].into(),
                ..Default::default()
            },
        );
        assert!(ledger_tx_headers_of_sealed_block(&reordered, DataLedger::Submit).is_err());
        Ok(())
    }

    // === Branch-correct promotion resolution (NC-0042 P0) ===

    #[test]
    fn resolve_promoted_on_branch_fork_isolation_and_ignores_in_window_hint() -> eyre::Result<()> {
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let target = H256::random();

        // 1. Competing forks at height 2: `h2_promoted` carries target in Publish, `h2_bare` does not.
        let mut genesis = mock_ledger_header(0, vec![], 0, vec![]);
        genesis.cumulative_diff = 0.into();
        genesis.test_sign();
        let mut h1 = mock_ledger_header(1, vec![], 0, vec![]);
        h1.previous_block_hash = genesis.block_hash;
        h1.cumulative_diff = 1.into();
        h1.test_sign();
        let mut h2_promoted = mock_ledger_header(2, vec![target], 0, vec![]);
        h2_promoted.previous_block_hash = h1.block_hash;
        h2_promoted.cumulative_diff = 2.into();
        h2_promoted.test_sign();
        let mut h2_bare = mock_ledger_header(2, vec![], 0, vec![]);
        h2_bare.previous_block_hash = h1.block_hash;
        h2_bare.cumulative_diff = 3.into();
        h2_bare.test_sign();

        let mut tree = BlockTree::new(&genesis, ConsensusConfig::testing());
        tree.mark_tip(&genesis.block_hash)?;
        for h in [&h1, &h2_promoted, &h2_bare] {
            let sealed = Arc::new(SealedBlock::new_unchecked(
                Arc::new(h.clone()),
                BlockTransactions::default(),
            ));
            tree.add_block(
                &sealed,
                Arc::new(CommitmentSnapshot::default()),
                Arc::new(EpochSnapshot::default()),
                dummy_ema_snapshot(),
            )?;
        }
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(tree)));
        let (db, _dir) = test_db()?;

        assert!(
            resolve_promoted_on_branch(&[target], h2_promoted.block_hash, 3, &config, &guard, &db)?
                .contains(&target)
        );
        assert!(
            resolve_promoted_on_branch(&[target], h2_bare.block_hash, 3, &config, &guard, &db)?
                .is_empty()
        );

        // 2. Plant an in-window node-local MBH + promoted_height hint on a divergent sibling `h1_alt`:
        // naive `canonical_promoted_height(2)` is fooled, but `resolve_promoted_on_branch` on `h2_bare` ignores it.
        let mut h1_alt = mock_ledger_header(1, vec![target], 0, vec![]);
        h1_alt.previous_block_hash = genesis.block_hash;
        h1_alt.cumulative_diff = 100.into();
        h1_alt.test_sign();
        let tx_hdr = mk_tx(target, 0, U256::zero(), None, IrysAddress::ZERO);
        db.update_eyre(|wtx| {
            insert_tx_header(wtx, &tx_hdr)?;
            set_data_tx_included_height(wtx, &target, 1)?;
            set_data_tx_promoted_height(wtx, &target, 1)?;
            insert_block_header(wtx, &h1_alt)?;
            wtx.put::<MigratedBlockHashes>(1, h1_alt.block_hash)?;
            Ok(())
        })?;
        assert_eq!(
            db.view_eyre(|tx| canonical_promoted_height(tx, &target, 2))?,
            Some(1),
            "precondition: in-window node-canonical block fools a parent-height lookup"
        );
        assert!(
            resolve_promoted_on_branch(&[target], h2_bare.block_hash, 3, &config, &guard, &db)?
                .is_empty(),
            "resolver must ignore node-local in-window promoted_height hint"
        );
        Ok(())
    }

    #[test]
    fn resolve_promoted_below_walk_window_uses_finalized_fallback() -> eyre::Result<()> {
        let mut nc = NodeConfig::testing();
        nc.consensus.get_mut().block_tree_depth = 5;
        nc.consensus.get_mut().mempool.tx_anchor_expiry_depth = 5;
        let config = Config::new_with_random_peer_id(nc);
        let (block_height, promote_height) = (20_u64, 2_u64);
        let target = H256::random();

        let mut headers: Vec<_> = (0..block_height)
            .map(|h| {
                mock_ledger_header(
                    h,
                    if h == promote_height {
                        vec![target]
                    } else {
                        vec![]
                    },
                    0,
                    vec![],
                )
            })
            .collect();
        let guard = build_chain_tree(&mut headers, &[])?;
        let (db, _dir) = test_db()?;
        let tx_hdr = mk_tx(target, 0, U256::zero(), None, IrysAddress::ZERO);
        db.update_eyre(|wtx| {
            insert_tx_header(wtx, &tx_hdr)?;
            set_data_tx_included_height(wtx, &target, 1)?;
            set_data_tx_promoted_height(wtx, &target, promote_height)?;
            insert_block_header(wtx, &headers[promote_height as usize])?;
            wtx.put::<MigratedBlockHashes>(
                promote_height,
                headers[promote_height as usize].block_hash,
            )?;
            Ok(())
        })?;

        let parent_hash = headers[(block_height - 1) as usize].block_hash;
        assert!(
            resolve_promoted_on_branch(&[target], parent_hash, block_height, &config, &guard, &db)?
                .contains(&target)
        );
        assert!(
            resolve_promoted_on_branch(
                &[H256::random()],
                parent_hash,
                block_height,
                &config,
                &guard,
                &db
            )?
            .is_empty()
        );
        Ok(())
    }

    // === Cascade / Delta epoch & slot expiry transitions and minerless settlement ===

    #[tokio::test]
    async fn submit_expiry_epoch_transitions_unwritten_and_frontier_slots() -> eyre::Result<()> {
        let config = config_with_cascade();
        let n = config.consensus.epoch.num_blocks_in_epoch;
        let cycle = config.consensus.epoch.submit_ledger_epoch_length * n;
        let expiry_h = cycle + n;
        let probe_h = expiry_h + 1;

        // 1. Canonical epoch evolution: h=N writes [0,18), h=2N refreshes slot 1 to 19, h=3N..6N idle.
        // Only slot 0 expires; slot 1 (refreshed) and preallocated unwritten slots 2/3 stay live.
        let mut epoch = empty_epoch_snapshot(&config);
        let mut steps = vec![(0, 0), (n, 18), (2 * n, 19)];
        for h in (3 * n..=expiry_h).step_by(n as usize) {
            steps.push((h, 19));
        }
        let prev_epoch = run_epochs(&mut epoch, &steps)?;
        assert_eq!(
            epoch.get_all_expired_term_slot_indexes(
                DataLedger::Submit,
                probe_h,
                ForBlock::active(),
                19
            ),
            vec![0]
        );

        let tx0 = mk_tx(H256::random(), 10, U256::zero(), None, IrysAddress::ZERO);
        let tx1 = mk_tx(H256::random(), 9, U256::zero(), None, IrysAddress::ZERO);
        let mut inc_genesis = mock_ledger_header(0, vec![], 0, vec![]);
        inc_genesis.cumulative_diff = 0.into();
        inc_genesis.test_sign();
        let mut inc_block = mock_ledger_header(1, vec![], 19, vec![tx0.id, tx1.id]);
        inc_block.previous_block_hash = inc_genesis.block_hash;
        inc_block.cumulative_diff = 1.into();
        inc_block.test_sign();
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &inc_genesis,
            ConsensusConfig::testing(),
        ))));
        let (db, _dir) = test_db()?;
        db.update_eyre(|wtx| {
            for tx in [&tx0, &tx1] {
                insert_tx_header(wtx, tx)?;
                set_data_tx_included_height(wtx, &tx.id, 1)?;
            }
            for (h, hdr) in [&inc_genesis, &inc_block].into_iter().enumerate() {
                insert_block_header(wtx, hdr)?;
                wtx.put::<MigratedBlockHashes>(h as u64, hdr.block_hash)?;
            }
            Ok(())
        })?;
        let idx = BlockIndex::new_for_testing(db.clone());
        push_submit_index(
            &idx,
            &[(inc_genesis.block_hash, 0), (inc_block.block_hash, 19)],
        )?;

        let range = expired_submit_range(probe_h, &epoch, &prev_epoch, ForBlock::active())?
            .expect("expired Submit range");
        assert!(
            submit_tx_expired(
                tx0.id,
                &range,
                &config,
                &idx,
                &guard,
                &MempoolReadGuard::stub(),
                &db
            )
            .await?
        );
        assert!(
            !submit_tx_expired(
                tx1.id,
                &range,
                &config,
                &idx,
                &guard,
                &MempoolReadGuard::stub(),
                &db
            )
            .await?
        );
        // Walk-oracle parity with block-scoped Cascade state.
        let oracle = expired_submit_tx_ids(
            &epoch,
            &prev_epoch,
            probe_h,
            &config,
            ForBlock::active(),
            idx,
            &guard,
            &MempoolReadGuard::stub(),
            &db,
        )
        .await?;
        assert_eq!(oracle, BTreeSet::from([tx0.id]));

        // 2. Partially-written frontier slot survives a full idle term; refill refreshes its clock.
        let mut stall = empty_epoch_snapshot(&config);
        let mut stall_steps = vec![(0, 0)];
        for h in (n..=expiry_h).step_by(n as usize) {
            stall_steps.push((h, 18));
        }
        let prev_stall = run_epochs(&mut stall, &stall_steps)?;
        assert_eq!(
            stall.get_all_expired_term_slot_indexes(
                DataLedger::Submit,
                probe_h,
                ForBlock::active(),
                18
            ),
            vec![0]
        );
        let slots = stall.ledgers.get_slots(DataLedger::Submit);
        assert!(slots[0].is_expired && !slots[1].is_expired);

        let mut parent = IrysBlockHeader::new_mock_header();
        parent.data_ledgers[DataLedger::Submit].total_chunks = 18;
        let range = expired_submit_range(probe_h, &stall, &parent, ForBlock::active())?
            .expect("slot 0 expired");
        assert_eq!(range.range_end, 10);

        let resume_h = cycle + 2 * n;
        let mut resume_hdr = submit_epoch_header(resume_h, 25);
        resume_hdr.test_sign();
        stall.perform_epoch_tasks(&Some(prev_stall), &resume_hdr, vec![])?;
        assert_eq!(
            stall.ledgers.get_slots(DataLedger::Submit)[1].last_height,
            resume_h
        );
        assert_eq!(
            stall.get_all_expired_term_slot_indexes(
                DataLedger::Submit,
                resume_h + 1,
                ForBlock::active(),
                25
            ),
            vec![0]
        );
        Ok(())
    }

    #[test]
    fn expired_submit_range_non_prefix_bail_and_empty_written_range() -> eyre::Result<()> {
        // 1. P1-3: non-contiguous expired set {0, 2} bails loudly instead of over-approximating.
        let config = Config::new_with_random_peer_id(NodeConfig::testing());
        let mut epoch = empty_epoch_snapshot(&config);
        epoch.ledgers[DataLedger::Submit].allocate_slots(4, 1);
        let cps = config.consensus.num_chunks_in_partition;
        epoch
            .ledgers
            .touch_filled_slots(DataLedger::Submit, 0, cps, cps, 1, ForBlock::active());
        epoch.ledgers.touch_filled_slots(
            DataLedger::Submit,
            2 * cps,
            3 * cps,
            cps,
            1,
            ForBlock::active(),
        );
        let ep = &config.consensus.epoch;
        let block_h = ep.submit_ledger_epoch_length * ep.num_blocks_in_epoch + 50;
        assert_eq!(
            epoch.get_all_expired_term_slot_indexes(
                DataLedger::Submit,
                block_h,
                ForBlock::active(),
                3 * cps
            ),
            vec![0, 2]
        );
        let mut parent = IrysBlockHeader::new_mock_header();
        parent.data_ledgers[DataLedger::Submit].total_chunks = 3 * cps;
        let err = expired_submit_range(block_h, &epoch, &parent, ForBlock::active())
            .expect_err("non-prefix expired set must bail");
        assert!(err.to_string().contains("not a contiguous prefix"), "{err}");

        // 2. Pre-Cascade unwritten slot recycle (0 chunks written) yields None range.
        let mut nc = NodeConfig::testing();
        nc.consensus.get_mut().hardforks.cascade = None;
        let pre_cfg = Config::new_with_random_peer_id(nc);
        let mut pre_epoch = empty_epoch_snapshot(&pre_cfg);
        pre_epoch.ledgers[DataLedger::Submit].allocate_slots(2, 1);
        let expiry_h = pre_cfg.consensus.epoch.submit_ledger_epoch_length
            * pre_cfg.consensus.epoch.num_blocks_in_epoch
            + 50;
        let infos = pre_epoch.ledgers.expire_partitions(
            expiry_h,
            ForBlock::inactive(),
            |_| 0,
            pre_cfg.consensus.num_chunks_in_partition,
        );
        assert!(infos.is_empty());
        assert!(pre_epoch.ledgers.get_slots(DataLedger::Submit)[0].is_expired);
        assert_eq!(
            pre_epoch.get_all_expired_term_slot_indexes(
                DataLedger::Submit,
                expiry_h + 1,
                ForBlock::inactive(),
                0
            ),
            vec![0]
        );
        let mut parent0 = IrysBlockHeader::new_mock_header();
        parent0.data_ledgers[DataLedger::Submit].total_chunks = 0;
        assert!(
            expired_submit_range(expiry_h + 1, &pre_epoch, &parent0, ForBlock::inactive())?
                .is_none()
        );
        Ok(())
    }

    /// An expired Submit slot with empty `partitions` (all replicas unpledged) must still settle
    /// perm-fee refunds for unpromoted txs while distributing no term-fee rewards.
    #[test_log::test(tokio::test)]
    async fn empty_partition_expired_slot_still_refunds_unpromoted_txs() -> eyre::Result<()> {
        let config = config_with_cascade();
        let n = config.consensus.epoch.num_blocks_in_epoch;
        let cycle = config.consensus.epoch.submit_ledger_epoch_length * n;
        let expiry_h = n + cycle;
        let submit_total = config.consensus.num_chunks_in_partition;

        let mut epoch = empty_epoch_snapshot(&config);
        let mut steps = vec![(0, 0)];
        for h in (n..expiry_h).step_by(n as usize) {
            steps.push((h, submit_total));
        }
        run_epochs(&mut epoch, &steps)?;
        {
            let slots = epoch.ledgers.get_slots(DataLedger::Submit);
            assert!(slots.len() >= 2 && slots[0].has_been_written && !slots[0].is_expired);
            assert!(slots[0].partitions.is_empty());
        }
        assert_eq!(
            epoch.get_all_expired_term_slot_indexes(
                DataLedger::Submit,
                expiry_h,
                ForBlock::active(),
                submit_total
            ),
            vec![0]
        );
        assert!(
            epoch
                .get_expiring_partition_info(
                    expiry_h,
                    DataLedger::Submit,
                    submit_total,
                    ForBlock::active()
                )
                .is_empty()
        );

        let tx_a = mk_tx(
            H256::random(),
            6,
            U256::from(1000),
            Some(U256::from(7001)),
            IrysAddress::random(),
        );
        let tx_b = mk_tx(
            H256::random(),
            4,
            U256::from(1000),
            Some(U256::from(7002)),
            IrysAddress::random(),
        );
        let mut inc_genesis = mock_ledger_header(0, vec![], 0, vec![]);
        inc_genesis.cumulative_diff = 0.into();
        inc_genesis.test_sign();
        let mut inc_block = mock_ledger_header(1, vec![], submit_total, vec![tx_a.id, tx_b.id]);
        inc_block.previous_block_hash = inc_genesis.block_hash;
        inc_block.cumulative_diff = 1.into();
        inc_block.test_sign();
        let guard = BlockTreeReadGuard::new(Arc::new(RwLock::new(BlockTree::new(
            &inc_genesis,
            ConsensusConfig::testing(),
        ))));
        let (db, _dir) = test_db()?;
        db.update_eyre(|wtx| {
            insert_tx_header(wtx, &tx_a)?;
            insert_tx_header(wtx, &tx_b)?;
            for (h, hdr) in [&inc_genesis, &inc_block].into_iter().enumerate() {
                insert_block_header(wtx, hdr)?;
                wtx.put::<MigratedBlockHashes>(h as u64, hdr.block_hash)?;
            }
            Ok(())
        })?;
        let idx = BlockIndex::new_for_testing(db.clone());
        push_submit_index(
            &idx,
            &[
                (inc_genesis.block_hash, 0),
                (inc_block.block_hash, submit_total),
            ],
        )?;

        let walk_floor = expiry_h
            .saturating_sub(crate::block_validation::prior_inclusion_walk_depth(&config))
            .saturating_sub(2);
        let mut walk_prev = None;
        let mut parent_header = None;
        for h in walk_floor..expiry_h {
            let mut hdr = mock_ledger_header(h, vec![], submit_total, vec![]);
            if let Some(prev) = walk_prev {
                hdr.previous_block_hash = prev;
            }
            hdr.cumulative_diff = h.into();
            hdr.test_sign();
            db.update_eyre(|wtx| {
                insert_block_header(wtx, &hdr)?;
                Ok(())
            })?;
            walk_prev = Some(hdr.block_hash);
            parent_header = Some(hdr);
        }
        let parent_header = parent_header.expect("walk chain is non-empty");

        let delta = calculate_expired_ledger_fees(
            &epoch,
            &parent_header,
            expiry_h,
            DataLedger::Submit,
            &config,
            idx,
            &guard,
            &MempoolReadGuard::stub(),
            &db,
            true,
            submit_total,
            ForBlock::active(),
        )
        .await?;
        let refunds: BTreeMap<_, _> = delta
            .user_perm_fee_refunds
            .iter()
            .map(|(id, amt, addr)| (*id, (*amt, *addr)))
            .collect();
        assert_eq!(refunds.len(), 2);
        for tx in [&tx_a, &tx_b] {
            assert_eq!(
                refunds.get(&tx.id).copied(),
                Some((tx.perm_fee.unwrap().get(), tx.signer))
            );
        }
        assert!(delta.reward_balance_increment.is_empty());
        Ok(())
    }
}
