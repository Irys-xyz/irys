use crate::cli_args::timestamp_millis_to_secs;
use eyre::{Context as _, bail};
use irys_types::chainspec::irys_chain_spec;
use irys_types::{Config, H256, NodeConfig};
use reth_node_core::version::default_client_version;
use reth_node_types::NodeTypesWithDBAdapter;
use reth_provider::{ProviderFactory, providers::StaticFileProvider};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use irys_database::reth_db::{DatabaseEnv, DatabaseEnvKind};

/// Load NodeConfig from the CONFIG env var (default "config.toml").
///
/// This is separate from `irys_chain::utils::load_config` because CLI
/// database utilities (reth provider, irys DB init) need only the NodeConfig
/// and cannot depend on the full irys_chain config loading pipeline.
fn load_node_config_from_env() -> eyre::Result<NodeConfig> {
    let config_path: PathBuf = std::env::var("CONFIG")
        .unwrap_or_else(|_| "config.toml".to_owned())
        .into();

    let content = std::fs::read_to_string(&config_path).map_err(|e| {
        eyre::eyre!(
            "config file {:?} not found or unreadable: {e}. \
             Set CONFIG env var or create config.toml.",
            config_path
        )
    })?;
    toml::from_str::<NodeConfig>(&content)
        .map_err(|e| eyre::eyre!("failed to parse config file {:?}: {e}", config_path))
}

pub(crate) fn import_genesis_to_db(genesis_dir: &Path, config: &Config) -> eyre::Result<()> {
    use irys_chain::genesis_builder::validate_genesis_commitments;
    use irys_chain::genesis_utilities::{
        load_genesis_block_from_disk, load_genesis_commitments_from_disk,
        save_genesis_block_to_disk, save_genesis_commitments_to_disk,
    };
    use irys_database::database;
    use irys_database::reth_db::Database as _;
    use irys_database::reth_db::transaction::DbTx as _;
    use irys_database::scoped_tx::{Consensus, begin_scoped_rw};
    use irys_domain::BlockIndex;
    use irys_types::{BlockBody, SealedBlock};

    let genesis_block = load_genesis_block_from_disk(genesis_dir)
        .wrap_err_with(|| format!("loading genesis block from {:?}", genesis_dir))?;
    irys_chain::genesis_utilities::ensure_genesis_header_version(&genesis_block)?;
    let commitments = load_genesis_commitments_from_disk(genesis_dir)
        .wrap_err_with(|| format!("loading genesis commitments from {:?}", genesis_dir))?;

    if !genesis_block.is_signature_valid(config.consensus.chain_id) {
        bail!(
            "Genesis block signature is invalid for hash {}",
            genesis_block.block_hash
        );
    }

    // Validate commitment signatures, no duplicates, only Stake/Pledge types,
    // at least one of each, every pledger has a stake, and every commitment
    // value matches the consensus config.
    validate_genesis_commitments(&commitments, &config.consensus)?;

    // Verify the block header's commitment ledger txids match the supplied commitments.
    {
        use irys_types::SystemLedger;
        let ledger = genesis_block
            .system_ledgers
            .iter()
            .find(|l| l.ledger_id == SystemLedger::Commitment);
        match ledger {
            Some(ledger) => {
                let ledger_ids: Vec<H256> = ledger.tx_ids.iter().copied().collect();
                let commitment_ids: Vec<H256> = commitments
                    .iter()
                    .map(irys_types::CommitmentTransaction::id)
                    .collect();
                eyre::ensure!(
                    ledger_ids.len() == commitment_ids.len(),
                    "commitment count mismatch: block header has {} txids, \
                     but {} commitments were supplied",
                    ledger_ids.len(),
                    commitment_ids.len(),
                );
                for (i, (ledger_id, commit_id)) in
                    ledger_ids.iter().zip(commitment_ids.iter()).enumerate()
                {
                    eyre::ensure!(
                        *ledger_id == *commit_id,
                        "commitment txid mismatch at index {i}: \
                         block header has {ledger_id}, supplied commitment has {commit_id}",
                    );
                }
            }
            None => bail!("genesis block has no commitment ledger in system_ledgers"),
        }
    }

    if let Some(expected) = config.consensus.expected_genesis_hash {
        eyre::ensure!(
            genesis_block.block_hash == expected,
            "genesis block hash mismatch: expected {expected}, got {}",
            genesis_block.block_hash
        );
    }

    irys_chain::genesis_builder::ensure_genesis_matches_fission_activation(
        config,
        &genesis_block,
        &commitments,
    )?;

    let db = open_irys_db(&config.node_config, DatabaseEnvKind::RW)?;
    let block_index = BlockIndex::new(&config.node_config, db.clone())?;

    let existing_blocks = block_index.num_blocks();
    if existing_blocks > 1 {
        bail!(
            "Refusing to import genesis: block index already has {} block(s). \
Use an empty/reset database before importing.",
            existing_blocks
        );
    }

    if existing_blocks == 1 {
        let read_tx = db.tx()?;
        let existing_hash = database::block_index_hash_by_height(&read_tx, 0)?;
        let Some(existing_hash) = existing_hash else {
            bail!(
                "Refusing to import genesis: block index reports 1 block but height 0 is missing."
            );
        };
        if existing_hash != genesis_block.block_hash {
            bail!(
                "Refusing to import genesis: block index already contains a different genesis \
                 block ({existing_hash}, importing {}). Use an empty/reset database before importing.",
                genesis_block.block_hash
            );
        }
        let Some(existing_header) =
            database::block_header_by_hash(&read_tx, &existing_hash, false)?
        else {
            bail!(
                "Refusing to import genesis: block index has genesis hash {existing_hash}, \
                 but its block header is missing from the database."
            );
        };
        let existing_commitments = load_block_commitments(&read_tx, &existing_header)?;
        let existing_ids: Vec<H256> = existing_commitments
            .iter()
            .map(irys_types::CommitmentTransaction::id)
            .collect();
        let incoming_ids: Vec<H256> = commitments
            .iter()
            .map(irys_types::CommitmentTransaction::id)
            .collect();
        eyre::ensure!(
            existing_ids == incoming_ids,
            "Refusing to import genesis: existing database genesis commitments differ from input."
        );
        drop(read_tx);

        save_genesis_block_to_disk(genesis_block, &config.node_config.base_directory)
            .wrap_err("writing genesis block to node base_directory")?;
        save_genesis_commitments_to_disk(&commitments, &config.node_config.base_directory)
            .wrap_err("writing genesis commitments to node base_directory")?;
        return Ok(());
    }

    let genesis_body = BlockBody {
        block_hash: genesis_block.block_hash,
        data_transactions: vec![],
        commitment_transactions: commitments.clone(),
    };
    let genesis_sealed = SealedBlock::new(
        (*genesis_block).clone(),
        genesis_body,
        config.consensus.chain_id,
    )?;

    // Write sidecars atomically BEFORE committing the consensus DB transaction:
    // if either sidecar write fails, the DB remains empty so a retry succeeds cleanly.
    save_genesis_block_to_disk(genesis_block.clone(), &config.node_config.base_directory)
        .wrap_err("writing genesis block to node base_directory before DB commit")?;
    save_genesis_commitments_to_disk(&commitments, &config.node_config.base_directory)
        .wrap_err("writing genesis commitments to node base_directory before DB commit")?;

    let write_tx = begin_scoped_rw::<Consensus>(db.consensus().as_ref())?;
    database::insert_block_header(&write_tx, &genesis_block)?;
    for commitment_tx in &commitments {
        database::insert_commitment_tx(&write_tx, commitment_tx)?;
    }
    BlockIndex::push_block(&write_tx, &genesis_sealed, config.consensus.chunk_size)?;
    write_tx.commit()?;

    Ok(())
}

/// Load the commitment transactions referenced by an epoch block's system ledger.
pub(crate) fn load_block_commitments<T: irys_database::reth_db::transaction::DbTx>(
    read_tx: &T,
    block: &irys_types::IrysBlockHeader,
) -> eyre::Result<Vec<irys_types::CommitmentTransaction>> {
    use irys_database::commitment_tx_by_txid;
    use irys_types::SystemLedger;

    let commitment_ledger = block
        .system_ledgers
        .iter()
        .find(|b| b.ledger_id == SystemLedger::Commitment);

    let Some(ledger) = commitment_ledger else {
        return Ok(vec![]);
    };

    ledger
        .tx_ids
        .iter()
        .map(|txid| {
            commitment_tx_by_txid(read_tx, txid)?
                .ok_or_else(|| eyre::eyre!("Commitment transaction not found: txid={txid}"))
        })
        .collect()
}

/// Initialize reth database and provider factory for commands that need header access
pub(crate) fn cli_init_reth_provider() -> eyre::Result<(
    Arc<DatabaseEnv>,
    ProviderFactory<NodeTypesWithDBAdapter<irys_reth::IrysEthereumNode, Arc<DatabaseEnv>>>,
)> {
    let node_config = load_node_config_from_env()?;
    let config = Config::new_with_random_peer_id(node_config.clone());

    let db_path = node_config.reth_data_dir().join("db");
    let reth_db = Arc::new(DatabaseEnv::open(
        &db_path,
        DatabaseEnvKind::RO,
        irys_database::reth_db::mdbx::DatabaseArguments::new(default_client_version())
            .with_log_level(None)
            .with_exclusive(Some(false)),
    )?);

    let timestamp_secs = timestamp_millis_to_secs(config.consensus.genesis.timestamp_millis)?;
    let chain_spec = irys_chain_spec(
        config.consensus.chain_id,
        &config.consensus.reth,
        &config.consensus.hardforks,
        timestamp_secs,
    )?;

    let static_files_path = node_config.reth_data_dir().join("static_files");
    let static_file_provider = StaticFileProvider::read_only(static_files_path, false)?;

    // RocksDB is disabled in this build (the `rocksdb` feature is off).
    // The stub must be zero-sized so ProviderFactory accepts it without
    // actually initializing a RocksDB instance.
    const _: () = assert!(
        std::mem::size_of::<reth_provider::providers::RocksDBProvider>() == 0,
        "RocksDBProvider must be the zero-sized stub (rocksdb feature must be disabled)"
    );
    let rocksdb_provider = reth_provider::providers::RocksDBProvider::new(&db_path)?;
    let runtime = reth_tasks::RuntimeBuilder::new(reth_tasks::RuntimeConfig::default().with_tokio(
        reth_tasks::TokioConfig::existing_handle(tokio::runtime::Handle::current()),
    ))
    .build()?;
    let provider_factory = ProviderFactory::new(
        reth_db.clone(),
        chain_spec,
        static_file_provider,
        rocksdb_provider,
        runtime,
    )?;

    Ok((reth_db, provider_factory))
}

pub(crate) fn cli_init_irys_db(
    access: DatabaseEnvKind,
) -> eyre::Result<irys_database::DatabaseProvider> {
    open_irys_db(&load_node_config_from_env()?, access)
}

pub(crate) fn open_irys_db(
    config: &NodeConfig,
    access: DatabaseEnvKind,
) -> eyre::Result<irys_database::DatabaseProvider> {
    use irys_database::tables::{CacheTables, ConsensusTables};
    use irys_database::{DatabaseProvider, open_or_create_db};

    let db_path = config.irys_consensus_data_dir();
    let cache_path = config.irys_cache_data_dir();

    let db_env = match access {
        DatabaseEnvKind::RW => {
            // Honor the full database config (sync mode AND geometry_max_size),
            // same as the node path in chain.rs — not just the sync mode.
            // Check stores that already exist before either writable open.
            let preflight = irys_database::migration::preflight_existing_store_pair(
                &db_path,
                &cache_path,
                irys_database::consensus_db_args(&config.database)?,
                irys_database::cache_db_args(&config.database)?,
            )?;
            // The pair was checked above. These opens must not scan the tables again.
            let db = open_or_create_db(
                &db_path,
                ConsensusTables::ALL,
                irys_database::consensus_db_args(&config.database)?,
            )?;
            let cache = open_or_create_db(
                &cache_path,
                CacheTables::ALL,
                irys_database::cache_db_args(&config.database)?,
            )?;
            preflight.ensure_db_version_compatible(&db, &cache)?;
            DatabaseProvider::new(Arc::new(db), Arc::new(cache))
        }
        DatabaseEnvKind::RO => {
            // Honor the consensus DB geometry (same as the RW path and the node),
            // then layer the RO-specific flags on top — so a read-only open against
            // a test/constrained-geometry config doesn't reserve reth's large
            // default map. (Opening an existing DB maps its on-disk geometry; this
            // keeps the virtual-address-space reservation aligned with the RW path.)
            let args = irys_database::consensus_db_args(&config.database)?
                .with_log_level(None)
                .with_exclusive(Some(false));
            let db = DatabaseEnv::open(&db_path, access, args)?;
            // Read-only. A V7 store is checked once and kept; an older or
            // unbootable store is reported before checking for the cache dir.
            irys_database::migration::require_read_only_consensus_schema(&db)?;
            // The cache env must exist on disk — any RW invocation prior would
            // have created it via the V3→V4 migration. RO open can't create it,
            // and MDBX's error here is opaque, so surface a directed message.
            if !cache_path.exists() {
                bail!(
                    "Cache DB not found at {}. Run a read/write command (e.g. node startup) \
                     once to create/migrate the cache env before opening it read-only.",
                    cache_path.display()
                );
            }
            let cache_args = irys_database::cache_db_args(&config.database)?
                .with_log_level(None)
                .with_exclusive(Some(false));
            let cache = DatabaseEnv::open(&cache_path, access, cache_args)?;
            irys_database::migration::require_read_only_cache_schema(&cache)?;
            DatabaseProvider::new(Arc::new(db), Arc::new(cache))
        }
    };

    Ok(db_env)
}

#[cfg(test)]
mod tests {
    use super::open_irys_db;
    use irys_database::db::IrysDatabaseExt as _;
    use irys_database::reth_db::DatabaseEnvKind;
    use irys_database::reth_db::mdbx::DatabaseArguments;
    use irys_database::tables::ConsensusTables;
    use irys_database::{
        IrysDatabaseArgs as _, insert_tx_header, open_or_create_db, set_database_schema_version,
    };
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{ConsensusConfig, DataTransactionHeader, DatabaseVersion, NodeConfig};

    #[test]
    fn read_only_open_of_populated_v6_reports_the_header_refusal() {
        let root = TempDirBuilder::new().build();
        let mut config = NodeConfig::testing();
        config.base_directory = root.path().to_path_buf();
        let consensus = open_or_create_db(
            config.irys_consensus_data_dir(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open consensus");
        consensus
            .update_eyre(|tx| {
                set_database_schema_version(tx, DatabaseVersion::V6)?;
                insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
                Ok(())
            })
            .expect("seed V6 data transaction");
        drop(consensus);

        let err =
            open_irys_db(&config, DatabaseEnvKind::RO).expect_err("populated V6 must be refused");
        let text = err.to_string();
        assert!(
            text.contains("current transaction header"),
            "expected the header refusal, got: {text}"
        );
        assert!(
            !text.contains("Run a read/write command"),
            "the cache hint must not hide the refusal, got: {text}"
        );
    }

    fn file_names(root: &std::path::Path) -> std::collections::BTreeSet<std::path::PathBuf> {
        fn walk(
            dir: &std::path::Path,
            root: &std::path::Path,
            names: &mut std::collections::BTreeSet<std::path::PathBuf>,
        ) {
            for entry in std::fs::read_dir(dir).expect("read database dir") {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                if path.is_dir() {
                    walk(&path, root, names);
                } else if path.file_name().is_some_and(|name| name != "lock") {
                    names.insert(path.strip_prefix(root).expect("prefix").to_path_buf());
                }
            }
        }
        let mut names = std::collections::BTreeSet::new();
        walk(root, root, &mut names);
        names
    }

    #[test]
    fn read_only_v7_open_keeps_stamps_and_files() {
        use irys_database::reth_db::Database as _;
        use irys_database::tables::CacheTables;

        let root = TempDirBuilder::new().build();
        let mut config = NodeConfig::testing();
        config.base_directory = root.path().to_path_buf();
        let consensus = open_or_create_db(
            config.irys_consensus_data_dir(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open consensus");
        consensus
            .update_eyre(|tx| {
                set_database_schema_version(tx, DatabaseVersion::V7)?;
                Ok(())
            })
            .expect("stamp consensus V7");
        drop(consensus);
        let cache = open_or_create_db(
            config.irys_cache_data_dir(),
            CacheTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open cache");
        cache
            .update_eyre(|tx| {
                irys_database::set_cache_database_schema_version(tx, DatabaseVersion::V7)?;
                Ok(())
            })
            .expect("stamp cache V7");
        drop(cache);

        let files_before = file_names(root.path());
        let opened = open_irys_db(&config, DatabaseEnvKind::RO).expect("V7 dump open");
        drop(opened);

        let consensus = open_or_create_db(
            config.irys_consensus_data_dir(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("reopen consensus");
        let cache = open_or_create_db(
            config.irys_cache_data_dir(),
            CacheTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("reopen cache");
        assert_eq!(
            irys_database::database_schema_version(&mut consensus.tx().expect("consensus tx"))
                .expect("consensus stamp"),
            Some(u32::from(DatabaseVersion::V7))
        );
        assert_eq!(
            irys_database::cache_database_schema_version(&mut cache.tx().expect("cache tx"))
                .expect("cache stamp"),
            Some(u32::from(DatabaseVersion::V7))
        );
        assert_eq!(file_names(root.path()), files_before);
    }

    fn build_valid_genesis_dir(
        config: &irys_types::Config,
    ) -> (tempfile::TempDir, irys_types::H256) {
        use irys_chain::genesis_builder::{GenesisMinerEntry, build_signed_genesis_block};
        use irys_chain::genesis_utilities::{
            save_genesis_block_to_disk, save_genesis_commitments_to_disk,
        };
        use std::sync::Arc;

        let genesis_dir = TempDirBuilder::new().build();
        let miner = GenesisMinerEntry {
            signing_key: config.node_config.mining_key.clone(),
            pledge_count: 1,
        };
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build runtime");
        let output = rt
            .block_on(build_signed_genesis_block(config, &[miner]))
            .expect("build signed genesis");
        save_genesis_block_to_disk(Arc::new(output.block.clone()), genesis_dir.path())
            .expect("save genesis block");
        save_genesis_commitments_to_disk(&output.commitments, genesis_dir.path())
            .expect("save genesis commitments");
        (genesis_dir, output.block.block_hash)
    }

    #[test]
    #[cfg(unix)]
    fn import_genesis_leaves_db_empty_on_sidecar_failure_and_retries_cleanly() {
        use super::import_genesis_to_db;
        use irys_domain::BlockIndex;
        use std::os::unix::fs::PermissionsExt as _;

        let root = TempDirBuilder::new().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = root.path().to_path_buf();
        let config = irys_types::Config::new_with_random_peer_id(node_config);
        let (genesis_dir, genesis_hash) = build_valid_genesis_dir(&config);

        // Pre-create writable consensus + cache DB subdirs, then make base_directory read-only
        // so opening the DB succeeds while writing .irys_genesis.json into base_directory fails.
        drop(open_irys_db(&config.node_config, DatabaseEnvKind::RW).expect("init empty dbs"));
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o555))
            .expect("chmod base_dir ro");

        let err = import_genesis_to_db(genesis_dir.path(), &config)
            .expect_err("sidecar write failure must fail import");
        assert!(
            err.to_string().contains("writing genesis block"),
            "unexpected error: {err}"
        );

        // Restore permissions and verify DB was NOT committed before sidecar failure.
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755))
            .expect("chmod base_dir rw");
        let db = open_irys_db(&config.node_config, DatabaseEnvKind::RW).expect("reopen db");
        let index = BlockIndex::new(&config.node_config, db.clone()).expect("block index");
        assert_eq!(
            index.num_blocks(),
            0,
            "DB must remain empty when sidecar write fails"
        );
        drop(index);
        drop(db);

        // Retry succeeds cleanly and writes both DB and sidecars.
        import_genesis_to_db(genesis_dir.path(), &config).expect("retry must succeed");
        assert!(root.path().join(".irys_genesis.json").is_file());
        assert!(root.path().join(".irys_genesis_commitments.json").is_file());

        // Idempotent retry with identical genesis (e.g. if sidecars were lost after DB commit)
        // restores sidecars without failing.
        std::fs::remove_file(root.path().join(".irys_genesis.json")).expect("remove sidecar");
        import_genesis_to_db(genesis_dir.path(), &config)
            .expect("idempotent retry of identical genesis must restore sidecars");
        assert!(root.path().join(".irys_genesis.json").is_file());

        let db = open_irys_db(&config.node_config, DatabaseEnvKind::RO).expect("reopen ro");
        let index = BlockIndex::new(&config.node_config, db).expect("block index");
        assert_eq!(index.num_blocks(), 1);
        assert_eq!(
            index.get_item(0).expect("genesis item").block_hash,
            genesis_hash
        );
    }

    #[test]
    fn import_genesis_refuses_different_genesis_when_db_already_populated() {
        use super::import_genesis_to_db;

        let root = TempDirBuilder::new().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = root.path().to_path_buf();
        let config_a = irys_types::Config::new_with_random_peer_id(node_config.clone());
        let (genesis_dir_a, _) = build_valid_genesis_dir(&config_a);
        import_genesis_to_db(genesis_dir_a.path(), &config_a).expect("first import");

        // Build a distinct genesis block (different timestamp) for the same base_directory.
        let mut node_config_b = node_config;
        node_config_b.consensus.get_mut().genesis.timestamp_millis += 1000;
        let config_b = irys_types::Config::new_with_random_peer_id(node_config_b);
        let (genesis_dir_b, _) = build_valid_genesis_dir(&config_b);

        let err = import_genesis_to_db(genesis_dir_b.path(), &config_b)
            .expect_err("different genesis must be refused");
        assert!(
            err.to_string().contains("different genesis block"),
            "unexpected error: {err}"
        );
    }
}
