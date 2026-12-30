//! Rebuild of one ledger tx path from the consensus tables.
//!
//! Mining calls [`derive_tx_path_at_offset_with`] when a submodule index has no
//! stored tx path. The bench binary times the same function. The bytes are the
//! `TxRootTree` from [`DataTransactionLedger::merklize_tx_root`], with only the
//! requested leaf encoded.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use eyre::eyre;
use irys_types::{
    DataCommitment, DataLedger, DataRoot, DataTransactionHeader, DataTransactionLedger, H256,
    TxChunkOffset, TxRootProof, checked_tx_chunk_count,
    data_tree::{
        Geometry, TxRoot, TxRootDomain, TxRootEntry, TxRootPath, TxRootTree, data_commitment,
        verify_data_chunk,
    },
    expected_chunk_byte_range, hash_sha256, verify_tx_root_proof_at_offset,
};
use reth_db::DatabaseEnv;
use reth_db::cursor::DbCursorRO as _;
use reth_db::transaction::DbTx;

use crate::db::IrysDatabaseExt as _;
use crate::tables::{IrysBlockIndexItems, MigratedBlockHashes};
use crate::{
    block_header_by_hash, block_index_item_by_height, block_index_latest_height,
    block_ledger_tx_headers, tx_header_by_txid,
};

/// Whether a schema stamp is one this binary may read tx headers from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TxHeaderSchema {
    /// `true` only for V5 (`DatabaseVersion::CURRENT`). The stamp still does not prove the header bytes.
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
    /// Total chunks contributed by all txs in this block's ledger entry.
    pub block_chunks: u64,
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
/// The stamp is not a layout proof. V3 and V4 use legacy untagged consensus
/// rows and can hold data transactions from the old data tree or ingress proofs
/// this binary rejects. V5 is the current stamp. A read-only tool refuses any
/// non-V5 store. It does not migrate.
pub fn tx_header_schema(version: Option<u32>) -> TxHeaderSchema {
    match version {
        Some(5) => TxHeaderSchema {
            readable: true,
            message: "schema V5 is the current stamp. The stamp does not prove the tx-header bytes. Read headers only when the store already uses the current layout.".to_owned(),
        },
        Some(version @ (3..=4)) => TxHeaderSchema {
            readable: false,
            message: format!(
                "schema V{version} is not the current layout. A V3 or V4 store uses legacy untagged consensus rows (and may hold data transactions or ingress proofs this binary rejects). A read-only open does not migrate."
            ),
        },
        Some(version) if version > 5 => TxHeaderSchema {
            readable: false,
            message: format!(
                "schema {version} is newer than V5. This binary refuses it. A read-only open does not migrate."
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

/// Refuse a consensus database this binary cannot read offline.
///
/// Delegates to [`crate::migration::require_read_only_consensus_schema`], so
/// only [`irys_types::DatabaseVersion::CURRENT`] (V5) passes. Pre-V5 stores
/// (including blocks-only V3 and V4 stores whose untagged rows runtime
/// `Decompress` no longer decodes), unstamped stores, and newer stamps are
/// refused upfront.
pub fn ensure_offline_consensus_headers(db: &DatabaseEnv) -> eyre::Result<()> {
    crate::migration::require_read_only_consensus_schema(db)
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
        refuse_non_current_header_rows(tx)?;
        let bounds = locate_block(tx, ledger, chunk_offset)?;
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
        None => db.view_eyre(|tx| {
            refuse_non_current_header_rows(tx)?;
            block_ledger_tx_headers(tx, &header, ledger)
        })?,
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
            block_chunks: block_total,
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
    root: TxRootTree<TxRootDomain>,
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
    let span = block
        .bounds
        .end
        .checked_sub(block.bounds.start)
        .ok_or_else(|| eyre!("ledger span underflow at height {}", block.bounds.height))?;
    let root = TxRoot::<TxRootDomain>::from_header(block.tx_root.0);
    let (_opened, verified_total) = verify_tx_root_proof_at_offset(
        &root,
        tx_index,
        block.headers.len(),
        &proof,
        &DataTransactionLedger::tx_root_entry(ledger.get_id(), chosen, chunk_size),
        block_chunk_start,
    )?;
    eyre::ensure!(
        verified_total == span,
        "derived tx_path total width {verified_total} does not match block span {span}"
    );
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
            block_chunks: span,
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
    let headers = db.view_eyre(|tx| {
        refuse_non_current_header_rows(tx)?;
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

fn ledger_tx_ids(header: &irys_types::IrysBlockHeader, ledger: DataLedger) -> Vec<H256> {
    header
        .data_ledgers
        .iter()
        .find(|item| item.ledger_id == ledger.get_id())
        .map(|item| item.tx_ids.0.clone())
        .unwrap_or_default()
}

/// O(1) schema-stamp check for a read transaction.
///
/// Accepts only [`irys_types::DatabaseVersion::CURRENT`] (V5). Any missing,
/// older, or newer schema stamp is refused before reading consensus rows.
pub fn refuse_non_current_header_rows<TX: DbTx>(tx: &TX) -> eyre::Result<()> {
    use crate::metadata::MetadataKey;
    use crate::tables::Metadata;

    let current = u32::from(irys_types::DatabaseVersion::CURRENT);
    let Some(bytes) = tx.get::<Metadata>(MetadataKey::DBSchemaVersion)? else {
        eyre::bail!(
            "Consensus database has no schema stamp. Open the database read-write before this command."
        );
    };
    let arr: [u8; 4] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| eyre!("Db schema version metadata does not have exactly 4 bytes"))?;
    let stamp = u32::from_le_bytes(arr);
    if stamp == current {
        return Ok(());
    }
    if irys_types::DatabaseVersion::from_u32(stamp).is_none() {
        eyre::bail!(
            "Consensus database schema version {stamp} is newer than this binary supports (version {current}). Use the newer binary or restore from backup."
        );
    }
    eyre::bail!(
        "Consensus database schema version {stamp} needs migration. Open the database read-write before this command."
    );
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
            refuse_non_current_header_rows(tx)?;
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
            refuse_non_current_header_rows(tx)?;
            block_header_by_hash(tx, block_hash, false)
        })?
        .ok_or_else(|| eyre!("block header {block_hash} missing"))?;
    let headers = fetch_tx_headers(db, tx_ids, pool)?;
    let built = {
        let cpu_at = Instant::now();
        let (tx_root, proof, block_chunks) = build_tx_root_proof(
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
            block_chunks,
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
        refuse_non_current_header_rows(tx)?;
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
) -> eyre::Result<TxRootTree<TxRootDomain>> {
    eyre::ensure!(!headers.is_empty(), "ledger has no txs");
    let entries = headers
        .iter()
        .map(|header| DataTransactionLedger::tx_root_entry(ledger_id, header, chunk_size))
        .collect::<Vec<_>>();
    Ok(TxRootTree::<TxRootDomain>::from_entries(&entries)?)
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
    let chunk_total = tree.total_width();
    let (last_chunk_index, proof) = proof_at(&tree, headers, index, chunk_size)?;
    let header = &headers[index];
    let root = tree.root();
    let (_opened, verified_total) = verify_tx_root_proof_at_offset(
        &root,
        index,
        headers.len(),
        &proof,
        &DataTransactionLedger::tx_root_entry(ledger_id, header, chunk_size),
        tx_chunk_start(headers, index, chunk_size)?,
    )?;
    eyre::ensure!(
        verified_total == chunk_total,
        "built tx_path total width {verified_total} does not match tree total {chunk_total}"
    );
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
    tree: &TxRootTree<TxRootDomain>,
    headers: &[DataTransactionHeader],
    index: usize,
    chunk_size: u64,
) -> eyre::Result<(u64, TxRootPath<TxRootDomain>)> {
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
    block_chunks: u64,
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
        block_chunks: built.block_chunks,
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
    let (_opened, verified_total) = verify_tx_root_proof_at_offset(
        &TxRoot::<TxRootDomain>::from_header(derived.tx_root.0),
        derived.tx_index,
        derived.tx_count,
        &TxRootPath::<TxRootDomain>::from_database(derived.proof.proof.clone()),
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
    eyre::ensure!(
        verified_total == derived.block_chunks,
        "derived tx path total width {verified_total} does not match block_chunks {}",
        derived.block_chunks
    );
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
    use super::*;
    use crate::metadata::MetadataKey;
    use crate::tables::{ConsensusTables, IrysBlockHeaders, Metadata};
    use crate::{
        IrysDatabaseArgs as _, insert_block_header, insert_block_index_items_for_block,
        insert_tx_header, open_or_create_db,
    };
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{DatabaseVersion, H256List, IrysBlockHeader};
    use reth_db::mdbx::DatabaseArguments;
    use reth_db::transaction::DbTxMut as _;

    const CS: u64 = 32;

    fn hid(n: u64) -> H256 {
        H256::from_low_u64_be(n)
    }

    fn tx_at(n: u64, size: u64) -> DataTransactionHeader {
        let mut h = DataTransactionHeader::default();
        h.id = hid(n);
        h.data_root = DataRoot(hid(n.saturating_add(100)));
        h.data_size = size;
        h
    }

    fn open_db() -> (irys_testing_utils::utils::tempfile::TempDir, DatabaseEnv) {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        (dir, db)
    }

    fn set_ledger(
        block: &mut IrysBlockHeader,
        ledger: DataLedger,
        txs: &[DataTransactionHeader],
        total: u64,
    ) {
        let (root, _) = DataTransactionLedger::merklize_tx_root(ledger.get_id(), txs, CS).unwrap();
        let slot = block
            .data_ledgers
            .iter_mut()
            .find(|item| item.ledger_id == ledger.get_id())
            .unwrap();
        slot.tx_ids = H256List(txs.iter().map(|h| h.id).collect());
        slot.tx_root = root;
        slot.total_chunks = total;
    }

    fn block_with(
        height: u64,
        publish: &[DataTransactionHeader],
        pub_total: u64,
        submit: &[DataTransactionHeader],
        sub_total: u64,
    ) -> IrysBlockHeader {
        let mut block = IrysBlockHeader::new_mock_header();
        block.height = height;
        block.block_hash = hid(height.saturating_add(1));
        set_ledger(&mut block, DataLedger::Publish, publish, pub_total);
        set_ledger(&mut block, DataLedger::Submit, submit, sub_total);
        block
    }

    fn write_chain(db: &DatabaseEnv, txs: &[DataTransactionHeader], blocks: &[IrysBlockHeader]) {
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            for h in txs {
                insert_tx_header(tx, h)?;
            }
            for b in blocks {
                insert_block_header(tx, b)?;
                insert_block_index_items_for_block(tx, b)?;
            }
            Ok(())
        })
        .unwrap();
    }

    fn data_tree(size: u64) -> (H256, Vec<Vec<u8>>) {
        let bytes = vec![0x5A_u8; usize::try_from(size).unwrap_or(0)];
        let tree = irys_data_tree::DataTree::from_bytes(Geometry::TESTING, &bytes).unwrap();
        let proofs = (0..tree.chunk_count())
            .map(|i| tree.chunk_proof(i).unwrap().into_bytes())
            .collect();
        (H256(*tree.data_root().as_bytes()), proofs)
    }

    #[expect(clippy::too_many_arguments, reason = "test fixture builder")]
    fn make_derived(
        height: u64,
        tx_index: usize,
        tx_count: usize,
        block_chunks: u64,
        h: &DataTransactionHeader,
        data_root: H256,
        tx_root: H256,
        ledger_start: u64,
        tx_ledger_start: u64,
        tx_chunk_start: u64,
        proof: TxRootProof,
    ) -> DerivedTxPath {
        DerivedTxPath {
            height,
            block_hash: hid(height),
            ledger: DataLedger::Publish,
            tx_index,
            tx_id: h.id,
            tx_count,
            block_chunks,
            data_root,
            tx_root,
            ledger_start,
            tx_ledger_start,
            tx_chunk_start,
            data_size: h.data_size,
            prefix_size: h.prefix_size,
            metadata_format: h.metadata_format,
            proof,
            db_nanos: 0,
            cpu_nanos: 0,
        }
    }

    #[test]
    fn index_span_and_header_end_validation() {
        let headers = [tx_at(1, CS), tx_at(2, CS)];
        let bounds = |start, end| BlockBounds {
            height: 1,
            block_hash: hid(1),
            start,
            end,
        };
        // Shifted or overly wide spans fail assign_tx_index; exact span maps each offset.
        for (start, end) in [(9, 12), (10, 14)] {
            let err = assign_tx_index(&headers, &bounds(start, end), 10, CS).unwrap_err();
            assert!(err.to_string().contains("index span") && !consensus_is_behind(&err));
        }
        assert_eq!(
            assign_tx_index(&headers, &bounds(10, 12), 10, CS).unwrap(),
            (0, 10)
        );
        assert_eq!(
            assign_tx_index(&headers, &bounds(10, 12), 11, CS).unwrap(),
            (1, 11)
        );

        let check_err = |db: &DatabaseEnv, off: u64, needle: &str| {
            let err = derive_tx_path_at_offset(db, DataLedger::Publish, off, CS).unwrap_err();
            assert!(err.to_string().contains(needle) && !consensus_is_behind(&err));
            let mut cache = TxPathBlockCache::new();
            let err = derive_tx_path_at_offset_cached(db, &mut cache, DataLedger::Publish, off, CS)
                .unwrap_err();
            assert!(err.to_string().contains(needle));
        };

        // Shifted start rejected both uncached and cached; honest chain succeeds both ways.
        let (_d1, shifted) = open_db();
        write_chain(
            &shifted,
            &headers,
            &[
                block_with(0, &[], 9, &[], 0),
                block_with(1, &headers, 12, &[], 0),
            ],
        );
        check_err(&shifted, 10, "index span");

        let (_d2, honest) = open_db();
        write_chain(
            &honest,
            &headers,
            &[
                block_with(0, &[], 10, &[], 0),
                block_with(1, &headers, 12, &[], 0),
            ],
        );
        let mut cache = TxPathBlockCache::new();
        for (off, idx) in [(10_u64, 0_usize), (11, 1)] {
            assert_eq!(
                derive_tx_path_at_offset(&honest, DataLedger::Publish, off, CS)
                    .unwrap()
                    .tx_index,
                idx
            );
            assert_eq!(
                derive_tx_path_at_offset_cached(&honest, &mut cache, DataLedger::Publish, off, CS)
                    .unwrap()
                    .tx_index,
                idx
            );
        }

        // Index end 13 != header total 12 (even with valid span 2) fails both cached and uncached.
        let (_d3, mismatched) = open_db();
        let mut indexed = block_with(1, &headers, 13, &[], 0);
        write_chain(
            &mismatched,
            &headers,
            &[block_with(0, &[], 11, &[], 0), indexed.clone()],
        );
        indexed.data_ledgers[DataLedger::Publish].total_chunks = 12;
        mismatched
            .update_eyre(|tx| insert_block_header(tx, &indexed))
            .unwrap();
        check_err(&mismatched, 11, "index end");
    }

    #[test]
    fn consensus_behind_is_typed_not_a_substring() {
        for msg in [
            "block header storage inconsistent: the previous header is missing",
            "offset 9 is past ledger publish frontier 4 at height 2",
        ] {
            assert!(!consensus_is_behind(&eyre!("{msg}")));
        }

        let (_dir, db) = open_db();
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            Ok(())
        })
        .unwrap();
        let empty = derive_tx_path_at_offset(&db, DataLedger::Publish, 0, CS).unwrap_err();
        assert!(consensus_is_behind(&empty) && empty.to_string().contains("block index is empty"));

        let block = block_with(0, &[], 4, &[], 0);
        write_chain(&db, &[], std::slice::from_ref(&block));

        let past = derive_tx_path_at_offset(&db, DataLedger::Publish, 5, CS).unwrap_err();
        assert!(consensus_is_behind(&past) && past.to_string().contains("is past ledger"));

        let inactive = derive_tx_path_at_offset(&db, DataLedger::OneYear, 0, CS).unwrap_err();
        assert!(!consensus_is_behind(&inactive) && inactive.to_string().contains("inactive"));

        db.update_eyre(|tx| {
            tx.delete::<IrysBlockHeaders>(block.block_hash, None)?;
            Ok(())
        })
        .unwrap();
        let missing = derive_tx_path_at_offset(&db, DataLedger::Publish, 0, CS).unwrap_err();
        assert!(
            consensus_is_behind(&missing)
                && missing.to_string().contains("block header")
                && missing.to_string().contains("missing")
        );
    }

    #[test]
    fn cross_check_accepts_the_miners_data_path_and_rejects_a_mismatch() {
        let chunk_data = vec![7_u8; CS as usize];
        let tree = irys_data_tree::DataTree::from_bytes(Geometry::TESTING, &chunk_data).unwrap();
        let data_root = H256(*tree.data_root().as_bytes());
        let data_path = tree.chunk_proof(0).unwrap();
        let mut header = tx_at(1, CS);
        header.data_root = DataRoot(data_root);
        let (tx_root, proof, block_chunks) = build_tx_root_proof(
            DataLedger::Publish.get_id(),
            std::slice::from_ref(&header),
            0,
            CS,
        )
        .unwrap();
        let derived = make_derived(
            4,
            0,
            1,
            block_chunks,
            &header,
            data_root,
            tx_root,
            8,
            8,
            0,
            proof,
        );
        let placement = PlacementCheck {
            data_commitment: data_commitment(&Geometry::TESTING, DataRoot(data_root), CS),
            ledger: Some(DataLedger::Publish.get_id()),
            block_height: Some(4),
            tx_index: Some(0),
        };
        let check = |d: &DerivedTxPath, path: &[u8], bytes: &[u8], p: PlacementCheck| {
            cross_check_derived(d, 8, &Geometry::TESTING, path, bytes, Some(p))
        };

        check(&derived, &data_path, &chunk_data, placement).unwrap();

        let mut bad_start = derived.clone();
        bad_start.tx_ledger_start += 1;
        assert!(
            check(&bad_start, &data_path, &chunk_data, placement)
                .unwrap_err()
                .to_string()
                .contains("tx ledger start")
        );

        let wrong_path = check(&derived, &[1, 2, 3], &chunk_data, placement).unwrap_err();
        assert!(wrong_path.to_string().contains("data_root mismatch"));
        assert_eq!(
            irys_types::block_production::TxPathError::Failed(wrong_path.to_string())
                .metric_reason(),
            "data_root_mismatch"
        );
        assert!(
            check(&derived, &data_path, &vec![8_u8; CS as usize], placement)
                .unwrap_err()
                .to_string()
                .contains("data_root mismatch")
        );

        let other_size = PlacementCheck {
            data_commitment: data_commitment(&Geometry::TESTING, DataRoot(data_root), CS * 2),
            ..placement
        };
        assert_ne!(other_size.data_commitment, placement.data_commitment);
        for bad_placement in [
            PlacementCheck {
                tx_index: Some(1),
                ..placement
            },
            other_size,
        ] {
            assert!(
                check(&derived, &data_path, &chunk_data, bad_placement)
                    .unwrap_err()
                    .to_string()
                    .contains("placement mismatch")
            );
        }
    }

    #[test]
    fn proof_at_matches_merklize_tx_root() {
        for count in 1..=64 {
            let headers: Vec<_> = (0..count)
                .map(|i| tx_at(i as u64 + 1, 1 + ((i * 13) % 200) as u64))
                .collect();
            let (root, all) =
                DataTransactionLedger::merklize_tx_root(DataLedger::Publish.get_id(), &headers, CS)
                    .unwrap();
            assert_eq!(all.len(), count);
            for (i, expected) in all.iter().enumerate() {
                let (one_root, one, _) =
                    build_tx_root_proof(DataLedger::Publish.get_id(), &headers, i, CS).unwrap();
                assert_eq!(
                    (one_root, &one),
                    (root, expected),
                    "count {count} index {i}"
                );
            }
        }
    }

    /// Producer cross-check versus the validator's whole-chunk mapping across unaligned sizes.
    #[test]
    fn unaligned_offsets_agree_with_the_validator() {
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
        let geometry = Geometry::TESTING;
        for &(name, sizes, start, expected) in patterns {
            let mut headers = Vec::with_capacity(sizes.len());
            let mut chunk_total = 0_u64;
            for (i, &size) in sizes.iter().enumerate() {
                let mut h = tx_at(i as u64 + 1, size);
                if size > 0 {
                    h.data_root = DataRoot(data_tree(size).0);
                }
                chunk_total += checked_tx_chunk_count(size, CS).unwrap();
                headers.push(h);
            }
            let bounds = BlockBounds {
                height: 1,
                block_hash: hid(1),
                start,
                end: start + chunk_total,
            };
            let (merkle_root, merkle_proofs) =
                DataTransactionLedger::merklize_tx_root(DataLedger::Publish.get_id(), &headers, CS)
                    .unwrap();
            let mut accepted = Vec::new();
            for offset in start..bounds.end {
                let (tx_index, tx_start) = assign_tx_index(&headers, &bounds, offset, CS).unwrap();
                let (tx_root, proof, block_total) =
                    build_tx_root_proof(DataLedger::Publish.get_id(), &headers, tx_index, CS)
                        .unwrap();
                assert_eq!(
                    (block_total, tx_root),
                    (chunk_total, merkle_root),
                    "{name} {offset}"
                );
                assert_eq!(proof.proof, merkle_proofs[tx_index].proof);
                let local = usize::try_from(offset - tx_start).unwrap();
                let size = headers[tx_index].data_size;
                let (data_root, data_proofs) = data_tree(size);
                let data_path = &data_proofs[local];
                let block_chunk_start = tx_chunk_start(&headers, tx_index, CS).unwrap();
                let derived = make_derived(
                    1,
                    tx_index,
                    headers.len(),
                    chunk_total,
                    &headers[tx_index],
                    data_root,
                    tx_root,
                    start,
                    tx_start,
                    block_chunk_start,
                    proof.clone(),
                );
                let range =
                    expected_chunk_byte_range(TxChunkOffset::from(offset - tx_start), size, CS)
                        .unwrap();
                let chunk_data = vec![0x5A_u8; (range.1 - range.0) as usize];
                let cross =
                    cross_check_derived(&derived, offset, &geometry, data_path, &chunk_data, None);
                let validator = verify_tx_root_proof_at_offset(
                    &TxRoot::<TxRootDomain>::from_header(tx_root.0),
                    tx_index,
                    headers.len(),
                    &TxRootPath::<TxRootDomain>::from_database(proof.proof),
                    &DataTransactionLedger::tx_root_entry(
                        DataLedger::Publish.get_id(),
                        &headers[tx_index],
                        CS,
                    ),
                    block_chunk_start,
                )
                .map_err(eyre::Report::new)
                .and_then(|(_, verified_total)| {
                    eyre::ensure!(verified_total == chunk_total);
                    let dc = irys_data_tree::data_commitment(
                        &geometry,
                        &irys_data_tree::DataRoot::from(derived.data_root.0),
                        derived.data_size,
                    );
                    irys_data_tree::verify_chunk(
                        &geometry,
                        &dc,
                        derived.data_size,
                        u32::try_from(local)?,
                        &chunk_data,
                        &irys_data_tree::DataPath::from_database(data_path.clone()),
                    )?;
                    Ok(())
                });
                match (cross, validator) {
                    (Ok(()), Ok(())) => {
                        assert_eq!(
                            geometry
                                .chunk_len(size, u32::try_from(local).unwrap())
                                .unwrap(),
                            range.1 - range.0
                        );
                        accepted.push(true);
                    }
                    (Err(e), Err(_)) => {
                        let t = e.to_string();
                        assert!(
                            t.contains("does not prove offset")
                                || t.contains("data_root mismatch")
                                || t.contains("range does not"),
                            "{t}"
                        );
                        accepted.push(false);
                    }
                    (a, b) => panic!("{name} offset {offset}: cross={a:?}, validator={b:?}"),
                }
            }
            if let Some(exp) = expected {
                assert_eq!(accepted, exp, "{name}");
            }
        }
    }

    #[test]
    fn derive_maps_offsets_collects_spans_and_records_tracing() {
        let (_dir, db) = open_db();
        let (p0, p1, p2, s0, p3) = (
            tx_at(1, 32),
            tx_at(2, 64),
            tx_at(3, 32),
            tx_at(4, 32),
            tx_at(5, 32),
        );
        let pub_h1 = [p0.clone(), p1.clone(), p2.clone()];
        let blocks = [
            block_with(0, &[], 0, &[], 0),
            block_with(1, &pub_h1, 4, std::slice::from_ref(&s0), 1),
            block_with(2, std::slice::from_ref(&p3), 5, &[], 1),
        ];
        write_chain(&db, &[p0, p1, p2, s0.clone(), p3.clone()], &blocks);

        let spans = collect_data_spans(&db).unwrap();
        for (ledger, height, start, end) in [
            (DataLedger::Publish, 1, 0, 4),
            (DataLedger::Publish, 2, 4, 5),
            (DataLedger::Submit, 1, 0, 1),
        ] {
            assert!(
                spans
                    .iter()
                    .any(|s| (s.ledger, s.height, s.start, s.end) == (ledger, height, start, end))
            );
        }

        let seen = SpanCapture::default();
        tracing::subscriber::with_default(seen.clone(), || {
            for (ledger, offset, height, tx_index) in [
                (DataLedger::Publish, 0, 1, 0),
                (DataLedger::Publish, 2, 1, 1),
                (DataLedger::Publish, 3, 1, 2),
                (DataLedger::Publish, 4, 2, 0),
                (DataLedger::Submit, 0, 1, 0),
            ] {
                let derived = derive_tx_path_at_offset(&db, ledger, offset, CS).unwrap();
                assert_eq!((derived.height, derived.tx_index), (height, tx_index));
                let txs: &[DataTransactionHeader] = match (ledger, height) {
                    (DataLedger::Submit, _) => std::slice::from_ref(&s0),
                    (_, 1) => &pub_h1,
                    _ => std::slice::from_ref(&p3),
                };
                let (root, proofs) =
                    DataTransactionLedger::merklize_tx_root(ledger.get_id(), txs, CS).unwrap();
                assert_eq!(
                    (derived.tx_root, derived.proof),
                    (root, proofs[tx_index].clone())
                );
            }
        });
        assert!(
            seen.names
                .lock()
                .unwrap()
                .iter()
                .any(|n| n == "tx_path.derive")
        );
        assert!(
            seen.db_nanos.lock().unwrap().is_some() && seen.cpu_nanos.lock().unwrap().is_some()
        );
        assert!(derive_tx_path_at_offset(&db, DataLedger::Publish, 5, CS).is_err());
        assert!(
            derive_tx_path_at_offset(&db, DataLedger::Publish, 0, 64)
                .unwrap_err()
                .to_string()
                .contains("index span")
        );
    }

    #[test]
    fn parallel_header_fetch_synthetic_and_v7_fixture_derive() -> eyre::Result<()> {
        let (_dir, db) = open_db();
        let headers: Vec<_> = (1..=37)
            .map(|id| tx_at(id, if id == 2 { 40 } else { 32 }))
            .collect();
        let mut block = block_with(1, &[], 0, &[], 0);
        write_chain(&db, &headers, std::slice::from_ref(&block));

        let ids: Vec<_> = headers.iter().map(|h| h.id).collect();
        let serial = fetch_tx_headers(&db, &ids, None)?;
        for threads in [2, 4, 8, 64] {
            let pool = rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                .build()?;
            let parallel = fetch_tx_headers(&db, &ids, Some(&pool))?;
            assert_eq!(
                parallel.iter().map(|h| h.id).collect::<Vec<_>>(),
                serial.iter().map(|h| h.id).collect::<Vec<_>>(),
                "threads={threads}"
            );
        }

        // Synthetic derivation skips block tx_root, computes tx_ledger_start, rejects bad inputs.
        let syn_ids: Vec<_> = headers[..3].iter().map(|h| h.id).collect();
        let derived = derive_tx_path_synthetic(&db, &syn_ids, &block.block_hash, 1, CS)?;
        assert_eq!(
            derived.tx_ledger_start,
            derived.ledger_start + derived.tx_chunk_start
        );
        let (_, proofs) = DataTransactionLedger::merklize_tx_root(
            DataLedger::Publish.get_id(),
            &headers[..3],
            CS,
        )?;
        assert_eq!(derived.proof, proofs[1]);
        assert_ne!(derived.tx_root, block.data_ledgers[0].tx_root);
        assert!(
            derive_tx_path_synthetic(&db, &syn_ids, &block.block_hash, 0, 0)
                .unwrap_err()
                .to_string()
                .contains("chunk_size")
        );
        block.block_hash = hid(99);
        assert!(derive_tx_path_synthetic(&db, &syn_ids, &block.block_hash, 0, CS).is_err());

        // V1 block headers with tagged V5 data tx headers under CURRENT stamp derive the same path serially and in parallel.
        let (_v5_dir, v5_db) = open_db();
        let txs = [tx_at(1, CS), tx_at(2, CS)];
        let blocks = [
            block_with(0, &[], 0, &[], 0),
            block_with(1, &txs, 2, &[], 0),
        ];
        v5_db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            for h in &txs {
                crate::insert_tx_header(tx, h)?;
            }
            for b in &blocks {
                insert_block_header(tx, b)?;
                insert_block_index_items_for_block(tx, b)?;
            }
            Ok(())
        })?;
        ensure_offline_consensus_headers(&v5_db)?;
        let serial = derive_tx_path_at_offset(&v5_db, DataLedger::Publish, 0, CS)?;
        let pool = tx_path_derive_pool(2)?;
        let parallel =
            derive_tx_path_at_offset_with(&v5_db, DataLedger::Publish, 0, CS, Some(&pool))?;
        assert_eq!(serial.tx_id, txs[0].id);
        assert_eq!(
            (
                parallel.tx_id,
                parallel.tx_root,
                parallel.proof,
                parallel.data_root,
                parallel.height
            ),
            (
                serial.tx_id,
                serial.tx_root,
                serial.proof,
                serial.data_root,
                serial.height
            )
        );
        Ok(())
    }

    #[test]
    fn schema_classification_offline_and_typed_header_guards() {
        for v in [None, Some(0), Some(1), Some(2)] {
            let s = tx_header_schema(v);
            assert!(
                !s.readable
                    && s.message.contains("metadata_format")
                    && s.message.contains("bundle_format")
                    && !s.message.contains("should already read")
            );
        }
        for v in [3, 4] {
            let s = tx_header_schema(Some(v));
            assert!(
                !s.readable
                    && s.message.contains("not the current")
                    && s.message.contains("V3 or V4")
            );
        }
        let v5 = tx_header_schema(Some(5));
        assert!(v5.readable && v5.message.contains("current stamp"));
        let v6 = tx_header_schema(Some(6));
        assert!(!v6.readable && v6.message.contains("newer"));

        // Offline consensus header checks across empty/populated V2, V3, V4, CURRENT.
        let check_offline = |v: DatabaseVersion, with_tx: bool| {
            let (_dir, db) = open_db();
            db.update_eyre(|tx| {
                crate::set_database_schema_version(tx, v)?;
                if with_tx {
                    insert_tx_header(tx, &tx_at(1, CS))?;
                }
                Ok(())
            })
            .unwrap();
            ensure_offline_consensus_headers(&db)
        };
        for (v, with_tx, expected_err) in [
            (DatabaseVersion::V2, false, Some("needs migration")),
            (DatabaseVersion::V3, false, Some("needs migration")),
            (DatabaseVersion::V4, false, Some("needs migration")),
            (DatabaseVersion::V3, true, Some("data transactions")),
            (DatabaseVersion::V4, true, Some("data transactions")),
            (DatabaseVersion::CURRENT, false, None),
            (DatabaseVersion::CURRENT, true, None),
        ] {
            match expected_err {
                None => check_offline(v, with_tx).unwrap(),
                Some(needle) => {
                    let msg = check_offline(v, with_tx).unwrap_err().to_string();
                    assert!(msg.contains(needle), "expected {needle:?} in {msg:?}");
                }
            }
        }

        // Unstamped database (empty or with data transactions) is refused.
        let (_dir, unstamped) = open_db();
        assert!(
            ensure_offline_consensus_headers(&unstamped)
                .unwrap_err()
                .to_string()
                .contains("no schema stamp")
        );
        assert!(
            unstamped
                .view_eyre(refuse_non_current_header_rows)
                .unwrap_err()
                .to_string()
                .contains("no schema stamp")
        );
        let u_tx = tx_at(1, CS);
        unstamped
            .update_eyre(|tx| insert_tx_header(tx, &u_tx))
            .unwrap();
        assert!(
            fetch_tx_headers(&unstamped, &[u_tx.id], None)
                .unwrap_err()
                .to_string()
                .contains("no schema stamp")
        );

        // Typed header reads refuse populated V4 in the same transaction.
        let (_dir, v4_db) = open_db();
        let h = tx_at(7, CS);
        write_chain(
            &v4_db,
            std::slice::from_ref(&h),
            &[
                block_with(0, &[], 0, &[], 0),
                block_with(1, std::slice::from_ref(&h), 1, &[], 0),
            ],
        );
        v4_db
            .update_eyre(|tx| Ok(crate::set_database_schema_version(tx, DatabaseVersion::V4)?))
            .unwrap();
        assert!(
            fetch_tx_headers(&v4_db, &[h.id], None)
                .unwrap_err()
                .to_string()
                .contains("needs migration")
        );
        assert!(
            derive_tx_path_at_offset(&v4_db, DataLedger::Publish, 0, CS)
                .unwrap_err()
                .to_string()
                .contains("needs migration")
        );

        // Future schema stamp refused even on an empty table (both via fetch and directly).
        let (_dir, fut_db) = open_db();
        let future = u32::from(DatabaseVersion::CURRENT) + 1;
        fut_db
            .update_eyre(|tx| {
                Ok(tx
                    .put::<Metadata>(MetadataKey::DBSchemaVersion, future.to_le_bytes().to_vec())?)
            })
            .unwrap();
        assert!(
            fetch_tx_headers(&fut_db, &[], None)
                .unwrap_err()
                .to_string()
                .contains("newer")
        );
        assert!(
            fut_db
                .view_eyre(refuse_non_current_header_rows)
                .unwrap_err()
                .to_string()
                .contains("newer")
        );
    }

    #[test]
    fn offline_gates_refuse_unmigrated_v4_blocks_only_store_upfront() {
        use reth_codecs::Compact as _;
        use reth_db::tables::{RawKey, RawTable, RawValue};

        let (_dir, v4_db) = open_db();
        let block = block_with(0, &[], 1, &[], 0);
        // Write a raw untagged legacy V4 block header (leading 0x01, no V5 storage tag)
        // with zero rows in IrysDataTxHeaders.
        let mut legacy_bytes = Vec::new();
        block.to_compact(&mut legacy_bytes);
        assert_eq!(
            legacy_bytes[0] & 0x80,
            0,
            "legacy V4 header must be untagged"
        );
        // Legacy V4 IrysBlockIndexItems row: 1-byte flags (0x01 = 1-byte total_chunks),
        // total_chunks = 1, 32-byte zero tx_root, 1-byte legacy Publish ledger index (0x00).
        // This 35-byte row is invalid under V5's fixed 44-byte encoding.
        let mut legacy_index_row = Vec::with_capacity(35);
        legacy_index_row.push(0x01);
        legacy_index_row.push(0x01);
        legacy_index_row.extend_from_slice(&[0_u8; 32]);
        legacy_index_row.push(0x00);

        v4_db
            .update_eyre(|tx| {
                crate::set_database_schema_version(tx, DatabaseVersion::V4)?;
                tx.put::<RawTable<IrysBlockHeaders>>(
                    RawKey::new(block.block_hash),
                    RawValue::from_vec(legacy_bytes),
                )?;
                tx.put::<MigratedBlockHashes>(block.height, block.block_hash)?;
                tx.put::<RawTable<IrysBlockIndexItems>>(
                    RawKey::new(block.height),
                    RawValue::from_vec(legacy_index_row),
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(
            v4_db
                .view_eyre(|tx| Ok(tx.entries::<crate::tables::IrysDataTxHeaders>()?))
                .unwrap(),
            0
        );

        // Sanity check: decoding the legacy V4 header directly via runtime
        // Decompress fails with Decode.
        let decode_err = v4_db
            .view_eyre(|tx| block_header_by_hash(tx, &block.block_hash, false))
            .unwrap_err();
        assert!(
            decode_err.to_string().contains("Decode") || decode_err.to_string().contains("decode"),
            "expected Decode error on raw legacy V4 header, got: {decode_err}"
        );

        // Offline gates refuse the unmigrated V4 blocks-only store upfront instead of failing later with Decode
        // or returning spans from an unmigrated store.
        let offline_err = ensure_offline_consensus_headers(&v4_db)
            .unwrap_err()
            .to_string();
        assert!(
            offline_err.contains("needs migration"),
            "expected 'needs migration', got: {offline_err}"
        );

        let tx_gate_err = v4_db
            .view_eyre(refuse_non_current_header_rows)
            .unwrap_err()
            .to_string();
        assert!(
            tx_gate_err.contains("needs migration"),
            "expected 'needs migration', got: {tx_gate_err}"
        );

        let derive_err = derive_tx_path_at_offset(&v4_db, DataLedger::Publish, 0, CS)
            .unwrap_err()
            .to_string();
        assert!(
            derive_err.contains("needs migration"),
            "expected upfront 'needs migration' rather than Decode, got: {derive_err}"
        );

        let spans_err = collect_data_spans(&v4_db).unwrap_err().to_string();
        assert!(
            spans_err.contains("needs migration"),
            "expected upfront 'needs migration' from collect_data_spans rather than Decode, got: {spans_err}"
        );

        // Even when IrysBlockIndexItems contains bytes that runtime Decompress cannot decode
        // (such as a different-layout legacy row), the V5 stamp check runs BEFORE locate_block
        // and BEFORE collect_data_spans reads IrysBlockIndexItems.
        v4_db
            .update_eyre(|tx| {
                tx.clear::<IrysBlockIndexItems>()?;
                tx.put::<RawTable<IrysBlockIndexItems>>(
                    RawKey::new(block.height),
                    RawValue::from_vec(vec![0xFF]),
                )?;
                Ok(())
            })
            .unwrap();
        assert!(
            v4_db
                .view_eyre(|tx| block_index_item_by_height(tx, &block.height))
                .is_err(),
            "sanity check: undecodable index row must fail direct decode"
        );
        let derive_err = derive_tx_path_at_offset(&v4_db, DataLedger::Publish, 0, CS)
            .unwrap_err()
            .to_string();
        assert!(
            derive_err.contains("needs migration"),
            "expected upfront 'needs migration' before locate_block, got: {derive_err}"
        );
        let spans_err = collect_data_spans(&v4_db).unwrap_err().to_string();
        assert!(
            spans_err.contains("needs migration"),
            "expected upfront 'needs migration' in collect_data_spans, got: {spans_err}"
        );
    }

    #[derive(Clone, Default)]
    struct SpanCapture {
        names: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        db_nanos: std::sync::Arc<std::sync::Mutex<Option<u64>>>,
        cpu_nanos: std::sync::Arc<std::sync::Mutex<Option<u64>>>,
    }

    impl tracing::Subscriber for SpanCapture {
        fn enabled(&self, _: &tracing::Metadata<'_>) -> bool {
            true
        }
        fn new_span(&self, span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            self.names
                .lock()
                .unwrap()
                .push(span.metadata().name().to_owned());
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _: &tracing::span::Id, values: &tracing::span::Record<'_>) {
            struct V<'a>(&'a SpanCapture);
            impl tracing::field::Visit for V<'_> {
                fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
                    match field.name() {
                        "db_nanos" => *self.0.db_nanos.lock().unwrap() = Some(value),
                        "cpu_nanos" => *self.0.cpu_nanos.lock().unwrap() = Some(value),
                        _ => {}
                    }
                }
                fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
                    if let Ok(v) = u64::try_from(value) {
                        self.record_u64(field, v);
                    }
                }
                fn record_debug(&mut self, _: &tracing::field::Field, _: &dyn std::fmt::Debug) {}
            }
            values.record(&mut V(self));
        }
        fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}
        fn event(&self, _: &tracing::Event<'_>) {}
        fn enter(&self, _: &tracing::span::Id) {}
        fn exit(&self, _: &tracing::span::Id) {}
    }
}
