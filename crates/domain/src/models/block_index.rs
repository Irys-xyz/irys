//! Manages a list of `{block_hash, weave_size, tx_root}`entries, indexed by
//! block height.
//!
//! Block index items are stored in MDBX via the `IrysBlockIndexItems` and
//! `MigratedBlockHashes` tables.

use eyre::Result;
use irys_database::DatabaseProvider;
use irys_database::{
    block_index_hash_by_height, block_index_item_by_height, block_index_latest_height,
    block_index_num_blocks, db::IrysDatabaseExt as _, delete_block_index_range,
    insert_block_index_item,
};
use irys_types::{
    BlockIndexItem, DataLedger, H256, LedgerChunkOffset, LedgerIndexItem, NodeConfig, SealedBlock,
    checked_ledger_total_chunks,
};
use reth_db::transaction::{DbTx, DbTxMut};
use std::fs::OpenOptions;
use std::io::{BufReader, Read as _};
use std::path::Path;
use tracing::{info, instrument};

#[derive(Debug, Clone)]
pub struct BlockIndex {
    db: DatabaseProvider,
}

impl BlockIndex {
    /// Initializes a block index backed by MDBX.
    ///
    /// On first run, if the DB is empty and a legacy `index.dat` file exists,
    /// performs a one-time migration of the file contents into the DB.
    pub fn new(config: &NodeConfig, db: DatabaseProvider) -> Result<Self> {
        let block_index = Self { db: db.clone() };

        // Check if migration from file is needed
        let num_blocks = db.view_eyre(block_index_num_blocks)?;

        if num_blocks == 0 {
            let block_index_dir = config.block_index_dir();
            let index_file = block_index_dir.join(FILE_NAME);

            if index_file.exists() {
                info!("Migrating block index from index.dat to MDBX...");
                let items = load_index_from_file(&index_file)?;
                let item_count = items.len();

                if !items.is_empty() {
                    db.update_eyre(|tx| {
                        for (height, item) in items.iter().enumerate() {
                            insert_block_index_item(tx, height as u64, item)?;
                        }
                        Ok(())
                    })?;
                    info!(
                        "Migration complete: {} blocks migrated from index.dat to MDBX",
                        item_count
                    );
                }

                // Rename the legacy file so it won't be re-read on next startup
                let migrated_path = block_index_dir.join("index.dat.migrated");
                if let Err(e) = std::fs::rename(&index_file, &migrated_path) {
                    tracing::warn!("Failed to rename index.dat to index.dat.migrated: {e}");
                } else {
                    info!("Renamed index.dat to index.dat.migrated");
                }
            }
        }

        Ok(block_index)
    }

    /// Creates a `BlockIndex` backed by the given DB without migration logic.
    /// For use in tests only.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn new_for_testing(db: DatabaseProvider) -> Self {
        Self { db }
    }

    /// Returns a reference to the underlying database provider.
    pub fn db(&self) -> &DatabaseProvider {
        &self.db
    }

    /// Retrieves the number of blocks in the index
    pub fn num_blocks(&self) -> u64 {
        self.db.view_eyre(block_index_num_blocks).unwrap_or(0)
    }

    /// Returns the latest block height stored by the block index
    pub fn latest_height(&self) -> u64 {
        self.db
            .view_eyre(block_index_latest_height)
            .ok()
            .flatten()
            .unwrap_or(0)
    }

    /// Fallible variant of [`Self::latest_height`]. `Ok(None)` means the index
    /// is empty; a DB read error propagates instead of being masked as height
    /// `0` (which [`Self::latest_height`] cannot distinguish from an empty
    /// index). Callers that must not treat a read failure as "no blocks" — e.g.
    /// the deep-reorg rollback guard — should use this.
    pub fn try_latest_height(&self) -> eyre::Result<Option<u64>> {
        self.db.view_eyre(block_index_latest_height)
    }

    /// Retrieves a [`BlockIndexItem`] from the block index by block height
    pub fn get_item(&self, block_height: u64) -> Option<BlockIndexItem> {
        self.db
            .view_eyre(|tx| block_index_item_by_height(tx, &block_height))
            .ok()
    }

    /// Fallible variant of [`Self::get_latest_item`] that also returns the
    /// item's height. Both rows come from one read transaction. `Ok(None)`
    /// means the index is empty; a read error propagates.
    pub fn try_latest_item(&self) -> eyre::Result<Option<(u64, BlockIndexItem)>> {
        self.db.view_eyre(|tx| {
            let Some(height) = block_index_latest_height(tx)? else {
                return Ok(None);
            };
            Ok(Some((height, block_index_item_by_height(tx, &height)?)))
        })
    }

    /// Retrieves the most recent [`BlockIndexItem`] from the block index.
    pub fn get_latest_item(&self) -> Option<BlockIndexItem> {
        self.try_latest_item().ok().flatten().map(|(_, item)| item)
    }

    /// Retrieves a range of [`BlockIndexItem`]s from the block index
    pub fn get_range(&self, start_height: u64, limit: usize) -> Vec<BlockIndexItem> {
        self.db
            .view_eyre(|tx| {
                let total = block_index_num_blocks(tx)?;
                let start = (start_height).min(total);
                let end = start.saturating_add(limit as u64).min(total);
                let mut items = Vec::with_capacity((end - start) as usize);
                for h in start..end {
                    items.push(block_index_item_by_height(tx, &h)?);
                }
                Ok(items)
            })
            .unwrap_or_default()
    }

    /// Removes all block index entries above `target_height`.
    pub fn truncate_to_height(&self, target_height: u64) -> eyre::Result<()> {
        self.db
            .update_eyre(|tx| delete_block_index_range(tx, (target_height + 1)..))
    }

    /// Pushes a new [`BlockIndexItem`] at the given height
    pub fn push_item(&self, block_index_item: &BlockIndexItem, height: u64) -> eyre::Result<()> {
        self.db
            .update_eyre(|tx| insert_block_index_item(tx, height, block_index_item))
    }

    /// Computes and inserts a [`BlockIndexItem`] for a sealed block.
    ///
    /// Extracts Submit/Publish transactions from the [`SealedBlock`], computes
    /// cumulative chunk counts (looking up the previous block in the index),
    /// and writes the resulting [`BlockIndexItem`] to the database.
    ///
    /// This allows the block index write to participate in a larger atomic transaction
    /// (e.g. combined with block header and tx persistence).
    #[instrument(skip_all, err, fields(block.hash = %sealed_block.header().block_hash, block.height = %sealed_block.header().height))]
    pub fn push_block(
        tx: &(impl DbTxMut + DbTx),
        sealed_block: &SealedBlock,
        chunk_size: u64,
    ) -> eyre::Result<()> {
        let block = sealed_block.header();
        let transactions = sealed_block.transactions();

        let num_blocks = block_index_num_blocks(tx)?;
        let is_genesis = num_blocks == 0 && block.height == 0;

        let prev_block = if is_genesis {
            None
        } else {
            let prev_height = block.height.saturating_sub(1);
            let prev = block_index_item_by_height(tx, &prev_height)?;
            if prev.block_hash != block.previous_block_hash {
                eyre::bail!(
                    "prev_block at index {} does not match current block's prev_block_hash (expected: {}, actual: {})",
                    prev_height,
                    block.previous_block_hash,
                    prev.block_hash
                );
            }
            Some(prev)
        };

        // Build ledger index items from all data ledgers present in the block header
        let mut ledgers = Vec::with_capacity(block.data_ledgers.len());
        for dl in &block.data_ledgers {
            let ledger = DataLedger::try_from(dl.ledger_id)
                .map_err(|_| eyre::eyre!("Unknown ledger_id {} in block header", dl.ledger_id))?;

            let ledger_txs = transactions.get_ledger_txs(ledger);

            // Genesis Publish starts at 0. Every other ledger adds this block's
            // chunk counts to the parent total with the same checked sum the
            // header uses. A padded-byte sum can wrap when the chunk count does
            // not, so the index counts chunks, not padded bytes.
            let total_chunks = if is_genesis && ledger == DataLedger::Publish {
                0
            } else {
                let parent_total = prev_block
                    .as_ref()
                    .and_then(|prev| {
                        prev.ledgers
                            .iter()
                            .find(|item| item.ledger == ledger)
                            .map(|item| item.total_chunks)
                    })
                    .unwrap_or(0);
                checked_ledger_total_chunks(parent_total, ledger_txs, chunk_size).map_err(
                    |error| {
                        eyre::eyre!(
                            "ledger {:?} invalid chunk total at height {}: {error}",
                            ledger,
                            block.height
                        )
                    },
                )?
            };

            ledgers.push(LedgerIndexItem {
                total_chunks,
                tx_root: dl.tx_root,
                ledger,
            });
        }

        let block_index_item = BlockIndexItem {
            block_hash: block.block_hash,
            num_ledgers: ledgers.len() as u8,
            ledgers,
        };

        insert_block_index_item(tx, block.height, &block_index_item)
    }

    /// For a given chunk offset in a ledger, what block was responsible for adding
    /// that chunk to the data ledger?
    ///
    /// Thin wrapper over [`Self::block_bounds_in_tx`] in a fresh view
    /// transaction. Callers composing multiple reads that must observe one
    /// consistent index snapshot should open their own view transaction and
    /// call the `_in_tx` variant instead.
    pub fn get_block_bounds(
        &self,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
    ) -> Result<BlockBounds, BlockBoundsError> {
        self.db
            .view_eyre(|tx| Ok(Self::block_bounds_in_tx(tx, ledger, chunk_offset)))
            .map_err(BlockBoundsError::Internal)?
    }

    /// Like [`Self::get_block_bounds`], but anchored on `anchor_height`
    /// instead of the latest indexed height. See
    /// [`Self::block_bounds_at_height_in_tx`] for the anchoring semantics.
    pub fn get_block_bounds_at_height(
        &self,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
        anchor_height: u64,
    ) -> Result<BlockBounds, BlockBoundsError> {
        self.db
            .view_eyre(|tx| {
                Ok(Self::block_bounds_at_height_in_tx(
                    tx,
                    ledger,
                    chunk_offset,
                    anchor_height,
                ))
            })
            .map_err(BlockBoundsError::Internal)?
    }

    /// Like [`Self::get_block_bounds_at_height`], but verifies that
    /// `anchor_height` is indexed with `expected_anchor_hash` inside the same
    /// MDBX read transaction as the bounds search.
    ///
    /// Returns `Ok(None)` when `anchor_height` is absent (un-migrated or
    /// concurrently truncated) or carries a different canonical hash, avoiding
    /// cross-view races between an anchor check and the binary search.
    pub fn get_block_bounds_at_height_for_hash(
        &self,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
        anchor_height: u64,
        expected_anchor_hash: H256,
    ) -> Result<Option<BlockBounds>, BlockBoundsError> {
        self.db
            .view_eyre(|tx| {
                Ok(Self::block_bounds_at_height_for_hash_in_tx(
                    tx,
                    ledger,
                    chunk_offset,
                    anchor_height,
                    expected_anchor_hash,
                ))
            })
            .map_err(BlockBoundsError::Internal)?
    }

    /// Single-transaction variant of [`Self::get_block_bounds_at_height_for_hash`].
    pub fn block_bounds_at_height_for_hash_in_tx<T: DbTx>(
        tx: &T,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
        anchor_height: u64,
        expected_anchor_hash: H256,
    ) -> Result<Option<BlockBounds>, BlockBoundsError> {
        let Some(indexed_hash) = block_index_hash_by_height(tx, anchor_height)? else {
            return Ok(None);
        };
        if indexed_hash != expected_anchor_hash {
            return Ok(None);
        }
        Self::block_bounds_at_height_in_tx(tx, ledger, chunk_offset, anchor_height).map(Some)
    }

    /// [`Self::block_bounds_at_height_in_tx`] anchored on the latest height
    /// indexed in the same transaction's snapshot.
    pub fn block_bounds_in_tx<T: DbTx>(
        tx: &T,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
    ) -> Result<BlockBounds, BlockBoundsError> {
        let anchor_height = block_index_latest_height(tx)?.ok_or(BlockBoundsError::IndexEmpty)?;
        Self::block_bounds_at_height_in_tx(tx, ledger, chunk_offset, anchor_height)
    }

    /// Resolves the block introducing `chunk_offset`, anchored on
    /// `anchor_height`. Anchoring produces fork-deterministic results across
    /// peers regardless of how far their local indices have advanced past the
    /// anchor — the caller (e.g. PoA pre-validation) passes the block's parent
    /// height so two honest peers on the same fork compute identical bounds.
    ///
    /// Runs entirely inside the caller's view transaction, so every probe of
    /// the binary search — and any further reads the caller makes with the
    /// same `tx` — observes one consistent index snapshot even while a
    /// concurrent deep-reorg truncation rewrites the index.
    ///
    /// Missing-ledger policy: a probed block whose ledger entry is absent is
    /// treated as pre-introduction (`total_chunks = 0`) so the search moves
    /// right, preserving searchability from heights earlier than a
    /// late-introduced ledger. The *anchor* block lacking the ledger entirely is
    /// reported as [`BlockBoundsError::LedgerInactive`].
    pub fn block_bounds_at_height_in_tx<T: DbTx>(
        tx: &T,
        ledger: DataLedger,
        chunk_offset: LedgerChunkOffset,
        anchor_height: u64,
    ) -> Result<BlockBounds, BlockBoundsError> {
        let anchor_item = block_index_item_by_height(tx, &anchor_height)?;
        let anchor_max = anchor_item
            .ledgers
            .iter()
            .find(|l| l.ledger == ledger)
            .map(|l| l.total_chunks)
            .ok_or(BlockBoundsError::LedgerInactive {
                ledger,
                anchor_height,
            })?;

        let chunk_offset_val: u64 = chunk_offset.into();
        if chunk_offset_val >= anchor_max {
            return Err(BlockBoundsError::OffsetBeyondFrontier {
                ledger,
                chunk_offset: chunk_offset_val,
                frontier: anchor_max,
                anchor_height,
            });
        }

        // Binary search bounded by anchor_height (inclusive) so this never
        // consults blocks beyond the parent — fork-deterministic regardless
        // of how far the local tip has advanced. A probed block lacking
        // this ledger entirely (ledger introduced at a later height) is
        // equivalent to total_chunks = 0; the search just moves right.
        let (block_height, found_item) = {
            let mut lo: u64 = 0;
            let mut hi: u64 = anchor_height;

            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let item = block_index_item_by_height(tx, &mid)?;
                let total = item
                    .ledgers
                    .iter()
                    .find(|l| l.ledger == ledger)
                    .map(|l| l.total_chunks)
                    .unwrap_or(0);
                if chunk_offset_val < total {
                    hi = mid;
                } else {
                    lo = mid + 1;
                }
            }

            let item = block_index_item_by_height(tx, &lo)?;
            (lo, item)
        };

        // prev_total is 0 for genesis (no predecessor) and for blocks that
        // first introduce this ledger (predecessor has no entry).
        let prev_total = if block_height == 0 {
            0
        } else {
            let previous_item = block_index_item_by_height(tx, &(block_height - 1))?;
            previous_item
                .ledgers
                .iter()
                .find(|l| l.ledger == ledger)
                .map(|l| l.total_chunks)
                .unwrap_or(0)
        };

        let found_ledger = found_item
            .ledgers
            .iter()
            .find(|l| l.ledger == ledger)
            .ok_or_else(|| {
                BlockBoundsError::Internal(eyre::eyre!(
                    "Ledger {:?} not found in block at height {}",
                    ledger,
                    block_height
                ))
            })?;

        Ok(BlockBounds {
            height: block_height,
            block_hash: found_item.block_hash,
            ledger,
            start_chunk_offset: prev_total,
            end_chunk_offset: found_ledger.total_chunks,
            tx_root: found_ledger.tx_root,
        })
    }
}

/// `BlockBounds` describe the size of a ledger at the start of a block
/// and then after the blocks transactions were applied to the ledger
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct BlockBounds {
    /// Block height where these bounds apply
    pub height: u64,
    /// Hash of the block introducing these bounds, taken from the same index
    /// item (and so the same snapshot) the search resolved — callers must not
    /// re-read the index for it, or a concurrent truncation could pair these
    /// bounds with a different fork's hash.
    pub block_hash: H256,
    /// Target ledger (Publish or Submit)
    pub ledger: DataLedger,
    /// First chunk offset included in this block (inclusive)
    pub start_chunk_offset: u64,
    /// Exclusive upper bound on the chunk-offset range owned by this block.
    /// Equal to the block's `total_chunks` for this ledger (one past the
    /// highest chunk offset).
    pub end_chunk_offset: u64,
    /// Merkle root (`tx_root`) of all transactions this block applied to the ledger
    pub tx_root: H256,
}

/// Typed outcome of a block-bounds lookup, so callers can tell "this offset
/// is not (yet) allocated in this ledger" apart from a real lookup failure
/// without re-deriving the ledger frontier themselves: API routes map the
/// first three variants to 404, PoA pre-validation to its typed consensus
/// errors, and background services skip the work item.
#[derive(Debug, thiserror::Error)]
pub enum BlockBoundsError {
    #[error("block index is empty")]
    IndexEmpty,
    /// The anchor block carries no entry for this ledger — e.g. a Cascade
    /// term ledger before activation.
    #[error("ledger {ledger:?} has no entry in the anchor block at height {anchor_height}")]
    LedgerInactive {
        ledger: DataLedger,
        anchor_height: u64,
    },
    #[error(
        "chunk offset {chunk_offset} is beyond the {ledger:?} ledger frontier ({frontier} chunks) at anchor height {anchor_height}"
    )]
    OffsetBeyondFrontier {
        ledger: DataLedger,
        chunk_offset: u64,
        frontier: u64,
        anchor_height: u64,
    },
    #[error("block bounds lookup failed: {0}")]
    Internal(eyre::Report),
}

impl From<eyre::Report> for BlockBoundsError {
    fn from(err: eyre::Report) -> Self {
        Self::Internal(err)
    }
}

// === Migration-only code (temporary, will be removed once all nodes have migrated) ===

const FILE_NAME: &str = "index.dat";
const HEADER_SIZE: usize = 33; // 32 bytes block_hash + 1 byte num_ledgers
const LEDGER_ITEM_SIZE: usize = 40; // 8 bytes total_chunks + 32 bytes tx_root
const EXPECTED_NUM_LEDGERS: u8 = 2; // Publish and Submit ledgers

/// Loads the block index from file using streaming deserialization.
///
/// **Migration-only** — this function will be removed in a future PR once
/// all nodes have migrated from `index.dat` to MDBX.
#[tracing::instrument(level = "trace", skip_all, err)]
fn load_index_from_file(file_path: &Path) -> eyre::Result<Vec<BlockIndexItem>> {
    let file = match OpenOptions::new().read(true).open(file_path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(e.into()),
    };

    let file_size = file.metadata()?.len();
    if file_size == 0 {
        return Ok(Vec::new());
    }

    let estimated_item_size = HEADER_SIZE + (EXPECTED_NUM_LEDGERS as usize * LEDGER_ITEM_SIZE);
    let estimated_items = (file_size as usize / estimated_item_size) + 1;

    let mut block_index_items = Vec::with_capacity(estimated_items);
    let mut reader = BufReader::with_capacity(64 * 1024, file);

    let mut header_buf = [0_u8; HEADER_SIZE];
    let mut ledger_buf = [0_u8; LEDGER_ITEM_SIZE];

    'outer: loop {
        match reader.read_exact(&mut header_buf) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                if block_index_items.is_empty() {
                    tracing::trace!("Empty block index file");
                } else {
                    tracing::warn!(
                        loaded_blocks = block_index_items.len(),
                        "Block index file truncated mid-header; dropping trailing partial block"
                    );
                }
                break;
            }
            Err(e) => return Err(e.into()),
        }

        let block_hash = H256::from_slice(&header_buf[..32]);
        let num_ledgers_byte = header_buf[32];

        eyre::ensure!(
            num_ledgers_byte == EXPECTED_NUM_LEDGERS,
            "Corrupted block index: expected {} ledgers, found {}",
            EXPECTED_NUM_LEDGERS,
            num_ledgers_byte
        );

        let num_ledgers = num_ledgers_byte as usize;

        // Read ledger entries
        let mut ledgers = Vec::with_capacity(num_ledgers);
        for i in 0..num_ledgers {
            match reader.read_exact(&mut ledger_buf) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                    tracing::warn!(
                        loaded_blocks = block_index_items.len(),
                        block_hash = %block_hash,
                        "Block index file truncated mid-ledger; dropping trailing partial block"
                    );
                    break 'outer;
                }
                Err(e) => return Err(e.into()),
            }

            let total_chunks = u64::from_le_bytes(
                ledger_buf[0..8]
                    .try_into()
                    .expect("slice is exactly 8 bytes"),
            );
            let tx_root = H256::from_slice(&ledger_buf[8..40]);

            ledgers.push(LedgerIndexItem {
                total_chunks,
                tx_root,
                ledger: DataLedger::try_from(i as u32)?,
            });
        }

        block_index_items.push(BlockIndexItem {
            block_hash,
            num_ledgers: num_ledgers as u8,
            ledgers,
        });
    }

    Ok(block_index_items)
}

#[cfg(test)]
mod tests {
    use super::BlockIndex;
    use super::*;
    use crate::BlockBounds;
    use irys_database::DatabaseProviderTestExt as _;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::H256;
    use std::fs::{self, File};
    use std::io::Write as _;

    fn create_test_db(
        consensus_path: &std::path::Path,
        cache_path: &std::path::Path,
    ) -> DatabaseProvider {
        DatabaseProvider::for_testing(consensus_path, cache_path).unwrap()
    }

    fn save_block_index(
        block_index_items: &[BlockIndexItem],
        config: &NodeConfig,
    ) -> eyre::Result<()> {
        fs::create_dir_all(config.block_index_dir())?;
        let path = config.block_index_dir().join(FILE_NAME);
        let mut file = File::create(path)?;
        for item in block_index_items {
            let bytes = item.to_bytes();
            file.write_all(&bytes)?;
        }
        Ok(())
    }

    fn make_test_items() -> Vec<BlockIndexItem> {
        vec![
            BlockIndexItem {
                block_hash: H256::random(),
                num_ledgers: 2,
                ledgers: vec![
                    LedgerIndexItem {
                        total_chunks: 100,
                        tx_root: H256::random(),
                        ledger: DataLedger::Publish,
                    },
                    LedgerIndexItem {
                        total_chunks: 1000,
                        tx_root: H256::random(),
                        ledger: DataLedger::Submit,
                    },
                ],
            },
            BlockIndexItem {
                block_hash: H256::random(),
                num_ledgers: 2,
                ledgers: vec![
                    LedgerIndexItem {
                        total_chunks: 200,
                        tx_root: H256::random(),
                        ledger: DataLedger::Publish,
                    },
                    LedgerIndexItem {
                        total_chunks: 2000,
                        tx_root: H256::random(),
                        ledger: DataLedger::Submit,
                    },
                ],
            },
            BlockIndexItem {
                block_hash: H256::random(),
                num_ledgers: 2,
                ledgers: vec![
                    LedgerIndexItem {
                        total_chunks: 300,
                        tx_root: H256::random(),
                        ledger: DataLedger::Publish,
                    },
                    LedgerIndexItem {
                        total_chunks: 3000,
                        tx_root: H256::random(),
                        ledger: DataLedger::Submit,
                    },
                ],
            },
        ]
    }

    #[test]
    fn read_and_write_block_index() -> eyre::Result<()> {
        let tmp_dir = TempDirBuilder::new()
            .prefix("read_and_write_block_index_db")
            .with_tracing()
            .build();
        let base_path = tmp_dir.path().to_path_buf();
        let _cache_dir = TempDirBuilder::new().build();
        let db = create_test_db(&base_path.join("db"), _cache_dir.path());
        let block_index = BlockIndex::new_for_testing(db);

        let block_items = make_test_items();

        // Write items
        for (i, item) in block_items.iter().enumerate() {
            block_index.push_item(item, i as u64)?;
        }

        assert_eq!(block_index.num_blocks(), 3);
        assert_eq!(block_index.get_item(0).unwrap(), block_items[0]);
        assert_eq!(block_index.get_item(1).unwrap(), block_items[1]);
        assert_eq!(block_index.get_item(2).unwrap(), block_items[2]);

        // an offset past the frontier is reported as the typed
        // OffsetBeyondFrontier, carrying the frontier value
        let invalid_block_bounds =
            block_index.get_block_bounds(DataLedger::Publish, LedgerChunkOffset::from(300));
        assert!(
            matches!(
                invalid_block_bounds,
                Err(BlockBoundsError::OffsetBeyondFrontier {
                    frontier: 300,
                    chunk_offset: 300,
                    ..
                })
            ),
            "expected OffsetBeyondFrontier, got {invalid_block_bounds:?}"
        );

        // check valid block bound
        let block_bounds = block_index
            .get_block_bounds(DataLedger::Publish, LedgerChunkOffset::from(150))
            .expect("expected valid block bounds");
        assert_eq!(
            block_bounds,
            BlockBounds {
                height: 1,
                block_hash: block_items[1].block_hash,
                ledger: DataLedger::Publish,
                start_chunk_offset: 100,
                end_chunk_offset: 200,
                tx_root: block_items[1].ledgers[DataLedger::Publish].tx_root
            }
        );

        let block_bounds = block_index
            .get_block_bounds(DataLedger::Submit, LedgerChunkOffset::from(1000))
            .expect("expected valid block bounds");
        assert_eq!(
            block_bounds,
            BlockBounds {
                height: 1,
                block_hash: block_items[1].block_hash,
                ledger: DataLedger::Submit,
                start_chunk_offset: 1000,
                end_chunk_offset: 2000,
                tx_root: block_items[1].ledgers[DataLedger::Submit].tx_root
            }
        );

        let item = block_index.get_item(2).unwrap();
        assert_eq!(item, block_items[2]);

        Ok(())
    }

    #[test]
    fn block_index_encoding_layout_matches_constants() {
        let item = BlockIndexItem {
            block_hash: H256::zero(),
            num_ledgers: EXPECTED_NUM_LEDGERS,
            ledgers: vec![
                LedgerIndexItem {
                    total_chunks: 0,
                    tx_root: H256::zero(),
                    ledger: DataLedger::Publish,
                },
                LedgerIndexItem {
                    total_chunks: 0,
                    tx_root: H256::zero(),
                    ledger: DataLedger::Submit,
                },
            ],
        };

        let bytes = item.to_bytes();
        assert_eq!(
            bytes.len(),
            HEADER_SIZE + (EXPECTED_NUM_LEDGERS as usize * LEDGER_ITEM_SIZE),
            "BlockIndexItem encoding does not match HEADER_SIZE and LEDGER_ITEM_SIZE constants"
        );

        // Verify num_ledgers field is at the expected position
        assert_eq!(
            bytes[32], EXPECTED_NUM_LEDGERS,
            "num_ledgers byte does not match EXPECTED_NUM_LEDGERS constant"
        );
    }

    /// Builds a `BlockIndex` with both Publish and Submit ledgers present in
    /// every block, with linearly increasing chunk counts. Heights `0..n`:
    /// Publish total_chunks = (h+1)*100, Submit total_chunks = (h+1)*1000.
    fn build_uniform_index(n: u64) -> (irys_testing_utils::tempfile::TempDir, BlockIndex) {
        // Note: NOT calling `.with_tracing()` here — it installs a panic hook
        // that aborts the test process on `assert!`/`expect` failure, which
        // would prevent independent reporting of expected-fail edge cases.
        let tmp_dir = TempDirBuilder::new()
            .prefix("get_block_bounds_at_height_uniform")
            .build();
        let db = create_test_db(&tmp_dir.path().join("db"), &tmp_dir.path().join("cache"));
        let block_index = BlockIndex::new_for_testing(db);

        for h in 0..n {
            let item = BlockIndexItem {
                block_hash: H256::random(),
                num_ledgers: 2,
                ledgers: vec![
                    LedgerIndexItem {
                        total_chunks: (h + 1) * 100,
                        tx_root: H256::random(),
                        ledger: DataLedger::Publish,
                    },
                    LedgerIndexItem {
                        total_chunks: (h + 1) * 1000,
                        tx_root: H256::random(),
                        ledger: DataLedger::Submit,
                    },
                ],
            };
            block_index.push_item(&item, h).unwrap();
        }
        (tmp_dir, block_index)
    }

    /// `try_latest_height` must distinguish an empty index (`None`) from a
    /// populated one (`Some(max_height)`) — the distinction the deep-reorg
    /// rollback guard relies on to avoid treating "no blocks" and a masked DB
    /// error alike. `latest_height` collapses both empty and genesis-only to 0.
    #[test]
    fn try_latest_height_distinguishes_empty_from_populated() {
        let (_empty_tmp, empty) = build_uniform_index(0);
        assert_eq!(
            empty.try_latest_height().expect("empty index read"),
            None,
            "an empty index reports no latest height, not 0"
        );

        let (_tmp, populated) = build_uniform_index(3);
        assert_eq!(
            populated.try_latest_height().expect("populated index read"),
            Some(2),
            "3 blocks occupy heights 0..=2"
        );
    }

    #[test]
    fn block_index_hash_by_height_reports_a_missing_height_as_absent() {
        // A missing migrated-hash row is None. A database error stays Err.
        // Absence does not depend on the wording of the error.
        let (_empty_tmp, empty) = build_uniform_index(0);
        assert_eq!(
            empty
                .db()
                .view_eyre(|tx| irys_database::block_index_hash_by_height(tx, 0))
                .expect("empty index read"),
            None
        );
        let (_tmp, populated) = build_uniform_index(1);
        assert!(
            populated
                .db()
                .view_eyre(|tx| irys_database::block_index_hash_by_height(tx, 0))
                .expect("height 0")
                .is_some()
        );
        assert_eq!(
            populated
                .db()
                .view_eyre(|tx| irys_database::block_index_hash_by_height(tx, 5))
                .expect("missing height"),
            None
        );
    }

    /// Builds a `BlockIndex` where the Publish ledger is introduced at
    /// `publish_introduction_height`. Blocks below that height carry only the
    /// Submit ledger; blocks at and above carry both.
    ///
    /// Submit total_chunks grows by +100 per block from genesis.
    /// Publish total_chunks grows by +50 per block starting at introduction.
    fn build_index_with_late_publish(
        n: u64,
        publish_introduction_height: u64,
    ) -> (
        irys_testing_utils::tempfile::TempDir,
        BlockIndex,
        Vec<BlockIndexItem>,
    ) {
        // Note: NOT calling `.with_tracing()` here — see uniform helper.
        let tmp_dir = TempDirBuilder::new()
            .prefix("get_block_bounds_at_height_late_publish")
            .build();
        let db = create_test_db(&tmp_dir.path().join("db"), &tmp_dir.path().join("cache"));
        let block_index = BlockIndex::new_for_testing(db);

        let mut items = Vec::with_capacity(n as usize);
        for h in 0..n {
            let submit_total = (h + 1) * 100;
            let mut ledgers = vec![LedgerIndexItem {
                total_chunks: submit_total,
                tx_root: H256::random(),
                ledger: DataLedger::Submit,
            }];
            if h >= publish_introduction_height {
                let publish_total = (h - publish_introduction_height + 1) * 50;
                ledgers.push(LedgerIndexItem {
                    total_chunks: publish_total,
                    tx_root: H256::random(),
                    ledger: DataLedger::Publish,
                });
            }
            let item = BlockIndexItem {
                block_hash: H256::random(),
                num_ledgers: ledgers.len() as u8,
                ledgers,
            };
            block_index.push_item(&item, h).unwrap();
            items.push(item);
        }
        (tmp_dir, block_index, items)
    }

    /// Basic correctness: when `anchor_height == latest_height`, the anchored
    /// variant must agree with `get_block_bounds` across a range of offsets and
    /// both ledgers.
    #[test]
    fn get_block_bounds_at_height_matches_get_block_bounds_when_anchor_is_latest()
    -> eyre::Result<()> {
        let (_tmp, block_index) = build_uniform_index(5);
        let latest = block_index.latest_height();
        assert_eq!(latest, 4);

        let cases = [
            (DataLedger::Publish, 0_u64),
            (DataLedger::Publish, 50),
            (DataLedger::Publish, 100),
            (DataLedger::Publish, 250),
            (DataLedger::Publish, 499),
            (DataLedger::Submit, 0),
            (DataLedger::Submit, 999),
            (DataLedger::Submit, 1500),
            (DataLedger::Submit, 4999),
        ];

        for (ledger, offset) in cases {
            let unanchored =
                block_index.get_block_bounds(ledger, LedgerChunkOffset::from(offset))?;
            let anchored = block_index.get_block_bounds_at_height(
                ledger,
                LedgerChunkOffset::from(offset),
                latest,
            )?;
            assert_eq!(
                anchored, unanchored,
                "anchored vs unanchored differ at ledger={:?} offset={}",
                ledger, offset
            );
        }
        Ok(())
    }

    /// `anchor_height < latest_height` must restrict the search to the prefix
    /// `[0, anchor_height]` and return historical bounds for offsets contained
    /// within that prefix.
    #[test]
    fn get_block_bounds_at_height_returns_historical_bounds_for_lower_anchor() -> eyre::Result<()> {
        let (_tmp, block_index) = build_uniform_index(5);
        assert_eq!(block_index.latest_height(), 4);

        // At anchor=2, Publish totals are: h0=100, h1=200, h2=300. Querying
        // offset 150 must resolve to block 1 (covers [100, 200)).
        let bounds = block_index.get_block_bounds_at_height(
            DataLedger::Publish,
            LedgerChunkOffset::from(150),
            2,
        )?;
        assert_eq!(bounds.height, 1);
        assert_eq!(bounds.start_chunk_offset, 100);
        assert_eq!(bounds.end_chunk_offset, 200);
        assert_eq!(bounds.ledger, DataLedger::Publish);

        // Offsets at or beyond anchor's max must error (offset 300 == anchor_max).
        let err = block_index.get_block_bounds_at_height(
            DataLedger::Publish,
            LedgerChunkOffset::from(300),
            2,
        );
        assert!(
            err.is_err(),
            "offset at anchor's max should be rejected (exclusive upper bound)"
        );

        // Offset beyond anchor's max but within latest's range must still error
        // — anchored variant must NOT see those blocks.
        let err = block_index.get_block_bounds_at_height(
            DataLedger::Publish,
            LedgerChunkOffset::from(350),
            2,
        );
        assert!(
            err.is_err(),
            "offset beyond anchor's max must be rejected even if within latest's range"
        );

        Ok(())
    }

    /// Edge case (2): when the binary search lands on the block that FIRST
    /// introduces the target ledger, the predecessor has no entry for that
    /// ledger. The current code's `ok_or_else` on `prev_total` should treat
    /// this as `prev_total = 0` (the ledger's chunk count before introduction
    /// was, by definition, zero).
    ///
    /// In the index built here, Publish is first introduced at height 3 with
    /// total_chunks=50. Querying Publish offset 25 anchored at h=3 should
    /// resolve to `BlockBounds { height: 3, start: 0, end: 50, .. }`.
    #[test]
    fn get_block_bounds_at_height_handles_ledger_introduced_post_genesis() -> eyre::Result<()> {
        let (_tmp, block_index, items) = build_index_with_late_publish(5, 3);

        let bounds = block_index.get_block_bounds_at_height(
            DataLedger::Publish,
            LedgerChunkOffset::from(25),
            3,
        )?;

        assert_eq!(bounds.height, 3);
        assert_eq!(bounds.ledger, DataLedger::Publish);
        assert_eq!(
            bounds.start_chunk_offset, 0,
            "first-introducing block must report prev_total = 0"
        );
        assert_eq!(bounds.end_chunk_offset, 50);
        assert_eq!(
            bounds.tx_root,
            items[3]
                .ledgers
                .iter()
                .find(|l| l.ledger == DataLedger::Publish)
                .unwrap()
                .tx_root
        );
        Ok(())
    }

    /// Edge case (1): the binary search must tolerate probing heights below
    /// where the target ledger was introduced. Probed blocks without the
    /// ledger should be treated as `total_chunks = 0` (move right), not
    /// surface an error.
    ///
    /// Index here introduces Publish at height 2. Anchored at h=4 and querying
    /// Publish offset 25, the binary search starts with lo=0, hi=4 and probes
    /// mid=2 (Publish=50, descend left); then lo=0, hi=2 and probes mid=1
    /// (no Publish ledger) — this is the descent-below-introduction case.
    #[test]
    fn get_block_bounds_at_height_handles_search_descending_below_ledger_introduction()
    -> eyre::Result<()> {
        let (_tmp, block_index, _items) = build_index_with_late_publish(5, 2);

        let result = block_index.get_block_bounds_at_height(
            DataLedger::Publish,
            LedgerChunkOffset::from(25),
            4,
        );

        let bounds = result.expect(
            "binary search descending past ledger-introduction height must not error; \
             missing ledger should be treated as total_chunks = 0",
        );
        // Publish is introduced at h=2 with total=50, so offset 25 lives in
        // block 2 with start=0, end=50.
        assert_eq!(bounds.height, 2);
        assert_eq!(bounds.start_chunk_offset, 0);
        assert_eq!(bounds.end_chunk_offset, 50);
        assert_eq!(bounds.ledger, DataLedger::Publish);
        Ok(())
    }

    /// Edge case at genesis (height 0): `saturating_sub(1)` makes the
    /// "previous" lookup land on the found block itself. The implementation
    /// must still report `prev_total = 0` for the genesis block, not
    /// `prev_total == found_ledger.total_chunks` (which would collapse the
    /// bounds to an empty range).
    #[test]
    fn get_block_bounds_at_height_handles_genesis_offset() -> eyre::Result<()> {
        let (_tmp, block_index) = build_uniform_index(3);

        // Publish at h=0: total_chunks = 100. Offset 25 must resolve to
        // block 0 with start=0, end=100.
        let bounds = block_index.get_block_bounds_at_height(
            DataLedger::Publish,
            LedgerChunkOffset::from(25),
            2,
        )?;

        assert_eq!(bounds.height, 0);
        assert_eq!(bounds.ledger, DataLedger::Publish);
        assert_eq!(
            bounds.start_chunk_offset, 0,
            "genesis block must report prev_total = 0 (saturating_sub(1) collides with self)"
        );
        assert_eq!(bounds.end_chunk_offset, 100);

        // Same for Submit.
        let bounds = block_index.get_block_bounds_at_height(
            DataLedger::Submit,
            LedgerChunkOffset::from(500),
            2,
        )?;
        assert_eq!(bounds.height, 0);
        assert_eq!(bounds.start_chunk_offset, 0);
        assert_eq!(bounds.end_chunk_offset, 1000);

        Ok(())
    }

    #[test]
    fn migration_from_file_to_db() -> eyre::Result<()> {
        let tmp_dir = TempDirBuilder::new()
            .prefix("migration_from_file_to_db")
            .with_tracing()
            .build();
        let base_path = tmp_dir.path().to_path_buf();

        let mut node_config = NodeConfig::testing();
        node_config.base_directory = base_path.clone();

        let block_items = make_test_items();

        // Write items to legacy file
        save_block_index(&block_items, &node_config)?;

        // Create DB and trigger migration
        let _cache_dir = TempDirBuilder::new().build();
        let db = create_test_db(&base_path.join("db"), _cache_dir.path());
        let block_index = BlockIndex::new(&node_config, db)?;

        // Verify items migrated correctly
        assert_eq!(block_index.num_blocks(), 3);
        assert_eq!(block_index.get_item(0).unwrap(), block_items[0]);
        assert_eq!(block_index.get_item(1).unwrap(), block_items[1]);
        assert_eq!(block_index.get_item(2).unwrap(), block_items[2]);

        // Verify legacy file was renamed
        let index_dir = node_config.block_index_dir();
        assert!(
            !index_dir.join("index.dat").exists(),
            "index.dat should have been renamed"
        );
        assert!(
            index_dir.join("index.dat.migrated").exists(),
            "index.dat.migrated should exist"
        );

        Ok(())
    }

    fn submit_index(dir: &std::path::Path) -> BlockIndex {
        let db = create_test_db(&dir.join("db"), &dir.join("cache"));
        BlockIndex::new_for_testing(db)
    }

    fn submit_tx(data_size: u64) -> irys_types::DataTransactionHeader {
        let mut tx = irys_types::DataTransactionHeader::default();
        tx.data_size = data_size;
        tx
    }

    fn submit_block(
        height: u64,
        previous: H256,
        hash: H256,
        txs: Vec<irys_types::DataTransactionHeader>,
    ) -> SealedBlock {
        let mut header = irys_types::IrysBlockHeader::default();
        header.height = height;
        header.previous_block_hash = previous;
        header.block_hash = hash;
        header.data_ledgers = vec![irys_types::DataTransactionLedger {
            ledger_id: DataLedger::Submit.get_id(),
            tx_root: H256::repeat_byte(0x44),
            // The header field is not the stored total. The index recomputes it.
            total_chunks: 0,
            ..Default::default()
        }];
        let mut transactions = irys_types::BlockTransactions::default();
        transactions.data_txs.insert(DataLedger::Submit, txs);
        SealedBlock::new_unchecked(std::sync::Arc::new(header), transactions)
    }

    fn stored_submit_total(index: &BlockIndex, height: u64) -> u64 {
        index
            .get_item(height)
            .expect("the block is indexed")
            .ledgers
            .into_iter()
            .find(|item| item.ledger == DataLedger::Submit)
            .expect("Submit ledger")
            .total_chunks
    }

    fn push_submit(index: &BlockIndex, block: &SealedBlock, chunk_size: u64) -> eyre::Result<()> {
        use irys_database::db::IrysDatabaseExt as _;
        index
            .db
            .update_eyre(|tx| BlockIndex::push_block(tx, block, chunk_size))
    }

    /// The index stores the checked chunk sum, including an empty ledger and an exact `u64::MAX`.
    #[test]
    fn push_block_stores_the_checked_chunk_total() {
        const CHUNK_SIZE: u64 = 32;
        let parent_hash = H256::repeat_byte(0x11);
        let child_hash = H256::repeat_byte(0x22);

        let empty_dir = TempDirBuilder::new().prefix("index_empty").build();
        let empty = submit_index(empty_dir.path());
        push_submit(
            &empty,
            &submit_block(0, H256::zero(), parent_hash, Vec::new()),
            CHUNK_SIZE,
        )
        .expect("an empty Submit ledger indexes");
        assert_eq!(stored_submit_total(&empty, 0), 0);

        let one_dir = TempDirBuilder::new().prefix("index_one_chunk").build();
        let one = submit_index(one_dir.path());
        push_submit(
            &one,
            &submit_block(0, H256::zero(), parent_hash, vec![submit_tx(CHUNK_SIZE)]),
            CHUNK_SIZE,
        )
        .expect("one chunk indexes");
        assert_eq!(stored_submit_total(&one, 0), 1);

        let two_dir = TempDirBuilder::new().prefix("index_two_chunks").build();
        let two = submit_index(two_dir.path());
        push_submit(
            &two,
            &submit_block(
                0,
                H256::zero(),
                parent_hash,
                vec![submit_tx(CHUNK_SIZE + 1)],
            ),
            CHUNK_SIZE,
        )
        .expect("a partial extra chunk indexes");
        assert_eq!(stored_submit_total(&two, 0), 2);

        let keep_dir = TempDirBuilder::new().prefix("index_keep_parent").build();
        let keep = submit_index(keep_dir.path());
        keep.push_item(
            &BlockIndexItem {
                block_hash: parent_hash,
                num_ledgers: 1,
                ledgers: vec![LedgerIndexItem {
                    total_chunks: 17,
                    tx_root: H256::zero(),
                    ledger: DataLedger::Submit,
                }],
            },
            0,
        )
        .expect("parent row");
        push_submit(
            &keep,
            &submit_block(1, parent_hash, child_hash, Vec::new()),
            CHUNK_SIZE,
        )
        .expect("an empty child keeps the parent total");
        assert_eq!(stored_submit_total(&keep, 1), 17);

        let fit_dir = TempDirBuilder::new().prefix("index_exact_fit").build();
        let fit = submit_index(fit_dir.path());
        fit.push_item(
            &BlockIndexItem {
                block_hash: parent_hash,
                num_ledgers: 1,
                ledgers: vec![LedgerIndexItem {
                    total_chunks: u64::MAX - 1,
                    tx_root: H256::zero(),
                    ledger: DataLedger::Submit,
                }],
            },
            0,
        )
        .expect("parent near the top of u64");
        push_submit(
            &fit,
            &submit_block(1, parent_hash, child_hash, vec![submit_tx(CHUNK_SIZE)]),
            CHUNK_SIZE,
        )
        .expect("an exact fit at u64::MAX indexes");
        assert_eq!(stored_submit_total(&fit, 1), u64::MAX);

        let overflow_dir = TempDirBuilder::new().prefix("index_overflow").build();
        let overflow = submit_index(overflow_dir.path());
        overflow
            .push_item(
                &BlockIndexItem {
                    block_hash: parent_hash,
                    num_ledgers: 1,
                    ledgers: vec![LedgerIndexItem {
                        total_chunks: u64::MAX,
                        tx_root: H256::zero(),
                        ledger: DataLedger::Submit,
                    }],
                },
                0,
            )
            .expect("parent at u64::MAX");
        let error = push_submit(
            &overflow,
            &submit_block(1, parent_hash, child_hash, vec![submit_tx(CHUNK_SIZE)]),
            CHUNK_SIZE,
        )
        .expect_err("one more chunk does not fit");
        assert!(
            overflow.get_item(1).is_none(),
            "a rejected sum is not stored"
        );
        assert!(
            error.to_string().contains("Submit"),
            "the error names the ledger: {error}"
        );
    }

    #[test]
    fn get_block_bounds_at_height_for_hash_handles_match_absence_mismatch_and_errors()
    -> eyre::Result<()> {
        let (_tmp, block_index, items) = build_index_with_late_publish(4, 2);
        let anchor_height = 3;
        let anchor_hash = items[3].block_hash;

        // Matching anchor hash returns Some(bounds) in a single view.
        let bounds = block_index
            .get_block_bounds_at_height_for_hash(
                DataLedger::Publish,
                LedgerChunkOffset::from(60),
                anchor_height,
                anchor_hash,
            )?
            .expect("matching anchor hash resolves bounds");
        assert_eq!(
            (
                bounds.height,
                bounds.block_hash,
                bounds.start_chunk_offset,
                bounds.end_chunk_offset
            ),
            (3, anchor_hash, 50, 100)
        );

        // Matching anchor hash still surfaces typed OffsetBeyondFrontier / LedgerInactive.
        let beyond = block_index.get_block_bounds_at_height_for_hash(
            DataLedger::Publish,
            LedgerChunkOffset::from(100),
            anchor_height,
            anchor_hash,
        );
        assert!(matches!(
            beyond,
            Err(BlockBoundsError::OffsetBeyondFrontier { .. })
        ));

        let inactive = block_index.get_block_bounds_at_height_for_hash(
            DataLedger::Publish,
            LedgerChunkOffset::from(0),
            1,
            items[1].block_hash,
        );
        assert!(matches!(
            inactive,
            Err(BlockBoundsError::LedgerInactive { .. })
        ));

        // Mismatched hash returns Ok(None) rather than computing bounds for another fork.
        assert_eq!(
            block_index.get_block_bounds_at_height_for_hash(
                DataLedger::Publish,
                LedgerChunkOffset::from(60),
                anchor_height,
                H256::repeat_byte(0xFF),
            )?,
            None
        );

        // Truncated/absent anchor height returns Ok(None), never BlockBoundsError::Internal.
        block_index.truncate_to_height(1)?;
        assert_eq!(
            block_index.get_block_bounds_at_height_for_hash(
                DataLedger::Publish,
                LedgerChunkOffset::from(60),
                anchor_height,
                anchor_hash,
            )?,
            None
        );

        Ok(())
    }

    #[test]
    fn single_view_bounds_and_latest_item_survive_concurrent_truncate() -> eyre::Result<()> {
        let (_tmp, block_index) = build_uniform_index(6);
        let items: Vec<BlockIndexItem> = (0..6)
            .map(|h| block_index.get_item(h).expect("seed item"))
            .collect();
        let anchor_height = 5;
        let anchor_hash = items[5].block_hash;
        let expected_h3_hash = items[3].block_hash;

        // Also prove MVCC snapshot isolation deterministically: hold a read tx open
        // while another thread commits a truncation down to height 0, then run the
        // single-view lookup inside the held tx.
        block_index.db().view_eyre(|tx| {
            std::thread::scope(|s| {
                s.spawn(|| block_index.truncate_to_height(0))
                    .join()
                    .map_err(|_| eyre::eyre!("truncate thread panicked"))?
            })?;
            let bounds = BlockIndex::block_bounds_at_height_for_hash_in_tx(
                tx,
                DataLedger::Publish,
                LedgerChunkOffset::from(350),
                anchor_height,
                anchor_hash,
            )?
            .expect("held read snapshot must still resolve pre-truncate anchor");
            assert_eq!(
                (
                    bounds.height,
                    bounds.block_hash,
                    bounds.start_chunk_offset,
                    bounds.end_chunk_offset
                ),
                (3, expected_h3_hash, 300, 400)
            );
            Ok(())
        })?;

        // Re-populate heights 1..=5, then race writer truncate/re-push against readers.
        for (h, item) in items.iter().enumerate().skip(1) {
            block_index.push_item(item, u64::try_from(h)?)?;
        }

        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_writer = std::sync::Arc::clone(&stop);
        let writer_index = block_index.clone();
        let writer_items = items;
        let writer = std::thread::spawn(move || -> eyre::Result<()> {
            for _ in 0..200 {
                writer_index.truncate_to_height(0)?;
                for (h, item) in writer_items.iter().enumerate().skip(1) {
                    writer_index.push_item(item, u64::try_from(h)?)?;
                }
            }
            stop_writer.store(true, std::sync::atomic::Ordering::Release);
            Ok(())
        });

        while !stop.load(std::sync::atomic::Ordering::Acquire) {
            // Single-view get_latest_item must never return None while height 0 stays present.
            assert!(
                block_index.get_latest_item().is_some(),
                "get_latest_item must observe a consistent non-empty snapshot across truncates"
            );
            match block_index.get_block_bounds_at_height_for_hash(
                DataLedger::Publish,
                LedgerChunkOffset::from(350),
                anchor_height,
                anchor_hash,
            ) {
                Ok(Some(bounds)) => {
                    assert_eq!(
                        (
                            bounds.height,
                            bounds.block_hash,
                            bounds.start_chunk_offset,
                            bounds.end_chunk_offset
                        ),
                        (3, expected_h3_hash, 300, 400)
                    );
                }
                Ok(None) => {}
                Err(err) => {
                    panic!(
                        "concurrent truncate must return Ok(Some) or Ok(None), never error: {err:?}"
                    );
                }
            }
        }

        writer
            .join()
            .map_err(|_| eyre::eyre!("writer thread panicked"))??;
        Ok(())
    }
}
