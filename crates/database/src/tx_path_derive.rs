//! Rebuild of one ledger tx path from the consensus tables.
//!
//! Mining calls [`derive_tx_path_at_offset_with`] when a submodule index has no
//! stored tx path. The bench binary times the same function. The bytes are the
//! noted tree from [`DataTransactionLedger::merklize_tx_root`], with only the
//! requested leaf encoded.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use eyre::eyre;
use irys_types::{
    ChunkDataPath, DataCommitment, DataLedger, DataRoot, DataTransactionHeader,
    DataTransactionLedger, H256, PartitionChunkOffset, TxChunkOffset, TxPath, TxRootProof,
    checked_tx_chunk_count,
    data_tree::{
        Geometry, NotedProof, NotedRoot, NotedTree, TxRootDomain, TxRootEntry, data_commitment,
        verify_data_chunk,
    },
    expected_chunk_byte_range, hash_sha256, verify_tx_root_proof_at_offset,
};
use reth_db::DatabaseEnv;
use reth_db::cursor::DbCursorRO as _;
use reth_db::transaction::DbTx;

use crate::db::IrysDatabaseExt as _;
use crate::submodule::{SubmoduleIndex, SubmoduleStore as _};
use crate::tables::{IrysBlockIndexItems, MigratedBlockHashes};
use crate::{
    block_header_by_hash, block_index_item_by_height, block_index_latest_height,
    block_ledger_tx_headers, tx_header_by_txid,
};

/// Whether a schema stamp is one this binary may read tx headers from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxHeaderSchema {
    /// `true` only for V7. The stamp still does not prove the header bytes.
    pub readable: bool,
    /// Why the stamp is accepted or refused.
    pub message: String,
}

/// One derived tx path plus the split cost of the read that produced it.
#[derive(Debug, Clone, PartialEq)]
pub struct DerivedTxPath {
    /// Migrated height that introduced the chunk.
    pub height: u64,
    /// Canonical hash at `height`.
    pub block_hash: H256,
    /// Ledger the offset was resolved in.
    pub ledger: DataLedger,
    /// Index of the tx inside that ledger's `tx_ids`.
    pub tx_index: usize,
    /// Id of that tx.
    pub tx_id: H256,
    /// Number of txs in the ledger at that height. This is the tree width.
    pub tx_count: usize,
    /// `data_root` of the tx. The proof leaf commits to the complete receipt identity.
    pub data_root: H256,
    /// Recomputed ledger `tx_root`.
    pub tx_root: H256,
    /// Inclusive ledger chunk offset of the block that owns this path.
    pub ledger_start: u64,
    /// Inclusive ledger chunk offset of the tx that owns this path.
    pub tx_ledger_start: u64,
    /// Chunk where the transaction starts within the block ledger entry.
    pub tx_chunk_start: u64,
    /// `data_size` of the tx.
    pub data_size: u64,
    /// Prefix size committed by the tx entry.
    pub prefix_size: u64,
    /// Metadata format committed by the tx entry.
    pub metadata_format: u8,
    /// Proof for `tx_index` only.
    pub proof: TxRootProof,
    /// Consensus reads, including the read-transaction commit.
    pub db_nanos: u64,
    /// Tree build, one proof, and the root / leaf checks.
    pub cpu_nanos: u64,
}

impl DerivedTxPath {
    /// Return the entry hash that keys this proof in a submodule store.
    pub fn tx_entry_hash(&self) -> H256 {
        DataTransactionLedger::tx_entry_hash_fields(
            self.ledger.get_id(),
            self.tx_id,
            DataRoot(self.data_root),
            self.data_size,
            self.prefix_size,
            self.metadata_format,
        )
    }
}

/// A migrated block that appended chunks to one ledger.
///
/// `start` is inclusive and `end` is exclusive, both ledger chunk offsets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerSpan {
    /// Ledger that grew at this height.
    pub ledger: DataLedger,
    /// Migrated height.
    pub height: u64,
    /// Canonical hash at `height`.
    pub block_hash: H256,
    /// First ledger chunk offset introduced by this block.
    pub start: u64,
    /// Exclusive end (`total_chunks` after the block).
    pub end: u64,
}

/// Classify a consensus schema stamp without reading a tx header.
///
/// The stamp is not a layout proof. V3 and V4 can hold data transactions from
/// the old data tree. V3, V4, and V5 can hold ingress proofs this binary
/// rejects. V6 can still store `prefix_hash` before the fees. V7 stores the
/// previous row layout and this binary still reads it. V8 is the current
/// stamp. A read-only tool refuses the older populated inputs. It does not
/// migrate.
pub fn tx_header_schema(version: Option<u32>) -> TxHeaderSchema {
    match version {
        Some(8) => TxHeaderSchema {
            readable: true,
            message: "schema V8 is the current stamp. The stamp does not prove the tx-header bytes. Read headers only when the store already uses the current layout.".to_owned(),
        },
        Some(7) => TxHeaderSchema {
            readable: true,
            message: "schema V7 stores the previous row layout. This binary reads those rows. The current stamp is V8.".to_owned(),
        },
        Some(6) => TxHeaderSchema {
            readable: false,
            message: "schema V6 is not the current tx-header layout. A V6 store can still contain prefix_hash before the fees. A read-only open does not migrate.".to_owned(),
        },
        Some(version @ (3..=5)) => TxHeaderSchema {
            readable: false,
            message: format!(
                "schema V{version} is not the current tx-header layout. A populated pre-V5 store has data transactions this binary does not read. A V3, V4, or V5 store can hold ingress proofs this binary rejects. A read-only open does not migrate."
            ),
        },
        Some(version) if version > 8 => TxHeaderSchema {
            readable: false,
            message: format!(
                "schema {version} is newer than V8. This binary refuses it. A read-only open does not migrate."
            ),
        },
        other => {
            let stamp = match other {
                Some(version) => version.to_string(),
                None => "absent".to_owned(),
            };
            TxHeaderSchema {
                readable: false,
                message: format!(
                    "schema {stamp} is older than V3. Tx header bytes use bundle_format: Option<u64> or an inline promoted_height, not metadata_format: u8. Decoding them with this binary panics or reads garbage. V2 to V3 rewrites every tx header. A read-only open does not migrate. Pass --migrate-copy only when the directory name contains \"copy\"; that opens read-write and runs ensure_db_version_compatible."
                ),
            }
        }
    }
}

/// Refuse a consensus database this binary cannot read tx headers from.
///
/// V3, V4, V5 and V6 with no data transactions have no incompatible header
/// bytes, so they pass. V3, V4 and V5 are also refused when they hold ingress
/// proofs this binary rejects. A V7 stamp is read only after its rows check
/// as the previous layout. A V8 stamp is read only after the same three
/// tables accept either layout.
pub fn ensure_offline_consensus_headers(db: &DatabaseEnv) -> eyre::Result<()> {
    use reth_db::Database as _;

    let version = db
        .view(crate::database_schema_version)
        .map_err(|err| eyre!("schema txn failed: {err}"))?
        .map_err(|err| eyre!("read consensus schema stamp: {err}"))?;
    if let Some(found @ 3..=6) = version {
        if crate::migration::database_contains_data_transactions(db)? {
            eyre::bail!(
                "schema V{found} contains data transactions. This binary does not read those header bytes. A read-only tool does not migrate."
            );
        }
        // V3 and V4 use this same header layout. A proof list is the shape this binary rejects.
        // V6 was stamped only after that scan, so an empty V6 store is not scanned again.
        if found <= 5 && crate::migration::database_contains_v5_ingress_proofs(db)? {
            eyre::bail!(
                "schema V{found} contains ingress proofs this binary rejects. A read-only tool does not migrate."
            );
        }
        return Ok(());
    }
    if version == Some(u32::from(irys_types::DatabaseVersion::V7)) {
        crate::migration::validate_v7_consensus_rows(db)?;
        return Ok(());
    }
    if version == Some(u32::from(irys_types::DatabaseVersion::CURRENT)) {
        crate::migration::validate_v8_consensus_rows(db)?;
        return Ok(());
    }
    let schema = tx_header_schema(version);
    if !schema.readable {
        eyre::bail!("{}", schema.message);
    }
    Ok(())
}

/// Rebuild the tx path for the tx that owns `chunk_offset` in `ledger`.
///
/// Checks the recomputed root against the block header's ledger `tx_root`, and
/// checks the proof against the tx entry. `chunk_size` must be the chain chunk
/// size because both the ledger span and the tree ranges count chunks.
pub fn derive_tx_path_at_offset(
    db: &DatabaseEnv,
    ledger: DataLedger,
    chunk_offset: u64,
    chunk_size: u64,
) -> eyre::Result<DerivedTxPath> {
    derive_tx_path_at_offset_with(db, ledger, chunk_offset, chunk_size, None)
}

/// [`derive_tx_path_at_offset`] with the tx-header reads spread over `pool`.
///
/// A cold tx-header read is a page fault on the memory map, so one thread pays
/// them one after another. Each pool thread reads its share in its own read
/// transaction so the device sees them in parallel. `None` reads serially.
pub fn derive_tx_path_at_offset_with(
    db: &DatabaseEnv,
    ledger: DataLedger,
    chunk_offset: u64,
    chunk_size: u64,
    pool: Option<&rayon::ThreadPool>,
) -> eyre::Result<DerivedTxPath> {
    let span = tracing::info_span!(
        "tx_path.derive",
        %ledger,
        chunk_offset,
        db_nanos = tracing::field::Empty,
        cpu_nanos = tracing::field::Empty,
    );
    let _entered = span.enter();
    let derived = derive_tx_path_at_offset_timed(db, ledger, chunk_offset, chunk_size, pool)?;
    span.record("db_nanos", derived.db_nanos);
    span.record("cpu_nanos", derived.cpu_nanos);
    Ok(derived)
}

fn load_bounds_and_header(
    db: &DatabaseEnv,
    ledger: DataLedger,
    chunk_offset: u64,
) -> eyre::Result<(BlockBounds, irys_types::IrysBlockHeader)> {
    db.view_eyre(|tx| {
        let bounds = locate_block(tx, ledger, chunk_offset)?;
        refuse_non_current_header_rows(tx, &[bounds.block_hash], &[])?;
        let header = block_header_by_hash(tx, &bounds.block_hash, false)?.ok_or(
            DeriveError::MissingBlockHeader {
                hash: bounds.block_hash,
                height: bounds.height,
            },
        )?;
        Ok((bounds, header))
    })
}

fn committed_tx_root(
    header: &irys_types::IrysBlockHeader,
    ledger: DataLedger,
) -> eyre::Result<H256> {
    header
        .data_ledgers
        .iter()
        .find(|item| item.ledger_id == ledger.get_id())
        .map(|item| item.tx_root)
        .ok_or_else(|| eyre!("ledger {ledger} absent on the block header"))
}

fn derive_tx_path_at_offset_timed(
    db: &DatabaseEnv,
    ledger: DataLedger,
    chunk_offset: u64,
    chunk_size: u64,
    pool: Option<&rayon::ThreadPool>,
) -> eyre::Result<DerivedTxPath> {
    eyre::ensure!(chunk_size > 0, "chunk size must be non-zero");
    let started = Instant::now();
    let cpu_nanos;
    let (bounds, header) = load_bounds_and_header(db, ledger, chunk_offset)?;
    require_index_end(&bounds, &header, ledger)?;
    let headers = match pool {
        None => {
            let ids = ledger_tx_ids(&header, ledger);
            db.view_eyre(|tx| {
                refuse_non_current_header_rows(tx, &[], &ids)?;
                block_ledger_tx_headers(tx, &header, ledger)
            })?
        }
        Some(pool) => {
            let ids = ledger_tx_ids(&header, ledger);
            fetch_tx_headers(db, &ids, Some(pool))?
        }
    };
    let built = {
        let cpu_at = Instant::now();
        let (tx_index, tx_ledger_start) =
            assign_tx_index(&headers, &bounds, chunk_offset, chunk_size)?;
        let (tx_root, proof, block_total) =
            build_tx_root_proof(ledger.get_id(), &headers, tx_index, chunk_size)?;
        let committed = committed_tx_root(&header, ledger)?;
        eyre::ensure!(
            tx_root == committed,
            "derived tx_root {tx_root} != header tx_root {committed}"
        );
        require_span_matches_total(&bounds, block_total)?;
        cpu_nanos = fit_nanos(cpu_at.elapsed())?;
        let chosen = &headers[tx_index];
        BuiltPath {
            height: bounds.height,
            block_hash: bounds.block_hash,
            ledger,
            tx_index,
            tx_id: chosen.id,
            tx_count: headers.len(),
            data_root: chosen.data_root.0,
            tx_root,
            ledger_start: bounds.start,
            tx_ledger_start,
            tx_chunk_start: tx_chunk_start(&headers, tx_index, chunk_size)?,
            data_size: chosen.data_size,
            prefix_size: chosen.prefix_size,
            metadata_format: chosen.metadata_format,
            proof,
        }
    };
    finish(started, cpu_nanos, built)
}

/// One block's tx tree. A later offset in the same block skips the header read
/// and the tree build.
pub struct TxPathBlockCache {
    loaded: Option<LoadedBlock>,
}

struct LoadedBlock {
    ledger: DataLedger,
    bounds: BlockBounds,
    headers: Vec<DataTransactionHeader>,
    tx_root: H256,
    root: NotedTree<TxRootDomain>,
    chunk_size: u64,
}

impl TxPathBlockCache {
    pub fn new() -> Self {
        Self { loaded: None }
    }
}

impl Default for TxPathBlockCache {
    fn default() -> Self {
        Self::new()
    }
}

/// [`derive_tx_path_at_offset`] that reuses `cache` for the same block.
pub fn derive_tx_path_at_offset_cached(
    db: &DatabaseEnv,
    cache: &mut TxPathBlockCache,
    ledger: DataLedger,
    chunk_offset: u64,
    chunk_size: u64,
) -> eyre::Result<DerivedTxPath> {
    eyre::ensure!(chunk_size > 0, "chunk size must be non-zero");
    let started = Instant::now();
    let hit = cache.loaded.as_ref().is_some_and(|block| {
        block.ledger == ledger
            && block.chunk_size == chunk_size
            && chunk_offset >= block.bounds.start
            && chunk_offset < block.bounds.end
    });
    if !hit {
        cache.loaded = Some(load_block(db, ledger, chunk_offset, chunk_size)?);
    }
    let block = cache
        .loaded
        .as_ref()
        .ok_or_else(|| eyre!("tx path block cache is empty"))?;
    let cpu_at = Instant::now();
    let (tx_index, tx_ledger_start) =
        assign_tx_index(&block.headers, &block.bounds, chunk_offset, chunk_size)?;
    let (last_chunk_index, proof) = proof_at(&block.root, &block.headers, tx_index, chunk_size)?;
    let chosen = &block.headers[tx_index];
    let block_chunk_start = tx_chunk_start(&block.headers, tx_index, chunk_size)?;
    let root = NotedRoot::<TxRootDomain>::from_header(block.tx_root.0);
    let opened = verify_tx_root_proof_at_offset(
        &root,
        tx_index,
        block.headers.len(),
        &proof,
        &DataTransactionLedger::tx_root_entry(ledger.get_id(), chosen, chunk_size),
        block_chunk_start,
    )?;
    let span = block
        .bounds
        .end
        .checked_sub(block.bounds.start)
        .ok_or_else(|| eyre!("ledger span underflow at height {}", block.bounds.height))?;
    eyre::ensure!(
        opened.end <= span,
        "opened end {} is past the ledger span {span} at height {}",
        opened.end,
        block.bounds.height
    );
    if tx_index + 1 == block.headers.len() {
        eyre::ensure!(
            opened.end == span,
            "last leaf end {} does not match the ledger span {span} at height {}",
            opened.end,
            block.bounds.height
        );
    }
    let proof = TxRootProof {
        last_chunk_index,
        proof: proof.into_bytes(),
    };
    let cpu_nanos = fit_nanos(cpu_at.elapsed())?;
    finish(
        started,
        cpu_nanos,
        BuiltPath {
            height: block.bounds.height,
            block_hash: block.bounds.block_hash,
            ledger,
            tx_index,
            tx_id: chosen.id,
            tx_count: block.headers.len(),
            data_root: chosen.data_root.0,
            tx_root: block.tx_root,
            ledger_start: block.bounds.start,
            tx_ledger_start,
            tx_chunk_start: block_chunk_start,
            data_size: chosen.data_size,
            prefix_size: chosen.prefix_size,
            metadata_format: chosen.metadata_format,
            proof,
        },
    )
}

fn load_block(
    db: &DatabaseEnv,
    ledger: DataLedger,
    chunk_offset: u64,
    chunk_size: u64,
) -> eyre::Result<LoadedBlock> {
    let (bounds, header) = load_bounds_and_header(db, ledger, chunk_offset)?;
    require_index_end(&bounds, &header, ledger)?;
    let ids = ledger_tx_ids(&header, ledger);
    let headers = db.view_eyre(|tx| {
        refuse_non_current_header_rows(tx, &[], &ids)?;
        block_ledger_tx_headers(tx, &header, ledger)
    })?;
    let root = tree_for_headers(ledger.get_id(), &headers, chunk_size)?;
    let tx_root = H256(*root.root().as_bytes());
    let committed = committed_tx_root(&header, ledger)?;
    eyre::ensure!(
        tx_root == committed,
        "derived tx_root {tx_root} != header tx_root {committed}"
    );
    Ok(LoadedBlock {
        ledger,
        bounds,
        headers,
        tx_root,
        root,
        chunk_size,
    })
}

/// The consensus database does not contain this offset yet.
///
/// [`consensus_is_behind`] matches this type. A plain report that uses the
/// same words is still a hard error.
#[derive(Debug)]
enum DeriveError {
    IndexEmpty,
    PastFrontier {
        chunk_offset: u64,
        ledger: DataLedger,
        anchor_max: u64,
        anchor: u64,
    },
    MissingBlockHeader {
        hash: H256,
        height: u64,
    },
}

impl std::fmt::Display for DeriveError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::IndexEmpty => formatter.write_str("block index is empty"),
            Self::PastFrontier {
                chunk_offset,
                ledger,
                anchor_max,
                anchor,
            } => write!(
                formatter,
                "offset {chunk_offset} is past ledger {ledger} frontier {anchor_max} at height {anchor}"
            ),
            Self::MissingBlockHeader { hash, height } => {
                write!(formatter, "block header {hash} missing at height {height}")
            }
        }
    }
}

impl std::error::Error for DeriveError {}

/// `true` when `err` means the consensus database does not contain this offset yet.
pub fn consensus_is_behind(err: &eyre::Report) -> bool {
    err.downcast_ref::<DeriveError>().is_some()
}

/// Chunk count of `ledger` at the latest migrated height.
///
/// An empty block index is an error. A ledger with no row at that height is
/// an error. An offset is covered only when it is strictly below this total,
/// the same bound [`locate_block`] uses.
pub(crate) fn ledger_frontier(db: &DatabaseEnv, ledger: DataLedger) -> eyre::Result<u64> {
    db.view_eyre(|tx| {
        let anchor = block_index_latest_height(tx)?.ok_or_else(|| eyre!("block index is empty"))?;
        let anchor_item = block_index_item_by_height(tx, &anchor)?;
        ledger_total(&anchor_item.ledgers, ledger)
            .ok_or_else(|| eyre!("ledger {ledger} is inactive at anchor height {anchor}"))
    })
}

fn ledger_tx_ids(header: &irys_types::IrysBlockHeader, ledger: DataLedger) -> Vec<H256> {
    header
        .data_ledgers
        .iter()
        .find(|item| item.ledger_id == ledger.get_id())
        .map(|item| item.tx_ids.0.clone())
        .unwrap_or_default()
}

/// Stamp check for the transaction that reads the named rows.
///
/// An unknown stamp is refused before the table is counted. Data with no
/// stamp is refused. V7 refuses a tagged row and binds a legacy id. V8
/// allows both layouts. Only `block_hashes` and `tx_ids` are read. An older
/// known stamp is read only when the data-transaction table is empty.
fn refuse_non_current_header_rows<TX>(
    tx: &TX,
    block_hashes: &[H256],
    tx_ids: &[H256],
) -> eyre::Result<()>
where
    TX: DbTx + crate::migration::PoaChunkProbe,
{
    use crate::metadata::MetadataKey;
    use crate::tables::{IrysDataTxHeaders, Metadata};

    let allow_new = {
        let Some(bytes) = tx.get::<Metadata>(MetadataKey::DBSchemaVersion)? else {
            if tx.entries::<IrysDataTxHeaders>()? == 0 {
                return Ok(());
            }
            eyre::bail!(
                "unstamped consensus database contains data transactions. A read-only tool does not migrate."
            );
        };
        let arr: [u8; 4] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| eyre!("Db schema version metadata does not have exactly 4 bytes"))?;
        let stamp = u32::from_le_bytes(arr);
        if irys_types::DatabaseVersion::from_u32(stamp).is_none() {
            eyre::bail!(
                "schema {stamp} is newer than V{}. This binary refuses it. A read-only tool does not migrate.",
                u32::from(irys_types::DatabaseVersion::CURRENT)
            );
        }
        if stamp == u32::from(irys_types::DatabaseVersion::CURRENT) {
            true
        } else if stamp == u32::from(irys_types::DatabaseVersion::V7) {
            false
        } else if tx.entries::<IrysDataTxHeaders>()? == 0 {
            return Ok(());
        } else {
            eyre::bail!(
                "schema V{stamp} contains data transactions. This binary does not read those header bytes. A read-only tool does not migrate."
            );
        }
    };
    crate::migration::check_requested_header_rows(tx, allow_new, block_hashes, tx_ids)
}

/// Tx headers for `ids`, in order. With a pool the ids are cut into one
/// contiguous share per pool thread; each share is one read transaction.
pub fn fetch_tx_headers(
    db: &DatabaseEnv,
    ids: &[H256],
    pool: Option<&rayon::ThreadPool>,
) -> eyre::Result<Vec<DataTransactionHeader>> {
    let read_share = |share: &[H256]| -> eyre::Result<Vec<DataTransactionHeader>> {
        db.view_eyre(|tx| {
            // Same transaction as the typed reads, so a row committed after an
            // earlier check cannot be decoded under the old stamp.
            refuse_non_current_header_rows(tx, &[], share)?;
            share
                .iter()
                .map(|tx_id| {
                    tx_header_by_txid(tx, tx_id)?.ok_or_else(|| eyre!("tx header {tx_id} missing"))
                })
                .collect()
        })
    };
    let Some(pool) = pool.filter(|pool| pool.current_num_threads() > 1 && ids.len() > 1) else {
        return read_share(ids);
    };
    use rayon::prelude::*;
    let share = ids.len().div_ceil(pool.current_num_threads()).max(1);
    let parts: Vec<eyre::Result<Vec<DataTransactionHeader>>> =
        pool.install(|| ids.par_chunks(share).map(read_share).collect());
    let mut headers = Vec::with_capacity(ids.len());
    for part in parts {
        headers.extend(part?);
    }
    Ok(headers)
}

/// Read `tx_ids` and one block header, then build one proof.
///
/// The tx set is not the block's ledger, so the block `tx_root` is not checked.
/// The proof is still checked against that tx's entry. Repeated ids read
/// the same row again.
pub fn derive_tx_path_synthetic(
    db: &DatabaseEnv,
    tx_ids: &[H256],
    block_hash: &H256,
    leaf_index: usize,
    chunk_size: u64,
) -> eyre::Result<DerivedTxPath> {
    derive_tx_path_synthetic_with(db, tx_ids, block_hash, leaf_index, chunk_size, None)
}

/// [`derive_tx_path_synthetic`] with the tx-header reads spread over `pool`.
pub fn derive_tx_path_synthetic_with(
    db: &DatabaseEnv,
    tx_ids: &[H256],
    block_hash: &H256,
    leaf_index: usize,
    chunk_size: u64,
    pool: Option<&rayon::ThreadPool>,
) -> eyre::Result<DerivedTxPath> {
    eyre::ensure!(!tx_ids.is_empty(), "synthetic tx set is empty");
    checked_tx_chunk_count(1, chunk_size)?;
    let started = Instant::now();
    let cpu_nanos;
    let block = db
        .view_eyre(|tx| {
            // Same transaction as the block read, so a tagged row committed
            // after the open scan cannot be decoded under a V7 stamp.
            refuse_non_current_header_rows(tx, &[*block_hash], &[])?;
            block_header_by_hash(tx, block_hash, false)
        })?
        .ok_or_else(|| eyre!("block header {block_hash} missing"))?;
    let headers = fetch_tx_headers(db, tx_ids, pool)?;
    let built = {
        let cpu_at = Instant::now();
        let (tx_root, proof, _) = build_tx_root_proof(
            DataLedger::Publish.get_id(),
            &headers,
            leaf_index,
            chunk_size,
        )?;
        cpu_nanos = fit_nanos(cpu_at.elapsed())?;
        let chosen = &headers[leaf_index];
        // The synthetic block's ledger starts at zero, so a later leaf's ledger
        // offset is its chunk start. `cross_check_derived` requires that sum.
        let tx_chunk_start = tx_chunk_start(&headers, leaf_index, chunk_size)?;
        BuiltPath {
            height: block.height,
            block_hash: *block_hash,
            ledger: DataLedger::Publish,
            tx_index: leaf_index,
            tx_id: chosen.id,
            tx_count: headers.len(),
            data_root: chosen.data_root.0,
            tx_root,
            ledger_start: 0,
            tx_ledger_start: tx_chunk_start,
            tx_chunk_start,
            data_size: chosen.data_size,
            prefix_size: chosen.prefix_size,
            metadata_format: chosen.metadata_format,
            proof,
        }
    };
    finish(started, cpu_nanos, built)
}

/// Spans of migrated blocks whose ledger `total_chunks` grew.
///
/// A height with no row for a ledger counts as total 0, matching block-bounds
/// search. A missing height, or a total that shrinks, is an error.
pub fn collect_data_spans(db: &DatabaseEnv) -> eyre::Result<Vec<LedgerSpan>> {
    db.view_eyre(|tx| {
        let mut hashes = Vec::new();
        {
            let mut cursor = tx.cursor_read::<MigratedBlockHashes>()?;
            for row in cursor.walk(None)? {
                hashes.push(row?);
            }
        }
        let mut rows_by_height: BTreeMap<u64, Vec<irys_types::LedgerIndexItem>> = BTreeMap::new();
        {
            let mut cursor = tx.cursor_dup_read::<IrysBlockIndexItems>()?;
            for row in cursor.walk(None)? {
                let (height, item) = row?;
                rows_by_height
                    .entry(height)
                    .or_default()
                    .push(irys_types::LedgerIndexItem {
                        total_chunks: item.total_chunks,
                        tx_root: item.tx_root,
                        ledger: item.ledger,
                    });
            }
        }
        spans_from_index(&hashes, &mut rows_by_height)
    })
}

/// Mining's one-offset path read: interval row, tx-path bytes, data-path bytes.
///
/// An offset with a tx-path interval but no data-path hash yields `(None, None)`,
/// because `path_hashes_in_inclusive_range` omits that offset.
pub fn read_stored_tx_data_path(
    index: &SubmoduleIndex,
    offset: PartitionChunkOffset,
) -> eyre::Result<(Option<TxPath>, Option<ChunkDataPath>)> {
    index.view(|read| {
        let rows = read.path_hashes_in_inclusive_range(offset, offset)?;
        let Some((_, hashes)) = rows.into_iter().next() else {
            return Ok((None, None));
        };
        let tx_path = match hashes.tx_path_hash {
            Some(path_hash) => read.get_full_tx_path(path_hash)?,
            None => None,
        };
        let data_path = read.get_data_path_by_offset(offset)?;
        Ok((tx_path, data_path))
    })
}

/// Proof bytes for one leaf. The root id is the ledger `tx_root`.
/// Chunk where `headers[index]` starts in the block ledger entry.
fn tx_chunk_start(
    headers: &[DataTransactionHeader],
    index: usize,
    chunk_size: u64,
) -> eyre::Result<u64> {
    headers[..index].iter().try_fold(0_u64, |start, header| {
        start
            .checked_add(checked_tx_chunk_count(header.data_size, chunk_size)?)
            .ok_or_else(|| eyre!("tx chunk range overflow"))
    })
}

fn tree_for_headers(
    ledger_id: u32,
    headers: &[DataTransactionHeader],
    chunk_size: u64,
) -> eyre::Result<NotedTree<TxRootDomain>> {
    eyre::ensure!(!headers.is_empty(), "ledger has no txs");
    let entries = headers
        .iter()
        .map(|header| DataTransactionLedger::tx_root_entry(ledger_id, header, chunk_size))
        .collect::<Vec<_>>();
    Ok(NotedTree::<TxRootDomain>::from_entries(&entries)?)
}

/// Build a transaction root, the proof for one leaf, and the sum of chunk widths.
pub fn build_tx_root_proof(
    ledger_id: u32,
    headers: &[DataTransactionHeader],
    index: usize,
    chunk_size: u64,
) -> eyre::Result<(H256, TxRootProof, u64)> {
    eyre::ensure!(
        index < headers.len(),
        "tx index {index} >= {}",
        headers.len()
    );
    let tree = tree_for_headers(ledger_id, headers, chunk_size)?;
    let tx_root = H256(*tree.root().as_bytes());
    let (last_chunk_index, proof) = proof_at(&tree, headers, index, chunk_size)?;
    let header = &headers[index];
    let root = tree.root();
    verify_tx_root_proof_at_offset(
        &root,
        index,
        headers.len(),
        &proof,
        &DataTransactionLedger::tx_root_entry(ledger_id, header, chunk_size),
        tx_chunk_start(headers, index, chunk_size)?,
    )?;
    let chunk_total = headers.iter().try_fold(0_u64, |total, header| {
        total
            .checked_add(checked_tx_chunk_count(header.data_size, chunk_size)?)
            .ok_or_else(|| eyre!("tx chunk range overflow"))
    })?;
    Ok((
        tx_root,
        TxRootProof {
            last_chunk_index,
            proof: proof.into_bytes(),
        },
        chunk_total,
    ))
}

fn proof_at(
    tree: &NotedTree<TxRootDomain>,
    headers: &[DataTransactionHeader],
    index: usize,
    chunk_size: u64,
) -> eyre::Result<(u64, NotedProof<TxRootDomain>)> {
    let end = headers[..=index].iter().try_fold(0_u64, |end, header| {
        end.checked_add(checked_tx_chunk_count(header.data_size, chunk_size)?)
            .ok_or_else(|| eyre!("tx chunk range overflow"))
    })?;
    Ok((
        end.checked_sub(1)
            .ok_or_else(|| eyre!("tx has zero data_size"))?,
        tree.proof(index)?,
    ))
}

#[derive(Clone, Copy)]
struct BlockBounds {
    height: u64,
    block_hash: H256,
    start: u64,
    end: u64,
}

/// Same search as `BlockIndex::block_bounds_at_height_in_tx`, anchored on the
/// latest migrated height in this read transaction.
fn locate_block<T: DbTx>(
    tx: &T,
    ledger: DataLedger,
    chunk_offset: u64,
) -> eyre::Result<BlockBounds> {
    let anchor = block_index_latest_height(tx)?.ok_or(DeriveError::IndexEmpty)?;
    let anchor_item = block_index_item_by_height(tx, &anchor)?;
    let anchor_max = ledger_total(&anchor_item.ledgers, ledger)
        .ok_or_else(|| eyre!("ledger {ledger} is inactive at anchor height {anchor}"))?;
    if chunk_offset >= anchor_max {
        return Err(DeriveError::PastFrontier {
            chunk_offset,
            ledger,
            anchor_max,
            anchor,
        }
        .into());
    }

    let mut lo = 0_u64;
    let mut hi = anchor;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let item = block_index_item_by_height(tx, &mid)?;
        let total = ledger_total(&item.ledgers, ledger).unwrap_or(0);
        if chunk_offset < total {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }

    let found = block_index_item_by_height(tx, &lo)?;
    let end = ledger_total(&found.ledgers, ledger)
        .ok_or_else(|| eyre!("ledger {ledger} missing at height {lo}"))?;
    let start = if lo == 0 {
        0
    } else {
        let previous = block_index_item_by_height(tx, &(lo - 1))?;
        ledger_total(&previous.ledgers, ledger).unwrap_or(0)
    };
    Ok(BlockBounds {
        height: lo,
        block_hash: found.block_hash,
        start,
        end,
    })
}

fn ledger_total(ledgers: &[irys_types::LedgerIndexItem], ledger: DataLedger) -> Option<u64> {
    ledgers
        .iter()
        .find(|item| item.ledger == ledger)
        .map(|item| item.total_chunks)
}

fn assign_tx_index(
    headers: &[DataTransactionHeader],
    bounds: &BlockBounds,
    chunk_offset: u64,
    chunk_size: u64,
) -> eyre::Result<(usize, u64)> {
    // The proof verifies at a block-relative start. A stale previous index
    // still produces that start, and assigns the absolute offset to the wrong
    // tx. The span has to equal the tree's chunk total before any tx is chosen.
    let mut added = 0_u64;
    let mut widths = Vec::with_capacity(headers.len());
    for header in headers {
        let chunks = checked_tx_chunk_count(header.data_size, chunk_size)?;
        added = added
            .checked_add(chunks)
            .ok_or_else(|| eyre!("chunk cursor overflow"))?;
        widths.push(chunks);
    }
    require_span_matches_total(bounds, added)?;
    let mut cursor = bounds.start;
    for (index, chunks) in widths.into_iter().enumerate() {
        let next = cursor
            .checked_add(chunks)
            .ok_or_else(|| eyre!("chunk cursor overflow"))?;
        if chunks > 0 && chunk_offset >= cursor && chunk_offset < next {
            return Ok((index, cursor));
        }
        cursor = next;
    }
    eyre::bail!(
        "offset {chunk_offset} is inside height {} but not inside a tx",
        bounds.height
    )
}

fn require_span_matches_total(bounds: &BlockBounds, total: u64) -> eyre::Result<()> {
    let span = bounds
        .end
        .checked_sub(bounds.start)
        .ok_or_else(|| eyre!("ledger span underflow at height {}", bounds.height))?;
    eyre::ensure!(
        span == total,
        "index span {span} != tree total {total} at height {}",
        bounds.height
    );
    Ok(())
}

fn require_index_end(
    bounds: &BlockBounds,
    header: &irys_types::IrysBlockHeader,
    ledger: DataLedger,
) -> eyre::Result<()> {
    let header_total = header
        .data_ledgers
        .iter()
        .find(|item| item.ledger_id == ledger.get_id())
        .map(|item| item.total_chunks)
        .ok_or_else(|| eyre!("ledger {ledger} absent on the block header"))?;
    eyre::ensure!(
        bounds.end == header_total,
        "index end {} != header total {header_total} for {ledger} at height {}",
        bounds.end,
        bounds.height
    );
    Ok(())
}

fn spans_from_index(
    hashes: &[(u64, H256)],
    rows_by_height: &mut BTreeMap<u64, Vec<irys_types::LedgerIndexItem>>,
) -> eyre::Result<Vec<LedgerSpan>> {
    if hashes.is_empty() {
        eyre::ensure!(
            rows_by_height.is_empty(),
            "block index rows exist without migrated hashes"
        );
        return Ok(Vec::new());
    }
    let mut prev = [0_u64; DataLedger::ALL.len()];
    let mut spans = Vec::new();
    for (ordinal, (height, hash)) in hashes.iter().enumerate() {
        let expected = u64::try_from(ordinal).map_err(|_| eyre!("height ordinal exceeds u64"))?;
        eyre::ensure!(
            *height == expected,
            "block index height gap: expected {expected}, found {height}"
        );
        let rows = rows_by_height.remove(height).unwrap_or_default();
        for (slot, ledger) in DataLedger::ALL.iter().copied().enumerate() {
            let total = ledger_total(&rows, ledger).unwrap_or(0);
            eyre::ensure!(
                total >= prev[slot],
                "ledger {ledger} total shrank at height {height}"
            );
            if total > prev[slot] {
                spans.push(LedgerSpan {
                    ledger,
                    height: *height,
                    block_hash: *hash,
                    start: prev[slot],
                    end: total,
                });
            }
            prev[slot] = total;
        }
    }
    eyre::ensure!(
        rows_by_height.is_empty(),
        "block index has heights with no migrated hash"
    );
    Ok(spans)
}

struct BuiltPath {
    height: u64,
    block_hash: H256,
    ledger: DataLedger,
    tx_index: usize,
    tx_id: H256,
    tx_count: usize,
    data_root: H256,
    tx_root: H256,
    ledger_start: u64,
    tx_ledger_start: u64,
    tx_chunk_start: u64,
    data_size: u64,
    prefix_size: u64,
    metadata_format: u8,
    proof: TxRootProof,
}

fn finish(started: Instant, cpu_nanos: u64, built: BuiltPath) -> eyre::Result<DerivedTxPath> {
    let total = started.elapsed().as_nanos();
    let db_nanos = total.saturating_sub(u128::from(cpu_nanos));
    Ok(DerivedTxPath {
        height: built.height,
        block_hash: built.block_hash,
        ledger: built.ledger,
        tx_index: built.tx_index,
        tx_id: built.tx_id,
        tx_count: built.tx_count,
        data_root: built.data_root,
        tx_root: built.tx_root,
        ledger_start: built.ledger_start,
        tx_ledger_start: built.tx_ledger_start,
        tx_chunk_start: built.tx_chunk_start,
        data_size: built.data_size,
        prefix_size: built.prefix_size,
        metadata_format: built.metadata_format,
        proof: built.proof,
        db_nanos: fit_u64(db_nanos)?,
        cpu_nanos,
    })
}

/// Identity the miner stored for this offset. Schema v2 leaves the last three empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlacementCheck {
    pub data_commitment: DataCommitment,
    pub ledger: Option<u32>,
    pub block_height: Option<u64>,
    pub tx_index: Option<u32>,
}

/// The derived path must prove the same chunk the miner holds.
///
/// `chunk_data` is the miner's unpacked chunk data, `chunk_len` bytes.
/// `placement` is required on RocksDB v1. A mismatch is an error the caller drops.
pub fn cross_check_derived(
    derived: &DerivedTxPath,
    ledger_offset: u64,
    geometry: &Geometry,
    data_path: &[u8],
    chunk_data: &[u8],
    placement: Option<PlacementCheck>,
) -> eyre::Result<()> {
    // The same checks as `poa_is_valid`: the tx leaf covers the tx's chunk
    // range, and the data path opens exactly the chunk at this offset.
    let chunk_size = geometry.chunk_size();
    let expected_tx_ledger_start = derived
        .ledger_start
        .checked_add(derived.tx_chunk_start)
        .ok_or_else(|| eyre!("derived transaction ledger start overflows"))?;
    eyre::ensure!(
        derived.tx_ledger_start == expected_tx_ledger_start,
        "derived tx ledger start {} does not equal block ledger start {} plus tx chunk start {}",
        derived.tx_ledger_start,
        derived.ledger_start,
        derived.tx_chunk_start,
    );
    let chunk_index = ledger_offset
        .checked_sub(derived.tx_ledger_start)
        .and_then(|index| u32::try_from(index).ok())
        .ok_or_else(|| eyre!("ledger offset {ledger_offset} is not inside the derived tx"))?;
    let _chunk_range =
        expected_chunk_byte_range(TxChunkOffset(chunk_index), derived.data_size, chunk_size)
            .map_err(|error| {
                eyre!("derived tx path does not prove offset {ledger_offset}: {error}")
            })?;
    verify_tx_root_proof_at_offset(
        &NotedRoot::<TxRootDomain>::from_header(derived.tx_root.0),
        derived.tx_index,
        derived.tx_count,
        &NotedProof::<TxRootDomain>::from_database(derived.proof.proof.clone()),
        &TxRootEntry {
            ledger_id: derived.ledger.get_id(),
            tx_id: derived.tx_id.0,
            data_root: derived.data_root.0,
            data_size: derived.data_size,
            prefix_size: derived.prefix_size,
            metadata_format: derived.metadata_format,
            chunk_size,
        },
        derived.tx_chunk_start,
    )
    .map_err(|error| eyre!("derived tx path does not prove offset {ledger_offset}: {error}"))?;
    let derived_commitment =
        data_commitment(geometry, DataRoot(derived.data_root), derived.data_size);
    verify_data_chunk(
        geometry,
        derived_commitment,
        derived.data_size,
        TxChunkOffset(chunk_index),
        chunk_data,
        data_path,
    )
    .map_err(|error| {
        eyre!(
            "data_root mismatch: data path does not open chunk {chunk_index} under derived data commitment {derived_commitment}: {error}"
        )
    })?;
    let Some(placement) = placement else {
        return Ok(());
    };
    let tx_index = u32::try_from(derived.tx_index).map_err(|_| eyre!("tx index exceeds u32"))?;
    if placement.data_commitment != derived_commitment
        || placement.block_height != Some(derived.height)
        || placement.tx_index != Some(tx_index)
        || placement.ledger != Some(derived.ledger.get_id())
    {
        eyre::bail!(
            "placement mismatch: derived data commitment {} height {} tx_index {tx_index} ledger {}, placement data commitment {} height {:?} tx_index {:?} ledger {:?}",
            derived_commitment,
            derived.height,
            derived.ledger.get_id(),
            placement.data_commitment,
            placement.block_height,
            placement.tx_index,
            placement.ledger
        );
    }
    Ok(())
}

fn fit_nanos(duration: Duration) -> eyre::Result<u64> {
    fit_u64(duration.as_nanos())
}

fn fit_u64(value: u128) -> eyre::Result<u64> {
    u64::try_from(value).map_err(|_| eyre!("nanoseconds exceed u64"))
}

/// Pool for the tx-header prefetch. `threads` below 1 is raised to 1.
/// [`fetch_tx_headers`] still reads serially when the pool has one thread.
pub fn tx_path_derive_pool(threads: usize) -> eyre::Result<rayon::ThreadPool> {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads.max(1))
        .thread_name(|index| format!("tx-path-{index}"))
        .build()
        .map_err(|error| eyre!("tx path derive pool: {error}"))
}

/// Key one stored path by its transaction entry and wire bytes.
pub fn tx_path_hash(tx_entry_hash: H256, proof: &[u8]) -> H256 {
    let mut message = Vec::with_capacity(32 + proof.len());
    message.extend_from_slice(tx_entry_hash.as_bytes());
    message.extend_from_slice(proof);
    H256::from(hash_sha256(&message))
}

#[cfg(test)]
mod tests {
    use super::{
        TxPathBlockCache, build_tx_root_proof, consensus_is_behind, derive_tx_path_at_offset,
        derive_tx_path_at_offset_cached, derive_tx_path_synthetic, read_stored_tx_data_path,
        tx_header_schema, tx_path_hash,
    };
    use crate::db::IrysDatabaseExt as _;
    use crate::submodule::{SubmoduleIndex, SubmoduleStore as _};
    use crate::tables::ConsensusTables;
    use crate::{
        IrysDatabaseArgs as _, insert_block_header, insert_block_index_items_for_block,
        insert_tx_header, open_or_create_db,
    };
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::DataRoot;
    use irys_types::data_tree::Geometry;
    use irys_types::{
        DataLedger, DataTransactionHeader, DataTransactionLedger, H256, H256List, IrysBlockHeader,
        PartitionChunkOffset, TxChunkOffset, TxRootProof, expected_chunk_byte_range,
    };
    use reth_db::mdbx::DatabaseArguments;

    const TEST_CHUNK_SIZE: u64 = 32;

    fn hid(n: u64) -> H256 {
        let mut bytes = [0_u8; 32];
        bytes[..8].copy_from_slice(&n.to_be_bytes());
        H256::from(bytes)
    }

    fn tx_at(n: u64, size: u64) -> DataTransactionHeader {
        let mut header = DataTransactionHeader::default();
        header.id = hid(n);
        header.data_root = DataRoot(hid(n.saturating_add(100)));
        header.data_size = size;
        header
    }

    #[test]
    fn assign_tx_index_rejects_a_span_that_differs_from_the_tree_total() {
        let chunk_size = 32;
        let headers = vec![tx_at(1, 32), tx_at(2, 32)];
        // Two chunks end at ledger total 12. A previous index of 9 makes the
        // span 3. Offset 10 is inside that overlap: the stale walk would give
        // it to the second tx.
        let shifted = super::BlockBounds {
            height: 1,
            block_hash: hid(1),
            start: 9,
            end: 12,
        };
        let overlap = super::assign_tx_index(&headers, &shifted, 10, chunk_size)
            .expect_err("span 3 is not the tree total 2");
        assert!(overlap.to_string().contains("index span"), "{overlap}");
        assert!(!consensus_is_behind(&overlap), "{overlap}");

        let wide = super::BlockBounds {
            height: 1,
            block_hash: hid(1),
            start: 10,
            end: 14,
        };
        let wide_err = super::assign_tx_index(&headers, &wide, 10, chunk_size)
            .expect_err("span 4 is not the tree total 2");
        assert!(wide_err.to_string().contains("index span"), "{wide_err}");

        let exact = super::BlockBounds {
            height: 1,
            block_hash: hid(1),
            start: 10,
            end: 12,
        };
        assert_eq!(
            super::assign_tx_index(&headers, &exact, 10, chunk_size).expect("first"),
            (0, 10)
        );
        assert_eq!(
            super::assign_tx_index(&headers, &exact, 11, chunk_size).expect("second"),
            (1, 11)
        );
    }

    fn publish_chain(previous: u64, total: u64) -> (tempfile::TempDir, reth_db::DatabaseEnv) {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let txs = [tx_at(1, 32), tx_at(2, 32)];
        let blocks = [
            block_with(0, &[], previous, &[], 0),
            block_with(1, &txs, total, &[], 0),
        ];
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)?;
            for header in &txs {
                insert_tx_header(tx, header)?;
            }
            for block in &blocks {
                insert_block_header(tx, block)?;
                insert_block_index_items_for_block(tx, block)?;
            }
            Ok(())
        })
        .expect("write chain");
        (dir, db)
    }

    #[test]
    fn shifted_index_start_is_rejected_cached_and_uncached() {
        let (_dir, shifted) = publish_chain(9, 12);
        let uncached = derive_tx_path_at_offset(&shifted, DataLedger::Publish, 10, 32)
            .expect_err("uncached stale start");
        assert!(uncached.to_string().contains("index span"), "{uncached}");
        assert!(!consensus_is_behind(&uncached), "{uncached}");
        let mut cache = TxPathBlockCache::new();
        let cached =
            derive_tx_path_at_offset_cached(&shifted, &mut cache, DataLedger::Publish, 10, 32)
                .expect_err("cached stale start");
        assert!(cached.to_string().contains("index span"), "{cached}");

        let (_honest_dir, honest) = publish_chain(10, 12);
        for (offset, tx_index) in [(10_u64, 0_usize), (11, 1)] {
            let derived =
                derive_tx_path_at_offset(&honest, DataLedger::Publish, offset, 32).expect("derive");
            assert_eq!(derived.tx_index, tx_index, "offset {offset}");
            let mut cache = TxPathBlockCache::new();
            let derived = derive_tx_path_at_offset_cached(
                &honest,
                &mut cache,
                DataLedger::Publish,
                offset,
                32,
            )
            .expect("cached derive");
            assert_eq!(derived.tx_index, tx_index, "cached offset {offset}");
        }
    }

    #[test]
    fn index_end_must_match_the_header_total() {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let txs = [tx_at(1, 32), tx_at(2, 32)];
        // Index end 13 and start 11 keep a span of 2, equal to the tree.
        // The stored header total is 12.
        let mut indexed = block_with(1, &txs, 13, &[], 0);
        let genesis = block_with(0, &[], 11, &[], 0);
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)?;
            for header in &txs {
                insert_tx_header(tx, header)?;
            }
            insert_block_header(tx, &genesis)?;
            insert_block_index_items_for_block(tx, &genesis)?;
            insert_block_header(tx, &indexed)?;
            insert_block_index_items_for_block(tx, &indexed)?;
            indexed
                .data_ledgers
                .iter_mut()
                .find(|item| item.ledger_id == DataLedger::Publish.get_id())
                .expect("publish ledger")
                .total_chunks = 12;
            insert_block_header(tx, &indexed)?;
            Ok(())
        })
        .expect("write mismatched end");

        let uncached = derive_tx_path_at_offset(&db, DataLedger::Publish, 11, 32)
            .expect_err("index end differs");
        assert!(uncached.to_string().contains("index end"), "{uncached}");
        let mut cache = TxPathBlockCache::new();
        let cached = derive_tx_path_at_offset_cached(&db, &mut cache, DataLedger::Publish, 11, 32)
            .expect_err("cached index end differs");
        assert!(cached.to_string().contains("index end"), "{cached}");
    }

    /// Frontier skip is a typed error. The same words in another report are not.
    #[test]
    fn consensus_behind_is_typed_not_a_substring() {
        let decoy =
            eyre::eyre!("block header storage inconsistent: the previous header is missing");
        assert!(
            !consensus_is_behind(&decoy),
            "an unrelated missing-header report is a hard error"
        );
        let words = eyre::eyre!("offset 9 is past ledger publish frontier 4 at height 2");
        assert!(
            !consensus_is_behind(&words),
            "those words in a plain report are not a frontier skip"
        );

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");

        let empty =
            derive_tx_path_at_offset(&db, DataLedger::Publish, 0, 32).expect_err("empty index");
        assert!(
            consensus_is_behind(&empty),
            "an empty block index is behind: {empty}"
        );
        assert!(
            empty.to_string().contains("block index is empty"),
            "{empty}"
        );

        let block = block_with(0, &[], 4, &[], 0);
        let block_hash = block.block_hash;
        db.update_eyre(|tx| {
            insert_block_header(tx, &block)?;
            insert_block_index_items_for_block(tx, &block)?;
            Ok(())
        })
        .expect("write one block");

        let past = derive_tx_path_at_offset(&db, DataLedger::Publish, 5, 32)
            .expect_err("past the frontier");
        assert!(
            consensus_is_behind(&past),
            "an offset past the frontier is behind: {past}"
        );
        assert!(past.to_string().contains("is past ledger"), "{past}");

        let inactive = derive_tx_path_at_offset(&db, DataLedger::OneYear, 0, 32)
            .expect_err("ledger has no row");
        assert!(
            !consensus_is_behind(&inactive),
            "an inactive ledger is a hard error: {inactive}"
        );
        assert!(inactive.to_string().contains("inactive"), "{inactive}");

        db.update_eyre(|tx| {
            use crate::tables::IrysBlockHeaders;
            use reth_db::transaction::DbTxMut as _;
            tx.delete::<IrysBlockHeaders>(block_hash, None)?;
            Ok(())
        })
        .expect("drop the header");
        let missing = derive_tx_path_at_offset(&db, DataLedger::Publish, 0, 32)
            .expect_err("header row is gone");
        assert!(
            consensus_is_behind(&missing),
            "a missing block header is behind: {missing}"
        );
        assert!(missing.to_string().contains("block header"), "{missing}");
        assert!(missing.to_string().contains("missing"), "{missing}");
    }

    #[test]
    fn cross_check_accepts_the_miners_data_path_and_rejects_a_mismatch() {
        let chunk_size = 32_u64;
        let tree = irys_data_tree::DataTree::from_bytes(
            Geometry::TESTING,
            &vec![7_u8; chunk_size as usize],
        )
        .expect("data tree");
        let data_root = H256(*tree.data_root().as_bytes());
        let data_path = tree.chunk_proof(0).expect("chunk proof");
        let mut header = tx_at(1, chunk_size);
        header.data_root = DataRoot(data_root);
        let (tx_root, proof, _) = build_tx_root_proof(
            DataLedger::Publish.get_id(),
            std::slice::from_ref(&header),
            0,
            chunk_size,
        )
        .expect("tx path");
        let derived = super::DerivedTxPath {
            height: 4,
            block_hash: hid(4),
            ledger: DataLedger::Publish,
            tx_index: 0,
            tx_id: header.id,
            tx_count: 1,
            data_root,
            tx_root,
            ledger_start: 8,
            tx_ledger_start: 8,
            tx_chunk_start: 0,
            data_size: chunk_size,
            prefix_size: header.prefix_size,
            metadata_format: header.metadata_format,
            proof,
            db_nanos: 0,
            cpu_nanos: 0,
        };
        let placement = super::PlacementCheck {
            data_commitment: super::data_commitment(
                &Geometry::TESTING,
                DataRoot(data_root),
                chunk_size,
            ),
            ledger: Some(DataLedger::Publish.get_id()),
            block_height: Some(4),
            tx_index: Some(0),
        };
        let geometry = Geometry::TESTING;
        let chunk_data = vec![7_u8; chunk_size as usize];
        super::cross_check_derived(
            &derived,
            8,
            &geometry,
            &data_path,
            &chunk_data,
            Some(placement),
        )
        .expect("matching path");

        let mut inconsistent_start = derived.clone();
        inconsistent_start.tx_ledger_start += 1;
        let mismatch = super::cross_check_derived(
            &inconsistent_start,
            8,
            &geometry,
            &data_path,
            &chunk_data,
            Some(placement),
        )
        .expect_err("inconsistent transaction start");
        assert!(
            mismatch.to_string().contains("tx ledger start"),
            "{mismatch}"
        );

        let wrong = super::cross_check_derived(
            &derived,
            8,
            &geometry,
            &[1, 2, 3],
            &chunk_data,
            Some(placement),
        )
        .expect_err("bad data path");
        assert!(wrong.to_string().contains("data_root mismatch"), "{wrong}");
        // The drop counter label matches on this text.
        assert_eq!(
            irys_types::block_production::TxPathError::Failed(wrong.to_string()).metric_reason(),
            "data_root_mismatch"
        );

        let other_bytes = vec![8_u8; chunk_size as usize];
        let wrong_bytes = super::cross_check_derived(
            &derived,
            8,
            &geometry,
            &data_path,
            &other_bytes,
            Some(placement),
        )
        .expect_err("other chunk bytes");
        assert!(
            wrong_bytes.to_string().contains("data_root mismatch"),
            "{wrong_bytes}"
        );

        let moved = super::PlacementCheck {
            tx_index: Some(1),
            ..placement
        };
        let mismatch = super::cross_check_derived(
            &derived,
            8,
            &geometry,
            &data_path,
            &chunk_data,
            Some(moved),
        )
        .expect_err("placement");
        assert!(
            mismatch.to_string().contains("placement mismatch"),
            "{mismatch}"
        );

        // Same root under another data_size is another commitment.
        let other_size = super::PlacementCheck {
            data_commitment: super::data_commitment(&geometry, DataRoot(data_root), chunk_size * 2),
            ..placement
        };
        assert_ne!(other_size.data_commitment, placement.data_commitment);
        let mismatch = super::cross_check_derived(
            &derived,
            8,
            &geometry,
            &data_path,
            &chunk_data,
            Some(other_size),
        )
        .expect_err("same root, other size");
        assert!(
            mismatch.to_string().contains("placement mismatch"),
            "{mismatch}"
        );
    }

    fn headers_sized(count: usize) -> Vec<DataTransactionHeader> {
        (0..count)
            .map(|index| {
                let size = 1 + u64::try_from((index * 13) % 200).unwrap_or(1);
                tx_at(u64::try_from(index).unwrap_or(0).saturating_add(1), size)
            })
            .collect()
    }

    #[test]
    fn proof_at_matches_merklize_tx_root() {
        for count in 1..=64 {
            let headers = headers_sized(count);
            let (root, all) = DataTransactionLedger::merklize_tx_root(
                DataLedger::Publish.get_id(),
                &headers,
                TEST_CHUNK_SIZE,
            )
            .expect("tree");
            assert_eq!(all.len(), count);
            for index in 0..count {
                let (one_root, one, _) = build_tx_root_proof(
                    DataLedger::Publish.get_id(),
                    &headers,
                    index,
                    TEST_CHUNK_SIZE,
                )
                .expect("one proof");
                assert_eq!(one_root, root);
                assert_eq!(one, all[index], "count {count} index {index}");
            }
        }
    }

    /// Producer cross-check versus the validator's whole-chunk mapping.
    ///
    /// Every chunk of an honest layout passes both, however unaligned the txs
    /// before it. The proof bytes match `merklize_tx_root`, the addressed data
    /// chunk is the chunk `assign_tx_index` selected, and the miner prefix
    /// length equals the validator's chunk span.
    #[test]
    fn unaligned_offsets_agree_with_the_validator() {
        let chunk_size = 32_u64;
        let patterns: &[(&str, &[u64], u64, Option<&[bool]>)] = &[
            ("one-partial", &[40], 0, Some(&[true, true])),
            ("one-byte", &[1], 0, Some(&[true])),
            ("two-partial", &[40, 40], 0, Some(&[true, true, true, true])),
            (
                "three-odd",
                &[33, 33, 32],
                0,
                Some(&[true, true, true, true, true]),
            ),
            (
                "one-byte-then-chunk",
                &[1, 1, 32],
                0,
                Some(&[true, true, true]),
            ),
            ("mixed", &[32, 40, 32], 7, Some(&[true, true, true, true])),
            ("five-leaves", &[40, 32, 1, 64, 33], 3, None),
            ("four-widths", &[10, 20, 32, 31], 10, None),
        ];
        for &(name, sizes, start, expected) in patterns {
            agree_on_pattern(name, sizes, start, chunk_size, expected);
        }
    }

    fn agree_on_pattern(
        name: &str,
        sizes: &[u64],
        start: u64,
        chunk_size: u64,
        expected: Option<&[bool]>,
    ) {
        let mut headers = Vec::with_capacity(sizes.len());
        let mut chunk_total = 0_u64;
        for (index, &size) in sizes.iter().enumerate() {
            let mut header = tx_at(u64::try_from(index).unwrap_or(0).saturating_add(1), size);
            if size > 0 {
                let (data_root, _) = data_tree(size);
                header.data_root = DataRoot(data_root);
            }
            chunk_total = chunk_total.saturating_add(
                irys_types::checked_tx_chunk_count(size, chunk_size)
                    .expect("test chunk size is positive"),
            );
            headers.push(header);
        }
        let bounds = super::BlockBounds {
            height: 1,
            block_hash: hid(1),
            start,
            end: start.saturating_add(chunk_total),
        };
        let (merkle_root, merkle_proofs) = DataTransactionLedger::merklize_tx_root(
            DataLedger::Publish.get_id(),
            &headers,
            chunk_size,
        )
        .expect("tree");
        let mut accepted = Vec::new();
        for offset in start..bounds.end {
            let (tx_index, tx_start) =
                super::assign_tx_index(&headers, &bounds, offset, chunk_size)
                    .unwrap_or_else(|error| panic!("{name} offset {offset}: {error}"));
            let (tx_root, proof, block_total) =
                build_tx_root_proof(DataLedger::Publish.get_id(), &headers, tx_index, chunk_size)
                    .unwrap_or_else(|error| panic!("{name} offset {offset}: {error}"));
            assert_eq!(
                block_total, chunk_total,
                "{name} offset {offset} block total must equal the summed chunk count"
            );
            assert_eq!(tx_root, merkle_root, "{name} offset {offset} root");
            assert_eq!(
                proof.proof, merkle_proofs[tx_index].proof,
                "{name} offset {offset} proof bytes"
            );
            let local = usize::try_from(offset - tx_start).unwrap_or(usize::MAX);
            let size = headers[tx_index].data_size;
            let (data_root, data_proofs) = data_tree(size);
            assert_eq!(headers[tx_index].data_root, DataRoot(data_root));
            let data_path = &data_proofs[local];
            let derived = derived_for(
                &headers, tx_index, &proof, tx_root, data_root, start, tx_start,
            );
            let geometry = Geometry::TESTING;
            assert_eq!(geometry.chunk_size(), chunk_size);
            let chunk_range =
                expected_chunk_byte_range(TxChunkOffset::from(offset - tx_start), size, chunk_size)
                    .expect("chunk range");
            // `data_tree` fills every byte with 0x5A.
            let chunk_data = vec![0x5A_u8; (chunk_range.1 - chunk_range.0) as usize];
            let cross = super::cross_check_derived(
                &derived,
                offset,
                &geometry,
                data_path,
                &chunk_data,
                None,
            );
            // The validator checks the same transaction chunk range, then
            // checks chunk `local` against the derived data commitment.
            let block_chunk_start =
                super::tx_chunk_start(&headers, tx_index, chunk_size).expect("chunk start");
            let validator = super::verify_tx_root_proof_at_offset(
                &super::NotedRoot::<super::TxRootDomain>::from_header(tx_root.0),
                tx_index,
                headers.len(),
                &super::NotedProof::<super::TxRootDomain>::from_database(proof.proof.clone()),
                &DataTransactionLedger::tx_root_entry(
                    DataLedger::Publish.get_id(),
                    &headers[tx_index],
                    chunk_size,
                ),
                block_chunk_start,
            )
            .map_err(eyre::Report::new)
            .and_then(|_| {
                let derived_commitment = irys_data_tree::data_commitment(
                    &geometry,
                    &irys_data_tree::DataRoot::from(derived.data_root.0),
                    derived.data_size,
                );
                irys_data_tree::verify_chunk(
                    &geometry,
                    &derived_commitment,
                    derived.data_size,
                    u32::try_from(local)?,
                    &chunk_data,
                    &irys_data_tree::DataPath::from_database(data_path.clone()),
                )?;
                Ok(())
            });
            match (cross, validator) {
                (Ok(()), Ok(())) => {
                    // The miner unpacks `chunk_len` bytes for this chunk.
                    let miner_length = geometry
                        .chunk_len(size, u32::try_from(local).expect("chunk index"))
                        .expect("chunk length");
                    assert_eq!(
                        miner_length,
                        chunk_range.1 - chunk_range.0,
                        "{name} offset {offset} miner chunk length"
                    );
                    accepted.push(true);
                }
                (Err(cross_error), Err(_)) => {
                    let text = cross_error.to_string();
                    assert!(
                        text.contains("does not prove offset")
                            || text.contains("data_root mismatch")
                            || text.contains("range does not"),
                        "{name} offset {offset}: {text}"
                    );
                    accepted.push(false);
                }
                (Ok(()), Err(error)) => {
                    panic!("{name} offset {offset}: cross ok, validator {error}")
                }
                (Err(error), Ok(_)) => {
                    panic!("{name} offset {offset}: validator ok, cross {error}")
                }
            }
        }
        if let Some(expected) = expected {
            assert_eq!(accepted, expected, "{name}");
        }
    }

    /// The v2 data tree of `size` bytes of 0x5A under the testing geometry:
    /// its root and every chunk proof.
    fn data_tree(size: u64) -> (H256, Vec<Vec<u8>>) {
        let bytes = vec![0x5A_u8; usize::try_from(size).unwrap_or(0)];
        let tree =
            irys_data_tree::DataTree::from_bytes(Geometry::TESTING, &bytes).expect("data tree");
        let proofs = (0..tree.chunk_count())
            .map(|chunk_index| {
                tree.chunk_proof(chunk_index)
                    .expect("chunk proof")
                    .into_bytes()
            })
            .collect();
        (H256(*tree.data_root().as_bytes()), proofs)
    }

    fn derived_for(
        headers: &[DataTransactionHeader],
        tx_index: usize,
        proof: &TxRootProof,
        tx_root: H256,
        data_root: H256,
        ledger_start: u64,
        tx_ledger_start: u64,
    ) -> super::DerivedTxPath {
        super::DerivedTxPath {
            height: 1,
            block_hash: hid(1),
            ledger: DataLedger::Publish,
            tx_index,
            tx_id: headers[tx_index].id,
            tx_count: headers.len(),
            data_root,
            tx_root,
            ledger_start,
            tx_ledger_start,
            tx_chunk_start: super::tx_chunk_start(headers, tx_index, TEST_CHUNK_SIZE)
                .expect("chunk start"),
            data_size: headers[tx_index].data_size,
            prefix_size: headers[tx_index].prefix_size,
            metadata_format: headers[tx_index].metadata_format,
            proof: proof.clone(),
            db_nanos: 0,
            cpu_nanos: 0,
        }
    }

    fn set_ledger(
        block: &mut IrysBlockHeader,
        ledger: DataLedger,
        txs: &[DataTransactionHeader],
        total: u64,
    ) {
        let (root, _) =
            DataTransactionLedger::merklize_tx_root(ledger.get_id(), txs, TEST_CHUNK_SIZE)
                .expect("fixture tree");
        let slot = block
            .data_ledgers
            .iter_mut()
            .find(|item| item.ledger_id == ledger.get_id())
            .expect("mock header has the ledger");
        slot.tx_ids = H256List(txs.iter().map(|header| header.id).collect());
        slot.tx_root = root;
        slot.total_chunks = total;
    }

    fn block_with(
        height: u64,
        publish: &[DataTransactionHeader],
        publish_total: u64,
        submit: &[DataTransactionHeader],
        submit_total: u64,
    ) -> IrysBlockHeader {
        let mut block = IrysBlockHeader::new_mock_header();
        block.height = height;
        block.block_hash = hid(height.saturating_add(1));
        set_ledger(&mut block, DataLedger::Publish, publish, publish_total);
        set_ledger(&mut block, DataLedger::Submit, submit, submit_total);
        block
    }

    #[test]
    fn derive_matches_merklize_and_maps_offsets() {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");

        let publish_0 = tx_at(1, 32);
        let publish_1 = tx_at(2, 64);
        let publish_2 = tx_at(3, 32);
        let submit_0 = tx_at(4, 32);
        let publish_3 = tx_at(5, 32);
        let publish_h1 = [publish_0.clone(), publish_1.clone(), publish_2.clone()];
        let blocks = [
            block_with(0, &[], 0, &[], 0),
            block_with(1, &publish_h1, 4, std::slice::from_ref(&submit_0), 1),
            block_with(2, std::slice::from_ref(&publish_3), 5, &[], 1),
        ];
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)?;
            for header in [&publish_0, &publish_1, &publish_2, &submit_0, &publish_3] {
                insert_tx_header(tx, header)?;
            }
            for block in &blocks {
                insert_block_header(tx, block)?;
                insert_block_index_items_for_block(tx, block)?;
            }
            Ok(())
        })
        .expect("write chain");

        let spans = super::collect_data_spans(&db).expect("spans");
        assert!(spans.iter().any(|span| {
            span.ledger == DataLedger::Publish
                && span.height == 1
                && span.start == 0
                && span.end == 4
        }));
        assert!(spans.iter().any(|span| {
            span.ledger == DataLedger::Publish
                && span.height == 2
                && span.start == 4
                && span.end == 5
        }));
        assert!(spans.iter().any(|span| {
            span.ledger == DataLedger::Submit
                && span.height == 1
                && span.start == 0
                && span.end == 1
        }));

        let cases = [
            (DataLedger::Publish, 0, 1, 0),
            (DataLedger::Publish, 2, 1, 1),
            (DataLedger::Publish, 3, 1, 2),
            (DataLedger::Publish, 4, 2, 0),
            (DataLedger::Submit, 0, 1, 0),
        ];
        for (ledger, offset, height, tx_index) in cases {
            let derived = derive_tx_path_at_offset(&db, ledger, offset, 32).expect("derive");
            assert_eq!(derived.height, height, "offset {offset}");
            assert_eq!(derived.tx_index, tx_index, "offset {offset}");
            let txs: Vec<DataTransactionHeader> = if ledger == DataLedger::Submit {
                vec![submit_0.clone()]
            } else if height == 1 {
                publish_h1.to_vec()
            } else {
                vec![publish_3.clone()]
            };
            let (_, proofs) =
                DataTransactionLedger::merklize_tx_root(ledger.get_id(), &txs, TEST_CHUNK_SIZE)
                    .expect("tree");
            assert_eq!(derived.proof, proofs[tx_index]);
            assert_eq!(derived.tx_root, proofs_root(ledger, &txs));
        }

        let past = derive_tx_path_at_offset(&db, DataLedger::Publish, 5, 32);
        assert!(past.is_err());
        // The index span counts chunks at the chain chunk size. A larger size
        // changes those counts, so the span is no longer the tree total.
        let wrong_geometry = derive_tx_path_at_offset(&db, DataLedger::Publish, 0, 64)
            .expect_err("a different chunk size changes the tree total");
        assert!(
            wrong_geometry.to_string().contains("index span"),
            "{wrong_geometry}"
        );
    }

    fn proofs_root(ledger: DataLedger, txs: &[DataTransactionHeader]) -> H256 {
        DataTransactionLedger::merklize_tx_root(ledger.get_id(), txs, TEST_CHUNK_SIZE)
            .expect("tree")
            .0
    }

    #[test]
    // MDBX-SUBMODULE-INDEX: delete this test. It stores a tx path in an MDBX submodule index. RocksDB v1 derives the path and does not store it.
    fn stored_tx_path_matches_merklize_bytes() {
        // These two writes are what migration commits for the tx path. The
        // data-path rows are what the body worker adds before mining's read
        // returns both paths.
        let headers = [tx_at(1, 32), tx_at(2, 64), tx_at(3, 32)];
        let (_, proofs) = DataTransactionLedger::merklize_tx_root(
            DataLedger::Publish.get_id(),
            &headers,
            TEST_CHUNK_SIZE,
        )
        .expect("tree");
        let (root, derived, _) =
            build_tx_root_proof(DataLedger::Publish.get_id(), &headers, 1, TEST_CHUNK_SIZE)
                .expect("proof");
        assert_eq!(root, proofs_root(DataLedger::Publish, &headers));
        assert_eq!(derived, proofs[1]);

        let dir = TempDirBuilder::new().build();
        let index_dir = dir.path().join("submodule-db.copy");
        std::fs::create_dir_all(&index_dir).expect("index dir");
        let index = SubmoduleIndex::open_mdbx(
            &index_dir,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open index");
        let path_hash = tx_path_hash(
            DataTransactionLedger::tx_entry_hash(DataLedger::Publish.get_id(), &headers[1]),
            &proofs[1].proof,
        );
        let start = PartitionChunkOffset(1);
        let end = PartitionChunkOffset(2);
        index
            .update(|write| {
                write.add_full_tx_path(path_hash, proofs[1].proof.clone())?;
                write.add_tx_path_hash_to_offset_range(start, end, Some(path_hash))?;
                Ok(())
            })
            .expect("write tx path");

        let stored = index
            .view(|read| read.get_tx_path_by_offset(start))
            .expect("read")
            .expect("interval hit");
        assert_eq!(stored, proofs[1].proof);
        let missing = read_stored_tx_data_path(&index, start).expect("mining read");
        assert!(missing.0.is_none());
        assert!(missing.1.is_none());

        let data_path = vec![7_u8, 8, 9];
        let data_hash = H256::from(irys_types::hash_sha256(&data_path));
        index
            .update(|write| {
                write.add_full_data_path(start, data_path.clone())?;
                write.add_data_path_hash_to_offset_index(start, Some(data_hash))?;
                Ok(())
            })
            .expect("write data path");
        let (tx_path, data) = read_stored_tx_data_path(&index, start).expect("mining read");
        assert_eq!(tx_path.expect("tx path"), proofs[1].proof);
        assert_eq!(data.expect("data path"), data_path);
    }

    #[test]
    fn distinct_single_tx_paths_have_distinct_keys_and_are_both_readable() {
        let first = tx_at(1, TEST_CHUNK_SIZE);
        let second = tx_at(2, TEST_CHUNK_SIZE);
        let ledger_id = DataLedger::Publish.get_id();
        let (_, first_proofs) = DataTransactionLedger::merklize_tx_root(
            ledger_id,
            std::slice::from_ref(&first),
            TEST_CHUNK_SIZE,
        )
        .expect("first tree");
        let (_, second_proofs) = DataTransactionLedger::merklize_tx_root(
            ledger_id,
            std::slice::from_ref(&second),
            TEST_CHUNK_SIZE,
        )
        .expect("second tree");
        let first_path = &first_proofs[0].proof;
        let second_path = &second_proofs[0].proof;
        // A one-leaf noted proof contains the entry hash, so two entries differ.
        assert_ne!(first_path, second_path);

        let first_key = tx_path_hash(
            DataTransactionLedger::tx_entry_hash(ledger_id, &first),
            first_path,
        );
        let second_key = tx_path_hash(
            DataTransactionLedger::tx_entry_hash(ledger_id, &second),
            second_path,
        );
        assert_ne!(first_key, second_key);

        let dir = TempDirBuilder::new().build();
        let index = SubmoduleIndex::open_mdbx(
            dir.path().join("submodule-db.copy"),
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open index");
        index
            .update(|write| {
                write.add_full_tx_path(first_key, first_path.clone())?;
                write.add_full_tx_path(second_key, second_path.clone())?;
                Ok(())
            })
            .expect("write both paths");

        assert_eq!(
            index
                .view(|read| read.get_full_tx_path(first_key))
                .expect("read first"),
            Some(first_path.clone())
        );
        assert_eq!(
            index
                .view(|read| read.get_full_tx_path(second_key))
                .expect("read second"),
            Some(second_path.clone())
        );
    }

    #[test]
    fn parallel_header_fetch_matches_serial_order() {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let headers: Vec<_> = (1..=37).map(|id| tx_at(id, 32)).collect();
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)?;
            for header in &headers {
                insert_tx_header(tx, header)?;
            }
            Ok(())
        })
        .expect("write headers");
        let ids: Vec<_> = headers.iter().map(|header| header.id).collect();
        let serial = super::fetch_tx_headers(&db, &ids, None).expect("serial");
        for threads in [2, 4, 8, 64] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()
                .expect("pool");
            let parallel = super::fetch_tx_headers(&db, &ids, Some(&pool)).expect("parallel");
            assert_eq!(
                parallel.iter().map(|h| h.id).collect::<Vec<_>>(),
                serial.iter().map(|h| h.id).collect::<Vec<_>>(),
                "threads={threads}"
            );
        }
    }

    #[test]
    fn tx_header_schema_does_not_treat_v3_to_v6_as_one_layout() {
        for version in [None, Some(0), Some(1), Some(2)] {
            let schema = tx_header_schema(version);
            assert!(!schema.readable);
            assert!(
                schema.message.contains("metadata_format"),
                "{}",
                schema.message
            );
            assert!(
                schema.message.contains("bundle_format"),
                "{}",
                schema.message
            );
            assert!(
                !schema.message.contains("should already read"),
                "{}",
                schema.message
            );
        }
        for version in [3, 4, 5] {
            let schema = tx_header_schema(Some(version));
            assert!(!schema.readable, "V{version}");
            assert!(
                schema.message.contains("not the current"),
                "{}",
                schema.message
            );
            assert!(
                schema.message.contains("V3, V4, or V5"),
                "{}",
                schema.message
            );
        }
        let v6 = tx_header_schema(Some(6));
        assert!(!v6.readable);
        assert!(v6.message.contains("prefix_hash"), "{}", v6.message);
        assert!(v6.message.contains("not the current"), "{}", v6.message);
        let previous = tx_header_schema(Some(7));
        assert!(previous.readable);
        assert!(
            previous.message.contains("previous row layout"),
            "{}",
            previous.message
        );
        let current = tx_header_schema(Some(8));
        assert!(current.readable);
        assert!(
            current.message.contains("current stamp"),
            "{}",
            current.message
        );
        let newer = tx_header_schema(Some(9));
        assert!(!newer.readable);
        assert!(newer.message.contains("newer"), "{}", newer.message);
    }

    #[test]
    fn offline_tool_refuses_populated_old_headers_and_reads_current_ones() {
        fn open() -> (
            irys_testing_utils::utils::tempfile::TempDir,
            reth_db::DatabaseEnv,
        ) {
            let dir = TempDirBuilder::new().build();
            let db = open_or_create_db(
                dir.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().expect("testing args"),
            )
            .expect("open db");
            (dir, db)
        }

        let (_empty_dir, empty) = open();
        empty
            .update_eyre(|tx| {
                crate::set_database_schema_version(tx, irys_types::DatabaseVersion::V3)?;
                Ok(())
            })
            .expect("stamp empty V3");
        super::ensure_offline_consensus_headers(&empty).expect("empty V3 has no header bytes");

        let (_old_dir, old) = open();
        old.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::V3)?;
            insert_tx_header(tx, &tx_at(1, 32))?;
            Ok(())
        })
        .expect("stamp populated V3");
        let err = super::ensure_offline_consensus_headers(&old).expect_err("populated V3");
        assert!(err.to_string().contains("data transactions"), "{err}");

        let (_current_dir, current) = open();
        current
            .update_eyre(|tx| {
                crate::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)?;
                insert_tx_header(tx, &tx_at(2, 32))?;
                Ok(())
            })
            .expect("stamp current");
        super::ensure_offline_consensus_headers(&current).expect("current layout");

        let (_v6_empty_dir, v6_empty) = open();
        v6_empty
            .update_eyre(|tx| {
                crate::set_database_schema_version(tx, irys_types::DatabaseVersion::V6)?;
                Ok(())
            })
            .expect("stamp empty V6");
        super::ensure_offline_consensus_headers(&v6_empty).expect("empty V6 has no header bytes");

        let (_v6_dir, v6) = open();
        v6.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::V6)?;
            insert_tx_header(tx, &tx_at(3, 32))?;
            Ok(())
        })
        .expect("stamp populated V6");
        let v6_err = super::ensure_offline_consensus_headers(&v6).expect_err("populated V6");
        assert!(v6_err.to_string().contains("data transactions"), "{v6_err}");

        let (_ancient_dir, ancient) = open();
        ancient
            .update_eyre(|tx| {
                crate::set_database_schema_version(tx, irys_types::DatabaseVersion::V2)?;
                Ok(())
            })
            .expect("stamp V2");
        let ancient_err = super::ensure_offline_consensus_headers(&ancient).expect_err("V2");
        assert!(
            ancient_err.to_string().contains("metadata_format"),
            "{ancient_err}"
        );
    }

    #[test]
    fn typed_header_reads_refuse_populated_v6_in_the_same_transaction() {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let header = tx_at(7, 32);
        let genesis = block_with(0, &[], 0, &[], 0);
        let block = block_with(1, std::slice::from_ref(&header), 1, &[], 0);
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::V6)?;
            insert_tx_header(tx, &header)?;
            for block in [&genesis, &block] {
                insert_block_header(tx, block)?;
                insert_block_index_items_for_block(tx, block)?;
            }
            Ok(())
        })
        .expect("stamp populated V6");

        let fetched = super::fetch_tx_headers(&db, &[header.id], None)
            .expect_err("a typed header read must refuse a V6 store that holds a data transaction");
        assert!(
            fetched.to_string().contains("data transaction"),
            "{fetched}"
        );
        let derived = derive_tx_path_at_offset(&db, DataLedger::Publish, 0, TEST_CHUNK_SIZE)
            .expect_err("derive must refuse the same V6 store inside its header read");
        assert!(
            derived.to_string().contains("data transaction"),
            "{derived}"
        );
    }

    fn put_legacy_header<T>(
        tx: &impl reth_db_api::transaction::DbTxMut,
        key: T::Key,
        value: &impl irys_types::Compact,
    ) -> eyre::Result<()>
    where
        T: reth_db::table::Table,
        T::Key: Clone,
    {
        use reth_db_api::tables::{RawKey, RawTable, RawValue};

        let mut bytes = Vec::new();
        irys_types::Compact::to_compact(value, &mut bytes);
        tx.put::<RawTable<T>>(RawKey::new(key), RawValue::from_vec(bytes))?;
        Ok(())
    }

    #[test]
    fn v7_fixture_derives_the_same_path_serially_and_in_parallel() -> eyre::Result<()> {
        use crate::tables::{IrysBlockHeaders, IrysDataTxHeaders};

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let txs = [tx_at(1, 32), tx_at(2, 32)];
        let blocks = [
            block_with(0, &[], 0, &[], 0),
            block_with(1, &txs, 2, &[], 0),
        ];
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::V7)?;
            for header in &txs {
                put_legacy_header::<IrysDataTxHeaders>(tx, header.id, header)?;
            }
            for block in &blocks {
                put_legacy_header::<IrysBlockHeaders>(tx, block.block_hash, block)?;
                insert_block_index_items_for_block(tx, block)?;
            }
            Ok(())
        })?;

        super::ensure_offline_consensus_headers(&db)?;
        let serial = derive_tx_path_at_offset(&db, DataLedger::Publish, 0, TEST_CHUNK_SIZE)?;
        let pool = super::tx_path_derive_pool(2)?;
        let parallel = super::derive_tx_path_at_offset_with(
            &db,
            DataLedger::Publish,
            0,
            TEST_CHUNK_SIZE,
            Some(&pool),
        )?;
        assert_eq!(serial.tx_id, txs[0].id);
        assert_eq!(parallel.tx_id, serial.tx_id);
        assert_eq!(parallel.tx_root, serial.tx_root);
        assert_eq!(parallel.proof, serial.proof);
        assert_eq!(parallel.data_root, serial.data_root);
        assert_eq!(parallel.height, serial.height);
        Ok(())
    }

    #[test]
    fn parallel_reads_of_several_blocks_scan_the_tables_once() -> eyre::Result<()> {
        use crate::tables::{IrysBlockHeaders, IrysDataTxHeaders};

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let mut blocks = vec![block_with(0, &[], 0, &[], 0)];
        let mut txs = Vec::new();
        for height in 1..=3 {
            let pair = [tx_at(height * 10, 32), tx_at(height * 10 + 1, 32)];
            let total = height * 2;
            blocks.push(block_with(height, &pair, total, &[], 0));
            txs.extend(pair);
        }
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::V7)?;
            for header in &txs {
                put_legacy_header::<IrysDataTxHeaders>(tx, header.id, header)?;
            }
            for block in &blocks {
                put_legacy_header::<IrysBlockHeaders>(tx, block.block_hash, block)?;
                insert_block_index_items_for_block(tx, block)?;
            }
            Ok(())
        })?;

        crate::migration::reset_full_consensus_scans(&db);
        super::ensure_offline_consensus_headers(&db)?;
        assert_eq!(crate::migration::full_consensus_scans(&db), 1);
        let pool = super::tx_path_derive_pool(2)?;
        for height in 1..=3 {
            let offset = (u64::try_from(height)? - 1) * 2;
            super::derive_tx_path_at_offset_with(
                &db,
                DataLedger::Publish,
                offset,
                TEST_CHUNK_SIZE,
                Some(&pool),
            )?;
        }
        assert_eq!(
            crate::migration::full_consensus_scans(&db),
            1,
            "each read must check its own rows"
        );
        Ok(())
    }

    #[test]
    fn unknown_stamp_is_refused_before_the_empty_table_check() {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        db.update_eyre(|tx| {
            use crate::metadata::MetadataKey;
            use crate::tables::Metadata;
            use reth_db::transaction::DbTxMut as _;
            tx.put::<Metadata>(MetadataKey::DBSchemaVersion, 9_u32.to_le_bytes().to_vec())?;
            Ok(())
        })
        .expect("stamp 9");
        let error = super::fetch_tx_headers(&db, &[], None)
            .expect_err("an unknown stamp is refused even when the table is empty");
        assert!(error.to_string().contains("newer"), "{error}");
    }

    #[test]
    fn unstamped_data_transactions_are_refused() {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let header = tx_at(1, 32);
        db.update_eyre(|tx| {
            insert_tx_header(tx, &header)?;
            Ok(())
        })
        .expect("write an unstamped data transaction");
        let error = super::fetch_tx_headers(&db, &[header.id], None)
            .expect_err("data without a stamp is refused");
        assert!(error.to_string().contains("unstamped"), "{error}");
    }

    #[test]
    fn synthetic_refuses_a_tagged_v7_block_and_accepts_it_under_v8() {
        use crate::tables::IrysBlockHeaders;
        use reth_db::transaction::DbTxMut as _;
        use reth_db_api::tables::{RawKey, RawTable, RawValue};

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let header = tx_at(1, 32);
        let block = block_with(1, &[], 0, &[], 0);
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::V7)?;
            put_legacy_header::<crate::tables::IrysDataTxHeaders>(tx, header.id, &header)?;
            put_legacy_header::<IrysBlockHeaders>(tx, block.block_hash, &block)?;
            Ok(())
        })
        .expect("seed a legacy V7 block");

        crate::migration::reset_full_consensus_scans(&db);
        super::ensure_offline_consensus_headers(&db).expect("a legacy V7 store opens");
        assert_eq!(crate::migration::full_consensus_scans(&db), 1);

        let tagged = crate::compact_row::encode_block(&block).expect("tag the block");
        assert_eq!(tagged[0] & 0x80, 0x80);
        db.update_eyre(|tx| {
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(block.block_hash),
                RawValue::from_vec(tagged),
            )?;
            Ok(())
        })
        .expect("replace the V7 block with a tagged row");

        let rejected =
            derive_tx_path_synthetic(&db, &[header.id], &block.block_hash, 0, TEST_CHUNK_SIZE)
                .expect_err("V7 synthetic derive must reject a tagged block");
        assert!(
            rejected.to_string().contains("IrysBlockHeaders"),
            "{rejected}"
        );
        assert!(
            rejected.to_string().contains("new storage tag"),
            "{rejected}"
        );
        assert_eq!(crate::migration::full_consensus_scans(&db), 1);

        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)?;
            Ok(())
        })
        .expect("stamp V8");
        derive_tx_path_synthetic(&db, &[header.id], &block.block_hash, 0, TEST_CHUNK_SIZE)
            .expect("V8 synthetic derive accepts the tagged block");
        assert_eq!(crate::migration::full_consensus_scans(&db), 1);
    }

    /// A stamp this binary does not know is refused before the empty-table
    /// shortcut. An empty future store has no rows to decode, and it is still
    /// not this binary's layout.
    #[test]
    fn typed_header_read_refuses_a_future_stamp_with_no_rows() {
        use crate::metadata::MetadataKey;
        use crate::tables::Metadata;
        use reth_db::transaction::DbTxMut as _;

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let future = u32::from(irys_types::DatabaseVersion::CURRENT) + 1;
        db.update_eyre(|tx| {
            tx.put::<Metadata>(MetadataKey::DBSchemaVersion, future.to_le_bytes().to_vec())?;
            Ok(())
        })
        .expect("stamp a future schema with no data transactions");

        let err = super::fetch_tx_headers(&db, &[], None)
            .expect_err("a future stamp is refused even when the tx table is empty");
        assert!(err.to_string().contains("newer"), "{err}");
    }

    #[test]
    fn synthetic_skips_block_tx_root() {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let headers = [tx_at(1, 32), tx_at(2, 40), tx_at(3, 10)];
        let mut block = block_with(1, &[], 0, &[], 0);
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)?;
            for header in &headers {
                insert_tx_header(tx, header)?;
            }
            insert_block_header(tx, &block)?;
            insert_block_index_items_for_block(tx, &block)?;
            Ok(())
        })
        .expect("write");

        let ids = [headers[0].id, headers[1].id, headers[2].id];
        let derived = derive_tx_path_synthetic(&db, &ids, &block.block_hash, 1, TEST_CHUNK_SIZE)
            .expect("synthetic");
        let expected_tx_ledger_start = derived
            .ledger_start
            .checked_add(derived.tx_chunk_start)
            .expect("synthetic tx ledger start");
        assert_eq!(
            derived.tx_ledger_start, expected_tx_ledger_start,
            "later leaf ledger start must be the block start plus the tx chunk start"
        );
        let (_, proofs) = DataTransactionLedger::merklize_tx_root(
            DataLedger::Publish.get_id(),
            &headers,
            TEST_CHUNK_SIZE,
        )
        .expect("tree");
        assert_eq!(derived.proof, proofs[1]);
        assert_ne!(derived.tx_root, block.data_ledgers[0].tx_root);

        let zero_chunk_size =
            derive_tx_path_synthetic(&db, &ids, &block.block_hash, 0, 0).unwrap_err();
        assert!(
            zero_chunk_size.to_string().contains("chunk_size"),
            "{zero_chunk_size}"
        );

        block.block_hash = hid(99);
        let missing = derive_tx_path_synthetic(&db, &ids, &block.block_hash, 0, TEST_CHUNK_SIZE);
        assert!(missing.is_err());
    }

    #[test]
    // MDBX-SUBMODULE-INDEX: delete this test. It stores a tx path in an MDBX submodule index. The derive against the consensus database stays.
    fn derived_equals_stored_equals_merklize() {
        let headers = [tx_at(1, 32), tx_at(2, 64), tx_at(3, 32)];
        let (root, proofs) = DataTransactionLedger::merklize_tx_root(
            DataLedger::Publish.get_id(),
            &headers,
            TEST_CHUNK_SIZE,
        )
        .expect("tree");
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let blocks = [
            block_with(0, &[], 0, &[], 0),
            block_with(1, &headers, 4, &[], 0),
        ];
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)?;
            for header in &headers {
                insert_tx_header(tx, header)?;
            }
            for block in &blocks {
                insert_block_header(tx, block)?;
                insert_block_index_items_for_block(tx, block)?;
            }
            Ok(())
        })
        .expect("write chain");

        let index_dir = dir.path().join("submodule-db.copy");
        std::fs::create_dir_all(&index_dir).expect("index dir");
        let index = SubmoduleIndex::open_mdbx(
            &index_dir,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open index");
        let start = PartitionChunkOffset(1);
        let path_hash = tx_path_hash(
            DataTransactionLedger::tx_entry_hash(DataLedger::Publish.get_id(), &headers[1]),
            &proofs[1].proof,
        );
        let data_path = vec![7_u8, 8, 9];
        let data_hash = H256::from(irys_types::hash_sha256(&data_path));
        index
            .update(|write| {
                write.add_full_tx_path(path_hash, proofs[1].proof.clone())?;
                write.add_tx_path_hash_to_offset_range(start, start, Some(path_hash))?;
                write.add_full_data_path(start, data_path)?;
                write.add_data_path_hash_to_offset_index(start, Some(data_hash))?;
                Ok(())
            })
            .expect("write stored path");

        let derived = derive_tx_path_at_offset(&db, DataLedger::Publish, 1, 32).expect("derive");
        let (stored, _) = read_stored_tx_data_path(&index, start).expect("stored");
        assert_eq!(derived.tx_root, root);
        assert_eq!(derived.proof.proof, proofs[1].proof);
        assert_eq!(stored.expect("stored tx path"), proofs[1].proof);
    }

    #[test]
    fn derive_span_records_db_and_cpu() {
        let header = tx_at(1, 32);
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        let blocks = [
            block_with(0, &[], 0, &[], 0),
            block_with(1, std::slice::from_ref(&header), 1, &[], 0),
        ];
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)?;
            insert_tx_header(tx, &header)?;
            for block in &blocks {
                insert_block_header(tx, block)?;
                insert_block_index_items_for_block(tx, block)?;
            }
            Ok(())
        })
        .expect("write chain");

        let seen = SpanCapture::default();
        tracing::subscriber::with_default(seen.clone(), || {
            derive_tx_path_at_offset(&db, DataLedger::Publish, 0, 32).expect("derive");
        });
        let names = seen.names.lock().expect("names");
        assert!(
            names.iter().any(|name| name == "tx_path.derive"),
            "{names:?}"
        );
        assert!(seen.db_nanos.lock().expect("db").is_some());
        assert!(seen.cpu_nanos.lock().expect("cpu").is_some());
    }

    #[derive(Clone, Default)]
    struct SpanCapture {
        names: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        db_nanos: std::sync::Arc<std::sync::Mutex<Option<u64>>>,
        cpu_nanos: std::sync::Arc<std::sync::Mutex<Option<u64>>>,
    }

    impl tracing::Subscriber for SpanCapture {
        fn enabled(&self, _metadata: &tracing::Metadata<'_>) -> bool {
            true
        }

        fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            self.names
                .lock()
                .expect("names")
                .push(span.metadata().name().to_owned());
            tracing::span::Id::from_u64(1)
        }

        fn record(&self, _span: &tracing::span::Id, values: &tracing::span::Record<'_>) {
            values.record(&mut FieldVisit {
                db_nanos: &self.db_nanos,
                cpu_nanos: &self.cpu_nanos,
            });
        }

        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}

        fn event(&self, _event: &tracing::Event<'_>) {}

        fn enter(&self, _span: &tracing::span::Id) {}

        fn exit(&self, _span: &tracing::span::Id) {}
    }

    struct FieldVisit<'a> {
        db_nanos: &'a std::sync::Mutex<Option<u64>>,
        cpu_nanos: &'a std::sync::Mutex<Option<u64>>,
    }

    impl tracing::field::Visit for FieldVisit<'_> {
        fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
            match field.name() {
                "db_nanos" => *self.db_nanos.lock().expect("db") = Some(value),
                "cpu_nanos" => *self.cpu_nanos.lock().expect("cpu") = Some(value),
                _ => {}
            }
        }

        fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
            if let Ok(value) = u64::try_from(value) {
                self.record_u64(field, value);
            }
        }

        fn record_debug(&mut self, _field: &tracing::field::Field, _value: &dyn std::fmt::Debug) {}
    }
}
