use crate::db::IrysDatabaseExt as _;
use irys_types::{DatabaseVersion, H256};

use crate::reth_db::{
    DatabaseEnv, DatabaseEnvKind, DatabaseError,
    mdbx::DatabaseArguments,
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
    /// A row in `table` is not a layout this stamp can keep. The stamp was not changed.
    StoredRowRejected {
        table: &'static str,
        key: H256,
        reason: &'static str,
    },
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
            Self::StoredRowRejected { table, key, reason } => write!(
                formatter,
                "The chain database table {table} rejected key {key}: {reason}. \
                 The stamp was not changed."
            ),
        }
    }
}

impl std::error::Error for DatabaseMigrationError {}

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

    /// Old DataTransactionHeader enum (with discriminant)
    #[derive(Clone, Debug, PartialEq, Eq)]
    #[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
    pub(super) enum DataTransactionHeaderOld {
        V1(DataTransactionHeaderV1WithPromotedHeight),
    }

    impl Compact for DataTransactionHeaderOld {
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
                    let (h, rest2) =
                        DataTransactionHeaderV1WithPromotedHeight::from_compact(rest, rest.len());
                    (Self::V1(h), rest2)
                }
                other => panic!("Unsupported DataTransactionHeaderOld version: {}", other),
            }
        }
    }

    /// Wrapper for old format matching CompactTxHeader structure
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct CompactTxHeaderOld(pub DataTransactionHeaderOld);

    impl Compact for CompactTxHeaderOld {
        fn to_compact<B>(&self, buf: &mut B) -> usize
        where
            B: bytes::BufMut + AsMut<[u8]>,
        {
            self.0.to_compact(buf)
        }

        fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
            let (h, rest) = DataTransactionHeaderOld::from_compact(buf, len);
            (Self(h), rest)
        }
    }

    // Manual Serialize/Deserialize via Compact encoding (since Compact doesn't automatically derive serde)
    impl serde::Serialize for CompactTxHeaderOld {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut buf = Vec::new();
            self.to_compact(&mut buf);
            serializer.serialize_bytes(&buf)
        }
    }

    impl<'de> serde::Deserialize<'de> for CompactTxHeaderOld {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let bytes = <Vec<u8>>::deserialize(deserializer)?;
            let (value, _) = Self::from_compact(&bytes, bytes.len());
            Ok(value)
        }
    }

    impl reth_db_api::table::Compress for CompactTxHeaderOld {
        type Compressed = Vec<u8>;

        fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
            let _ = Compact::to_compact(&self, buf);
        }
    }

    impl reth_db_api::table::Decompress for CompactTxHeaderOld {
        fn decompress(value: &[u8]) -> Result<Self, super::DatabaseError> {
            let (obj, _) = Compact::from_compact(value, value.len());
            Ok(obj)
        }
    }

    /// Old table definition for IrysDataTxHeaders (v1 format with promoted_height)
    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct IrysDataTxHeadersOld;

    impl reth_db::table::Table for IrysDataTxHeadersOld {
        // Same physical table as `crate::tables::IrysDataTxHeaders` — pull the
        // name from there so the two can never drift apart.
        const NAME: &'static str =
            <crate::tables::IrysDataTxHeaders as reth_db::table::Table>::NAME;
        const DUPSORT: bool = false;
        type Key = H256;
        type Value = CompactTxHeaderOld;
    }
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

    /// V2-on-disk DataTransactionHeader enum wrapper (discriminant + inner).
    #[derive(Clone, Debug, PartialEq, Eq)]
    #[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
    pub(super) enum DataTransactionHeaderV2 {
        V1(DataTransactionHeaderV1WithBundleFormat),
    }

    impl Compact for DataTransactionHeaderV2 {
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
                    let (h, rest2) =
                        DataTransactionHeaderV1WithBundleFormat::from_compact(rest, rest.len());
                    (Self::V1(h), rest2)
                }
                other => panic!("Unsupported DataTransactionHeaderV2 version: {}", other),
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(super) struct CompactTxHeaderV2(pub DataTransactionHeaderV2);

    impl Compact for CompactTxHeaderV2 {
        fn to_compact<B>(&self, buf: &mut B) -> usize
        where
            B: bytes::BufMut + AsMut<[u8]>,
        {
            self.0.to_compact(buf)
        }

        fn from_compact(buf: &[u8], len: usize) -> (Self, &[u8]) {
            let (h, rest) = DataTransactionHeaderV2::from_compact(buf, len);
            (Self(h), rest)
        }
    }

    impl serde::Serialize for CompactTxHeaderV2 {
        fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: serde::Serializer,
        {
            let mut buf = Vec::new();
            self.to_compact(&mut buf);
            serializer.serialize_bytes(&buf)
        }
    }

    impl<'de> serde::Deserialize<'de> for CompactTxHeaderV2 {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            let bytes = <Vec<u8>>::deserialize(deserializer)?;
            let (value, _) = Self::from_compact(&bytes, bytes.len());
            Ok(value)
        }
    }

    impl reth_db_api::table::Compress for CompactTxHeaderV2 {
        type Compressed = Vec<u8>;

        fn compress_to_buf<B: bytes::BufMut + AsMut<[u8]>>(&self, buf: &mut B) {
            let _ = Compact::to_compact(&self, buf);
        }
    }

    impl reth_db_api::table::Decompress for CompactTxHeaderV2 {
        fn decompress(value: &[u8]) -> Result<Self, super::DatabaseError> {
            let (obj, _) = Compact::from_compact(value, value.len());
            Ok(obj)
        }
    }

    /// Table view of IrysDataTxHeaders that decodes V2 record bytes (bundle_format).
    /// Same physical table NAME as the current `IrysDataTxHeaders`.
    #[derive(Clone, Copy, Debug, Default)]
    pub(super) struct IrysDataTxHeadersV2;

    impl reth_db::table::Table for IrysDataTxHeadersV2 {
        // Same physical table as `crate::tables::IrysDataTxHeaders` — pull the
        // name from there so the two can never drift apart.
        const NAME: &'static str =
            <crate::tables::IrysDataTxHeaders as reth_db::table::Table>::NAME;
        const DUPSORT: bool = false;
        type Key = H256;
        type Value = CompactTxHeaderV2;
    }
}

mod v1_to_v2 {
    use super::*;
    use crate::tables::{IrysBlockHeaders, IrysCommitmentTxMetadata, IrysDataTxMetadata};
    use irys_types::{DataLedger, DataTransactionMetadata, H256, SystemLedger};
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
        let mut old_cursor = tx.cursor_read::<old_structures::IrysDataTxHeadersOld>()?;
        let mut entries_to_migrate = Vec::new();
        const BATCH_SIZE: usize = 10000;
        let mut total_migrated = 0;

        // Process records in fixed-size chunks to keep memory bounded
        for result in old_cursor.walk(None)? {
            let (tx_id, old_compact_header) = result?;

            // Extract the old header with promoted_height
            let old_structures::DataTransactionHeaderOld::V1(old_header) = old_compact_header.0;

            entries_to_migrate.push((tx_id, old_header));

            // Process and clear batch when it reaches BATCH_SIZE
            if entries_to_migrate.len() >= BATCH_SIZE {
                migrate_batch(tx, &entries_to_migrate)?;
                total_migrated += entries_to_migrate.len();
                entries_to_migrate.clear();
            }
        }

        // Process any remaining entries in the final batch
        if !entries_to_migrate.is_empty() {
            migrate_batch(tx, &entries_to_migrate)?;
            total_migrated += entries_to_migrate.len();
        }

        debug!(
            "Migrated {} transaction headers from old format",
            total_migrated
        );

        // Step 2: Iterate over all block headers and fill metadata based on ledgers
        // This mirrors the logic in handle_block_confirmed_message
        // Stream metadata writes directly to DB to avoid OOM on large chains
        let mut block_cursor =
            tx.cursor_read::<reth_db_api::tables::RawTable<IrysBlockHeaders>>()?;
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
            let (raw_key, raw_value) = result?;
            let block_hash = raw_key.key()?;
            let decoded = crate::compact_row::decode_block(raw_value.raw_value())
                .map_err(|_| DatabaseError::Decode)?;
            let block_header = crate::compact_row::bind_block(decoded, block_hash)
                .map_err(|_| DatabaseError::Decode)?;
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
    use reth_db::cursor::DbCursorRO as _;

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

            let new_header = DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: new_inner,
                metadata: DataTransactionMetadata::new(),
            });

            // Write the historical Compact data-tx bytes for this step; any
            // data-tx row is refused before the version migrations run.
            let mut bytes = Vec::new();
            irys_types::Compact::to_compact(&new_header, &mut bytes);
            tx.put::<crate::reth_db::tables::RawTable<crate::tables::IrysDataTxHeaders>>(
                crate::reth_db::tables::RawKey::new(*tx_id),
                crate::reth_db::tables::RawValue::from_vec(bytes),
            )?;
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

        let mut v2_cursor = tx.cursor_read::<v2_structures::IrysDataTxHeadersV2>()?;
        let mut entries_to_migrate = Vec::new();
        const BATCH_SIZE: usize = 10000;
        let mut total_migrated = 0;

        for result in v2_cursor.walk(None)? {
            let (tx_id, v2_compact_header) = result?;
            let v2_structures::DataTransactionHeaderV2::V1(v2_inner) = v2_compact_header.0;
            entries_to_migrate.push((tx_id, v2_inner));

            if entries_to_migrate.len() >= BATCH_SIZE {
                migrate_batch(tx, &entries_to_migrate)?;
                total_migrated += entries_to_migrate.len();
                entries_to_migrate.clear();
            }
        }

        if !entries_to_migrate.is_empty() {
            migrate_batch(tx, &entries_to_migrate)?;
            total_migrated += entries_to_migrate.len();
        }

        crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
        debug!(
            "Migration from v2 to v3 completed: migrated {} transaction headers",
            total_migrated
        );
        Ok(())
    }
}

/// `true` when every named table in the MDBX main database is empty.
///
/// The walk reads the main database, not a fixed name list. A key that is not
/// a named table means the store is not empty. `env` may be a consensus store
/// or a cache store.
pub fn is_consensus_db_empty(env: &DatabaseEnv) -> eyre::Result<bool> {
    use reth_db::Database as _;

    env.view(|tx| is_consensus_db_empty_in_tx(tx))?
}

fn is_consensus_db_empty_in_tx(tx: &<DatabaseEnv as reth_db::Database>::TX) -> eyre::Result<bool> {
    use reth_db::mdbx::Error as MdbxError;

    let main = tx
        .inner()
        .open_db(None)
        .map_err(|err| eyre::eyre!("open main database: {err}"))?;
    let mut cursor = tx
        .inner()
        .cursor(main.dbi())
        .map_err(|err| eyre::eyre!("main database cursor: {err}"))?;
    while let Some((key, ())) = cursor
        .next::<Vec<u8>, ()>()
        .map_err(|err| eyre::eyre!("main database entry: {err}"))?
    {
        let Ok(name) = std::str::from_utf8(&key) else {
            return Ok(false);
        };
        if name.is_empty() || name.contains('\0') {
            return Ok(false);
        }
        let table = match tx.inner().open_db(Some(name)) {
            Ok(db) => db,
            Err(MdbxError::NotFound) => return Ok(false),
            Err(err) => return Err(eyre::eyre!("open table {name}: {err}")),
        };
        let stats = tx
            .inner()
            .db_stat(table.dbi())
            .map_err(|err| eyre::eyre!("stat table {name}: {err}"))?;
        if stats.entries() > 0 {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A full table scan. The env may still use the default read timeout. This
/// transaction does not.
fn read_without_timeout<T>(
    env: &DatabaseEnv,
    f: impl FnOnce(&mut <DatabaseEnv as reth_db::Database>::TX) -> eyre::Result<T>,
) -> eyre::Result<T> {
    use reth_db::Database as _;
    use reth_db::transaction::DbTx as _;

    let mut tx = env.tx()?;
    tx.disable_long_read_transaction_safety();
    let result = f(&mut tx)?;
    tx.commit()?;
    Ok(result)
}

/// Reads a legacy header with the checked reader. Proof bytes stay opaque.
#[cfg(test)]
mod legacy_v1_header_scan {
    /// Scans every data ledger because validators never enforced the producer rule
    /// that Submit and term ledgers omit ingress proofs.
    pub(super) fn has_ingress_proofs(encoded: &[u8]) -> Result<bool, &'static str> {
        let Some(&version) = encoded.first() else {
            return Err("missing version");
        };
        if version != 1 {
            return Err("bad selector");
        }
        crate::compact_row::legacy_header_has_ingress_proofs(encoded).map_err(|error| error.reason)
    }
}

fn storage_tag_is_new(bytes: &[u8]) -> bool {
    bytes.first().is_some_and(|byte| byte & 0x80 != 0)
}

fn reject_stored_row(table: &'static str, key: H256, reason: &'static str) -> eyre::Report {
    DatabaseMigrationError::StoredRowRejected { table, key, reason }.into()
}

fn decode_migration_commitment(
    id: H256,
    bytes: &[u8],
) -> Result<irys_types::CommitmentTransaction, &'static str> {
    use crate::compact_row::{bind_commitment, decode_commitment, decode_legacy_commitment};

    if storage_tag_is_new(bytes) {
        let tx = decode_commitment(bytes).map_err(|error| error.reason)?;
        Ok(bind_commitment(tx, id))
    } else {
        decode_legacy_commitment(bytes, id).map_err(|error| error.reason)
    }
}

fn check_commitment_bytes(id: H256, bytes: &[u8]) -> eyre::Result<()> {
    decode_migration_commitment(id, bytes)
        .map(|_| ())
        .map_err(|reason| reject_stored_row("IrysCommitments", id, reason))
}

/// Validates `IrysCommitments` and `IrysBlockIndexItems` rows before migrating
/// a pre-V5 database to V5. Accepts both legacy V4 rows (to be rewritten) and
/// already-rewritten V5 rows (from an interrupted prior batch).
///
/// `IrysBlockHeaders` rows are NOT rewritten during V4 → V5 (runtime
/// `Decompress` retains mixed-format decoding for legacy V1 block headers);
/// they are checked for disallowed legacy V1 ingress proofs by
/// [`database_contains_legacy_v1_ingress_proofs_in_tx`].
fn validate_consensus_rows_in_tx<TX>(tx: &TX) -> eyre::Result<()>
where
    TX: reth_db::transaction::DbTx,
{
    use crate::compact_row::decode_legacy_ledger_index_item;
    use crate::tables::{
        CompactLedgerIndexItem, IrysBlockIndexItems, IrysCommitments, LEDGER_INDEX_ITEM_ENCODED_LEN,
    };
    use reth_db::cursor::DbCursorRO as _;
    use reth_db_api::table::Decompress as _;
    use reth_db_api::tables::RawTable;

    let mut commitments = tx.cursor_read::<RawTable<IrysCommitments>>()?;
    for row in commitments.walk(None)? {
        let (key, value) = row?;
        check_commitment_bytes(key.key()?, value.raw_value())?;
    }
    drop(commitments);

    let mut index_items = tx.cursor_read::<RawTable<IrysBlockIndexItems>>()?;
    let mut current_height: Option<irys_types::BlockHeight> = None;
    let mut seen_ledgers = std::collections::HashSet::<irys_types::DataLedger>::new();
    for row in index_items.walk(None)? {
        let (key, value) = row?;
        let height = key.key()?;
        if current_height != Some(height) {
            current_height = Some(height);
            seen_ledgers.clear();
        }
        let raw = value.raw_value();
        let ledger = if raw.len() == LEDGER_INDEX_ITEM_ENCODED_LEN {
            CompactLedgerIndexItem::decompress(raw)
                .map_err(|_| {
                    eyre::eyre!(
                        "Malformed IrysBlockIndexItems row at height {height}: invalid 44-byte row"
                    )
                })?
                .ledger
        } else {
            decode_legacy_ledger_index_item(raw)
                .map_err(|e| {
                    eyre::eyre!(
                        "Malformed IrysBlockIndexItems row at height {height}: {}",
                        e.reason
                    )
                })?
                .ledger
        };
        if !seen_ledgers.insert(ledger) {
            eyre::bail!(
                "Malformed IrysBlockIndexItems at height {height}: duplicate ledger {ledger:?}"
            );
        }
    }
    Ok(())
}

/// Same raw scan boot runs before it decodes a block header. Callers outside
/// this crate use it so a legacy proof is refused before a cache env is created
/// or a snapshot is purged. The scan stops once the stamp is V5.
pub fn database_contains_legacy_v1_ingress_proofs(consensus: &DatabaseEnv) -> eyre::Result<bool> {
    read_without_timeout(consensus, |tx| {
        database_contains_legacy_v1_ingress_proofs_in_tx(tx)
    })
}

fn database_contains_legacy_v1_ingress_proofs_in_tx<TX>(tx: &TX) -> eyre::Result<bool>
where
    TX: reth_db::transaction::DbTx,
{
    use crate::tables::IrysBlockHeaders;
    use reth_db::cursor::DbCursorRO as _;
    use reth_db_api::tables::RawTable;

    let mut cursor = tx.cursor_read::<RawTable<IrysBlockHeaders>>()?;
    for row in cursor.walk(None)? {
        let (key, header) = row?;
        let hash = key.key()?;
        let raw = header.raw_value();
        match crate::compact_row::legacy_header_has_ingress_proofs_for_key(raw, hash) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) => return Err(reject_stored_row("IrysBlockHeaders", hash, error.reason)),
        }
    }
    Ok(false)
}

/// A schema stamp. A missing metadata table is unstamped only when that store
/// has no rows. The same read serves both consensus checks and the cache.
enum StoreStamp {
    /// The metadata table exists. `None` means the version key is absent.
    Present(Option<u32>),
    /// The metadata table is absent and every named table is empty.
    Unstamped,
}

fn read_store_stamp<F>(env: &DatabaseEnv, read_version: F) -> eyre::Result<StoreStamp>
where
    F: FnOnce(&mut <DatabaseEnv as reth_db::Database>::TX) -> Result<Option<u32>, DatabaseError>,
{
    use reth_db::Database as _;

    env.view(|tx| read_store_stamp_in_tx(tx, read_version))?
}

fn read_store_stamp_in_tx<F>(
    tx: &mut <DatabaseEnv as reth_db::Database>::TX,
    read_version: F,
) -> eyre::Result<StoreStamp>
where
    F: FnOnce(&mut <DatabaseEnv as reth_db::Database>::TX) -> Result<Option<u32>, DatabaseError>,
{
    match read_version(tx) {
        Ok(raw) => Ok(StoreStamp::Present(raw)),
        Err(err) if is_missing_named_table(&err) => {
            if is_consensus_db_empty_in_tx(tx)? {
                Ok(StoreStamp::Unstamped)
            } else {
                Err(err.into())
            }
        }
        Err(err) => Err(err.into()),
    }
}

/// What a path holds before any write.
enum ExistingStore {
    /// No `mdbx.dat`. The directory is left untouched.
    Absent,
    /// A read-only environment. The caller checks it before any recovery write.
    Opened(DatabaseEnv),
    /// `MDBX_WANNA_RECOVERY`. Only a read-write open can repair this environment.
    /// The error is the open or transaction failure, so a later attempt can
    /// return that code.
    NeedsRecovery(DatabaseError),
}

fn database_error_code(err: &DatabaseError) -> Option<i32> {
    match err {
        DatabaseError::Open(info) | DatabaseError::InitTx(info) | DatabaseError::Read(info) => {
            Some(info.code)
        }
        _ => None,
    }
}

/// `MDBX_WANNA_RECOVERY` wrapped by reth. A read-only open cannot repair the
/// store, so the caller continues to the writable open.
pub fn is_wanna_recovery(err: &DatabaseError) -> bool {
    database_error_code(err) == Some(crate::reth_db::mdbx::Error::WannaRecovery.to_err_code())
}

/// Missing DBI. `database_schema_version` returns this when `Metadata` was never
/// created. A missing key inside an existing table is `Ok(None)`, not this error.
pub fn is_missing_named_table(err: &DatabaseError) -> bool {
    database_error_code(err) == Some(crate::reth_db::mdbx::Error::NotFound.to_err_code())
}

/// Open `path` only when `mdbx.dat` is already a file. A missing file is not
/// an environment, and this function does not create the directory. A directory
/// or any other lookup error is returned. The MDBX error is returned as
/// [`DatabaseError`], including `MDBX_WANNA_RECOVERY`.
fn classify_existing_store(
    path: &std::path::Path,
    args: DatabaseArguments,
) -> eyre::Result<ExistingStore> {
    use reth_db::Database as _;

    let file = path.join("mdbx.dat");
    match std::fs::metadata(&file) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => eyre::bail!("{} is not a database file", file.display()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ExistingStore::Absent);
        }
        Err(err) => return Err(err.into()),
    }
    let args = args.with_log_level(None).with_exclusive(Some(false));
    let env = match DatabaseEnv::open(path, DatabaseEnvKind::RO, args) {
        Ok(env) => env,
        Err(err) if is_wanna_recovery(&err) => return Ok(ExistingStore::NeedsRecovery(err)),
        Err(err) => return Err(err.into()),
    };
    match env.tx() {
        Ok(_tx) => Ok(ExistingStore::Opened(env)),
        Err(err) if is_wanna_recovery(&err) => Ok(ExistingStore::NeedsRecovery(err)),
        Err(err) => Err(err.into()),
    }
}

/// Repair an environment that asked for recovery. The open, empty write
/// commit, and explicit forced sync do not create named tables (so a missing
/// `Metadata` table stays missing), while ensuring `Durable` mode writes a
/// steady meta page and propagates any flush error instead of relying on
/// `Drop` (which ignores `mdbx_env_close_ex` errors).
fn recover_existing_store(path: &std::path::Path, args: DatabaseArguments) -> eyre::Result<()> {
    use reth_db::Database as _;
    use reth_db::transaction::DbTx as _;

    let args = args.with_log_level(None).with_exclusive(Some(false));
    let env = DatabaseEnv::open(path, DatabaseEnvKind::RW, args)?;
    env.tx_mut()?.commit()?;
    crate::db::sync_mdbx_env(&env)?;
    drop(env);
    Ok(())
}

/// Cache refusals that run before any stamp write. `consensus` is set when
/// that store already exists, so the stamp pair can be refused too.
pub fn refuse_existing_cache(
    cache: &DatabaseEnv,
    consensus: Option<&DatabaseEnv>,
) -> eyre::Result<()> {
    refuse_existing_cache_and_read_version(cache, consensus).map(|_| ())
}

fn refuse_existing_cache_and_read_version(
    cache: &DatabaseEnv,
    consensus: Option<&DatabaseEnv>,
) -> eyre::Result<Option<u32>> {
    let stored_cache_version = match read_store_stamp(cache, crate::cache_database_schema_version)?
    {
        StoreStamp::Present(version) => version,
        StoreStamp::Unstamped => None,
    };
    if let Some(cache_v) = stored_cache_version
        && cache_v > DatabaseVersion::CURRENT as u32
    {
        eyre::bail!(
            "Cache database schema version {} is newer than this binary supports \
             (version {}). Use the newer binary or restore from backup.",
            cache_v,
            DatabaseVersion::CURRENT as u32
        );
    }
    if let Some(consensus) = consensus
        // The cache split starts at V4. A CURRENT cache stamp means those rows are not
        // in the consensus env. Copying them would mix two layouts, and skipping the
        // copy would drop the old rows. Refuse before the first stamp write.
        && let Some(cache_version) = stored_cache_version
        && cache_version == u32::from(DatabaseVersion::CURRENT)
    {
        let stored_consensus_version = match read_store_stamp(
            consensus,
            crate::database_schema_version,
        )? {
            StoreStamp::Present(Some(raw)) => {
                Some(DatabaseVersion::from_u32(raw).ok_or_else(|| {
                    eyre::eyre!(
                        "Consensus database schema version {} is newer than this binary supports \
                         (version {}). Use the newer binary or restore from backup.",
                        raw,
                        DatabaseVersion::CURRENT
                    )
                })?)
            }
            StoreStamp::Present(None) | StoreStamp::Unstamped => None,
        };
        let before_split = match stored_consensus_version {
            Some(version) => version < DatabaseVersion::V4,
            None => !is_consensus_db_empty(consensus)?,
        };
        if before_split {
            let consensus_label = match stored_consensus_version {
                Some(version) => u32::from(version).to_string(),
                None => "unstamped".to_owned(),
            };
            eyre::bail!(
                "Consensus database schema version {consensus_label} cannot be migrated with cache database schema version {cache_version}."
            );
        }
    }
    Ok(stored_cache_version)
}

/// Exact identity of a consensus MDBX snapshot validated during preflight.
///
/// Binds a [`StorePairPreflight`] token to the open `mdbx.dat` file identity
/// (`(dev, ino)` obtained via `mdbx_env_get_fd` + `fstat` on Unix) and the
/// exact MDBX transaction ID that was scanned. Querying the open file
/// descriptor rather than re-resolving the pathname prevents a concurrent
/// directory replacement during preflight from binding the scanned store's
/// transaction ID to the replacement store's inode. If the caller passes a
/// different handle, if the directory was replaced, or if any write
/// transaction committed since preflight, the identity does not match and full
/// validation runs instead of skipping row scans.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ConsensusSnapshotIdentity {
    data_file_id: (u64, u64),
    txnid: u64,
}

#[cfg(unix)]
fn mdbx_env_data_file_id(env: &DatabaseEnv) -> Option<(u64, u64)> {
    use reth_db::mdbx::ffi;
    use std::mem::ManuallyDrop;
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::io::FromRawFd as _;

    env.with_raw_env_ptr(|ptr| {
        let mut fd: ffi::mdbx_filehandle_t = -1;
        // SAFETY: `ptr` is valid for the duration of the closure, and `fd` is a
        // valid out-pointer for `mdbx_env_get_fd`.
        let rc = unsafe { ffi::mdbx_env_get_fd(ptr, &mut fd) };
        if rc != ffi::MDBX_SUCCESS || fd < 0 {
            return None;
        }
        // SAFETY: `fd` is an open file descriptor owned by libmdbx for the
        // lifetime of `env`. Wrapping in `ManuallyDrop` borrows it for `fstat`
        // (`File::metadata`) without ever closing it on drop or unwind.
        let file = ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(fd) });
        let meta = file.metadata().ok()?;
        Some((meta.dev(), meta.ino()))
    })
}

#[cfg(not(unix))]
fn mdbx_env_data_file_id(_env: &DatabaseEnv) -> Option<(u64, u64)> {
    None
}

fn consensus_snapshot_identity(env: &DatabaseEnv, txnid: u64) -> Option<ConsensusSnapshotIdentity> {
    let data_file_id = mdbx_env_data_file_id(env)?;
    Some(ConsensusSnapshotIdentity {
        data_file_id,
        txnid,
    })
}

/// Proof that [`preflight_existing_store_pair`] already validated any existing
/// consensus and cache environments before the writable opens, so
/// [`Self::ensure_db_version_compatible`] does not repeat the legacy full-table
/// scans when the consensus environment is unchanged since preflight.
#[derive(Debug)]
pub struct StorePairPreflight {
    validated_consensus: Option<ConsensusSnapshotIdentity>,
}

impl StorePairPreflight {
    /// Migrate and stamp the consensus + cache pair after preflight without
    /// repeating the full-table legacy row scans already run during preflight,
    /// provided `consensus` still matches the validated store identity and
    /// MDBX transaction ID.
    pub fn ensure_db_version_compatible(
        self,
        consensus: &DatabaseEnv,
        cache: &DatabaseEnv,
    ) -> eyre::Result<()> {
        ensure_db_version_compatible_inner(consensus, cache, Some(&self))
    }
}

/// Read stores that already exist before either environment is opened for write.
/// A missing `mdbx.dat` is skipped, so this does not create that directory.
///
/// A store that opens is checked before any recovery write. `MDBX_WANNA_RECOVERY`
/// is repaired with a read-write open that does not create tables, and the pair
/// is checked again. One repair attempt is enough.
pub fn preflight_existing_store_pair(
    consensus_path: &std::path::Path,
    cache_path: &std::path::Path,
    consensus_args: DatabaseArguments,
    cache_args: DatabaseArguments,
) -> eyre::Result<StorePairPreflight> {
    let validated_consensus =
        check_existing_store_pair(consensus_path, cache_path, consensus_args, cache_args, true)?;
    Ok(StorePairPreflight {
        validated_consensus,
    })
}

/// Read stores that already exist and do not repair them.
/// A store that still needs recovery returns that database error.
#[cfg(any(test, feature = "test-utils"))]
pub fn check_existing_store_pair_without_recovery(
    consensus_path: &std::path::Path,
    cache_path: &std::path::Path,
    consensus_args: DatabaseArguments,
    cache_args: DatabaseArguments,
) -> eyre::Result<()> {
    check_existing_store_pair(
        consensus_path,
        cache_path,
        consensus_args,
        cache_args,
        false,
    )
    .map(|_| ())
}

fn check_existing_store_pair(
    consensus_path: &std::path::Path,
    cache_path: &std::path::Path,
    consensus_args: DatabaseArguments,
    cache_args: DatabaseArguments,
    recover: bool,
) -> eyre::Result<Option<ConsensusSnapshotIdentity>> {
    let consensus = classify_existing_store(consensus_path, consensus_args.clone())?;
    // An opened consensus store is refused before the cache path is classified.
    // A cache path that is not a database must not hide a consensus row error,
    // and a recovery write must not run before that refusal.
    let validated_consensus = if let ExistingStore::Opened(env) = &consensus {
        let (_stored, txnid) = refuse_unbootable_consensus_and_read_version_with_txnid(env)?;
        consensus_snapshot_identity(env, txnid)
    } else {
        None
    };
    let cache = classify_existing_store(cache_path, cache_args.clone())?;
    // A recovery write must not run before an opened cache is refused.
    if let ExistingStore::Opened(env) = &cache {
        let consensus_env = match &consensus {
            ExistingStore::Opened(env) => Some(env),
            _ => None,
        };
        refuse_existing_cache(env, consensus_env)?;
    }
    let consensus_needs = matches!(consensus, ExistingStore::NeedsRecovery(_));
    let cache_needs = matches!(cache, ExistingStore::NeedsRecovery(_));
    if !consensus_needs && !cache_needs {
        return Ok(validated_consensus);
    }
    if !recover {
        use eyre::WrapErr as _;

        // The consensus store is the pair primary. Its error wins when both
        // environments still need recovery.
        let (path, error) = match (&consensus, &cache) {
            (ExistingStore::NeedsRecovery(error), _) => (consensus_path, error.clone()),
            (_, ExistingStore::NeedsRecovery(error)) => (cache_path, error.clone()),
            _ => eyre::bail!("database still needs recovery"),
        };
        return Err(error).wrap_err(format!(
            "database at {} still needs recovery",
            path.display()
        ));
    }
    drop(consensus);
    drop(cache);
    if consensus_needs {
        recover_existing_store(consensus_path, consensus_args.clone())?;
    }
    if cache_needs {
        recover_existing_store(cache_path, cache_args.clone())?;
    }
    check_existing_store_pair(
        consensus_path,
        cache_path,
        consensus_args,
        cache_args,
        false,
    )
}

/// Read-only consensus gate. Accepts only `DatabaseVersion::CURRENT` (V5)
/// after running consensus refusals. Never migrates or stamps.
pub fn require_read_only_consensus_schema(consensus: &DatabaseEnv) -> eyre::Result<()> {
    match refuse_unbootable_consensus_and_read_version(consensus)? {
        Some(DatabaseVersion::CURRENT) => Ok(()),
        Some(version) => eyre::bail!(
            "Consensus database schema version {} needs migration. Open the database read-write before this command.",
            u32::from(version)
        ),
        None => eyre::bail!(
            "Consensus database has no schema stamp. Open the database read-write before this command."
        ),
    }
}

/// Read-only cache gate. Accepts only `DatabaseVersion::CURRENT` (V5).
/// Never migrates or stamps.
pub fn require_read_only_cache_schema(cache: &DatabaseEnv) -> eyre::Result<()> {
    use reth_db::Database as _;

    let current = u32::from(DatabaseVersion::CURRENT);
    let version = cache.view(crate::cache_database_schema_version)??;
    match version {
        Some(version) if version == current => Ok(()),
        Some(version) if version > current => eyre::bail!(
            "Cache database schema version {version} is newer than this binary supports (version {current}). Use the newer binary or restore from backup."
        ),
        Some(version) => eyre::bail!(
            "Cache database schema version {version} needs migration. Open the database read-write before this command."
        ),
        None => eyre::bail!(
            "Cache database has no schema stamp. Open the database read-write before this command."
        ),
    }
}

/// Read-only consensus refusals. A read-only open uses this before it looks
/// for the cache directory. Startup uses it before any stamp write.
pub fn refuse_unbootable_consensus(consensus: &DatabaseEnv) -> eyre::Result<()> {
    refuse_unbootable_consensus_and_read_version(consensus).map(|_| ())
}

fn refuse_unbootable_consensus_and_read_version(
    consensus: &DatabaseEnv,
) -> eyre::Result<Option<DatabaseVersion>> {
    refuse_unbootable_consensus_and_read_version_with_txnid(consensus).map(|(stored, _)| stored)
}

fn refuse_unbootable_consensus_and_read_version_with_txnid(
    consensus: &DatabaseEnv,
) -> eyre::Result<(Option<DatabaseVersion>, u64)> {
    read_without_timeout(consensus, |tx| {
        let txnid = tx
            .inner()
            .id()
            .map_err(|err| eyre::eyre!("read mdbx txnid: {err}"))?;
        // A missing `Metadata` table is an interrupted init. Accept it only when
        // every named table is empty, and do that before any row scan. Those scans
        // open tables this store never created. A row without the stamp is refused.
        let stored = match read_store_stamp_in_tx(tx, crate::database_schema_version)? {
            StoreStamp::Unstamped => return Ok((None, txnid)),
            StoreStamp::Present(Some(raw)) => {
                Some(DatabaseVersion::from_u32(raw).ok_or_else(|| {
                    eyre::eyre!(
                        "Consensus database schema version {} is newer than this binary supports \
                     (version {}). Use the newer binary or restore from backup.",
                        raw,
                        DatabaseVersion::CURRENT
                    )
                })?)
            }
            StoreStamp::Present(None) => None,
        };
        // An already-CURRENT (V5) store opens in O(1) without scanning tables.
        if stored == Some(DatabaseVersion::CURRENT) {
            return Ok((stored, txnid));
        }
        // Pre-V5 data-tree proofs cannot be verified from the V2 commitment.
        // Refuse before stamping or clearing either database.
        if tx.entries::<crate::tables::IrysDataTxHeaders>()? != 0 {
            return Err(DatabaseMigrationError::DataTransactionsBeforeDataTreeV2.into());
        }
        // Legacy stamps share the header layout, including V2. Proofs use the V1
        // Compact shape. Validators never enforced the producer rule that only
        // Publish ledgers carry proofs, so the scan reads every ledger.
        if database_contains_legacy_v1_ingress_proofs_in_tx(tx)? {
            return Err(DatabaseMigrationError::BlockHeadersWithIngressProofV1.into());
        }
        // Validate commitments and ledger index items once before any stamp
        // write or V4 → V5 rewrite.
        validate_consensus_rows_in_tx(tx)?;
        Ok((stored, txnid))
    })
}

fn reverify_preflighted_consensus_and_read_version(
    consensus: &DatabaseEnv,
    expected: &ConsensusSnapshotIdentity,
) -> eyre::Result<Option<DatabaseVersion>> {
    use reth_db::Database as _;

    // Open one RO snapshot so the txnid check and O(1) gates observe the exact
    // same MDBX state. If the handle points to a different store or any write
    // transaction committed since preflight, fall back to full validation.
    let snapshot_match =
        consensus.view(|tx| -> eyre::Result<Option<Option<DatabaseVersion>>> {
            let current_txnid = tx
                .inner()
                .id()
                .map_err(|err| eyre::eyre!("read mdbx txnid: {err}"))?;
            if consensus_snapshot_identity(consensus, current_txnid).as_ref() != Some(expected) {
                return Ok(None);
            }
            let stored = match read_store_stamp_in_tx(tx, crate::database_schema_version)? {
            StoreStamp::Unstamped => return Ok(Some(None)),
            StoreStamp::Present(Some(raw)) => {
                Some(DatabaseVersion::from_u32(raw).ok_or_else(|| {
                    eyre::eyre!(
                        "Consensus database schema version {} is newer than this binary supports \
                     (version {}). Use the newer binary or restore from backup.",
                        raw,
                        DatabaseVersion::CURRENT
                    )
                })?)
            }
            StoreStamp::Present(None) => None,
        };
            if stored != Some(DatabaseVersion::CURRENT)
                && tx.entries::<crate::tables::IrysDataTxHeaders>()? != 0
            {
                return Err(DatabaseMigrationError::DataTransactionsBeforeDataTreeV2.into());
            }
            Ok(Some(stored))
        })??;

    match snapshot_match {
        Some(stored) => Ok(stored),
        None => refuse_unbootable_consensus_and_read_version(consensus),
    }
}

/// Checks the database schema version on startup.
/// Migrates a compatible V0, V1, V2, V3, or V4 database to the current version (V5).
/// Rejects a database version that is newer than the binary.
/// When both versions already match `DatabaseVersion::CURRENT`, returns in O(1) without
/// scanning tables or changing schema stamps.
///
/// An unstamped empty consensus database is new.
/// The function stamps it with `DatabaseVersion::CURRENT`.
/// A non-empty unstamped consensus database is V0.
/// A compatible V0 database runs each migration through V5.
///
/// The V3→V4 migration moves cache tables from the consensus env to the separate cache env.
/// The V4→V5 migration validates and rewrites legacy consensus rows (blocks and
/// commitments) in place into the storage-tagged layout, clears all cache tables
/// and `IngressProofSweepCursor` in the cache env, and stamps both environments
/// `V5`. A cache already at V5 is kept intact. Consensus still before the cache
/// split (`< V4`) cannot be paired with a V5 cache: the old rows live in the consensus env,
/// and neither a copy nor a skip keeps both layouts. That pair is refused before any write.
/// A missing cache version stamp after consensus is at CURRENT is acceptable:
/// the operator may have intentionally deleted the cache database.
/// A pre-V5 database with any confirmed data transaction or any block header carrying V1
/// ingress proofs is rejected before either environment is changed. Every ledger is scanned
/// because validators never enforced the producer rule that only Publish ledgers carry proofs.
pub fn ensure_db_version_compatible(
    consensus: &DatabaseEnv,
    cache: &DatabaseEnv,
) -> eyre::Result<()> {
    ensure_db_version_compatible_inner(consensus, cache, None)
}

fn ensure_db_version_compatible_inner(
    consensus: &DatabaseEnv,
    cache: &DatabaseEnv,
    preflight: Option<&StorePairPreflight>,
) -> eyre::Result<()> {
    use crate::db::IrysDatabaseExt as _;
    use reth_db::Database as _;

    // Consensus refusals run before the cache-newer check. A newer cache stamp
    // must not hide a store this binary cannot read, and nothing is written yet.
    // `StorePairPreflight` drops its RO handles before the writable envs are
    // opened, so only skip the full-table legacy row scans when the opened
    // consensus handle still matches the exact store identity and MDBX txnid
    // validated during preflight. Otherwise fall back to full validation.
    let stored_consensus_version = match preflight.and_then(|p| p.validated_consensus.as_ref()) {
        Some(expected) => reverify_preflighted_consensus_and_read_version(consensus, expected)?,
        None => refuse_unbootable_consensus_and_read_version(consensus)?,
    };
    let _cache_version = refuse_existing_cache_and_read_version(cache, Some(consensus))?;

    // No version stamp → brand-new empty DB can be stamped CURRENT directly;
    // non-empty unstamped DB is V0, so stamp V1 and run the migration chain.
    let mut version = match stored_consensus_version {
        Some(version) => version,
        None => {
            if is_consensus_db_empty(consensus)? {
                debug!(
                    "Empty unstamped consensus DB — stamping CURRENT (V{}).",
                    DatabaseVersion::CURRENT as u32
                );
                consensus.update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                    Ok(())
                })?;
                DatabaseVersion::CURRENT
            } else {
                debug!("No consensus DB version stamp found — treating as V0, stamping V1.");
                consensus.update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::V1)?;
                    Ok(())
                })?;
                DatabaseVersion::V1
            }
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
                consensus.update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::V1)?;
                    Ok(())
                })?;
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
                debug!("Applying migration from V4 to V5: consolidated Fission schema");
                v4_to_v5::migrate(consensus, cache)?;
                version = DatabaseVersion::V5;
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
        None => {
            debug!(
                "Clearing unstamped cache DB data tables and stamping V{}",
                u32::from(DatabaseVersion::CURRENT)
            );
            cache.update_eyre(v4_to_v5::clear_cache_and_stamp_v5)?;
            crate::db::sync_mdbx_env(cache)?;
        }
        Some(raw) => match DatabaseVersion::from_u32(raw) {
            Some(DatabaseVersion::CURRENT) => {}
            Some(
                DatabaseVersion::V0
                | DatabaseVersion::V1
                | DatabaseVersion::V2
                | DatabaseVersion::V3
                | DatabaseVersion::V4,
            ) => {
                // Consensus has already reached CURRENT. A pre-V5 cache still
                // has rows this stamp cannot keep. The sweep cursor names rows
                // this clear removes.
                debug!(
                    "Cache DB at V{raw}, clearing cache tables and stamping V{}",
                    u32::from(DatabaseVersion::CURRENT)
                );
                cache.update_eyre(v4_to_v5::clear_cache_and_stamp_v5)?;
                crate::db::sync_mdbx_env(cache)?;
            }
            None => {
                eyre::bail!(
                    "Cache database schema version {} is newer than this binary supports \
                     (version {}). Use the newer binary or restore from backup.",
                    raw,
                    u32::from(DatabaseVersion::CURRENT)
                );
            }
        },
    }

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
        use reth_db::Database as _;

        let cache_version = cache.view(crate::cache_database_schema_version)??;
        if let Some(cache_version) = cache_version
            && cache_version == u32::from(DatabaseVersion::CURRENT)
        {
            eyre::bail!(
                "Consensus database schema version 3 cannot be migrated with cache database schema version {cache_version}."
            );
        }
        copy_and_clear_table::<CachedDataRoots, _>(consensus, cache, raw_row_bytes)?;
        copy_and_clear_dup::<CachedChunksIndex>(consensus, cache)?;
        copy_and_clear_table::<CachedChunks, _>(consensus, cache, raw_row_bytes)?;
        clear_optional_dup::<legacy_cache_tables::CachedIngressLeaves>(consensus)?;
        clear_optional_dup::<CachedIngressChunkRoots>(consensus)?;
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

    fn clear_optional_dup<T>(env: &DatabaseEnv) -> eyre::Result<()>
    where
        T: reth_db_api::table::Table,
    {
        match env.update_eyre(|tx| {
            tx.clear::<T>()?;
            Ok(())
        }) {
            Err(error) if is_table_open_error(&error) => Ok(()),
            other => other,
        }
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
        clear_consensus::<T>(consensus)
    }

    fn copy_and_clear_dup<T>(consensus: &DatabaseEnv, cache: &DatabaseEnv) -> eyre::Result<()>
    where
        T: reth_db::table::DupSort + 'static,
        T::Key: Clone,
        T::Value: Clone,
    {
        copy_dup_table::<T>(consensus, cache)?;
        sync_mdbx_env(cache)?;
        clear_consensus::<T>(consensus)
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

    fn clear_consensus<T: reth_db::table::Table + 'static>(
        consensus: &DatabaseEnv,
    ) -> eyre::Result<()> {
        // If the table doesn't exist in the consensus DB, clearing is a no-op.
        match consensus.update_eyre(|tx| {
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

/// V4 → V5: consolidated Fission schema migration.
///
/// Rewrites every legacy-encoded `IrysCommitments` (V1/V2) and
/// `IrysBlockIndexItems` (34..=42B derived Compact) row in place into the V5
/// layout in crash-safe, idempotent batches (skipping rows already rewritten
/// before a crash). `IrysBlockHeaders` are NOT rewritten — runtime `Decompress`
/// retains mixed-format decoding for legacy V1 block headers. Then clears all
/// cache tables in the cache env (including any legacy `CachedIngressLeaves`
/// table) and deletes `IngressProofSweepCursor`, stamps both environments `V5`,
/// and syncs both. A cache already stamped `V5` is kept intact.
mod v4_to_v5 {
    use super::*;
    use crate::compact_row::{decode_legacy_commitment, encode_commitment};
    use crate::tables::{
        CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots, IngressProofs,
        IrysCommitments,
    };
    use reth_db::cursor::DbCursorRO as _;
    use reth_db::mdbx::Error as MdbxError;
    use reth_db_api::tables::{RawKey, RawTable, RawValue};

    /// Cap on rows scanned per batch during in-place consensus table rewrite.
    /// `BATCH_MAX_BYTES` is the real memory/batch bound; 100 000 lets small
    /// ~1.66 KiB headers fill the 64 MiB budget (~38k rows/commit) while still
    /// bounding scan-only passes over already-rewritten rows.
    pub(super) const BATCH_MAX_ROWS: usize = 100_000;
    /// Cap on rewritten value bytes buffered per batch. Keeping buffered
    /// rewritten payloads within 64 MiB bounds upgrade memory usage regardless
    /// of `BATCH_MAX_ROWS` (even when headers carry large proof payloads).
    pub(super) const BATCH_MAX_BYTES: usize = 64 * 1024 * 1024;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct RewriteStats {
        pub(super) rewritten: usize,
        pub(super) batches: usize,
    }

    /// Clears all cache tables, drops any legacy `CachedIngressLeaves` table,
    /// deletes `IngressProofSweepCursor`, and stamps the cache `V5` in one
    /// transaction.
    pub(super) fn clear_cache_and_stamp_v5<TX: DbTx + DbTxMut>(tx: &TX) -> eyre::Result<()> {
        tx.clear::<CachedDataRoots>()?;
        tx.clear::<CachedChunksIndex>()?;
        tx.clear::<CachedChunks>()?;
        tx.clear::<CachedIngressChunkRoots>()?;
        tx.clear::<IngressProofs>()?;
        match tx.clear::<legacy_cache_tables::CachedIngressLeaves>() {
            Ok(()) => {}
            Err(DatabaseError::Open(info)) if info == MdbxError::NotFound.into() => {}
            Err(error) => return Err(error.into()),
        }
        // The cursor names rows this clear removes.
        tx.delete::<crate::tables::CacheMetadata>(
            crate::metadata::MetadataKey::IngressProofSweepCursor,
            None,
        )?;
        crate::set_cache_database_schema_version(tx, DatabaseVersion::V5)?;
        Ok(())
    }

    /// Rewrite all legacy-encoded rows in `T` to the storage-tagged layout in
    /// batches capped by `max_rows` scanned rows and `max_bytes` buffered
    /// rewritten bytes (always allowing at least one row per batch so a single
    /// large row still makes forward progress). Rows that already carry the
    /// storage tag are skipped without error so a crash mid-migration resumes
    /// idempotently.
    pub(super) fn rewrite_table_limited<T>(
        consensus: &DatabaseEnv,
        table_name: &'static str,
        max_rows: usize,
        max_bytes: usize,
        rewrite_legacy: impl Fn(H256, &[u8]) -> Result<Vec<u8>, &'static str>,
    ) -> eyre::Result<RewriteStats>
    where
        T: reth_db::table::Table<Key = H256> + 'static,
    {
        let mut total_rewritten = 0_usize;
        let mut batches = 0_usize;
        let mut last_key: Option<RawKey<H256>> = None;

        loop {
            let (to_write, batch_last_key, scanned, exhausted) =
                read_without_timeout(consensus, |tx| {
                    let mut cursor = tx.cursor_read::<RawTable<T>>()?;
                    let mut walker = match last_key.clone() {
                        Some(k) => cursor.walk(Some(k))?,
                        None => cursor.walk(None)?,
                    };
                    // Inclusive walk: skip the last key from the previous batch.
                    if last_key.is_some() {
                        walker.next().transpose()?;
                    }
                    let mut out: Vec<(RawKey<H256>, RawValue<T::Value>)> = Vec::new();
                    let mut batch_last: Option<RawKey<H256>> = None;
                    let mut count = 0_usize;
                    let mut bytes = 0_usize;
                    let mut exhausted = false;

                    while count < max_rows && (out.is_empty() || bytes < max_bytes) {
                        let Some(row) = walker.next() else {
                            exhausted = true;
                            break;
                        };
                        let (raw_key, raw_val) = row?;

                        let raw_bytes = raw_val.raw_value();
                        if storage_tag_is_new(raw_bytes) {
                            count += 1;
                            batch_last = Some(raw_key);
                            continue;
                        }
                        let key = raw_key.key()?;
                        let rewritten = rewrite_legacy(key, raw_bytes)
                            .map_err(|reason| reject_stored_row(table_name, key, reason))?;
                        let row_bytes = rewritten.len();
                        if !out.is_empty() && bytes.saturating_add(row_bytes) > max_bytes {
                            // Leave this row for the next batch; `batch_last` still points
                            // to the previous scanned key, so the next batch resumes here.
                            break;
                        }
                        bytes = bytes.saturating_add(row_bytes);
                        count += 1;
                        batch_last = Some(raw_key.clone());
                        out.push((raw_key, RawValue::from_vec(rewritten)));
                    }
                    Ok((out, batch_last, count, exhausted))
                })?;

            if scanned == 0 {
                break;
            }
            last_key = batch_last_key;
            if !to_write.is_empty() {
                let batch_written = to_write.len();
                consensus.update_eyre(|tx| {
                    for (k, v) in to_write {
                        tx.put::<RawTable<T>>(k, v)?;
                    }
                    Ok(())
                })?;
                total_rewritten += batch_written;
                batches += 1;
            }
            if exhausted {
                break;
            }
        }

        debug!(
            table = table_name,
            total_rewritten, batches, "rewrote legacy rows"
        );
        Ok(RewriteStats {
            rewritten: total_rewritten,
            batches,
        })
    }

    /// Rewrite all legacy-encoded `IrysBlockIndexItems` dup rows (34..=42 bytes)
    /// into the fixed 44-byte `[4B ledger_id BE || 8B total_chunks BE || 32B tx_root]`
    /// layout in crash-safe bounded batches.
    ///
    /// Already-rewritten 44-byte rows are validated and skipped so an interrupted
    /// migration resumes idempotently even if a crash occurred mid-height.
    pub(super) fn rewrite_ledger_index_items_limited(
        consensus: &DatabaseEnv,
        max_rows: usize,
        max_bytes: usize,
    ) -> eyre::Result<RewriteStats> {
        use crate::compact_row::decode_legacy_ledger_index_item;
        use crate::tables::{
            CompactLedgerIndexItem, IrysBlockIndexItems, LEDGER_INDEX_ITEM_ENCODED_LEN,
        };
        use reth_db::cursor::DbDupCursorRO as _;
        use reth_db_api::table::{Compress as _, Decompress as _};
        use reth_db_api::tables::RawDupSort;

        let mut total_rewritten = 0_usize;
        let mut batches = 0_usize;
        let mut last_height: Option<RawKey<irys_types::BlockHeight>> = None;

        loop {
            let (to_replace, batch_last_height, scanned, exhausted) = read_without_timeout(
                consensus,
                |tx| {
                    let mut key_cursor = tx.cursor_dup_read::<RawDupSort<IrysBlockIndexItems>>()?;
                    let mut dup_cursor = tx.cursor_dup_read::<RawDupSort<IrysBlockIndexItems>>()?;
                    let mut current = match last_height.clone() {
                        Some(k) => {
                            if key_cursor.seek_exact(k)?.is_some() {
                                key_cursor.next_no_dup()?
                            } else {
                                None
                            }
                        }
                        None => key_cursor.first()?,
                    };

                    let mut out: Vec<(
                        RawKey<irys_types::BlockHeight>,
                        RawValue<CompactLedgerIndexItem>,
                        RawValue<CompactLedgerIndexItem>,
                    )> = Vec::new();
                    let mut batch_last: Option<RawKey<irys_types::BlockHeight>> = None;
                    let mut count = 0_usize;
                    let mut bytes = 0_usize;
                    let mut exhausted = false;

                    while count < max_rows && (out.is_empty() || bytes < max_bytes) {
                        let Some((raw_key, _)) = current else {
                            exhausted = true;
                            break;
                        };
                        let height = raw_key.key()?;
                        let mut seen_ledgers =
                            std::collections::HashSet::<irys_types::DataLedger>::new();
                        let mut height_rewrites = Vec::new();
                        let mut height_rows = 0_usize;
                        let mut height_bytes = 0_usize;

                        for dup in dup_cursor.walk_dup(Some(raw_key.clone()), None)? {
                            let (dup_key, dup_val) = dup?;
                            let raw_bytes = dup_val.raw_value();
                            height_rows += 1;
                            if raw_bytes.len() == LEDGER_INDEX_ITEM_ENCODED_LEN {
                                let item =
                                    CompactLedgerIndexItem::decompress(raw_bytes).map_err(|_| {
                                        eyre::eyre!(
                                            "Malformed IrysBlockIndexItems row at height {height}: invalid 44-byte row"
                                        )
                                    })?;
                                if !seen_ledgers.insert(item.ledger) {
                                    eyre::bail!(
                                        "Malformed IrysBlockIndexItems at height {height}: duplicate ledger {:?}",
                                        item.ledger
                                    );
                                }
                                continue;
                            }
                            let item = decode_legacy_ledger_index_item(raw_bytes).map_err(|e| {
                                eyre::eyre!(
                                    "Malformed IrysBlockIndexItems row at height {height}: {}",
                                    e.reason
                                )
                            })?;
                            if !seen_ledgers.insert(item.ledger) {
                                eyre::bail!(
                                    "Malformed IrysBlockIndexItems at height {height}: duplicate ledger {:?}",
                                    item.ledger
                                );
                            }
                            let encoded = CompactLedgerIndexItem(item).compress();
                            height_bytes = height_bytes.saturating_add(encoded.len());
                            height_rewrites.push((dup_key, dup_val, RawValue::from_vec(encoded)));
                        }

                        if !out.is_empty() && bytes.saturating_add(height_bytes) > max_bytes {
                            break;
                        }
                        bytes = bytes.saturating_add(height_bytes);
                        count += height_rows.max(1);
                        batch_last = Some(raw_key);
                        out.extend(height_rewrites);
                        current = key_cursor.next_no_dup()?;
                    }
                    Ok((out, batch_last, count, exhausted))
                },
            )?;

            if scanned == 0 {
                break;
            }
            last_height = batch_last_height;
            if !to_replace.is_empty() {
                let batch_written = to_replace.len();
                consensus.update_eyre(|tx| {
                    for (k, old_v, new_v) in to_replace {
                        let deleted =
                            tx.delete::<RawDupSort<IrysBlockIndexItems>>(k.clone(), Some(old_v))?;
                        if !deleted {
                            let height = k.key()?;
                            eyre::bail!(
                                "IrysBlockIndexItems rewrite at height {height} failed to delete exact legacy row"
                            );
                        }
                        tx.put::<RawDupSort<IrysBlockIndexItems>>(k, new_v)?;
                    }
                    Ok(())
                })?;
                total_rewritten += batch_written;
                batches += 1;
            }
            if exhausted {
                break;
            }
        }

        debug!(
            table = "IrysBlockIndexItems",
            total_rewritten, batches, "rewrote legacy rows"
        );
        Ok(RewriteStats {
            rewritten: total_rewritten,
            batches,
        })
    }

    pub(super) fn migrate(consensus: &DatabaseEnv, cache: &DatabaseEnv) -> eyre::Result<()> {
        use reth_db::Database as _;

        // Temporarily enable MDBX_SAFE_NOSYNC during bulk crash-resumable
        // rewrite batches so each batch avoids a Durable fsync; explicitly
        // restore all added durability bits (including MDBX_NOMETASYNC) before
        // syncing and stamping V5, with Drop as an error-path fallback.
        let safe_nosync_guard = crate::db::SafeNoSyncGuard::new(consensus)?;
        rewrite_table_limited::<IrysCommitments>(
            consensus,
            "IrysCommitments",
            BATCH_MAX_ROWS,
            BATCH_MAX_BYTES,
            |id, bytes| {
                let tx = decode_legacy_commitment(bytes, id).map_err(|e| e.reason)?;
                Ok(encode_commitment(&tx))
            },
        )?;
        rewrite_ledger_index_items_limited(consensus, BATCH_MAX_ROWS, BATCH_MAX_BYTES)?;
        safe_nosync_guard.restore()?;

        // Flush all SafeNoSync rewrite batches to durable storage before
        // clearing the cache or stamping V5.
        crate::db::sync_mdbx_env(consensus)?;

        let cache_version = cache.view(crate::cache_database_schema_version)??;
        if let Some(raw) = cache_version
            && raw > u32::from(DatabaseVersion::CURRENT)
        {
            eyre::bail!(
                "Cache database schema version {raw} is newer than this binary supports \
                 (version {}). Use the newer binary or restore from backup.",
                u32::from(DatabaseVersion::CURRENT)
            );
        }
        if cache_version != Some(u32::from(DatabaseVersion::V5)) {
            cache.update_eyre(clear_cache_and_stamp_v5)?;
            crate::db::sync_mdbx_env(cache)?;
        }
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })?;
        // SafeNoSync envs do not fsync on commit. Ensure the V5 stamp is durable.
        crate::db::sync_mdbx_env(consensus)?;
        debug!("V4 → V5 migration complete");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compact_row::{
        bind_block, decode_block, encode_block, encode_commitment, encode_data_tx,
    };
    use crate::db_cache::{
        CachedChunk, CachedChunkIndexEntry, CachedChunkIndexMetadata, CachedDataRoot,
        CachedIngressChunkRoot, CachedIngressChunkRootKey,
    };
    use crate::metadata::MetadataKey;
    use crate::tables::{
        CacheMetadata, CacheTables, CachedChunks, CachedChunksIndex, CachedDataRoots,
        CachedIngressChunkRoots, CompactCachedIngressProof, CompactIrysBlockHeader,
        ConsensusTables, IngressProofs, IrysBlockHeaders, IrysBlockIndexItems,
        IrysCommitmentTxMetadata, IrysCommitments, IrysDataTxHeaders, IrysDataTxMetadata, Metadata,
        MigratedBlockHashes,
    };
    use crate::{IrysDatabaseArgs as _, open_or_create_db};
    use alloy_primitives::B256;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::ingress::CachedIngressProof;
    use irys_types::{
        Base64, BlockIndexItem, BoundedFee, ChunkKey, CommitmentTransaction,
        CommitmentTransactionMetadata, CommitmentTransactionV1, CommitmentTypeV1,
        CommitmentV1WithMetadata, Compact, ConsensusConfig, DataCommitment, DataLedger, DataRoot,
        DataTransactionHeader, DataTransactionLedger, DataTransactionMetadata, DatabaseVersion,
        H256, H256List, IrysAddress, IrysBlockHeader, IrysBlockHeaderV1, IrysSignature,
        IrysTokenPrice, LedgerIndexItem, PoaData, SystemLedger, SystemTransactionLedger,
        TxChunkOffset, U256, UnixTimestamp, UnixTimestampMs, VDFLimiterInfo,
    };
    use reth_db::cursor::{DbCursorRO as _, DbDupCursorRO as _};
    use reth_db::mdbx::{DatabaseArguments, Error as MdbxError};
    use reth_db_api::table::Decompress;
    use reth_db_api::tables::{RawDupSort, RawKey, RawTable, RawValue};
    use reth_db_api::transaction::{DbTx as _, DbTxMut};
    use reth_db_api::{Database as _, DatabaseError};
    use rstest::rstest;
    use std::collections::BTreeMap;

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

    struct DbPair {
        consensus: DatabaseEnv,
        cache: DatabaseEnv,
        c_dir: irys_testing_utils::utils::tempfile::TempDir,
        k_dir: irys_testing_utils::utils::tempfile::TempDir,
    }

    impl DbPair {
        fn new() -> Self {
            let (c_dir, k_dir) = (TempDirBuilder::new().build(), TempDirBuilder::new().build());
            let (consensus, cache) = Self::open_paths(c_dir.path(), k_dir.path());
            Self {
                consensus,
                cache,
                c_dir,
                k_dir,
            }
        }

        fn open_paths(c: &std::path::Path, k: &std::path::Path) -> (DatabaseEnv, DatabaseEnv) {
            let args = || DatabaseArguments::irys_testing().unwrap();
            (
                open_or_create_db(c, ConsensusTables::ALL, args()).unwrap(),
                open_or_create_db(k, CacheTables::ALL, args()).unwrap(),
            )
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
            drop((consensus, cache));
            let (consensus, cache) = Self::open_paths(c_dir.path(), k_dir.path());
            Self {
                consensus,
                cache,
                c_dir,
                k_dir,
            }
        }

        fn stamp(&self, consensus_v: Option<DatabaseVersion>, cache_v: Option<DatabaseVersion>) {
            self.stamp_raw(consensus_v.map(u32::from), cache_v.map(u32::from));
        }

        fn stamp_raw(&self, consensus_v: Option<u32>, cache_v: Option<u32>) {
            if let Some(v) = consensus_v {
                self.consensus
                    .update_eyre(|tx| {
                        Ok(tx.put::<Metadata>(
                            MetadataKey::DBSchemaVersion,
                            v.to_le_bytes().to_vec(),
                        )?)
                    })
                    .unwrap();
            }
            if let Some(v) = cache_v {
                self.cache
                    .update_eyre(|tx| {
                        Ok(tx.put::<CacheMetadata>(
                            MetadataKey::DBSchemaVersion,
                            v.to_le_bytes().to_vec(),
                        )?)
                    })
                    .unwrap();
            }
        }

        fn check(&self) -> eyre::Result<()> {
            ensure_db_version_compatible(&self.consensus, &self.cache)
        }

        fn raw_consensus_snapshot(
            &self,
        ) -> (
            BTreeMap<H256, Vec<u8>>,
            BTreeMap<H256, Vec<u8>>,
            BTreeMap<H256, Vec<u8>>,
        ) {
            (
                raw_keyed_rows::<IrysBlockHeaders>(&self.consensus),
                raw_keyed_rows::<IrysCommitments>(&self.consensus),
                raw_keyed_rows::<IrysDataTxHeaders>(&self.consensus),
            )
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

    fn put_raw<T: reth_db::table::Table<Key: Clone>>(
        tx: &impl DbTxMut,
        key: T::Key,
        bytes: Vec<u8>,
    ) -> Result<(), DatabaseError> {
        tx.put::<RawTable<T>>(RawKey::new(key), RawValue::from_vec(bytes))
    }

    fn put_legacy_row<T: reth_db::table::Table<Key: Clone>>(
        tx: &impl DbTxMut,
        key: T::Key,
        value: &impl Compact,
    ) -> Result<(), DatabaseError> {
        let mut bytes = Vec::new();
        Compact::to_compact(value, &mut bytes);
        put_raw::<T>(tx, key, bytes)
    }

    fn raw_value<T: reth_db::table::Table<Key: Clone>>(
        db: &DatabaseEnv,
        key: T::Key,
    ) -> eyre::Result<Vec<u8>> {
        db.view_eyre(|tx| {
            Ok(tx
                .get::<RawTable<T>>(RawKey::new(key))?
                .expect("raw row")
                .into_value())
        })
    }

    fn raw_keyed_rows<T: reth_db::table::Table<Key = H256>>(
        db: &DatabaseEnv,
    ) -> BTreeMap<H256, Vec<u8>> {
        db.view_eyre(|tx| {
            let mut rows = BTreeMap::new();
            for row in tx.cursor_read::<RawTable<T>>()?.walk(None)? {
                let (k, v) = row?;
                rows.insert(k.key()?, v.raw_value().to_vec());
            }
            Ok(rows)
        })
        .expect("raw rows")
    }

    fn v5_header_bytes(block_hash: H256, ledger: DataLedger, proof_count: usize) -> Vec<u8> {
        let mut bytes = vec![1];
        V5IrysBlockHeaderV1 {
            block_hash,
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
        bytes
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

    struct KeptCache {
        dc: DataCommitment,
        ck: ChunkKey,
        ing_key: CachedIngressChunkRootKey,
        proof_id: H256,
        root: Vec<u8>,
        chunk: Vec<u8>,
        index: CachedChunkIndexEntry,
        ingress: CachedIngressChunkRoot,
        proof: CachedIngressProof,
        cursor: Vec<u8>,
    }

    fn seed_kept_cache(cache: &DatabaseEnv) -> eyre::Result<KeptCache> {
        let cursor = vec![0xC3_u8; 16];
        let (dc, ck) = seed_all_cache_tables(cache, 0x61, Some(cursor.clone()))?;
        let ing_key = CachedIngressChunkRootKey {
            data_commitment: dc,
            address: IrysAddress::from([0x62; 20]),
        };
        let proof_id = H256::repeat_byte(0x68);
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            Ok(())
        })?;
        let root = raw_value::<CachedDataRoots>(cache, dc)?;
        assert_eq!(root.first().copied(), Some(0x81));
        let tx = cache.tx()?;
        Ok(KeptCache {
            dc,
            ck,
            ing_key,
            proof_id,
            root,
            chunk: raw_value::<CachedChunks>(cache, ck)?,
            index: tx.get::<CachedChunksIndex>(dc)?.unwrap(),
            ingress: tx.get::<CachedIngressChunkRoots>(ing_key)?.unwrap(),
            proof: tx.get::<IngressProofs>(proof_id)?.unwrap().0,
            cursor,
        })
    }

    fn assert_kept_cache(cache: &DatabaseEnv, kept: &KeptCache) {
        let tx = cache.tx().unwrap();
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx().unwrap()).unwrap(),
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            raw_value::<CachedDataRoots>(cache, kept.dc).unwrap(),
            kept.root
        );
        assert_eq!(
            raw_value::<CachedChunks>(cache, kept.ck).unwrap(),
            kept.chunk
        );
        assert_eq!(
            tx.get::<CachedChunksIndex>(kept.dc).unwrap(),
            Some(kept.index.clone())
        );
        assert_eq!(
            tx.get::<CachedIngressChunkRoots>(kept.ing_key).unwrap(),
            Some(kept.ingress)
        );
        assert_eq!(
            tx.get::<IngressProofs>(kept.proof_id).unwrap().map(|r| r.0),
            Some(kept.proof.clone())
        );
        assert_eq!(
            tx.get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)
                .unwrap(),
            Some(kept.cursor.clone())
        );
        assert_eq!(
            (
                tx.entries::<CachedChunksIndex>().unwrap(),
                tx.entries::<CachedIngressChunkRoots>().unwrap(),
                tx.entries::<IngressProofs>().unwrap()
            ),
            (1, 1, 1)
        );
    }

    /// Verify a bad row is refused naming table/key/reason while leaving stamps, raw rows, cache, and txn ids untouched.
    fn assert_bad_row_refused_without_changes(
        consensus_v: DatabaseVersion,
        cache_v: DatabaseVersion,
        seed_consensus: impl FnOnce(&<DatabaseEnv as reth_db::Database>::TXMut) -> eyre::Result<()>,
        expected_table: &str,
        expected_key: H256,
        expected_reason: &str,
    ) -> eyre::Result<()> {
        let pair = DbPair::new();
        let cache_key = DataCommitment(H256::repeat_byte(0x61));
        pair.stamp(Some(consensus_v), Some(cache_v));
        pair.consensus.update_eyre(seed_consensus)?;
        pair.cache.update_eyre(|tx| {
            Ok(tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?)
        })?;

        let (before, tx_before) = (pair.raw_consensus_snapshot(), pair.tx_ids());
        let text = pair
            .check()
            .expect_err("a bad row must be refused")
            .to_string();
        assert!(
            text.contains(&expected_key.to_string())
                && text.contains(expected_reason)
                && text.contains(expected_table),
            "{text}"
        );
        assert_eq!(
            pair.versions(),
            (Some(u32::from(consensus_v)), Some(u32::from(cache_v)))
        );
        assert_eq!(pair.raw_consensus_snapshot(), before);
        assert!(
            pair.cache
                .tx()?
                .get::<CachedDataRoots>(cache_key)?
                .is_some()
        );
        assert_eq!(pair.tx_ids(), tx_before);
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
            for (height, data_ledgers, system_ledgers) in [
                (
                    100,
                    vec![DataTransactionLedger {
                        ledger_id: DataLedger::Submit as u32,
                        tx_ids: H256List(vec![submit_tx]),
                        ..Default::default()
                    }],
                    vec![],
                ),
                (
                    200,
                    vec![DataTransactionLedger {
                        ledger_id: DataLedger::Publish as u32,
                        tx_ids: H256List(vec![publish_tx]),
                        ..Default::default()
                    }],
                    vec![],
                ),
                (
                    300,
                    vec![],
                    vec![SystemTransactionLedger {
                        ledger_id: SystemLedger::Commitment as u32,
                        tx_ids: H256List(vec![commit_tx]),
                    }],
                ),
            ] {
                let block_hash = H256::random();
                put_legacy_row::<IrysBlockHeaders>(
                    tx,
                    block_hash,
                    &IrysBlockHeader::V1(IrysBlockHeaderV1 {
                        block_hash,
                        height,
                        data_ledgers,
                        system_ledgers,
                        ..Default::default()
                    }),
                )?;
            }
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
        // Min semantics for publish_tx: min(150 from old header, 200 from Publish block) = 150.
        let meta = |inc, pro| DataTransactionMetadata {
            included_height: inc,
            promoted_height: pro,
        };
        for (id, expected) in [
            (tx_p100, Some(meta(None, Some(100)))),
            (tx_p200, Some(meta(None, Some(200)))),
            (tx_none, None),
            (submit_tx, Some(meta(Some(100), None))),
            (publish_tx, Some(meta(Some(200), Some(150)))),
        ] {
            assert_eq!(tx.get::<IrysDataTxMetadata>(id)?.map(|m| m.0), expected);
        }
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
        let put_v2 = |db: &DatabaseEnv, items: &[(H256, Option<u64>)]| -> eyre::Result<()> {
            db.update_eyre(|tx| {
                for &(id, bundle_format) in items {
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
                Ok(())
            })
        };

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
        put_v2(
            &pair.consensus,
            &[(tx_none, None), (tx_zero, Some(0)), (tx_one, Some(1))],
        )?;
        pair.consensus.update_eyre(|tx| {
            tx.put::<IrysDataTxMetadata>(tx_none, meta_none.into())?;
            tx.put::<IrysDataTxMetadata>(tx_zero, meta_zero.into())?;
            Ok(())
        })?;

        pair.consensus.update_eyre(v2_to_v3::migrate)?;
        assert_eq!(pair.versions().0, Some(DatabaseVersion::V3 as u32));

        let tx = pair.consensus.tx()?;
        for (id, expected) in [(tx_none, 0), (tx_zero, 0), (tx_one, 1)] {
            let raw = tx
                .get::<RawTable<IrysDataTxHeaders>>(RawKey::new(id))?
                .unwrap()
                .into_value();
            let (decoded, rest) = DataTransactionHeader::from_compact(&raw, raw.len());
            assert!(rest.is_empty());
            assert_eq!(decoded.id, id);
            assert_eq!(decoded.metadata_format, expected);
        }
        assert_eq!(
            tx.get::<IrysDataTxMetadata>(tx_none)?.map(|m| m.0),
            Some(meta_none)
        );
        assert_eq!(
            tx.get::<IrysDataTxMetadata>(tx_zero)?.map(|m| m.0),
            Some(meta_zero)
        );
        assert!(tx.get::<IrysDataTxMetadata>(tx_one)?.is_none());

        // bundle_format > u8::MAX must fail instead of silently truncating.
        let overflow = DbPair::new();
        overflow.stamp(Some(DatabaseVersion::V2), None);
        put_v2(
            &overflow.consensus,
            &[(H256::random(), Some(u64::from(u8::MAX) + 1))],
        )?;
        assert!(overflow.consensus.update_eyre(v2_to_v3::migrate).is_err());
        Ok(())
    }

    #[test]
    fn v3_to_v4_split_batching_idempotency_and_legacy_layout_drop() -> eyre::Result<()> {
        let current = u32::from(DatabaseVersion::CURRENT);
        // 1. Undecodable raw V3 cache rows move without decoding and are dropped at V4->V5.
        fn decodes<V: Decompress>(bytes: &[u8]) -> bool {
            matches!(std::panic::catch_unwind(|| V::decompress(bytes)), Ok(Ok(_)))
        }
        let old_val = vec![0xFF_u8];
        assert!(
            !decodes::<CachedDataRoot>(&old_val)
                && !decodes::<CachedChunkIndexEntry>(&old_val)
                && !decodes::<CachedChunk>(&old_val)
                && !decodes::<CachedIngressChunkRoot>(&old_val)
                && !decodes::<CompactCachedIngressProof>(&old_val)
        );

        let raw_pair = DbPair::with_legacy_cache_tables();
        let commitment_tx =
            CommitmentTransaction::new_stake(&ConsensusConfig::testing(), H256::repeat_byte(3));
        raw_pair.consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
            put_legacy_row::<IrysCommitments>(tx, commitment_tx.id(), &commitment_tx)?;
            let (k32, k52) = (vec![5_u8; 32], vec![5_u8; 52]);
            tx.put::<RawTable<CachedDataRoots>>(
                RawKey::from_vec(k32.clone()),
                RawValue::from_vec(old_val.clone()),
            )?;
            tx.put::<RawDupSort<CachedChunksIndex>>(
                RawKey::from_vec(k32.clone()),
                RawValue::from_vec(old_val.clone()),
            )?;
            tx.put::<RawTable<CachedChunks>>(
                RawKey::from_vec(k32.clone()),
                RawValue::from_vec(old_val.clone()),
            )?;
            tx.put::<RawDupSort<CachedIngressChunkRoots>>(
                RawKey::from_vec(k52),
                RawValue::from_vec(old_val.clone()),
            )?;
            tx.put::<RawDupSort<IngressProofs>>(
                RawKey::from_vec(k32),
                RawValue::from_vec(old_val),
            )?;
            Ok(())
        })?;
        raw_pair.check()?;
        assert_eq!(raw_pair.versions(), (Some(current), Some(current)));
        assert_all_cache_counts(&raw_pair.consensus, 0)?;
        assert_all_cache_counts(&raw_pair.cache, 0)?;
        assert_eq!(
            raw_pair
                .consensus
                .tx()?
                .get::<IrysCommitments>(commitment_tx.id())?
                .map(|s| s.into_value(commitment_tx.id()))
                .transpose()?,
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
        assert_eq!(
            (
                pair.consensus.tx()?.entries::<CachedDataRoots>()?,
                pair.consensus.tx()?.entries::<CachedIngressChunkRoots>()?
            ),
            (0, 0)
        );
        let leaves: Vec<_> = pair
            .cache
            .tx()?
            .cursor_dup_read::<CachedIngressChunkRoots>()?
            .walk_dup(Some(ing_key), None)?
            .collect::<Result<_, _>>()?;
        assert!(leaves.is_empty());
        v3_to_v4::migrate(&pair.consensus, &pair.cache)?;
        assert_eq!(
            (
                pair.cache.tx()?.entries::<CachedDataRoots>()?,
                pair.cache.tx()?.entries::<CachedIngressChunkRoots>()?
            ),
            (1, 0)
        );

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
        legacy_pair.check()?;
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
        assert_eq!(legacy_pair.versions(), (Some(current), Some(current)));
        Ok(())
    }

    #[test]
    fn v4_to_v5_cache_and_consensus_behavior() -> eyre::Result<()> {
        let current = u32::from(DatabaseVersion::CURRENT);
        // 1. 5.0.2-shaped V4->V5 clears all 5 cache tables, legacy CachedIngressLeaves,
        // and IngressProofSweepCursor while preserving legacy V1 block headers, commitments,
        // and block index items.
        let mut p4 = DbPair::new();
        p4.cache
            .create_and_track_tables_for::<legacy_cache_tables::LegacyCacheTables>()?;
        let commitment_tx =
            CommitmentTransaction::new_stake(&ConsensusConfig::testing(), H256::repeat_byte(3));
        let block_hash = H256::repeat_byte(7);
        let header_before = v5_header_bytes(block_hash, DataLedger::Publish, 0);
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
            put_raw::<IrysBlockHeaders>(tx, block_hash, header_before.clone())?;
            put_legacy_row::<IrysCommitments>(tx, commitment_tx.id(), &commitment_tx)?;
            crate::insert_block_index_item(tx, 0, &block_index_item)?;
            Ok(())
        })?;
        let (old_dc, old_ck) = seed_all_cache_tables(&p4.cache, 5, Some(vec![0x11_u8; 64]))?;
        p4.cache.update_eyre(|tx| {
            tx.put::<legacy_cache_tables::CachedIngressLeaves>(
                CachedIngressChunkRootKey {
                    data_commitment: old_dc,
                    address: IrysAddress::from([9_u8; 20]),
                },
                CachedIngressChunkRoot {
                    tx_offset: 0.into(),
                    signer_chunk_root: H256::repeat_byte(8),
                },
            )?;
            Ok(())
        })?;

        for _ in 0..2 {
            p4.check()?;
            assert_eq!(p4.versions(), (Some(current), Some(current)));
            assert_all_cache_counts(&p4.cache, 0)?;
            assert_eq!(
                p4.cache
                    .tx()?
                    .entries::<legacy_cache_tables::CachedIngressLeaves>()?,
                0
            );
            assert_eq!(p4.cache.tx()?.get::<CachedDataRoots>(old_dc)?, None);
            assert_eq!(p4.cache.tx()?.get::<CachedChunks>(old_ck)?, None);
            assert_eq!(
                p4.cache
                    .tx()?
                    .get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
                None
            );
        }
        // After V4->V5, IrysBlockHeaders remains untouched (runtime Decompress
        // retains mixed-format Layout::Legacy decoding for V1 block headers),
        // while IrysCommitments and IrysBlockIndexItems are rewritten in place
        // to the V5 layout and decode cleanly.
        let expected_header =
            CompactIrysBlockHeader::decompress(&header_before)?.into_value(block_hash)?;
        let header_after_bytes = raw_value::<IrysBlockHeaders>(&p4.consensus, block_hash)?;
        assert_eq!(
            header_after_bytes, header_before,
            "V4->V5 must not rewrite IrysBlockHeaders rows"
        );
        let rewritten_commitment_bytes =
            raw_value::<IrysCommitments>(&p4.consensus, commitment_tx.id())?;
        assert_ne!(
            rewritten_commitment_bytes[0] & 0x80,
            0,
            "migrated commitment row must carry storage tag"
        );
        assert_eq!(
            rewritten_commitment_bytes,
            encode_commitment(&commitment_tx)
        );
        let rtx = p4.consensus.tx()?;
        assert_eq!(
            rtx.get::<IrysBlockHeaders>(block_hash)?
                .map(|s| s.into_value(block_hash))
                .transpose()?,
            Some(expected_header)
        );
        assert_eq!(
            rtx.get::<IrysCommitments>(commitment_tx.id())?
                .map(|s| s.into_value(commitment_tx.id()))
                .transpose()?,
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
        drop(rtx);

        // Fresh rows written after the V5 stamp survive reopen and re-check.
        let (fresh_dc, _) = seed_all_cache_tables(&p4.cache, 7, Some(vec![0x22_u8; 64]))?;
        let p4 = p4.reopen();
        p4.check()?;
        assert_all_cache_counts(&p4.cache, 1)?;
        assert!(p4.cache.tx()?.get::<CachedDataRoots>(fresh_dc)?.is_some());
        assert_eq!(
            p4.cache
                .tx()?
                .get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
            Some(vec![0x22_u8; 64])
        );

        // 2. V4 consensus with unstamped populated cache clears cache and stamps V5.
        let unstamped = DbPair::new();
        unstamped.stamp(Some(DatabaseVersion::V4), None);
        unstamped.cache.update_eyre(|tx| {
            Ok(tx.put::<CachedDataRoots>(
                DataCommitment(H256::repeat_byte(5)),
                CachedDataRoot::default(),
            )?)
        })?;
        assert_eq!(unstamped.versions().1, None);
        unstamped.check()?;
        assert_eq!(unstamped.cache.tx()?.entries::<CachedDataRoots>()?, 0);
        assert_eq!(unstamped.versions(), (Some(current), Some(current)));
        Ok(())
    }

    #[test]
    fn v4_consensus_preserves_v5_cache_and_v3_refuses_v5_cache() -> eyre::Result<()> {
        let current = u32::from(DatabaseVersion::CURRENT);

        // V4 consensus keeps a V5 (CURRENT) cache intact across V4->V5.
        let p4 = DbPair::new();
        p4.stamp(Some(DatabaseVersion::V4), None);
        let kept = seed_kept_cache(&p4.cache)?;
        let p4 = p4.reopen();
        p4.check()?;
        let p4 = p4.reopen();
        assert_eq!(p4.versions().0, Some(current));
        assert_kept_cache(&p4.cache, &kept);

        // V3 consensus with a V5 (CURRENT) cache is refused before any write.
        let p3 = DbPair::new();
        p3.stamp(Some(DatabaseVersion::V3), None);
        let kept = seed_kept_cache(&p3.cache)?;
        let tx_before = p3.tx_ids();
        let err = p3.check().expect_err("V3+V5 refused");
        assert!(
            err.to_string().contains("cache database schema version 5"),
            "{err}"
        );
        assert_eq!((p3.versions().0, p3.tx_ids()), (Some(3), tx_before));
        assert_kept_cache(&p3.cache, &kept);
        let p3 = p3.reopen();
        assert_eq!(p3.versions().0, Some(3));
        assert_kept_cache(&p3.cache, &kept);
        Ok(())
    }

    #[rstest]
    #[case::v4_publish(DatabaseVersion::V4, DataLedger::Publish, true)]
    #[case::v4_submit(DatabaseVersion::V4, DataLedger::Submit, true)]
    #[case::v3_publish(DatabaseVersion::V3, DataLedger::Publish, true)]
    #[case::v2_submit(DatabaseVersion::V2, DataLedger::Submit, false)]
    fn legacy_v1_ingress_proofs_are_rejected_without_writes(
        #[case] version: DatabaseVersion,
        #[case] ledger: DataLedger,
        #[case] check_offline: bool,
    ) -> eyre::Result<()> {
        let current = u32::from(DatabaseVersion::CURRENT);
        let pair = DbPair::new();
        pair.stamp(Some(version), Some(version));
        let block_hash = H256::repeat_byte(version as u8);
        let header_before = v5_header_bytes(block_hash, ledger, 1);
        pair.consensus.update_eyre(|tx| {
            Ok(put_raw::<IrysBlockHeaders>(
                tx,
                block_hash,
                header_before.clone(),
            )?)
        })?;
        seed_all_cache_tables(&pair.cache, 2, None)?;
        assert_eq!(pair.consensus.tx()?.entries::<IrysDataTxHeaders>()?, 0);

        let tx_before = pair.tx_ids();
        let err = ensure_db_version_compatible(&pair.consensus, &pair.cache).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::BlockHeadersWithIngressProofV1)
        );
        let msg = err.to_string();
        assert!(
            msg.contains("version 1 ingress proofs")
                && msg.contains("sync from genesis")
                && msg.contains("empty data directory")
        );
        assert_eq!(
            pair.versions(),
            (Some(version as u32), Some(version as u32))
        );
        assert_eq!(pair.tx_ids(), tx_before);
        assert_all_cache_counts(&pair.cache, 1)?;
        assert_eq!(
            raw_value::<IrysBlockHeaders>(&pair.consensus, block_hash)?,
            header_before
        );

        if check_offline {
            assert!(
                crate::tx_path_derive::ensure_offline_consensus_headers(&pair.consensus)
                    .unwrap_err()
                    .to_string()
                    .contains("ingress proofs")
            );
            // Same version with 0-proof legacy header is refused offline until migrated to V5.
            let clean = DbPair::new();
            clean.stamp(Some(version), Some(version));
            let h = H256::repeat_byte(9);
            clean.consensus.update_eyre(|tx| {
                Ok(put_raw::<IrysBlockHeaders>(
                    tx,
                    h,
                    v5_header_bytes(h, DataLedger::Publish, 0),
                )?)
            })?;
            assert!(
                crate::tx_path_derive::ensure_offline_consensus_headers(&clean.consensus)
                    .unwrap_err()
                    .to_string()
                    .contains("needs migration")
            );
            if version == DatabaseVersion::V4 {
                ensure_db_version_compatible(&clean.consensus, &clean.cache)?;
                assert_eq!(clean.versions(), (Some(current), Some(current)));
                crate::tx_path_derive::ensure_offline_consensus_headers(&clean.consensus)?;
                assert!(clean.consensus.tx()?.get::<IrysBlockHeaders>(h)?.is_some());
            }
        }
        Ok(())
    }

    #[test]
    fn v4_to_v5_crash_resume_is_idempotent_across_mixed_rows_and_batches() -> eyre::Result<()> {
        let current = u32::from(DatabaseVersion::CURRENT);
        let pair = DbPair::new();
        pair.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));

        // Seed 5 legacy V1 block headers (kept untouched by V4->V5) and 5
        // commitments (2 already Layout::New, 3 Layout::Legacy, mix of V1 & V2
        // — rewritten in place).
        let mut expected_headers = Vec::new();
        let mut expected_commitments = Vec::new();

        pair.consensus.update_eyre(|tx| {
            for i in 1_u8..=5 {
                let hash = H256::repeat_byte(i);
                let legacy_bytes = v5_header_bytes(hash, DataLedger::Publish, 0);
                let header = CompactIrysBlockHeader::decompress(&legacy_bytes)?.into_value(hash)?;
                put_raw::<IrysBlockHeaders>(tx, hash, legacy_bytes.clone())?;
                expected_headers.push((hash, header, legacy_bytes));

                let commitment = if i % 2 == 0 {
                    CommitmentTransaction::V1(CommitmentV1WithMetadata {
                        tx: CommitmentTransactionV1 {
                            id: H256::repeat_byte(0x40 + i),
                            ..Default::default()
                        },
                        metadata: CommitmentTransactionMetadata::new(),
                    })
                } else {
                    let mut tx = CommitmentTransaction::new_stake(
                        &ConsensusConfig::testing(),
                        H256::repeat_byte(0x80 + i),
                    );
                    tx.set_id(H256::repeat_byte(0x80 + i));
                    tx
                };
                let id = commitment.id();
                if i <= 2 {
                    put_raw::<IrysCommitments>(tx, id, encode_commitment(&commitment))?;
                } else {
                    put_legacy_row::<IrysCommitments>(tx, id, &commitment)?;
                }
                expected_commitments.push((id, commitment));
            }
            Ok(())
        })?;

        // Exercise multi-batch pagination directly (batch size 2 across 5 rows = 3 batches)
        // on IrysCommitments before running full ensure_db_version_compatible.
        let rewritten_commitments = v4_to_v5::rewrite_table_limited::<IrysCommitments>(
            &pair.consensus,
            "IrysCommitments",
            2,
            v4_to_v5::BATCH_MAX_BYTES,
            |id, bytes| {
                let tx = crate::compact_row::decode_legacy_commitment(bytes, id)
                    .map_err(|e| e.reason)?;
                Ok(encode_commitment(&tx))
            },
        )?;
        assert_eq!(rewritten_commitments.rewritten, 3);
        // Re-running is a no-op (all 5 commitments are now Layout::New).
        let rewritten_commitments_again = v4_to_v5::rewrite_table_limited::<IrysCommitments>(
            &pair.consensus,
            "IrysCommitments",
            2,
            v4_to_v5::BATCH_MAX_BYTES,
            |id, bytes| {
                let tx = crate::compact_row::decode_legacy_commitment(bytes, id)
                    .map_err(|e| e.reason)?;
                Ok(encode_commitment(&tx))
            },
        )?;
        assert_eq!(
            rewritten_commitments_again,
            v4_to_v5::RewriteStats {
                rewritten: 0,
                batches: 0,
            }
        );

        // Now resume full V4 -> V5 migration.
        pair.check()?;
        assert_eq!(pair.versions(), (Some(current), Some(current)));

        // Headers remain untouched on disk and decode cleanly in both layouts.
        let rtx = pair.consensus.tx()?;
        for (hash, expected, stored_bytes) in &expected_headers {
            let raw = raw_value::<IrysBlockHeaders>(&pair.consensus, *hash)?;
            assert_eq!(
                &raw, stored_bytes,
                "header {hash:?} should not be rewritten"
            );
            assert_eq!(
                rtx.get::<IrysBlockHeaders>(*hash)?
                    .map(|s| s.into_value(*hash))
                    .transpose()?,
                Some(expected.clone())
            );
        }
        // Every commitment row on disk must carry the storage tag and decode cleanly.
        for (id, expected) in &expected_commitments {
            let raw = raw_value::<IrysCommitments>(&pair.consensus, *id)?;
            assert_ne!(raw[0] & 0x80, 0, "commitment {id:?} missing storage tag");
            assert_eq!(raw, encode_commitment(expected));
            assert_eq!(
                rtx.get::<IrysCommitments>(*id)?
                    .map(|s| s.into_value(*id))
                    .transpose()?,
                Some(expected.clone())
            );
        }
        Ok(())
    }

    #[test]
    fn v4_to_v5_rewrite_table_limited_splits_batches_on_byte_cap() -> eyre::Result<()> {
        let make_commitment = |i: u8| -> CommitmentTransaction {
            let mut tx = CommitmentTransaction::new_stake(
                &ConsensusConfig::testing(),
                H256::repeat_byte(0x80 + i),
            );
            tx.set_id(H256::repeat_byte(i));
            tx
        };

        // 1. Byte cap hit well before row cap: 5 legacy commitments + 1
        //    already-tagged commitment in the middle. With BATCH_MAX_ROWS and
        //    max_bytes sized to hold 2 encoded commitments, the 5 legacy rows
        //    must split into 3 batches (2 + 2 + 1) and resume cleanly across them.
        let pair = DbPair::new();
        let mut expected = Vec::new();
        let mut single_encoded_len = 0_usize;

        pair.consensus.update_eyre(|tx| {
            for i in 1_u8..=6 {
                let commitment = make_commitment(i);
                let id = commitment.id();
                let encoded = encode_commitment(&commitment);
                single_encoded_len = encoded.len();
                if i == 3 {
                    // Already rewritten row in the middle must be skipped without
                    // disturbing batch resume boundaries.
                    put_raw::<IrysCommitments>(tx, id, encoded)?;
                } else {
                    put_legacy_row::<IrysCommitments>(tx, id, &commitment)?;
                }
                expected.push((id, commitment));
            }
            Ok(())
        })?;

        let two_row_byte_cap = single_encoded_len * 2 + 1;
        let stats = v4_to_v5::rewrite_table_limited::<IrysCommitments>(
            &pair.consensus,
            "IrysCommitments",
            v4_to_v5::BATCH_MAX_ROWS,
            two_row_byte_cap,
            |id, bytes| {
                let tx = crate::compact_row::decode_legacy_commitment(bytes, id)
                    .map_err(|e| e.reason)?;
                Ok(encode_commitment(&tx))
            },
        )?;
        assert_eq!(
            stats,
            v4_to_v5::RewriteStats {
                rewritten: 5,
                batches: 3,
            }
        );

        let rtx = pair.consensus.tx()?;
        for (id, commitment) in &expected {
            let raw = raw_value::<IrysCommitments>(&pair.consensus, *id)?;
            assert_ne!(raw[0] & 0x80, 0, "commitment {id:?} missing storage tag");
            assert_eq!(
                rtx.get::<IrysCommitments>(*id)?
                    .map(|s| s.into_value(*id))
                    .transpose()?,
                Some(commitment.clone())
            );
        }

        // Re-running after completion rewrites nothing in zero batches.
        let rerun = v4_to_v5::rewrite_table_limited::<IrysCommitments>(
            &pair.consensus,
            "IrysCommitments",
            v4_to_v5::BATCH_MAX_ROWS,
            two_row_byte_cap,
            |id, bytes| {
                let tx = crate::compact_row::decode_legacy_commitment(bytes, id)
                    .map_err(|e| e.reason)?;
                Ok(encode_commitment(&tx))
            },
        )?;
        assert_eq!(
            rerun,
            v4_to_v5::RewriteStats {
                rewritten: 0,
                batches: 0,
            }
        );

        // 2. Single row larger than max_bytes still makes forward progress (1 row
        //    per batch) without stalling or skipping rows.
        let oversized_pair = DbPair::new();
        let mut oversized_expected = Vec::new();
        oversized_pair.consensus.update_eyre(|tx| {
            for i in 1_u8..=3 {
                let commitment = make_commitment(0x20 + i);
                let id = commitment.id();
                put_legacy_row::<IrysCommitments>(tx, id, &commitment)?;
                oversized_expected.push((id, commitment));
            }
            Ok(())
        })?;

        let oversized_stats = v4_to_v5::rewrite_table_limited::<IrysCommitments>(
            &oversized_pair.consensus,
            "IrysCommitments",
            v4_to_v5::BATCH_MAX_ROWS,
            16,
            |id, bytes| {
                let tx = crate::compact_row::decode_legacy_commitment(bytes, id)
                    .map_err(|e| e.reason)?;
                Ok(encode_commitment(&tx))
            },
        )?;
        assert_eq!(
            oversized_stats,
            v4_to_v5::RewriteStats {
                rewritten: 3,
                batches: 3,
            }
        );

        let rtx = oversized_pair.consensus.tx()?;
        for (id, commitment) in &oversized_expected {
            assert_eq!(
                rtx.get::<IrysCommitments>(*id)?
                    .map(|s| s.into_value(*id))
                    .transpose()?,
                Some(commitment.clone())
            );
        }

        Ok(())
    }

    #[test]
    fn v4_to_v5_restores_durable_sync_mode_on_success_and_error() -> eyre::Result<()> {
        use reth_db::mdbx::ffi;

        let dir = TempDirBuilder::new().prefix("v4-v5-durable-guard-").build();
        let consensus = crate::irys_consensus_data_db::open_or_create_irys_consensus_data_db(
            dir.path().join("consensus_ok"),
            irys_types::DbSyncMode::Durable,
        )?;
        let cache = crate::irys_consensus_data_db::open_or_create_irys_cache_data_db(
            dir.path().join("cache_ok"),
            irys_types::DbSyncMode::SafeNoSync,
        )?;
        let consensus_flags_before = crate::db::env_flags(&consensus);
        let cache_flags_before = crate::db::env_flags(&cache);
        assert_eq!(
            consensus_flags_before & (ffi::MDBX_SAFE_NOSYNC | ffi::MDBX_NOMETASYNC),
            0,
            "Durable consensus env must start with neither MDBX_SAFE_NOSYNC nor MDBX_NOMETASYNC (0x{consensus_flags_before:x})"
        );
        assert_ne!(
            cache_flags_before & ffi::MDBX_SAFE_NOSYNC,
            0,
            "SafeNoSync cache env must start with MDBX_SAFE_NOSYNC (0x{cache_flags_before:x})"
        );

        // Guard enables MDBX_SAFE_NOSYNC while held and restores the complete
        // flag bitmask (including MDBX_NOMETASYNC) on explicit restore() and Drop.
        {
            let guard = crate::db::SafeNoSyncGuard::new(&consensus)?;
            let held = crate::db::env_flags(&consensus);
            assert_ne!(held & ffi::MDBX_SAFE_NOSYNC, 0);
            guard.restore()?;
        }
        assert_eq!(crate::db::env_flags(&consensus), consensus_flags_before);
        assert_eq!(
            crate::db::env_flags(&consensus) & ffi::MDBX_NOMETASYNC,
            0,
            "MDBX_NOMETASYNC must be cleared after SafeNoSyncGuard::restore"
        );
        {
            let _guard = crate::db::SafeNoSyncGuard::new(&consensus)?;
            assert_ne!(crate::db::env_flags(&consensus) & ffi::MDBX_SAFE_NOSYNC, 0);
        }
        assert_eq!(crate::db::env_flags(&consensus), consensus_flags_before);
        assert_eq!(
            crate::db::env_flags(&consensus) & ffi::MDBX_NOMETASYNC,
            0,
            "MDBX_NOMETASYNC must be cleared after SafeNoSyncGuard::drop"
        );

        // 3. Guard is a no-op on an env that already has MDBX_SAFE_NOSYNC.
        {
            let guard = crate::db::SafeNoSyncGuard::new(&cache)?;
            assert_eq!(crate::db::env_flags(&cache), cache_flags_before);
            guard.restore()?;
        }
        assert_eq!(crate::db::env_flags(&cache), cache_flags_before);
        {
            let _guard = crate::db::SafeNoSyncGuard::new(&cache)?;
            assert_eq!(crate::db::env_flags(&cache), cache_flags_before);
        }
        assert_eq!(crate::db::env_flags(&cache), cache_flags_before);

        // 1. Success path: v4_to_v5::migrate rewrites legacy rows and restores
        //    the complete Durable flag bitmask (including MDBX_NOMETASYNC).
        let hash = H256::repeat_byte(0x41);
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V4)?;
            put_raw::<IrysBlockHeaders>(tx, hash, v5_header_bytes(hash, DataLedger::Publish, 0))?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V4)?;
            Ok(())
        })?;

        v4_to_v5::migrate(&consensus, &cache)?;
        let consensus_flags_after = crate::db::env_flags(&consensus);
        assert_eq!(
            consensus_flags_after, consensus_flags_before,
            "Durable consensus env flags must match exactly after successful v4_to_v5::migrate (before=0x{consensus_flags_before:x}, after=0x{consensus_flags_after:x})"
        );
        assert_eq!(
            consensus_flags_after & ffi::MDBX_NOMETASYNC,
            0,
            "Durable consensus env must not retain MDBX_NOMETASYNC after successful v4_to_v5::migrate"
        );
        assert_eq!(
            consensus.view(crate::database_schema_version)??,
            Some(u32::from(DatabaseVersion::V5))
        );
        assert!(consensus.tx()?.get::<IrysBlockHeaders>(hash)?.is_some());

        // 2. Error path: corrupt legacy header fails inside v4_to_v5::migrate and
        //    SafeNoSyncGuard::drop still restores the complete Durable bitmask.
        let bad_consensus = crate::irys_consensus_data_db::open_or_create_irys_consensus_data_db(
            dir.path().join("consensus_err"),
            irys_types::DbSyncMode::Durable,
        )?;
        let bad_cache = crate::irys_consensus_data_db::open_or_create_irys_cache_data_db(
            dir.path().join("cache_err"),
            irys_types::DbSyncMode::SafeNoSync,
        )?;
        let bad_flags_before = crate::db::env_flags(&bad_consensus);
        assert_eq!(
            bad_flags_before & (ffi::MDBX_SAFE_NOSYNC | ffi::MDBX_NOMETASYNC),
            0
        );
        let bad_hash = H256::repeat_byte(0x42);
        bad_consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V4)?;
            put_raw::<IrysCommitments>(tx, bad_hash, vec![0x01, 0xFF])?;
            Ok(())
        })?;
        bad_cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V4)?;
            Ok(())
        })?;

        let err = v4_to_v5::migrate(&bad_consensus, &bad_cache).unwrap_err();
        assert!(
            err.downcast_ref::<DatabaseMigrationError>().is_some(),
            "expected StoredRowRejected error, got: {err}"
        );
        let bad_flags_after = crate::db::env_flags(&bad_consensus);
        assert_eq!(
            bad_flags_after, bad_flags_before,
            "Durable consensus env flags must match exactly after failed v4_to_v5::migrate (before=0x{bad_flags_before:x}, after=0x{bad_flags_after:x})"
        );
        assert_eq!(
            bad_flags_after & ffi::MDBX_NOMETASYNC,
            0,
            "Durable consensus env must not retain MDBX_NOMETASYNC after failed v4_to_v5::migrate"
        );
        Ok(())
    }

    #[test]
    fn preflight_rechecks_data_tx_and_future_cache_under_writable_handles() -> eyre::Result<()> {
        let future = u32::from(DatabaseVersion::CURRENT) + 1;
        let args = || DatabaseArguments::irys_testing().unwrap();

        // 1. Preflight accepts V4/V4, then a raw row is inserted into
        //    IrysDataTxHeaders before consuming the preflight token.
        let p_dt = DbPair::new();
        let h_dt = H256::repeat_byte(0x51);
        p_dt.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));
        p_dt.consensus.update_eyre(|tx| {
            put_raw::<IrysBlockHeaders>(tx, h_dt, v5_header_bytes(h_dt, DataLedger::Publish, 0))?;
            Ok(())
        })?;
        seed_all_cache_tables(&p_dt.cache, 1, None)?;
        let (c_dir, k_dir) = {
            let DbPair {
                consensus,
                cache,
                c_dir,
                k_dir,
            } = p_dt;
            drop((consensus, cache));
            (c_dir, k_dir)
        };
        let preflight = preflight_existing_store_pair(c_dir.path(), k_dir.path(), args(), args())?;
        let (consensus, cache) = DbPair::open_paths(c_dir.path(), k_dir.path());
        let p_dt = DbPair {
            consensus,
            cache,
            c_dir,
            k_dir,
        };
        p_dt.consensus.update_eyre(|tx| {
            put_raw::<IrysDataTxHeaders>(tx, H256::repeat_byte(0x52), vec![0x01, 0x02, 0x03])?;
            Ok(())
        })?;
        let consensus_before = p_dt.raw_consensus_snapshot();
        let err = preflight
            .ensure_db_version_compatible(&p_dt.consensus, &p_dt.cache)
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        assert_eq!(p_dt.versions(), (Some(4), Some(4)));
        assert_eq!(p_dt.raw_consensus_snapshot(), consensus_before);
        assert_all_cache_counts(&p_dt.cache, 1)?;

        // 2. Preflight accepts V4/V4, then cache stamp is changed to CURRENT + 1 (6)
        //    before consuming the preflight token. Must refuse without touching
        //    consensus bytes or clearing/downgrading the cache.
        let p_fut = DbPair::new();
        let h_fut = H256::repeat_byte(0x53);
        p_fut.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));
        p_fut.consensus.update_eyre(|tx| {
            put_raw::<IrysBlockHeaders>(tx, h_fut, v5_header_bytes(h_fut, DataLedger::Publish, 0))?;
            Ok(())
        })?;
        seed_all_cache_tables(&p_fut.cache, 2, None)?;
        let (c_dir, k_dir) = {
            let DbPair {
                consensus,
                cache,
                c_dir,
                k_dir,
            } = p_fut;
            drop((consensus, cache));
            (c_dir, k_dir)
        };
        let preflight = preflight_existing_store_pair(c_dir.path(), k_dir.path(), args(), args())?;
        let (consensus, cache) = DbPair::open_paths(c_dir.path(), k_dir.path());
        let p_fut = DbPair {
            consensus,
            cache,
            c_dir,
            k_dir,
        };
        p_fut.stamp_raw(None, Some(future));
        let consensus_before = p_fut.raw_consensus_snapshot();
        let err = preflight
            .ensure_db_version_compatible(&p_fut.consensus, &p_fut.cache)
            .unwrap_err();
        assert!(
            err.to_string().contains("newer than this binary supports"),
            "expected future cache refusal, got: {err}"
        );
        assert_eq!(p_fut.versions(), (Some(4), Some(future)));
        assert_eq!(p_fut.raw_consensus_snapshot(), consensus_before);
        assert_all_cache_counts(&p_fut.cache, 1)?;

        // 3. Defense-in-depth: v4_to_v5::migrate itself refuses a future cache
        //    stamp before clearing or downgrading the cache.
        let err = v4_to_v5::migrate(&p_fut.consensus, &p_fut.cache).unwrap_err();
        assert!(
            err.to_string().contains("newer than this binary supports"),
            "expected future cache refusal in v4_to_v5::migrate, got: {err}"
        );
        assert_eq!(p_fut.versions(), (Some(4), Some(future)));
        assert_all_cache_counts(&p_fut.cache, 1)?;

        Ok(())
    }

    #[test]
    fn preflight_token_binds_to_store_identity_and_mdbx_txnid() -> eyre::Result<()> {
        let args = || DatabaseArguments::irys_testing().unwrap();
        let bad_key = H256::repeat_byte(0x7e);

        // 1. Preflight V4/V4, then a writer reopens consensus RW, inserts a
        //    truncated 1-byte high-bit 0x81 value into IrysBlockHeaders, commits,
        //    and drops. Consuming the stale preflight token must detect the txnid
        //    change, re-run full validation, refuse, and leave V4/V4 + cache intact.
        let p_mutated = DbPair::new();
        let good_key = H256::repeat_byte(0x71);
        p_mutated.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));
        p_mutated.consensus.update_eyre(|tx| {
            put_raw::<IrysBlockHeaders>(
                tx,
                good_key,
                v5_header_bytes(good_key, DataLedger::Publish, 0),
            )?;
            Ok(())
        })?;
        seed_all_cache_tables(&p_mutated.cache, 3, None)?;
        let (c_dir, k_dir) = {
            let DbPair {
                consensus,
                cache,
                c_dir,
                k_dir,
            } = p_mutated;
            drop((consensus, cache));
            (c_dir, k_dir)
        };
        let preflight = preflight_existing_store_pair(c_dir.path(), k_dir.path(), args(), args())?;

        // Concurrent writer modifies consensus between preflight and startup open.
        {
            let writer = crate::open_or_create_db(c_dir.path(), ConsensusTables::ALL, args())?;
            writer.update_eyre(|tx| {
                put_raw::<IrysBlockHeaders>(tx, bad_key, vec![0x81])?;
                Ok(())
            })?;
        }

        let (consensus, cache) = DbPair::open_paths(c_dir.path(), k_dir.path());
        let p_mutated = DbPair {
            consensus,
            cache,
            c_dir,
            k_dir,
        };
        let consensus_before = p_mutated.raw_consensus_snapshot();
        let err = preflight
            .ensure_db_version_compatible(&p_mutated.consensus, &p_mutated.cache)
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<DatabaseMigrationError>(),
                Some(DatabaseMigrationError::StoredRowRejected {
                    table: "IrysBlockHeaders",
                    key,
                    ..
                }) if *key == bad_key
            ),
            "expected StoredRowRejected for bad_key, got: {err}"
        );
        assert_eq!(p_mutated.versions(), (Some(4), Some(4)));
        assert_eq!(p_mutated.raw_consensus_snapshot(), consensus_before);
        assert_all_cache_counts(&p_mutated.cache, 1)?;

        // 2. Passing a preflight token obtained from valid V4/V4 store A to a
        //    different V4/V4 store B carrying a corrupt 0x81 header must refuse
        //    cleanly (even when both stores have the exact same MDBX txnid).
        let store_a = DbPair::new();
        let key_a = H256::repeat_byte(0x72);
        store_a.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));
        store_a.consensus.update_eyre(|tx| {
            put_raw::<IrysBlockHeaders>(tx, key_a, v5_header_bytes(key_a, DataLedger::Publish, 0))?;
            Ok(())
        })?;
        let (a_c_dir, a_k_dir) = {
            let DbPair {
                consensus,
                cache,
                c_dir,
                k_dir,
            } = store_a;
            drop((consensus, cache));
            (c_dir, k_dir)
        };
        let preflight_a =
            preflight_existing_store_pair(a_c_dir.path(), a_k_dir.path(), args(), args())?;

        let store_b = DbPair::new();
        store_b.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));
        store_b.consensus.update_eyre(|tx| {
            put_raw::<IrysBlockHeaders>(tx, bad_key, vec![0x81])?;
            Ok(())
        })?;
        seed_all_cache_tables(&store_b.cache, 4, None)?;
        let b_txnid = store_b.tx_ids().0;
        assert_eq!(
            preflight_a.validated_consensus.as_ref().map(|id| id.txnid),
            Some(b_txnid),
            "test setup expects matching txnids so store identity is what differentiates A and B"
        );
        let b_before = store_b.raw_consensus_snapshot();
        let err = preflight_a
            .ensure_db_version_compatible(&store_b.consensus, &store_b.cache)
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<DatabaseMigrationError>(),
                Some(DatabaseMigrationError::StoredRowRejected {
                    table: "IrysBlockHeaders",
                    key,
                    ..
                }) if *key == bad_key
            ),
            "expected StoredRowRejected for bad_key on store B, got: {err}"
        );
        assert_eq!(store_b.versions(), (Some(4), Some(4)));
        assert_eq!(store_b.raw_consensus_snapshot(), b_before);
        assert_all_cache_counts(&store_b.cache, 1)?;

        // 3. Unmodified V4/V4 store matches the recorded snapshot identity after
        //    reopening RW and migrates cleanly to CURRENT/CURRENT.
        let preflight_clean =
            preflight_existing_store_pair(a_c_dir.path(), a_k_dir.path(), args(), args())?;
        let (consensus_a, cache_a) = DbPair::open_paths(a_c_dir.path(), a_k_dir.path());
        let current_txnid = consensus_a.view(|tx| tx.inner().id())??;
        assert_eq!(
            consensus_snapshot_identity(&consensus_a, current_txnid),
            preflight_clean.validated_consensus,
            "unmodified reopened store should match preflight snapshot identity"
        );
        preflight_clean.ensure_db_version_compatible(&consensus_a, &cache_a)?;
        let store_a = DbPair {
            consensus: consensus_a,
            cache: cache_a,
            c_dir: a_c_dir,
            k_dir: a_k_dir,
        };
        let current = u32::from(DatabaseVersion::CURRENT);
        assert_eq!(store_a.versions(), (Some(current), Some(current)));

        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn preflight_token_fstat_detects_directory_swap_while_open() -> eyre::Result<()> {
        let args = || DatabaseArguments::irys_testing().unwrap();
        let root = TempDirBuilder::new().build();
        let active_dir = root.path().join("active");
        let aside_dir = root.path().join("aside");
        let staged_b_dir = root.path().join("staged_b");
        let cache_dir = root.path().join("cache");

        let good_key = H256::repeat_byte(0x73);
        let bad_key = H256::repeat_byte(0x7f);
        let cursor_bytes = vec![0xde, 0xad, 0xbe, 0xef];

        // Seed valid V4 consensus store A at `active_dir`.
        {
            let env_a = open_or_create_db(&active_dir, ConsensusTables::ALL, args())?;
            env_a.update_eyre(|tx| {
                crate::set_database_schema_version(tx, DatabaseVersion::V4)?;
                Ok(())
            })?;
            env_a.update_eyre(|tx| {
                put_raw::<IrysBlockHeaders>(
                    tx,
                    good_key,
                    v5_header_bytes(good_key, DataLedger::Publish, 0),
                )?;
                Ok(())
            })?;
        }

        // Seed corrupt V4 consensus store B at `staged_b_dir` with the exact same txnid as A.
        {
            let env_b = open_or_create_db(&staged_b_dir, ConsensusTables::ALL, args())?;
            env_b.update_eyre(|tx| {
                crate::set_database_schema_version(tx, DatabaseVersion::V4)?;
                Ok(())
            })?;
            env_b.update_eyre(|tx| {
                put_raw::<IrysBlockHeaders>(tx, bad_key, vec![0x81])?;
                Ok(())
            })?;
        }

        // Seed V4 cache with all tables and an IngressProofSweepCursor.
        {
            let cache = open_or_create_db(&cache_dir, CacheTables::ALL, args())?;
            cache.update_eyre(|tx| {
                crate::set_cache_database_schema_version(tx, DatabaseVersion::V4)?;
                Ok(())
            })?;
            seed_all_cache_tables(&cache, 5, Some(cursor_bytes.clone()))?;
        }

        // Open A read-only and validate it, then swap `active_dir` to B *while A is still open*
        // before recording A's snapshot identity. Because `consensus_snapshot_identity` uses
        // `mdbx_env_get_fd` + `fstat`, it must record A's underlying inode rather than B's.
        let ro_args = args().with_log_level(None).with_exclusive(Some(false));
        let env_a_ro = DatabaseEnv::open(&active_dir, DatabaseEnvKind::RO, ro_args)?;
        let (_stored, a_txnid) =
            refuse_unbootable_consensus_and_read_version_with_txnid(&env_a_ro)?;

        std::fs::rename(&active_dir, &aside_dir)?;
        std::fs::rename(&staged_b_dir, &active_dir)?;

        let identity_a = consensus_snapshot_identity(&env_a_ro, a_txnid);
        assert!(
            identity_a.is_some(),
            "open MDBX fd should produce a snapshot identity on Unix"
        );
        let preflight_a = StorePairPreflight {
            validated_consensus: identity_a,
        };
        drop(env_a_ro);

        // Now open the replacement store B at `active_dir` RW with the V4 cache.
        let (consensus_b, cache) = DbPair::open_paths(&active_dir, &cache_dir);
        let b_txnid = consensus_b.view(|tx| tx.inner().id())??;
        assert_eq!(
            preflight_a.validated_consensus.as_ref().map(|id| id.txnid),
            Some(b_txnid),
            "test setup expects matching txnids so fstat (dev, ino) is what differentiates A and B"
        );
        let b_headers_before = raw_keyed_rows::<IrysBlockHeaders>(&consensus_b);

        let err = preflight_a
            .ensure_db_version_compatible(&consensus_b, &cache)
            .unwrap_err();
        assert!(
            matches!(
                err.downcast_ref::<DatabaseMigrationError>(),
                Some(DatabaseMigrationError::StoredRowRejected {
                    table: "IrysBlockHeaders",
                    key,
                    ..
                }) if *key == bad_key
            ),
            "expected StoredRowRejected for bad_key on swapped-in store B, got: {err}"
        );

        // Both V4 stamps, B's rows, all cache tables, and the sweep cursor must be preserved.
        assert_eq!(
            consensus_b.view(crate::database_schema_version)??,
            Some(u32::from(DatabaseVersion::V4))
        );
        assert_eq!(
            cache.view(crate::cache_database_schema_version)??,
            Some(u32::from(DatabaseVersion::V4))
        );
        assert_eq!(
            raw_keyed_rows::<IrysBlockHeaders>(&consensus_b),
            b_headers_before
        );
        assert_all_cache_counts(&cache, 1)?;
        let saved_cursor =
            cache.view(|tx| tx.get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor))??;
        assert_eq!(saved_cursor, Some(cursor_bytes));

        Ok(())
    }

    #[test]
    fn runtime_decompress_accepts_legacy_v1_headers_and_rejects_legacy_commitments() {
        let block_hash = H256::repeat_byte(0x33);
        let legacy_header = v5_header_bytes(block_hash, DataLedger::Publish, 0);
        assert_eq!(legacy_header[0] & 0x80, 0);
        CompactIrysBlockHeader::decompress(&legacy_header)
            .expect("legacy V1 header must decode via mixed-format runtime Decompress")
            .into_value(block_hash)
            .expect("legacy V1 header must bind to matching key");

        for commitment in [
            crate::legacy_row_fixtures::commitment_v1(CommitmentTypeV1::Stake, U256::from(10_u64)),
            CommitmentTransaction::new_stake(&ConsensusConfig::testing(), H256::repeat_byte(0x44)),
        ] {
            let mut legacy_bytes = Vec::new();
            irys_types::Compact::to_compact(&commitment, &mut legacy_bytes);
            assert_eq!(legacy_bytes[0] & 0x80, 0);
            assert!(matches!(
                crate::tables::CompactCommitment::decompress(&legacy_bytes),
                Err(DatabaseError::Decode)
            ));
        }
    }

    #[test]
    fn legacy_header_truncation_fails_the_scan_and_the_row_check() {
        for (proofs, expected) in [(0_usize, false), (1, true)] {
            let hash = H256::repeat_byte(proofs as u8 + 1);
            let header = v5_header_bytes(hash, DataLedger::Publish, proofs);
            assert!(header.len() > 2);
            for len in 0..header.len() {
                assert!(
                    legacy_v1_header_scan::has_ingress_proofs(&header[..len]).is_err(),
                    "{len}"
                );
                assert!(
                    CompactIrysBlockHeader::decompress(&header[..len]).is_err(),
                    "{len}"
                );
            }
            assert_eq!(
                legacy_v1_header_scan::has_ingress_proofs(&header).expect("full"),
                expected
            );
            if proofs == 0 {
                CompactIrysBlockHeader::decompress(&header)
                    .expect("full legacy header")
                    .into_value(hash)
                    .expect("bind legacy header");
            } else {
                assert!(CompactIrysBlockHeader::decompress(&header).is_err());
            }
        }
    }

    #[test]
    fn bad_row_preflight_refusals_keep_stamps_rows_and_cache() -> eyre::Result<()> {
        let mut frozen = crate::legacy_row_fixtures::frozen_rows();
        let good_header = frozen.remove("header_v1_default").expect("frozen header");
        let v1_proof_header = include_bytes!("../fixtures/v5_publish_v1_proof_header.bin").to_vec();
        let (bad_key, wrong_key) = (H256::repeat_byte(0x22), H256::repeat_byte(0x99));

        // 1. V4: valid first header + corrupted signature parity byte (103) names bad_key & reason.
        let good_v4_key = H256::repeat_byte(0x01);
        let good_v4 = v5_header_bytes(good_v4_key, DataLedger::Publish, 0);
        let mut bad_v4 = good_v4.clone();
        assert!(bad_v4.len() > 103);
        bad_v4[103] = 2;
        assert!(
            legacy_v1_header_scan::has_ingress_proofs(&bad_v4)
                .unwrap_err()
                .to_string()
                .contains("signature parity")
        );
        assert_bad_row_refused_without_changes(
            DatabaseVersion::V4,
            DatabaseVersion::V4,
            |tx| {
                put_raw::<IrysBlockHeaders>(tx, good_v4_key, good_v4)?;
                put_raw::<IrysBlockHeaders>(tx, bad_key, bad_v4)?;
                Ok(())
            },
            "IrysBlockHeaders",
            bad_key,
            "signature parity",
        )?;

        // 2. V4: data-transaction refusal stays ahead of a header the reader rejects.
        let p_dt = DbPair::new();
        p_dt.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));
        p_dt.consensus.update_eyre(|tx| {
            crate::insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
            put_raw::<IrysBlockHeaders>(tx, bad_key, v1_proof_header)?;
            Ok(())
        })?;
        let err = ensure_db_version_compatible(&p_dt.consensus, &p_dt.cache).unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        assert_eq!(p_dt.versions(), (Some(4), Some(4)));

        // 4. V4: commitment stored under wrong key refuses before clearing cache.
        let commitment =
            crate::legacy_row_fixtures::commitment_v1(CommitmentTypeV1::Stake, U256::from(10_u64));
        assert_ne!(commitment.id(), wrong_key);
        assert_bad_row_refused_without_changes(
            DatabaseVersion::V4,
            DatabaseVersion::V4,
            |tx| {
                put_raw::<IrysBlockHeaders>(tx, H256::zero(), good_header)?;
                put_legacy_row::<IrysCommitments>(tx, wrong_key, &commitment)?;
                Ok(())
            },
            "IrysCommitments",
            wrong_key,
            "id mismatch",
        )?;
        Ok(())
    }

    #[test]
    fn v5_mixed_legacy_and_tagged_rows_and_capacity_header_migrate() -> eyre::Result<()> {
        let current = u32::from(DatabaseVersion::CURRENT);
        let cache_key = DataCommitment(H256::repeat_byte(0x61));

        // 1. V5 consensus with both legacy and tagged rows across all 3 tables + V4 cache.
        let pair = DbPair::new();
        pair.stamp(Some(DatabaseVersion::CURRENT), Some(DatabaseVersion::V4));
        pair.cache.update_eyre(|tx| {
            Ok(tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?)
        })?;

        let mut legacy_h = IrysBlockHeader::V1(IrysBlockHeaderV1::default());
        legacy_h.block_hash = H256::repeat_byte(0x01);
        let mut tagged_h = IrysBlockHeader::V1(IrysBlockHeaderV1::default());
        tagged_h.block_hash = H256::repeat_byte(0x11);
        let tagged_h_bytes = encode_block(&tagged_h);
        assert_ne!(tagged_h_bytes[0] & 0x80, 0);
        let _ = bind_block(
            decode_block(&tagged_h_bytes).expect("decode"),
            tagged_h.block_hash,
        );

        let legacy_c =
            crate::legacy_row_fixtures::commitment_v1(CommitmentTypeV1::Stake, U256::from(10_u64));
        let tagged_c = CommitmentTransaction::V1(CommitmentV1WithMetadata {
            tx: CommitmentTransactionV1 {
                id: H256::repeat_byte(0x44),
                ..Default::default()
            },
            metadata: CommitmentTransactionMetadata::new(),
        });
        let tagged_c_bytes = encode_commitment(&tagged_c);
        assert_ne!(tagged_c_bytes[0] & 0x80, 0);

        let legacy_tx = crate::legacy_row_fixtures::data_tx(None, BoundedFee::from_u64(8));
        let tagged_tx_id = H256::repeat_byte(0x55);
        let tagged_tx_bytes = encode_data_tx(&legacy_tx);
        assert_ne!(legacy_tx.id(), tagged_tx_id);
        assert_ne!(tagged_tx_bytes[0] & 0x80, 0);

        pair.consensus.update_eyre(|tx| {
            put_legacy_row::<IrysBlockHeaders>(tx, legacy_h.block_hash, &legacy_h)?;
            put_raw::<IrysBlockHeaders>(tx, tagged_h.block_hash, tagged_h_bytes)?;
            put_legacy_row::<IrysCommitments>(tx, legacy_c.id(), &legacy_c)?;
            put_raw::<IrysCommitments>(tx, tagged_c.id(), tagged_c_bytes)?;
            put_legacy_row::<IrysDataTxHeaders>(tx, legacy_tx.id(), &legacy_tx)?;
            put_raw::<IrysDataTxHeaders>(tx, tagged_tx_id, tagged_tx_bytes)?;
            Ok(())
        })?;
        let before = pair.raw_consensus_snapshot();
        pair.check()?;
        assert_eq!(pair.versions(), (Some(current), Some(current)));
        assert_eq!(pair.raw_consensus_snapshot(), before);
        assert_eq!(pair.cache.tx()?.get::<CachedDataRoots>(cache_key)?, None);

        // 2. V5 consensus with V2 capacity header (no chunk row) still clears pre-V5 cache.
        let cap_pair = DbPair::new();
        cap_pair.stamp(Some(DatabaseVersion::CURRENT), Some(DatabaseVersion::V4));
        cap_pair.cache.update_eyre(|tx| {
            Ok(tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?)
        })?;
        let mut capacity = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        (
            capacity.poa.chunk,
            capacity.poa.tx_path,
            capacity.poa.data_path,
            capacity.poa.ledger_id,
        ) = (None, None, None, None);
        (capacity.block_hash, capacity.height) = (H256::repeat_byte(0x45), 3);
        assert!(!capacity.poa_chunk_required());
        cap_pair.consensus.update_eyre(|tx| {
            Ok(put_raw::<IrysBlockHeaders>(
                tx,
                capacity.block_hash,
                encode_block(&capacity),
            )?)
        })?;

        cap_pair.check()?;
        assert_eq!(cap_pair.versions(), (Some(current), Some(current)));
        assert_eq!(
            cap_pair.cache.tx()?.get::<CachedDataRoots>(cache_key)?,
            None
        );
        Ok(())
    }

    #[test]
    fn pre_v5_data_txs_and_newer_cache_precedence_refusals() -> eyre::Result<()> {
        // V4 with data transaction refuses before touching cache or stamps.
        let p4 = DbPair::new();
        p4.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));
        p4.consensus.update_eyre(|tx| {
            crate::insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))
        })?;
        seed_all_cache_tables(&p4.cache, 5, None)?;
        let tx_before = p4.tx_ids();
        let err = p4.check().unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        let msg = err.to_string();
        assert!(
            msg.contains("version 1 data trees")
                && msg.contains("sync from genesis")
                && msg.contains("empty data directory")
        );
        assert_eq!(
            (p4.versions(), p4.tx_ids()),
            ((Some(4), Some(4)), tx_before)
        );
        assert_all_cache_counts(&p4.cache, 1)?;

        // Unstamped V0 DB with block + legacy tx refuses with zero writes.
        let p0 = DbPair::new();
        let legacy_tx_id = H256::random();
        p0.consensus.update_eyre(|tx| {
            let header = IrysBlockHeader::default();
            let block_hash = header.block_hash;
            tx.put::<IrysBlockHeaders>(
                block_hash,
                CompactIrysBlockHeader::for_key(header, block_hash)?,
            )?;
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
        let tx_before = p0.tx_ids();
        let err = p0.check().unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        assert_eq!((p0.versions(), p0.tx_ids()), ((None, None), tx_before));
        assert_eq!(p0.consensus.tx()?.entries::<IrysBlockHeaders>()?, 1);

        // Newer cache stamp does not mask a populated V4 consensus refusal.
        let future = u32::from(DatabaseVersion::CURRENT) + 1;
        let masked = DbPair::new();
        masked.stamp_raw(Some(4), Some(future));
        masked.consensus.update_eyre(|tx| {
            crate::insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))
        })?;
        let err = masked.check().unwrap_err();
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        assert_eq!(masked.versions(), (Some(4), Some(future)));
        Ok(())
    }

    #[test]
    fn startup_version_stamping_forward_migration_read_only_and_future_rejections()
    -> eyre::Result<()> {
        let current = u32::from(DatabaseVersion::CURRENT);
        assert_eq!(current, DatabaseVersion::V5 as u32);
        let future = current + 1;

        // Read-only schema guards accept only CURRENT (V5), refusing unstamped, V4, and future stamps.
        let ro = DbPair::new();
        assert!(
            require_read_only_consensus_schema(&ro.consensus).is_err()
                && require_read_only_cache_schema(&ro.cache).is_err()
        );
        for (v, ok) in [
            (DatabaseVersion::V4, false),
            (DatabaseVersion::CURRENT, true),
        ] {
            ro.stamp(Some(v), Some(v));
            assert_eq!(
                require_read_only_consensus_schema(&ro.consensus).is_ok(),
                ok
            );
            assert_eq!(require_read_only_cache_schema(&ro.cache).is_ok(), ok);
        }
        ro.stamp_raw(None, Some(future));
        assert!(require_read_only_cache_schema(&ro.cache).is_err());

        // Fresh, CURRENT-with-missing-cache, and empty V1 all converge to (CURRENT, CURRENT).
        for (c_v, k_v) in [
            (None, None),
            (Some(DatabaseVersion::CURRENT), None),
            (Some(DatabaseVersion::V1), None),
        ] {
            let pair = DbPair::new();
            pair.stamp(c_v, k_v);
            pair.check()?;
            assert_eq!(pair.versions(), (Some(current), Some(current)));
            pair.check()?;
        }

        // Empty unstamped consensus with CURRENT cache stamps consensus in 1 write txn and 0 cache txns.
        let direct = DbPair::new();
        direct.stamp(None, Some(DatabaseVersion::CURRENT));
        let (c_before, k_before) = direct.tx_ids();
        direct.check()?;
        assert_eq!(direct.versions(), (Some(current), Some(current)));
        assert_eq!(direct.tx_ids(), (c_before + 1, k_before));

        // Newer consensus or newer cache version is rejected.
        for (c_raw, k_raw, expected) in [
            (Some(future), None, "newer than this binary supports"),
            (None, Some(future), "Cache database schema version"),
        ] {
            let pair = DbPair::new();
            pair.stamp_raw(c_raw, k_raw);
            assert!(pair.check().unwrap_err().to_string().contains(expected));
        }
        Ok(())
    }

    #[test]
    fn v4_to_v5_rewrites_legacy_ledger_index_items_and_resumes_after_crash() -> eyre::Result<()> {
        use crate::tables::{CompactLedgerIndexItem, LEDGER_INDEX_ITEM_ENCODED_LEN};
        use reth_db_api::table::Compress as _;

        let encode_legacy_item = |item: &LedgerIndexItem| -> Vec<u8> {
            let mut buf = Vec::new();
            let _ = Compact::to_compact(item, &mut buf);
            buf
        };

        let items_for_height = |h: u64| -> Vec<LedgerIndexItem> {
            vec![
                LedgerIndexItem {
                    total_chunks: h * 10,
                    tx_root: H256::repeat_byte((h as u8).wrapping_add(1)),
                    ledger: DataLedger::Publish,
                },
                LedgerIndexItem {
                    total_chunks: h * 20 + 1,
                    tx_root: H256::repeat_byte((h as u8).wrapping_add(2)),
                    ledger: DataLedger::Submit,
                },
                LedgerIndexItem {
                    total_chunks: h * 30 + 2,
                    tx_root: H256::repeat_byte((h as u8).wrapping_add(3)),
                    ledger: DataLedger::OneYear,
                },
                LedgerIndexItem {
                    total_chunks: h * 40 + 3,
                    tx_root: H256::repeat_byte((h as u8).wrapping_add(4)),
                    ledger: DataLedger::ThirtyDay,
                },
            ]
        };

        let pair = DbPair::new();
        pair.stamp(Some(DatabaseVersion::V4), Some(DatabaseVersion::V4));
        pair.consensus.update_eyre(|tx| {
            for h in 0_u64..6 {
                tx.put::<MigratedBlockHashes>(h, H256::repeat_byte(h as u8 + 0xA0))?;
                for item in items_for_height(h) {
                    let legacy = encode_legacy_item(&item);
                    assert!(
                        (34..=42).contains(&legacy.len()),
                        "legacy length {} must be disjoint from 44",
                        legacy.len()
                    );
                    tx.put::<RawDupSort<IrysBlockIndexItems>>(
                        RawKey::new(h),
                        RawValue::from_vec(legacy),
                    )?;
                }
            }
            // Simulate a mid-height crash before resume: height 2 already has
            // Publish and OneYear rewritten to 44 bytes while Submit and ThirtyDay
            // are still legacy.
            let h2 = items_for_height(2);
            for idx in [0_usize, 2] {
                let legacy = encode_legacy_item(&h2[idx]);
                tx.delete::<RawDupSort<IrysBlockIndexItems>>(
                    RawKey::new(2),
                    Some(RawValue::from_vec(legacy)),
                )?;
                tx.put::<RawDupSort<IrysBlockIndexItems>>(
                    RawKey::new(2),
                    RawValue::from_vec(CompactLedgerIndexItem(h2[idx].clone()).compress()),
                )?;
            }
            Ok(())
        })?;

        // First run with small batch cap to exercise multi-batch pagination.
        let stats = v4_to_v5::rewrite_ledger_index_items_limited(&pair.consensus, 5, 200)?;
        assert_eq!(stats.rewritten, 6 * 4 - 2);
        assert!(stats.batches > 1);

        // Second run is a no-op (idempotent crash resume).
        let stats2 = v4_to_v5::rewrite_ledger_index_items_limited(&pair.consensus, 5, 200)?;
        assert_eq!(stats2.rewritten, 0);

        // Full V4 -> V5 migration also succeeds and stamps V5.
        pair.check()?;
        assert_eq!(
            pair.versions(),
            (
                Some(u32::from(DatabaseVersion::V5)),
                Some(u32::from(DatabaseVersion::V5))
            )
        );

        // Verify every row is 44 bytes, reads back in canonical DataLedger order,
        // and supports DupSort `seek_by_key_subkey`.
        pair.consensus.view_eyre(|tx| {
            for h in 0_u64..6 {
                let expected = items_for_height(h);
                let block_item = crate::block_index_item_by_height(tx, &h)?;
                assert_eq!(block_item.ledgers, expected);

                let mut raw_cur = tx.cursor_dup_read::<RawDupSort<IrysBlockIndexItems>>()?;
                let raw_dups: Vec<_> = raw_cur
                    .walk_dup(Some(RawKey::new(h)), None)?
                    .collect::<Result<Vec<_>, _>>()?;
                assert_eq!(raw_dups.len(), 4);
                for (_, v) in raw_dups {
                    assert_eq!(v.raw_value().len(), LEDGER_INDEX_ITEM_ENCODED_LEN);
                }

                for item in &expected {
                    let sought = crate::block_index_ledger_item_by_height(tx, h, item.ledger)?;
                    assert_eq!(sought.as_ref(), Some(item));
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn f6_duplicate_ledger_rows_at_same_height_rejected_by_preflight_and_migration()
    -> eyre::Result<()> {
        use crate::tables::{CompactLedgerIndexItem, IrysBlockIndexItems};
        use irys_types::{DataLedger, LedgerIndexItem};
        use reth_db_api::table::Compress as _;
        use reth_db_api::tables::{RawDupSort, RawKey, RawValue};

        // Two conflicting legacy Publish rows at height 0: totals 1 and 2.
        let legacy_publish = |total: u8| -> Vec<u8> {
            let mut out = Vec::with_capacity(35);
            out.push(0x01); // flag byte: total_chunks_len = 1
            out.push(total);
            out.extend_from_slice(&[0_u8; 32]); // tx_root
            out.push(0x00); // legacy declaration index 0 => Publish
            out
        };

        let pair = DbPair::new();
        pair.stamp_raw(Some(4), Some(4));
        pair.consensus.update_eyre(|tx| {
            tx.put::<RawDupSort<IrysBlockIndexItems>>(
                RawKey::new(0),
                RawValue::from_vec(legacy_publish(1)),
            )?;
            tx.put::<RawDupSort<IrysBlockIndexItems>>(
                RawKey::new(0),
                RawValue::from_vec(legacy_publish(2)),
            )?;
            Ok(())
        })?;

        // Preflight rejects duplicate (height, ledger).
        let err = pair.check().unwrap_err();
        assert!(
            err.to_string().contains("duplicate ledger"),
            "expected duplicate ledger preflight error, got: {err}"
        );

        // Direct v4_to_v5::migrate also rejects duplicate (height, ledger).
        let err = v4_to_v5::migrate(&pair.consensus, &pair.cache).unwrap_err();
        assert!(
            err.to_string().contains("duplicate ledger"),
            "expected duplicate ledger migration error, got: {err}"
        );

        // Mixed legacy + current 44-byte row for the same (height, ledger) is also rejected.
        let pair_mixed = DbPair::new();
        pair_mixed.stamp_raw(Some(4), Some(4));
        let current_publish = CompactLedgerIndexItem(LedgerIndexItem {
            total_chunks: 2,
            tx_root: H256::zero(),
            ledger: DataLedger::Publish,
        })
        .compress();
        pair_mixed.consensus.update_eyre(|tx| {
            tx.put::<RawDupSort<IrysBlockIndexItems>>(
                RawKey::new(0),
                RawValue::from_vec(legacy_publish(1)),
            )?;
            tx.put::<RawDupSort<IrysBlockIndexItems>>(
                RawKey::new(0),
                RawValue::from_vec(current_publish),
            )?;
            Ok(())
        })?;
        let err = pair_mixed.check().unwrap_err();
        assert!(
            err.to_string().contains("duplicate ledger"),
            "expected duplicate ledger preflight error on mixed rows, got: {err}"
        );
        let err = v4_to_v5::migrate(&pair_mixed.consensus, &pair_mixed.cache).unwrap_err();
        assert!(
            err.to_string().contains("duplicate ledger"),
            "expected duplicate ledger migration error on mixed rows, got: {err}"
        );

        Ok(())
    }
}
