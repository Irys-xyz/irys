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

fn check_read_only_stamp(label: &str, version: Option<u32>) -> eyre::Result<()> {
    let current = u32::from(irys_types::DatabaseVersion::CURRENT);
    match version {
        Some(v) if v == current || v == u32::from(irys_types::DatabaseVersion::V7) => Ok(()),
        Some(v) if v > current => eyre::bail!(
            "{label} database schema version {v} is newer than this binary supports (version {current})."
        ),
        Some(v) => eyre::bail!(
            "{label} database schema version {v} needs migration before read-only inspection."
        ),
        None => eyre::bail!("{label} database has no schema stamp."),
    }
}

/// Opens a consensus MDBX environment read-only after an O(1) schema-stamp
/// check. Does not scan tables, so post-mortem inspection still works on
/// corrupt databases.
pub fn open_debug_consensus(path: &std::path::Path) -> eyre::Result<DatabaseEnv> {
    let env = open_ro(path)?;
    let version = env.view(irys_database::database_schema_version)??;
    check_read_only_stamp("Consensus", version)?;
    Ok(env)
}

fn open_debug_cache(path: &std::path::Path) -> eyre::Result<DatabaseEnv> {
    let env = open_ro(path)?;
    let version = env.view(irys_database::cache_database_schema_version)??;
    check_read_only_stamp("Cache", version)?;
    Ok(env)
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
    fn corrupt_v7_and_v8_debug_dbs_open_with_stamp_check_only() {
        use irys_database::reth_db::tables::{RawKey, RawTable, RawValue};
        use irys_database::tables::IrysBlockHeaders;
        use irys_types::{DatabaseVersion, H256};

        for version in [DatabaseVersion::V7, DatabaseVersion::CURRENT] {
            let root = TempDirBuilder::new().build();
            let db_path = root.path().join("consensus");
            let db = open_or_create_db(
                &db_path,
                ConsensusTables::ALL,
                DatabaseArguments::irys_testing().expect("testing args"),
            )
            .expect("create db");
            db.update(|tx| -> eyre::Result<()> {
                irys_database::set_database_schema_version(tx, version)?;
                tx.put::<RawTable<IrysBlockHeaders>>(
                    RawKey::new(H256::repeat_byte(0xAA)),
                    RawValue::from_vec(vec![0xFF, 0x00]),
                )?;
                Ok(())
            })
            .expect("seed outer")
            .expect("seed inner");
            drop(db);

            let _env = open_debug_consensus(&db_path)
                .expect("debug open must not refuse a corrupt row on a readable stamp");
        }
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
