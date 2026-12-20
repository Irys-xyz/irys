//! Frozen rows from the release block and commitment writers.
//! This tree reads them. It does not generate them.

use crate::db::IrysDatabaseExt as _;
use crate::reth_db::DatabaseEnv;
use crate::reth_db::transaction::DbTxMut as _;
use crate::tables::{IrysBlockHeaders, IrysCommitments, IrysPoAChunks};
use irys_types::DatabaseVersion;
use reth_db_api::tables::{RawKey, RawTable, RawValue};

pub fn json() -> &'static str {
    include_str!("testdata/mainnet_502_rows.json")
}

/// Stamp a V4 consensus store and write release header, chunk, and commitment rows.
///
/// `headers` is `(raw key bytes, header bytes, chunk bytes)`.
/// `commitments` is `(raw key bytes, commitment bytes)`.
pub fn put_v4_rows(
    consensus: &DatabaseEnv,
    cache: &DatabaseEnv,
    headers: &[(Vec<u8>, Vec<u8>, Vec<u8>)],
    commitments: &[(Vec<u8>, Vec<u8>)],
) -> eyre::Result<()> {
    consensus.update_eyre(|tx| {
        for (key, value, chunk) in headers {
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::from_vec(key.clone()),
                RawValue::from_vec(value.clone()),
            )?;
            tx.put::<RawTable<IrysPoAChunks>>(
                RawKey::from_vec(key.clone()),
                RawValue::from_vec(chunk.clone()),
            )?;
        }
        for (key, value) in commitments {
            tx.put::<RawTable<IrysCommitments>>(
                RawKey::from_vec(key.clone()),
                RawValue::from_vec(value.clone()),
            )?;
        }
        crate::set_database_schema_version(tx, DatabaseVersion::V4)?;
        Ok(())
    })?;
    cache.update_eyre(|tx| {
        crate::set_cache_database_schema_version(tx, DatabaseVersion::V4)?;
        Ok(())
    })?;
    Ok(())
}
