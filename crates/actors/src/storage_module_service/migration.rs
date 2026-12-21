//! Index-only chunk migration for migrated blocks and index-heal backfills.
//!
//! Commits each ledger tx's `tx_path` / `data_root` mappings into overlapping
//! storage module indexes in block order, then WAL-syncs every touched module
//! before notifying `CacheService`. Never reads or writes chunk bodies —
//! `DataSyncService` is the sole `Entropy -> Data` writer.

use crate::{DataSyncServiceMessage, cache_service::CacheServiceAction, services::ServiceSenders};
use irys_database::{
    DatabaseProvider, block_header_by_hash, db::IrysDatabaseExt as _, db_cache::CachedChunk,
    tx_header_by_txid,
};
use irys_domain::{
    BlockIndex, StorageModule, StorageModulesReadGuard, get_overlapped_storage_modules,
};
use irys_types::{
    Base64, BlockHash, Config, DataLedger, DataRoot, DataTransactionHeader, DataTransactionLedger,
    H256, IrysBlockHeader, LedgerChunkOffset, LedgerChunkRange, SendTraced as _, TxChunkOffset,
    TxRootProof, UnpackedChunk,
    data_tree::{Geometry, data_commitment, verify_data_chunk},
};
use nodit::interval::ie;
use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};
use tracing::{error, instrument};

/// Observes the moment a block's index registrations are durable.
/// Called on the thread that performed the sync.
#[cfg(test)]
#[derive(Clone)]
pub(super) struct IndexDurableHook(Arc<dyn Fn() + Send + Sync>);

#[cfg(test)]
impl IndexDurableHook {
    pub(super) fn new(hook: impl Fn() + Send + Sync + 'static) -> Self {
        Self(Arc::new(hook))
    }

    fn call(&self) {
        (self.0)();
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(crate) enum MigrationError {
    /// Failed to write chunk index data to submodule database
    #[error("Failed to write chunk index data to submodule database")]
    ChunkIndexWrite,
    /// Block header or tx missing from DB (legacy import / corruption / mixed restore).
    /// Callers should soft-skip the block rather than panic the service.
    #[error("Missing block or tx data for migration: {0}")]
    MissingData(String),
    /// Catch-all variant for other errors.
    #[error("Chunk migration error: {0}")]
    Other(String),
}

/// Loads `block_hash` and its ledger transaction headers from `db`, then runs
/// the index-only migration path. Used by index heal to backfill missing
/// storage-module indexes without touching chunk bodies.
pub(super) async fn index_block_by_hash(
    block_hash: BlockHash,
    block_index: &BlockIndex,
    storage_modules_guard: &StorageModulesReadGuard,
    db: &DatabaseProvider,
    service_senders: &ServiceSenders,
    config: &Config,
) -> Result<(), MigrationError> {
    // Soft-fail on missing/corrupt data so startup heal cannot panic-loop the node.
    let block_header = db
        .view_eyre(|tx| block_header_by_hash(tx, &block_hash, false))
        .map_err(|e| MigrationError::Other(format!("db query for block {block_hash} failed: {e}")))?
        .ok_or_else(|| {
            MigrationError::MissingData(format!("block header not found for {block_hash}"))
        })?;

    let data_ledger_txids = block_header.get_data_ledger_tx_ids().map_err(|e| {
        MigrationError::Other(format!("invalid data ledgers in block {block_hash}: {e}"))
    })?;

    let mut block_tx_map: HashMap<DataLedger, Vec<DataTransactionHeader>> = HashMap::new();
    for (ledger, tx_ids) in data_ledger_txids {
        let mut txs = Vec::new();
        for txid in tx_ids {
            let tx = db
                .view_eyre(|tx| tx_header_by_txid(tx, &txid))
                .map_err(|e| MigrationError::Other(format!("db query for tx {txid} failed: {e}")))?
                .ok_or_else(|| {
                    MigrationError::MissingData(format!(
                        "tx {txid} not found for block {block_hash}"
                    ))
                })?;
            txs.push(tx);
        }
        block_tx_map.insert(ledger, txs);
    }

    on_block_migrated(
        Arc::new(block_header),
        Arc::new(block_tx_map),
        block_index,
        storage_modules_guard,
        service_senders,
        config,
        #[cfg(test)]
        None,
    )
    .await
}

/// Index a migrated block's ledger transactions into overlapping storage
/// modules, WAL-sync all touched modules on the blocking pool, and notify
/// `CacheService`.
#[instrument(skip_all, fields(
    height = %block_header.height,
    hash = %block_header.block_hash
))]
pub(super) async fn on_block_migrated(
    block_header: Arc<IrysBlockHeader>,
    all_txs: Arc<HashMap<DataLedger, Vec<DataTransactionHeader>>>,
    block_index: &BlockIndex,
    storage_modules_guard: &StorageModulesReadGuard,
    service_senders: &ServiceSenders,
    config: &Config,
    #[cfg(test)] index_durable_hook: Option<IndexDurableHook>,
) -> Result<(), MigrationError> {
    let block = block_header;
    let block_height = block.height;

    // Guard against stale BlockMigrated messages from orphaned forks.
    // After a deep reorg, recover_from_network_partition truncates the block index,
    // but previously-enqueued chunk migration messages may still arrive. Skip them
    // if the block is no longer in the canonical index.
    match block_index.get_item(block_height) {
        Some(item) if item.block_hash == block.block_hash => {}
        _ => {
            tracing::warn!(
                block_height,
                block_hash = %block.block_hash,
                "skipping chunk migration for block no longer in block index (likely orphaned by reorg)"
            );
            return Ok(());
        }
    }

    // Follow `block.data_ledgers` order. HashMap iteration would make the
    // crash-recovery intermediate state depend on hash order. Final
    // storage does not: each ledger writes its own modules.
    let mut touched = Vec::new();
    for ledger_entry in block.data_ledgers.iter() {
        let Ok(ledger) = DataLedger::try_from(ledger_entry.ledger_id) else {
            tracing::warn!(
                ledger_id = ledger_entry.ledger_id,
                "Skipping unknown DataLedger id during chunk migration"
            );
            continue;
        };
        let Some(txs) = all_txs.get(&ledger) else {
            continue;
        };
        process_ledger_transactions(
            &block,
            ledger,
            txs,
            block_index,
            config,
            storage_modules_guard,
            &mut touched,
        )?;
    }

    // Collect deduplicated touched module IDs before moving `touched` into the
    // blocking WAL-sync task so we can wake DataSyncService once indexes are durable.
    let mut touched_ids = Vec::new();
    {
        let mut seen = HashSet::new();
        for module in &touched {
            if seen.insert(module.id) {
                touched_ids.push(module.id);
            }
        }
    }

    // One SyncWAL per submodule this block wrote. Per-tx registrations
    // stay unsynced. `IndexesMigrated` and `OnBlockMigrated` below treat the
    // rows as durable, so a failed sync must not publish them.
    // RocksDB's WAL flush blocks. Run it on the blocking pool so this
    // worker can run other tasks, and publish only after it returns.
    // The flush runs on another thread, so re-enter the span there.
    let sync_span = tracing::Span::current();
    let synced = tokio::task::spawn_blocking(move || {
        let _entered = sync_span.entered();
        let result = sync_block_indexes(&touched);
        #[cfg(test)]
        if result.is_ok()
            && let Some(hook) = &index_durable_hook
        {
            hook.call();
        }
        result
    })
    .await;
    match synced {
        Ok(result) => result?,
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        Err(err) => {
            return Err(MigrationError::Other(format!(
                "index sync task ended: {err}"
            )));
        }
    }

    // Wake DataSyncService now that the new index rows are durable so locally
    // cached or Submit-held bodies drain immediately without waiting for the
    // next periodic tick or stale pre-migration miss backoffs.
    if !touched_ids.is_empty()
        && let Err(e) =
            service_senders
                .data_sync
                .send_traced(DataSyncServiceMessage::IndexesMigrated {
                    storage_module_ids: touched_ids,
                })
    {
        tracing::warn!(
            block.height = ?block_height,
            "Failed to send IndexesMigrated message to data sync service: {}",
            e
        );
    }

    // forward the finalization message to the cache service for cleanup
    if let Err(e) = service_senders
        .chunk_cache
        .send_traced(CacheServiceAction::OnBlockMigrated(block_height, None))
    {
        tracing::warn!(
            block.height = ?block_height,
            "Failed to send block migrated message to cache service: {}",
            e
        );
    }

    Ok(())
}

/// One synced WAL write per dirty submodule of each storage module this
/// block indexed. A module touched by several txs is synced once.
///
/// `sync_group` is a no-op on a clean submodule. A failure returns
/// [`MigrationError::ChunkIndexWrite`].
fn sync_block_indexes(touched: &[Arc<StorageModule>]) -> Result<(), MigrationError> {
    let mut seen = HashSet::new();
    for module in touched {
        if !seen.insert(module.id) {
            continue;
        }
        if let Err(err) = module.sync_index_registrations() {
            error!(
                storage_module.id = module.id,
                %err,
                "failed to sync block index registrations"
            );
            return Err(MigrationError::ChunkIndexWrite);
        }
    }
    Ok(())
}

/// Indexes one ledger's transactions for a migrated block. **Index only**: the
/// `tx_path` / `data_root` mappings commit here, in block order. Nothing in
/// this path reads or writes chunk data, so one huge tx can never delay the
/// next block's indexes; `DataSyncService` writes chunk bodies independently.
#[tracing::instrument(level = "trace", skip_all, err)]
pub(crate) fn process_ledger_transactions(
    block: &Arc<IrysBlockHeader>,
    ledger: DataLedger,
    txs: &[DataTransactionHeader],
    block_index: &BlockIndex,
    config: &Config,
    storage_modules_guard: &StorageModulesReadGuard,
    touched: &mut Vec<Arc<StorageModule>>,
) -> Result<(), MigrationError> {
    let path_pairs =
        get_tx_path_pairs(block, ledger, txs, config.consensus.chunk_size).map_err(|e| {
            MigrationError::Other(format!("tx path merklization failed for {ledger:?}: {e}"))
        })?;
    let mut prev_chunk_offset = ledger_start_offset(block, ledger, block_index)?;

    for (tx_index, ((_txid, tx_path), tx)) in path_pairs.into_iter().enumerate() {
        let tx_index = u32::try_from(tx_index)
            .map_err(|_| MigrationError::Other(format!("tx index {tx_index} does not fit u32")))?;
        let num_chunks_in_tx: u32 = tx
            .data_size
            .div_ceil(config.consensus.chunk_size)
            .try_into()
            .map_err(|_| {
                MigrationError::Other(format!(
                    "tx {} data_size {} exceeds u32 chunk count",
                    tx.id, tx.data_size
                ))
            })?;

        let tx_chunk_range = LedgerChunkRange(ie(
            prev_chunk_offset,
            prev_chunk_offset + num_chunks_in_tx as u64,
        ));

        // Recovery holds the exclusive gate from its first clear through the
        // block-index truncate. Take the shared gates before the re-check so
        // the truncate cannot land between the check and this commit.
        let mut modules: Vec<Arc<StorageModule>> =
            storage_modules_guard.read().iter().cloned().collect();
        modules.sort_by_key(|module| module.id);
        let _index_recovery: Vec<_> = modules
            .iter()
            .map(|module| module.lock_index_recovery_shared())
            .collect();
        // The test pause is after the lock returns and before the hash read.
        // A wait that ends while this flag is clear has not reached the gate.
        #[cfg(test)]
        recovery_lock_pause::pause_after_shared_lock();
        let still_canonical = matches!(
            block_index.get_item(block.height),
            Some(item) if item.block_hash == block.block_hash
        );
        if !still_canonical {
            tracing::warn!(
                block_height = block.height,
                block_hash = %block.block_hash,
                "skipping chunk migration for block no longer in block index (likely orphaned by reorg)"
            );
            return Ok(());
        }

        update_storage_module_indexes(
            tx,
            &tx_path.proof,
            tx_chunk_range,
            ledger,
            storage_modules_guard,
            block.height,
            tx_index,
            touched,
        )?;

        prev_chunk_offset += num_chunks_in_tx as u64;
    }

    Ok(())
}

/// Ledger offset where `block` starts appending to `ledger`.
///
/// Height 0 starts at 0. The previous block's `total_chunks` is the next
/// 0-indexed offset. The previous block may legitimately lack this ledger
/// entirely — e.g. a Cascade term ledger (OneYear/ThirtyDay) whose first
/// block sits right after the prior block's epoch predates activation.
/// Treat a missing entry as zero chunks (the ledger started at this block)
/// instead of indexing into it, which would panic.
///
/// A missing previous block index item is an error, not offset 0: `get_item`
/// is `None` both for a missing row and for a failed view, and either would
/// place this block's txs at the start of the ledger.
#[tracing::instrument(level = "trace", skip_all, fields(block.height = block.height, ledger = ?ledger))]
fn ledger_start_offset(
    block: &IrysBlockHeader,
    ledger: DataLedger,
    block_index: &BlockIndex,
) -> Result<LedgerChunkOffset, MigrationError> {
    if block.height == 0 {
        return Ok(LedgerChunkOffset::from(0));
    }
    let Some(prev) = block_index.get_item(block.height - 1) else {
        return Err(MigrationError::Other(format!(
            "block index item at height {} could not be read; not indexing {ledger:?} at offset 0",
            block.height - 1
        )));
    };
    let start_chunk_offset = prev
        .ledgers
        .iter()
        .find(|item| item.ledger == ledger)
        .map_or(0, |item| item.total_chunks);
    Ok(LedgerChunkOffset::from(start_chunk_offset))
}

#[instrument(skip_all, err, fields(block.hash = %block.block_hash, block.height = %block.height))]
fn get_tx_path_pairs<'a>(
    block: &'a IrysBlockHeader,
    ledger: DataLedger,
    txs: &'a [DataTransactionHeader],
    chunk_size: u64,
) -> eyre::Result<Vec<((H256, TxRootProof), &'a DataTransactionHeader)>> {
    let (tx_root, proofs) =
        DataTransactionLedger::merklize_tx_root(ledger.get_id(), txs, chunk_size)?;

    let block_tx_root = block.data_ledgers[ledger].tx_root;
    if tx_root != block_tx_root {
        return Err(eyre::eyre!(
            "Invalid tx_root for {:?} ledger - expected {} got {} ",
            &ledger,
            &tx_root,
            &block_tx_root
        ));
    }

    Ok(proofs
        .into_iter()
        .zip(txs.iter())
        .map(|(proof, tx)| ((tx.id, proof), tx))
        .collect())
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal helper mirrors StorageModule::index_transaction_data_in parameters"
)]
#[tracing::instrument(level = "trace", skip_all, err)]
fn update_storage_module_indexes(
    data_tx: &DataTransactionHeader,
    tx_path_proof: &[u8],
    tx_chunk_range: LedgerChunkRange,
    ledger: DataLedger,
    storage_modules_guard: &StorageModulesReadGuard,
    block_height: u64,
    tx_index: u32,
    touched: &mut Vec<Arc<StorageModule>>,
) -> Result<(), MigrationError> {
    let overlapped_modules =
        get_overlapped_storage_modules(storage_modules_guard, ledger, &tx_chunk_range);

    for storage_module in overlapped_modules {
        storage_module
            .index_transaction_data_in(
                data_tx,
                &tx_path_proof.to_vec(),
                tx_chunk_range,
                block_height,
                ledger,
                Some(tx_index),
            )
            .map_err(|e| {
                error!(
                    "Failed to add tx path + data_root + start_offset to index: {}",
                    e
                );
                MigrationError::ChunkIndexWrite
            })?;
        touched.push(storage_module);
    }
    Ok(())
}

pub(crate) fn validate_chunk_for_migration(
    cached: CachedChunk,
    data_root: DataRoot,
    data_size: u64,
    chunk_offset: TxChunkOffset,
    geometry: &Geometry,
) -> Result<UnpackedChunk, MigrationError> {
    let bytes = cached.chunk.ok_or_else(|| {
        MigrationError::Other(format!(
            "cached chunk body missing for {} offset {}",
            data_root, chunk_offset
        ))
    })?;
    validate_chunk_parts_for_migration(
        cached.data_path,
        bytes,
        data_root,
        data_size,
        chunk_offset,
        geometry,
    )
}

pub(crate) fn validate_chunk_parts_for_migration(
    data_path: Base64,
    bytes: Base64,
    data_root: DataRoot,
    data_size: u64,
    chunk_offset: TxChunkOffset,
    geometry: &Geometry,
) -> Result<UnpackedChunk, MigrationError> {
    verify_data_chunk(
        geometry,
        data_commitment(geometry, data_root, data_size),
        data_size,
        chunk_offset,
        &bytes.0,
        &data_path.0,
    )
    .map_err(|error| {
        MigrationError::Other(format!(
            "chunk failed revalidation for {} offset {}: {error}",
            data_root, chunk_offset
        ))
    })?;
    Ok(UnpackedChunk {
        data_root,
        data_size,
        data_path,
        bytes,
        tx_offset: chunk_offset,
    })
}

/// Test gate between the shared recovery lock and the block-hash read.
///
/// Inert unless the indexer thread installs a guard. The flag is set only
/// after `lock_index_recovery_shared` returns on that thread. Another
/// thread's index path does not see the guard, so it does not sleep here
/// and does not set the flag.
#[cfg(test)]
mod recovery_lock_pause {
    use std::cell::RefCell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    struct State {
        reached: AtomicBool,
        release: AtomicBool,
    }

    thread_local! {
        static ACTIVE: RefCell<Option<Arc<State>>> = const { RefCell::new(None) };
    }

    pub(super) struct Guard(Arc<State>);

    impl Guard {
        pub(super) fn arm() -> Self {
            Self(Arc::new(State {
                reached: AtomicBool::new(false),
                release: AtomicBool::new(false),
            }))
        }

        /// Install this gate on the current thread. The indexer thread calls
        /// this before it indexes. Other threads keep an empty slot.
        pub(super) fn enter_on_this_thread(&self) {
            ACTIVE.with(|slot| *slot.borrow_mut() = Some(Arc::clone(&self.0)));
        }

        /// `true` once this gate's indexer holds the shared lock and has not read the hash.
        pub(super) fn wait_until_reached(&self, bound: Duration) -> bool {
            let deadline = Instant::now() + bound;
            while Instant::now() < deadline {
                if self.0.reached.load(Ordering::SeqCst) {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            self.0.reached.load(Ordering::SeqCst)
        }

        pub(super) fn release(&self) {
            self.0.release.store(true, Ordering::SeqCst);
        }
    }

    impl Drop for Guard {
        fn drop(&mut self) {
            self.release();
            ACTIVE.with(|slot| {
                let mut active = slot.borrow_mut();
                if active
                    .as_ref()
                    .is_some_and(|state| Arc::ptr_eq(state, &self.0))
                {
                    *active = None;
                }
            });
        }
    }

    pub(super) fn pause_after_shared_lock() {
        let Some(state) = ACTIVE.with(|slot| slot.borrow().clone()) else {
            return;
        };
        state.reached.store(true, Ordering::SeqCst);
        while !state.release.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_database::{
        DatabaseProviderTestExt as _, cache_chunk, cache_data_root,
        db::DatabaseProviderCacheExt as _, insert_block_header, insert_tx_header,
    };
    use irys_domain::{ChunkType, StorageModuleInfo};
    use irys_testing_utils::TempDirBuilder;
    use irys_types::{
        BlockIndexItem, ConsensusConfig, DataTransaction, H256List, IrysAddress, LedgerIndexItem,
        NodeConfig, PartitionChunkOffset, irys::IrysSigner, partition::PartitionAssignment,
        partition_chunk_offset_ie,
    };
    use std::{
        sync::{
            Mutex, RwLock,
            atomic::{AtomicBool, Ordering},
        },
        time::Duration,
    };

    struct Fixture {
        _tmp: irys_testing_utils::utils::tempfile::TempDir,
        config: Config,
        sm: Arc<StorageModule>,
        guard: StorageModulesReadGuard,
        db: DatabaseProvider,
        block_index: BlockIndex,
        block: Arc<IrysBlockHeader>,
        tx: DataTransaction,
    }

    fn fixture(num_chunks: u64) -> eyre::Result<Fixture> {
        let tmp = TempDirBuilder::new().with_tracing().build();
        let chunk_size = 32_u64;
        let partition_chunks = 20_u64;
        let mut node_config = NodeConfig {
            consensus: irys_types::ConsensusOptions::Custom(ConsensusConfig {
                chunk_size,
                num_chunks_in_partition: partition_chunks,
                num_chunks_in_recall_range: 2,
                num_partitions_per_slot: irys_types::ReplicaCount::new(1),
                entropy_packing_iterations: 1,
                chain_id: 1,
                ..ConsensusConfig::testing()
            }),
            base_directory: tmp.path().to_path_buf(),
            ..NodeConfig::testing()
        };
        // The ordering test must observe the block sync, not the backstop.
        node_config.storage.index_wal_backstop_ms = 60_000;
        let config = Config::new_with_random_peer_id(node_config);

        let sm = Arc::new(StorageModule::new(
            &StorageModuleInfo {
                id: 0,
                partition_assignment: Some(PartitionAssignment {
                    ledger_id: Some(DataLedger::Submit.into()),
                    slot_index: Some(0),
                    miner_address: IrysAddress::from([0xAA; 20]),
                    partition_hash: H256::random(),
                    packing: irys_types::partition_packing::PartitionPacking::legacy(
                        &config.consensus,
                    ),
                }),
                submodules: vec![(
                    partition_chunk_offset_ie!(0, partition_chunks as u32),
                    "hdd0".into(),
                )],
            },
            &config,
        )?);
        let guard = StorageModulesReadGuard::new(Arc::new(RwLock::new(vec![sm.clone()])));

        let db = DatabaseProvider::for_testing(
            &(tmp.path().join("irys_db")),
            &(tmp.path().join("irys_db")).join("cache"),
        )?;
        let block_index = BlockIndex::new_for_testing(db.clone());

        let data = vec![7_u8; (chunk_size * num_chunks) as usize];
        let signer = IrysSigner::random_signer(&config.consensus);
        let tx = signer.sign_transaction(signer.create_transaction(data, H256::zero())?)?;
        let (tx_root, _) = DataTransactionLedger::merklize_tx_root(
            DataLedger::Submit.get_id(),
            std::slice::from_ref(&tx.header),
            chunk_size,
        )?;

        let mut block = IrysBlockHeader::new_mock_header();
        block.height = 0;
        {
            let submit = &mut block.data_ledgers[DataLedger::Submit];
            submit.tx_root = tx_root;
            submit.total_chunks = num_chunks;
            submit.tx_ids = H256List(vec![tx.header.id]);
        }

        Ok(Fixture {
            _tmp: tmp,
            config,
            sm,
            guard,
            db,
            block_index,
            block: Arc::new(block),
            tx,
        })
    }

    impl Fixture {
        fn index(&self) -> Result<(), MigrationError> {
            self.ensure_block_indexed()
                .map_err(|err| MigrationError::Other(err.to_string()))?;
            index_fixture_block(self)
        }

        fn ensure_block_indexed(&self) -> eyre::Result<()> {
            if self
                .block_index
                .get_item(self.block.height)
                .is_some_and(|item| item.block_hash == self.block.block_hash)
            {
                return Ok(());
            }
            let submit = &self.block.data_ledgers[DataLedger::Submit];
            self.block_index.push_item(
                &BlockIndexItem {
                    block_hash: self.block.block_hash,
                    num_ledgers: 1,
                    ledgers: vec![LedgerIndexItem {
                        total_chunks: submit.total_chunks,
                        tx_root: submit.tx_root,
                        ledger: DataLedger::Submit,
                    }],
                },
                self.block.height,
            )
        }

        fn seed_cache(&self) -> eyre::Result<()> {
            self.db.update_cache_eyre(|wtx| {
                cache_data_root(
                    wtx,
                    &self.tx.header,
                    None,
                    &self.config.data_tree_geometry(),
                )?;
                for chunk in self.tx.data_chunks()? {
                    cache_chunk(wtx, &chunk, &self.config.data_tree_geometry())?;
                }
                Ok(())
            })
        }

        fn chunk_type(&self, offset: u32) -> Option<ChunkType> {
            self.sm.get_chunk_type(&PartitionChunkOffset::from(offset))
        }

        fn persist_block(&self) -> eyre::Result<()> {
            self.db.update_eyre(|tx| {
                insert_block_header(tx, &self.block)?;
                insert_tx_header(tx, &self.tx.header)?;
                Ok(())
            })?;
            let submit = &self.block.data_ledgers[DataLedger::Submit];
            self.block_index.push_item(
                &BlockIndexItem {
                    block_hash: self.block.block_hash,
                    num_ledgers: 1,
                    ledgers: vec![LedgerIndexItem {
                        total_chunks: submit.total_chunks,
                        tx_root: submit.tx_root,
                        ledger: DataLedger::Submit,
                    }],
                },
                self.block.height,
            )
        }

        fn submit_txs(&self) -> Arc<HashMap<DataLedger, Vec<DataTransactionHeader>>> {
            let mut txs = HashMap::new();
            txs.insert(DataLedger::Submit, vec![self.tx.header.clone()]);
            Arc::new(txs)
        }

        fn placement_at(&self, tx_offset: u32) -> eyre::Result<Option<Vec<PartitionChunkOffset>>> {
            self.sm.partition_offsets_for_commitment_chunk(
                self.tx
                    .header
                    .data_commitment(&self.config.data_tree_geometry()),
                TxChunkOffset::from(tx_offset),
            )
        }
    }

    fn index_fixture_block(f: &Fixture) -> Result<(), MigrationError> {
        let mut touched = Vec::new();
        process_ledger_transactions(
            &f.block,
            DataLedger::Submit,
            std::slice::from_ref(&f.tx.header),
            &f.block_index,
            &f.config,
            &f.guard,
            &mut touched,
        )
    }

    fn set_block_height(f: &mut Fixture, height: u64) {
        let mut block = (*f.block).clone();
        block.height = height;
        f.block = Arc::new(block);
    }

    fn wait_for_recovery_lock(
        pause: &super::recovery_lock_pause::Guard,
        module: &Arc<StorageModule>,
    ) {
        assert!(
            pause.wait_until_reached(Duration::from_secs(5)),
            "indexing must take the recovery lock before it reads the block hash"
        );
        let lock_is_held = module.try_lock_index_recovery_exclusive().is_none();
        assert!(
            lock_is_held,
            "indexing must hold the shared recovery lock before it reads the block hash"
        );
    }

    /// Index heal runs the same index-only path: indexes appear, no chunk data
    /// moves — so a heal pass can never create a body-write stall.
    #[tokio::test]
    async fn heal_reindex_is_index_only() -> eyre::Result<()> {
        let f = fixture(3)?;
        f.seed_cache()?;
        f.persist_block()?;
        let (service_senders, _receivers) = ServiceSenders::new();

        index_block_by_hash(
            f.block.block_hash,
            &f.block_index,
            &f.guard,
            &f.db,
            &service_senders,
            &f.config,
        )
        .await?;

        assert!(!f.sm.has_pending_writes());
        assert_ne!(f.chunk_type(0), Some(ChunkType::Data));
        assert!(f.placement_at(0)?.is_some());
        Ok(())
    }

    #[test]
    fn migration_proofs_are_bound_to_the_including_ledger() -> eyre::Result<()> {
        let f = fixture(1)?;
        let txs = std::slice::from_ref(&f.tx.header);
        let chunk_size = f.config.consensus.chunk_size;
        let mut block = (*f.block).clone();
        block.data_ledgers[DataLedger::Publish].tx_root =
            block.data_ledgers[DataLedger::Submit].tx_root;
        assert!(get_tx_path_pairs(&block, DataLedger::Publish, txs, chunk_size).is_err());

        block.data_ledgers[DataLedger::Publish].tx_root =
            DataTransactionLedger::compute_tx_root(DataLedger::Publish.get_id(), txs, chunk_size)?;
        let pairs = get_tx_path_pairs(&block, DataLedger::Publish, txs, chunk_size)?;
        assert_eq!(pairs.len(), 1);
        assert_eq!(pairs[0].1.id, f.tx.header.id);
        Ok(())
    }

    /// The ordered path commits the index and touches no chunk data — even
    /// when the bodies are sitting in the cache.
    #[test]
    fn index_path_writes_index_but_no_bodies() -> eyre::Result<()> {
        let f = fixture(3)?;
        f.seed_cache()?;
        f.index()?;

        assert!(!f.sm.has_pending_writes());
        assert_ne!(f.chunk_type(0), Some(ChunkType::Data));
        assert_eq!(
            f.placement_at(2)?,
            Some(vec![PartitionChunkOffset::from(2)])
        );
        Ok(())
    }

    /// The block at this height is in the index. The previous height is not.
    /// Indexing must fail and leave the module empty. Offset 0 is only correct
    /// when the previous item is present and has no entry for this ledger.
    #[test]
    fn missing_previous_block_index_item_indexes_nothing() -> eyre::Result<()> {
        let mut f = fixture(1)?;
        set_block_height(&mut f, 1);
        f.ensure_block_indexed()?;
        assert!(
            f.block_index.get_item(0).is_none(),
            "the previous height must be absent for this case"
        );

        let result = index_fixture_block(&f);
        assert!(
            matches!(result, Err(MigrationError::Other(_))),
            "a missing previous block index item must not become ledger offset 0; got {result:?}"
        );
        assert!(
            f.placement_at(0)?.is_none(),
            "a failed previous-item read must not write a tx path at offset 0"
        );
        Ok(())
    }

    /// A present previous item that has no Submit entry means this ledger
    /// starts here. The tx is indexed at offset 0.
    #[test]
    fn previous_item_without_this_ledger_indexes_at_zero() -> eyre::Result<()> {
        let mut f = fixture(1)?;
        set_block_height(&mut f, 1);
        f.block_index.push_item(
            &BlockIndexItem {
                block_hash: H256::random(),
                num_ledgers: 1,
                ledgers: vec![LedgerIndexItem {
                    total_chunks: 9,
                    tx_root: H256::zero(),
                    ledger: DataLedger::Publish,
                }],
            },
            0,
        )?;
        f.ensure_block_indexed()?;

        index_fixture_block(&f)?;

        assert_eq!(
            f.placement_at(0)?,
            Some(vec![PartitionChunkOffset::from(0)])
        );
        Ok(())
    }

    /// The previous item's chunk count for this ledger is this block's start.
    /// A 1-chunk tx after 4 existing chunks lands at partition offset 4.
    #[test]
    fn previous_ledger_total_is_the_start_offset() -> eyre::Result<()> {
        let mut f = fixture(1)?;
        set_block_height(&mut f, 1);
        let submit = &f.block.data_ledgers[DataLedger::Submit];
        f.block_index.push_item(
            &BlockIndexItem {
                block_hash: H256::random(),
                num_ledgers: 1,
                ledgers: vec![LedgerIndexItem {
                    total_chunks: 4,
                    tx_root: submit.tx_root,
                    ledger: DataLedger::Submit,
                }],
            },
            0,
        )?;
        f.ensure_block_indexed()?;

        index_fixture_block(&f)?;

        assert_eq!(
            f.placement_at(0)?,
            Some(vec![PartitionChunkOffset::from(4)])
        );
        Ok(())
    }

    /// A thread that did not install this gate must not sleep in it, and must
    /// not make `wait_until_reached` succeed.
    #[test]
    fn recovery_pause_ignores_another_thread() {
        let pause = super::recovery_lock_pause::Guard::arm();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let start = std::time::Instant::now();
            super::recovery_lock_pause::pause_after_shared_lock();
            let _ = tx.send(start.elapsed());
        });
        let elapsed = rx.recv_timeout(Duration::from_secs(2)).unwrap_or_else(|_| {
            panic!("another thread slept in this test's recovery pause");
        });
        assert!(
            elapsed < Duration::from_millis(200),
            "another thread slept in this test's recovery pause for {elapsed:?}"
        );
        assert!(
            !pause.wait_until_reached(Duration::from_millis(50)),
            "another thread must not satisfy this test's recovery pause"
        );
    }

    /// Recovery's pause sits after the shared lock and before the hash read.
    /// Replacing the hash there must keep the registration from committing.
    #[test]
    fn registration_started_under_recovery_does_not_commit_a_replaced_block() -> eyre::Result<()> {
        let f = fixture(3)?;
        f.persist_block()?;
        let pause = super::recovery_lock_pause::Guard::arm();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                pause.enter_on_this_thread();
                let _ = done_tx.send(index_fixture_block(&f));
            });
            wait_for_recovery_lock(&pause, &f.sm);
            let submit = &f.block.data_ledgers[DataLedger::Submit];
            f.block_index.push_item(
                &BlockIndexItem {
                    block_hash: H256::repeat_byte(9),
                    num_ledgers: 1,
                    ledgers: vec![LedgerIndexItem {
                        total_chunks: submit.total_chunks,
                        tx_root: submit.tx_root,
                        ledger: DataLedger::Submit,
                    }],
                },
                f.block.height,
            )?;
            pause.release();
            let result = done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("index finishes after the recovery pause releases");
            result?;
            assert!(
                f.placement_at(0)?.is_none(),
                "a block replaced before the hash read must not commit"
            );
            Ok(())
        })
    }

    /// The same pause still lets the registration commit when the hash is
    /// unchanged before the read.
    #[test]
    fn registration_after_recovery_commits_when_the_block_remains() -> eyre::Result<()> {
        let f = fixture(3)?;
        f.persist_block()?;
        let pause = super::recovery_lock_pause::Guard::arm();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                pause.enter_on_this_thread();
                let _ = done_tx.send(index_fixture_block(&f));
            });
            wait_for_recovery_lock(&pause, &f.sm);
            pause.release();
            let result = done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("index finishes after the recovery pause releases");
            result?;
            assert_eq!(
                f.placement_at(0)?,
                Some(vec![PartitionChunkOffset::from(0)])
            );
            Ok(())
        })
    }

    /// The block is not in the index. Indexing writes nothing.
    #[test]
    fn registration_skips_a_block_already_absent_from_the_index() -> eyre::Result<()> {
        let f = fixture(3)?;
        index_fixture_block(&f)?;
        assert!(
            f.placement_at(0)?.is_none(),
            "a block that is not at this height must not commit"
        );
        Ok(())
    }

    /// Registrations in one block stay unsynced until one WAL sync.
    /// `OnBlockMigrated` runs only after that sync.
    #[tokio::test(flavor = "current_thread")]
    async fn block_index_sync_precedes_migration_side_effects() -> eyre::Result<()> {
        let f = fixture(1)?;
        f.persist_block()?;
        let db = {
            let (_, sub) =
                f.sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
            sub.db.clone()
        };
        let syncs_before = db.wal_sync_count();
        let backstop_before = db.wal_backstop_sync_count();
        f.sm.index_transaction_data(
            &f.tx.header,
            &vec![1, 2, 3],
            LedgerChunkRange(ie(LedgerChunkOffset::from(0), LedgerChunkOffset::from(1))),
            f.block.height,
            DataLedger::Submit,
        )?;
        assert_eq!(
            db.wal_sync_count(),
            syncs_before,
            "a registration inside the block does not sync"
        );
        assert!(db.published_generation() > db.durable_generation());

        let (service_senders, receivers) = ServiceSenders::new();
        let cache_rx = Arc::new(Mutex::new(receivers.chunk_cache));
        let data_sync_rx = Arc::new(Mutex::new(receivers.data_sync));
        let hook_cache = Arc::clone(&cache_rx);
        let hook_data_sync = Arc::clone(&data_sync_rx);
        let hook_db = db.clone();
        let saw = Arc::new(AtomicBool::new(false));
        let hook_saw = Arc::clone(&saw);
        // The hook runs on the thread that just synced the WAL.
        let worker_thread = std::thread::current().id();
        let hook = IndexDurableHook::new(move || {
            assert_ne!(
                std::thread::current().id(),
                worker_thread,
                "index WAL sync ran on the async worker"
            );
            assert!(hook_db.wal_sync_count() > syncs_before);
            assert!(hook_db.durable_generation() >= hook_db.published_generation());
            assert!(
                hook_cache.lock().expect("cache rx").try_recv().is_err(),
                "OnBlockMigrated sent before the sync"
            );
            assert!(
                hook_data_sync
                    .lock()
                    .expect("data sync rx")
                    .try_recv()
                    .is_err(),
                "IndexesMigrated sent before the sync"
            );
            hook_saw.store(true, Ordering::SeqCst);
        });

        on_block_migrated(
            Arc::clone(&f.block),
            f.submit_txs(),
            &f.block_index,
            &f.guard,
            &service_senders,
            &f.config,
            Some(hook),
        )
        .await?;
        assert!(saw.load(Ordering::SeqCst), "sync hook did not run");
        assert_eq!(db.wal_sync_count(), syncs_before + 1);
        assert_eq!(db.wal_backstop_sync_count(), backstop_before + 1);
        let ds_traced = data_sync_rx
            .lock()
            .expect("data sync rx")
            .try_recv()
            .expect("IndexesMigrated");
        match ds_traced.inner {
            DataSyncServiceMessage::IndexesMigrated { storage_module_ids } => {
                assert_eq!(storage_module_ids, vec![f.sm.id]);
            }
            _ => panic!("unexpected data sync message (expected IndexesMigrated)"),
        }
        assert!(
            data_sync_rx
                .lock()
                .expect("data sync rx")
                .try_recv()
                .is_err()
        );
        let traced = cache_rx
            .lock()
            .expect("cache rx")
            .try_recv()
            .expect("OnBlockMigrated");
        match traced.inner {
            CacheServiceAction::OnBlockMigrated(height, None) => {
                assert_eq!(height, f.block.height);
            }
            other => panic!("unexpected cache message: {other:?}"),
        }
        assert!(cache_rx.lock().expect("cache rx").try_recv().is_err());
        Ok(())
    }

    /// A failed per-block sync returns `ChunkIndexWrite` and does not send
    /// `IndexesMigrated` or `OnBlockMigrated`.
    #[tokio::test]
    async fn block_index_sync_failure_does_not_publish() -> eyre::Result<()> {
        let f = fixture(1)?;
        f.persist_block()?;
        let db = {
            let (_, sub) =
                f.sm.get_submodule_for_offset(PartitionChunkOffset::from(0))?;
            sub.db.clone()
        };
        db.fail_next_wal_sync();
        let (service_senders, receivers) = ServiceSenders::new();
        let mut cache_rx = receivers.chunk_cache;
        let mut data_sync_rx = receivers.data_sync;
        let saw = Arc::new(AtomicBool::new(false));
        let hook_saw = Arc::clone(&saw);
        let hook = IndexDurableHook::new(move || {
            hook_saw.store(true, Ordering::SeqCst);
        });

        let err = on_block_migrated(
            Arc::clone(&f.block),
            f.submit_txs(),
            &f.block_index,
            &f.guard,
            &service_senders,
            &f.config,
            Some(hook),
        )
        .await
        .expect_err("sync failure");
        assert!(matches!(err, MigrationError::ChunkIndexWrite));
        assert!(
            !saw.load(Ordering::SeqCst),
            "side effects ran after a failed sync"
        );
        assert!(cache_rx.try_recv().is_err());
        assert!(data_sync_rx.try_recv().is_err());
        assert!(db.wal_sync_failed());
        assert!(db.published_generation() > db.durable_generation());
        Ok(())
    }
}
