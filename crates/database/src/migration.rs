use crate::db::IrysDatabaseExt as _;
use irys_types::{DatabaseVersion, H256, IrysBlockHeader};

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
    /// A V5 or V6 database contains data transaction headers this binary does not rewrite.
    DataTransactionsBeforeCurrentHeader,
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
            Self::DataTransactionsBeforeCurrentHeader => write!(
                formatter,
                "The chain database contains data transactions stored before the current \
                 transaction header layout. This node does not rewrite those header bytes; \
                 sync from genesis using an empty data directory."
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
            let (block_hash, compact_header) = result?;
            let block_header = compact_header.into_value(block_hash)?;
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

            // This step runs before the V8 stamp. That check refuses a new
            // storage tag, so the row keeps the previous Compact layout.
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
    use reth_db::mdbx::Error as MdbxError;

    env.view(|tx| -> eyre::Result<bool> {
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
    })?
}

/// Checks for confirmed data transactions without decoding headers whose layout
/// depends on the database schema version.
pub(crate) fn database_contains_data_transactions(consensus: &DatabaseEnv) -> eyre::Result<bool> {
    use crate::tables::IrysDataTxHeaders;

    read_without_timeout(consensus, |tx| Ok(tx.entries::<IrysDataTxHeaders>()? != 0))
}

/// A full table scan. The env may still use the default read timeout. This
/// transaction does not.
fn read_without_timeout<T>(
    env: &DatabaseEnv,
    f: impl FnOnce(&<DatabaseEnv as reth_db::Database>::TX) -> eyre::Result<T>,
) -> eyre::Result<T> {
    use reth_db::Database as _;
    use reth_db::transaction::DbTx as _;

    let mut tx = env.tx()?;
    tx.disable_long_read_transaction_safety();
    pause_full_scan_for_test();
    let result = f(&tx)?;
    tx.commit()?;
    Ok(result)
}

/// Reads a legacy header with the checked reader. Proof bytes stay opaque.
mod v5_header_scan {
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

fn cache_storage_tag_is_new(bytes: &[u8]) -> bool {
    bytes.get(1).is_some_and(|byte| byte & 0x80 != 0)
}

fn reject_stored_row(table: &'static str, key: H256, reason: &'static str) -> eyre::Report {
    DatabaseMigrationError::StoredRowRejected { table, key, reason }.into()
}

/// Read retained consensus rows before any stamp write.
///
/// A V7 row with a new storage tag is refused. A current row may use either
/// layout. A legacy row must decode and its stored id must equal the key.
/// Data-transaction rows are checked for a V7 store and for the current stamp.
/// An older store is already refused when that table is not empty. The function
/// does not write.
pub fn validate_v7_consensus_rows(consensus: &DatabaseEnv) -> eyre::Result<()> {
    validate_consensus_rows(consensus, true, false)
}

pub(crate) fn validate_v8_consensus_rows(consensus: &DatabaseEnv) -> eyre::Result<()> {
    validate_consensus_rows(consensus, true, true)
}

fn validate_consensus_rows(
    consensus: &DatabaseEnv,
    check_data: bool,
    allow_new: bool,
) -> eyre::Result<()> {
    read_without_timeout(consensus, |tx| {
        validate_consensus_rows_in_tx(consensus, tx, check_data, allow_new)
    })
}

#[cfg(any(test, feature = "test-utils"))]
thread_local! {
    static FULL_SCAN_DELAY: std::cell::Cell<Option<std::time::Duration>> =
        const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-utils"))]
pub fn set_full_scan_delay_for_test(delay: std::time::Duration) {
    FULL_SCAN_DELAY.with(|cell| cell.set(Some(delay)));
}

fn pause_full_scan_for_test() {
    #[cfg(any(test, feature = "test-utils"))]
    if let Some(delay) = FULL_SCAN_DELAY.with(std::cell::Cell::take) {
        std::thread::sleep(delay);
    }
}

/// Keyed by the database directory. A later open of the same directory, and
/// every transaction on one open, share the count.
#[cfg(any(test, feature = "test-utils"))]
static FULL_CONSENSUS_SCANS: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, u64>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn note_full_consensus_scan(db: &DatabaseEnv) {
    #[cfg(any(test, feature = "test-utils"))]
    {
        use reth_db::Database as _;

        let mut counts = FULL_CONSENSUS_SCANS.lock().expect("scan count");
        *counts.entry(db.path()).or_insert(0) += 1;
    }
    #[cfg(not(any(test, feature = "test-utils")))]
    {
        let _ = db;
    }
}

#[cfg(any(test, feature = "test-utils"))]
pub fn reset_full_consensus_scans(db: &DatabaseEnv) {
    use reth_db::Database as _;

    let mut counts = FULL_CONSENSUS_SCANS.lock().expect("scan count");
    counts.insert(db.path(), 0);
}

#[cfg(any(test, feature = "test-utils"))]
pub fn full_consensus_scans(db: &DatabaseEnv) -> u64 {
    use reth_db::Database as _;

    let counts = FULL_CONSENSUS_SCANS.lock().expect("scan count");
    counts.get(&db.path()).copied().unwrap_or(0)
}

#[cfg(test)]
mod scan_count {
    use super::DatabaseEnv;
    use crate::db::IrysDatabaseExt as _;
    use crate::tables::ConsensusTables;
    use crate::{IrysDatabaseArgs as _, open_or_create_db, set_database_schema_version};
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::DatabaseVersion;
    use reth_db::mdbx::DatabaseArguments;

    fn stamped_v8() -> (impl Drop, DatabaseEnv) {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open db");
        db.update_eyre(|tx| {
            set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            Ok(())
        })
        .expect("stamp V8");
        (dir, db)
    }

    #[test]
    fn a_scan_of_another_database_leaves_this_count_unchanged() {
        let (_dir_a, db_a) = stamped_v8();
        let (_dir_b, db_b) = stamped_v8();
        super::reset_full_consensus_scans(&db_a);
        super::validate_v8_consensus_rows(&db_b).expect("scan the other database");
        assert_eq!(super::full_consensus_scans(&db_a), 0);
        super::validate_v8_consensus_rows(&db_a).expect("scan this database");
        assert_eq!(super::full_consensus_scans(&db_a), 1);
    }

    /// A direct table walk on a pool thread counts that database only.
    #[test]
    fn a_direct_scan_on_a_pool_worker_counts_only_that_database() {
        let (_dir_a, db_a) = stamped_v8();
        let (_dir_b, db_b) = stamped_v8();
        super::reset_full_consensus_scans(&db_a);
        super::reset_full_consensus_scans(&db_b);
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(2)
            .build()
            .expect("pool");
        pool.install(|| {
            assert!(
                rayon::current_thread_index().is_some(),
                "the scan must run on a pool worker"
            );
            db_a.view_eyre(|tx| {
                super::validate_consensus_rows_in_tx(&db_a, tx, true, true)?;
                Ok(())
            })
            .expect("direct scan");
        });
        assert_eq!(super::full_consensus_scans(&db_a), 1);
        assert_eq!(super::full_consensus_scans(&db_b), 0);
    }
}

fn check_tagged_row(
    table: &'static str,
    key: H256,
    bytes: &[u8],
    allow_new: bool,
    decode_and_bind: impl FnOnce(&[u8], H256) -> Result<(), &'static str>,
) -> eyre::Result<()> {
    if !allow_new && storage_tag_is_new(bytes) {
        return Err(reject_stored_row(table, key, "new storage tag"));
    }
    decode_and_bind(bytes, key).map_err(|reason| reject_stored_row(table, key, reason))
}

/// A chunk row is present when its key exists. The payload is not decoded.
pub(crate) trait PoaChunkProbe {
    fn poa_chunk_row_exists(&self, hash: H256) -> eyre::Result<bool>;
}

impl PoaChunkProbe for <DatabaseEnv as crate::reth_db::Database>::TX {
    fn poa_chunk_row_exists(&self, hash: H256) -> eyre::Result<bool> {
        use crate::tables::IrysPoAChunks;
        use reth_db::mdbx::Error as MdbxError;
        use reth_db::table::Encode as _;

        let table = match self
            .inner()
            .open_db(Some(<IrysPoAChunks as reth_db::table::Table>::NAME))
        {
            Ok(db) => db,
            Err(MdbxError::NotFound) => return Ok(false),
            Err(err) => return Err(eyre::eyre!("open IrysPoAChunks: {err}")),
        };
        let mut cursor = self
            .inner()
            .cursor(table.dbi())
            .map_err(|err| eyre::eyre!("IrysPoAChunks cursor: {err}"))?;
        let key = hash.encode();
        match cursor.set::<()>(key.as_ref()) {
            Ok(value) => Ok(value.is_some()),
            Err(MdbxError::NotFound) => Ok(false),
            Err(err) => Err(eyre::eyre!("IrysPoAChunks lookup: {err}")),
        }
    }
}

fn check_block_bytes<TX>(tx: &TX, hash: H256, bytes: &[u8], allow_new: bool) -> eyre::Result<()>
where
    TX: reth_db::transaction::DbTx + PoaChunkProbe,
{
    use crate::compact_row::{bind_block, decode_block};

    if !allow_new && storage_tag_is_new(bytes) {
        return Err(reject_stored_row(
            "IrysBlockHeaders",
            hash,
            "new storage tag",
        ));
    }
    let decoded = decode_block(bytes)
        .map_err(|error| reject_stored_row("IrysBlockHeaders", hash, error.reason))?;
    let header = bind_block(decoded, hash)
        .map_err(|error| reject_stored_row("IrysBlockHeaders", hash, error.reason))?;
    // A version 2 data header stores its chunk in a separate row. A
    // version 2 capacity header has no chunk. Version 1 tolerates a
    // missing chunk row.
    match header {
        IrysBlockHeader::V1(_) => {}
        IrysBlockHeader::V2(_) => {
            if header.poa_chunk_required() && !tx.poa_chunk_row_exists(hash)? {
                return Err(reject_stored_row(
                    "IrysPoAChunks",
                    hash,
                    "missing poa chunk",
                ));
            }
        }
    }
    Ok(())
}

fn check_data_bytes(id: H256, bytes: &[u8], allow_new: bool) -> eyre::Result<()> {
    use crate::compact_row::{bind_data_tx, decode_data_tx};

    check_tagged_row("IrysDataTxHeaders", id, bytes, allow_new, |bytes, id| {
        let decoded = decode_data_tx(bytes).map_err(|error| error.reason)?;
        bind_data_tx(decoded, id).map_err(|error| error.reason)?;
        Ok(())
    })
}

fn check_commitment_bytes(id: H256, bytes: &[u8], allow_new: bool) -> eyre::Result<()> {
    use crate::compact_row::{bind_commitment, decode_commitment};

    check_tagged_row("IrysCommitments", id, bytes, allow_new, |bytes, id| {
        let decoded = decode_commitment(bytes).map_err(|error| error.reason)?;
        bind_commitment(decoded, id).map_err(|error| error.reason)?;
        Ok(())
    })
}

/// Check the named header and data-transaction rows. A missing key is left
/// for the typed read. This does not walk the tables.
pub(crate) fn check_requested_header_rows<TX>(
    tx: &TX,
    allow_new: bool,
    block_hashes: &[H256],
    tx_ids: &[H256],
) -> eyre::Result<()>
where
    TX: reth_db::transaction::DbTx + PoaChunkProbe,
{
    use crate::tables::{IrysBlockHeaders, IrysDataTxHeaders};
    use reth_db_api::tables::{RawKey, RawTable};

    for hash in block_hashes {
        let Some(value) = tx.get::<RawTable<IrysBlockHeaders>>(RawKey::new(*hash))? else {
            continue;
        };
        check_block_bytes(tx, *hash, &value.into_value(), allow_new)?;
    }
    for id in tx_ids {
        let Some(value) = tx.get::<RawTable<IrysDataTxHeaders>>(RawKey::new(*id))? else {
            continue;
        };
        check_data_bytes(*id, &value.into_value(), allow_new)?;
    }
    Ok(())
}

/// Same row check as [`validate_v7_consensus_rows`], on the caller's transaction.
/// `allow_new` accepts the tagged layout. V7 passes `false`.
///
/// `db` is the environment that owns `tx`. The scan count uses that path, so a
/// direct call cannot skip the count.
pub(crate) fn validate_consensus_rows_in_tx<TX>(
    db: &DatabaseEnv,
    tx: &TX,
    check_data: bool,
    allow_new: bool,
) -> eyre::Result<()>
where
    TX: reth_db::transaction::DbTx + PoaChunkProbe,
{
    use crate::tables::{IrysBlockHeaders, IrysCommitments, IrysDataTxHeaders};
    use reth_db::cursor::DbCursorRO as _;
    use reth_db_api::tables::RawTable;

    note_full_consensus_scan(db);
    let mut headers = tx.cursor_read::<RawTable<IrysBlockHeaders>>()?;
    for row in headers.walk(None)? {
        let (key, value) = row?;
        check_block_bytes(tx, key.key()?, value.raw_value(), allow_new)?;
    }
    drop(headers);

    if check_data {
        let mut data_txs = tx.cursor_read::<RawTable<IrysDataTxHeaders>>()?;
        for row in data_txs.walk(None)? {
            let (key, value) = row?;
            check_data_bytes(key.key()?, value.raw_value(), allow_new)?;
        }
    }

    let mut commitments = tx.cursor_read::<RawTable<IrysCommitments>>()?;
    for row in commitments.walk(None)? {
        let (key, value) = row?;
        check_commitment_bytes(key.key()?, value.raw_value(), allow_new)?;
    }
    Ok(())
}

/// A V7 cache keeps its rows. A new cache tag, or a row that does not decode,
/// is refused before the stamp write.
pub fn validate_v7_cache_rows<TX: reth_db::transaction::DbTx>(tx: &TX) -> eyre::Result<()> {
    use crate::compact_row::decode_cache;
    use crate::tables::CachedDataRoots;
    use reth_db::cursor::DbCursorRO as _;
    use reth_db_api::tables::RawTable;

    let mut cursor = tx.cursor_read::<RawTable<CachedDataRoots>>()?;
    for row in cursor.walk(None)? {
        let (key, value) = row?;
        let bytes = value.raw_value();
        let root = key.key()?.0;
        if cache_storage_tag_is_new(bytes) {
            return Err(reject_stored_row(
                "CachedDataRoots",
                root,
                "new storage tag",
            ));
        }
        if let Err(error) = decode_cache(bytes) {
            return Err(reject_stored_row("CachedDataRoots", root, error.reason));
        }
    }
    Ok(())
}

/// Same raw scan boot runs before it decodes a block header. Callers outside
/// this crate use it so a legacy proof is refused before a cache env is created
/// or a snapshot is purged. The scan stops once the stamp is V6.
pub fn database_contains_v5_ingress_proofs(consensus: &DatabaseEnv) -> eyre::Result<bool> {
    use crate::tables::IrysBlockHeaders;
    use reth_db::cursor::DbCursorRO as _;
    use reth_db_api::tables::RawTable;

    read_without_timeout(consensus, |tx| {
        let mut cursor = tx.cursor_read::<RawTable<IrysBlockHeaders>>()?;
        for row in cursor.walk(None)? {
            let (key, header) = row?;
            let hash = key.key()?;
            match v5_header_scan::has_ingress_proofs(header.raw_value()) {
                Ok(true) => return Ok(true),
                Ok(false) => {}
                Err(reason) => return Err(reject_stored_row("IrysBlockHeaders", hash, reason)),
            }
        }
        Ok(false)
    })
}

/// Clears pre-V7 data cache rows, ingress cache rows, and the ingress sweep
/// cursor, then stamps the cache with `DatabaseVersion::CURRENT` in one
/// transaction.
fn clear_pre_v7_cache_and_stamp_current<TX>(tx: &TX) -> eyre::Result<()>
where
    TX: reth_db::transaction::DbTx + reth_db::transaction::DbTxMut,
{
    v4_to_v5::clear_data_cache_tables(tx)?;
    v5_to_v6::clear_ingress_cache_tables(tx)?;
    // The cursor names rows this clear removes.
    tx.delete::<crate::tables::CacheMetadata>(
        crate::metadata::MetadataKey::IngressProofSweepCursor,
        None,
    )?;
    crate::set_cache_database_schema_version(tx, DatabaseVersion::CURRENT)?;
    Ok(())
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

    match env.view(read_version) {
        Ok(Ok(raw)) => Ok(StoreStamp::Present(raw)),
        Ok(Err(err)) | Err(err) if is_missing_named_table(&err) => {
            if is_consensus_db_empty(env)? {
                Ok(StoreStamp::Unstamped)
            } else {
                Err(err.into())
            }
        }
        Ok(Err(err)) | Err(err) => Err(err.into()),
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

fn is_wanna_recovery(err: &DatabaseError) -> bool {
    database_error_code(err) == Some(crate::reth_db::mdbx::Error::WannaRecovery.to_err_code())
}

/// Missing DBI. `database_schema_version` returns this when `Metadata` was never
/// created. A missing key inside an existing table is `Ok(None)`, not this error.
fn is_missing_named_table(err: &DatabaseError) -> bool {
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
    // A V7 cache is checked before the consensus stamp moves. The same check
    // runs again in the cache stamp transaction.
    if stored_cache_version == Some(u32::from(DatabaseVersion::V7)) {
        read_without_timeout(cache, validate_v7_cache_rows)?;
    }
    let Some(consensus) = consensus else {
        return Ok(());
    };
    // The cache split starts at V4. A later cache stamp means those rows are not
    // in the consensus env. Copying them would mix two layouts, and skipping the
    // copy would drop the old rows. Refuse before the first stamp write.
    if let Some(cache_version) = stored_cache_version
        && cache_keeps_current_rows(Some(cache_version))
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
    Ok(())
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
) -> eyre::Result<()> {
    check_existing_store_pair(consensus_path, cache_path, consensus_args, cache_args, true)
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
}

fn check_existing_store_pair(
    consensus_path: &std::path::Path,
    cache_path: &std::path::Path,
    consensus_args: DatabaseArguments,
    cache_args: DatabaseArguments,
    recover: bool,
) -> eyre::Result<()> {
    let consensus = classify_existing_store(consensus_path, consensus_args.clone())?;
    // An opened consensus store is refused before the cache path is classified.
    // A cache path that is not a database must not hide a consensus row error,
    // and a recovery write must not run before that refusal.
    if let ExistingStore::Opened(env) = &consensus {
        refuse_unbootable_consensus(env)?;
    }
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
        return Ok(());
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

/// A V7 cache scan whose read transaction has no duration limit.
pub fn scan_v7_cache_rows(cache: &DatabaseEnv) -> eyre::Result<()> {
    read_without_timeout(cache, validate_v7_cache_rows)
}

/// Read-only consensus refusals. A read-only open uses this before it looks
/// for the cache directory. Startup uses it before any stamp write.
///
/// A V7 store is checked here as well. The V7 to V8 step checks again, after
/// any earlier migration in the same process has written its rows.
pub fn refuse_unbootable_consensus(consensus: &DatabaseEnv) -> eyre::Result<()> {
    // A missing `Metadata` table is an interrupted init. Accept it only when
    // every named table is empty, and do that before any row scan. Those scans
    // open tables this store never created. A row without the stamp is refused.
    let stored = match read_store_stamp(consensus, crate::database_schema_version)? {
        StoreStamp::Unstamped => return Ok(()),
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
    // Version 1 data-tree proofs cannot be recovered or verified from the
    // version 2 commitment. Refuse before stamping or clearing either database.
    if stored.is_none_or(|version| version < DatabaseVersion::V5)
        && database_contains_data_transactions(consensus)?
    {
        return Err(DatabaseMigrationError::DataTransactionsBeforeDataTreeV2.into());
    }
    // V5 and V6 header bytes are not rewritten. A later stamp would make a
    // reader use the current decoder on them.
    if matches!(stored, Some(DatabaseVersion::V5 | DatabaseVersion::V6))
        && database_contains_data_transactions(consensus)?
    {
        return Err(DatabaseMigrationError::DataTransactionsBeforeCurrentHeader.into());
    }
    // Legacy stamps share the header layout, including V2. Proofs use the V1
    // Compact shape. The scan stops before V6: that stamp was written only
    // after this scan. Validators never enforced the producer rule that only
    // Publish ledgers carry proofs, so the scan reads every ledger.
    if stored.is_none_or(|version| version < DatabaseVersion::V6)
        && database_contains_v5_ingress_proofs(consensus)?
    {
        return Err(DatabaseMigrationError::BlockHeadersWithIngressProofV1.into());
    }
    // Header and commitment bytes are kept. Check them before any stamp write,
    // including a V6 store whose proof scan already ran when it was stamped.
    // V7 data rows are checked only after the data-transaction and proof gates.
    match stored {
        Some(DatabaseVersion::CURRENT) => validate_v8_consensus_rows(consensus)?,
        Some(DatabaseVersion::V7) => validate_v7_consensus_rows(consensus)?,
        _ => validate_consensus_rows(consensus, false, false)?,
    }
    Ok(())
}

/// A V7 or V8 cache already stores the layout later stamps keep.
fn cache_keeps_current_rows(version: Option<u32>) -> bool {
    version == Some(u32::from(DatabaseVersion::V7))
        || version == Some(u32::from(DatabaseVersion::CURRENT))
}

/// Checks the database schema version on startup.
/// Migrates a compatible V0, V1, V2, V3, V4, V5, V6, or V7 database to the current version.
/// Rejects a database version that is newer than the binary.
/// When both versions already match `DatabaseVersion::CURRENT`, current consensus rows are
/// still validated (and refused if invalid), and no schema stamps are changed.
///
/// An unstamped empty consensus database is new.
/// The function stamps it with `DatabaseVersion::CURRENT`.
/// A non-empty unstamped consensus database is V0.
/// A compatible V0 database runs each migration through V8.
///
/// The V3→V4 migration moves cache tables from the consensus env to the separate cache env.
/// The V4→V5 migration clears the data cache tables in the cache env, because from V5 they
/// are keyed by the `data_commitment`. A V7 or V8 cache already has that layout, so the
/// older cache steps do not copy, clear, or restamp it. Consensus still before the cache
/// split cannot be paired with that cache: the old rows live in the consensus env, and
/// neither a copy nor a skip keeps both layouts. That pair is refused before any write.
/// A missing cache version stamp after consensus is at CURRENT is acceptable:
/// the operator may have intentionally deleted the cache database.
/// A pre-V5 database with any confirmed data transaction is rejected before either environment
/// is changed because its version 1 data cannot be verified against version 2 commitments.
/// A V5 or V6 database with any data transaction is rejected for the same reason the stamp
/// must not move: migration does not rewrite those header bytes, and a V7 stamp would make a
/// reader use the current decoder on them. A V6 database with no data transaction is stamped
/// V7 without rewriting header bytes. The V7 to V8 step checks those rows and then
/// changes only the schema stamp. A new storage tag in a V7 row is refused, and
/// the stamp stays at V7. A cache below V7 is cleared, including its sweep cursor,
/// in the same transaction as the V8 cache stamp. A V7 cache keeps its rows and
/// its sweep cursor. Every stamp below V6, including an unstamped store and V2, is scanned for a
/// non-empty proof list before any stamp write. V0 and V1 are scanned before the V1→V2
/// migration decodes block headers. Those stamps share the header layout.
/// Every ledger is scanned because validators never
/// enforced the producer rule that only Publish ledgers carry proofs.
pub fn ensure_db_version_compatible(
    consensus: &DatabaseEnv,
    cache: &DatabaseEnv,
) -> eyre::Result<()> {
    use crate::db::IrysDatabaseExt as _;
    use reth_db::Database as _;

    // Consensus refusals run before the cache-newer check. A newer cache stamp
    // must not hide a store this binary cannot read, and nothing is written yet.
    let raw_consensus = consensus.view(crate::database_schema_version)??;

    let stored_consensus_version = match raw_consensus {
        Some(raw) => Some(DatabaseVersion::from_u32(raw).ok_or_else(|| {
            eyre::eyre!(
                "Consensus database schema version {} is newer than this binary supports \
                 (version {}). Use the newer binary or restore from backup.",
                raw,
                DatabaseVersion::CURRENT
            )
        })?),
        None => None,
    };

    // Same refusals as a read-only open. Nothing is written yet.
    refuse_unbootable_consensus(consensus)?;
    // Still before any stamp write, so a partial migration cannot follow a
    // cache this binary does not understand.
    refuse_existing_cache(cache, Some(consensus))?;
    let stored_cache_version = cache.view(crate::cache_database_schema_version)??;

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
                consensus.update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::V7)?;
                    Ok(())
                })?;
                version = DatabaseVersion::V7;
            }
            DatabaseVersion::V7 => {
                debug!("Checking stored rows before the V8 stamp");
                validate_v7_consensus_rows(consensus)?;
                consensus.update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::V8)?;
                    Ok(())
                })?;
                // SafeNoSync commits do not fsync. The cache step reads this stamp.
                crate::db::sync_mdbx_env(consensus)?;
                version = DatabaseVersion::V8;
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
            cache.update_eyre(clear_pre_v7_cache_and_stamp_current)?;
            crate::db::sync_mdbx_env(cache)?;
        }
        Some(raw) => match DatabaseVersion::from_u32(raw) {
            Some(DatabaseVersion::CURRENT) => {}
            Some(
                DatabaseVersion::V0
                | DatabaseVersion::V1
                | DatabaseVersion::V2
                | DatabaseVersion::V3
                | DatabaseVersion::V4
                | DatabaseVersion::V5
                | DatabaseVersion::V6,
            ) => {
                // Consensus has already reached CURRENT. A cache below V7 still
                // has rows this stamp cannot keep: old keys, old ingress rows,
                // or both. The sweep cursor names rows this clear removes.
                debug!(
                    "Cache DB at V{raw}, clearing data and ingress tables and stamping V{}",
                    u32::from(DatabaseVersion::CURRENT)
                );
                cache.update_eyre(clear_pre_v7_cache_and_stamp_current)?;
                crate::db::sync_mdbx_env(cache)?;
            }
            Some(DatabaseVersion::V7) => {
                debug!("Cache DB at V7, clearing IngressProofs and stamping V8");
                cache.update_eyre(|tx| {
                    validate_v7_cache_rows(tx)?;
                    // A V7 cache may contain pre-#1949 ingress proofs signed under the old
                    // RLP preimage. Clear IngressProofs and its sweep cursor while keeping
                    // the data cache tables intact.
                    tx.clear::<crate::tables::IngressProofs>()?;
                    tx.delete::<crate::tables::CacheMetadata>(
                        crate::metadata::MetadataKey::IngressProofSweepCursor,
                        None,
                    )?;
                    crate::set_cache_database_schema_version(tx, DatabaseVersion::V8)?;
                    Ok(())
                })?;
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
            && super::cache_keeps_current_rows(Some(cache_version))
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
    /// A V7 or V8 cache is already on the kept layout. Only the consensus stamp moves.
    pub(super) fn migrate(consensus: &DatabaseEnv, cache: &DatabaseEnv) -> eyre::Result<()> {
        use reth_db::Database as _;

        let cache_version = cache.view(crate::cache_database_schema_version)??;
        if super::cache_keeps_current_rows(cache_version) {
            consensus.update_eyre(|tx| {
                crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
                Ok(())
            })?;
            debug!("V4 → V5 consensus stamp only; the cache already keeps its rows");
            return Ok(());
        }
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

    pub(super) fn clear_ingress_cache_tables<TX: DbTxMut>(tx: &TX) -> Result<(), DatabaseError> {
        tx.clear::<CachedIngressChunkRoots>()?;
        tx.clear::<IngressProofs>()?;
        match tx.clear::<legacy_cache_tables::CachedIngressLeaves>() {
            Ok(()) => {}
            Err(DatabaseError::Open(info)) if info == MdbxError::NotFound.into() => {}
            Err(error) => return Err(error),
        }
        Ok(())
    }

    /// A V6 cache stamp certifies that data rows are V5-compatible and ingress
    /// rows are V6-compatible. For a pre-V5 entry cache, both clears and the
    /// cache stamp share one transaction so a crash cannot expose old data rows
    /// under V6. The consensus stamp commits only after that transaction.
    /// The live cache stamp decides the step. A V7 or V8 cache is not cleared
    /// and is not given an older stamp.
    pub(super) fn migrate(
        consensus: &DatabaseEnv,
        cache: &DatabaseEnv,
        entry_cache_version: Option<u32>,
    ) -> eyre::Result<()> {
        use reth_db::Database as _;

        let live_cache_version = cache.view(crate::cache_database_schema_version)??;
        if super::cache_keeps_current_rows(live_cache_version) {
            consensus.update_eyre(|tx| {
                crate::set_database_schema_version(tx, DatabaseVersion::V6)?;
                Ok(())
            })?;
            debug!("V5 → V6 consensus stamp only; the cache already keeps its rows");
            return Ok(());
        }
        let cache_version = live_cache_version.or(entry_cache_version);
        cache.update_eyre(|tx| {
            if cache_version.is_none_or(|version| version < DatabaseVersion::V5 as u32) {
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
    use crate::db::IrysDatabaseExt as _;
    use crate::tables::{CacheTables, ConsensusTables, IrysBlockHeaders, IrysDataTxHeaders};
    use crate::{IrysDatabaseArgs as _, open_or_create_db};
    use alloy_primitives::B256;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{
        BoundedFee, Compact, DataCommitment, H256, H256List, IrysAddress, IrysBlockHeader,
        IrysSignature, IrysTokenPrice, PoaData, SystemTransactionLedger, U256, UnixTimestampMs,
        VDFLimiterInfo,
    };
    use reth_db::mdbx::DatabaseArguments;
    use reth_db_api::transaction::{DbTx as _, DbTxMut};
    use reth_db_api::{Database as _, DatabaseError};

    use irys_types::DatabaseVersion;
    use std::collections::BTreeMap;

    use super::DatabaseEnv;

    fn put_legacy_block(tx: &impl DbTxMut, header: &IrysBlockHeader) -> Result<(), DatabaseError> {
        use reth_db_api::tables::{RawKey, RawTable, RawValue};
        let mut bytes = Vec::new();
        Compact::to_compact(header, &mut bytes);
        tx.put::<RawTable<IrysBlockHeaders>>(
            RawKey::new(header.block_hash),
            RawValue::from_vec(bytes),
        )
    }

    fn put_legacy_commitment(
        tx: &impl DbTxMut,
        commitment: &irys_types::CommitmentTransaction,
    ) -> Result<(), DatabaseError> {
        use crate::tables::IrysCommitments;
        use reth_db_api::tables::{RawKey, RawTable, RawValue};
        let mut bytes = Vec::new();
        Compact::to_compact(commitment, &mut bytes);
        tx.put::<RawTable<IrysCommitments>>(RawKey::new(commitment.id()), RawValue::from_vec(bytes))
    }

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

    fn v5_header_bytes_with_proofs(
        block_hash: H256,
        ledger: irys_types::DataLedger,
        proof_count: usize,
    ) -> Vec<u8> {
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

    fn insert_v5_header_raw<TX: reth_db_api::transaction::DbTxMut>(
        tx: &TX,
        block_hash: H256,
        ledger: irys_types::DataLedger,
        proof_count: usize,
    ) -> Result<(), DatabaseError> {
        use reth_db_api::tables::{RawKey, RawTable, RawValue};

        tx.put::<RawTable<IrysBlockHeaders>>(
            RawKey::new(block_hash),
            RawValue::from_vec(v5_header_bytes_with_proofs(block_hash, ledger, proof_count)),
        )
    }

    #[test]
    fn legacy_header_truncation_fails_the_scan_and_the_row_check() {
        use crate::tables::{CompactIrysBlockHeader, CompactRowCheck as _};

        let empty =
            v5_header_bytes_with_proofs(H256::repeat_byte(1), irys_types::DataLedger::Publish, 0);
        assert!(empty.len() > 2, "legacy header {}", empty.len());
        for len in 0..empty.len() {
            assert!(
                super::v5_header_scan::has_ingress_proofs(&empty[..len]).is_err(),
                "scan accepted a {len}-byte header"
            );
            assert!(
                CompactIrysBlockHeader::check_compact_row(&empty[..len]).is_err(),
                "row check accepted a {len}-byte header"
            );
        }
        assert!(
            !super::v5_header_scan::has_ingress_proofs(&empty).expect("empty proofs"),
            "an empty proof list is absent"
        );
        CompactIrysBlockHeader::check_compact_row(&empty).expect("full legacy header");

        let proofs =
            v5_header_bytes_with_proofs(H256::repeat_byte(2), irys_types::DataLedger::Publish, 1);
        assert!(
            super::v5_header_scan::has_ingress_proofs(&proofs).expect("one proof"),
            "one proof is present"
        );
        for len in 0..proofs.len() {
            assert!(
                super::v5_header_scan::has_ingress_proofs(&proofs[..len]).is_err(),
                "scan accepted a {len}-byte proof header"
            );
            assert!(
                CompactIrysBlockHeader::check_compact_row(&proofs[..len]).is_err(),
                "row check accepted a {len}-byte proof header"
            );
        }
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

    fn legacy_prefix_hash_header_row() -> (H256, Vec<u8>) {
        let header = LegacyPrefixHashHeader {
            id: H256::repeat_byte(9),
            data_tree_root: H256::repeat_byte(3),
            prefix_hash: H256::repeat_byte(4),
            ..Default::default()
        };
        let mut bytes = Vec::new();
        irys_types::compact_with_discriminant(1, &header, &mut bytes);
        (header.id, bytes)
    }

    fn assert_legacy_header_does_not_round_trip(bytes: &[u8]) {
        let mut current = Vec::new();
        irys_types::DataTransactionHeader::default().to_compact(&mut current);
        assert_ne!(
            bytes.len(),
            current.len(),
            "the legacy row must include prefix_hash"
        );
        let round_trip = std::panic::catch_unwind(|| {
            let (decoded, _) = irys_types::DataTransactionHeader::from_compact(bytes, bytes.len());
            let mut out = Vec::new();
            decoded.to_compact(&mut out);
            out
        });
        if let Ok(out) = round_trip {
            assert_ne!(out, bytes, "legacy header bytes must not round-trip");
        }
    }

    fn insert_legacy_header_row<TX: reth_db_api::transaction::DbTxMut>(
        tx: &TX,
        id: H256,
        bytes: Vec<u8>,
    ) -> Result<(), DatabaseError> {
        use reth_db_api::tables::{RawKey, RawTable, RawValue};

        tx.put::<RawTable<IrysDataTxHeaders>>(RawKey::new(id), RawValue::from_vec(bytes))
    }

    fn raw_header_bytes(db: &DatabaseEnv, id: H256) -> eyre::Result<Vec<u8>> {
        use reth_db_api::tables::{RawKey, RawTable};

        let bytes = db.view(|tx| -> Result<Vec<u8>, DatabaseError> {
            Ok(tx
                .get::<RawTable<IrysDataTxHeaders>>(RawKey::new(id))?
                .expect("legacy header row")
                .into_value())
        })??;
        Ok(bytes)
    }

    /// Open a fresh cache DB for use alongside a consensus DB in migration tests.
    #[test]
    fn full_preflight_scan_ignores_a_short_read_timeout() {
        use reth_db::mdbx::MaxReadTransactionDuration;
        use std::time::Duration;

        const TIMEOUT: Duration = Duration::from_millis(200);
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()
                .expect("testing args")
                .with_max_read_transaction_duration(Some(MaxReadTransactionDuration::Set(TIMEOUT))),
        )
        .expect("open");
        db.update(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V7)?;
            Ok::<(), eyre::Report>(())
        })
        .expect("stamp outer")
        .expect("stamp inner");

        let held = db.tx().expect("ordinary read");
        std::thread::sleep(TIMEOUT + Duration::from_millis(800));
        assert!(
            held.commit().is_err(),
            "a short read timeout must abort an ordinary read"
        );

        super::FULL_SCAN_DELAY.with(|cell| cell.set(Some(TIMEOUT + Duration::from_millis(800))));
        super::refuse_unbootable_consensus(&db).expect("the full scan keeps its read");
    }

    fn open_test_cache_db() -> (DatabaseEnv, irys_testing_utils::utils::tempfile::TempDir) {
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            CacheTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        (db, dir)
    }

    // Test ensures v1→v2 migration correctly moves promoted_height to IrysDataTxMetadata
    #[test]
    fn should_migrate_from_v1_to_v2() -> eyre::Result<()> {
        use crate::tables::IrysDataTxMetadata;

        let db_path = TempDirBuilder::new().build();
        let db = open_or_create_db(
            db_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;

        // Set schema version to 1
        let _ = db.update(|tx| -> Result<(), DatabaseError> {
            crate::set_database_schema_version(tx, DatabaseVersion::V1)?;
            Ok(())
        })?;

        let version = db.view(|tx| crate::database_schema_version(tx).unwrap())?;
        assert_eq!(version, Some(DatabaseVersion::V1 as u32));

        // Create test data in OLD format (with promoted_height field)
        let tx_id_1: H256 = H256::random();
        let tx_id_2: H256 = H256::random();
        let tx_id_3: H256 = H256::random();

        {
            let write_tx = db.tx_mut()?;

            // Write using old table type
            let old_header_1 = super::old_structures::DataTransactionHeaderOld::V1(
                super::old_structures::DataTransactionHeaderV1WithPromotedHeight {
                    id: tx_id_1,
                    promoted_height: Some(100),
                    ..Default::default()
                },
            );
            write_tx.put::<super::old_structures::IrysDataTxHeadersOld>(
                tx_id_1,
                super::old_structures::CompactTxHeaderOld(old_header_1),
            )?;

            let old_header_2 = super::old_structures::DataTransactionHeaderOld::V1(
                super::old_structures::DataTransactionHeaderV1WithPromotedHeight {
                    id: tx_id_2,
                    promoted_height: Some(200),
                    ..Default::default()
                },
            );
            write_tx.put::<super::old_structures::IrysDataTxHeadersOld>(
                tx_id_2,
                super::old_structures::CompactTxHeaderOld(old_header_2),
            )?;

            let old_header_3 = super::old_structures::DataTransactionHeaderOld::V1(
                super::old_structures::DataTransactionHeaderV1WithPromotedHeight {
                    id: tx_id_3,
                    promoted_height: None, // No promoted_height for this one
                    ..Default::default()
                },
            );
            write_tx.put::<super::old_structures::IrysDataTxHeadersOld>(
                tx_id_3,
                super::old_structures::CompactTxHeaderOld(old_header_3),
            )?;

            write_tx.commit()?;
        }

        // Run migration
        let _ = db.update(|tx| -> Result<(), DatabaseError> {
            super::v1_to_v2::migrate(tx)?;
            Ok(())
        })?;

        // Verify that a schema version is updated to 2
        let new_version = db.view(|tx| crate::database_schema_version(tx).unwrap())?;
        assert_eq!(new_version.unwrap(), DatabaseVersion::V2 as u32);

        // Headers should now be in the V2 on-disk shape (with bundle_format,
        // no inline promoted_height). Read via IrysDataTxHeadersV2 to verify.
        let header_1 = db
            .view(|tx| tx.get::<super::v2_structures::IrysDataTxHeadersV2>(tx_id_1))??
            .expect("tx_id_1 should be present after V1→V2");
        let super::v2_structures::DataTransactionHeaderV2::V1(h1_inner) = header_1.0;
        assert_eq!(h1_inner.id, tx_id_1);

        let header_2 = db
            .view(|tx| tx.get::<super::v2_structures::IrysDataTxHeadersV2>(tx_id_2))??
            .expect("tx_id_2 should be present after V1→V2");
        let super::v2_structures::DataTransactionHeaderV2::V1(h2_inner) = header_2.0;
        assert_eq!(h2_inner.id, tx_id_2);

        let header_3 = db
            .view(|tx| tx.get::<super::v2_structures::IrysDataTxHeadersV2>(tx_id_3))??
            .expect("tx_id_3 should be present after V1→V2");
        let super::v2_structures::DataTransactionHeaderV2::V1(h3_inner) = header_3.0;
        assert_eq!(h3_inner.id, tx_id_3);

        // Verify metadata table has the correct entries
        let metadata_1_check = db.view(|tx| tx.get::<IrysDataTxMetadata>(tx_id_1))??;
        assert!(metadata_1_check.is_some());
        let metadata_1_inner = metadata_1_check.unwrap().0;
        assert_eq!(metadata_1_inner.promoted_height, Some(100));
        // Verify included_height is None after migration
        assert_eq!(metadata_1_inner.included_height, None);

        let metadata_2_check = db.view(|tx| tx.get::<IrysDataTxMetadata>(tx_id_2))??;
        assert!(metadata_2_check.is_some());
        let metadata_2_inner = metadata_2_check.unwrap().0;
        assert_eq!(metadata_2_inner.promoted_height, Some(200));
        // Verify included_height is None after migration
        assert_eq!(metadata_2_inner.included_height, None);

        // tx_id_3 should NOT have a metadata entry (promoted_height was None)
        let metadata_3_check = db.view(|tx| tx.get::<IrysDataTxMetadata>(tx_id_3))??;
        assert!(metadata_3_check.is_none());

        Ok(())
    }

    // Test ensures v1→v2 migration Step 2 correctly fills included_height from block headers
    #[test]
    fn should_migrate_v1_to_v2_with_block_header_metadata_filling() -> eyre::Result<()> {
        use crate::tables::{IrysCommitmentTxMetadata, IrysDataTxMetadata};
        use irys_types::{
            DataLedger, DataTransactionLedger, H256List, IrysBlockHeaderV1, SystemLedger,
            SystemTransactionLedger,
        };

        let db_path = TempDirBuilder::new().build();
        let db = open_or_create_db(
            db_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;

        // Set schema version to 1
        let _ = db.update(|tx| -> Result<(), DatabaseError> {
            crate::set_database_schema_version(tx, DatabaseVersion::V1)?;
            Ok(())
        })?;

        let version = db.view(|tx| crate::database_schema_version(tx).unwrap())?;
        assert_eq!(version, Some(DatabaseVersion::V1 as u32));

        // Create test data: transaction IDs
        let submit_tx_id: H256 = H256::random();
        let publish_tx_id: H256 = H256::random();
        let commitment_tx_id: H256 = H256::random();

        // Create old-format headers with promoted_height for data transactions
        {
            let write_tx = db.tx_mut()?;

            // Insert old format headers (with promoted_height field)
            let old_header_submit = super::old_structures::DataTransactionHeaderOld::V1(
                super::old_structures::DataTransactionHeaderV1WithPromotedHeight {
                    id: submit_tx_id,
                    promoted_height: None, // Submit tx has no promoted_height initially
                    ..Default::default()
                },
            );
            write_tx.put::<super::old_structures::IrysDataTxHeadersOld>(
                submit_tx_id,
                super::old_structures::CompactTxHeaderOld(old_header_submit),
            )?;

            let old_header_publish = super::old_structures::DataTransactionHeaderOld::V1(
                super::old_structures::DataTransactionHeaderV1WithPromotedHeight {
                    id: publish_tx_id,
                    promoted_height: Some(150), // Publish tx has promoted_height set
                    ..Default::default()
                },
            );
            write_tx.put::<super::old_structures::IrysDataTxHeadersOld>(
                publish_tx_id,
                super::old_structures::CompactTxHeaderOld(old_header_publish),
            )?;

            write_tx.commit()?;
        }

        // Create block headers that include these transaction IDs in their ledgers
        {
            let write_tx = db.tx_mut()?;

            // Block at height 100 with Submit ledger containing submit_tx_id
            let block_hash_100 = H256::random();
            let header_100 = IrysBlockHeader::V1(IrysBlockHeaderV1 {
                block_hash: block_hash_100,
                height: 100,
                data_ledgers: vec![DataTransactionLedger {
                    ledger_id: DataLedger::Submit as u32,
                    tx_ids: H256List(vec![submit_tx_id]),
                    ..Default::default()
                }],
                ..Default::default()
            });
            put_legacy_block(&write_tx, &header_100)?;

            // Block at height 200 with Publish ledger containing publish_tx_id
            let block_hash_200 = H256::random();
            let header_200 = IrysBlockHeader::V1(IrysBlockHeaderV1 {
                block_hash: block_hash_200,
                height: 200,
                data_ledgers: vec![DataTransactionLedger {
                    ledger_id: DataLedger::Publish as u32,
                    tx_ids: H256List(vec![publish_tx_id]),
                    ..Default::default()
                }],
                ..Default::default()
            });
            put_legacy_block(&write_tx, &header_200)?;

            // Block at height 300 with Commitment ledger containing commitment_tx_id
            let block_hash_300 = H256::random();
            let header_300 = IrysBlockHeader::V1(IrysBlockHeaderV1 {
                block_hash: block_hash_300,
                height: 300,
                system_ledgers: vec![SystemTransactionLedger {
                    ledger_id: SystemLedger::Commitment as u32,
                    tx_ids: H256List(vec![commitment_tx_id]),
                }],
                ..Default::default()
            });
            put_legacy_block(&write_tx, &header_300)?;

            write_tx.commit()?;
        }

        // Run migration from v1 to v2
        let _ = db.update(|tx| -> Result<(), DatabaseError> {
            super::v1_to_v2::migrate(tx)?;
            Ok(())
        })?;

        // Verify schema version is updated to 2
        let new_version = db.view(|tx| crate::database_schema_version(tx).unwrap())?;
        assert_eq!(new_version.unwrap(), DatabaseVersion::V2 as u32);

        // Verify IrysDataTxMetadata was created/updated correctly

        // submit_tx_id: should have included_height=100 from Submit ledger
        let submit_metadata = db
            .view(|tx| tx.get::<IrysDataTxMetadata>(submit_tx_id))??
            .expect("submit_tx should have metadata");
        assert_eq!(
            submit_metadata.0.included_height,
            Some(100),
            "submit_tx should have included_height=100 from Submit ledger"
        );
        assert_eq!(
            submit_metadata.0.promoted_height, None,
            "submit_tx should not have promoted_height"
        );

        // publish_tx_id: should have included_height=200 from Publish ledger AND promoted_height=150 from old header
        let publish_metadata = db
            .view(|tx| tx.get::<IrysDataTxMetadata>(publish_tx_id))??
            .expect("publish_tx should have metadata");
        assert_eq!(
            publish_metadata.0.included_height,
            Some(200),
            "publish_tx should have included_height=200 from Publish ledger"
        );
        // Note: Migration preserves old promoted_height and also sets it from Publish ledger
        // Min semantics apply: min(150 from old format, 200 from Publish) = 150
        assert_eq!(
            publish_metadata.0.promoted_height,
            Some(150),
            "publish_tx should have promoted_height=150 (min of old value and Publish block)"
        );

        // commitment_tx_id: should have included_height=300 from Commitment ledger
        let commitment_metadata = db
            .view(|tx| tx.get::<IrysCommitmentTxMetadata>(commitment_tx_id))??
            .expect("commitment_tx should have metadata");
        assert_eq!(
            commitment_metadata.0.included_height,
            Some(300),
            "commitment_tx should have included_height=300 from Commitment ledger"
        );

        Ok(())
    }

    // Test ensures v2→v3 migration renames bundle_format -> metadata_format
    // on existing V2 records, leaving IrysDataTxMetadata untouched.
    #[test]
    fn should_migrate_from_v2_to_v3() -> eyre::Result<()> {
        use crate::tables::IrysDataTxMetadata;
        use irys_types::DataTransactionMetadata;

        let db_path = TempDirBuilder::new().build();
        let db = open_or_create_db(
            db_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;

        // Stamp V2 to simulate a database that has already run V1→V2.
        let _ = db.update(|tx| -> Result<(), DatabaseError> {
            crate::set_database_schema_version(tx, DatabaseVersion::V2)?;
            Ok(())
        })?;

        let tx_id_none: H256 = H256::random();
        let tx_id_zero: H256 = H256::random();
        let tx_id_one: H256 = H256::random();

        // Pre-populate IrysDataTxMetadata rows so we can prove V2→V3 leaves
        // them byte-for-byte intact (the migration must only rewrite the
        // header table, never the metadata table).
        let metadata_none = DataTransactionMetadata {
            included_height: Some(10),
            promoted_height: None,
        };
        let metadata_zero = DataTransactionMetadata {
            included_height: Some(20),
            promoted_height: Some(25),
        };
        // tx_id_one intentionally has no metadata row, to verify V2→V3 doesn't
        // create one for headers that don't have one.

        // Write three V2-shape records with different bundle_format values.
        {
            let write_tx = db.tx_mut()?;
            for (tx_id, bundle_format) in [
                (tx_id_none, None),
                (tx_id_zero, Some(0_u64)),
                (tx_id_one, Some(1_u64)),
            ] {
                let header = super::v2_structures::DataTransactionHeaderV2::V1(
                    super::v2_structures::DataTransactionHeaderV1WithBundleFormat {
                        id: tx_id,
                        bundle_format,
                        ..Default::default()
                    },
                );
                write_tx.put::<super::v2_structures::IrysDataTxHeadersV2>(
                    tx_id,
                    super::v2_structures::CompactTxHeaderV2(header),
                )?;
            }
            write_tx.put::<IrysDataTxMetadata>(tx_id_none, metadata_none.into())?;
            write_tx.put::<IrysDataTxMetadata>(tx_id_zero, metadata_zero.into())?;
            write_tx.commit()?;
        }

        // Run V2→V3.
        let _ = db.update(|tx| -> eyre::Result<()> {
            super::v2_to_v3::migrate(tx)?;
            Ok(())
        })?;

        // Schema is now V3.
        let new_version = db.view(|tx| crate::database_schema_version(tx).unwrap())?;
        assert_eq!(new_version.unwrap(), DatabaseVersion::V3 as u32);

        // Records should now decode via the current IrysDataTxHeaders, with
        // bundle_format converted to metadata_format.
        let h_none = db
            .view(|tx| {
                tx.get::<IrysDataTxHeaders>(tx_id_none)?
                    .map(|row| row.into_value(tx_id_none))
                    .transpose()
            })??
            .expect("tx_id_none should exist");
        assert_eq!(h_none.metadata_format, 0); // None => 0
        let h_zero = db
            .view(|tx| {
                tx.get::<IrysDataTxHeaders>(tx_id_zero)?
                    .map(|row| row.into_value(tx_id_zero))
                    .transpose()
            })??
            .expect("tx_id_zero should exist");
        assert_eq!(h_zero.metadata_format, 0);
        let h_one = db
            .view(|tx| {
                tx.get::<IrysDataTxHeaders>(tx_id_one)?
                    .map(|row| row.into_value(tx_id_one))
                    .transpose()
            })??
            .expect("tx_id_one should exist");
        assert_eq!(h_one.metadata_format, 1);

        // IrysDataTxMetadata rows must be untouched by V2→V3.
        let metadata_none_after = db
            .view(|tx| tx.get::<IrysDataTxMetadata>(tx_id_none))??
            .expect("tx_id_none metadata should still exist");
        assert_eq!(metadata_none_after.0, metadata_none);
        let metadata_zero_after = db
            .view(|tx| tx.get::<IrysDataTxMetadata>(tx_id_zero))??
            .expect("tx_id_zero metadata should still exist");
        assert_eq!(metadata_zero_after.0, metadata_zero);
        let metadata_one_after = db.view(|tx| tx.get::<IrysDataTxMetadata>(tx_id_one))??;
        assert!(
            metadata_one_after.is_none(),
            "V2→V3 must not invent a metadata row where none existed"
        );

        Ok(())
    }

    // V2 records whose bundle_format does not fit in u8 must fail the migration
    // rather than be silently truncated.
    #[test]
    fn v2_to_v3_rejects_bundle_format_overflow() -> eyre::Result<()> {
        let db_path = TempDirBuilder::new().build();
        let db = open_or_create_db(
            db_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;

        let _ = db.update(|tx| -> Result<(), DatabaseError> {
            crate::set_database_schema_version(tx, DatabaseVersion::V2)?;
            Ok(())
        })?;

        let tx_id: H256 = H256::random();
        {
            let write_tx = db.tx_mut()?;
            let header = super::v2_structures::DataTransactionHeaderV2::V1(
                super::v2_structures::DataTransactionHeaderV1WithBundleFormat {
                    id: tx_id,
                    bundle_format: Some(u64::from(u8::MAX) + 1),
                    ..Default::default()
                },
            );
            write_tx.put::<super::v2_structures::IrysDataTxHeadersV2>(
                tx_id,
                super::v2_structures::CompactTxHeaderV2(header),
            )?;
            write_tx.commit()?;
        }

        let result = db.update(|tx| -> eyre::Result<()> {
            super::v2_to_v3::migrate(tx)?;
            Ok(())
        })?;
        assert!(
            result.is_err(),
            "v2_to_v3 must reject bundle_format that overflows u8"
        );

        Ok(())
    }

    #[test]
    fn v4_to_v5_clears_only_the_data_cache_tables() -> eyre::Result<()> {
        use crate::db_cache::{
            CachedChunk, CachedChunkIndexEntry, CachedDataRoot, CachedIngressChunkRoot,
            CachedIngressChunkRootKey,
        };
        use crate::tables::{
            CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
            CompactCachedIngressProof, IngressProofs, IrysBlockIndexItems, IrysCommitments,
            MigratedBlockHashes,
        };
        use irys_types::ingress::CachedIngressProof;
        use irys_types::{
            BlockIndexItem, CommitmentTransaction, ConsensusConfig, DataCommitment, DataLedger,
            IrysAddress, LedgerIndexItem, TxChunkOffset,
        };

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();

        let config = ConsensusConfig::testing();
        let commitment_tx = CommitmentTransaction::new_stake(&config, H256::from([3_u8; 32]));
        let block_index_item = BlockIndexItem {
            block_hash: H256::from([4_u8; 32]),
            num_ledgers: 1,
            ledgers: vec![LedgerIndexItem {
                total_chunks: 0,
                tx_root: H256::zero(),
                ledger: DataLedger::Publish,
            }],
        };
        let cache_key = DataCommitment(H256::from([5_u8; 32]));
        let chunk_key = irys_types::ChunkKey(H256::from([6_u8; 32]));
        let address = IrysAddress::from_slice(&[7_u8; 20]);

        {
            let write_tx = consensus.tx_mut()?;
            crate::set_database_schema_version(&write_tx, DatabaseVersion::V4)?;
            put_legacy_commitment(&write_tx, &commitment_tx)?;
            crate::insert_block_index_item(&write_tx, 0, &block_index_item)?;
            write_tx.commit()?;
        }
        {
            let write_tx = cache.tx_mut()?;
            crate::set_cache_database_schema_version(&write_tx, DatabaseVersion::V4)?;
            write_tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?;
            write_tx.put::<CachedChunksIndex>(cache_key, CachedChunkIndexEntry::default())?;
            write_tx.put::<CachedChunks>(chunk_key, CachedChunk::default())?;
            write_tx.put::<CachedIngressChunkRoots>(
                CachedIngressChunkRootKey {
                    data_commitment: cache_key,
                    address,
                },
                CachedIngressChunkRoot {
                    tx_offset: TxChunkOffset(0),
                    signer_chunk_root: H256::from([8_u8; 32]),
                },
            )?;
            write_tx.put::<IngressProofs>(
                cache_key.0,
                CompactCachedIngressProof(CachedIngressProof {
                    address,
                    ..Default::default()
                }),
            )?;
            write_tx.commit()?;
        }

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        let cache_tx = cache.tx()?;
        assert_eq!(cache_tx.entries::<CachedDataRoots>()?, 0);
        assert_eq!(cache_tx.entries::<CachedChunksIndex>()?, 0);
        assert_eq!(cache_tx.entries::<CachedChunks>()?, 0);
        assert_eq!(cache_tx.entries::<CachedIngressChunkRoots>()?, 0);
        assert_eq!(cache_tx.entries::<IngressProofs>()?, 0);

        let read_tx = consensus.tx()?;
        assert_eq!(
            read_tx
                .get::<IrysCommitments>(commitment_tx.id())?
                .map(|stored| stored.into_value(commitment_tx.id()))
                .transpose()?,
            Some(commitment_tx)
        );
        assert_eq!(
            read_tx.get::<MigratedBlockHashes>(0)?,
            Some(block_index_item.block_hash)
        );
        assert_eq!(
            read_tx
                .get::<IrysBlockIndexItems>(0)?
                .map(|stored| stored.0),
            Some(block_index_item.ledgers[0].clone())
        );
        Ok(())
    }

    #[test]
    fn v5_to_v6_preserves_data_cache_and_clears_ingress_rows() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;
        use crate::db_cache::{
            CachedChunk, CachedChunkIndexEntry, CachedChunkIndexMetadata, CachedDataRoot,
            CachedIngressChunkRoot, CachedIngressChunkRootKey,
        };
        use crate::tables::{
            CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
            CompactCachedIngressProof, IngressProofs,
        };
        use irys_types::ingress::CachedIngressProof;
        use irys_types::{
            Base64, DataCommitment, DataRoot, IrysAddress, TxChunkOffset, UnixTimestamp,
        };

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();

        let data_commitment = DataCommitment(H256::repeat_byte(1));
        let tx_offset = TxChunkOffset::from(3_u32);
        let chunk_key = irys_types::data_tree::chunk_key(data_commitment, tx_offset);
        let cached_data_root = CachedDataRoot {
            data_size: 35,
            data_root: DataRoot(H256::repeat_byte(2)),
            txid_set: vec![H256::repeat_byte(3)],
            block_set: vec![H256::repeat_byte(4)],
            expiry_height: Some(99),
            cached_at: UnixTimestamp::from_secs(7),
        };
        let cached_index = CachedChunkIndexEntry {
            index: tx_offset,
            meta: CachedChunkIndexMetadata {
                chunk_key,
                chunk_path_hash: H256::repeat_byte(10),
                updated_at: UnixTimestamp::from_secs(8),
            },
        };
        let cached_chunk = CachedChunk {
            data_commitment,
            tx_offset,
            chunk: Some(Base64(vec![5_u8; 35])),
            data_path: Base64(vec![6_u8; 64]),
        };
        let address = IrysAddress::from([7_u8; 20]);

        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V5)?;
            tx.put::<CachedDataRoots>(data_commitment, cached_data_root.clone())?;
            tx.put::<CachedChunksIndex>(data_commitment, cached_index.clone())?;
            tx.put::<CachedChunks>(chunk_key, cached_chunk.clone())?;
            tx.put::<CachedIngressChunkRoots>(
                CachedIngressChunkRootKey {
                    data_commitment,
                    address,
                },
                CachedIngressChunkRoot {
                    tx_offset,
                    signer_chunk_root: H256::repeat_byte(8),
                },
            )?;
            tx.put::<IngressProofs>(
                H256::repeat_byte(9),
                CompactCachedIngressProof(CachedIngressProof {
                    address,
                    ..Default::default()
                }),
            )?;
            Ok(())
        })?;

        super::v5_to_v6::migrate(&consensus, &cache, Some(DatabaseVersion::V5 as u32))?;
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(DatabaseVersion::V6 as u32)
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(DatabaseVersion::V6 as u32)
        );
        {
            let tx = cache.tx()?;
            assert_eq!(
                tx.get::<CachedDataRoots>(data_commitment)?,
                Some(cached_data_root)
            );
            assert_eq!(
                tx.get::<CachedChunksIndex>(data_commitment)?,
                Some(cached_index)
            );
            assert_eq!(tx.get::<CachedChunks>(chunk_key)?, Some(cached_chunk));
            assert_eq!(tx.entries::<CachedIngressChunkRoots>()?, 0);
            assert_eq!(tx.entries::<IngressProofs>()?, 0);
        }

        let assert_v7_cache_cleared = || -> eyre::Result<()> {
            assert_eq!(
                crate::database_schema_version(&mut consensus.tx()?)?,
                Some(u32::from(DatabaseVersion::CURRENT))
            );
            assert_eq!(
                crate::cache_database_schema_version(&mut cache.tx()?)?,
                Some(u32::from(DatabaseVersion::CURRENT))
            );
            let tx = cache.tx()?;
            assert_eq!(tx.entries::<CachedDataRoots>()?, 0);
            assert_eq!(tx.entries::<CachedChunksIndex>()?, 0);
            assert_eq!(tx.entries::<CachedChunks>()?, 0);
            assert_eq!(tx.entries::<CachedIngressChunkRoots>()?, 0);
            assert_eq!(tx.entries::<IngressProofs>()?, 0);
            Ok(())
        };

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;
        assert_v7_cache_cleared()?;
        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;
        assert_v7_cache_cleared()?;
        Ok(())
    }

    #[test]
    fn v5_with_v1_publish_proofs_is_rejected_without_changes() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;
        use crate::db_cache::{CachedIngressChunkRoot, CachedIngressChunkRootKey};
        use crate::tables::{CachedIngressChunkRoots, CompactCachedIngressProof, IngressProofs};
        use irys_types::ingress::CachedIngressProof;
        use irys_types::{DataCommitment, IrysAddress, TxChunkOffset};
        use reth_db_api::tables::{RawKey, RawTable};

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let block_hash = H256::repeat_byte(1);
        let data_commitment = DataCommitment(H256::repeat_byte(2));
        let address = IrysAddress::from([3_u8; 20]);

        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
            insert_v5_header_raw(tx, block_hash, irys_types::DataLedger::Publish, 1)?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V5)?;
            tx.put::<CachedIngressChunkRoots>(
                CachedIngressChunkRootKey {
                    data_commitment,
                    address,
                },
                CachedIngressChunkRoot {
                    tx_offset: TxChunkOffset::from(4_u32),
                    signer_chunk_root: H256::repeat_byte(5),
                },
            )?;
            tx.put::<IngressProofs>(
                H256::repeat_byte(6),
                CompactCachedIngressProof(CachedIngressProof {
                    address,
                    ..Default::default()
                }),
            )?;
            Ok(())
        })?;

        let consensus_transaction_id_before = consensus.view(|tx| tx.inner().id())??;
        let cache_transaction_id_before = cache.view(|tx| tx.inner().id())??;
        let header_before = consensus.view_eyre(|tx| {
            Ok(tx
                .get::<RawTable<IrysBlockHeaders>>(RawKey::new(block_hash))?
                .expect("seeded V5 header")
                .into_value())
        })?;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache).unwrap_err();

        assert_eq!(
            error.downcast_ref::<super::DatabaseMigrationError>(),
            Some(&super::DatabaseMigrationError::BlockHeadersWithIngressProofV1)
        );
        assert!(error.to_string().contains("version 1 ingress proofs"));
        assert!(error.to_string().contains("sync from genesis"));
        assert!(error.to_string().contains("empty data directory"));
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(DatabaseVersion::V5 as u32)
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(DatabaseVersion::V5 as u32)
        );
        assert_eq!(
            consensus.view(|tx| tx.inner().id())??,
            consensus_transaction_id_before
        );
        assert_eq!(
            cache.view(|tx| tx.inner().id())??,
            cache_transaction_id_before
        );
        assert_eq!(
            consensus.view_eyre(|tx| {
                Ok(tx
                    .get::<RawTable<IrysBlockHeaders>>(RawKey::new(block_hash))?
                    .expect("V5 header remains")
                    .into_value())
            })?,
            header_before
        );
        let cache_tx = cache.tx()?;
        assert_eq!(cache_tx.entries::<CachedIngressChunkRoots>()?, 1);
        assert_eq!(cache_tx.entries::<IngressProofs>()?, 1);
        Ok(())
    }

    #[test]
    fn offline_tool_refuses_v5_ingress_proofs() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
            insert_v5_header_raw(tx, H256::repeat_byte(1), irys_types::DataLedger::Publish, 1)?;
            Ok(())
        })?;
        let err = crate::tx_path_derive::ensure_offline_consensus_headers(&consensus)
            .expect_err("populated V5 proofs");
        assert!(err.to_string().contains("ingress proofs"), "{err}");

        let empty_path = TempDirBuilder::new().build();
        let empty = open_or_create_db(
            empty_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        empty.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })?;
        crate::tx_path_derive::ensure_offline_consensus_headers(&empty)?;
        Ok(())
    }

    /// V3 and V4 store the same header bytes as V5. A proof list on any ledger
    /// is the V1 shape this binary rejects, even when the data-tx table is empty.
    #[test]
    fn offline_tool_refuses_v3_and_v4_ingress_proofs() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;

        for version in [DatabaseVersion::V3, DatabaseVersion::V4] {
            let consensus_path = TempDirBuilder::new().build();
            let consensus = open_or_create_db(
                consensus_path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing()?,
            )?;
            consensus.update_eyre(|tx| {
                crate::set_database_schema_version(tx, version)?;
                insert_v5_header_raw(
                    tx,
                    H256::repeat_byte(version as u8),
                    irys_types::DataLedger::Publish,
                    1,
                )?;
                Ok(())
            })?;
            let err = crate::tx_path_derive::ensure_offline_consensus_headers(&consensus)
                .expect_err("ingress proofs on the V5 header layout");
            assert!(err.to_string().contains("ingress proofs"), "{err}");

            let (cache, _cache_dir) = open_test_cache_db();
            cache.update_eyre(|tx| {
                crate::set_cache_database_schema_version(tx, version)?;
                Ok(())
            })?;
            let error =
                crate::migration::ensure_db_version_compatible(&consensus, &cache).unwrap_err();
            assert_eq!(
                error.downcast_ref::<super::DatabaseMigrationError>(),
                Some(&super::DatabaseMigrationError::BlockHeadersWithIngressProofV1)
            );
            assert_eq!(
                crate::database_schema_version(&mut consensus.tx()?)?,
                Some(version as u32)
            );
            assert_eq!(
                crate::cache_database_schema_version(&mut cache.tx()?)?,
                Some(version as u32)
            );

            let empty_proofs_path = TempDirBuilder::new().build();
            let empty_proofs = open_or_create_db(
                empty_proofs_path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing()?,
            )?;
            empty_proofs.update_eyre(|tx| {
                crate::set_database_schema_version(tx, version)?;
                insert_v5_header_raw(tx, H256::repeat_byte(9), irys_types::DataLedger::Publish, 0)?;
                Ok(())
            })?;
            crate::tx_path_derive::ensure_offline_consensus_headers(&empty_proofs)
                .expect("a header with no proofs is readable");
        }
        Ok(())
    }

    #[test]
    fn v5_with_v1_submit_proofs_is_rejected_without_changes() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let block_hash = H256::repeat_byte(7);

        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
            insert_v5_header_raw(tx, block_hash, irys_types::DataLedger::Submit, 1)?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })?;

        let consensus_transaction_id_before = consensus.view(|tx| tx.inner().id())??;
        let cache_transaction_id_before = cache.view(|tx| tx.inner().id())??;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache).unwrap_err();

        assert_eq!(
            error.downcast_ref::<super::DatabaseMigrationError>(),
            Some(&super::DatabaseMigrationError::BlockHeadersWithIngressProofV1)
        );
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(DatabaseVersion::V5 as u32)
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(DatabaseVersion::V5 as u32)
        );
        assert_eq!(
            consensus.view(|tx| tx.inner().id())??,
            consensus_transaction_id_before
        );
        assert_eq!(
            cache.view(|tx| tx.inner().id())??,
            cache_transaction_id_before
        );
        Ok(())
    }

    /// A V2 store uses the same block framing. An empty data-tx table must not
    /// hide a Submit ledger that still carries a version 1 ingress proof.
    /// Startup and `--migrate-copy` both call `ensure_db_version_compatible`.
    #[test]
    fn v2_submit_v1_proof_without_data_transactions_keeps_both_stamps() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;
        use crate::tables::IrysDataTxHeaders;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let block_hash = H256::repeat_byte(2);

        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V2)?;
            insert_v5_header_raw(tx, block_hash, irys_types::DataLedger::Submit, 1)?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V2)?;
            Ok(())
        })?;
        assert_eq!(consensus.tx()?.entries::<IrysDataTxHeaders>()?, 0);

        let consensus_transaction_id_before = consensus.view(|tx| tx.inner().id())??;
        let cache_transaction_id_before = cache.view(|tx| tx.inner().id())??;
        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache).unwrap_err();

        assert_eq!(
            error.downcast_ref::<super::DatabaseMigrationError>(),
            Some(&super::DatabaseMigrationError::BlockHeadersWithIngressProofV1)
        );
        assert!(
            error.to_string().contains("version 1 ingress proofs"),
            "{error}"
        );
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(DatabaseVersion::V2 as u32)
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(DatabaseVersion::V2 as u32)
        );
        assert_eq!(
            consensus.view(|tx| tx.inner().id())??,
            consensus_transaction_id_before
        );
        assert_eq!(
            cache.view(|tx| tx.inner().id())??,
            cache_transaction_id_before
        );
        Ok(())
    }

    #[test]
    fn v5_with_headers_but_no_ingress_proofs_migrates() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let block_hash = H256::repeat_byte(7);

        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
            insert_v5_header_raw(tx, block_hash, irys_types::DataLedger::Publish, 0)?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })?;

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert!(
            consensus
                .view_eyre(|tx| Ok(tx.get::<IrysBlockHeaders>(block_hash)?))?
                .is_some()
        );
        Ok(())
    }

    /// Roots, chunks, proofs, and the sweep cursor of a V7 or V8 cache.
    struct KeptCache {
        data_commitment: irys_types::DataCommitment,
        chunk_key: irys_types::ChunkKey,
        ingress_key: crate::db_cache::CachedIngressChunkRootKey,
        proof_id: H256,
        root: Vec<u8>,
        chunk: Vec<u8>,
        index: crate::db_cache::CachedChunkIndexEntry,
        ingress: crate::db_cache::CachedIngressChunkRoot,
        proof: irys_types::ingress::CachedIngressProof,
        cursor: Vec<u8>,
        index_rows: usize,
        ingress_rows: usize,
        proof_rows: usize,
    }

    fn seed_kept_cache(
        cache: &DatabaseEnv,
        cache_version: DatabaseVersion,
    ) -> eyre::Result<KeptCache> {
        use crate::db_cache::{
            CachedChunk, CachedChunkIndexEntry, CachedChunkIndexMetadata, CachedDataRoot,
            CachedIngressChunkRoot, CachedIngressChunkRootKey,
        };
        use crate::metadata::MetadataKey;
        use crate::tables::{
            CacheMetadata, CachedChunks, CachedChunksIndex, CachedDataRoots,
            CachedIngressChunkRoots, CompactCachedIngressProof, IngressProofs,
        };
        use irys_types::ingress::CachedIngressProof;
        use irys_types::{
            Base64, DataCommitment, DataRoot, IrysAddress, TxChunkOffset, UnixTimestamp,
        };
        use reth_db_api::tables::{RawKey, RawTable, RawValue};

        let data_commitment = DataCommitment(H256::repeat_byte(0x61));
        let tx_offset = TxChunkOffset::from(3_u32);
        let chunk_key = irys_types::data_tree::chunk_key(data_commitment, tx_offset);
        let address = IrysAddress::repeat_byte(0x21);
        let ingress_key = CachedIngressChunkRootKey {
            data_commitment,
            address,
        };
        let proof_id = H256::repeat_byte(0x71);
        let cursor = vec![0xC3_u8; 16];
        let root_row = CachedDataRoot {
            data_size: 35,
            data_root: DataRoot(H256::repeat_byte(0x22)),
            txid_set: vec![H256::repeat_byte(0x33)],
            block_set: vec![H256::repeat_byte(0x44)],
            expiry_height: Some(99),
            cached_at: UnixTimestamp::from_secs(7),
        };
        let index = CachedChunkIndexEntry {
            index: tx_offset,
            meta: CachedChunkIndexMetadata {
                chunk_key,
                chunk_path_hash: H256::repeat_byte(0x45),
                updated_at: UnixTimestamp::from_secs(8),
            },
        };
        let ingress = CachedIngressChunkRoot {
            tx_offset,
            signer_chunk_root: H256::repeat_byte(0x46),
        };
        let proof = CompactCachedIngressProof(CachedIngressProof {
            address,
            ..Default::default()
        });
        let chunk = CachedChunk {
            data_commitment,
            tx_offset,
            chunk: Some(Base64(vec![0x47_u8; 32])),
            data_path: Base64(vec![0x48_u8; 32]),
        };

        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, cache_version)?;
            if cache_version == DatabaseVersion::V7 {
                let mut bytes = Vec::new();
                Compact::to_compact(&root_row, &mut bytes);
                assert_eq!(bytes.get(1).copied().unwrap_or(0x80) & 0x80, 0);
                tx.put::<RawTable<CachedDataRoots>>(
                    RawKey::new(data_commitment),
                    RawValue::from_vec(bytes),
                )?;
            } else {
                tx.put::<CachedDataRoots>(data_commitment, root_row)?;
            }
            tx.put::<CachedChunksIndex>(data_commitment, index.clone())?;
            tx.put::<CachedChunks>(chunk_key, chunk)?;
            tx.put::<CachedIngressChunkRoots>(ingress_key, ingress)?;
            tx.put::<IngressProofs>(proof_id, proof.clone())?;
            tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, cursor.clone())?;
            Ok(())
        })?;

        Ok(KeptCache {
            data_commitment,
            chunk_key,
            ingress_key,
            proof_id,
            root: raw_cache_value::<CachedDataRoots>(cache, data_commitment)?,
            chunk: raw_cache_value::<CachedChunks>(cache, chunk_key)?,
            index: cache.view_eyre(|tx| {
                Ok(tx
                    .get::<CachedChunksIndex>(data_commitment)?
                    .expect("index"))
            })?,
            ingress: cache.view_eyre(|tx| {
                Ok(tx
                    .get::<CachedIngressChunkRoots>(ingress_key)?
                    .expect("ingress root"))
            })?,
            proof: cache
                .view_eyre(|tx| Ok(tx.get::<IngressProofs>(proof_id)?.expect("proof").0))?,
            cursor,
            index_rows: cache.tx()?.entries::<CachedChunksIndex>()?,
            ingress_rows: cache.tx()?.entries::<CachedIngressChunkRoots>()?,
            proof_rows: cache.tx()?.entries::<IngressProofs>()?,
        })
    }

    fn raw_cache_value<T>(db: &DatabaseEnv, key: T::Key) -> eyre::Result<Vec<u8>>
    where
        T: reth_db::table::Table<Key: Clone>,
    {
        use reth_db_api::tables::{RawKey, RawTable};

        db.view_eyre(|tx| {
            Ok(tx
                .get::<RawTable<T>>(RawKey::new(key))?
                .expect("cache row")
                .into_value())
        })
    }

    fn assert_kept_cache(
        cache: &DatabaseEnv,
        kept: &KeptCache,
        stamp: DatabaseVersion,
        proofs_cleared: bool,
    ) {
        use crate::metadata::MetadataKey;
        use crate::tables::{
            CacheMetadata, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
            IngressProofs,
        };

        let cache_stamp = crate::cache_database_schema_version(&mut cache.tx().expect("cache tx"))
            .expect("cache stamp");
        assert_eq!(cache_stamp, Some(u32::from(stamp)));
        assert_eq!(
            raw_cache_value::<CachedDataRoots>(cache, kept.data_commitment).expect("root"),
            kept.root
        );
        assert_eq!(
            raw_cache_value::<crate::tables::CachedChunks>(cache, kept.chunk_key).expect("chunk"),
            kept.chunk
        );
        assert_eq!(
            cache
                .view_eyre(|tx| Ok(tx.get::<CachedChunksIndex>(kept.data_commitment)?))
                .expect("index read"),
            Some(kept.index.clone())
        );
        assert_eq!(
            cache
                .view_eyre(|tx| Ok(tx.get::<CachedIngressChunkRoots>(kept.ingress_key)?))
                .expect("ingress read"),
            Some(kept.ingress)
        );
        let expected_proof = if proofs_cleared {
            None
        } else {
            Some(kept.proof.clone())
        };
        assert_eq!(
            cache
                .view_eyre(|tx| Ok(tx.get::<IngressProofs>(kept.proof_id)?.map(|row| row.0)))
                .expect("proof read"),
            expected_proof
        );
        let expected_cursor = if proofs_cleared {
            None
        } else {
            Some(kept.cursor.clone())
        };
        assert_eq!(
            cache
                .view_eyre(|tx| {
                    Ok(tx.get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?)
                })
                .expect("cursor read"),
            expected_cursor
        );
        let tx = cache.tx().expect("cache entries");
        assert_eq!(
            tx.entries::<CachedChunksIndex>().expect("index rows"),
            kept.index_rows
        );
        assert_eq!(
            tx.entries::<CachedIngressChunkRoots>()
                .expect("ingress rows"),
            kept.ingress_rows
        );
        let expected_proof_rows = if proofs_cleared { 0 } else { kept.proof_rows };
        assert_eq!(
            tx.entries::<IngressProofs>().expect("proof rows"),
            expected_proof_rows
        );
    }

    fn open_pair(
        consensus_path: &std::path::Path,
        cache_path: &std::path::Path,
    ) -> eyre::Result<(DatabaseEnv, DatabaseEnv)> {
        let consensus = open_or_create_db(
            consensus_path,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let cache = open_or_create_db(
            cache_path,
            CacheTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        Ok((consensus, cache))
    }

    #[test]
    fn v5_consensus_keeps_v7_and_v8_cache_rows() -> eyre::Result<()> {
        for cache_version in [DatabaseVersion::V7, DatabaseVersion::CURRENT] {
            let consensus_dir = TempDirBuilder::new().build();
            let cache_dir = TempDirBuilder::new().build();
            let block_hash = H256::repeat_byte(0x17);
            let kept = {
                let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
                consensus.update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
                    insert_v5_header_raw(tx, block_hash, irys_types::DataLedger::Publish, 0)?;
                    Ok(())
                })?;
                let kept = seed_kept_cache(&cache, cache_version)?;
                if cache_version == DatabaseVersion::CURRENT {
                    assert_ne!(kept.root.get(1).copied().unwrap_or(0) & 0x80, 0);
                }
                kept
            };

            let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
            super::v5_to_v6::migrate(&consensus, &cache, Some(u32::from(cache_version)))?;
            drop(consensus);
            drop(cache);

            let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
            assert_eq!(
                crate::database_schema_version(&mut consensus.tx()?)?,
                Some(u32::from(DatabaseVersion::V6)),
                "{cache_version:?}"
            );
            assert_kept_cache(&cache, &kept, cache_version, false);
            drop(consensus);
            drop(cache);

            let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
            crate::migration::ensure_db_version_compatible(&consensus, &cache)?;
            drop(consensus);
            drop(cache);

            let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
            assert_eq!(
                crate::database_schema_version(&mut consensus.tx()?)?,
                Some(u32::from(DatabaseVersion::CURRENT)),
                "{cache_version:?}"
            );
            assert_kept_cache(
                &cache,
                &kept,
                DatabaseVersion::CURRENT,
                cache_version == DatabaseVersion::V7,
            );
        }
        Ok(())
    }

    #[test]
    fn v4_consensus_keeps_a_v8_cache() -> eyre::Result<()> {
        let consensus_dir = TempDirBuilder::new().build();
        let cache_dir = TempDirBuilder::new().build();
        let kept = {
            let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
            consensus.update_eyre(|tx| {
                crate::set_database_schema_version(tx, DatabaseVersion::V4)?;
                Ok(())
            })?;
            seed_kept_cache(&cache, DatabaseVersion::CURRENT)?
        };

        let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
        super::v4_to_v5::migrate(&consensus, &cache)?;
        drop(consensus);
        drop(cache);
        let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::V5))
        );
        assert_kept_cache(&cache, &kept, DatabaseVersion::CURRENT, false);
        drop(consensus);
        drop(cache);

        let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
        super::v5_to_v6::migrate(
            &consensus,
            &cache,
            Some(u32::from(DatabaseVersion::CURRENT)),
        )?;
        drop(consensus);
        drop(cache);
        let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::V6))
        );
        assert_kept_cache(&cache, &kept, DatabaseVersion::CURRENT, false);
        drop(consensus);
        drop(cache);

        let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;
        drop(consensus);
        drop(cache);
        let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_kept_cache(&cache, &kept, DatabaseVersion::CURRENT, false);
        Ok(())
    }

    #[test]
    fn v3_consensus_with_v8_cache_is_refused_before_any_write() -> eyre::Result<()> {
        let consensus_dir = TempDirBuilder::new().build();
        let cache_dir = TempDirBuilder::new().build();
        let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
            Ok(())
        })?;
        let kept = seed_kept_cache(&cache, DatabaseVersion::CURRENT)?;
        let consensus_txn = consensus.view(|tx| tx.inner().id())??;
        let cache_txn = cache.view(|tx| tx.inner().id())??;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("a V3 consensus store with a V8 cache must be refused");
        assert!(
            error
                .to_string()
                .contains("cache database schema version 8"),
            "{error}"
        );
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::V3))
        );
        assert_eq!(consensus.view(|tx| tx.inner().id())??, consensus_txn);
        assert_eq!(cache.view(|tx| tx.inner().id())??, cache_txn);
        assert_kept_cache(&cache, &kept, DatabaseVersion::CURRENT, false);
        drop(consensus);
        drop(cache);

        let (consensus, cache) = open_pair(consensus_dir.path(), cache_dir.path())?;
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::V3))
        );
        assert_kept_cache(&cache, &kept, DatabaseVersion::CURRENT, false);
        Ok(())
    }

    fn assert_restart_after_cache_v6_step_finishes_consensus_v6_stamp(
        entry_cache_version: Option<DatabaseVersion>,
    ) -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;
        use crate::db_cache::{
            CachedChunk, CachedChunkIndexEntry, CachedDataRoot, CachedIngressChunkRoot,
            CachedIngressChunkRootKey,
        };
        use crate::tables::{
            CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
            CompactCachedIngressProof, IngressProofs,
        };
        use irys_types::ingress::CachedIngressProof;
        use irys_types::{DataCommitment, IrysAddress, TxChunkOffset};

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let data_commitment = DataCommitment(H256::repeat_byte(1));
        let post_step_data_commitment = DataCommitment(H256::repeat_byte(6));
        let chunk_key = irys_types::ChunkKey(H256::repeat_byte(2));
        let address = IrysAddress::from([3_u8; 20]);

        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            if let Some(version) = entry_cache_version {
                crate::set_cache_database_schema_version(tx, version)?;
            }
            tx.put::<CachedDataRoots>(data_commitment, CachedDataRoot::default())?;
            tx.put::<CachedChunksIndex>(data_commitment, CachedChunkIndexEntry::default())?;
            tx.put::<CachedChunks>(chunk_key, CachedChunk::default())?;
            tx.put::<CachedIngressChunkRoots>(
                CachedIngressChunkRootKey {
                    data_commitment,
                    address,
                },
                CachedIngressChunkRoot {
                    tx_offset: TxChunkOffset::from(0),
                    signer_chunk_root: H256::repeat_byte(4),
                },
            )?;
            tx.put::<IngressProofs>(
                H256::repeat_byte(5),
                CompactCachedIngressProof(CachedIngressProof {
                    address,
                    ..Default::default()
                }),
            )?;
            Ok(())
        })?;

        cache.update_eyre(|tx| {
            if entry_cache_version.is_none_or(|version| version < DatabaseVersion::V5) {
                super::v4_to_v5::clear_data_cache_tables(tx)?;
            }
            super::v5_to_v6::clear_ingress_cache_tables(tx)?;
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V6)?;
            Ok(())
        })?;
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(DatabaseVersion::V5 as u32)
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(DatabaseVersion::V6 as u32)
        );
        cache.update_eyre(|tx| {
            tx.put::<CachedDataRoots>(post_step_data_commitment, CachedDataRoot::default())?;
            Ok(())
        })?;

        // Finishing the V6 consensus stamp must not clear a row written after the
        // cache step. The V7 cache stamp then drops it: the key is the old commitment.
        super::v5_to_v6::migrate(&consensus, &cache, Some(DatabaseVersion::V6 as u32))?;
        assert_eq!(cache.tx()?.entries::<CachedDataRoots>()?, 1);
        assert!(
            cache
                .tx()?
                .get::<CachedDataRoots>(post_step_data_commitment)?
                .is_some()
        );

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        let cache_tx = cache.tx()?;
        assert_eq!(cache_tx.entries::<CachedDataRoots>()?, 0);
        assert_eq!(
            cache_tx.get::<CachedDataRoots>(post_step_data_commitment)?,
            None
        );
        assert_eq!(cache_tx.entries::<CachedChunksIndex>()?, 0);
        assert_eq!(cache_tx.entries::<CachedChunks>()?, 0);
        assert_eq!(cache_tx.entries::<CachedIngressChunkRoots>()?, 0);
        assert_eq!(cache_tx.entries::<IngressProofs>()?, 0);
        Ok(())
    }

    #[test]
    fn restart_after_unstamped_cache_step_finishes_consensus_v6_stamp() -> eyre::Result<()> {
        assert_restart_after_cache_v6_step_finishes_consensus_v6_stamp(None)
    }

    #[test]
    fn restart_after_v4_cache_step_finishes_consensus_v6_stamp() -> eyre::Result<()> {
        assert_restart_after_cache_v6_step_finishes_consensus_v6_stamp(Some(DatabaseVersion::V4))
    }

    #[test]
    fn pre_version_five_database_with_data_is_rejected_before_cache_clear() -> eyre::Result<()> {
        use crate::db_cache::{
            CachedChunk, CachedChunkIndexEntry, CachedDataRoot, CachedIngressChunkRoot,
            CachedIngressChunkRootKey,
        };
        use crate::tables::{
            CachedChunks, CachedChunksIndex, CachedDataRoots, CachedIngressChunkRoots,
            CompactCachedIngressProof, IngressProofs,
        };
        use irys_types::ingress::CachedIngressProof;
        use irys_types::{
            ConsensusConfig, DataCommitment, DataTransactionHeader, IrysAddress, TxChunkOffset,
        };

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let header = DataTransactionHeader::new(&ConsensusConfig::testing());
        let cache_key = DataCommitment(H256::from([5_u8; 32]));
        let chunk_key = irys_types::ChunkKey(H256::from([6_u8; 32]));
        let address = IrysAddress::from_slice(&[7_u8; 20]);

        {
            let write_tx = consensus.tx_mut()?;
            crate::set_database_schema_version(&write_tx, DatabaseVersion::V4)?;
            crate::insert_tx_header(&write_tx, &header)?;
            write_tx.commit()?;
        }
        {
            let write_tx = cache.tx_mut()?;
            crate::set_cache_database_schema_version(&write_tx, DatabaseVersion::V4)?;
            write_tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?;
            write_tx.put::<CachedChunksIndex>(cache_key, CachedChunkIndexEntry::default())?;
            write_tx.put::<CachedChunks>(chunk_key, CachedChunk::default())?;
            write_tx.put::<CachedIngressChunkRoots>(
                CachedIngressChunkRootKey {
                    data_commitment: cache_key,
                    address,
                },
                CachedIngressChunkRoot {
                    tx_offset: TxChunkOffset(0),
                    signer_chunk_root: H256::from([8_u8; 32]),
                },
            )?;
            write_tx.put::<IngressProofs>(
                H256::from([9_u8; 32]),
                CompactCachedIngressProof(CachedIngressProof {
                    address,
                    ..Default::default()
                }),
            )?;
            write_tx.commit()?;
        }

        let consensus_transaction_id_before = consensus.view(|tx| tx.inner().id())??;
        let cache_transaction_id_before = cache.view(|tx| tx.inner().id())??;
        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache).unwrap_err();

        assert_eq!(
            error.downcast_ref::<super::DatabaseMigrationError>(),
            Some(&super::DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        assert!(error.to_string().contains("version 1 data trees"));
        assert!(error.to_string().contains("sync from genesis"));
        assert!(error.to_string().contains("empty data directory"));
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(DatabaseVersion::V4 as u32)
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(DatabaseVersion::V4 as u32)
        );
        let cache_tx = cache.tx()?;
        assert_eq!(cache_tx.entries::<CachedDataRoots>()?, 1);
        assert_eq!(cache_tx.entries::<CachedChunksIndex>()?, 1);
        assert_eq!(cache_tx.entries::<CachedChunks>()?, 1);
        assert_eq!(cache_tx.entries::<CachedIngressChunkRoots>()?, 1);
        assert_eq!(cache_tx.entries::<IngressProofs>()?, 1);
        assert_eq!(
            consensus.view(|tx| tx.inner().id())??,
            consensus_transaction_id_before
        );
        assert_eq!(
            cache.view(|tx| tx.inner().id())??,
            cache_transaction_id_before
        );
        Ok(())
    }

    #[test]
    fn version_five_database_with_data_transactions_keeps_both_stamps() -> eyre::Result<()> {
        use crate::db_cache::CachedDataRoot;
        use crate::tables::CachedDataRoots;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, cache_dir) = open_test_cache_db();
        let (tx_id, header_bytes) = legacy_prefix_hash_header_row();
        assert_legacy_header_does_not_round_trip(&header_bytes);
        let cache_key = DataCommitment(H256::repeat_byte(5));

        {
            let write_tx = consensus.tx_mut()?;
            crate::set_database_schema_version(&write_tx, DatabaseVersion::V5)?;
            insert_legacy_header_row(&write_tx, tx_id, header_bytes.clone())?;
            write_tx.commit()?;
        }
        {
            let write_tx = cache.tx_mut()?;
            crate::set_cache_database_schema_version(&write_tx, DatabaseVersion::V5)?;
            write_tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?;
            write_tx.commit()?;
        }

        // No ingress proofs. The legacy header row alone must stop the stamp
        // change: those bytes are not rewritten.
        let consensus_stamp_before = crate::database_schema_version(&mut consensus.tx()?)?;
        let cache_stamp_before = crate::cache_database_schema_version(&mut cache.tx()?)?;
        let consensus_transaction_id_before = consensus.view(|tx| tx.inner().id())??;
        let cache_transaction_id_before = cache.view(|tx| tx.inner().id())??;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache).unwrap_err();
        assert_eq!(
            error.downcast_ref::<super::DatabaseMigrationError>(),
            Some(&super::DatabaseMigrationError::DataTransactionsBeforeCurrentHeader)
        );
        assert!(
            error.to_string().contains("data transaction"),
            "got: {error}"
        );
        assert!(error.to_string().contains("empty data directory"));
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            consensus_stamp_before
        );
        assert_eq!(consensus_stamp_before, Some(DatabaseVersion::V5 as u32));
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            cache_stamp_before
        );
        assert_eq!(cache_stamp_before, Some(DatabaseVersion::V5 as u32));
        assert_eq!(cache.tx()?.entries::<CachedDataRoots>()?, 1);
        assert_eq!(raw_header_bytes(&consensus, tx_id)?, header_bytes);
        assert_eq!(
            consensus.view(|tx| tx.inner().id())??,
            consensus_transaction_id_before
        );
        assert_eq!(
            cache.view(|tx| tx.inner().id())??,
            cache_transaction_id_before
        );

        let consensus_dir = consensus_path.path().to_path_buf();
        let cache_path = cache_dir.path().to_path_buf();
        drop(consensus);
        drop(cache);
        let consensus = open_or_create_db(
            &consensus_dir,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let cache = open_or_create_db(
            &cache_path,
            CacheTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(DatabaseVersion::V5 as u32)
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(DatabaseVersion::V5 as u32)
        );
        assert_eq!(cache.tx()?.entries::<CachedDataRoots>()?, 1);
        assert_eq!(raw_header_bytes(&consensus, tx_id)?, header_bytes);
        Ok(())
    }

    /// A V6 store still has the previous header bytes. The stamp must not move,
    /// and the cache must not be cleared, or a reader would decode those bytes
    /// with the current header layout.
    #[test]
    fn version_six_database_with_data_transactions_keeps_both_stamps() -> eyre::Result<()> {
        use crate::db_cache::CachedDataRoot;
        use crate::tables::CachedDataRoots;
        use irys_types::DataCommitment;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, cache_dir) = open_test_cache_db();
        let (tx_id, header_bytes) = legacy_prefix_hash_header_row();
        assert_legacy_header_does_not_round_trip(&header_bytes);
        let cache_key = DataCommitment(H256::from([5_u8; 32]));

        {
            let write_tx = consensus.tx_mut()?;
            crate::set_database_schema_version(&write_tx, DatabaseVersion::V6)?;
            insert_legacy_header_row(&write_tx, tx_id, header_bytes.clone())?;
            write_tx.commit()?;
        }
        {
            let write_tx = cache.tx_mut()?;
            crate::set_cache_database_schema_version(&write_tx, DatabaseVersion::V6)?;
            write_tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?;
            write_tx.commit()?;
        }

        let consensus_stamp_before = crate::database_schema_version(&mut consensus.tx()?)?;
        let cache_stamp_before = crate::cache_database_schema_version(&mut cache.tx()?)?;
        let consensus_transaction_id_before = consensus.view(|tx| tx.inner().id())??;
        let cache_transaction_id_before = cache.view(|tx| tx.inner().id())??;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("a V6 store with a data transaction must be refused");
        assert_eq!(
            error.downcast_ref::<super::DatabaseMigrationError>(),
            Some(&super::DatabaseMigrationError::DataTransactionsBeforeCurrentHeader)
        );
        assert!(
            error.to_string().contains("data transaction"),
            "got: {error}"
        );
        assert!(error.to_string().contains("empty data directory"));
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            consensus_stamp_before
        );
        assert_eq!(consensus_stamp_before, Some(DatabaseVersion::V6 as u32));
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            cache_stamp_before
        );
        assert_eq!(cache_stamp_before, Some(DatabaseVersion::V6 as u32));
        assert_eq!(cache.tx()?.entries::<CachedDataRoots>()?, 1);
        assert_eq!(raw_header_bytes(&consensus, tx_id)?, header_bytes);
        assert_eq!(
            consensus.view(|tx| tx.inner().id())??,
            consensus_transaction_id_before
        );
        assert_eq!(
            cache.view(|tx| tx.inner().id())??,
            cache_transaction_id_before
        );

        let consensus_dir = consensus_path.path().to_path_buf();
        let cache_path = cache_dir.path().to_path_buf();
        drop(consensus);
        drop(cache);
        let consensus = open_or_create_db(
            &consensus_dir,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let cache = open_or_create_db(
            &cache_path,
            CacheTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(DatabaseVersion::V6 as u32)
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(DatabaseVersion::V6 as u32)
        );
        assert_eq!(cache.tx()?.entries::<CachedDataRoots>()?, 1);
        assert_eq!(raw_header_bytes(&consensus, tx_id)?, header_bytes);
        Ok(())
    }

    fn raw_keyed_rows<T>(db: &DatabaseEnv) -> BTreeMap<H256, Vec<u8>>
    where
        T: reth_db::table::Table<Key = H256>,
    {
        use reth_db::cursor::DbCursorRO as _;
        use reth_db_api::tables::RawTable;

        db.view_eyre(|tx| {
            let mut cursor = tx.cursor_read::<RawTable<T>>()?;
            let mut rows = BTreeMap::new();
            for row in cursor.walk(None)? {
                let (key, value) = row?;
                rows.insert(key.key()?, value.raw_value().to_vec());
            }
            Ok(rows)
        })
        .expect("raw rows")
    }

    /// A valid first header and a later header the current reader rejects.
    /// The refusal names that key. Neither stamp nor any raw row changes.
    #[test]
    fn bad_second_row_on_v6_keeps_stamps_and_raw_rows() -> eyre::Result<()> {
        use crate::db_cache::CachedDataRoot;
        use crate::tables::{CachedDataRoots, IrysCommitments};
        use irys_types::DataCommitment;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let good = crate::legacy_row_fixtures::frozen_rows()
            .remove("header_v1_default")
            .expect("frozen header");
        let good_key = H256::zero();
        let bad_key = H256::repeat_byte(0x22);
        let bad = include_bytes!("../fixtures/v5_publish_v1_proof_header.bin").to_vec();
        let decode_reason = crate::compact_row::decode_block(&bad)
            .expect_err("the second header must not decode")
            .reason;
        let cache_key = DataCommitment(H256::repeat_byte(0x61));

        consensus.update_eyre(|tx| {
            use reth_db_api::tables::{RawKey, RawTable, RawValue};
            crate::set_database_schema_version(tx, DatabaseVersion::V6)?;
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(good_key),
                RawValue::from_vec(good.clone()),
            )?;
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(bad_key),
                RawValue::from_vec(bad.clone()),
            )?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V6)?;
            tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?;
            Ok(())
        })?;

        let consensus_stamp_before = crate::database_schema_version(&mut consensus.tx()?)?;
        let cache_stamp_before = crate::cache_database_schema_version(&mut cache.tx()?)?;
        let headers_before = raw_keyed_rows::<IrysBlockHeaders>(&consensus);
        let commitments_before = raw_keyed_rows::<IrysCommitments>(&consensus);
        let consensus_txn = consensus.view(|tx| tx.inner().id())??;
        let cache_txn = cache.view(|tx| tx.inner().id())??;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("a bad second header must be refused");
        let text = error.to_string();
        assert!(
            text.contains(&bad_key.to_string()),
            "error must name the failed key, got: {text}"
        );
        assert!(
            text.contains(decode_reason),
            "error must name the decode reason {decode_reason}, got: {text}"
        );
        assert!(text.contains("IrysBlockHeaders"), "{text}");
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            consensus_stamp_before
        );
        assert_eq!(consensus_stamp_before, Some(u32::from(DatabaseVersion::V6)));
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            cache_stamp_before
        );
        assert_eq!(cache_stamp_before, Some(u32::from(DatabaseVersion::V6)));
        assert_eq!(
            raw_keyed_rows::<IrysBlockHeaders>(&consensus),
            headers_before
        );
        assert_eq!(
            raw_keyed_rows::<IrysCommitments>(&consensus),
            commitments_before
        );
        assert_eq!(cache.tx()?.entries::<CachedDataRoots>()?, 1);
        assert_eq!(consensus.view(|tx| tx.inner().id())??, consensus_txn);
        assert_eq!(cache.view(|tx| tx.inner().id())??, cache_txn);
        Ok(())
    }

    /// A data-transaction refusal stays ahead of a header the reader rejects.
    #[test]
    fn bad_second_row_keeps_the_data_transaction_error() -> eyre::Result<()> {
        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let (tx_id, header_bytes) = legacy_prefix_hash_header_row();
        let bad_key = H256::repeat_byte(0x22);
        let bad = include_bytes!("../fixtures/v5_publish_v1_proof_header.bin").to_vec();

        consensus.update_eyre(|tx| {
            use reth_db_api::tables::{RawKey, RawTable, RawValue};
            crate::set_database_schema_version(tx, DatabaseVersion::V6)?;
            insert_legacy_header_row(tx, tx_id, header_bytes)?;
            tx.put::<RawTable<IrysBlockHeaders>>(RawKey::new(bad_key), RawValue::from_vec(bad))?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V6)?;
            Ok(())
        })?;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("data transactions must still be refused");
        assert_eq!(
            error.downcast_ref::<super::DatabaseMigrationError>(),
            Some(&super::DatabaseMigrationError::DataTransactionsBeforeCurrentHeader)
        );
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::V6))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::V6))
        );
        Ok(())
    }

    /// A commitment whose stored id is not the key must not clear the cache.
    #[test]
    fn bad_second_row_commitment_on_v4_keeps_the_cache() -> eyre::Result<()> {
        use crate::db_cache::CachedDataRoot;
        use crate::tables::{CachedDataRoots, IrysCommitments};
        use irys_types::{CommitmentTypeV1, DataCommitment, U256};
        use reth_db_api::tables::{RawKey, RawTable, RawValue};

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let good = crate::legacy_row_fixtures::frozen_rows()
            .remove("header_v1_default")
            .expect("frozen header");
        let commitment =
            crate::legacy_row_fixtures::commitment_v1(CommitmentTypeV1::Stake, U256::from(10_u64));
        let bad_key = H256::repeat_byte(0x99);
        assert_ne!(commitment.id(), bad_key);
        let mut commitment_bytes = Vec::new();
        Compact::to_compact(&commitment, &mut commitment_bytes);
        let cache_key = DataCommitment(H256::repeat_byte(0x61));

        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V4)?;
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(H256::zero()),
                RawValue::from_vec(good),
            )?;
            tx.put::<RawTable<IrysCommitments>>(
                RawKey::new(bad_key),
                RawValue::from_vec(commitment_bytes),
            )?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V4)?;
            tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?;
            Ok(())
        })?;

        let headers_before = raw_keyed_rows::<IrysBlockHeaders>(&consensus);
        let commitments_before = raw_keyed_rows::<IrysCommitments>(&consensus);
        let consensus_txn = consensus.view(|tx| tx.inner().id())??;
        let cache_txn = cache.view(|tx| tx.inner().id())??;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("a commitment key mismatch must be refused");
        let text = error.to_string();
        assert!(text.contains(&bad_key.to_string()), "{text}");
        assert!(text.contains("id mismatch"), "{text}");
        assert!(text.contains("IrysCommitments"), "{text}");
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::V4))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::V4))
        );
        assert_eq!(
            raw_keyed_rows::<IrysBlockHeaders>(&consensus),
            headers_before
        );
        assert_eq!(
            raw_keyed_rows::<IrysCommitments>(&consensus),
            commitments_before
        );
        assert_eq!(
            cache.tx()?.get::<CachedDataRoots>(cache_key)?.map(|_| ()),
            Some(())
        );
        assert_eq!(consensus.view(|tx| tx.inner().id())??, consensus_txn);
        assert_eq!(cache.view(|tx| tx.inner().id())??, cache_txn);
        Ok(())
    }

    /// A tagged or truncated V7 cache root is refused before the consensus stamp moves.
    #[test]
    fn v7_bad_cache_root_keeps_both_stamps() -> eyre::Result<()> {
        use crate::compact_row::encode_cache;
        use crate::db_cache::CachedDataRoot;
        use crate::tables::CachedDataRoots;
        use irys_types::DataCommitment;
        use reth_db_api::tables::{RawKey, RawTable, RawValue};

        let good = crate::legacy_row_fixtures::frozen_rows()
            .remove("header_v1_default")
            .expect("frozen header");
        let legacy_cache = crate::legacy_row_fixtures::frozen_rows()
            .remove("cache_default")
            .expect("frozen cache");
        let tagged = encode_cache(&CachedDataRoot::default()).expect("tagged cache");
        assert_ne!(tagged.get(1).copied().unwrap_or(0) & 0x80, 0);
        let truncated = legacy_cache[..1].to_vec();
        let cases = [("tagged", tagged), ("truncated", truncated)];

        for (name, cache_bytes) in cases {
            let consensus_path = TempDirBuilder::new().build();
            let consensus = open_or_create_db(
                consensus_path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing()?,
            )?;
            let (cache, _cache_dir) = open_test_cache_db();
            let cache_key = DataCommitment(H256::repeat_byte(0x61));
            consensus.update_eyre(|tx| {
                crate::set_database_schema_version(tx, DatabaseVersion::V7)?;
                tx.put::<RawTable<IrysBlockHeaders>>(
                    RawKey::new(H256::zero()),
                    RawValue::from_vec(good.clone()),
                )?;
                Ok(())
            })?;
            cache.update_eyre(|tx| {
                crate::set_cache_database_schema_version(tx, DatabaseVersion::V7)?;
                tx.put::<RawTable<CachedDataRoots>>(
                    RawKey::new(cache_key),
                    RawValue::from_vec(cache_bytes.clone()),
                )?;
                Ok(())
            })?;
            let headers_before = raw_keyed_rows::<IrysBlockHeaders>(&consensus);
            let consensus_txn = consensus.view(|tx| tx.inner().id())??;
            let cache_txn = cache.view(|tx| tx.inner().id())??;

            let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
                .expect_err("a bad V7 cache root must be refused");
            assert!(
                error.to_string().contains("CachedDataRoots"),
                "{name}: {error}"
            );
            assert_eq!(
                crate::database_schema_version(&mut consensus.tx()?)?,
                Some(u32::from(DatabaseVersion::V7)),
                "{name}"
            );
            assert_eq!(
                crate::cache_database_schema_version(&mut cache.tx()?)?,
                Some(u32::from(DatabaseVersion::V7)),
                "{name}"
            );
            assert_eq!(
                raw_keyed_rows::<IrysBlockHeaders>(&consensus),
                headers_before,
                "{name}"
            );
            let stored = cache.view_eyre(|tx| {
                Ok(tx
                    .get::<RawTable<CachedDataRoots>>(RawKey::new(cache_key))?
                    .expect("cache row")
                    .into_value())
            })?;
            assert_eq!(stored, cache_bytes, "{name}");
            assert_eq!(
                consensus.view(|tx| tx.inner().id())??,
                consensus_txn,
                "{name}"
            );
            assert_eq!(cache.view(|tx| tx.inner().id())??, cache_txn, "{name}");
        }
        Ok(())
    }

    fn seed_v6_cache_row(cache: &DatabaseEnv) -> eyre::Result<DataCommitment> {
        use crate::db_cache::CachedDataRoot;
        use crate::tables::CachedDataRoots;

        let cache_key = DataCommitment(H256::repeat_byte(0x61));
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V6)?;
            tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?;
            Ok(())
        })?;
        Ok(cache_key)
    }

    /// A current stamp still has to read every retained row. A later header the
    /// reader rejects must keep the cache stamp and the raw rows.
    #[test]
    fn v8_truncated_second_header_keeps_the_v6_cache() -> eyre::Result<()> {
        use crate::tables::{CachedDataRoots, IrysCommitments};
        use reth_db_api::tables::{RawKey, RawTable, RawValue};

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let good = IrysBlockHeader::V1(irys_types::IrysBlockHeaderV1::default());
        let mut full = Vec::new();
        Compact::to_compact(&good, &mut full);
        let bad_key = H256::repeat_byte(0x22);
        let truncated = full[..8].to_vec();
        let decode_reason = crate::compact_row::decode_block(&truncated)
            .expect_err("the second header must not decode")
            .reason;
        let cache_key = seed_v6_cache_row(&cache)?;

        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            put_legacy_block(tx, &good)?;
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(bad_key),
                RawValue::from_vec(truncated),
            )?;
            Ok(())
        })?;

        let headers_before = raw_keyed_rows::<IrysBlockHeaders>(&consensus);
        let commitments_before = raw_keyed_rows::<IrysCommitments>(&consensus);
        let consensus_txn = consensus.view(|tx| tx.inner().id())??;
        let cache_txn = cache.view(|tx| tx.inner().id())??;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("a truncated second header must be refused");
        let text = error.to_string();
        assert!(
            text.contains(&bad_key.to_string()),
            "error must name the failed key, got: {text}"
        );
        assert!(
            text.contains(decode_reason),
            "error must name the decode reason {decode_reason}, got: {text}"
        );
        assert!(text.contains("IrysBlockHeaders"), "{text}");
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::V6))
        );
        assert_eq!(
            raw_keyed_rows::<IrysBlockHeaders>(&consensus),
            headers_before
        );
        assert_eq!(
            raw_keyed_rows::<IrysCommitments>(&consensus),
            commitments_before
        );
        assert_eq!(
            cache.tx()?.get::<CachedDataRoots>(cache_key)?.map(|_| ()),
            Some(())
        );
        assert_eq!(consensus.view(|tx| tx.inner().id())??, consensus_txn);
        assert_eq!(cache.view(|tx| tx.inner().id())??, cache_txn);
        Ok(())
    }

    /// A legacy commitment stored under another key must not clear the cache.
    #[test]
    fn v8_commitment_under_the_wrong_key_keeps_the_v6_cache() -> eyre::Result<()> {
        use crate::tables::{CachedDataRoots, IrysCommitments};
        use irys_types::{CommitmentTypeV1, U256};

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let good = IrysBlockHeader::V1(irys_types::IrysBlockHeaderV1::default());
        let commitment =
            crate::legacy_row_fixtures::commitment_v1(CommitmentTypeV1::Stake, U256::from(10_u64));
        let bad_key = H256::repeat_byte(0x99);
        assert_ne!(commitment.id(), bad_key);
        let cache_key = seed_v6_cache_row(&cache)?;

        consensus.update_eyre(|tx| {
            use reth_db_api::tables::{RawKey, RawTable, RawValue};
            crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            put_legacy_block(tx, &good)?;
            let mut bytes = Vec::new();
            Compact::to_compact(&commitment, &mut bytes);
            tx.put::<RawTable<IrysCommitments>>(RawKey::new(bad_key), RawValue::from_vec(bytes))?;
            Ok(())
        })?;

        let headers_before = raw_keyed_rows::<IrysBlockHeaders>(&consensus);
        let commitments_before = raw_keyed_rows::<IrysCommitments>(&consensus);

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("a commitment key mismatch must be refused");
        let text = error.to_string();
        assert!(text.contains(&bad_key.to_string()), "{text}");
        assert!(text.contains("id mismatch"), "{text}");
        assert!(text.contains("IrysCommitments"), "{text}");
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::V6))
        );
        assert_eq!(
            raw_keyed_rows::<IrysBlockHeaders>(&consensus),
            headers_before
        );
        assert_eq!(
            raw_keyed_rows::<IrysCommitments>(&consensus),
            commitments_before
        );
        assert_eq!(
            cache.tx()?.get::<CachedDataRoots>(cache_key)?.map(|_| ()),
            Some(())
        );
        Ok(())
    }

    /// A legacy data transaction stored under another key must not clear the cache.
    #[test]
    fn v8_data_tx_under_the_wrong_key_keeps_the_v6_cache() -> eyre::Result<()> {
        use crate::tables::{CachedDataRoots, IrysDataTxHeaders};
        use irys_types::BoundedFee;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let good = IrysBlockHeader::V1(irys_types::IrysBlockHeaderV1::default());
        let data_tx = crate::legacy_row_fixtures::data_tx(None, BoundedFee::from_u64(8));
        let bad_key = H256::repeat_byte(0x99);
        assert_ne!(data_tx.id(), bad_key);
        let cache_key = seed_v6_cache_row(&cache)?;

        consensus.update_eyre(|tx| {
            use reth_db_api::tables::{RawKey, RawTable, RawValue};
            crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            put_legacy_block(tx, &good)?;
            let mut bytes = Vec::new();
            Compact::to_compact(&data_tx, &mut bytes);
            tx.put::<RawTable<IrysDataTxHeaders>>(RawKey::new(bad_key), RawValue::from_vec(bytes))?;
            Ok(())
        })?;

        let headers_before = raw_keyed_rows::<IrysBlockHeaders>(&consensus);
        let data_before = raw_keyed_rows::<IrysDataTxHeaders>(&consensus);

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("a data transaction key mismatch must be refused");
        let text = error.to_string();
        assert!(text.contains(&bad_key.to_string()), "{text}");
        assert!(text.contains("id mismatch"), "{text}");
        assert!(text.contains("IrysDataTxHeaders"), "{text}");
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::V6))
        );
        assert_eq!(
            raw_keyed_rows::<IrysBlockHeaders>(&consensus),
            headers_before
        );
        assert_eq!(raw_keyed_rows::<IrysDataTxHeaders>(&consensus), data_before);
        assert_eq!(
            cache.tx()?.get::<CachedDataRoots>(cache_key)?.map(|_| ()),
            Some(())
        );
        Ok(())
    }

    /// Current rows may be legacy Compact or the tagged layout. Both stay.
    #[test]
    fn v8_legacy_and_new_rows_migrate() -> eyre::Result<()> {
        use crate::tables::IrysCommitments;
        use irys_types::{
            BoundedFee, CommitmentTransaction, CommitmentTransactionMetadata,
            CommitmentTransactionV1, CommitmentTypeV1, CommitmentV1WithMetadata,
        };

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let mut legacy_header = IrysBlockHeader::V1(irys_types::IrysBlockHeaderV1::default());
        legacy_header.block_hash = H256::repeat_byte(0x01);
        let mut tagged_header = IrysBlockHeader::V1(irys_types::IrysBlockHeaderV1::default());
        tagged_header.block_hash = H256::repeat_byte(0x11);
        let tagged_header_bytes =
            crate::compact_row::encode_block(&tagged_header).expect("tagged header");
        assert_ne!(tagged_header_bytes[0] & 0x80, 0);
        crate::compact_row::bind_block(
            crate::compact_row::decode_block(&tagged_header_bytes).expect("decode tagged header"),
            tagged_header.block_hash,
        )
        .expect("bind tagged header");

        let legacy_commitment =
            crate::legacy_row_fixtures::commitment_v1(CommitmentTypeV1::Stake, U256::from(10_u64));
        let tagged_commitment = CommitmentTransaction::V1(CommitmentV1WithMetadata {
            tx: CommitmentTransactionV1 {
                id: H256::repeat_byte(0x44),
                ..CommitmentTransactionV1::default()
            },
            metadata: CommitmentTransactionMetadata::new(),
        });
        let tagged_commitment_bytes =
            crate::compact_row::encode_commitment(&tagged_commitment).expect("tagged commitment");
        assert_ne!(tagged_commitment_bytes[0] & 0x80, 0);

        let legacy_tx = crate::legacy_row_fixtures::data_tx(None, BoundedFee::from_u64(8));
        let tagged_tx_id = H256::repeat_byte(0x55);
        assert_ne!(legacy_tx.id(), tagged_tx_id);
        let tagged_tx_bytes = crate::compact_row::encode_data_tx(&legacy_tx).expect("tagged tx");
        assert_ne!(tagged_tx_bytes[0] & 0x80, 0);
        let cache_key = seed_v6_cache_row(&cache)?;

        consensus.update_eyre(|tx| {
            use reth_db_api::tables::{RawKey, RawTable, RawValue};
            crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            put_legacy_block(tx, &legacy_header)?;
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(tagged_header.block_hash),
                RawValue::from_vec(tagged_header_bytes),
            )?;
            put_legacy_commitment(tx, &legacy_commitment)?;
            tx.put::<RawTable<IrysCommitments>>(
                RawKey::new(tagged_commitment.id()),
                RawValue::from_vec(tagged_commitment_bytes),
            )?;
            let mut legacy_tx_bytes = Vec::new();
            Compact::to_compact(&legacy_tx, &mut legacy_tx_bytes);
            tx.put::<RawTable<IrysDataTxHeaders>>(
                RawKey::new(legacy_tx.id()),
                RawValue::from_vec(legacy_tx_bytes),
            )?;
            tx.put::<RawTable<IrysDataTxHeaders>>(
                RawKey::new(tagged_tx_id),
                RawValue::from_vec(tagged_tx_bytes),
            )?;
            Ok(())
        })?;

        let headers_before = raw_keyed_rows::<IrysBlockHeaders>(&consensus);
        let commitments_before = raw_keyed_rows::<IrysCommitments>(&consensus);
        let data_before = raw_keyed_rows::<IrysDataTxHeaders>(&consensus);

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            raw_keyed_rows::<IrysBlockHeaders>(&consensus),
            headers_before
        );
        assert_eq!(
            raw_keyed_rows::<IrysCommitments>(&consensus),
            commitments_before
        );
        assert_eq!(raw_keyed_rows::<IrysDataTxHeaders>(&consensus), data_before);
        assert_eq!(
            cache
                .tx()?
                .get::<crate::tables::CachedDataRoots>(cache_key)?,
            None
        );
        Ok(())
    }

    /// A version 2 data header keeps its chunk in a separate row. The row must
    /// be present before a cache below V7 is cleared.
    #[test]
    fn v8_v2_data_header_without_a_chunk_row_keeps_the_v6_cache() -> eyre::Result<()> {
        use crate::tables::{CachedDataRoots, IrysPoAChunks};
        use irys_types::{Base64, DataLedger, IrysBlockHeaderV1};

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let mut data = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        data.poa.ledger_id = Some(DataLedger::Publish.into());
        data.poa.tx_path = Some(Base64(vec![1; 16]));
        data.poa.data_path = Some(Base64(vec![2; 16]));
        data.poa.chunk = None;
        data.block_hash = H256::repeat_byte(0x44);
        data.height = 5;
        assert!(data.poa_chunk_required());
        let bytes = crate::compact_row::encode_block(&data).expect("encode data header");
        let cache_key = seed_v6_cache_row(&cache)?;

        consensus.update_eyre(|tx| {
            use reth_db_api::tables::{RawKey, RawTable, RawValue};
            crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(data.block_hash),
                RawValue::from_vec(bytes),
            )?;
            Ok(())
        })?;
        assert!(
            consensus
                .tx()?
                .get::<IrysPoAChunks>(data.block_hash)?
                .is_none()
        );

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("a version 2 data header needs its chunk row");
        let text = error.to_string();
        assert!(text.contains("IrysPoAChunks"), "{text}");
        assert!(text.contains("missing poa chunk"), "{text}");
        assert!(text.contains(&data.block_hash.to_string()), "{text}");
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::V6))
        );
        assert_eq!(
            cache.tx()?.get::<CachedDataRoots>(cache_key)?.map(|_| ()),
            Some(())
        );
        Ok(())
    }

    /// A version 2 capacity header has no chunk row. Startup still clears a
    /// cache below V7.
    #[test]
    fn v8_v2_capacity_header_without_a_chunk_row_migrates() -> eyre::Result<()> {
        use irys_types::IrysBlockHeaderV1;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let mut capacity = IrysBlockHeader::V2(IrysBlockHeaderV1::new_mock_header());
        capacity.poa.chunk = None;
        capacity.poa.tx_path = None;
        capacity.poa.data_path = None;
        capacity.poa.ledger_id = None;
        capacity.block_hash = H256::repeat_byte(0x45);
        capacity.height = 3;
        assert!(!capacity.poa_chunk_required());
        let bytes = crate::compact_row::encode_block(&capacity).expect("encode capacity header");
        let cache_key = seed_v6_cache_row(&cache)?;

        consensus.update_eyre(|tx| {
            use reth_db_api::tables::{RawKey, RawTable, RawValue};
            crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(capacity.block_hash),
                RawValue::from_vec(bytes),
            )?;
            Ok(())
        })?;

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            cache
                .tx()?
                .get::<crate::tables::CachedDataRoots>(cache_key)?,
            None
        );
        Ok(())
    }

    /// The second header fails the signature check. The error keeps that key.
    #[test]
    fn bad_second_v5_header_keeps_the_key() -> eyre::Result<()> {
        use crate::db_cache::CachedDataRoot;
        use crate::tables::CachedDataRoots;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let good_key = H256::repeat_byte(0x01);
        let bad_key = H256::repeat_byte(0x22);
        let good = v5_header_bytes_with_proofs(good_key, irys_types::DataLedger::Publish, 0);
        let mut bad = good.clone();
        assert!(
            bad.len() > 103,
            "the parity byte must sit inside the header, len {}",
            bad.len()
        );
        bad[103] = 2;
        let scan_error = super::v5_header_scan::has_ingress_proofs(&bad)
            .expect_err("the second header must fail the proof scan");
        assert!(
            scan_error.to_string().contains("signature parity"),
            "byte 103 must be the signature parity, got: {scan_error}"
        );
        let cache_key = DataCommitment(H256::repeat_byte(0x61));

        consensus.update_eyre(|tx| {
            use reth_db_api::tables::{RawKey, RawTable, RawValue};
            crate::set_database_schema_version(tx, DatabaseVersion::V5)?;
            tx.put::<RawTable<IrysBlockHeaders>>(RawKey::new(good_key), RawValue::from_vec(good))?;
            tx.put::<RawTable<IrysBlockHeaders>>(RawKey::new(bad_key), RawValue::from_vec(bad))?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V5)?;
            tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?;
            Ok(())
        })?;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("a malformed second header must be refused");
        let text = error.to_string();
        assert!(
            text.contains(&bad_key.to_string()),
            "error must name the failed key, got: {text}"
        );
        assert!(text.contains("signature parity"), "{text}");
        assert!(text.contains("IrysBlockHeaders"), "{text}");
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::V5))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::V5))
        );
        assert_eq!(
            cache.tx()?.get::<CachedDataRoots>(cache_key)?.map(|_| ()),
            Some(())
        );
        Ok(())
    }

    /// A V6 store with blocks and no data transaction has no header bytes to
    /// rewrite. Startup stamps V7 and clears cache rows keyed by the old
    /// data commitment.
    #[test]
    fn version_six_database_without_data_transactions_stamps_v7() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;
        use crate::db_cache::CachedDataRoot;
        use crate::tables::CachedDataRoots;
        use irys_types::DataCommitment;
        use reth_db_api::tables::{RawKey, RawTable};

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let block_hash = H256::repeat_byte(7);
        let cache_key = DataCommitment(H256::repeat_byte(5));

        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V6)?;
            insert_v5_header_raw(tx, block_hash, irys_types::DataLedger::Publish, 0)?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V6)?;
            tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?;
            Ok(())
        })?;
        let header_before = consensus.view_eyre(|tx| {
            Ok(tx
                .get::<RawTable<IrysBlockHeaders>>(RawKey::new(block_hash))?
                .expect("seeded block")
                .into_value())
        })?;

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            consensus.view_eyre(|tx| {
                Ok(tx
                    .get::<RawTable<IrysBlockHeaders>>(RawKey::new(block_hash))?
                    .expect("block remains")
                    .into_value())
            })?,
            header_before
        );
        assert_eq!(cache.tx()?.get::<CachedDataRoots>(cache_key)?, None);
        assert_eq!(cache.tx()?.entries::<CachedDataRoots>()?, 0);

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        Ok(())
    }

    fn seed_v6_cache_chunk_and_data_root(
        cache: &DatabaseEnv,
    ) -> eyre::Result<(irys_types::DataCommitment, irys_types::ChunkKey)> {
        use crate::db::IrysDatabaseExt as _;
        use crate::db_cache::{CachedChunk, CachedDataRoot};
        use crate::tables::{CachedChunks, CachedDataRoots};
        use irys_types::{Base64, DataCommitment, DataRoot, TxChunkOffset, UnixTimestamp};

        let data_commitment = DataCommitment(H256::repeat_byte(1));
        let tx_offset = TxChunkOffset::from(3_u32);
        let chunk_key = irys_types::data_tree::chunk_key(data_commitment, tx_offset);
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V6)?;
            tx.put::<CachedDataRoots>(
                data_commitment,
                CachedDataRoot {
                    data_size: 35,
                    data_root: DataRoot(H256::repeat_byte(2)),
                    txid_set: vec![H256::repeat_byte(3)],
                    block_set: vec![H256::repeat_byte(4)],
                    expiry_height: Some(99),
                    cached_at: UnixTimestamp::from_secs(7),
                },
            )?;
            tx.put::<CachedChunks>(
                chunk_key,
                CachedChunk {
                    data_commitment,
                    tx_offset,
                    chunk: Some(Base64(vec![5_u8; 35])),
                    data_path: Base64(vec![6_u8; 64]),
                },
            )?;
            Ok(())
        })?;
        Ok((data_commitment, chunk_key))
    }

    fn assert_cache_chunk_and_data_root_empty(
        cache: &DatabaseEnv,
        data_commitment: irys_types::DataCommitment,
        chunk_key: irys_types::ChunkKey,
    ) -> eyre::Result<()> {
        use crate::tables::{CachedChunks, CachedDataRoots};

        let tx = cache.tx()?;
        assert_eq!(tx.entries::<CachedDataRoots>()?, 0);
        assert_eq!(tx.entries::<CachedChunks>()?, 0);
        assert_eq!(tx.get::<CachedDataRoots>(data_commitment)?, None);
        assert_eq!(tx.get::<CachedChunks>(chunk_key)?, None);
        Ok(())
    }

    /// Rows keyed by the old data commitment are dropped when the cache stamp
    /// moves to V7. A blocks-only V6 store can still migrate.
    #[test]
    fn version_six_cache_rows_are_cleared_when_stamped_v7() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V6)?;
            Ok(())
        })?;
        let (data_commitment, chunk_key) = seed_v6_cache_chunk_and_data_root(&cache)?;
        assert_eq!(cache.tx()?.entries::<crate::tables::CachedDataRoots>()?, 1);
        assert_eq!(cache.tx()?.entries::<crate::tables::CachedChunks>()?, 1);

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_cache_chunk_and_data_root_empty(&cache, data_commitment, chunk_key)?;

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_cache_chunk_and_data_root_empty(&cache, data_commitment, chunk_key)?;
        Ok(())
    }

    /// A crash after the consensus V7 commit leaves the cache at V6 with its
    /// rows. Restart must clear those rows in the same step that stamps V7.
    #[test]
    fn restart_after_v7_consensus_stamp_clears_v6_cache_rows() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V7)?;
            Ok(())
        })?;
        let (data_commitment, chunk_key) = seed_v6_cache_chunk_and_data_root(&cache)?;

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_cache_chunk_and_data_root_empty(&cache, data_commitment, chunk_key)?;
        Ok(())
    }

    /// A crash after the consensus V7 commit can leave the cache at V5 with
    /// chunk rows. Restart must clear those rows in the same step that stamps V7.
    #[test]
    fn restart_after_v7_consensus_stamp_clears_v5_cache_rows() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V7)?;
            Ok(())
        })?;
        let (data_commitment, chunk_key) = seed_v6_cache_chunk_and_data_root(&cache)?;
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })?;
        assert_eq!(cache.tx()?.entries::<crate::tables::CachedChunks>()?, 1);

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT))
        );
        assert_cache_chunk_and_data_root_empty(&cache, data_commitment, chunk_key)?;
        Ok(())
    }

    /// The sweep cursor lives in the cache metadata. Clearing the cache must
    /// drop it in the same transaction, or a later sweep resumes at a stale key.
    #[test]
    fn cache_stamp_to_v7_clears_the_ingress_proof_sweep_cursor() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;
        use crate::metadata::MetadataKey;
        use crate::tables::CacheMetadata;

        let cursor = vec![0x11_u8; 64];
        for version in [DatabaseVersion::V5, DatabaseVersion::V6] {
            let consensus_path = TempDirBuilder::new().build();
            let consensus = open_or_create_db(
                consensus_path.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing()?,
            )?;
            let (cache, _cache_dir) = open_test_cache_db();
            consensus.update_eyre(|tx| {
                crate::set_database_schema_version(tx, DatabaseVersion::V7)?;
                Ok(())
            })?;
            let (data_commitment, chunk_key) = seed_v6_cache_chunk_and_data_root(&cache)?;
            cache.update_eyre(|tx| {
                crate::set_cache_database_schema_version(tx, version)?;
                tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, cursor.clone())?;
                Ok(())
            })?;

            crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

            assert_eq!(
                crate::cache_database_schema_version(&mut cache.tx()?)?,
                Some(u32::from(DatabaseVersion::CURRENT)),
                "{version:?}"
            );
            assert_eq!(
                cache
                    .tx()?
                    .get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
                None,
                "{version:?}"
            );
            assert_cache_chunk_and_data_root_empty(&cache, data_commitment, chunk_key)?;
        }
        Ok(())
    }

    /// A cache below V7 drops every data-cache table and the sweep cursor when
    /// the stamp moves to the current version. Rows written after that stamp
    /// stay when the store is opened again.
    #[test]
    fn v7_cache_clear_drops_every_table_and_keeps_later_rows() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;
        use crate::db_cache::{
            CachedChunk, CachedChunkIndexEntry, CachedDataRoot, CachedIngressChunkRoot,
            CachedIngressChunkRootKey,
        };
        use crate::metadata::MetadataKey;
        use crate::tables::{
            CacheMetadata, CacheTables, CachedChunks, CachedChunksIndex, CachedDataRoots,
            CachedIngressChunkRoots, CompactCachedIngressProof, IngressProofs,
        };
        use irys_types::ingress::CachedIngressProof;
        use irys_types::{DataCommitment, IrysAddress, TxChunkOffset};

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, cache_dir) = open_test_cache_db();
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V6)?;
            Ok(())
        })?;
        let old_commitment = DataCommitment(H256::repeat_byte(1));
        let old_chunk = irys_types::ChunkKey(H256::repeat_byte(2));
        let address = IrysAddress::from([3_u8; 20]);
        cache.update_eyre(|tx| {
            crate::set_cache_database_schema_version(tx, DatabaseVersion::V6)?;
            tx.put::<CachedDataRoots>(old_commitment, CachedDataRoot::default())?;
            tx.put::<CachedChunksIndex>(old_commitment, CachedChunkIndexEntry::default())?;
            tx.put::<CachedChunks>(old_chunk, CachedChunk::default())?;
            tx.put::<CachedIngressChunkRoots>(
                CachedIngressChunkRootKey {
                    data_commitment: old_commitment,
                    address,
                },
                CachedIngressChunkRoot {
                    tx_offset: TxChunkOffset::from(0),
                    signer_chunk_root: H256::repeat_byte(4),
                },
            )?;
            tx.put::<IngressProofs>(
                H256::repeat_byte(5),
                CompactCachedIngressProof(CachedIngressProof {
                    address,
                    ..Default::default()
                }),
            )?;
            tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, vec![0x11_u8; 64])?;
            Ok(())
        })?;

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

        {
            let tx = cache.tx()?;
            assert_eq!(tx.entries::<CachedDataRoots>()?, 0);
            assert_eq!(tx.entries::<CachedChunksIndex>()?, 0);
            assert_eq!(tx.entries::<CachedChunks>()?, 0);
            assert_eq!(tx.entries::<CachedIngressChunkRoots>()?, 0);
            assert_eq!(tx.entries::<IngressProofs>()?, 0);
            assert_eq!(
                tx.get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
                None
            );
        }

        let fresh_commitment = DataCommitment(H256::repeat_byte(7));
        let fresh_chunk = irys_types::ChunkKey(H256::repeat_byte(8));
        let fresh_address = IrysAddress::from([9_u8; 20]);
        cache.update_eyre(|tx| {
            tx.put::<CachedDataRoots>(fresh_commitment, CachedDataRoot::default())?;
            tx.put::<CachedChunksIndex>(fresh_commitment, CachedChunkIndexEntry::default())?;
            tx.put::<CachedChunks>(fresh_chunk, CachedChunk::default())?;
            tx.put::<CachedIngressChunkRoots>(
                CachedIngressChunkRootKey {
                    data_commitment: fresh_commitment,
                    address: fresh_address,
                },
                CachedIngressChunkRoot {
                    tx_offset: TxChunkOffset::from(1),
                    signer_chunk_root: H256::repeat_byte(0x0A),
                },
            )?;
            tx.put::<IngressProofs>(
                H256::repeat_byte(0x0B),
                CompactCachedIngressProof(CachedIngressProof {
                    address: fresh_address,
                    ..Default::default()
                }),
            )?;
            tx.put::<CacheMetadata>(MetadataKey::IngressProofSweepCursor, vec![0x22_u8; 64])?;
            Ok(())
        })?;
        drop(cache);

        let cache = open_or_create_db(
            cache_dir.path(),
            CacheTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;
        let tx = cache.tx()?;
        assert_eq!(
            tx.get::<CachedDataRoots>(fresh_commitment)?,
            Some(CachedDataRoot::default())
        );
        assert_eq!(tx.entries::<CachedChunksIndex>()?, 1);
        assert_eq!(tx.entries::<CachedChunks>()?, 1);
        assert_eq!(tx.entries::<CachedIngressChunkRoots>()?, 1);
        assert_eq!(tx.entries::<IngressProofs>()?, 1);
        assert_eq!(
            tx.get::<CacheMetadata>(MetadataKey::IngressProofSweepCursor)?,
            Some(vec![0x22_u8; 64])
        );
        Ok(())
    }

    #[test]
    fn newer_cache_stamp_does_not_mask_v6_data_transactions() -> eyre::Result<()> {
        use crate::db::IrysDatabaseExt as _;
        use crate::metadata::MetadataKey;
        use crate::tables::CacheMetadata;
        use irys_types::{ConsensusConfig, DataTransactionHeader};

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        consensus.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V6)?;
            crate::insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
            Ok(())
        })?;
        cache.update_eyre(|tx| {
            tx.put::<CacheMetadata>(
                MetadataKey::DBSchemaVersion,
                (u32::from(DatabaseVersion::CURRENT) + 1)
                    .to_le_bytes()
                    .to_vec(),
            )?;
            Ok(())
        })?;

        let error = crate::migration::ensure_db_version_compatible(&consensus, &cache)
            .expect_err("a populated V6 store must be refused");
        assert_eq!(
            error.downcast_ref::<super::DatabaseMigrationError>(),
            Some(&super::DatabaseMigrationError::DataTransactionsBeforeCurrentHeader)
        );
        assert_eq!(
            crate::database_schema_version(&mut consensus.tx()?)?,
            Some(DatabaseVersion::V6 as u32)
        );
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(u32::from(DatabaseVersion::CURRENT) + 1)
        );
        Ok(())
    }

    #[test]
    fn fresh_database_stamps_version_seven() {
        use crate::migration::ensure_db_version_compatible;

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        let (cache, _cache_dir) = open_test_cache_db();
        ensure_db_version_compatible(&db, &cache).unwrap();
        let version = db
            .view(|tx| crate::database_schema_version(tx).unwrap())
            .unwrap();
        let cache_version = cache
            .view(|tx| crate::cache_database_schema_version(tx).unwrap())
            .unwrap();
        assert_eq!(version, Some(u32::from(DatabaseVersion::CURRENT)));
        assert_eq!(cache_version, Some(u32::from(DatabaseVersion::CURRENT)));
    }

    #[test]
    fn version_five_consensus_clears_unstamped_data_cache() -> eyre::Result<()> {
        use crate::db_cache::CachedDataRoot;
        use crate::tables::CachedDataRoots;
        use irys_types::DataCommitment;

        let consensus_path = TempDirBuilder::new().build();
        let consensus = open_or_create_db(
            consensus_path.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?;
        let (cache, _cache_dir) = open_test_cache_db();
        let cache_key = DataCommitment(H256::from([5_u8; 32]));

        {
            let write_tx = consensus.tx_mut()?;
            crate::set_database_schema_version(&write_tx, DatabaseVersion::V5)?;
            write_tx.commit()?;
        }
        {
            let write_tx = cache.tx_mut()?;
            write_tx.put::<CachedDataRoots>(cache_key, CachedDataRoot::default())?;
            write_tx.commit()?;
        }

        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            None
        );
        assert_eq!(cache.tx()?.entries::<CachedDataRoots>()?, 1);

        crate::migration::ensure_db_version_compatible(&consensus, &cache)?;

        assert_eq!(cache.tx()?.entries::<CachedDataRoots>()?, 0);
        assert_eq!(
            crate::cache_database_schema_version(&mut cache.tx()?)?,
            Some(DatabaseVersion::CURRENT as u32)
        );
        Ok(())
    }

    #[test]
    fn test_fresh_db_gets_current_version_stamped() {
        use crate::migration::ensure_db_version_compatible;
        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        let (cache, _cache_dir) = open_test_cache_db();
        ensure_db_version_compatible(&db, &cache).unwrap();
        let version = db
            .view(|tx| crate::database_schema_version(tx).unwrap())
            .unwrap();
        assert_eq!(version, Some(DatabaseVersion::CURRENT as u32));
    }

    #[test]
    fn test_matching_version_passes() {
        use crate::db::IrysDatabaseExt as _;
        use crate::migration::ensure_db_version_compatible;

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
            Ok(())
        })
        .unwrap();
        let (cache, _cache_dir) = open_test_cache_db();
        // Stamp cache as CURRENT so no mismatch.
        cache
            .update_eyre(|tx| {
                crate::set_cache_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                Ok(())
            })
            .unwrap();
        ensure_db_version_compatible(&db, &cache).unwrap();
    }

    #[test]
    fn test_newer_db_version_is_rejected() {
        use crate::db::IrysDatabaseExt as _;
        use crate::metadata::MetadataKey;
        use crate::migration::ensure_db_version_compatible;
        use crate::tables::Metadata;

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        // Write a version higher than CURRENT directly to simulate a newer binary's DB
        let future_version = DatabaseVersion::CURRENT as u32 + 1;
        db.update_eyre(|tx| {
            tx.put::<Metadata>(
                MetadataKey::DBSchemaVersion,
                future_version.to_le_bytes().to_vec(),
            )?;
            Ok(())
        })
        .unwrap();
        let (cache, _cache_dir) = open_test_cache_db();
        let result = ensure_db_version_compatible(&db, &cache);
        assert!(result.is_err());
        let err_msg = result.unwrap_err().to_string();
        assert!(err_msg.contains("newer than this binary supports"));
    }

    #[test]
    fn test_unstamped_db_migrates_to_current() {
        use crate::migration::ensure_db_version_compatible;

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        // No schema version set — simulates a V0 / fresh database.
        // Should stamp V1 then migrate V1 → V2 → V3 → V4 → V5.
        let (cache, _cache_dir) = open_test_cache_db();
        ensure_db_version_compatible(&db, &cache).unwrap();

        let version = db
            .view(|tx| crate::database_schema_version(tx).unwrap())
            .unwrap();
        assert_eq!(version, Some(DatabaseVersion::CURRENT as u32));
    }

    #[test]
    fn test_empty_unstamped_db_stamps_current_directly() {
        use crate::db::IrysDatabaseExt as _;
        use crate::migration::ensure_db_version_compatible;

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        let (cache, _cache_dir) = open_test_cache_db();
        cache
            .update_eyre(|tx| {
                crate::set_cache_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                Ok(())
            })
            .unwrap();

        let consensus_txid_before = db.view(|tx| tx.inner().id()).unwrap().unwrap();
        let cache_txid_before = cache.view(|tx| tx.inner().id()).unwrap().unwrap();

        ensure_db_version_compatible(&db, &cache).unwrap();

        let consensus_txid_after = db.view(|tx| tx.inner().id()).unwrap().unwrap();
        let cache_txid_after = cache.view(|tx| tx.inner().id()).unwrap().unwrap();

        let version = db
            .view(|tx| crate::database_schema_version(tx).unwrap())
            .unwrap();
        assert_eq!(version, Some(DatabaseVersion::CURRENT as u32));
        // Direct stamp performs exactly one write txn on consensus (V4) rather
        // than running V1 -> V2 -> V3 -> V4 (multiple write txns + cache rewrite).
        assert_eq!(consensus_txid_after, consensus_txid_before + 1);
        assert_eq!(cache_txid_after, cache_txid_before);
    }

    #[test]
    fn test_unstamped_db_with_data_is_rejected_without_changes() {
        use crate::db::IrysDatabaseExt as _;
        use crate::migration::ensure_db_version_compatible;

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();

        let legacy_tx_id = H256::random();

        // Write data WITHOUT setting a schema version — simulates mainnet-0.1.x (V0).
        db.update_eyre(|tx| {
            // Insert a block header (existing coverage).
            let header = IrysBlockHeader::default();
            let block_hash = header.block_hash;
            tx.put::<IrysBlockHeaders>(
                block_hash,
                crate::tables::CompactIrysBlockHeader::for_key(header, block_hash)?,
            )?;

            // Insert a legacy-format tx header with promoted_height to exercise
            // the v1→v2 rewrite path.
            let old_header = super::old_structures::DataTransactionHeaderOld::V1(
                super::old_structures::DataTransactionHeaderV1WithPromotedHeight {
                    id: legacy_tx_id,
                    promoted_height: Some(42),
                    ..Default::default()
                },
            );
            tx.put::<super::old_structures::IrysDataTxHeadersOld>(
                legacy_tx_id,
                super::old_structures::CompactTxHeaderOld(old_header),
            )?;
            Ok(())
        })
        .unwrap();

        let (cache, _cache_dir) = open_test_cache_db();
        let consensus_transaction_id_before = db.view(|tx| tx.inner().id()).unwrap().unwrap();
        let cache_transaction_id_before = cache.view(|tx| tx.inner().id()).unwrap().unwrap();

        let error = ensure_db_version_compatible(&db, &cache).unwrap_err();

        assert_eq!(
            error.downcast_ref::<super::DatabaseMigrationError>(),
            Some(&super::DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        assert!(error.to_string().contains("empty data directory"));
        assert_eq!(
            db.view(|tx| crate::database_schema_version(tx).unwrap())
                .unwrap(),
            None
        );
        assert_eq!(
            cache
                .view(|tx| crate::cache_database_schema_version(tx).unwrap())
                .unwrap(),
            None
        );
        assert_eq!(
            db.view(|tx| tx.entries::<super::old_structures::IrysDataTxHeadersOld>())
                .unwrap()
                .unwrap(),
            1
        );
        assert_eq!(
            db.view(|tx| tx.entries::<IrysBlockHeaders>())
                .unwrap()
                .unwrap(),
            1
        );

        let consensus_transaction_id_after = db.view(|tx| tx.inner().id()).unwrap().unwrap();
        let cache_transaction_id_after = cache.view(|tx| tx.inner().id()).unwrap().unwrap();
        assert_eq!(
            consensus_transaction_id_after,
            consensus_transaction_id_before
        );
        assert_eq!(cache_transaction_id_after, cache_transaction_id_before);
    }

    #[test]
    fn test_older_db_version_migrates_forward() {
        use crate::db::IrysDatabaseExt as _;
        use crate::migration::ensure_db_version_compatible;

        let dir = TempDirBuilder::new().build();
        let db = open_or_create_db(
            dir.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        db.update_eyre(|tx| {
            crate::set_database_schema_version(tx, DatabaseVersion::V1)?;
            Ok(())
        })
        .unwrap();
        let (cache, _cache_dir) = open_test_cache_db();
        ensure_db_version_compatible(&db, &cache).unwrap();
        let version = db
            .view(|tx| crate::database_schema_version(tx).unwrap())
            .unwrap();
        assert_eq!(version, Some(DatabaseVersion::CURRENT as u32));
    }

    mod v3_to_v4_tests {
        use super::*;
        use crate::metadata::MetadataKey;
        use crate::migration::ensure_db_version_compatible;
        use crate::tables::{CacheMetadata, CachedDataRoots, ConsensusTables};

        /// Open consensus + cache DB pair for V3→V4 migration tests.
        /// The consensus DB is opened with legacy cache tables included so that
        /// V3 cache data can be seeded before running the migration.
        fn open_v3_pair() -> (
            DatabaseEnv,
            DatabaseEnv,
            irys_testing_utils::utils::tempfile::TempDir,
            irys_testing_utils::utils::tempfile::TempDir,
        ) {
            let c_dir = TempDirBuilder::new().build();
            let k_dir = TempDirBuilder::new().build();
            let mut consensus = open_or_create_db(
                c_dir.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            // Ensure the old cache table named DBs exist in the consensus MDBX file
            // so that V3 test data can be inserted and then read by v3_to_v4::migrate.
            consensus
                .create_and_track_tables_for::<CacheTables>()
                .unwrap();
            consensus
                .create_and_track_tables_for::<
                    crate::migration::legacy_cache_tables::LegacyCacheTables,
                >()
                .unwrap();
            let cache = open_or_create_db(
                k_dir.path(),
                CacheTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            (consensus, cache, c_dir, k_dir)
        }

        /// A V3 node holds data-cache rows in the old layout. No current type
        /// decodes those bytes, so V3→V4 must move them without decoding and
        /// V4→V5 must drop them without decoding. The rows are written raw, in
        /// each table's own key width, and the other tables stay as they were.
        #[test]
        fn v3_rows_in_the_old_layout_are_dropped_without_decoding() -> eyre::Result<()> {
            use crate::db_cache::{
                CachedChunk, CachedChunkIndexEntry, CachedDataRoot, CachedIngressChunkRoot,
            };
            use crate::tables::{
                CachedChunks, CachedChunksIndex, CachedIngressChunkRoots,
                CompactCachedIngressProof, IngressProofs, IrysCommitments,
            };
            use irys_types::{CommitmentTransaction, ConsensusConfig};
            use reth_db_api::table::Decompress;
            use reth_db_api::tables::{RawDupSort, RawKey, RawTable, RawValue};

            /// True when the current value type reads `bytes` without an error or a panic.
            fn decodes<V: Decompress>(bytes: &[u8]) -> bool {
                matches!(std::panic::catch_unwind(|| V::decompress(bytes)), Ok(Ok(_)))
            }

            // A value that no current type decodes stands in for an old-layout
            // row: a flags byte and no fields.
            let old_value = vec![0xFF_u8];
            assert!(!decodes::<CachedDataRoot>(&old_value));
            assert!(!decodes::<CachedChunkIndexEntry>(&old_value));
            assert!(!decodes::<CachedChunk>(&old_value));
            assert!(!decodes::<CachedIngressChunkRoot>(&old_value));
            assert!(!decodes::<CompactCachedIngressProof>(&old_value));
            // A V3 row is keyed by the data root: 32 bytes. The leaf key adds the
            // 20-byte address.
            let data_root_key = vec![5_u8; 32];
            let leaf_key = vec![5_u8; 32 + 20];

            let (consensus, cache, _c, _k) = open_v3_pair();
            let config = ConsensusConfig::testing();
            let commitment_tx =
                CommitmentTransaction::new_stake(&config, irys_types::H256::from([3_u8; 32]));
            {
                let write_tx = consensus.tx_mut()?;
                crate::set_database_schema_version(&write_tx, DatabaseVersion::V3)?;
                put_legacy_commitment(&write_tx, &commitment_tx)?;
                write_tx.put::<RawTable<CachedDataRoots>>(
                    RawKey::from_vec(data_root_key.clone()),
                    RawValue::from_vec(old_value.clone()),
                )?;
                write_tx.put::<RawDupSort<CachedChunksIndex>>(
                    RawKey::from_vec(data_root_key.clone()),
                    RawValue::from_vec(old_value.clone()),
                )?;
                write_tx.put::<RawTable<CachedChunks>>(
                    RawKey::from_vec(data_root_key.clone()),
                    RawValue::from_vec(old_value.clone()),
                )?;
                write_tx.put::<RawDupSort<CachedIngressChunkRoots>>(
                    RawKey::from_vec(leaf_key),
                    RawValue::from_vec(old_value.clone()),
                )?;
                write_tx.put::<RawDupSort<IngressProofs>>(
                    RawKey::from_vec(data_root_key),
                    RawValue::from_vec(old_value),
                )?;
                write_tx.commit()?;
            }

            ensure_db_version_compatible(&consensus, &cache)?;

            assert_eq!(
                crate::database_schema_version(&mut consensus.tx()?)?,
                Some(u32::from(DatabaseVersion::CURRENT))
            );
            assert_eq!(
                crate::cache_database_schema_version(&mut cache.tx()?)?,
                Some(u32::from(DatabaseVersion::CURRENT))
            );
            for tx in [consensus.tx()?, cache.tx()?] {
                assert_eq!(tx.entries::<CachedDataRoots>()?, 0);
                assert_eq!(tx.entries::<CachedChunksIndex>()?, 0);
                assert_eq!(tx.entries::<CachedChunks>()?, 0);
                assert_eq!(tx.entries::<CachedIngressChunkRoots>()?, 0);
                assert_eq!(tx.entries::<IngressProofs>()?, 0);
            }
            let read_tx = consensus.tx()?;
            assert_eq!(
                read_tx
                    .get::<IrysCommitments>(commitment_tx.id())?
                    .map(|stored| stored.into_value(commitment_tx.id()))
                    .transpose()?,
                Some(commitment_tx)
            );
            Ok(())
        }

        #[test]
        fn fresh_install_stamps_both_current() {
            let dir = TempDirBuilder::new().build();
            let consensus = open_or_create_db(
                dir.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            let (cache, _cache_dir) = open_test_cache_db();
            ensure_db_version_compatible(&consensus, &cache).unwrap();

            let cv = consensus
                .view(|tx| crate::database_schema_version(tx).unwrap())
                .unwrap()
                .unwrap();
            let kv = cache
                .view(|tx| crate::cache_database_schema_version(tx).unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(cv, DatabaseVersion::CURRENT as u32);
            assert_eq!(kv, DatabaseVersion::CURRENT as u32);
        }

        /// The V3→V4 step alone, run directly: through
        /// `ensure_db_version_compatible` the V4→V5 step clears the moved rows.
        #[test]
        fn v3_consensus_with_cache_rows_migrates_to_v4() {
            use crate::db_cache::CachedDataRoot;

            let (consensus, cache, _c, _k) = open_v3_pair();

            // Seed consensus as V3 with a cache row.
            consensus
                .update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
                    tx.put::<CachedDataRoots>(
                        irys_types::DataCommitment(irys_types::H256::from([1_u8; 32])),
                        CachedDataRoot::default(),
                    )?;
                    Ok(())
                })
                .unwrap();

            super::super::v3_to_v4::migrate(&consensus, &cache).unwrap();

            // Cache now has the row.
            let key1 = irys_types::DataCommitment(irys_types::H256::from([1_u8; 32]));
            let got = cache
                .view(|tx| tx.get::<CachedDataRoots>(key1))
                .unwrap()
                .unwrap();
            assert!(got.is_some(), "row should have been copied to cache");

            // Consensus cache copy is cleared.
            let consensus_count = consensus
                .view(|tx| tx.entries::<CachedDataRoots>())
                .unwrap()
                .unwrap();
            assert_eq!(
                consensus_count, 0,
                "consensus cache table must be empty after migration"
            );

            // Both stamped V4.
            let cv = consensus
                .view(|tx| crate::database_schema_version(tx).unwrap())
                .unwrap()
                .unwrap();
            let kv = cache
                .view(|tx| crate::cache_database_schema_version(tx).unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(cv, DatabaseVersion::V4 as u32);
            assert_eq!(kv, DatabaseVersion::V4 as u32);
        }

        #[test]
        fn v3_ingress_leaves_are_cleared() {
            use crate::db_cache::{CachedIngressChunkRoot, CachedIngressChunkRootKey};
            use crate::tables::CachedIngressChunkRoots;
            use reth_db::cursor::DbDupCursorRO as _;

            let (consensus, cache, _c, _k) = open_v3_pair();
            let key = CachedIngressChunkRootKey {
                data_commitment: irys_types::DataCommitment(irys_types::H256::from([2_u8; 32])),
                address: irys_types::IrysAddress::from([3_u8; 20]),
            };
            // Two dup values under one key, so the DupSort copy path is exercised.
            let leaves = [
                CachedIngressChunkRoot {
                    tx_offset: 0.into(),
                    signer_chunk_root: irys_types::H256::from([4_u8; 32]),
                },
                CachedIngressChunkRoot {
                    tx_offset: 1.into(),
                    signer_chunk_root: irys_types::H256::from([5_u8; 32]),
                },
            ];

            consensus
                .update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
                    for leaf in leaves {
                        tx.put::<CachedIngressChunkRoots>(key, leaf)?;
                    }
                    Ok(())
                })
                .unwrap();

            super::super::v3_to_v4::migrate(&consensus, &cache).unwrap();

            let migrated = cache
                .view(|tx| {
                    tx.cursor_dup_read::<CachedIngressChunkRoots>()?
                        .walk_dup(Some(key), None)?
                        .map(|row| row.map(|(_, leaf)| leaf))
                        .collect::<Result<Vec<_>, _>>()
                })
                .unwrap()
                .unwrap();
            assert!(migrated.is_empty(), "legacy ingress leaves must be cleared");

            let consensus_count = consensus
                .view(|tx| tx.entries::<CachedIngressChunkRoots>())
                .unwrap()
                .unwrap();
            assert_eq!(
                consensus_count, 0,
                "consensus CachedIngressChunkRoots must be empty after migration"
            );
        }

        #[test]
        fn migration_is_idempotent() {
            use crate::db_cache::CachedDataRoot;

            let (consensus, cache, _c, _k) = open_v3_pair();

            // Seed and run first migration.
            consensus
                .update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
                    tx.put::<CachedDataRoots>(
                        irys_types::DataCommitment(irys_types::H256::from([1_u8; 32])),
                        CachedDataRoot::default(),
                    )?;
                    Ok(())
                })
                .unwrap();
            super::super::v3_to_v4::migrate(&consensus, &cache).unwrap();
            // Run again — must not error and counts must remain stable.
            super::super::v3_to_v4::migrate(&consensus, &cache).unwrap();

            let cache_count = cache
                .view(|tx| tx.entries::<CachedDataRoots>())
                .unwrap()
                .unwrap();
            assert_eq!(cache_count, 1, "idempotent re-run must not duplicate rows");
        }

        #[test]
        fn newer_cache_version_errors() {
            let dir = TempDirBuilder::new().build();
            let consensus = open_or_create_db(
                dir.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            let (cache, _cache_dir) = open_test_cache_db();

            // Stamp the cache with a version newer than CURRENT.
            cache
                .update_eyre(|tx| {
                    tx.put::<CacheMetadata>(
                        MetadataKey::DBSchemaVersion,
                        (DatabaseVersion::CURRENT as u32 + 1).to_le_bytes().to_vec(),
                    )?;
                    Ok(())
                })
                .unwrap();

            let err = ensure_db_version_compatible(&consensus, &cache).unwrap_err();
            assert!(
                err.to_string().contains("Cache database schema version"),
                "error should mention cache DB version: {err}"
            );
        }

        #[test]
        fn current_consensus_with_missing_cache_stamp_is_accepted() {
            use crate::db::IrysDatabaseExt as _;

            let dir = TempDirBuilder::new().build();
            let consensus = open_or_create_db(
                dir.path(),
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            // Stamp consensus CURRENT.
            consensus
                .update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                    Ok(())
                })
                .unwrap();
            // Cache has no stamp (simulates operator deleting cache DB).
            let (cache, _cache_dir) = open_test_cache_db();

            ensure_db_version_compatible(&consensus, &cache).unwrap();

            // Cache should now be stamped CURRENT.
            let kv = cache
                .view(|tx| crate::cache_database_schema_version(tx).unwrap())
                .unwrap()
                .unwrap();
            assert_eq!(kv, DatabaseVersion::CURRENT as u32);
        }

        #[test]
        fn copy_table_resumes_across_small_batches() {
            use crate::db_cache::CachedDataRoot;

            let (consensus, cache, _c, _k) = open_v3_pair();
            let keys: Vec<irys_types::DataCommitment> = (1_u8..=5)
                .map(|b| irys_types::DataCommitment(irys_types::H256::from([b; 32])))
                .collect();
            consensus
                .update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
                    for key in &keys {
                        tx.put::<CachedDataRoots>(*key, CachedDataRoot::default())?;
                    }
                    Ok(())
                })
                .unwrap();

            let copied = super::super::v3_to_v4::copy_table_limited::<CachedDataRoots, _>(
                &consensus,
                &cache,
                2,
                usize::MAX,
                |_| 1,
            )
            .unwrap();
            assert_eq!(copied, 5, "all rows copied across 2-row batches");

            for key in keys {
                let got = cache
                    .view(|tx| tx.get::<CachedDataRoots>(key))
                    .unwrap()
                    .unwrap();
                assert!(got.is_some(), "key {key} should be in cache");
            }
        }

        #[test]
        fn legacy_ingress_roots_are_cleared_idempotently() {
            use crate::db_cache::{CachedIngressChunkRoot, CachedIngressChunkRootKey};
            use crate::tables::CachedIngressChunkRoots;

            let (consensus, cache, _c, _k) = open_v3_pair();
            let key = CachedIngressChunkRootKey {
                data_commitment: irys_types::DataCommitment(irys_types::H256::from([2_u8; 32])),
                address: irys_types::IrysAddress::from([3_u8; 20]),
            };
            let leaves = [
                CachedIngressChunkRoot {
                    tx_offset: 0.into(),
                    signer_chunk_root: irys_types::H256::from([4_u8; 32]),
                },
                CachedIngressChunkRoot {
                    tx_offset: 1.into(),
                    signer_chunk_root: irys_types::H256::from([5_u8; 32]),
                },
            ];
            consensus
                .update_eyre(|tx| {
                    crate::set_database_schema_version(tx, DatabaseVersion::V3)?;
                    for leaf in leaves {
                        tx.put::<CachedIngressChunkRoots>(key, leaf)?;
                    }
                    Ok(())
                })
                .unwrap();

            super::super::v3_to_v4::migrate(&consensus, &cache).unwrap();
            super::super::v3_to_v4::migrate(&consensus, &cache).unwrap();

            let cache_count = cache
                .view(|tx| tx.entries::<CachedIngressChunkRoots>())
                .unwrap()
                .unwrap();
            assert_eq!(cache_count, 0);
        }

        #[test]
        fn table_open_error_matches_not_found_only() {
            use reth_db::mdbx::Error as MdbxError;

            let not_found = eyre::Error::from(DatabaseError::Open(MdbxError::NotFound.into()));
            assert!(super::super::v3_to_v4::is_table_open_error(&not_found));

            let other_open = eyre::Error::from(DatabaseError::Open(MdbxError::Invalid.into()));
            assert!(!super::super::v3_to_v4::is_table_open_error(&other_open));

            let decode = eyre::Error::from(DatabaseError::Decode);
            assert!(!super::super::v3_to_v4::is_table_open_error(&decode));
        }

        #[test]
        fn unstamped_consensus_with_legacy_cache_rows_migrates_before_v5_clear() {
            use crate::db_cache::{CachedIngressChunkRoot, CachedIngressChunkRootKey};
            use crate::migration::legacy_cache_tables::CachedIngressLeaves;

            let (consensus, cache, _c, _k) = open_v3_pair();
            let key = CachedIngressChunkRootKey {
                data_commitment: irys_types::DataCommitment(irys_types::H256::from([9_u8; 32])),
                address: irys_types::IrysAddress::from([8_u8; 20]),
            };
            let leaf = CachedIngressChunkRoot {
                tx_offset: 0.into(),
                signer_chunk_root: irys_types::H256::from([7_u8; 32]),
            };
            // Leave consensus unstamped with empty consensus tables, but seed one
            // legacy cache row in the consensus env.
            consensus
                .update_eyre(|tx| {
                    tx.put::<CachedIngressLeaves>(key, leaf)?;
                    Ok(())
                })
                .unwrap();

            assert!(
                !super::super::is_consensus_db_empty(&consensus).unwrap(),
                "legacy cache rows in consensus env must prevent skipping V0→V4 migration"
            );

            ensure_db_version_compatible(&consensus, &cache).unwrap();

            let cache_count = cache
                .view(|tx| tx.entries::<crate::tables::CachedIngressChunkRoots>())
                .unwrap()
                .unwrap();
            assert_eq!(
                cache_count, 0,
                "the removed legacy leaf table must not populate the compact-root cache"
            );
            let remaining = consensus
                .view(|tx| tx.entries::<CachedIngressLeaves>())
                .unwrap()
                .unwrap();
            assert_eq!(remaining, 0, "consensus env cache table must be cleared");
            let consensus_version = consensus
                .view(|tx| crate::database_schema_version(tx).unwrap())
                .unwrap();
            let cache_version = cache
                .view(|tx| crate::cache_database_schema_version(tx).unwrap())
                .unwrap();
            assert_eq!(consensus_version, Some(DatabaseVersion::CURRENT as u32));
            assert_eq!(cache_version, Some(DatabaseVersion::CURRENT as u32));
        }
    }
}
