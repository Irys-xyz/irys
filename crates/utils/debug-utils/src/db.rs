use irys_database::reth_db::mdbx::DatabaseArguments;
use irys_database::{
    IrysDatabaseArgs as _, commitment_tx_by_txid, open_or_create_db,
    reth_db::{Database as _, DatabaseEnv},
    tables::{CacheTables, ConsensusTables, IngressProofs, IrysDataTxHeaders},
    walk_all,
};
use irys_types::DbSyncMode;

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
/// from the legacy `IrysTables`.
pub fn load_db() -> (DatabaseEnv, DatabaseEnv) {
    let base = "/workspaces/irys-rs/.irys/1";
    let consensus = open_or_create_db(
        format!("{base}/irys_consensus_data"),
        ConsensusTables::ALL,
        DatabaseArguments::irys_default(DbSyncMode::Durable).unwrap(),
    )
    .unwrap();
    let cache = open_or_create_db(
        format!("{base}/irys_cache_data"),
        CacheTables::ALL,
        DatabaseArguments::irys_default(DbSyncMode::Durable).unwrap(),
    )
    .unwrap();
    (consensus, cache)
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

        Arc::new(DatabaseEnv::open(
            &db_path,
            DatabaseEnvKind::RO,
            irys_database::reth_db::mdbx::DatabaseArguments::new(default_client_version())
                .with_log_level(None)
                .with_exclusive(Some(false)),
        )?)
    };

    let tx = db.tx()?;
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
