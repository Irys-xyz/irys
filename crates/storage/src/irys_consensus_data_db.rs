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
/// A missing `mdbx.dat` is a new store. A V5 or V6 stamp with any data
/// transaction header is refused: those bytes are not rewritten. An older
/// stamp is also refused when a raw header still carries a version-1 ingress
/// proof, before the caller creates the cache env. The same checks run again
/// under the writer lock.
fn refuse_populated_legacy_headers(path: &Path) -> eyre::Result<()> {
    if !path.join("mdbx.dat").is_file() {
        return Ok(());
    }
    let env = DatabaseEnv::open(
        path,
        DatabaseEnvKind::RO,
        DatabaseArguments::new(ClientVersion::default())
            .with_log_level(None)
            .with_exclusive(Some(false)),
    )?;
    let mut tx = env.tx()?;
    let raw = irys_database::database_schema_version(&mut tx)?;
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
