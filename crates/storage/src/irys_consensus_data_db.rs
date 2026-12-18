use irys_database::open_or_create_db;
use irys_database::tables::{CacheTables, ConsensusTables, IrysDataTxHeaders};
use reth_db::mdbx::DatabaseArguments;
use reth_db::transaction::DbTx as _;
use reth_db::{ClientVersion, Database as _, DatabaseEnv, DatabaseEnvKind};
use std::path::Path;

// Only the test-gated convenience fns below need these; keep them out of
// production builds where those fns are `cfg`-compiled away (avoids unused-import).
#[cfg(any(test, feature = "test-utils"))]
use irys_database::IrysDatabaseArgs as _;
#[cfg(any(test, feature = "test-utils"))]
use irys_types::DbSyncMode;

/// Test-oriented convenience for the sync-mode-only case. It caps the geometry to
/// [`irys_types::TEST_DB_GEOMETRY_MAX_SIZE`] so the many concurrent unit-test
/// consensus DBs don't each reserve reth's large default map and exhaust the
/// process's virtual address space. **Production** opens the consensus DB via
/// [`irys_database::consensus_db_args`] + [`open_or_create_irys_consensus_data_db_with_args`]
/// (the node in `chain.rs` and the CLI both do), which honors the configured
/// `geometry_max_size`.
///
/// Gated to test builds (`cfg(test)`) and the `test-utils` feature so a production
/// call site — which would silently inherit the tiny test geometry cap — is a
/// compile error rather than a latent consensus-DB-sizing bug.
#[cfg(any(test, feature = "test-utils"))]
pub fn open_or_create_irys_consensus_data_db(
    path: impl AsRef<Path>,
    sync_mode: DbSyncMode,
) -> eyre::Result<DatabaseEnv> {
    open_or_create_irys_consensus_data_db_with_args(
        path,
        DatabaseArguments::irys_default(sync_mode)?
            .with_geometry_max_size(Some(irys_types::TEST_DB_GEOMETRY_MAX_SIZE)),
    )
}

/// Like [`open_or_create_irys_consensus_data_db`] but the caller supplies fully-
/// built [`DatabaseArguments`] (sync mode, geometry, etc.) — typically via
/// [`irys_database::consensus_db_args`] — so DB tuning lives in one place instead
/// of being threaded through as individual parameters.
pub fn open_or_create_irys_consensus_data_db_with_args(
    path: impl AsRef<Path>,
    args: DatabaseArguments,
) -> eyre::Result<DatabaseEnv> {
    let path = path.as_ref();
    // Before this open, and before the caller creates the cache env. The same
    // refusal still runs under the writer lock.
    refuse_populated_legacy_headers(path)?;
    open_or_create_db(path, ConsensusTables::ALL, args)
}

/// Read-only stamp check boot runs, when a consensus store is already on disk.
///
/// A missing `mdbx.dat` is a new store. A read-only open that needs MDBX
/// recovery, or an empty env whose first init was interrupted before any named
/// table existed, is left for the writable open. A V5 or V6 stamp with any data
/// transaction header is refused: those bytes are not rewritten. An older
/// stamp is also refused when a raw header still carries a version-1 ingress
/// proof, before the caller creates the cache env. The same checks run again
/// under the writer lock.
fn refuse_populated_legacy_headers(path: &Path) -> eyre::Result<()> {
    if !path.join("mdbx.dat").is_file() {
        return Ok(());
    }
    let env = match DatabaseEnv::open(
        path,
        DatabaseEnvKind::RO,
        DatabaseArguments::new(ClientVersion::default())
            .with_log_level(None)
            .with_exclusive(Some(false)),
    ) {
        Ok(env) => env,
        Err(err) if is_wanna_recovery(&err) => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let mut tx = match env.tx() {
        Ok(tx) => tx,
        Err(err) if is_wanna_recovery(&err) => return Ok(()),
        Err(err) => return Err(err.into()),
    };
    let raw = match irys_database::database_schema_version(&mut tx) {
        Ok(raw) => raw,
        Err(err) if is_wanna_recovery(&err) => return Ok(()),
        Err(err) if is_missing_named_table(&err) => {
            drop(tx);
            // No metadata table. Skip only when every named table is absent or
            // empty. A row without the stamp is still refused.
            if named_tables_are_empty(&env)? {
                return Ok(());
            }
            return Err(err.into());
        }
        Err(err) => return Err(err.into()),
    };
    let stored = match raw {
        Some(raw) => Some(irys_types::DatabaseVersion::from_u32(raw).ok_or_else(|| {
            eyre::eyre!(
                "Consensus database schema version {} is newer than this binary supports \
                 (version {}). Use the newer binary or restore from backup.",
                raw,
                irys_types::DatabaseVersion::CURRENT
            )
        })?),
        None => None,
    };
    let has_data_transactions = tx.entries::<IrysDataTxHeaders>()? != 0;
    drop(tx);

    if stored.is_none_or(|version| version < irys_types::DatabaseVersion::V5)
        && has_data_transactions
    {
        return Err(
            irys_database::migration::DatabaseMigrationError::DataTransactionsBeforeDataTreeV2
                .into(),
        );
    }
    if matches!(
        stored,
        Some(irys_types::DatabaseVersion::V5 | irys_types::DatabaseVersion::V6)
    ) && has_data_transactions
    {
        return Err(
            irys_database::migration::DatabaseMigrationError::DataTransactionsBeforeCurrentHeader
                .into(),
        );
    }
    // Same gate as the writer-lock check. V6 was stamped only after this scan.
    if stored.is_none_or(|version| version < irys_types::DatabaseVersion::V6)
        && irys_database::migration::database_contains_v5_ingress_proofs(&env)?
    {
        return Err(
            irys_database::migration::DatabaseMigrationError::BlockHeadersWithIngressProofV1.into(),
        );
    }
    Ok(())
}

/// `MDBX_WANNA_RECOVERY` wrapped by reth. A read-only open cannot repair the
/// store, so the caller continues to the writable open.
fn is_wanna_recovery(err: &reth_db::DatabaseError) -> bool {
    database_error_code(err) == Some(reth_db::mdbx::Error::WannaRecovery.to_err_code())
}

/// Missing DBI. `database_schema_version` returns this when `Metadata` was never
/// created. A missing key inside an existing table is `Ok(None)`, not this error.
fn is_missing_named_table(err: &reth_db::DatabaseError) -> bool {
    database_error_code(err) == Some(reth_db::mdbx::Error::NotFound.to_err_code())
}

fn database_error_code(err: &reth_db::DatabaseError) -> Option<i32> {
    match err {
        reth_db::DatabaseError::Open(info)
        | reth_db::DatabaseError::InitTx(info)
        | reth_db::DatabaseError::Read(info) => Some(info.code),
        _ => None,
    }
}

/// `true` when every consensus table, cache table, and the legacy ingress-leaves
/// table is absent or has no rows. Same emptiness rule as migration.
fn named_tables_are_empty(env: &DatabaseEnv) -> eyre::Result<bool> {
    use reth_db::mdbx::Error as MdbxError;

    env.view(|tx| -> eyre::Result<bool> {
        for name in ConsensusTables::ALL
            .iter()
            .map(ConsensusTables::name)
            .chain(CacheTables::ALL.iter().map(CacheTables::name))
            .chain(std::iter::once("CachedIngressLeaves"))
        {
            let table_db = match tx.inner().open_db(Some(name)) {
                Ok(db) => db,
                Err(MdbxError::NotFound) => continue,
                Err(err) => return Err(eyre::eyre!("open table {name}: {err}")),
            };
            let stats = tx
                .inner()
                .db_stat(table_db.dbi())
                .map_err(|err| eyre::eyre!("stat table {name}: {err}"))?;
            if stats.entries() > 0 {
                return Ok(false);
            }
        }
        Ok(true)
    })?
}

/// Test-oriented convenience for opening the cache-side MDBX environment, with the
/// same [`irys_types::TEST_DB_GEOMETRY_MAX_SIZE`] cap as
/// [`open_or_create_irys_consensus_data_db`]. **Production** opens the cache DB via
/// [`irys_database::cache_db_args`] + [`open_or_create_irys_cache_data_db_with_args`],
/// which honors the configured `cache_sync_mode` and `geometry_max_size`.
///
/// Uses the wider growth/shrink geometry from `DatabaseArguments::irys_cache`
/// because the cache tables churn in large batches during pruning.
#[cfg(any(test, feature = "test-utils"))]
pub fn open_or_create_irys_cache_data_db(
    path: impl AsRef<Path>,
    sync_mode: DbSyncMode,
) -> eyre::Result<DatabaseEnv> {
    open_or_create_irys_cache_data_db_with_args(
        path,
        DatabaseArguments::irys_cache(sync_mode)?
            .with_geometry_max_size(Some(irys_types::TEST_DB_GEOMETRY_MAX_SIZE)),
    )
}

/// Like [`open_or_create_irys_cache_data_db`] but the caller supplies fully-built
/// [`DatabaseArguments`] — typically via [`irys_database::cache_db_args`].
pub fn open_or_create_irys_cache_data_db_with_args(
    path: impl AsRef<Path>,
    args: DatabaseArguments,
) -> eyre::Result<DatabaseEnv> {
    open_or_create_db(path, CacheTables::ALL, args)
}

#[cfg(test)]
mod tests {
    use super::{
        ClientVersion, DatabaseArguments, DatabaseEnv, DatabaseEnvKind,
        open_or_create_irys_consensus_data_db_with_args,
    };
    use irys_database::IrysDatabaseArgs as _;
    use irys_testing_utils::utils::TempDirBuilder;

    #[test]
    fn empty_env_without_named_tables_still_opens() {
        let dir = TempDirBuilder::new().build();
        let path = dir.path();
        let env = DatabaseEnv::open(
            path,
            DatabaseEnvKind::RW,
            DatabaseArguments::new(ClientVersion::default())
                .with_log_level(None)
                .with_exclusive(Some(false))
                .with_geometry_max_size(Some(irys_types::TEST_DB_GEOMETRY_MAX_SIZE)),
        )
        .expect("create an env with no named tables");
        drop(env);
        assert!(path.join("mdbx.dat").is_file());

        open_or_create_irys_consensus_data_db_with_args(
            path,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("an empty store with no named tables must open");
    }

    #[test]
    fn wanna_recovery_maps_and_corruption_does_not() {
        use reth_db::DatabaseError;
        use reth_db::mdbx::Error as MdbxError;

        let recovery = DatabaseError::Open(MdbxError::WannaRecovery.into());
        let corrupted = DatabaseError::Open(MdbxError::Corrupted.into());
        assert!(super::is_wanna_recovery(&recovery));
        assert!(!super::is_wanna_recovery(&corrupted));
    }

    #[test]
    fn rows_without_a_metadata_table_are_still_refused() {
        use reth_db::Database as _;

        let dir = TempDirBuilder::new().build();
        let path = dir.path();
        let env = DatabaseEnv::open(
            path,
            DatabaseEnvKind::RW,
            DatabaseArguments::new(ClientVersion::default())
                .with_log_level(None)
                .with_exclusive(Some(false))
                .with_geometry_max_size(Some(irys_types::TEST_DB_GEOMETRY_MAX_SIZE)),
        )
        .expect("create an env with no named tables");
        env.update(|tx| {
            let db = tx
                .inner()
                .create_db(
                    Some("IrysBlockHeaders"),
                    reth_db::mdbx::DatabaseFlags::empty(),
                )
                .map_err(|err| eyre::eyre!("create table: {err}"))?;
            tx.inner()
                .put(db.dbi(), b"k", b"v", reth_db::mdbx::WriteFlags::empty())
                .map_err(|err| eyre::eyre!("put row: {err}"))?;
            Ok::<(), eyre::Report>(())
        })
        .expect("write txn")
        .expect("seed one block-header row");
        drop(env);

        let err = open_or_create_irys_consensus_data_db_with_args(
            path,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect_err("a named table with a row and no metadata table must be refused");
        assert!(
            err.downcast_ref::<reth_db::DatabaseError>().is_some(),
            "got: {err}"
        );
    }
}
