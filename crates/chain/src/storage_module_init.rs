//! Open every storage module before the node serves traffic.
//!
//! Every open runs on the tokio blocking pool at once, so the disks work in
//! parallel. A failure does not cancel the others.

use std::sync::Arc;
#[cfg(test)]
use std::time::Duration;

use irys_database::reth_db::DatabaseEnv;
use irys_domain::{StorageModule, StorageModuleInfo};
use irys_types::{Config, partition_resize::PartitionResizeState};

pub(super) async fn open_storage_modules(
    config: &Config,
    infos: Vec<StorageModuleInfo>,
    _consensus: Arc<DatabaseEnv>,
    _partition_chunks: u64,
    finalized_resize: Option<PartitionResizeState>,
    #[cfg(test)] open_delay: Duration,
) -> eyre::Result<Vec<Arc<StorageModule>>> {
    // The first RocksDB open in the process fixes the shared cache and write
    // buffer. Install the configured limits before any module opens.
    irys_database::submodule::install_process_rocks_resources(&config.node_config.database)?;
    let labels: Vec<String> = infos.iter().map(module_label).collect();
    let opens = infos.into_iter().map(|info| {
        let config = config.clone();
        // spawn_blocking does not carry the caller's span. Give each open its
        // own child span so interleaved progress names its module.
        let span = tracing::info_span!("open_storage_module", storage_module.id = info.id);
        tokio::task::spawn_blocking(move || {
            let _span = span.enter();
            #[cfg(test)]
            if !open_delay.is_zero() {
                std::thread::sleep(open_delay);
            }
            StorageModule::new_with_finalized_resize(&info, &config, finalized_resize).map(Arc::new)
        })
    });
    let results = futures::future::join_all(opens).await;

    let mut opened = Vec::with_capacity(results.len());
    let mut failures = Vec::new();
    for (label, result) in labels.iter().zip(results) {
        match result {
            Ok(Ok(module)) => opened.push(module),
            Ok(Err(err)) => failures.push(format!("{label}: {err:#}")),
            Err(err) => failures.push(format!("{label}: {err}")),
        }
    }
    if failures.is_empty() {
        Ok(opened)
    } else {
        Err(eyre::eyre!(
            "failed to open {} storage module(s): {}",
            failures.len(),
            failures.join("; ")
        ))
    }
}

fn module_label(info: &StorageModuleInfo) -> String {
    let paths = info
        .submodules
        .iter()
        .map(|(_, path)| path.display().to_string())
        .collect::<Vec<_>>()
        .join(",");
    format!("storage module {} ({paths})", info.id)
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use irys_database::{
        IrysDatabaseArgs as _, open_or_create_db, reth_db::mdbx::DatabaseArguments,
        tables::ConsensusTables,
    };
    use irys_domain::StorageModuleInfo;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::storage::ii;
    use irys_types::{Config, ConsensusConfig, ConsensusOptions, NodeConfig, PartitionChunkOffset};

    use super::open_storage_modules;

    const CHUNKS: u32 = 10;
    const DELAY: Duration = Duration::from_millis(300);

    fn test_config(base: &Path) -> Config {
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = base.to_path_buf();
        node_config.consensus = ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: u64::from(CHUNKS),
            ..ConsensusConfig::testing()
        });
        Config::new_with_random_peer_id(node_config)
    }

    fn test_consensus(base: &Path) -> eyre::Result<Arc<irys_database::reth_db::DatabaseEnv>> {
        Ok(Arc::new(open_or_create_db(
            base.join("consensus"),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?))
    }

    fn info(id: usize, name: &str) -> StorageModuleInfo {
        let last = CHUNKS - 1;
        StorageModuleInfo {
            id,
            partition_assignment: None,
            submodules: vec![(
                ii(PartitionChunkOffset(0), PartitionChunkOffset(last)),
                name.into(),
            )],
        }
    }

    fn fresh_rocks(base: &Path, name: &str) {
        assert!(base.join(name).join("rocks").join("SCHEMA").is_file());
        assert!(!base.join(name).join("db").exists());
    }

    /// Opens several modules together, keeps order, overlaps the opens, and
    /// reports every failure without stopping other modules.
    #[tokio::test(flavor = "multi_thread")]
    async fn parallel_open_keeps_order_reports_every_failure_and_overlaps() -> eyre::Result<()> {
        let tmp = TempDirBuilder::new().prefix("sm-open-parallel").build();
        let base = tmp.path();
        let config = test_config(base);
        let consensus = test_consensus(base)?;
        let names = ["good-0", "good-1", "good-2"];
        let infos = vec![info(10, "good-0"), info(20, "good-1"), info(30, "good-2")];
        let started = Instant::now();
        let opened = open_storage_modules(
            &config,
            infos,
            consensus.clone(),
            u64::from(CHUNKS),
            None,
            DELAY,
        )
        .await?;
        let elapsed = started.elapsed();
        let ids: Vec<_> = opened.iter().map(|module| module.id).collect();
        assert_eq!(ids, vec![10, 20, 30]);
        drop(opened);
        for name in names {
            fresh_rocks(base, name);
        }
        let serial = DELAY * names.len() as u32;
        assert!(
            elapsed + Duration::from_millis(20) >= DELAY,
            "each open sleeps {DELAY:?}, wall was {elapsed:?}"
        );
        assert!(
            elapsed < serial,
            "parallel open took {elapsed:?}, serial sleep sum is {serial:?}"
        );

        let bad_first = "bad-1";
        let bad_second = "bad-3";
        let fresh = "fresh";
        for bad in [bad_first, bad_second] {
            let db_dir = base.join(bad).join("db");
            std::fs::create_dir_all(&db_dir)?;
            std::fs::write(db_dir.join("mdbx.dat"), b"mdbx")?;
        }
        let err = open_storage_modules(
            &config,
            vec![info(1, bad_first), info(3, bad_second), info(5, fresh)],
            consensus,
            u64::from(CHUNKS),
            None,
            Duration::ZERO,
        )
        .await
        .expect_err("legacy db/mdbx.dat without rocks/ must be refused");
        let text = format!("{err:#}");
        assert!(
            text.contains("storage module 1") && text.contains(bad_first),
            "{text}"
        );
        assert!(
            text.contains("storage module 3") && text.contains(bad_second),
            "{text}"
        );
        assert!(
            !text.contains("storage module 5 "),
            "module 5 failed to open: {text}"
        );
        fresh_rocks(base, fresh);
        for name in [bad_first, bad_second] {
            assert!(!base.join(name).join("rocks").exists());
        }
        Ok(())
    }
}

#[cfg(test)]
mod relative_path_tests {
    use irys_domain::drive_verdict::{self, DriveFile};
    use irys_domain::{PACKING_PARAMS_FILE_NAME, PackingParams, StorageModule};
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::partition::PartitionAssignment;
    use irys_types::submodules::StorageSubmodulesConfig;
    use irys_types::{
        Config, ConsensusConfig, ConsensusOptions, DataLedger, H256, NodeConfig, NodeMode,
    };
    use std::path::PathBuf;

    /// A relative base directory and the generated relative submodule paths,
    /// with the process directory not the base: the file a store writes is
    /// the one the startup verdict and the next open read, beside the
    /// chunks, the index and the intervals.
    #[test]
    fn relative_paths_store_where_open_and_the_verdict_read() -> eyre::Result<()> {
        let tmp = TempDirBuilder::new().prefix("relative_paths").build();
        let cwd = tmp.path().join("cwd");
        std::fs::create_dir_all(&cwd)?;
        // Each nextest test runs in its own process.
        std::env::set_current_dir(&cwd)?;
        let cwd = std::env::current_dir()?;
        let base = PathBuf::from("node");

        let mut node_config = NodeConfig::testing();
        node_config.node_mode = NodeMode::Miner;
        node_config.base_directory = base.clone();
        node_config.consensus = ConsensusOptions::Custom(ConsensusConfig {
            chunk_size: 32,
            num_chunks_in_partition: 10,
            ..ConsensusConfig::testing()
        });
        let config = Config::new_with_random_peer_id(node_config);

        // The generated config records `storage_modules/submodule_N`,
        // relative to the base directory, and creates that directory.
        let submodules = StorageSubmodulesConfig::load(base, NodeMode::Miner)?;
        let dir = cwd.join("node/storage_modules/submodule_0");
        assert!(dir.is_dir(), "the generated directory is the resolved one");
        assert_eq!(submodules.submodule_paths[0], dir);
        let paths = &submodules.submodule_paths[..1];

        let genesis = H256::repeat_byte(0x9E);
        let startup = drive_verdict::read_startup_drives(&config, paths, genesis)?;
        let module = StorageModule::new(&startup.parked[0], &config)?;
        module.set_chain_identity(genesis);
        let next = PartitionAssignment {
            partition_hash: H256::repeat_byte(0x42),
            miner_address: config.node_config.miner_address(),
            ledger_id: Some(DataLedger::Publish.into()),
            slot_index: Some(3),
            packing: irys_types::partition_packing::PartitionPacking::legacy(&config.consensus),
        };
        module.hold(
            drive_verdict::DriveAction::Reset {
                assignment: next,
                replaces: false,
            },
            7,
            false,
        )?;
        drop(module);

        let stored = PackingParams::from_toml(dir.join(PACKING_PARAMS_FILE_NAME))?;
        assert!(stored.records(&next), "{stored:?}");
        assert_eq!(stored.assigned_height, Some(7));
        assert_eq!(stored.last_updated_height, Some(7));
        assert!(
            !cwd.join("storage_modules/submodule_0")
                .join(PACKING_PARAMS_FILE_NAME)
                .exists(),
            "no packing file is written beside the unjoined path"
        );

        let startup = drive_verdict::read_startup_drives(&config, paths, genesis)?;
        assert_eq!(startup.drives[0].1, DriveFile::Recorded(stored));
        let reopened = StorageModule::new(&startup.parked[0], &config)?;
        assert_eq!(reopened.recorded_params(), stored);
        Ok(())
    }
}
