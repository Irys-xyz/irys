use crate::block_tree_service::ReorgEvent;
use crate::chunk_ingress_service::ChunkIngressMessage;
use crate::ingress_proof_coverage::split_into_groups;
use crate::mempool_service::{Inner, MempoolError, TxIngressError};
use eyre::OptionExt as _;
use irys_database::db::DatabaseProviderCacheExt as _;
use irys_types::{
    CommitmentTransaction, DataCommitment, DataLedger, DataRoot, H256, IngressProof,
    IrysTransactionCommon, IrysTransactionId, SealedBlock, SendTraced as _, SystemLedger,
};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tracing::{debug, error, info, instrument, warn};

fn best_effort_reorg_tx_proof_count(
    proofs: &[IngressProof],
    tx_headers: &[(H256, DataRoot, u64)],
    txid: H256,
    geometry: &irys_data_tree::Geometry,
    max_ingress_proofs_per_tx: u16,
) -> usize {
    split_into_groups(
        proofs,
        tx_headers,
        geometry,
        usize::from(max_ingress_proofs_per_tx),
    )
    .ok()
    .and_then(|groups| {
        let tx_index = tx_headers.iter().position(|(id, _, _)| *id == txid)?;
        groups
            .into_iter()
            .find(|group| group.tx_index == tx_index)
            .map(|group| group.proofs.len())
    })
    .unwrap_or(proofs.len())
}

fn wake_confirmed_submit_pending_proofs(
    service_senders: &crate::services::ServiceSenders,
    tx_id: H256,
) {
    if let Err(error) = service_senders
        .chunk_ingress
        .send_traced(ChunkIngressMessage::ProcessPendingIngressProofsForTx(tx_id))
    {
        warn!(tx.id = %tx_id, ?error, "Failed to wake pending ingress proofs");
    }
}

impl Inner {
    /// Updates in-memory mempool state for a confirmed block.
    ///
    /// DB persistence of canonical `included_height` / `promoted_height` (and of
    /// full tx headers) happens at migration time via
    /// `BlockMigrationService::persist_block`, not at confirmation. This handler
    /// only updates:
    /// - In-memory metadata (included_height, promoted_height)
    /// - `CachedDataRoots` DB cache (needed for chunk ingress validation)
    /// - Pending tx pruning
    #[instrument(skip_all, fields(block.hash = %sealed_block.header().block_hash, block.height = sealed_block.header().height), err)]
    pub async fn handle_block_confirmed_message(
        &self,
        sealed_block: Arc<SealedBlock>,
    ) -> Result<(), TxIngressError> {
        let block = sealed_block.header();
        let submit_txids = &block.data_ledgers[DataLedger::Submit].tx_ids.0;
        let publish_txids = &block.data_ledgers[DataLedger::Publish].tx_ids.0;
        let one_year_txids = block
            .data_ledgers
            .iter()
            .find(|l| l.ledger_id == DataLedger::OneYear as u32)
            .map(|l| l.tx_ids.0.as_slice())
            .unwrap_or(&[]);
        let thirty_day_txids = block
            .data_ledgers
            .iter()
            .find(|l| l.ledger_id == DataLedger::ThirtyDay as u32)
            .map(|l| l.tx_ids.0.as_slice())
            .unwrap_or(&[]);
        let commitment_txids = block.commitment_tx_ids();

        // Only term-ledger txids (Submit / OneYear / ThirtyDay) receive
        // `included_height`. Publish txids are excluded here because Publish
        // confirmation sets `promoted_height` (passed separately below), not
        // `included_height`; the `included_height` for a Publish tx was already
        // recorded at the time the tx was first confirmed in Submit.
        let term_ledger_txids: Vec<H256> = submit_txids
            .iter()
            .chain(one_year_txids.iter())
            .chain(thirty_day_txids.iter())
            .copied()
            .collect();
        if let Err(e) = self
            .mempool_state
            .apply_block_confirmed_updates(
                &term_ledger_txids,
                commitment_txids,
                publish_txids,
                block.height,
            )
            .await
        {
            // `apply_block_confirmed_updates` -> `write` already triggered
            // `signal_fatal_shutdown`. Short-circuit the rest of confirmation:
            // proceeding would update the DB's `CachedDataRoots`, notify chunk
            // ingress, and prune pending txs while the mempool itself still
            // reflects pre-confirmation state — the exact partial application
            // (DB/cache moved forward, mempool stale) this fix is meant to
            // prevent. Returning Ok lets the lifecycle drive the wind-down
            // instead of panicking via `handle_message`'s spawn wrapper.
            warn!(
                ?e,
                block.hash = %block.block_hash,
                block.height = block.height,
                "Mempool contention applying block-confirmed updates; signal_fatal_shutdown already triggered, aborting confirmation work for this block"
            );
            return Ok(());
        }

        // Idempotently touch `CachedDataRoots` for each Submit-ledger tx in
        // the confirmed block.  Authoritative block_set + expiry_height
        // maintenance already happened atomically with the tip change in
        // `BlockMigrationService::persist_metadata`; this loop only tracks
        // which data_commitments had a CDR row so the proof-generation
        // notification below targets them.
        let mut confirmed_data_commitments = Vec::new();
        let geometry = self.config.data_tree_geometry();
        for submit_tx in sealed_block
            .transactions()
            .get_ledger_txs(DataLedger::Submit)
        {
            let data_root = submit_tx.data_root;
            match self.irys_db.update_cache_eyre(|db_tx| {
                irys_database::cache_data_root(db_tx, submit_tx, Some(block.as_ref()), &geometry)?;
                Ok(())
            }) {
                Ok(()) => {
                    info!(
                        %data_root,
                        tx.id = %submit_tx.id,
                        source = "block_confirmed",
                        incoming_block.hash = %block.block_hash,
                        incoming_block.height = block.height,
                        "cached_data_root.write"
                    );
                    confirmed_data_commitments
                        .push((submit_tx.id, submit_tx.data_commitment(&geometry)));
                    wake_confirmed_submit_pending_proofs(&self.service_senders, submit_tx.id);
                }
                Err(db_error) => {
                    error!(
                        %data_root,
                        tx.id = %submit_tx.id,
                        source = "block_confirmed",
                        incoming_block.hash = %block.block_hash,
                        error = ?db_error,
                        "cached_data_root.write_failed"
                    );
                }
            };
        }

        // Notify chunk ingress to try generating ingress proofs for the
        // confirmed data_commitments.  `persist_metadata` has already populated
        // `block_set` so the cheap gate in
        // `try_generate_ingress_proof_for_root` will pass; downstream
        // validation/promotion paths still re-verify canonicality.
        if !confirmed_data_commitments.is_empty()
            && let Err(e) = self.service_senders.chunk_ingress.send_traced(
                ChunkIngressMessage::TryGenerateProofsForTxs(confirmed_data_commitments),
            )
        {
            warn!("Failed to send TryGenerateProofsForTxs: {:?}", e);
        }

        if let Err(e) = self.service_senders.chunk_ingress.send_traced(
            ChunkIngressMessage::ProcessPendingIngressProofs(block.block_hash),
        ) {
            warn!("Failed to send ProcessPendingIngressProofs: {:?}", e);
        }

        self.prune_pending_txs().await;

        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all, fields(fork_parent.height = event.fork_parent.height))]
    pub async fn handle_reorg(&self, event: ReorgEvent) -> eyre::Result<()> {
        tracing::debug!(
            "Processing reorg: {} orphaned blocks from height {}",
            &event.old_fork.len(),
            &event.fork_parent.height
        );
        let new_tip = event.new_tip;

        // Re-submit orphaned txs from old fork back to mempool (normal gossip ingress)
        self.handle_confirmed_data_tx_reorg(&event).await?;
        self.handle_confirmed_commitment_tx_reorg(&event).await?;

        // Revalidate all mempool txs against new canonical chain (in-place, under write lock)
        self.reprocess_all_txs().await?;

        tracing::info!("Reorg handled, new tip: {:?}", &new_tip);
        Ok(())
    }

    /// Re-validates all mempool txs in-place against the current canonical chain.
    /// Holds a single write lock for the duration — concurrent readers (select_best_txs)
    /// see either the pre- or post-revalidation state, never a partial/empty state.
    ///
    /// Scope: anchor validity and commitment snapshot status only. Signature, fee,
    /// value, and funding checks are not repeated — those were verified on ingress
    /// and are block-height-independent.
    #[instrument(skip_all)]
    pub async fn reprocess_all_txs(&self) -> eyre::Result<()> {
        let current_height = self
            .block_tree_read_guard
            .latest_canonical_block_height()
            .ok_or_else(|| {
                TxIngressError::Other("empty canonical chain in block tree".to_owned())
            })?;

        // Pre-fetch commitment snapshot (sync block tree read, before acquiring mempool lock)
        let (commitment_snapshot, epoch_snapshot) = {
            let tree = self.block_tree_read_guard.read();
            (
                tree.canonical_commitment_snapshot(),
                tree.canonical_epoch_snapshot(),
            )
        };

        // Hold write lock only for the revalidation itself, then release before
        // sending the cache-service message (avoids holding the lock across a channel send).
        let expired_by_data_commitment = {
            let mut state = match self.mempool_state.write_for_reorg().await {
                Ok(g) => g,
                Err(e) => {
                    // `write_for_reorg` -> `write` already called
                    // `signal_fatal_shutdown`, which cancelled the lifecycle's
                    // shutdown token. Propagating Err here would bubble through
                    // `start()` into the spawn wrapper's `.expect(...)` and
                    // panic — short-circuiting the graceful shutdown that was
                    // just signaled. Skip this revalidation and let the
                    // lifecycle drive the wind-down.
                    warn!(
                        ?e,
                        "mempool reorg write lock contention; graceful shutdown already signaled, skipping reorg revalidation"
                    );
                    return Ok(());
                }
            };

            // Revalidate data txs — collect pruned txids grouped by data_commitment for cleanup
            let expired_by_data_commitment = state
                .revalidate_data_txs(&self.config.data_tree_geometry(), |tx| {
                    self.should_prune_tx(current_height, tx)
                });

            // Revalidate commitment txs — uses same prune + cache methods as ingress
            state.revalidate_commitment_txs(
                |tx| self.should_prune_tx(current_height, tx),
                |tx| commitment_snapshot.get_commitment_status(tx, &epoch_snapshot),
                self.config.node_config.mempool.max_pending_pledge_items,
            );

            expired_by_data_commitment
            // write lock (`state`) is released here
        };

        // Ask the cache service to remove reorg-pruned txids from CachedDataRoot.txid_set.
        // Same cleanup as prune_pending_txs Phase 4, covering the reorg-driven removal path.
        if !expired_by_data_commitment.is_empty()
            && let Err(e) = self.service_senders.chunk_cache.send_traced(
                crate::cache_service::CacheServiceAction::PruneTxidsFromCachedDataRoots(
                    expired_by_data_commitment,
                ),
            )
        {
            warn!(
                "Failed to send PruneTxidsFromCachedDataRoots after reorg: {}",
                e
            );
        }

        Ok(())
    }

    /// Clears the promotion state (promoted_height) for a transaction in the mempool
    /// during reorg handling. Only affects in-memory state; does not persist to DB.
    ///
    /// Returns:
    /// - `Ok(())` — tx cleared or absent (benign no-op)
    /// - `Err(MempoolError::LockContention)` — write lock contended;
    ///   `signal_fatal_shutdown` was already triggered. Caller MUST short-circuit
    ///   any iterating loop instead of continuing to contend against the
    ///   winding-down mempool.
    #[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?txid))]
    async fn mark_unpromoted_in_mempool(&self, txid: H256) -> Result<(), MempoolError> {
        match self
            .mempool_state
            .try_write(|state| {
                if let Some(wrapped_header) = state.valid_submit_ledger_tx.get_mut(&txid) {
                    wrapped_header.metadata_mut().promoted_height = None;
                    state.recent_valid_tx.put(txid, ());
                    tracing::debug!(tx.id = %txid, "Cleared promoted_height in mempool");
                    true
                } else {
                    false
                }
            })
            .await
        {
            Ok(true) => Ok(()),
            Ok(false) => {
                tracing::debug!(tx.id = %txid, "Tx not in mempool; leaving unchanged");
                Ok(())
            }
            Err(e) => {
                warn!(
                    ?e,
                    tx.id = %txid,
                    "Mempool contention during unpromote; signal_fatal_shutdown already triggered, propagating to caller"
                );
                Err(e)
            }
        }
    }

    /// Snapshot all pending Submit-ledger txs and count those whose `anchor`
    /// does not resolve to any known block (canonical chain in the block
    /// tree, or any block persisted in the DB).
    ///
    /// Used by the 30-second sweep that backs the
    /// `irys.mempool.pending_submit_unresolvable_anchors` gauge. Errors from
    /// `get_anchor_height` are swallowed (the per-tx error is logged); they
    /// count as "resolvable" so a transient DB read failure cannot inflate
    /// the alert metric.
    pub async fn count_unresolvable_submit_anchors(&self) -> usize {
        let txs = self.mempool_state.all_valid_submit_ledgers_cloned().await;
        let mut unresolvable = 0_usize;
        for tx in txs.values() {
            match crate::anchor_validation::get_anchor_height(
                &self.block_tree_read_guard,
                &self.irys_db,
                tx.anchor(),
                false, // any known block is fine — we measure availability, not canonical inclusion
            ) {
                Ok(None) => unresolvable += 1,
                Ok(Some(_)) => {}
                Err(e) => {
                    debug!(
                        tx.id = %tx.id,
                        error = %e,
                        "anchor lookup failed during unresolvable-anchor sweep; treating as resolvable"
                    );
                }
            }
        }
        unresolvable
    }

    /// Validates a given anchor for *EXPIRY* DO NOT USE FOR REGULAR ANCHOR VALIDATION
    /// this uses modified rules compared to regular anchor validation - it doesn't care about maturity, and adds an extra grace window so that txs are only expired after anchor_expiry_depth + block_migration_depth
    /// this is to ensure txs stay in the mempool long enough for their parent block to confirm
    /// swallows errors from get_anchor_height (but does log them)
    #[tracing::instrument(level = "trace", skip_all, fields(tx.id = ?tx.id(), current_height = current_height
    ))]
    pub fn should_prune_tx(&self, current_height: u64, tx: &impl IrysTransactionCommon) -> bool {
        let anchor_height = match crate::anchor_validation::get_anchor_height(
            &self.block_tree_read_guard,
            &self.irys_db,
            tx.anchor(),
            false, /* does not need to be canonical */
        ) {
            Ok(Some(h)) => h,
            // if we don't know about the anchor, we should prune
            // note: this can happen, i.e if we did a block rollback.
            Ok(None) => return true,
            Err(e) => {
                // we can't tell due to an error
                error!("Error checking if we should prune tx {} - {}", &tx.id(), e);
                return false;
            }
        };

        // Window depends on the tx kind (data vs commitment); the tx reports it.
        let anchor_expiry_depth = tx.anchor_expiry_depth(&self.config.consensus);
        let effective_expiry_depth =
            anchor_expiry_depth + self.config.consensus.block_migration_depth as u64 + 5;

        let resolved_expiry_depth = current_height.saturating_sub(effective_expiry_depth);

        let should_prune = anchor_height < resolved_expiry_depth;
        debug!(
            "TX {} anchor {} height {}, expiry is set to <{}, should prune? {}",
            &tx.id(),
            &tx.anchor(),
            &anchor_height,
            &resolved_expiry_depth,
            &should_prune
        );
        should_prune
    }

    /// Re-validates the anchors for every tx, using `validate_anchor_for_expiry`
    /// txs that are no longer valid are removed from the mempool and marked as invalid so we no longer accept them
    ///
    /// Uses a 3-phase approach to minimize lock acquisitions:
    /// 1. Single read lock: snapshot all txs
    /// 2. Outside the lock: evaluate which txs should be pruned (reads block tree + DB, not mempool)
    /// 3. Single write lock: batch-remove all expired txs
    #[instrument(skip_all)]
    pub async fn prune_pending_txs(&self) {
        let current_height = match self.block_tree_read_guard.latest_canonical_block_height() {
            Some(height) => height,
            None => {
                error!("Empty canonical chain in block tree during anchor expiry pruning");
                return;
            }
        };

        // Phase 1: Snapshot all txs under a single read lock each
        let data_txs = self.mempool_state.all_valid_submit_ledgers_cloned().await;
        let commitment_txs_by_addr = self
            .mempool_state
            .read_or("all_valid_commitment_txs_cloned", HashMap::new, |g| {
                g.valid_commitment_tx.clone()
            })
            .await;

        // Phase 2: Evaluate expiry
        let mut expired_data: Vec<(H256, H256)> = Vec::new();
        let mut expired_by_data_commitment: HashMap<DataCommitment, Vec<H256>> = HashMap::new();
        let geometry = self.config.data_tree_geometry();
        for tx in data_txs.values() {
            if self.should_prune_tx(current_height, tx) {
                expired_data.push((tx.id, tx.anchor));
                expired_by_data_commitment
                    .entry(tx.data_commitment(&geometry))
                    .or_default()
                    .push(tx.id);
            }
        }

        let mut expired_commits: Vec<(H256, H256)> = Vec::new();
        for txs in commitment_txs_by_addr.values() {
            for tx in txs {
                if self.should_prune_tx(current_height, tx) {
                    expired_commits.push((tx.id(), tx.anchor()));
                }
            }
        }

        // Phase 3a: Batch-remove expired data txs under a single write lock.
        //
        // The `data_txs_pruned` flag gates Phase 4 (cache invalidation): if this
        // write fails, the mempool still holds the txs, so notifying the cache
        // to remove their entries from `CachedDataRoot.txid_set` would create a
        // desync where the cache says "no such tx for this data_commitment" while
        // the mempool still has it — silently dropping txs from publish
        // candidate selection until the next prune cycle.
        let data_txs_pruned = if expired_data.is_empty() {
            true
        } else {
            match self.mempool_state.batch_prune_data_txs(&expired_data).await {
                Ok(()) => true,
                Err(e) => {
                    // `batch_prune_data_txs` -> `write` already triggered
                    // `signal_fatal_shutdown`. Skip cache invalidation to keep
                    // mempool ⇄ CachedDataRoots in sync; the lifecycle drives
                    // the wind-down.
                    warn!(
                        ?e,
                        "Mempool contention pruning expired data txs; skipping CachedDataRoots invalidation to preserve cache invariant"
                    );
                    false
                }
            }
        };

        // Phase 3b: Batch-remove expired commitment txs under a single write lock.
        // Independent of Phase 3a / Phase 4: commitment txs do not appear in
        // `CachedDataRoots`, so contention here cannot desync that cache.
        if !expired_commits.is_empty()
            && let Err(e) = self
                .mempool_state
                .batch_prune_commitment_txs(&expired_commits)
                .await
        {
            warn!(
                ?e,
                "Mempool contention pruning expired commitment txs; lifecycle wind-down in flight"
            );
        }

        // Phase 4: Ask the cache service to remove pruned txids from CachedDataRoot.txid_set.
        // Only fires when Phase 3a actually pruned the mempool — otherwise we'd
        // tell the cache to forget txids the mempool still serves.
        if data_txs_pruned
            && !expired_by_data_commitment.is_empty()
            && let Err(e) = self.service_senders.chunk_cache.send_traced(
                crate::cache_service::CacheServiceAction::PruneTxidsFromCachedDataRoots(
                    expired_by_data_commitment,
                ),
            )
        {
            warn!(
                "Failed to send PruneTxidsFromCachedDataRoots to cache service: {}",
                e
            );
        }
    }

    /// Handles reorging confirmed commitments (system ledger txs)
    /// Goals:
    /// - resubmit orphaned commitments to the mempool
    /// Steps:
    /// 1) reduce both full divergent forks (`old_fork` and `new_fork`) to `HashMap<SystemLedger, HashSet<IrysTransactionId>>`
    /// 2) diff `old_fork` against `new_fork` to obtain orphaned system transactions
    /// 3) clear in-memory `included_height` and resubmit orphaned commitment transactions to the mempool
    #[tracing::instrument(level = "trace", skip_all, fields(fork_parent.height = event.fork_parent.height))]
    pub async fn handle_confirmed_commitment_tx_reorg(
        &self,
        event: &ReorgEvent,
    ) -> eyre::Result<()> {
        let ReorgEvent {
            old_fork, new_fork, ..
        } = event;

        // Diff the entire divergent forks without truncating to `block_migration_depth`.
        // On a shallow reorg both forks are already `<= block_migration_depth`; on a deep
        // reorg (`recover_from_network_partition`) migrated blocks on `old_fork` are rolled
        // back to the LCA, so every block in `old_fork` is orphaned and every block in
        // `new_fork` is newly canonical.
        let mut orphaned_system_txs = diff_reorg_system_ledgers(old_fork, new_fork)?;

        // resubmit orphaned system txs

        // since these are orphaned from our ""old"" fork, they should be accessible
        // extract orphaned from commitment snapshot
        let mut orphaned_full_commitment_txs =
            HashMap::<IrysTransactionId, CommitmentTransaction>::new();
        let orphaned_commitment_tx_ids = orphaned_system_txs
            .remove(&SystemLedger::Commitment)
            .ok_or_eyre("Should be populated")?;

        for block in old_fork.iter().rev() {
            let entry = self
                .block_tree_read_guard
                .read()
                .get_commitment_snapshot(&block.header().block_hash)?;
            let all_commitments = entry.get_epoch_commitments();

            // extract all the commitment txs
            // TODO: change this so the above orphan code creates a block height/hash -> orphan tx list mapping
            // so this is more efficient & so we can do block-by-block asserts
            for orphan_commitment_tx_id in orphaned_commitment_tx_ids.iter() {
                if let Some(commitment_tx) = all_commitments
                    .iter()
                    .find(|c| c.id() == *orphan_commitment_tx_id)
                {
                    orphaned_full_commitment_txs
                        .insert(*orphan_commitment_tx_id, commitment_tx.clone());
                };
            }
        }

        // A commitment tx may be on the orphan-id list yet absent from any
        // epoch snapshot — for example, a stake/pledge tx confirmed in the
        // old fork before its first epoch boundary. That is a legitimate
        // condition during reorg cleanup; previously a hard assert here took
        // the entire mempool service down via `?`, triggering controlled
        // shutdown for what is recoverable. Continue with the partial set;
        // any txs we could not resolve will retry through the normal
        // mempool ingress paths if the peer or the dual-publish flow re-
        // submits them.
        if orphaned_full_commitment_txs.len() != orphaned_commitment_tx_ids.len() {
            let resolved: HashSet<H256> = orphaned_full_commitment_txs.keys().copied().collect();
            let missing: Vec<H256> = orphaned_commitment_tx_ids
                .iter()
                .filter(|id| !resolved.contains(id))
                .copied()
                .collect();
            warn!(
                resolved = orphaned_full_commitment_txs.len(),
                expected = orphaned_commitment_tx_ids.len(),
                ?missing,
                "Some orphaned commitment txs were not present in any epoch snapshot; \
                 continuing cleanup with the partial set"
            );
        }

        // Clear in-memory included_height for orphaned commitment transactions before resubmitting.
        // DB metadata is already cleared by BlockMigrationService::persist_metadata() in BlockTreeService.
        // On contention we abort the cleanup loop: signal_fatal_shutdown is in flight,
        // and continuing would queue more contended writes against a winding-down mempool.
        for id in orphaned_commitment_tx_ids.iter() {
            match self
                .mempool_state
                .try_write(|state| {
                    state
                        .find_commitment_mut(id)
                        .map(|tx| tx.metadata_mut().included_height = None)
                        .is_some()
                })
                .await
            {
                Ok(true) => {
                    tracing::debug!(tx.id = %id, "Cleared included_height for orphaned commitment tx in mempool");
                }
                Ok(false) => {}
                Err(e) => {
                    warn!(
                        ?e,
                        tx.id = %id,
                        "Mempool contention during commitment reorg cleanup; aborting cleanup, lifecycle will drive shutdown"
                    );
                    return Ok(());
                }
            }
        }

        // resubmit each commitment tx
        for (id, orphaned_full_commitment_tx) in orphaned_full_commitment_txs {
            if let Err(e) = self
                .handle_ingress_commitment_tx_message_gossip(orphaned_full_commitment_tx)
                .await
                .inspect_err(|e| {
                    error!(
                        "Error resubmitting orphaned commitment tx {}: {:?}",
                        &id, &e
                    )
                })
            {
                error!(
                    "Failed to resubmit orphaned commitment tx {}: {:?}",
                    &id, &e
                );
            }
        }

        Ok(())
    }

    /// Handles reorging confirmed data (Submit, Publish, OneYear, ThirtyDay) ledger transactions
    /// Goals:
    /// - resubmit orphaned term-ledger txs to the mempool
    /// - handle orphaned promotions
    ///     - ensure that the mempool's state clears `promoted_height` for these txs
    ///         so when `get_best_mempool_txs` is called, the txs are eligible for promotion again.
    /// - handle double-promotions (promoted in both forks)
    ///     - update `promoted_height` to match the new canonical fork
    /// Steps:
    /// 1) reduce both full divergent forks (`old_fork` and `new_fork`) to ledger-specific txid sets
    ///     with a secondary `HashMap<DataLedger, HashMap<IrysTransactionId, Arc<SealedBlock>>>` for reverse txid -> block lookups
    /// 2) diff `old_fork` against `new_fork` to obtain orphaned transactions and dual-published transactions
    /// 3) handle orphaned term-ledger transactions (clear `included_height` and re-submit to mempool)
    /// 4) handle orphaned Publish txs (clear `promoted_height` in mempool)
    /// 5) handle double promotions (update `promoted_height` from the new canonical fork)
    #[tracing::instrument(level = "trace", skip_all, fields(fork_parent.height = event.fork_parent.height))]
    pub async fn handle_confirmed_data_tx_reorg(&self, event: &ReorgEvent) -> eyre::Result<()> {
        let ReorgEvent {
            old_fork, new_fork, ..
        } = event;

        // Diff the entire divergent forks without truncating to `block_migration_depth`.
        // On a shallow reorg both forks are already `<= block_migration_depth`; on a deep
        // reorg (`recover_from_network_partition`) migrated blocks on `old_fork` are rolled
        // back to the LCA, so every block in `old_fork` is orphaned and every block in
        // `new_fork` is newly canonical.
        let ReorgDataLedgerDiff {
            orphaned_by_ledger: orphaned_confirmed_ledger_txs,
            published_in_both,
            new_fork_tx_block_map,
        } = diff_reorg_data_ledgers(old_fork, new_fork)?;

        // Term ledger txs (Submit, OneYear, ThirtyDay) confirmed in the old fork but orphaned
        // in the new should be re-submitted to the mempool.
        let term_ledgers = [
            DataLedger::Submit,
            DataLedger::OneYear,
            DataLedger::ThirtyDay,
        ];
        let mut orphaned_term_txs: Vec<IrysTransactionId> = Vec::new();
        for ledger in term_ledgers {
            orphaned_term_txs.extend(
                orphaned_confirmed_ledger_txs
                    .get(&ledger)
                    .into_iter()
                    .flatten(),
            );
        }

        // Clear included_height for orphaned term transactions. On contention,
        // abort: signal_fatal_shutdown is in flight and continuing would queue
        // more contended writes.
        for tx_id in &orphaned_term_txs {
            match self
                .mempool_state
                .try_write(|state| {
                    state
                        .valid_submit_ledger_tx
                        .get_mut(tx_id)
                        .map(|wrapped_tx| wrapped_tx.metadata_mut().included_height = None)
                        .is_some()
                })
                .await
            {
                Ok(true) => {
                    tracing::debug!(tx.id = %tx_id, "Cleared included_height for orphaned term tx");
                }
                Ok(false) => {}
                Err(e) => {
                    warn!(
                        ?e,
                        tx.id = %tx_id,
                        "Mempool contention during term-tx reorg cleanup; aborting"
                    );
                    return Ok(());
                }
            }
        }

        // Extract full orphaned term transactions from old fork blocks
        let mut orphaned_term_tx_map = HashMap::new();
        for block in old_fork.iter() {
            for ledger in term_ledgers {
                for tx in block.transactions().get_ledger_txs(ledger) {
                    orphaned_term_tx_map.insert(tx.id, tx.clone());
                }
            }
        }

        // 2. Re-post any reorged term ledger transactions through handle_tx_ingress_message so account balances and anchors are checked
        // 3. Filter out any invalidated transactions
        //
        // If re-ingress fails (other than Skipped), the tx is NOT in the mempool.
        // BlockMigrationService already deleted its IrysDataTxMetadata row, so the
        // CDR's txid_set still holds a tombstone entry.  The prune-loop pending-tx
        // guard treats "txid_set entry with no metadata row" as "still pending", so
        // the CDR + cached chunks + ingress proofs would be pinned indefinitely.
        // Scrubbing the txid here closes that leak.  If the tx later becomes valid,
        // fresh gossip naturally recreates the CDR entry.
        let mut dropped_by_data_commitment: HashMap<DataCommitment, Vec<H256>> = HashMap::new();
        let geometry = self.config.data_tree_geometry();
        for tx_id in orphaned_term_txs.iter() {
            if let Some(tx) = orphaned_term_tx_map.remove(tx_id) {
                let data_commitment = tx.data_commitment(&geometry);
                match self.handle_data_tx_ingress_message_gossip(tx).await {
                    Ok(_) => {}
                    Err(TxIngressError::Skipped) => {
                        debug!("Orphaned tx {} already in mempool (Skipped)", tx_id);
                    }
                    Err(e) => {
                        error!("Failed to re-submit orphaned tx {} {:?}", tx_id, &e);
                        dropped_by_data_commitment
                            .entry(data_commitment)
                            .or_default()
                            .push(*tx_id);
                    }
                }
            } else {
                warn!("Unable to get orphaned tx {:?} from sealed blocks", tx_id)
            }
        }
        if !dropped_by_data_commitment.is_empty()
            && let Err(e) = self.service_senders.chunk_cache.send_traced(
                crate::cache_service::CacheServiceAction::PruneTxidsFromCachedDataRoots(
                    dropped_by_data_commitment,
                ),
            )
        {
            warn!(
                "Failed to send PruneTxidsFromCachedDataRoots after reorg re-ingress: {}",
                e
            );
        }

        // 4. If a transaction was promoted in the orphaned fork but not the new canonical chain, clear promotion state in mempool (promoted_height = None)

        // get the confirmed (but not published) publish ledger txs from the old fork
        let orphaned_confirmed_publish_txs = orphaned_confirmed_ledger_txs
            .get(&DataLedger::Publish)
            .cloned()
            .unwrap_or_default();

        // NOTE: do NOT clear `included_height` for orphaned Publish txs here.
        // `included_height` is owned by term-ledger confirmations (Submit /
        // OneYear / ThirtyDay).  If only the Publish-promotion is orphaned
        // (the underlying Submit is on a shared ancestor and still
        // canonical), clearing `included_height` would undo a still-valid
        // confirmation.  The term-tx loop above is responsible for clearing
        // `included_height` whenever the term confirmation itself is
        // orphaned; the Publish-orphan path only needs to clear
        // `promoted_height`, which the next loop (`mark_unpromoted_in_mempool`)
        // does.

        // these txs have been confirmed, but NOT migrated
        for tx_id in orphaned_confirmed_publish_txs.iter().copied() {
            debug!("reorging orphaned publish tx: {}", &tx_id);
            // Clear promotion state for txs that were promoted on an orphaned fork.
            // On `LockContention`, `signal_fatal_shutdown` has already been triggered
            // by the contended write — break out of the loop instead of continuing
            // to contend against the winding-down mempool.
            if let Err(e) = self.mark_unpromoted_in_mempool(tx_id).await {
                warn!(
                    ?e,
                    "Mempool contention during reorg unpromote loop; aborting remaining orphan cleanup"
                );
                return Ok(());
            }
        }

        // 5. If a transaction was promoted in both forks, update promoted_height from the canonical fork
        debug!("published in both forks: {:?}", &published_in_both);

        // Extract dual-published transactions
        let mut published_tx_from_blocks = HashMap::new();
        for block in new_fork.iter() {
            for tx in block.transactions().get_ledger_txs(DataLedger::Publish) {
                published_tx_from_blocks.insert(tx.id, tx.clone());
            }
        }

        // Update in-memory mempool state for txs promoted in both forks:
        // ensure they have the ingress proofs from the new canonical fork.
        // DB metadata is already handled by BlockMigrationService (clear old fork + write new fork).
        let publish_tx_block_map = new_fork_tx_block_map
            .get(&DataLedger::Publish)
            .ok_or_else(|| eyre::eyre!("new fork tx block map missing Publish ledger"))?;
        for txid in published_in_both.iter() {
            if let Some(mut tx) = published_tx_from_blocks.remove(txid) {
                let promoted_in_block = publish_tx_block_map.get(txid).ok_or_else(|| {
                    eyre::eyre!("new fork publish_tx_block_map missing tx {}", txid)
                })?;

                let header = promoted_in_block.header();
                let publish_ledger = &header.data_ledgers[DataLedger::Publish];
                let publish_txs = promoted_in_block
                    .transactions()
                    .get_ledger_txs(DataLedger::Publish);
                let tx_headers = publish_txs
                    .iter()
                    .map(|publish_tx| (publish_tx.id, publish_tx.data_root, publish_tx.data_size))
                    .collect::<Vec<_>>();
                let proofs = publish_ledger
                    .proofs
                    .as_ref()
                    .map_or(&[][..], |proofs| proofs.0.as_slice());
                let max_ingress_proofs_per_tx = self
                    .config
                    .consensus
                    .hardforks
                    .max_ingress_proofs_per_tx_at(header.timestamp_secs());
                let tx_proof_count = best_effort_reorg_tx_proof_count(
                    proofs,
                    &tx_headers,
                    *txid,
                    &self.config.data_tree_geometry(),
                    max_ingress_proofs_per_tx,
                );

                // Set promoted_height in metadata (in-memory only)
                tx.metadata_mut().promoted_height = Some(header.height);
                // update entry — propagate LockContention so the lifecycle
                // shutdown signal is observed; signal_fatal_shutdown is
                // already triggered by the wrapper, just stop iterating.
                if let Err(e) = self
                    .mempool_state
                    .try_write(|guard| {
                        guard
                            .valid_submit_ledger_tx
                            .entry(tx.id)
                            .and_modify(|existing| {
                                let merged_metadata = existing.metadata().merge(tx.metadata());
                                *existing = tx;
                                existing.set_metadata(merged_metadata);
                            });
                    })
                    .await
                {
                    warn!(
                        ?e,
                        ?txid,
                        "Reorg dual-publish update aborted: mempool wind-down already in progress"
                    );
                    return Ok(());
                }
                debug!(
                    "Reorged dual-published tx with {} proofs for {}",
                    tx_proof_count, txid
                );
            } else {
                eyre::bail!(
                    "Unable to get dual-published tx {:?} from sealed blocks",
                    txid
                );
            }
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use irys_types::{DataRoot, H256, IngressProof, ingress::IngressProofV2};

    use super::best_effort_reorg_tx_proof_count;

    #[test]
    fn malformed_groups_fall_back_to_the_flat_proof_count() {
        let txid = H256::repeat_byte(3);
        let data_root = DataRoot(H256::repeat_byte(4));
        let proofs = vec![IngressProof::V2(IngressProofV2 {
            signature: Default::default(),
            tx_id: txid,
            data_root: DataRoot(H256::repeat_byte(7)),
            data_size: 10,
            chunk_start: 0,
            chunk_end: 1,
            ingress_root: irys_types::IngressRoot(H256::repeat_byte(5)),
            chain_id: 1,
            anchor: H256::repeat_byte(6),
        })];

        assert_eq!(
            best_effort_reorg_tx_proof_count(
                &proofs,
                &[(txid, data_root, 10)],
                txid,
                &irys_types::data_tree::Geometry::new(1, 1).unwrap(),
                80,
            ),
            proofs.len()
        );
    }

    #[test]
    fn reorg_proof_count_is_tx_specific() {
        let first_txid = H256::repeat_byte(8);
        let second_txid = H256::repeat_byte(9);
        let data_root = DataRoot(H256::repeat_byte(10));
        let proof = |tx_id, chunk_start, chunk_end| {
            IngressProof::V2(IngressProofV2 {
                signature: Default::default(),
                tx_id,
                data_root,
                data_size: 10,
                chunk_start,
                chunk_end,
                ingress_root: irys_types::IngressRoot(H256::repeat_byte(11)),
                chain_id: 1,
                anchor: H256::repeat_byte(12),
            })
        };
        let proofs = vec![
            proof(first_txid, 0, 5),
            proof(first_txid, 5, 10),
            proof(second_txid, 0, 10),
        ];
        let tx_headers = vec![(first_txid, data_root, 10), (second_txid, data_root, 10)];

        assert_eq!(
            best_effort_reorg_tx_proof_count(
                &proofs,
                &tx_headers,
                first_txid,
                &irys_types::data_tree::Geometry::new(1, 1).unwrap(),
                80
            ),
            2
        );
        assert_eq!(
            best_effort_reorg_tx_proof_count(
                &proofs,
                &tx_headers,
                second_txid,
                &irys_types::data_tree::Geometry::new(1, 1).unwrap(),
                80
            ),
            1
        );
    }
}

struct ReorgDataLedgerDiff {
    orphaned_by_ledger: HashMap<DataLedger, Vec<IrysTransactionId>>,
    published_in_both: Vec<IrysTransactionId>,
    new_fork_tx_block_map: HashMap<DataLedger, HashMap<IrysTransactionId, Arc<SealedBlock>>>,
}

fn diff_reorg_system_ledgers(
    old_fork: &[Arc<SealedBlock>],
    new_fork: &[Arc<SealedBlock>],
) -> eyre::Result<HashMap<SystemLedger, Vec<IrysTransactionId>>> {
    let reduce_system_ledgers = |fork: &[Arc<SealedBlock>]| -> eyre::Result<
        HashMap<SystemLedger, HashSet<IrysTransactionId>>,
    > {
        let mut ledger_txs_map = HashMap::<SystemLedger, HashSet<IrysTransactionId>>::new();
        for ledger in SystemLedger::ALL {
            // blocks can not have a system ledger if it's empty, so we pre-populate the HM with all possible ledgers so the diff algo has an easier time
            ledger_txs_map.insert(ledger, HashSet::new());
        }
        for block in fork.iter().rev() {
            for ledger in block.header().system_ledgers.iter() {
                // we shouldn't need to deduplicate txids, but we use a HashSet for efficient set operations & as a dedupe
                ledger_txs_map
                    .entry(ledger.ledger_id.try_into()?)
                    .or_default()
                    .extend(ledger.tx_ids.iter());
            }
        }
        Ok(ledger_txs_map)
    };

    let old_fork_reduction = reduce_system_ledgers(old_fork)?;
    let new_fork_reduction = reduce_system_ledgers(new_fork)?;

    let mut orphaned_system_txs: HashMap<SystemLedger, Vec<IrysTransactionId>> = HashMap::new();
    for ledger in SystemLedger::ALL {
        let new_txs = new_fork_reduction
            .get(&ledger)
            .expect("should be populated");
        let old_txs = old_fork_reduction
            .get(&ledger)
            .expect("should be populated");
        orphaned_system_txs
            .entry(ledger)
            .or_default()
            .extend(old_txs.difference(new_txs));
    }

    Ok(orphaned_system_txs)
}

fn diff_reorg_data_ledgers(
    old_fork: &[Arc<SealedBlock>],
    new_fork: &[Arc<SealedBlock>],
) -> eyre::Result<ReorgDataLedgerDiff> {
    let reduce_data_ledgers = |fork: &[Arc<SealedBlock>]| -> eyre::Result<(
        HashMap<DataLedger, HashSet<IrysTransactionId>>,
        HashMap<DataLedger, HashMap<IrysTransactionId, Arc<SealedBlock>>>,
    )> {
        let mut ledger_txs_map = HashMap::new();
        let mut tx_block_map = HashMap::new();
        for ledger in DataLedger::ALL {
            // blocks can not have a data ledger if it's empty, so we pre-populate the HM with all possible ledgers so the diff algo has an easier time
            ledger_txs_map.insert(ledger, HashSet::new());
            tx_block_map.insert(ledger, HashMap::new());
        }
        for block in fork.iter().rev() {
            for ledger in block.header().data_ledgers.iter() {
                let ledger_id: DataLedger = ledger.ledger_id.try_into()?;
                // we shouldn't need to deduplicate txids, but we use a HashSet for efficient set operations & as a dedupe
                ledger_txs_map
                    .entry(ledger_id)
                    .or_default()
                    .extend(ledger.tx_ids.iter());
                ledger.tx_ids.iter().for_each(|tx_id| {
                    tx_block_map
                        .entry(ledger_id)
                        .or_default()
                        .insert(*tx_id, Arc::clone(block));
                });
            }
        }
        Ok((ledger_txs_map, tx_block_map))
    };

    let (old_fork_reduction, _) = reduce_data_ledgers(old_fork)?;
    let (new_fork_reduction, new_fork_tx_block_map) = reduce_data_ledgers(new_fork)?;

    let mut orphaned_by_ledger: HashMap<DataLedger, Vec<IrysTransactionId>> = HashMap::new();
    for ledger in DataLedger::ALL {
        let new_txs = new_fork_reduction
            .get(&ledger)
            .expect("should be populated");
        let old_txs = old_fork_reduction
            .get(&ledger)
            .expect("should be populated");
        let orphaned_txs = old_txs.difference(new_txs).collect::<Vec<_>>();
        debug!(
            "{:?} Ledger reorg txs, old_fork: {:?}, new_fork: {:?}, orphaned: {:?}",
            &ledger, &old_txs, &new_txs, &orphaned_txs
        );
        orphaned_by_ledger
            .entry(ledger)
            .or_default()
            .extend(orphaned_txs);
    }

    let published_in_both: Vec<IrysTransactionId> = old_fork_reduction
        .get(&DataLedger::Publish)
        .expect("data ledger entry")
        .intersection(
            new_fork_reduction
                .get(&DataLedger::Publish)
                .expect("data ledger entry"),
        )
        .copied()
        .collect();

    Ok(ReorgDataLedgerDiff {
        orphaned_by_ledger,
        published_in_both,
        new_fork_tx_block_map,
    })
}

#[cfg(test)]
mod reorg_diff_tests {
    use super::*;
    use irys_types::{
        BlockTransactions, DataTransactionLedger, H256List, IrysBlockHeader,
        SystemTransactionLedger,
    };

    fn make_block(
        height: u64,
        submit_txs: &[H256],
        publish_txs: &[H256],
        commitment_txs: &[H256],
    ) -> Arc<SealedBlock> {
        let mut header = IrysBlockHeader::new_mock_header();
        header.height = height;
        header.block_hash = H256::from_low_u64_be(height);
        header.data_ledgers = vec![
            DataTransactionLedger {
                ledger_id: DataLedger::Publish.into(),
                tx_ids: H256List(publish_txs.to_vec()),
                ..Default::default()
            },
            DataTransactionLedger {
                ledger_id: DataLedger::Submit.into(),
                tx_ids: H256List(submit_txs.to_vec()),
                ..Default::default()
            },
        ];
        if !commitment_txs.is_empty() {
            header.system_ledgers = vec![SystemTransactionLedger {
                ledger_id: SystemLedger::Commitment.into(),
                tx_ids: H256List(commitment_txs.to_vec()),
            }];
        }
        Arc::new(SealedBlock::new_unchecked(
            Arc::new(header),
            BlockTransactions::default(),
        ))
    }

    #[test]
    fn deep_reorg_diffs_entire_old_and_new_forks_including_tips() {
        // Forks are oldest-first ([LCA+1, ..., tip]) and deeper than typical
        // block_migration_depth (e.g. 6), so slicing `[0..migration_depth]` would
        // drop the tip blocks of both forks.
        let tx_re_included_at_new_tip = H256::repeat_byte(0x01);
        let tx_orphaned_at_old_tip = H256::repeat_byte(0x02);
        let tx_dual_published_at_tips = H256::repeat_byte(0x03);
        let commit_re_included_at_new_tip = H256::repeat_byte(0x11);
        let commit_orphaned_at_old_tip = H256::repeat_byte(0x12);

        let mut old_fork = Vec::new();
        let mut new_fork = Vec::new();
        for offset in 1..=10_u64 {
            let old_submit = match offset {
                1 => vec![tx_re_included_at_new_tip],
                10 => vec![tx_orphaned_at_old_tip],
                _ => vec![],
            };
            let old_publish = if offset == 10 {
                vec![tx_dual_published_at_tips]
            } else {
                vec![]
            };
            let old_commit = match offset {
                1 => vec![commit_re_included_at_new_tip],
                10 => vec![commit_orphaned_at_old_tip],
                _ => vec![],
            };
            old_fork.push(make_block(
                100 + offset,
                &old_submit,
                &old_publish,
                &old_commit,
            ));

            let new_submit = if offset == 10 {
                vec![tx_re_included_at_new_tip]
            } else {
                vec![]
            };
            let new_publish = if offset == 9 {
                vec![tx_dual_published_at_tips]
            } else {
                vec![]
            };
            let new_commit = if offset == 10 {
                vec![commit_re_included_at_new_tip]
            } else {
                vec![]
            };
            new_fork.push(make_block(
                100 + offset,
                &new_submit,
                &new_publish,
                &new_commit,
            ));
        }

        let data_diff = diff_reorg_data_ledgers(&old_fork, &new_fork).unwrap();
        let orphaned_submit: HashSet<H256> = data_diff.orphaned_by_ledger[&DataLedger::Submit]
            .iter()
            .copied()
            .collect();
        assert!(
            orphaned_submit.contains(&tx_orphaned_at_old_tip),
            "submit tx at old fork tip must be marked orphaned"
        );
        assert!(
            !orphaned_submit.contains(&tx_re_included_at_new_tip),
            "submit tx re-included at new fork tip must not be marked orphaned"
        );
        assert_eq!(data_diff.published_in_both, vec![tx_dual_published_at_tips]);
        assert_eq!(
            data_diff.new_fork_tx_block_map[&DataLedger::Publish][&tx_dual_published_at_tips]
                .header()
                .height,
            109
        );

        let sys_diff = diff_reorg_system_ledgers(&old_fork, &new_fork).unwrap();
        let orphaned_commits: HashSet<H256> = sys_diff[&SystemLedger::Commitment]
            .iter()
            .copied()
            .collect();
        assert!(
            orphaned_commits.contains(&commit_orphaned_at_old_tip),
            "commitment tx at old fork tip must be marked orphaned"
        );
        assert!(
            !orphaned_commits.contains(&commit_re_included_at_new_tip),
            "commitment tx re-included at new fork tip must not be marked orphaned"
        );
    }
}
