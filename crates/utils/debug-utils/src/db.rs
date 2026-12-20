use irys_database::reth_db::mdbx::{DatabaseArguments, MaxReadTransactionDuration};
use irys_database::{
    commitment_tx_by_txid,
    reth_db::{Database as _, DatabaseEnv},
    tables::{IngressProofs, IrysDataTxHeaders},
    walk_all,
};

use irys_database::reth_db::DatabaseEnvKind;
use irys_types::NodeConfig;
use reth_node_core::version::default_client_version;
use std::{path::PathBuf, sync::Arc};
use tracing::level_filters::LevelFilter;
use tracing_error::ErrorLayer;
use tracing_subscriber::util::SubscriberInitExt as _;
use tracing_subscriber::{EnvFilter, Layer as _, Registry, layer::SubscriberExt as _};

/// Opens the consensus and cache MDBX envs for ad-hoc debugging.
///
/// The V3→V4 split moved cache-only tables (e.g. `IngressProofs`) into a
/// separate env, so a single handle no longer covers everything readable
/// from the legacy `IrysTables`. The open is read-only and does not create
/// a database or run a migration.
pub fn load_db() -> (DatabaseEnv, DatabaseEnv) {
    let base = "/workspaces/irys-rs/.irys/1";
    let consensus =
        open_debug_consensus(std::path::Path::new(&format!("{base}/irys_consensus_data"))).unwrap();
    let cache = open_debug_cache(std::path::Path::new(&format!("{base}/irys_cache_data"))).unwrap();
    (consensus, cache)
}

fn debug_open_arguments() -> DatabaseArguments {
    DatabaseArguments::new(default_client_version())
        .with_max_read_transaction_duration(Some(MaxReadTransactionDuration::Unbounded))
        .with_log_level(None)
        .with_exclusive(Some(false))
}

fn open_ro(path: &std::path::Path) -> eyre::Result<DatabaseEnv> {
    use eyre::WrapErr as _;

    DatabaseEnv::open(path, DatabaseEnvKind::RO, debug_open_arguments())
        .wrap_err_with(|| format!("open read-only database at {}", path.display()))
}

fn open_debug_consensus(path: &std::path::Path) -> eyre::Result<DatabaseEnv> {
    let env = open_ro(path)?;
    require_debug_consensus(&env)?;
    Ok(env)
}

fn open_debug_cache(path: &std::path::Path) -> eyre::Result<DatabaseEnv> {
    use irys_database::reth_db::Database as _;
    use irys_types::DatabaseVersion;

    let env = open_ro(path)?;
    let current = u32::from(DatabaseVersion::CURRENT);
    let version = env.view(irys_database::cache_database_schema_version)??;
    match version {
        Some(version) if version == current => {}
        Some(version) if version == u32::from(DatabaseVersion::V7) => {
            irys_database::migration::scan_v7_cache_rows(&env)?;
        }
        Some(version) if version > current => {
            eyre::bail!(
                "Cache database schema version {version} is newer than this binary supports (version {current}). Use the newer binary or restore from backup."
            );
        }
        Some(version) => {
            eyre::bail!(
                "Cache database schema version {version} needs migration. Open the database read-write before this command."
            );
        }
        None => {
            eyre::bail!(
                "Cache database has no schema stamp. Open the database read-write before this command."
            );
        }
    }
    Ok(env)
}

fn require_debug_consensus(env: &DatabaseEnv) -> eyre::Result<()> {
    use irys_database::reth_db::Database as _;
    use irys_types::DatabaseVersion;

    irys_database::migration::refuse_unbootable_consensus(env)?;
    let current = u32::from(DatabaseVersion::CURRENT);
    let version = env.view(irys_database::database_schema_version)??;
    match version {
        Some(version) if version == current || version == u32::from(DatabaseVersion::V7) => Ok(()),
        Some(version) => eyre::bail!(
            "Consensus database schema version {version} needs migration. Open the database read-write before this command."
        ),
        None => eyre::bail!(
            "Consensus database has no schema stamp. Open the database read-write before this command."
        ),
    }
}

fn _promotion_debug() -> eyre::Result<()> {
    let (consensus, cache) = load_db();
    let cache_tx = cache.tx()?;
    let ingress_proofs = walk_all::<IngressProofs, _>(&cache_tx)?;
    dbg!(ingress_proofs);
    let consensus_tx = consensus.tx()?;
    let storage_transactions = walk_all::<IrysDataTxHeaders, _>(&consensus_tx)?;
    let storage_transactions: Vec<_> = storage_transactions
        .into_iter()
        .map(|(id, row)| row.into_value(id).map(|header| (id, header)))
        .collect::<Result<Vec<_>, _>>()?;
    dbg!(storage_transactions);

    Ok(())
}

fn _check_db_for_commitments() -> eyre::Result<()> {
    use irys_database::reth_db::Database as _;
    use irys_database::reth_db::cursor::DbCursorRO as _;
    use irys_database::reth_db::transaction::DbTx as _;

    let subscriber = Registry::default();
    let filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env_lossy();

    let output_layer = tracing_subscriber::fmt::layer()
        .with_line_number(true)
        .with_ansi(true)
        .with_file(true)
        .with_writer(std::io::stdout);

    let subscriber = subscriber
        .with(filter)
        .with(ErrorLayer::default())
        .with(output_layer.boxed());

    subscriber.init();

    let db = {
        let config_path = std::env::var("CONFIG")
            .unwrap_or_else(|_| "./config.toml".to_owned())
            .parse::<PathBuf>()
            .expect("file path to be valid");
        let config = match std::fs::read_to_string(&config_path) {
            // Render toml's own error: it carries the line, the offending source
            // line, and any guidance a hand-written Deserialize adds (`node_mode`
            // migration, for one). Returned rather than panicked: a config the
            // operator supplied but got wrong is this tool's own error to report.
            Ok(contents) => toml::from_str::<NodeConfig>(&contents).map_err(|err| {
                eyre::eyre!(
                    "Invalid config file at {}:\n{err}\nHave you followed the setup steps in SETUP.md?",
                    config_path.display()
                )
            })?,
            // No config at all is the expected local-debugging case, not an error.
            Err(err) => {
                tracing::warn!(
                    custom.error = ?err,
                    "config file not provided, defaulting to testnet config"
                );
                NodeConfig::testnet()
            }
        };

        // open the Irys database
        let db_path = config.irys_consensus_data_dir();
        Arc::new(open_debug_consensus(&db_path)?)
    };

    let mut tx = db.tx()?;
    tx.disable_long_read_transaction_safety();
    let mut read_cursor = tx.cursor_read::<irys_database::tables::IrysBlockHeaders>()?;
    let mut walker = read_cursor.walk(None)?;
    while let Some((hash, row)) = walker.next().transpose()? {
        let header = row.into_value(hash)?;
        if header.height % 1000 == 0 {
            tracing::debug!("Processed block {}", &header.height)
        };

        let ledger =
            match header.system_ledgers.iter().find(|tx_ledger| {
                tx_ledger.ledger_id == irys_types::SystemLedger::Commitment as u32
            }) {
                Some(ledger) => ledger,
                None => continue,
            };

        for id in ledger.tx_ids.0.iter() {
            let tx = commitment_tx_by_txid(&tx, id)?.unwrap();
            tracing::debug!("got commitment {:#?} in block {}", &tx, &header.height);
        }

        if !ledger.tx_ids.is_empty() {
            tracing::debug!(
                "block {} {} has commitment txs {:?}",
                &header.height,
                &hash,
                &ledger.tx_ids
            );
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::open_debug_consensus;
    use irys_database::reth_db::Database as _;
    use irys_database::reth_db::mdbx::DatabaseArguments;
    use irys_database::reth_db::transaction::{DbTx as _, DbTxMut as _};
    use irys_database::tables::{ConsensusTables, Metadata};
    use irys_database::{IrysDatabaseArgs as _, metadata::MetadataKey, open_or_create_db};
    use irys_testing_utils::utils::TempDirBuilder;
    use std::collections::BTreeSet;
    use std::path::Path;

    fn file_names(root: &Path) -> BTreeSet<std::path::PathBuf> {
        fn walk(dir: &Path, root: &Path, names: &mut BTreeSet<std::path::PathBuf>) {
            for entry in std::fs::read_dir(dir).expect("read dir") {
                let path = entry.expect("entry").path();
                if path.is_dir() {
                    walk(&path, root, names);
                } else if path.file_name().is_some_and(|name| name != "lock") {
                    names.insert(path.strip_prefix(root).expect("prefix").to_path_buf());
                }
            }
        }
        let mut names = BTreeSet::new();
        walk(root, root, &mut names);
        names
    }

    #[test]
    fn delayed_v7_cache_scan_under_a_short_timeout_still_opens() {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::reth_db::mdbx::MaxReadTransactionDuration;
        use irys_database::tables::CacheTables;
        use irys_types::DatabaseVersion;
        use std::time::{Duration, Instant};

        const TIMEOUT: Duration = Duration::from_millis(200);
        let root = TempDirBuilder::new().build();
        let cache_path = root.path().join("cache");
        let cache = open_or_create_db(
            &cache_path,
            CacheTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("create cache");
        cache
            .update_eyre(|tx| {
                irys_database::set_cache_database_schema_version(tx, DatabaseVersion::V7)?;
                Ok(())
            })
            .expect("stamp V7");
        drop(cache);

        let limited = open_or_create_db(
            &cache_path,
            CacheTables::ALL,
            DatabaseArguments::irys_testing()
                .expect("testing args")
                .with_max_read_transaction_duration(Some(MaxReadTransactionDuration::Set(TIMEOUT))),
        )
        .expect("reopen with a short read limit");
        let limited_scan = limited.view_eyre(|tx| {
            std::thread::sleep(TIMEOUT + Duration::from_millis(300));
            irys_database::migration::validate_v7_cache_rows(tx)
        });
        assert!(
            limited_scan.is_err(),
            "a short read limit must stop a delayed cache scan"
        );

        irys_database::migration::set_full_scan_delay_for_test(
            TIMEOUT + Duration::from_millis(300),
        );
        let started = Instant::now();
        irys_database::migration::scan_v7_cache_rows(&limited)
            .expect("the production scan disables the short read limit");
        assert!(
            started.elapsed() >= TIMEOUT,
            "the production scan must run the delayed read on the limited env"
        );

        assert!(
            format!("{:?}", super::debug_open_arguments()).contains("Unbounded"),
            "the debug open must not set a read duration"
        );
    }

    #[test]
    fn future_stamp_on_an_empty_debug_db_changes_nothing() {
        let root = TempDirBuilder::new().build();
        let db_path = root.path().join("consensus");
        let missing = root.path().join("missing");
        let db = open_or_create_db(
            &db_path,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("create empty debug db");
        db.update(|tx| {
            tx.put::<Metadata>(MetadataKey::DBSchemaVersion, 9_u32.to_le_bytes().to_vec())
        })
        .expect("stamp txn")
        .expect("stamp 9");
        drop(db);

        let files_before = file_names(root.path());
        let error = open_debug_consensus(&db_path).expect_err("a future stamp is refused");
        assert!(error.to_string().contains("newer"), "{error}");
        let missing_open = open_debug_consensus(&missing).expect_err("missing path");
        assert!(
            missing_open.to_string().contains("read-only"),
            "{missing_open}"
        );
        assert!(!missing.exists());
        assert_eq!(file_names(root.path()), files_before);

        let db = open_or_create_db(
            &db_path,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("reopen");
        let stamp = db
            .view(|tx| tx.get::<Metadata>(MetadataKey::DBSchemaVersion))
            .expect("read txn")
            .expect("read stamp")
            .expect("stamp row");
        assert_eq!(stamp, 9_u32.to_le_bytes().to_vec());
    }
}
