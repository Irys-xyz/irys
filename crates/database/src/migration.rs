use crate::db::IrysDatabaseExt as _;
use irys_types::DatabaseVersion;

use crate::reth_db::{
    DatabaseEnv, DatabaseError,
    transaction::{DbTx, DbTxMut},
};

use std::fmt::Debug;
use tracing::debug;

mod legacy_cache_tables {
    use crate::db_cache::{CachedIngressChunkRoot, CachedIngressChunkRootKey};
    use paste::paste;
    use reth_db::table::{DupSort, TableInfo};
    use reth_db::{TableSet, TableType, TableViewer, tables};
    use std::fmt;

    tables! {
    LegacyCacheTables;

    table CachedIngressLeaves {
        type Key = CachedIngressChunkRootKey;
        type Value = CachedIngressChunkRoot;
        type SubKey = u32;
    }
    }
}

/// An incompatibility that prevents a database from being migrated safely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatabaseMigrationError {
    /// A pre-V5 database contains data committed with version 1 data trees.
    DataTransactionsBeforeDataTreeV2,
    /// A legacy database contains block headers with version 1 ingress proofs.
    BlockHeadersWithIngressProofV1,
    /// A V5 or V6 database contains data transaction headers this binary does not rewrite.
    DataTransactionsBeforeCurrentHeader,
}

impl std::fmt::Display for DatabaseMigrationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DataTransactionsBeforeDataTreeV2 => write!(
                formatter,
                "The chain database contains data transactions committed with version 1 data \
                 trees. This node cannot migrate them to version 2 data trees; sync from genesis \
                 on a version 2 chain using an empty data directory."
            ),
            Self::BlockHeadersWithIngressProofV1 => write!(
                formatter,
                "The chain database contains block headers with version 1 ingress proofs. This \
                 node cannot migrate them to version 2 ingress proofs; sync from genesis on a \
                 version 2 chain using an empty data directory."
            ),
            Self::DataTransactionsBeforeCurrentHeader => write!(
                formatter,
                "The chain database contains data transactions stored before the current \
                 transaction header layout. This node does not rewrite those header bytes; \
                 sync from genesis using an empty data directory."
            ),
        }
    }
}

impl std::error::Error for DatabaseMigrationError {}

/// Defines the versioned Compact enum wrapper, serde/Compress/Decompress
/// adapters, and physical `IrysDataTxHeaders` table view for a historical
/// on-disk `DataTransactionHeaderV1` layout used by migrations.
macro_rules! define_legacy_tx_header_table {
    ($enum_name:ident, $inner_ty:ident, $compact_name:ident, $table_name:ident) => {
        #[derive(Clone, Debug, PartialEq, Eq)]
        #[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
        pub(super) enum $enum_name {
            V1($inner_ty),
        }

        impl reth_codecs::Compact for $enum_name {
            fn to_compact<B>(&self, buf: &mut B) -> usize
            where
                B: bytes::BufMut + AsMut<[u8]>,
            {
                match self {
                    Self::V1(h) => irys_types::compact_with_discriminant(1, h, buf),
                }
            }

            fn from_compact(buf: &[u8], _len: usize) -> (Self, &[u8]) {
                let (disc, rest) = irys_types::split_discriminant(buf);
                match disc {
                    1 => {
                        let (h, rest2) = $inner_ty::from_compact(rest, rest.len());
                        (Self::V1(h), rest2)
                    }
                    other => panic!("Unsupported {} version: {}", stringify!($enum_name), other),
                }
            }
        }

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub(super) struct $compact_name(pub $enum_name);

        impl reth_codecs::Compact for $compact_name {
            fn to_compact<B>(&self, buf: &mut B) -> usize
            where
                B: bytes::BufMut + AsMut<[u8]>,
            {
                self.0.to_compact(buf)
            }

            fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
                let (h, rest) = $enum_name::from_compact(buf, len);
                (Self(h), rest)
            }
        }

        impl serde::Serialize for $compact_name {
            fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
            where
                S: serde::Serializer,
            {
                let mut buf = Vec::new();
                reth_codecs::Compact::to_compact(self, &mut buf);
                serializer.serialize_bytes(&buf)
            }
        }

        impl<'de> serde::Deserialize<'de> for $compact_name {
            fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
            where
                D: serde::Deserializer<'de>,
            {
                let bytes = <Vec<u8>>::deserialize(deserializer)?;
                let (value, _) = reth_codecs::Compact::from_compact(&bytes, bytes.len());
                Ok(value)
            }
        }

        impl reth_db_api::table::Compress for $compact_name {
            type Compressed = Vec<u8>;

            fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
                let _ = reth_codecs::Compact::to_compact(&self, buf);
            }
        }

        impl reth_db_api::table::Decompress for $compact_name {
            fn decompress(value: &[u8]) -> Result<Self, super::DatabaseError> {
                let (obj, _) = reth_codecs::Compact::from_compact(value, value.len());
                Ok(obj)
            }
        }

        #[derive(Clone, Copy, Debug, Default)]
        pub(super) struct $table_name;

        impl reth_db::table::Table for $table_name {
            // Same physical table as `crate::tables::IrysDataTxHeaders` — pull the
            // name from there so the two can never drift apart.
            const NAME: &'static str =
                <crate::tables::IrysDataTxHeaders as reth_db::table::Table>::NAME;
            const DUPSORT: bool = false;
            type Key = irys_types::H256;
            type Value = $compact_name;
        }
    };
}

// Old DataTransactionHeaderV1 structure used in migration modules
// This is kept for historical migration purposes only
mod old_structures {
    use irys_types::{H256, IrysAddress, IrysSignature, transaction::BoundedFee};
    use reth_codecs::Compact;
    use serde::{Deserialize, Serialize};

    /// Old DataTransactionHeaderV1 WITH promoted_height field
    /// Used for v1_to_v2 migration - mirrors the structure before promoted_height was removed
    #[derive(Clone, Default, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Compact)]
    #[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
    pub(super) struct DataTransactionHeaderV1WithPromotedHeight {
        pub id: H256,
        pub anchor: H256,
        pub signer: IrysAddress,
        pub data_root: H256,
        #[serde(with = "irys_types::string_u64")]
        pub data_size: u64,
        #[serde(with = "irys_types::string_u64")]
        pub header_size: u64,
        pub term_fee: BoundedFee,
        pub ledger_id: u32,
        #[serde(with = "irys_types::string_u64")]
        pub chain_id: u64,
        pub signature: IrysSignature,
        #[serde(default, with = "irys_types::optional_string_u64")]
        pub bundle_format: Option<u64>,
        #[serde(default)]
        pub perm_fee: Option<BoundedFee>,
        #[serde(default, with = "irys_types::optional_string_u64")]
        pub promoted_height: Option<u64>,
    }

    define_legacy_tx_header_table!(
        DataTransactionHeaderOld,
        DataTransactionHeaderV1WithPromotedHeight,
        CompactTxHeaderOld,
        IrysDataTxHeadersOld
    );
}

// V2-on-disk DataTransactionHeader structures used by the v2_to_v3 migration.
// At V2 the inline header still carries `bundle_format: Option<u64>`; the
// rename to `metadata_format: u8` is what V2 → V3 performs.
mod v2_structures {
    use irys_types::{H256, IrysAddress, IrysSignature, transaction::BoundedFee};
    use reth_codecs::Compact;
    use serde::{Deserialize, Serialize};

    #[derive(Clone, Default, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Compact)]
    #[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
    pub(super) struct DataTransactionHeaderV1WithBundleFormat {
        pub id: H256,
        pub anchor: H256,
        pub signer: IrysAddress,
        pub data_root: H256,
        #[serde(with = "irys_types::string_u64")]
        pub data_size: u64,
        #[serde(with = "irys_types::string_u64")]
        pub header_size: u64,
        pub term_fee: BoundedFee,
        pub ledger_id: u32,
        #[serde(with = "irys_types::string_u64")]
        pub chain_id: u64,
        pub signature: IrysSignature,
        #[serde(default, with = "irys_types::optional_string_u64")]
        pub bundle_format: Option<u64>,
        #[serde(default)]
        pub perm_fee: Option<BoundedFee>,
    }

    define_legacy_tx_header_table!(
        DataTransactionHeaderV2,
        DataTransactionHeaderV1WithBundleFormat,
        CompactTxHeaderV2,
        IrysDataTxHeadersV2
    );
}

/// Walks `Tab` in fixed-size batches to keep memory bounded during in-place
/// table rewrites. Returns the total number of entries processed.
fn walk_table_in_batches<Tab, TX, Item, E>(
    tx: &TX,
    batch_size: usize,
    mut extract: impl FnMut(Tab::Key, Tab::Value) -> Item,
    mut process_batch: impl FnMut(&TX, &[Item]) -> Result<(), E>,
) -> Result<usize, E>
where
    Tab: reth_db::table::Table,
    TX: DbTx,
    E: From<DatabaseError>,
{
    use reth_db::cursor::DbCursorRO as _;
    let mut cursor = tx.cursor_read::<Tab>()?;
    let mut batch = Vec::new();
    let mut total = 0;
    for result in cursor.walk(None)? {
        let (k, v) = result?;
        batch.push(extract(k, v));
        if batch.len() >= batch_size {
            process_batch(tx, &batch)?;
            total += batch.len();
            batch.clear();
        }
    }
    if !batch.is_empty() {
        process_batch(tx, &batch)?;
        total += batch.len();
    }
    Ok(total)
}

mod v1_to_v2 {
    use super::*;
    use crate::tables::{IrysBlockHeaders, IrysCommitmentTxMetadata, IrysDataTxMetadata};
    use irys_types::{DataLedger, DataTransactionMetadata, H256, IrysBlockHeader, SystemLedger};
    use reth_db::cursor::DbCursorRO as _;

    fn migrate_batch<TX>(
        tx: &TX,
        entries: &[(
            irys_types::H256,
            old_structures::DataTransactionHeaderV1WithPromotedHeight,
        )],
    ) -> Result<(), DatabaseError>
    where
        TX: DbTxMut + DbTx + Debug,
    {
        for (tx_id, old_header) in entries {
            // Rewrite into the V2 on-disk shape: the inline header drops
            // `promoted_height` (moved to IrysDataTxMetadata below) but still
            // carries `bundle_format: Option<u64>`. The rename to
            // `metadata_format: u8` is performed by the V2→V3 migration.
            let new_inner = v2_structures::DataTransactionHeaderV1WithBundleFormat {
                id: old_header.id,
                anchor: old_header.anchor,
                signer: old_header.signer,
                data_root: old_header.data_root,
                data_size: old_header.data_size,
                header_size: old_header.header_size,
                term_fee: old_header.term_fee,
                ledger_id: old_header.ledger_id,
                chain_id: old_header.chain_id,
                signature: old_header.signature,
                bundle_format: old_header.bundle_format,
                perm_fee: old_header.perm_fee,
            };

            let new_header = v2_structures::DataTransactionHeaderV2::V1(new_inner);

            // Same physical IrysDataTxHeaders table, V2 value shape.
            tx.put::<v2_structures::IrysDataTxHeadersV2>(
                *tx_id,
                v2_structures::CompactTxHeaderV2(new_header),
            )?;

            // If promoted_height existed, create a metadata entry in IrysDataTxMetadata
            // Only set promoted_height; included_height remains None as v1 didn't track original Submit inclusion height
            if let Some(promoted_height) = old_header.promoted_height {
                let metadata = DataTransactionMetadata {
                    included_height: None,
                    promoted_height: Some(promoted_height),
                };
                tx.put::<IrysDataTxMetadata>(*tx_id, metadata.into())?;
            }
        }
        Ok(())
    }

    pub(crate) fn migrate<TX>(tx: &TX) -> Result<(), DatabaseError>
    where
        TX: DbTxMut + DbTx + Debug,
    {
        debug!(
            "Migrating from v1 to v2: Moving promoted_height from DataTransactionHeaderV1 to IrysDataTxMetadata and filling metadata from block headers"
        );

        // Step 1: Migrate existing transaction headers (promoted_height from old format)
        const BATCH_SIZE: usize = 10000;
        let total_migrated = walk_table_in_batches::<old_structures::IrysDataTxHeadersOld, _, _, _>(
            tx,
            BATCH_SIZE,
            |tx_id, old_compact_header| {
                let old_structures::DataTransactionHeaderOld::V1(old_header) = old_compact_header.0;
                (tx_id, old_header)
            },
            migrate_batch,
        )?;

        debug!(
            "Migrated {} transaction headers from old format",
            total_migrated
        );

        // Step 2: Iterate over all block headers and fill metadata based on ledgers
        // This mirrors the logic in handle_block_confirmed_message
        // Stream metadata writes directly to DB to avoid OOM on large chains
        let mut block_cursor = tx.cursor_read::<IrysBlockHeaders>()?;
        let mut blocks_processed = 0;
        let mut data_tx_metadata_updates = 0;
        let mut commitment_tx_metadata_updates = 0;

        // Helper function to update data tx metadata in DB with min height semantics
        let update_data_tx_metadata = |tx: &TX,
                                       tx_id: &H256,
                                       block_height: u64,
                                       set_included: bool,
                                       set_promoted: bool|
         -> Result<(), DatabaseError> {
            // Read existing metadata from DB
            let existing = tx.get::<IrysDataTxMetadata>(*tx_id)?;
            let mut metadata = existing.map(|w| w.0).unwrap_or_default();

            // Update with min height semantics
            if set_included {
                metadata.included_height = Some(
                    metadata
                        .included_height
                        .map_or(block_height, |existing| existing.min(block_height)),
                );
            }
            if set_promoted {
                metadata.promoted_height = Some(
                    metadata
                        .promoted_height
                        .map_or(block_height, |existing| existing.min(block_height)),
                );
            }

            // Write back to DB if there's actual metadata
            if metadata.included_height.is_some() || metadata.promoted_height.is_some() {
                tx.put::<IrysDataTxMetadata>(*tx_id, metadata.into())?;
            }
            Ok(())
        };

        // Helper function to update commitment tx metadata in DB with min height semantics
        let update_commitment_tx_metadata =
            |tx: &TX, tx_id: &H256, block_height: u64| -> Result<(), DatabaseError> {
                // Read existing metadata from DB
                let existing = tx.get::<IrysCommitmentTxMetadata>(*tx_id)?;
                let mut metadata = existing.map(|w| w.0).unwrap_or_default();

                // Update with min height semantics
                metadata.included_height = Some(
                    metadata
                        .included_height
                        .map_or(block_height, |existing| existing.min(block_height)),
                );

                // Write back to DB if there's actual metadata
                if metadata.included_height.is_some() {
                    tx.put::<IrysCommitmentTxMetadata>(*tx_id, metadata.into())?;
                }
                Ok(())
            };

        for result in block_cursor.walk(None)? {
            let (_block_hash, compact_header) = result?;
            let block_header: IrysBlockHeader = compact_header.into();
            let block_height = block_header.height();

            blocks_processed += 1;

            // Process Submit ledger transactions - set included_height
            // Use iter().find() to safely handle blocks that may not have this ledger
            if let Some(submit_ledger) = block_header
                .data_ledgers
                .iter()
                .find(|l| l.ledger_id == DataLedger::Submit as u32)
            {
                for tx_id in &submit_ledger.tx_ids.0 {
                    update_data_tx_metadata(tx, tx_id, block_height, true, false)?;
                    data_tx_metadata_updates += 1;
                }
            }

            // Process Publish ledger transactions - set included_height and promoted_height
            // Use iter().find() to safely handle blocks that may not have this ledger
            if let Some(publish_ledger) = block_header
                .data_ledgers
                .iter()
                .find(|l| l.ledger_id == DataLedger::Publish as u32)
            {
                for tx_id in &publish_ledger.tx_ids.0 {
                    update_data_tx_metadata(tx, tx_id, block_height, true, true)?;
                    data_tx_metadata_updates += 1;
                }
            }

            // Process Commitment ledger transactions - set included_height
            for ledger in SystemLedger::ALL {
                if let Some(tx_ledger) = block_header
                    .system_ledgers
                    .iter()
                    .find(|l| l.ledger_id == ledger as u32)
                {
                    for tx_id in &tx_ledger.tx_ids.0 {
                        update_commitment_tx_metadata(tx, tx_id, block_height)?;
                        commitment_tx_metadata_updates += 1;
                    }
                }
            }
        }

        debug!(
            "Processed {} blocks, created {} data tx metadata entries, {} commitment tx metadata entries",
            blocks_processed, data_tx_metadata_updates, commitment_tx_metadata_updates
        );

        crate::set_database_schema_version(tx, DatabaseVersion::V2)?;
        debug!(
            "Migration from v1 to v2 completed: migrated {} transaction headers, processed {} blocks",
            total_migrated, blocks_processed
        );
        Ok(())
    }
}

mod v2_to_v3 {
    use super::*;
    use irys_types::DataRoot;
    use irys_types::{
        DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
        DataTransactionMetadata,
    };

    fn migrate_batch<TX>(
        tx: &TX,
        entries: &[(
            irys_types::H256,
            v2_structures::DataTransactionHeaderV1WithBundleFormat,
        )],
    ) -> eyre::Result<()>
    where
        TX: DbTxMut + DbTx + Debug,
    {
        for (tx_id, v2_header) in entries {
            // bundle_format was Option<u64> but values were always small (0 or 1
            // in practice). The new u8 field uses 0 for "None / no/custom format",
            // matching the documented "None == Some(0) for RLP" equivalence.
            // Use checked conversion so an out-of-range legacy value fails the
            // migration instead of silently truncating into metadata_format.
            let bundle_format_u64 = v2_header.bundle_format.unwrap_or(0);
            let metadata_format = u8::try_from(bundle_format_u64).map_err(|_| {
                eyre::eyre!(
                    "bundle_format value {bundle_format_u64} for tx {tx_id:?} \
                     does not fit in u8 metadata_format"
                )
            })?;

            let new_inner = DataTransactionHeaderV1 {
                id: v2_header.id,
                anchor: v2_header.anchor,
                signer: v2_header.signer,
                data_root: DataRoot(v2_header.data_root),
                data_size: v2_header.data_size,
                // Historical on-disk field `header_size` is the new `prefix_size`.
                prefix_size: v2_header.header_size,
                term_fee: v2_header.term_fee,
                ledger_id: v2_header.ledger_id,
                chain_id: v2_header.chain_id,
                signature: v2_header.signature,
                metadata_format,
                perm_fee: v2_header.perm_fee,
            };

            // Go through the public helper rather than `tx.put::<IrysDataTxHeaders>`
            let new_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: new_inner,
                metadata: DataTransactionMetadata::new(),
            });

            crate::insert_tx_header(tx, &new_header)?;
        }
        Ok(())
    }

    pub(crate) fn migrate<TX>(tx: &TX) -> eyre::Result<()>
    where
        TX: DbTxMut + DbTx + Debug,
    {
        debug!(
            "Migrating from v2 to v3: renaming bundle_format (Option<u64>) -> metadata_format (u8) on DataTransactionHeaderV1"
        );

        const BATCH_SIZE: usize = 10000;
        let total_migrated = walk_table_in_batches::<v2_structures::IrysDataTxHeadersV2, _, _, _>(
            tx,
            BATCH_SIZE,
            |tx_id, v2_compact_header| {
                let v2_structures::DataTransactionHeaderV2::V1(v2_inner) = v2_compact_header.0;
                (tx_id, v2_inner)
            },
            migrate_batch,
        )?;

        crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
        debug!(
            "Migration from v2 to v3 completed: migrated {} transaction headers",
            total_migrated
        );
        Ok(())
    }
}

/// Returns `true` when every table in `ConsensusTables::ALL` and `CacheTables::ALL`
/// inside `consensus` has zero entries (or does not exist in the environment).
pub fn is_consensus_db_empty(consensus: &DatabaseEnv) -> eyre::Result<bool> {
    use crate::tables::{CacheTables, ConsensusTables};
    use reth_db::Database as _;
    use reth_db::mdbx::Error as MdbxError;

    consensus.view(|tx| -> eyre::Result<bool> {
        for name in ConsensusTables::ALL
            .iter()
            .map(ConsensusTables::name)
            .chain(CacheTables::ALL.iter().map(CacheTables::name))
            .chain(std::iter::once(
                <legacy_cache_tables::CachedIngressLeaves as reth_db::table::Table>::NAME,
            ))
        {
            let table_db = match tx.inner().open_db(Some(name)) {
                Ok(db) => db,
                Err(MdbxError::NotFound) => continue,
                Err(e) => return Err(eyre::eyre!("open table {name}: {e}")),
            };
            let stats = tx
                .inner()
                .db_stat(table_db.dbi())
                .map_err(|e| eyre::eyre!("stat table {name}: {e}"))?;
            if stats.entries() > 0 {
                return Ok(false);
            }
        }
        Ok(true)
    })?
}

/// Checks for confirmed data transactions without decoding headers whose layout
/// depends on the database schema version.
pub(crate) fn database_contains_data_transactions(consensus: &DatabaseEnv) -> eyre::Result<bool> {
    use crate::tables::IrysDataTxHeaders;
    use reth_db::Database as _;

    Ok(consensus.view(|tx| tx.entries::<IrysDataTxHeaders>())?? != 0)
}

/// Reads the V5 header shape while treating each ingress-proof list as opaque bytes.
mod v5_header_scan {
    use alloy_primitives::B256;
    use irys_types::{
        Compact, H256, H256List, IrysAddress, IrysSignature, IrysTokenPrice, PoaData,
        SystemTransactionLedger, U256, UnixTimestampMs, VDFLimiterInfo,
    };

    /// Only `[0]` is the valid Compact encoding of an empty proof vector.
    #[derive(Clone, Copy, Debug, Default)]
    struct V5IngressProofsField {
        non_empty: bool,
    }

    impl Compact for V5IngressProofsField {
        fn to_compact<B>(&self, buf: &mut B) -> usize
        where
            B: bytes::BufMut + AsMut<[u8]>,
        {
            buf.put_u8(u8::from(self.non_empty));
            1
        }

        fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
            let Some((encoded, remaining)) = buf.get(..len).zip(buf.get(len..)) else {
                // Malformed proof framing is conservatively data-bearing.
                return (Self { non_empty: true }, &[]);
            };
            (
                Self {
                    non_empty: encoded != [0],
                },
                remaining,
            )
        }
    }

    #[derive(Debug, Compact)]
    struct V5DataTransactionLedgerScan {
        ledger_id: u32,
        tx_root: H256,
        tx_ids: H256List,
        total_chunks: u64,
        expires: Option<u64>,
        proofs: Option<V5IngressProofsField>,
        required_proof_count: Option<u8>,
    }

    #[derive(Debug, Compact)]
    struct V5BlockHeaderScan {
        block_hash: H256,
        signature: IrysSignature,
        height: u64,
        diff: U256,
        cumulative_diff: U256,
        solution_hash: H256,
        last_diff_timestamp: UnixTimestampMs,
        previous_solution_hash: H256,
        last_epoch_hash: H256,
        chunk_hash: H256,
        previous_block_hash: H256,
        previous_cumulative_diff: U256,
        poa: PoaData,
        reward_address: IrysAddress,
        reward_amount: U256,
        miner_address: IrysAddress,
        timestamp: UnixTimestampMs,
        system_ledgers: Vec<SystemTransactionLedger>,
        data_ledgers: Vec<V5DataTransactionLedgerScan>,
        evm_block_hash: B256,
        vdf_limiter_info: VDFLimiterInfo,
        oracle_irys_price: IrysTokenPrice,
        ema_irys_price: IrysTokenPrice,
        treasury: U256,
    }

    /// Scans every data ledger because validators never enforced the producer rule
    /// that Submit and term ledgers omit ingress proofs.
    pub(super) fn has_ingress_proofs(encoded: &[u8]) -> eyre::Result<bool> {
        let Some((&version, header)) = encoded.split_first() else {
            eyre::bail!("V5 block header is missing its version byte");
        };
        eyre::ensure!(
            version == 1,
            "unsupported V5 block header version {version}"
        );

        // Compact's decoder is infallible and panics on malformed framing. Legacy
        // proof payloads remain opaque, and malformed surrounding bytes become an error.
        let decoded =
            std::panic::catch_unwind(|| V5BlockHeaderScan::from_compact(header, header.len()))
                .map_err(|_| eyre::eyre!("malformed V5 block header Compact encoding"))?;
        let (header, remaining) = decoded;
        eyre::ensure!(remaining.is_empty(), "trailing bytes in V5 block header");

        Ok(header
            .data_ledgers
            .iter()
            .any(|ledger| ledger.proofs.is_some_and(|proofs| proofs.non_empty)))
    }
}

/// Same raw scan boot runs before it decodes a block header. Callers outside
/// this crate use it so a legacy proof is refused before a cache env is created
/// or a snapshot is purged. The scan stops once the stamp is V6.
pub fn database_contains_v5_ingress_proofs(consensus: &DatabaseEnv) -> eyre::Result<bool> {
    use crate::tables::IrysBlockHeaders;
    use reth_db::cursor::DbCursorRO as _;
    use reth_db_api::tables::RawTable;

    consensus.view_eyre(|tx| {
        let mut cursor = tx.cursor_read::<RawTable<IrysBlockHeaders>>()?;
        for row in cursor.walk(None)? {
            let (_, header) = row?;
            if v5_header_scan::has_ingress_proofs(header.raw_value())? {
                return Ok(true);
            }
        }
        Ok(false)
    })
}

fn read_checked_consensus_version(
    consensus: &DatabaseEnv,
) -> eyre::Result<Option<DatabaseVersion>> {
    use reth_db::Database as _;

    let Some(raw) = consensus.view(crate::database_schema_version)?? else {
        return Ok(None);
    };
    let version = DatabaseVersion::from_u32(raw).ok_or_else(|| {
        eyre::eyre!(
            "Consensus database schema version {} is newer than this binary supports \
             (version {}). Use the newer binary or restore from backup.",
            raw,
            u32::from(DatabaseVersion::CURRENT)
        )
    })?;
    Ok(Some(version))
}

/// Read-only consensus refusals. Nothing is written.
///
/// A newer stamp is refused. A pre-V5 stamp with a data transaction is refused.
/// A V5 or V6 stamp with a data transaction is refused. A stamp below V6 is
/// refused when a block header still carries a version-1 ingress proof.
pub fn refuse_unbootable_consensus(consensus: &DatabaseEnv) -> eyre::Result<()> {
    let stored = read_checked_consensus_version(consensus)?;
    // Version 1 data-tree proofs cannot be recovered or verified from the
    // version 2 commitment. Refuse before stamping or clearing either database.
    if stored.is_none_or(|version| version < DatabaseVersion::V5)
        && database_contains_data_transactions(consensus)?
    {
        return Err(DatabaseMigrationError::DataTransactionsBeforeDataTreeV2.into());
    }
    // V5 and V6 header bytes are not rewritten. A V7 stamp would make a reader
    // use the current decoder on them. Refuse before stamping either database.
    if matches!(stored, Some(DatabaseVersion::V5 | DatabaseVersion::V6))
        && database_contains_data_transactions(consensus)?
    {
        return Err(DatabaseMigrationError::DataTransactionsBeforeCurrentHeader.into());
    }
    // Legacy stamps share the header layout, including V2. Proofs use the V1
    // Compact shape. The scan stops before V6: that stamp was written only
    // after this scan, and V6→V7 does not change block headers. Validators
    // never enforced the producer rule that only Publish ledgers carry proofs,
    // so the scan reads every ledger.
    if stored.is_none_or(|version| version < DatabaseVersion::V6)
        && database_contains_v5_ingress_proofs(consensus)?
    {
        return Err(DatabaseMigrationError::BlockHeadersWithIngressProofV1.into());
    }
    Ok(())
}

/// Checks the database schema version on startup.
/// Migrates a compatible V0, V1, V2, V3, V4, V5, or V6 database to the current version.
/// Rejects a database version that is newer than the binary.
/// Does nothing when both versions match.
///
/// An unstamped empty consensus database is new.
/// The function stamps it with `DatabaseVersion::CURRENT`.
/// A non-empty unstamped consensus database is V0.
/// A compatible V0 database runs each migration through V7.
///
/// The V3→V4 migration moves cache tables from the consensus env to the separate cache env.
/// The V4→V5 migration clears the data cache tables in the cache env, because from V5 they
/// are keyed by the `data_commitment`. A missing cache version stamp after consensus is at
/// CURRENT is acceptable: the operator may have intentionally deleted the cache database.
/// A pre-V5 database with any confirmed data transaction is rejected before either environment
/// is changed because its version 1 data cannot be verified against version 2 commitments.
/// A V5 or V6 database with a data transaction is rejected.
/// Migration does not rewrite those header bytes.
/// A V7 stamp would make a reader use the current decoder on them.
/// A V6 database with no data transaction is stamped V7.
/// That stamp does not rewrite header bytes.
/// The cache data tables and the ingress tables are cleared in the same transaction as the cache stamp.
/// Rows keyed by the old data commitment are not valid under V7.
/// Every stamp below V6 is scanned for a non-empty proof list before any stamp write.
/// The scan includes an unstamped store and a V2 store.
/// V0 and V1 are scanned before the V1 to V2 migration decodes block headers.
/// Those stamps share the header layout.
/// Every ledger is scanned.
/// Validators never enforced the producer rule that only Publish ledgers carry proofs.
pub fn ensure_db_version_compatible(
    consensus: &DatabaseEnv,
    cache: &DatabaseEnv,
) -> eyre::Result<()> {
    use crate::db::IrysDatabaseExt as _;
    use reth_db::Database as _;

    let newer_version_err = |kind: &str, version: u32| {
        eyre::eyre!(
            "{kind} database schema version {version} is newer than this binary supports \
             (version {}). Use the newer binary or restore from backup.",
            u32::from(DatabaseVersion::CURRENT)
        )
    };
    let stamp_consensus = |target: DatabaseVersion| -> eyre::Result<()> {
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, target)?;
            Ok(())
        })
    };

    // Consensus refusals run before the cache-newer check. A newer cache stamp
    // must not hide a store this binary cannot read, and nothing is written yet.
    refuse_unbootable_consensus(consensus)?;
    let stored_consensus_version = read_checked_consensus_version(consensus)?;

    // Still before any stamp write, so a partial migration cannot follow a
    // cache this binary does not understand.
    let stored_cache_version = cache.view(crate::cache_database_schema_version)??;
    if let Some(cache_v) = stored_cache_version
        && cache_v > DatabaseVersion::CURRENT as u32
    {
        return Err(newer_version_err("Cache", cache_v));
    }

    // No version stamp → brand-new empty DB can be stamped CURRENT directly;
    // non-empty unstamped DB is V0, so stamp V1 and run the migration chain.
    let mut version = match stored_consensus_version {
        Some(version) => version,
        None => {
            let initial = if is_consensus_db_empty(consensus)? {
                debug!(
                    "Empty unstamped consensus DB — stamping CURRENT (V{}).",
                    DatabaseVersion::CURRENT as u32
                );
                DatabaseVersion::CURRENT
            } else {
                debug!("No consensus DB version stamp found — treating as V0, stamping V1.");
                DatabaseVersion::V1
            };
            stamp_consensus(initial)?;
            initial
        }
    };

    // Migrate forward one version at a time until we reach CURRENT.
    // The match enumerates every variant so the compiler forces an update
    // when a new DatabaseVersion is added.
    loop {
        match version {
            DatabaseVersion::V0 => {
                // Shouldn't happen (we stamp V1 above for unstamped DBs), but
                // handle defensively in case a V0 value was written explicitly.
                debug!("Explicit V0 stamp found — upgrading to V1.");
                stamp_consensus(DatabaseVersion::V1)?;
                version = DatabaseVersion::V1;
            }
            DatabaseVersion::V1 => {
                debug!("Applying migration from V1 to V2");
                consensus.update_eyre(|tx| {
                    v1_to_v2::migrate(tx)?;
                    Ok(())
                })?;
                version = DatabaseVersion::V2;
            }
            DatabaseVersion::V2 => {
                debug!("Applying migration from V2 to V3");
                consensus.update_eyre(|tx| {
                    v2_to_v3::migrate(tx)?;
                    Ok(())
                })?;
                version = DatabaseVersion::V3;
            }
            DatabaseVersion::V3 => {
                debug!("Applying migration from V3 to V4: cache DB split");
                v3_to_v4::migrate(consensus, cache)?;
                version = DatabaseVersion::V4;
            }
            DatabaseVersion::V4 => {
                debug!("Applying migration from V4 to V5: data cache keyed by data_commitment");
                v4_to_v5::migrate(consensus, cache)?;
                version = DatabaseVersion::V5;
            }
            DatabaseVersion::V5 => {
                debug!("Applying migration from V5 to V6: tx-bound ingress proofs");
                v5_to_v6::migrate(consensus, cache, stored_cache_version)?;
                version = DatabaseVersion::V6;
            }
            DatabaseVersion::V6 => {
                debug!("Applying migration from V6 to V7: data transaction header stamp");
                stamp_consensus(DatabaseVersion::V7)?;
                version = DatabaseVersion::V7;
            }
            DatabaseVersion::CURRENT => {
                debug!(
                    "Consensus database schema is up-to-date (V{})",
                    DatabaseVersion::CURRENT
                );
                break;
            }
        }
    }

    // -- cache side: stamp CURRENT if missing; reject newer versions --
    // A missing cache stamp after consensus reaches CURRENT is not an error: the
    // operator may have intentionally deleted the cache database.
    let current_cache_version = cache.view(crate::cache_database_schema_version)??;
    match current_cache_version {
        Some(raw) if raw == DatabaseVersion::CURRENT as u32 => return Ok(()),
        Some(raw) if raw > DatabaseVersion::CURRENT as u32 => {
            return Err(newer_version_err("Cache", raw));
        }
        _ => {}
    }

    // A crash can leave an older cache after consensus is current. V7 changes
    // the data commitment, so every earlier cache needs the full data clear.
    debug!(
        ?current_cache_version,
        "Clearing cache tables before stamping the current version"
    );
    cache.update_eyre(|tx| {
        v4_to_v5::clear_data_cache_tables(tx)?;
        v5_to_v6::clear_legacy_ingress_leaves(tx)?;
        tx.delete::<crate::tables::CacheMetadata>(
            crate::metadata::MetadataKey::IngressProofSweepCursor,
            None,
        )?;
        crate::set_cache_database_schema_version(tx, DatabaseVersion::CURRENT)?;
        Ok(())
    })?;
    Ok(())
}

/// V3 → V4: cache DB split.
///
/// Moves the five cache tables out of the consensus env into the cache env.
/// Idempotent and resumable: copies rows not yet in cache, then clears the
/// consensus side. Stamps both envs V4 before returning.
///
/// Rows are copied as raw bytes. This binary's cache types use the V5 layout,
/// which cannot decode a V3 row, and V4→V5 clears the copied rows.
mod v3_to_v4 {
    use super::*;
    use crate::db::sync_mdbx_env;
    use crate::tables::{
        CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots, IngressProofs,
    };
    use reth_db::cursor::DbCursorRO as _;
    use reth_db::mdbx::Error as MdbxError;
    use reth_db::transaction::{DbTx as _, DbTxMut as _};
    use reth_db_api::tables::{RawDupSort, RawKey, RawTable, RawValue};

    /// Cap on rows held in one copy batch. Metadata tables hit this first;
    /// `CachedChunks` is usually stopped earlier by [`BATCH_MAX_BYTES`].
    const BATCH_MAX_ROWS: usize = 10_000;
    /// Cap on value bytes in one copy batch. 10 000 × 256 KiB bodies would be
    /// ~2.5 GiB; 64 MiB keeps the upgrade path inside operator RAM.
    const BATCH_MAX_BYTES: usize = 64 * 1024 * 1024;

    /// Undecoded `(key, value)` rows of table `T`.
    type RawRows<T> = Vec<(
        RawKey<<T as reth_db::table::Table>::Key>,
        RawValue<<T as reth_db::table::Table>::Value>,
    )>;

    fn raw_row_bytes<V: reth_db_api::table::Value>(value: &RawValue<V>) -> usize {
        value.raw_value().len()
    }

    pub(super) fn migrate(consensus: &DatabaseEnv, cache: &DatabaseEnv) -> eyre::Result<()> {
        copy_and_clear_table::<CachedDataRoots, _>(consensus, cache, raw_row_bytes)?;
        copy_and_clear_dup::<CachedChunksIndex>(consensus, cache)?;
        copy_and_clear_table::<CachedChunks, _>(consensus, cache, raw_row_bytes)?;
        clear_optional_table::<legacy_cache_tables::CachedIngressLeaves>(consensus)?;
        clear_optional_table::<CachedIngressChunkRoots>(consensus)?;
        copy_and_clear_dup::<IngressProofs>(consensus, cache)?;

        // Stamp both sides V4. The consensus stamp is also written here so that
        // if the process dies between v3_to_v4::migrate and the outer loop
        // resuming, a re-run will skip the copy (cache already has the rows)
        // and arrive at a consistent state.
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V4)?;
            Ok(())
        })?;
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V4)?;
            Ok(())
        })?;
        debug!("V3 → V4 migration complete");
        Ok(())
    }

    fn copy_and_clear_table<T, F>(
        consensus: &DatabaseEnv,
        cache: &DatabaseEnv,
        payload_bytes: F,
    ) -> eyre::Result<()>
    where
        T: reth_db::table::Table + 'static,
        T::Key: Clone,
        F: Fn(&RawValue<T::Value>) -> usize,
    {
        copy_table::<T, F>(consensus, cache, payload_bytes)?;
        sync_mdbx_env(cache)?;
        clear_optional_table::<T>(consensus)
    }

    fn copy_and_clear_dup<T>(consensus: &DatabaseEnv, cache: &DatabaseEnv) -> eyre::Result<()>
    where
        T: reth_db::table::DupSort + 'static,
        T::Key: Clone,
        T::Value: Clone,
    {
        copy_dup_table::<T>(consensus, cache)?;
        sync_mdbx_env(cache)?;
        clear_optional_table::<T>(consensus)
    }

    /// Copy a non-dupsort table row-by-row from consensus into cache, skipping
    /// rows already present in cache (idempotent on re-run).
    ///
    /// Returns Ok(0) if the table doesn't exist in the consensus DB (e.g. a
    /// fresh DB that was never opened with the old combined table set).
    fn copy_table<T, F>(
        consensus: &DatabaseEnv,
        cache: &DatabaseEnv,
        payload_bytes: F,
    ) -> eyre::Result<usize>
    where
        T: reth_db::table::Table + 'static,
        T::Key: Clone,
        F: Fn(&RawValue<T::Value>) -> usize,
    {
        copy_table_limited::<T, F>(
            consensus,
            cache,
            BATCH_MAX_ROWS,
            BATCH_MAX_BYTES,
            payload_bytes,
        )
    }

    pub(super) fn copy_table_limited<T, F>(
        consensus: &DatabaseEnv,
        cache: &DatabaseEnv,
        max_rows: usize,
        max_bytes: usize,
        payload_bytes: F,
    ) -> eyre::Result<usize>
    where
        T: reth_db::table::Table + 'static,
        T::Key: Clone,
        F: Fn(&RawValue<T::Value>) -> usize,
    {
        let mut total = 0_usize;
        let mut last_key: Option<RawKey<T::Key>> = None;
        loop {
            let batch_result: eyre::Result<RawRows<T>> = consensus.view_eyre(|tx| {
                let mut cursor = tx.cursor_read::<RawTable<T>>()?;
                let mut walker = match last_key.clone() {
                    Some(ref k) => cursor.walk(Some(k.clone()))?,
                    None => cursor.walk(None)?,
                };
                // Inclusive walk: the resume key is the last row of the previous
                // batch. Propagate cursor errors; a silent skip hid them.
                if last_key.is_some() {
                    walker.next().transpose()?;
                }
                let mut out = Vec::new();
                let mut bytes = 0_usize;
                loop {
                    if out.len() >= max_rows {
                        break;
                    }
                    match walker.next() {
                        Some(Ok(row)) => {
                            let row_bytes = payload_bytes(&row.1);
                            if !out.is_empty() && bytes.saturating_add(row_bytes) > max_bytes {
                                // Leave this row for the next batch. The walker is
                                // dropped; the next read resumes after `last_key`.
                                break;
                            }
                            bytes = bytes.saturating_add(row_bytes);
                            out.push(row);
                        }
                        Some(Err(error)) => return Err(error.into()),
                        None => break,
                    }
                }
                Ok(out)
            });
            let batch = match batch_result {
                Ok(batch) => batch,
                Err(error) if is_table_open_error(&error) => {
                    // If the table doesn't exist in this DB (e.g. a fresh consensus DB
                    // opened with ConsensusTables::ALL that never had cache tables),
                    // treat it as empty and stop.
                    debug!(table = T::NAME, "table not found in consensus DB, skipping");
                    break;
                }
                Err(error) => return Err(error),
            };
            if batch.is_empty() {
                break;
            }
            last_key = batch.last().map(|(k, _)| k.clone());
            let batch_len = batch.len();
            cache.update_eyre(|tx| {
                for (k, v) in batch {
                    // Skip if already present (idempotent on resume).
                    if tx.get::<RawTable<T>>(k.clone())?.is_some() {
                        continue;
                    }
                    tx.put::<RawTable<T>>(k, v)?;
                }
                Ok(())
            })?;
            total += batch_len;
        }
        debug!(table = T::NAME, total, "copied table");
        Ok(total)
    }

    /// Copy a DupSort table from consensus into cache.
    ///
    /// Reads all rows in a single pass rather than paginating:
    ///   1. The cache size is bounded by the operator's config (typically
    ///      single-digit GBs at most). CachedChunksIndex, CachedIngressChunkRoots
    ///      and IngressProofs are small relative to the cache itself.
    ///   2. The migration runs at startup before any service starts, so
    ///      memory pressure is bounded to this one task. A future refactor
    ///      could page the dupsort scan; until we see real problems on
    ///      production-scale DBs, the simple version wins.
    ///   3. Idempotency is provided by MDBX's UPSERT semantics: reinserting
    ///      an exact (key, value) pair is a no-op, so re-runs are cheap.
    ///
    /// Returns Ok(0) if the table doesn't exist in the consensus DB.
    fn copy_dup_table<T>(consensus: &DatabaseEnv, cache: &DatabaseEnv) -> eyre::Result<usize>
    where
        T: reth_db::table::DupSort + 'static,
        T::Key: Clone,
        T::Value: Clone,
    {
        let all_rows_result: eyre::Result<RawRows<T>> = consensus.view_eyre(|tx| {
            let mut cursor = tx.cursor_dup_read::<RawDupSort<T>>()?;
            let walker = cursor.walk(None)?;
            walker
                .map(|r| r.map_err(eyre::Error::from))
                .collect::<eyre::Result<Vec<_>>>()
        });
        let all_rows = match all_rows_result {
            Ok(rows) => rows,
            Err(error) if is_table_open_error(&error) => {
                debug!(table = T::NAME, "table not found in consensus DB, skipping");
                return Ok(0);
            }
            Err(error) => return Err(error),
        };
        let total = all_rows.len();
        if total == 0 {
            debug!(table = T::NAME, "nothing to copy");
            return Ok(0);
        }
        cache.update_eyre(|tx| {
            for (k, v) in all_rows {
                // MDBX UPSERT: re-inserting an existing exact (key, value) is a no-op.
                tx.put::<RawDupSort<T>>(k, v)?;
            }
            Ok(())
        })?;
        debug!(table = T::NAME, total, "copied dupsort table");
        Ok(total)
    }

    fn clear_optional_table<T: reth_db_api::table::Table>(env: &DatabaseEnv) -> eyre::Result<()> {
        // If the table doesn't exist in this DB, clearing is a no-op.
        match env.update_eyre(|tx| {
            tx.clear::<T>()?;
            Ok(())
        }) {
            Err(error) if is_table_open_error(&error) => Ok(()),
            other => other,
        }
    }

    /// True when MDBX reports the named table was never created in this env.
    /// Other `DatabaseError::Open` causes (corruption, map full, …) must fail
    /// the migration, not skip the table and stamp V4.
    pub(super) fn is_table_open_error(error: &eyre::Error) -> bool {
        error.chain().any(|cause| {
            cause.downcast_ref::<DatabaseError>().is_some_and(|database_error| {
                matches!(database_error, DatabaseError::Open(info) if *info == MdbxError::NotFound.into())
            })
        })
    }
}

/// V4 → V5: data keyed by `data_commitment`.
///
/// Clears the data cache tables in the cache env, whose rows are keyed by the
/// data root. From V5 those tables are keyed by the `data_commitment`, so an
/// old row is unreachable or wrong. The V5 `CachedDataRoot` row also has no
/// size confirmation flag, and the V5 `CachedChunk` row adds the commitment and
/// the chunk index; the clear covers those layout changes too. The consensus
/// env gets only its stamp. `clear` drops rows without decoding them.
mod v4_to_v5 {
    use super::*;
    use crate::tables::{
        CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots, IngressProofs,
    };

    /// Clears the five data cache tables of a cache env transaction.
    pub(super) fn clear_data_cache_tables<TX: DbTxMut>(tx: &TX) -> Result<(), DatabaseError> {
        tx.clear::<CachedDataRoots>()?;
        tx.clear::<CachedChunksIndex>()?;
        tx.clear::<CachedChunks>()?;
        tx.clear::<CachedIngressChunkRoots>()?;
        tx.clear::<IngressProofs>()?;
        Ok(())
    }

    /// Consensus at V4 requires the data clear even if the cache already has a
    /// V5 stamp: the cache transaction commits before the consensus stamp, so
    /// that combination is an interrupted migration. The clear is idempotent.
    pub(super) fn migrate(consensus: &DatabaseEnv, cache: &DatabaseEnv) -> eyre::Result<()> {
        cache.update_eyre(|tx| {
            clear_data_cache_tables(tx)?;
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })?;
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })?;
        debug!("V4 → V5 migration complete");
        Ok(())
    }
}

/// V5 → V6: transaction-bound proofs and signer-bound compact chunk roots.
mod v5_to_v6 {
    use super::*;
    use crate::tables::{CachedIngressChunkRoots, IngressProofs};
    use reth_db::mdbx::Error as MdbxError;

    pub(super) fn clear_legacy_ingress_leaves<TX: DbTxMut>(tx: &TX) -> Result<(), DatabaseError> {
        match tx.clear::<legacy_cache_tables::CachedIngressLeaves>() {
            Ok(()) => Ok(()),
            Err(DatabaseError::Open(info)) if info == MdbxError::NotFound.into() => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub(super) fn clear_ingress_cache_tables<TX: DbTxMut>(tx: &TX) -> Result<(), DatabaseError> {
        tx.clear::<CachedIngressChunkRoots>()?;
        tx.clear::<IngressProofs>()?;
        clear_legacy_ingress_leaves(tx)
    }

    /// A V6 cache stamp certifies that data rows are V5-compatible and ingress
    /// rows are V6-compatible. For a pre-V5 entry cache, both clears and the
    /// cache stamp share one transaction so a crash cannot expose old data rows
    /// under V6. The consensus stamp commits only after that transaction.
    pub(super) fn migrate(
        consensus: &DatabaseEnv,
        cache: &DatabaseEnv,
        entry_cache_version: Option<u32>,
    ) -> eyre::Result<()> {
        cache.update_eyre(|tx| {
            if entry_cache_version.is_none_or(|version| version < DatabaseVersion::V5 as u32) {
                v4_to_v5::clear_data_cache_tables(tx)?;
            }
            clear_ingress_cache_tables(tx)?;
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V6)?;
            Ok(())
        })?;
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V6)?;
            Ok(())
        })?;
        debug!("V5 → V6 migration complete");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db_cache::{
        CachedChunk, CachedChunkIndexEntry, CachedChunkIndexMetadata, CachedDataRoot,
        CachedIngressChunkRoot, CachedIngressChunkRootKey,
    };
    use crate::metadata::MetadataKey;
    use crate::tables::{
        CacheMetadata, CacheTables, CachedChunks, CachedChunksIndex, CachedDataRoots,
        CachedIngressChunkRoots, CompactCachedIngressProof, ConsensusTables, IngressProofs,
        IrysBlockHeaders, IrysBlockIndexItems, IrysCommitmentTxMetadata, IrysCommitments,
        IrysDataTxHeaders, IrysDataTxMetadata, Metadata, MigratedBlockHashes,
    };
    use crate::{IrysDatabaseArgs as _, open_or_create_db};
    use alloy_primitives::B256;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::ingress::CachedIngressProof;
    use irys_types::{
        Base64, BlockIndexItem, BoundedFee, ChunkKey, CommitmentTransaction, Compact,
        ConsensusConfig, DataCommitment, DataLedger, DataRoot, DataTransactionHeader,
        DataTransactionLedger, DataTransactionMetadata, DatabaseVersion, H256, H256List,
        IrysAddress, IrysBlockHeader, IrysBlockHeaderV1, IrysSignature, IrysTokenPrice,
        LedgerIndexItem, PoaData, SystemLedger, SystemTransactionLedger, TxChunkOffset, U256,
        UnixTimestamp, UnixTimestampMs, VDFLimiterInfo,
    };
    use reth_db::cursor::DbDupCursorRO as _;
    use reth_db::mdbx::{DatabaseArguments, Error as MdbxError};
    use reth_db_api::table::Decompress;
    use reth_db_api::tables::{RawDupSort, RawKey, RawTable, RawValue};
    use reth_db_api::transaction::{DbTx as _, DbTxMut as _};
    use reth_db_api::{Database as _, DatabaseError};
    use rstest::rstest;

    #[derive(Clone, Debug, Compact)]
    enum V5IngressProof {
        V1(V5IngressProofV1),
    }

    impl Default for V5IngressProof {
        fn default() -> Self {
            Self::V1(V5IngressProofV1::default())
        }
    }

    #[derive(Clone, Debug, Default, Compact)]
    struct V5IngressProofV1 {
        signature: IrysSignature,
        data_commitment: DataCommitment,
        proof: H256,
        chain_id: u64,
        anchor: H256,
    }

    #[derive(Clone, Debug, Default, Compact)]
    struct V5IngressProofsList(Vec<V5IngressProof>);

    #[derive(Clone, Debug, Default, Compact)]
    struct V5DataTransactionLedger {
        ledger_id: u32,
        tx_root: H256,
        tx_ids: H256List,
        total_chunks: u64,
        expires: Option<u64>,
        proofs: Option<V5IngressProofsList>,
        required_proof_count: Option<u8>,
    }

    #[derive(Clone, Debug, Default, Compact)]
    struct V5IrysBlockHeaderV1 {
        block_hash: H256,
        signature: IrysSignature,
        height: u64,
        diff: U256,
        cumulative_diff: U256,
        solution_hash: H256,
        last_diff_timestamp: UnixTimestampMs,
        previous_solution_hash: H256,
        last_epoch_hash: H256,
        chunk_hash: H256,
        previous_block_hash: H256,
        previous_cumulative_diff: U256,
        poa: PoaData,
        reward_address: IrysAddress,
        reward_amount: U256,
        miner_address: IrysAddress,
        timestamp: UnixTimestampMs,
        system_ledgers: Vec<SystemTransactionLedger>,
        data_ledgers: Vec<V5DataTransactionLedger>,
        evm_block_hash: B256,
        vdf_limiter_info: VDFLimiterInfo,
        oracle_irys_price: IrysTokenPrice,
        ema_irys_price: IrysTokenPrice,
        treasury: U256,
    }

    /// Header bytes still stored under V5 and V6: `prefix_hash` sits before the fees.
    #[derive(Clone, Debug, Default, Compact)]
    struct LegacyPrefixHashHeader {
        id: H256,
        anchor: H256,
        signer: IrysAddress,
        data_tree_root: H256,
        data_size: u64,
        prefix_size: u64,
        prefix_hash: H256,
        term_fee: BoundedFee,
        ledger_id: u32,
        chain_id: u64,
        signature: IrysSignature,
        metadata_format: u8,
        perm_fee: Option<BoundedFee>,
    }

    struct DbPair {
        consensus: DatabaseEnv,
        cache: DatabaseEnv,
        c_dir: irys_testing_utils::utils::tempfile::TempDir,
        k_dir: irys_testing_utils::utils::tempfile::TempDir,
    }

    impl DbPair {
        fn new() -> Self {
            let c_dir = TempDirBuilder::new().build();
            let k_dir = TempDirBuilder::new().build();
            let consensus = open_or_create_db(
                c_dir.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            let cache = open_or_create_db(
                k_dir.path(),
                CacheTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            Self {
                consensus,
                cache,
                c_dir,
                k_dir,
            }
        }

        /// Opens a pair whose consensus env also has the legacy V3 cache tables.
        fn with_legacy_cache_tables() -> Self {
            let mut pair = Self::new();
            pair.consensus
                .create_and_track_tables_for::<CacheTables>()
                .unwrap();
            pair.consensus
                .create_and_track_tables_for::<legacy_cache_tables::LegacyCacheTables>()
                .unwrap();
            pair
        }

        fn reopen(self) -> Self {
            let Self {
                consensus,
                cache,
                c_dir,
                k_dir,
            } = self;
            drop(consensus);
            drop(cache);
            let consensus = open_or_create_db(
                c_dir.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            let cache = open_or_create_db(
                k_dir.path(),
                CacheTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            Self {
                consensus,
                cache,
                c_dir,
                k_dir,
            }
        }

        fn stamp(&self, consensus_v: Option<DatabaseVersion>, cache_v: Option<DatabaseVersion>) {
            if let Some(v) = consensus_v {
                self.consensus
                    .update_eyre(|tx| Ok(crate::set_database_schema_version(tx, v)?))
                    .unwrap();
            }
            if let Some(v) = cache_v {
                self.cache
                    .update_eyre(|tx| Ok(crate::set_cache_database_schema_version(tx, v)?))
                    .unwrap();
            }
        }

        fn versions(&self) -> (Option<u32>, Option<u32>) {
            (
                self.consensus
                    .view(|tx| crate::database_schema_version(tx).unwrap())
                    .unwrap(),
                self.cache
                    .view(|tx| crate::cache_database_schema_version(tx).unwrap())
                    .unwrap(),
            )
        }

        fn tx_ids(&self) -> (u64, u64) {
            (
                self.consensus.view(|tx| tx.inner().id()).unwrap().unwrap(),
                self.cache.view(|tx| tx.inner().id()).unwrap().unwrap(),
            )
        }
    }

    fn insert_v5_header_raw<TX: DbTxMut>(
        tx: &TX,
        block_hash: H256,
        ledger: DataLedger,
        proof_count: usize,
    ) -> Result<(), DatabaseError> {
        let mut bytes = vec![1];
        V5IrysBlockHeaderV1 {
            data_ledgers: vec![V5DataTransactionLedger {
                ledger_id: ledger as u32,
                proofs: Some(V5IngressProofsList(vec![
                    V5IngressProof::default();
                    proof_count
                ])),
                ..Default::default()
            }],
            ..Default::default()
        }
        .to_compact(&mut bytes);
        tx.put::<RawTable<IrysBlockHeaders>>(RawKey::new(block_hash), RawValue::from_vec(bytes))
    }

    fn legacy_prefix_hash_header_row() -> (H256, Vec<u8>) {
        let header = LegacyPrefixHashHeader {
            id: H256::repeat_byte(9),
            data_tree_root: H256::repeat_byte(3),
            prefix_hash: H256::repeat_byte(4),
            ..Default::default()
        };
        let mut bytes = Vec::new();
        irys_types::compact_with_discriminant(1, &header, &mut bytes);
        // Verify this legacy layout does not round-trip under the current decoder.
        let mut current = Vec::new();
        DataTransactionHeader::default().to_compact(&mut current);
        assert_ne!(bytes.len(), current.len());
        if let Ok(out) = std::panic::catch_unwind(|| {
            let (decoded, _) = DataTransactionHeader::from_compact(&bytes, bytes.len());
            let mut out = Vec::new();
            decoded.to_compact(&mut out);
            out
        }) {
            assert_ne!(out, bytes);
        }
        (header.id, bytes)
    }

    fn seed_all_cache_tables(
        cache: &DatabaseEnv,
        tag: u8,
        cursor: Option<Vec<u8>>,
    ) -> eyre::Result<(DataCommitment, ChunkKey)> {
        let commitment = DataCommitment(H256::repeat_byte(tag));
        let tx_offset = TxChunkOffset::from(u32::from(tag));
        let chunk_key = irys_types::data_tree::chunk_key(commitment, tx_offset);
        let address = IrysAddress::from([tag.wrapping_add(1); 20]);
        cache.update_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                commitment,
                CachedDataRoot {
                    data_size: 35,
                    data_root: DataRoot(H256::repeat_byte(tag.wrapping_add(2))),
                    txid_set: vec![H256::repeat_byte(tag.wrapping_add(3))],
                    block_set: vec![H256::repeat_byte(tag.wrapping_add(4))],
                    expiry_height: Some(99),
                    cached_at: UnixTimestamp::from_secs(7),
                },
            )?;
            tx.put::<CachedChunksIndex>(
                commitment,
                CachedChunkIndexEntry {
                    index: tx_offset,
                    meta: CachedChunkIndexMetadata {
                        chunk_key,
                        chunk_path_hash: H256::repeat_byte(tag.wrapping_add(5)),
                        updated_at: UnixTimestamp::from_secs(8),
                    },
                },
            )?;
            tx.put::<CachedChunks>(
                chunk_key,
                CachedChunk {
                    data_commitment: commitment,
                    tx_offset,
                    chunk: Some(Base64(vec![5_u8; 35])),
                    data_path: Base64(vec![6_u8; 64]),
                },
            )?;
            tx.put::<CachedIngressChunkRoots>(
                CachedIngressChunkRootKey {
                    data_commitment: commitment,
                    address,
                },
                CachedIngressChunkRoot {
                    tx_offset,
                    signer_chunk_root: H256::repeat_byte(tag.wrapping_add(6)),
                },
            )?;
            tx.put::<IngressProofs>(
                H256::repeat_byte(tag.wrapping_add(7)),
                CompactCachedIngressProof(CachedIngressProof {
                    address,
                    ..Default::default()
                }),
            )?;
            if let Some(c) = cursor {
                tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, c)?;
            }
            Ok(())
        })?;
        Ok((commitment, chunk_key))
    }

    fn assert_all_cache_counts(db: &DatabaseEnv, expected: usize) -> eyre::Result<()> {
        let tx = db.tx()?;
        assert_eq!(tx.entries::<CachedDataRoots>()?, expected);
        assert_eq!(tx.entries::<CachedChunksIndex>()?, expected);
        assert_eq!(tx.entries::<CachedChunks>()?, expected);
        assert_eq!(tx.entries::<CachedIngressChunkRoots>()?, expected);
        assert_eq!(tx.entries::<IngressProofs>()?, expected);
        Ok(())
    }

    #[test]
    fn v1_to_v2_migrates_headers_and_fills_metadata_from_blocks() -> eyre::Result<()> {
        let pair = DbPair::new();
        pair.stamp(Some(DatabaseVersion::V1), None);
        assert_eq!(pair.versions().0, Some(DatabaseVersion::V1 as u32));

        let (tx_p100, tx_p200, tx_none) = (H256::random(), H256::random(), H256::random());
        let (submit_tx, publish_tx, commit_tx) = (H256::random(), H256::random(), H256::random());
        pair.consensus.update_eyre(|tx| {
            for (id, promoted_height) in [
                (tx_p100, Some(100)),
                (tx_p200, Some(200)),
                (tx_none, None),
                (submit_tx, None),
                (publish_tx, Some(150)),
            ] {
                let old = old_structures::DataTransactionHeaderOld::V1(
                    old_structures::DataTransactionHeaderV1WithPromotedHeight {
                        id,
                        promoted_height,
                        ..Default::default()
                    },
                );
                tx.put::<old_structures::IrysDataTxHeadersOld>(
                    id,
                    old_structures::CompactTxHeaderOld(old),
                )?;
            }
            // Block@100 Submit, Block@200 Publish, Block@300 Commitment.
            let b100 = H256::random();
            tx.put::<IrysBlockHeaders>(
                b100,
                IrysBlockHeader::V1(IrysBlockHeaderV1 {
                    block_hash: b100,
                    height: 100,
                    data_ledgers: vec![DataTransactionLedger {
                        ledger_id: DataLedger::Submit as u32,
                        tx_ids: H256List(vec![submit_tx]),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .into(),
            )?;
            let b200 = H256::random();
            tx.put::<IrysBlockHeaders>(
                b200,
                IrysBlockHeader::V1(IrysBlockHeaderV1 {
                    block_hash: b200,
                    height: 200,
                    data_ledgers: vec![DataTransactionLedger {
                        ledger_id: DataLedger::Publish as u32,
                        tx_ids: H256List(vec![publish_tx]),
                        ..Default::default()
                    }],
                    ..Default::default()
                })
                .into(),
            )?;
            let b300 = H256::random();
            tx.put::<IrysBlockHeaders>(
                b300,
                IrysBlockHeader::V1(IrysBlockHeaderV1 {
                    block_hash: b300,
                    height: 300,
                    system_ledgers: vec![SystemTransactionLedger {
                        ledger_id: SystemLedger::Commitment as u32,
                        tx_ids: H256List(vec![commit_tx]),
                    }],
                    ..Default::default()
                })
                .into(),
            )?;
            Ok(())
        })?;

        pair.consensus
            .update_eyre(|tx| Ok(v1_to_v2::migrate(tx)?))?;
        assert_eq!(pair.versions().0, Some(DatabaseVersion::V2 as u32));

        let tx = pair.consensus.tx()?;
        for id in [tx_p100, tx_p200, tx_none, submit_tx, publish_tx] {
            let v2_structures::DataTransactionHeaderV2::V1(inner) = tx
                .get::<v2_structures::IrysDataTxHeadersV2>(id)?
                .expect("migrated V2 header")
                .0;
            assert_eq!(inner.id, id);
        }
        assert_eq!(
            tx.get::<IrysDataTxMetadata>(tx_p100)?.unwrap().0,
            DataTransactionMetadata {
                included_height: None,
                promoted_height: Some(100),
            }
        );
        assert_eq!(
            tx.get::<IrysDataTxMetadata>(tx_p200)?.unwrap().0,
            DataTransactionMetadata {
                included_height: None,
                promoted_height: Some(200),
            }
        );
        assert!(tx.get::<IrysDataTxMetadata>(tx_none)?.is_none());
        assert_eq!(
            tx.get::<IrysDataTxMetadata>(submit_tx)?.unwrap().0,
            DataTransactionMetadata {
                included_height: Some(100),
                promoted_height: None,
            }
        );
        // Min semantics: min(150 from old header, 200 from Publish block) = 150.
        assert_eq!(
            tx.get::<IrysDataTxMetadata>(publish_tx)?.unwrap().0,
            DataTransactionMetadata {
                included_height: Some(200),
                promoted_height: Some(150),
            }
        );
        assert_eq!(
            tx.get::<IrysCommitmentTxMetadata>(commit_tx)?
                .unwrap()
                .0
                .included_height,
            Some(300)
        );
        Ok(())
    }

    #[test]
    fn v2_to_v3_renames_bundle_format_preserves_metadata_and_rejects_overflow() -> eyre::Result<()>
    {
        let pair = DbPair::new();
        pair.stamp(Some(DatabaseVersion::V2), None);
        let (tx_none, tx_zero, tx_one) = (H256::random(), H256::random(), H256::random());
        let meta_none = DataTransactionMetadata {
            included_height: Some(10),
            promoted_height: None,
        };
        let meta_zero = DataTransactionMetadata {
            included_height: Some(20),
            promoted_height: Some(25),
        };
        pair.consensus.update_eyre(|tx| {
            for (id, bundle_format) in [(tx_none, None), (tx_zero, Some(0)), (tx_one, Some(1))] {
                let h = v2_structures::DataTransactionHeaderV2::V1(
                    v2_structures::DataTransactionHeaderV1WithBundleFormat {
                        id,
                        bundle_format,
                        ..Default::default()
                    },
                );
                tx.put::<v2_structures::IrysDataTxHeadersV2>(
                    id,
                    v2_structures::CompactTxHeaderV2(h),
                )?;
            }
            tx.put::<IrysDataTxMetadata>(tx_none, meta_none.into())?;
            tx.put::<IrysDataTxMetadata>(tx_zero, meta_zero.into())?;
            Ok(())
        })?;

        pair.consensus.update_eyre(v2_to_v3::migrate)?;
        assert_eq!(pair.versions().0, Some(DatabaseVersion::V3 as u32));

        let tx = pair.consensus.tx()?;
        assert_eq!(
            tx.get::<IrysDataTxHeaders>(tx_none)?
                .unwrap()
                .0
                .metadata_format,
            0
        );
        assert_eq!(
            tx.get::<IrysDataTxHeaders>(tx_zero)?
                .unwrap()
                .0
                .metadata_format,
            0
        );
        assert_eq!(
            tx.get::<IrysDataTxHeaders>(tx_one)?
                .unwrap()
                .0
                .metadata_format,
            1
        );
        assert_eq!(tx.get::<IrysDataTxMetadata>(tx_none)?.unwrap().0, meta_none);
        assert_eq!(tx.get::<IrysDataTxMetadata>(tx_zero)?.unwrap().0, meta_zero);
        assert!(tx.get::<IrysDataTxMetadata>(tx_one)?.is_none());

        // bundle_format > u8::MAX must fail instead of silently truncating.
        let overflow_pair = DbPair::new();
        overflow_pair.stamp(Some(DatabaseVersion::V2), None);
        let bad_id = H256::random();
        overflow_pair.consensus.update_eyre(|tx| {
            let h = v2_structures::DataTransactionHeaderV2::V1(
                v2_structures::DataTransactionHeaderV1WithBundleFormat {
                    id: bad_id,
                    bundle_format: Some(u64::from(u8::MAX) + 1),
                    ..Default::default()
                },
            );
            tx.put::<v2_structures::IrysDataTxHeadersV2>(
                bad_id,
                v2_structures::CompactTxHeaderV2(h),
            )?;
            Ok(())
        })?;
        assert!(
            overflow_pair
                .consensus
                .update_eyre(v2_to_v3::migrate)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn v3_to_v4_split_batching_idempotency_and_legacy_layout_drop() -> eyre::Result<()> {
        // 1. Undecodable raw V3 cache rows move without decoding and are dropped at V4->V5.
        fn decodes<V: Decompress>(bytes: &[u8]) -> bool {
            matches!(std::panic::catch_unwind(|| V::decompress(bytes)), Ok(Ok(_)))
        }
        let old_val = vec![0xFF_u8];
        assert!(!decodes::<CachedDataRoot>(&old_val));
        assert!(!decodes::<CachedChunkIndexEntry>(&old_val));
        assert!(!decodes::<CachedChunk>(&old_val));
        assert!(!decodes::<CachedIngressChunkRoot>(&old_val));
        assert!(!decodes::<CompactCachedIngressProof>(&old_val));

        let raw_pair = DbPair::with_legacy_cache_tables();
        let commitment_tx =
            CommitmentTransaction::new_stake(&ConsensusConfig::testing(), H256::repeat_byte(3));
        raw_pair.consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
            crate::insert_commitment_tx(tx, &commitment_tx)?;
            let dr_key = vec![5_u8; 32];
            tx.put::<RawTable<CachedDataRoots>>(
                RawKey::from_vec(dr_key.clone()),
                RawValue::from_vec(old_val.clone()),
            )?;
            tx.put::<RawDupSort<CachedChunksIndex>>(
                RawKey::from_vec(dr_key.clone()),
                RawValue::from_vec(old_val.clone()),
            )?;
            tx.put::<RawTable<CachedChunks>>(
                RawKey::from_vec(dr_key.clone()),
                RawValue::from_vec(old_val.clone()),
            )?;
            tx.put::<RawDupSort<CachedIngressChunkRoots>>(
                RawKey::from_vec(vec![5_u8; 52]),
                RawValue::from_vec(old_val.clone()),
            )?;
            tx.put::<RawDupSort<IngressProofs>>(
                RawKey::from_vec(dr_key),
                RawValue::from_vec(old_val),
            )?;
            Ok(())
        })?;
        ensure_db_version_compatible(&raw_pair.consensus, &raw_pair.cache)?;
        assert_eq!(raw_pair.versions(), (Some(7), Some(7)));
        assert_all_cache_counts(&raw_pair.consensus, 0)?;
        assert_all_cache_counts(&raw_pair.cache, 0)?;
        assert_eq!(
            raw_pair
                .consensus
                .tx()?
                .get::<IrysCommitments>(commitment_tx.id())?
                .map(|s| s.0),
            Some(commitment_tx)
        );

        // 2. Direct V3->V4 copies CachedDataRoots, clears CachedIngressChunkRoots (2 dup rows), is idempotent.
        let pair = DbPair::with_legacy_cache_tables();
        let dr_key = DataCommitment(H256::repeat_byte(1));
        let ing_key = CachedIngressChunkRootKey {
            data_commitment: DataCommitment(H256::repeat_byte(2)),
            address: IrysAddress::from([3_u8; 20]),
        };
        pair.consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
            tx.put::<CachedDataRoots>(dr_key, CachedDataRoot::default())?;
            for (off, byte) in [(0, 4), (1, 5)] {
                tx.put::<CachedIngressChunkRoots>(
                    ing_key,
                    CachedIngressChunkRoot {
                        tx_offset: off.into(),
                        signer_chunk_root: H256::repeat_byte(byte),
                    },
                )?;
            }
            Ok(())
        })?;
        v3_to_v4::migrate(&pair.consensus, &pair.cache)?;
        assert_eq!(pair.versions(), (Some(4), Some(4)));
        assert!(pair.cache.tx()?.get::<CachedDataRoots>(dr_key)?.is_some());
        assert_eq!(pair.consensus.tx()?.entries::<CachedDataRoots>()?, 0);
        assert_eq!(
            pair.consensus.tx()?.entries::<CachedIngressChunkRoots>()?,
            0
        );
        let migrated_leaves: Vec<_> = pair
            .cache
            .tx()?
            .cursor_dup_read::<CachedIngressChunkRoots>()?
            .walk_dup(Some(ing_key), None)?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(migrated_leaves.is_empty());
        // Idempotent re-run preserves row counts.
        v3_to_v4::migrate(&pair.consensus, &pair.cache)?;
        assert_eq!(pair.cache.tx()?.entries::<CachedDataRoots>()?, 1);
        assert_eq!(pair.cache.tx()?.entries::<CachedIngressChunkRoots>()?, 0);

        // 3. copy_table_limited resumes across 2-row batches.
        let batch_pair = DbPair::with_legacy_cache_tables();
        let keys: Vec<_> = (1_u8..=5)
            .map(|b| DataCommitment(H256::repeat_byte(b)))
            .collect();
        batch_pair.consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
            for &k in &keys {
                tx.put::<CachedDataRoots>(k, CachedDataRoot::default())?;
            }
            Ok(())
        })?;
        assert_eq!(
            v3_to_v4::copy_table_limited::<CachedDataRoots, _>(
                &batch_pair.consensus,
                &batch_pair.cache,
                2,
                usize::MAX,
                |_| 1
            )?,
            5
        );
        for k in keys {
            assert!(batch_pair.cache.tx()?.get::<CachedDataRoots>(k)?.is_some());
        }

        // 4. is_table_open_error matches NotFound only.
        assert!(v3_to_v4::is_table_open_error(&eyre::Error::from(
            DatabaseError::Open(MdbxError::NotFound.into())
        )));
        assert!(!v3_to_v4::is_table_open_error(&eyre::Error::from(
            DatabaseError::Open(MdbxError::Invalid.into())
        )));
        assert!(!v3_to_v4::is_table_open_error(&eyre::Error::from(
            DatabaseError::Decode
        )));

        // 5. Unstamped consensus with a legacy CachedIngressLeaves row is non-empty and migrates cleanly.
        let legacy_pair = DbPair::with_legacy_cache_tables();
        legacy_pair.consensus.update_eyre(|tx| {
            tx.put::<legacy_cache_tables::CachedIngressLeaves>(
                CachedIngressChunkRootKey {
                    data_commitment: DataCommitment(H256::repeat_byte(9)),
                    address: IrysAddress::from([8_u8; 20]),
                },
                CachedIngressChunkRoot {
                    tx_offset: 0.into(),
                    signer_chunk_root: H256::repeat_byte(7),
                },
            )?;
            Ok(())
        })?;
        assert!(!is_consensus_db_empty(&legacy_pair.consensus)?);
        ensure_db_version_compatible(&legacy_pair.consensus, &legacy_pair.cache)?;
        assert_eq!(
            legacy_pair
                .consensus
                .tx()?
                .entries::<legacy_cache_tables::CachedIngressLeaves>()?,
            0
        );
        assert_eq!(
            legacy_pair
                .cache
                .tx()?
                .entries::<CachedIngressChunkRoots>()?,
            0
        );
        assert_eq!(
            legacy_pair.versions(),
            (
                Some(DatabaseVersion::CURRENT as u32),
                Some(DatabaseVersion::CURRENT as u32)
            )
        );
        Ok(())
    }

    #[test]
    fn v4_to_v5_and_v5_to_v6_cache_and_consensus_behavior() -> eyre::Result<()> {
        // V4->V7 clears all 5 cache tables while preserving consensus tables.
        let p4 = DbPair::new();
        let commitment_tx =
            CommitmentTransaction::new_stake(&ConsensusConfig::testing(), H256::repeat_byte(3));
        let block_index_item = BlockIndexItem {
            block_hash: H256::repeat_byte(4),
            num_ledgers: 1,
            ledgers: vec![LedgerIndexItem {
                total_chunks: 0,
                tx_root: H256::zero(),
                ledger: DataLedger::Publish,
            }],
        };
        p4.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));
        p4.consensus.update_eyre(|tx| {
            crate::insert_commitment_tx(tx, &commitment_tx)?;
            crate::insert_block_index_item(tx, 0, &block_index_item)?;
            Ok(())
        })?;
        seed_all_cache_tables(&p4.cache, 5, None)?;
        ensure_db_version_compatible(&p4.consensus, &p4.cache)?;
        assert_eq!(p4.versions(), (Some(7), Some(7)));
        assert_all_cache_counts(&p4.cache, 0)?;
        let rtx = p4.consensus.tx()?;
        assert_eq!(
            rtx.get::<IrysCommitments>(commitment_tx.id())?.map(|s| s.0),
            Some(commitment_tx)
        );
        assert_eq!(
            rtx.get::<MigratedBlockHashes>(0)?,
            Some(block_index_item.block_hash)
        );
        assert_eq!(
            rtx.get::<IrysBlockIndexItems>(0)?.map(|s| s.0),
            Some(block_index_item.ledgers[0].clone())
        );

        // V5->V6 preserves data cache rows and clears ingress rows; then V6->V7 clears all (idempotent).
        let p5 = DbPair::new();
        p5.stamp(Some(DatabaseVersion::V5), Some(DatabaseVersion::V5));
        let (dc, ck) = seed_all_cache_tables(&p5.cache, 1, None)?;
        let expected_dr = p5.cache.tx()?.get::<CachedDataRoots>(dc)?.unwrap();
        let expected_idx = p5.cache.tx()?.get::<CachedChunksIndex>(dc)?.unwrap();
        let expected_chunk = p5.cache.tx()?.get::<CachedChunks>(ck)?.unwrap();

        v5_to_v6::migrate(&p5.consensus, &p5.cache, Some(DatabaseVersion::V5 as u32))?;
        assert_eq!(p5.versions(), (Some(6), Some(6)));
        {
            let tx = p5.cache.tx()?;
            assert_eq!(tx.get::<CachedDataRoots>(dc)?, Some(expected_dr));
            assert_eq!(tx.get::<CachedChunksIndex>(dc)?, Some(expected_idx));
            assert_eq!(tx.get::<CachedChunks>(ck)?, Some(expected_chunk));
            assert_eq!(tx.entries::<CachedIngressChunkRoots>()?, 0);
            assert_eq!(tx.entries::<IngressProofs>()?, 0);
        }
        for _ in 0..2 {
            ensure_db_version_compatible(&p5.consensus, &p5.cache)?;
            assert_eq!(p5.versions(), (Some(7), Some(7)));
            assert_all_cache_counts(&p5.cache, 0)?;
        }

        // V5 consensus with unstamped populated cache clears cache and stamps CURRENT.
        let unstamped = DbPair::new();
        unstamped.stamp(Some(DatabaseVersion::V5), None);
        unstamped.cache.update_eyre(|tx| {
            tx.put::<CachedDataRoots>(
                DataCommitment(H256::repeat_byte(5)),
                CachedDataRoot::default(),
            )?;
            Ok(())
        })?;
        assert_eq!(unstamped.versions().1, None);
        ensure_db_version_compatible(&unstamped.consensus, &unstamped.cache)?;
        assert_eq!(unstamped.cache.tx()?.entries::<CachedDataRoots>()?, 0);
        assert_eq!(
            unstamped.versions().1,
            Some(DatabaseVersion::CURRENT as u32)
        );
        Ok(())
    }

    #[rstest]
    #[case::unstamped_cache(None)]
    #[case::v4_cache(Some(DatabaseVersion::V4))]
    fn restart_after_cache_v6_step_finishes_consensus_v6_and_clears_at_v7(
        #[case] entry_cache_version: Option<DatabaseVersion>,
    ) -> eyre::Result<()> {
        let pair = DbPair::new();
        pair.stamp(Some(DatabaseVersion::V5), entry_cache_version);
        seed_all_cache_tables(&pair.cache, 1, None)?;

        // Simulate crash after cache V6 commit and before consensus V6 commit.
        pair.cache.update_eyre(|tx| {
            if entry_cache_version.is_none_or(|v| v < DatabaseVersion::V5) {
                v4_to_v5::clear_data_cache_tables(tx)?;
            }
            v5_to_v6::clear_ingress_cache_tables(tx)?;
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V6)?;
            Ok(())
        })?;
        assert_eq!(pair.versions(), (Some(5), Some(6)));
        let post_step = DataCommitment(H256::repeat_byte(6));
        pair.cache.update_eyre(|tx| {
            tx.put::<CachedDataRoots>(post_step, CachedDataRoot::default())?;
            Ok(())
        })?;

        // Finishing consensus V6 must not clear a row written after the cache step; V7 then drops it.
        v5_to_v6::migrate(
            &pair.consensus,
            &pair.cache,
            Some(DatabaseVersion::V6 as u32),
        )?;
        assert!(
            pair.cache
                .tx()?
                .get::<CachedDataRoots>(post_step)?
                .is_some()
        );

        ensure_db_version_compatible(&pair.consensus, &pair.cache)?;
        assert_eq!(pair.versions(), (Some(7), Some(7)));
        assert_all_cache_counts(&pair.cache, 0)?;
        assert_eq!(pair.cache.tx()?.get::<CachedDataRoots>(post_step)?, None);
        Ok(())
    }

    #[rstest]
    #[case::v6_to_v7(DatabaseVersion::V6, DatabaseVersion::V6)]
    #[case::v7_restart_v6_cache(DatabaseVersion::V7, DatabaseVersion::V6)]
    #[case::v7_restart_v5_cache(DatabaseVersion::V7, DatabaseVersion::V5)]
    fn v7_cache_clear_drops_old_rows_and_cursor_and_preserves_blocks_and_fresh_rows(
        #[case] consensus_v: DatabaseVersion,
        #[case] cache_v: DatabaseVersion,
    ) -> eyre::Result<()> {
        let pair = DbPair::new();
        pair.stamp(Some(consensus_v), Some(cache_v));
        let block_hash = H256::repeat_byte(7);
        pair.consensus.update_eyre(|tx| {
            insert_v5_header_raw(tx, block_hash, DataLedger::Publish, 0)?;
            Ok(())
        })?;
        let header_before = pair.consensus.view_eyre(|tx| {
            Ok(tx
                .get::<RawTable<IrysBlockHeaders>>(RawKey::new(block_hash))?
                .unwrap()
                .into_value())
        })?;
        let (old_dc, old_ck) = seed_all_cache_tables(&pair.cache, 1, Some(vec![0x11_u8; 64]))?;

        ensure_db_version_compatible(&pair.consensus, &pair.cache)?;
        assert_eq!(pair.versions(), (Some(7), Some(7)));
        assert_all_cache_counts(&pair.cache, 0)?;
        assert_eq!(pair.cache.tx()?.get::<CachedDataRoots>(old_dc)?, None);
        assert_eq!(pair.cache.tx()?.get::<CachedChunks>(old_ck)?, None);
        assert_eq!(
            pair.cache
                .tx()?
                .get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
            None
        );
        assert_eq!(
            pair.consensus.view_eyre(|tx| {
                Ok(tx
                    .get::<RawTable<IrysBlockHeaders>>(RawKey::new(block_hash))?
                    .unwrap()
                    .into_value())
            })?,
            header_before
        );

        // Fresh rows written after the V7 stamp survive reopen and re-check.
        let (fresh_dc, _) = seed_all_cache_tables(&pair.cache, 7, Some(vec![0x22_u8; 64]))?;
        let pair = pair.reopen();
        ensure_db_version_compatible(&pair.consensus, &pair.cache)?;
        assert_all_cache_counts(&pair.cache, 1)?;
        assert!(pair.cache.tx()?.get::<CachedDataRoots>(fresh_dc)?.is_some());
        assert_eq!(
            pair.cache
                .tx()?
                .get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
            Some(vec![0x22_u8; 64])
        );
        Ok(())
    }

    #[rstest]
    #[case::v5_publish(DatabaseVersion::V5, DataLedger::Publish, true)]
    #[case::v5_submit(DatabaseVersion::V5, DataLedger::Submit, true)]
    #[case::v4_publish(DatabaseVersion::V4, DataLedger::Publish, true)]
    #[case::v3_publish(DatabaseVersion::V3, DataLedger::Publish, true)]
    #[case::v2_submit(DatabaseVersion::V2, DataLedger::Submit, false)]
    fn legacy_v1_ingress_proofs_are_rejected_without_writes(
        #[case] version: DatabaseVersion,
        #[case] ledger: DataLedger,
        #[case] check_offline: bool,
    ) -> eyre::Result<()> {
        let pair = DbPair::new();
        pair.stamp(Some(version), Some(version));
        let block_hash = H256::repeat_byte(version as u8);
        pair.consensus.update_eyre(|tx| {
            insert_v5_header_raw(tx, block_hash, ledger, 1)?;
            Ok(())
        })?;
        seed_all_cache_tables(&pair.cache, 2, None)?;
        assert_eq!(pair.consensus.tx()?.entries::<IrysDataTxHeaders>()?, 0);

        let tx_ids_before = pair.tx_ids();
        let header_before = pair.consensus.view_eyre(|tx| {
            Ok(tx
                .get::<RawTable<IrysBlockHeaders>>(RawKey::new(block_hash))?
                .unwrap()
                .into_value())
        })?;

        let err = ensure_db_version_compatible(&pair.consensus, &pair.cache).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::BlockHeadersWithIngressProofV1)
        );
        assert!(err.to_string().contains("version 1 ingress proofs"));
        assert!(err.to_string().contains("sync from genesis"));
        assert!(err.to_string().contains("empty data directory"));
        assert_eq!(
            pair.versions(),
            (Some(version as u32), Some(version as u32))
        );
        assert_eq!(pair.tx_ids(), tx_ids_before);
        assert_all_cache_counts(&pair.cache, 1)?;
        assert_eq!(
            pair.consensus.view_eyre(|tx| {
                Ok(tx
                    .get::<RawTable<IrysBlockHeaders>>(RawKey::new(block_hash))?
                    .unwrap()
                    .into_value())
            })?,
            header_before
        );

        if check_offline {
            let offline_err =
                crate::tx_path_derive::ensure_offline_consensus_headers(&pair.consensus)
                    .unwrap_err();
            assert!(
                offline_err.to_string().contains("ingress proofs"),
                "{offline_err}"
            );

            // Same version with 0-proof header passes offline check, and V5 migrates cleanly.
            let clean = DbPair::new();
            clean.stamp(Some(version), Some(version));
            clean.consensus.update_eyre(|tx| {
                insert_v5_header_raw(tx, H256::repeat_byte(9), DataLedger::Publish, 0)?;
                Ok(())
            })?;
            crate::tx_path_derive::ensure_offline_consensus_headers(&clean.consensus)?;
            if version == DatabaseVersion::V5 {
                ensure_db_version_compatible(&clean.consensus, &clean.cache)?;
                assert_eq!(clean.versions(), (Some(7), Some(7)));
                assert!(
                    clean
                        .consensus
                        .view_eyre(|tx| Ok(tx.get::<IrysBlockHeaders>(H256::repeat_byte(9))?))?
                        .is_some()
                );
            }
        }
        Ok(())
    }

    #[rstest]
    #[case::v5(DatabaseVersion::V5)]
    #[case::v6(DatabaseVersion::V6)]
    fn v5_and_v6_with_data_transactions_refuse_without_changes_across_reopen(
        #[case] version: DatabaseVersion,
    ) -> eyre::Result<()> {
        let pair = DbPair::new();
        let (tx_id, header_bytes) = legacy_prefix_hash_header_row();
        pair.stamp(Some(version), Some(version));
        pair.consensus.update_eyre(|tx| {
            tx.put::<RawTable<IrysDataTxHeaders>>(
                RawKey::new(tx_id),
                RawValue::from_vec(header_bytes.clone()),
            )?;
            Ok(())
        })?;
        seed_all_cache_tables(&pair.cache, 5, None)?;

        let tx_ids_before = pair.tx_ids();
        let err = ensure_db_version_compatible(&pair.consensus, &pair.cache).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::DataTransactionsBeforeCurrentHeader)
        );
        assert!(err.to_string().contains("data transaction"));
        assert!(err.to_string().contains("empty data directory"));
        assert_eq!(
            pair.versions(),
            (Some(version as u32), Some(version as u32))
        );
        assert_eq!(pair.tx_ids(), tx_ids_before);
        assert_all_cache_counts(&pair.cache, 1)?;

        let pair = pair.reopen();
        assert_eq!(
            pair.versions(),
            (Some(version as u32), Some(version as u32))
        );
        assert_all_cache_counts(&pair.cache, 1)?;
        let raw_after = pair.consensus.view_eyre(|tx| {
            Ok(tx
                .get::<RawTable<IrysDataTxHeaders>>(RawKey::new(tx_id))?
                .unwrap()
                .into_value())
        })?;
        assert_eq!(raw_after, header_bytes);
        Ok(())
    }

    #[test]
    fn pre_v5_data_txs_and_newer_cache_precedence_refusals() -> eyre::Result<()> {
        // V4 with data transaction refuses before touching cache or stamps.
        let p4 = DbPair::new();
        p4.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));
        p4.consensus.update_eyre(|tx| {
            crate::insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
            Ok(())
        })?;
        seed_all_cache_tables(&p4.cache, 5, None)?;
        let tx_ids_before = p4.tx_ids();
        let err = ensure_db_version_compatible(&p4.consensus, &p4.cache).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        assert!(err.to_string().contains("version 1 data trees"));
        assert!(err.to_string().contains("sync from genesis"));
        assert!(err.to_string().contains("empty data directory"));
        assert_eq!(p4.versions(), (Some(4), Some(4)));
        assert_all_cache_counts(&p4.cache, 1)?;
        assert_eq!(p4.tx_ids(), tx_ids_before);

        // Unstamped V0 DB with block + legacy tx refuses with zero writes.
        let p0 = DbPair::new();
        let legacy_tx_id = H256::random();
        p0.consensus.update_eyre(|tx| {
            tx.put::<IrysBlockHeaders>(H256::random(), IrysBlockHeader::default().into())?;
            let old = old_structures::DataTransactionHeaderOld::V1(
                old_structures::DataTransactionHeaderV1WithPromotedHeight {
                    id: legacy_tx_id,
                    promoted_height: Some(42),
                    ..Default::default()
                },
            );
            tx.put::<old_structures::IrysDataTxHeadersOld>(
                legacy_tx_id,
                old_structures::CompactTxHeaderOld(old),
            )?;
            Ok(())
        })?;
        let tx_ids_before = p0.tx_ids();
        let err = ensure_db_version_compatible(&p0.consensus, &p0.cache).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        assert_eq!(p0.versions(), (None, None));
        assert_eq!(p0.tx_ids(), tx_ids_before);
        assert_eq!(p0.consensus.tx()?.entries::<IrysBlockHeaders>()?, 1);

        // Newer cache stamp does not mask a populated V6 consensus refusal.
        let future = u32::from(DatabaseVersion::CURRENT) + 1;
        let masked = DbPair::new();
        masked.stamp(Some(DatabaseVersion::V6), None);
        masked.consensus.update_eyre(|tx| {
            crate::insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
            Ok(())
        })?;
        masked.cache.update_eyre(|tx| {
            tx.put::<CacheMetadata>(MetadataKey::DBSchemaVersion, future.to_le_bytes().to_vec())?;
            Ok(())
        })?;
        let err = ensure_db_version_compatible(&masked.consensus, &masked.cache).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::DataTransactionsBeforeCurrentHeader)
        );
        assert_eq!(masked.versions(), (Some(6), Some(future)));
        Ok(())
    }

    #[test]
    fn startup_version_stamping_forward_migration_and_future_version_rejections() -> eyre::Result<()>
    {
        let current = DatabaseVersion::CURRENT as u32;
        assert_eq!(current, DatabaseVersion::V7 as u32);

        // Fresh empty pair stamps both CURRENT; matching CURRENT passes.
        let fresh = DbPair::new();
        ensure_db_version_compatible(&fresh.consensus, &fresh.cache)?;
        assert_eq!(fresh.versions(), (Some(current), Some(current)));
        ensure_db_version_compatible(&fresh.consensus, &fresh.cache)?;

        // Empty unstamped consensus with CURRENT cache stamps consensus in exactly 1 write txn and 0 cache txns.
        let direct = DbPair::new();
        direct.stamp(None, Some(DatabaseVersion::CURRENT));
        let (c_before, k_before) = direct.tx_ids();
        ensure_db_version_compatible(&direct.consensus, &direct.cache)?;
        assert_eq!(direct.versions(), (Some(current), Some(current)));
        assert_eq!(direct.tx_ids(), (c_before + 1, k_before));

        // CURRENT consensus + missing cache stamp (operator deleted cache) is accepted and stamps cache CURRENT.
        let missing_cache = DbPair::new();
        missing_cache.stamp(Some(DatabaseVersion::CURRENT), None);
        ensure_db_version_compatible(&missing_cache.consensus, &missing_cache.cache)?;
        assert_eq!(missing_cache.versions(), (Some(current), Some(current)));

        // Empty V1 consensus migrates forward to CURRENT.
        let v1 = DbPair::new();
        v1.stamp(Some(DatabaseVersion::V1), None);
        ensure_db_version_compatible(&v1.consensus, &v1.cache)?;
        assert_eq!(v1.versions(), (Some(current), Some(current)));

        // Newer consensus or newer cache version is rejected.
        let future = current + 1;
        let newer_c = DbPair::new();
        newer_c.consensus.update_eyre(|tx| {
            tx.put::<Metadata>(MetadataKey::DBSchemaVersion, future.to_le_bytes().to_vec())?;
            Ok(())
        })?;
        assert!(
            ensure_db_version_compatible(&newer_c.consensus, &newer_c.cache)
                .unwrap_err()
                .to_string()
                .contains("newer than this binary supports")
        );

        let newer_k = DbPair::new();
        newer_k.cache.update_eyre(|tx| {
            tx.put::<CacheMetadata>(MetadataKey::DBSchemaVersion, future.to_le_bytes().to_vec())?;
            Ok(())
        })?;
        assert!(
            ensure_db_version_compatible(&newer_k.consensus, &newer_k.cache)
                .unwrap_err()
                .to_string()
                .contains("Cache database schema version")
        );
        Ok(())
    }
}
