use crate::cli_args::{
    Commands, IrysCli, RollbackMode, RollbackTarget, SnapshotMode, parse_rollback_target,
    timestamp_millis_to_secs,
};
use crate::db_utils::{cli_init_irys_db, cli_init_reth_provider, import_genesis_to_db};
use crate::snapshot::export::{ExportOpts, run_export};
use crate::snapshot::import::{ImportOpts, run_import};
use crate::snapshot_output::{
    cli_compare_output, cli_config, cli_snapshot_output, replay_current_network_snapshot,
    snapshot_from_genesis_dir,
};

use eyre::{OptionExt as _, bail};
use irys_chain::utils::load_config;
use irys_database::reth_db::DatabaseEnvKind;
use irys_reth_node_bridge::dump::dump_state;
use irys_reth_node_bridge::genesis::init_state;
use irys_types::chainspec::irys_chain_spec;
use irys_types::{Config, NodeConfig};
use std::sync::Arc;
use std::time::SystemTime;
use tracing::{info, warn};
use zeroize::Zeroizing;

fn signing_key_from_hex(hex_str: Zeroizing<String>) -> eyre::Result<k256::ecdsa::SigningKey> {
    let key_bytes = Zeroizing::new(
        hex::decode(hex_str.trim_start_matches("0x"))
            .map_err(|e| eyre::eyre!("Invalid hex for signing key: {e}"))?,
    );
    k256::ecdsa::SigningKey::from_slice(&key_bytes)
        .map_err(|e| eyre::eyre!("Invalid signing key: {e}"))
}

/// Resolve a signing key from, in order:
/// 1. Explicit hex string (CLI arg or `IRYS_SIGNING_KEY` env var)
/// 2. Key file path (CLI arg or `IRYS_SIGNING_KEY_FILE` env var)
/// 3. `mining_key` in config.toml
fn resolve_signing_key(
    explicit_hex: Option<String>,
    key_file: Option<std::path::PathBuf>,
) -> eyre::Result<k256::ecdsa::SigningKey> {
    // 1. Direct hex value (from --signing-key / --key or IRYS_SIGNING_KEY)
    if let Some(hex_str) = explicit_hex {
        return signing_key_from_hex(Zeroizing::new(hex_str));
    }

    // 2. Read hex from a file (--signing-key-file / --key-file or IRYS_SIGNING_KEY_FILE)
    if let Some(path) = key_file {
        let contents = Zeroizing::new(
            std::fs::read_to_string(&path)
                .map_err(|e| eyre::eyre!("Failed to read key file {}: {e}", path.display()))?,
        );
        info!("Loaded signing key from {}", path.display());
        return signing_key_from_hex(Zeroizing::new(contents.trim().to_owned()));
    }

    // 3. Fall back to config.toml mining_key
    match load_config() {
        Ok(node_config) => {
            info!("Using mining_key from config.toml as signing key");
            Ok(node_config.mining_key)
        }
        Err(e) => {
            bail!(
                "No signing key provided (config.toml error: {e}). Supply one via:\n  \
                 --signing-key <hex>\n  \
                 IRYS_SIGNING_KEY env var\n  \
                 --signing-key-file <path> / IRYS_SIGNING_KEY_FILE env var\n  \
                 mining_key in config.toml"
            )
        }
    }
}

fn run_snapshot(mode: SnapshotMode) -> eyre::Result<()> {
    let node_config: NodeConfig = load_config()?;
    let config = Config::new_with_random_peer_id(node_config.clone());
    let chain_id = config.consensus.chain_id;
    let irys_schema_version = u32::from(irys_types::DatabaseVersion::CURRENT);

    match mode {
        SnapshotMode::Export {
            data_dir,
            output,
            include_caches,
            no_compact,
            no_throttle_mvcc,
        } => {
            let data_dir = data_dir.unwrap_or_else(|| node_config.base_directory.clone());
            let chain_id = verified_chain_id_for_export(&node_config, &data_dir, chain_id)?;
            run_export(ExportOpts {
                data_dir,
                output,
                include_caches,
                chain_id,
                copy_flags: irys_database::snapshot::CopyFlags {
                    compact: !no_compact,
                    throttle_mvcc: !no_throttle_mvcc,
                },
            })
        }
        SnapshotMode::Import {
            input,
            data_dir,
            force,
        } => {
            let data_dir = data_dir.unwrap_or_else(|| node_config.base_directory.clone());
            run_import(ImportOpts {
                input,
                data_dir,
                force,
                expected_chain_id: chain_id,
                expected_irys_schema_version: irys_schema_version,
            })
        }
    }
}

/// Refuse to label an export with `chain_id` unless the snapshotted data dir's
/// `.irys_genesis.json` is present and byte-identical to the active config's
/// `base_directory/.irys_genesis.json`. Genesis blocks are deterministic per
/// chain, so identical genesis bytes prove the data dir belongs to the
/// configured network. Fails closed: a missing genesis on either side means
/// the chain identity cannot be proven, so the export is refused rather than
/// stamped with an unverified `chain_id`.
fn verified_chain_id_for_export(
    node_config: &NodeConfig,
    data_dir: &std::path::Path,
    chain_id: u64,
) -> eyre::Result<u64> {
    let local_path = node_config
        .base_directory
        .join(crate::snapshot::GENESIS_FILE);
    let target_path = data_dir.join(crate::snapshot::GENESIS_FILE);
    let (Some(local), Some(target)) = (
        read_optional_file(&local_path)?,
        read_optional_file(&target_path)?,
    ) else {
        eyre::bail!(
            "cannot verify chain identity for export: {} must be present in both \
             --data-dir {} and the configured base_directory {}. Refusing to label \
             the snapshot with an unverified chain_id={chain_id}.",
            crate::snapshot::GENESIS_FILE,
            data_dir.display(),
            node_config.base_directory.display(),
        );
    };
    if local != target {
        eyre::bail!(
            "--data-dir {} has a different {} than the configured base_directory {}; \
             the data dir appears to belong to a different chain. Refusing to label \
             the snapshot with chain_id={chain_id}.",
            data_dir.display(),
            crate::snapshot::GENESIS_FILE,
            node_config.base_directory.display(),
        );
    }
    Ok(chain_id)
}

fn read_optional_file(path: &std::path::Path) -> eyre::Result<Option<Vec<u8>>> {
    match std::fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(eyre::Report::new(e).wrap_err(format!("reading {}", path.display()))),
    }
}

pub(crate) async fn run(args: IrysCli) -> eyre::Result<()> {
    match args.command {
        Commands::DumpState { .. } => {
            let (reth_db, provider_factory) = cli_init_reth_provider()?;
            dump_state(reth_db, &provider_factory, "./".into())?;
            Ok(())
        }
        Commands::InitState { state_path } => {
            let node_config: NodeConfig = load_config()?;
            let config = Config::new_with_random_peer_id(node_config.clone());
            let timestamp_secs =
                timestamp_millis_to_secs(config.consensus.genesis.timestamp_millis)?;
            if timestamp_secs == 0 {
                bail!(
                    "genesis timestamp must be a concrete value for init-state to work. \
                     Current time (ms): {}",
                    SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .expect("system clock before UNIX epoch")
                        .as_millis()
                );
            }
            info!("Using timestamp {} (secs)", &timestamp_secs);
            let chain_spec = irys_chain_spec(
                config.consensus.chain_id,
                &config.consensus.reth,
                &config.consensus.hardforks,
                timestamp_secs,
            )?;
            let runtime =
                reth_tasks::RuntimeBuilder::new(reth_tasks::RuntimeConfig::default().with_tokio(
                    reth_tasks::TokioConfig::existing_handle(tokio::runtime::Handle::current()),
                ))
                .build()?;
            init_state(node_config, chain_spec, state_path, runtime).await
        }
        Commands::RollbackBlocks { mode } => {
            let node_config: NodeConfig = load_config()?;
            let num_blocks_in_epoch = node_config.consensus_config().epoch.num_blocks_in_epoch;
            let db = cli_init_irys_db(DatabaseEnvKind::RW)?;

            let block_index = irys_domain::BlockIndex::new(&node_config, db.clone())?;

            let Some(latest) = block_index.try_latest_height()? else {
                warn!("Block index is empty; nothing to roll back");
                return Ok(());
            };

            let target_height = match mode {
                RollbackMode::ToBlock { target } => match parse_rollback_target(&target)? {
                    RollbackTarget::Height(height) => {
                        if latest < height {
                            warn!(
                                "Block index is at {}, which is smaller than rollback height {}",
                                latest, &height
                            );
                            return Ok(());
                        }
                        height
                    }
                    RollbackTarget::Hash(hash) => {
                        let height = find_block_height_by_hash(&db, latest, hash)?.ok_or_eyre(
                            format!("Unable to find block {} in the block index", hash),
                        )?;
                        info!("Found block {} at height {}", &hash, &height);
                        height
                    }
                },
                RollbackMode::Count { count } => latest.saturating_sub(count),
            };

            let remove_count = latest.saturating_sub(target_height);
            if remove_count == 0 {
                info!(
                    "Block index is already at target height {}; nothing to roll back",
                    target_height
                );
                return Ok(());
            }

            info!(
                "Old height: {}, target height: {} - removing {} blocks",
                latest, target_height, remove_count
            );

            rollback_block_index_to(&db, target_height, num_blocks_in_epoch)?;

            info!("Rollback complete. New tip is at height {}", target_height);
            Ok(())
        }
        Commands::BuildGenesis {
            miners,
            commitments,
            signing_key,
            signing_key_file,
            output,
        } => {
            use irys_chain::genesis_builder::{
                GenesisMinerManifest, build_genesis_block_from_commitments,
                build_signed_genesis_block,
            };
            use irys_chain::genesis_utilities::{
                save_genesis_block_to_disk, save_genesis_commitments_to_disk,
            };

            let node_config: NodeConfig = load_config()?;
            let config = Config::new_with_random_peer_id(node_config);

            let genesis_output = if let Some(miners_path) = miners {
                let manifest = GenesisMinerManifest::load(&miners_path)?;
                let miner_entries = manifest.into_entries()?;

                info!(
                    "Building genesis block with {} miner(s), {} total pledges",
                    miner_entries.len(),
                    miner_entries.iter().map(|m| m.pledge_count).sum::<u64>()
                );

                build_signed_genesis_block(&config, &miner_entries).await?
            } else if let Some(commitments_path) = commitments {
                let block_signer = resolve_signing_key(signing_key, signing_key_file)?;

                let file = std::fs::File::open(&commitments_path).map_err(|e| {
                    eyre::eyre!(
                        "Failed to read commitments file {:?}: {e}",
                        commitments_path
                    )
                })?;
                let reader = std::io::BufReader::new(file);
                let loaded_commitments: Vec<irys_types::CommitmentTransaction> =
                    serde_json::from_reader(reader)
                        .map_err(|e| eyre::eyre!("Failed to parse commitments JSON: {e}"))?;

                info!(
                    "Building genesis from {} existing commitments",
                    loaded_commitments.len()
                );

                build_genesis_block_from_commitments(&config, loaded_commitments, &block_signer)?
            } else {
                bail!("Either --miners or --commitments must be provided");
            };

            save_genesis_block_to_disk(Arc::new(genesis_output.block.clone()), &output)?;
            save_genesis_commitments_to_disk(&genesis_output.commitments, &output)?;

            info!("Genesis block written to {:?}", &output);
            info!("  Block hash: {}", genesis_output.block.block_hash);
            info!("  Commitments: {} total", genesis_output.commitments.len());
            info!(
                "  Add to peer configs: consensus.expected_genesis_hash = \"{}\"",
                genesis_output.block.block_hash
            );

            Ok(())
        }
        Commands::GenerateMinerInfo { key, key_file } => {
            use alloy_signer::utils::secret_key_to_address;
            use irys_types::IrysAddress;

            let signing_key = resolve_signing_key(key, key_file)?;

            let evm_address = secret_key_to_address(&signing_key);
            let irys_address = IrysAddress::from(evm_address);

            println!("Irys address: {irys_address}");
            println!("EVM address:  {evm_address}");

            Ok(())
        }
        Commands::ConfiguredMinerInfo {} => {
            use alloy_signer::utils::secret_key_to_address;
            use irys_types::IrysAddress;

            let node_config: NodeConfig = load_config()?;
            let mining_key = node_config.mining_key;

            let evm_address = secret_key_to_address(&mining_key);
            let irys_address = IrysAddress::from_private_key(&mining_key);

            println!("Configured miner key address:");
            println!("Irys address: {irys_address}");
            println!("EVM address:  {evm_address}");

            Ok(())
        }
        Commands::InspectGenesis { genesis_dir } => {
            let config = cli_config()?;
            let (snapshot, commitments) = snapshot_from_genesis_dir(&genesis_dir, &config)?;

            let output =
                cli_snapshot_output("Genesis Block", "Commitments", &snapshot, &commitments);
            print!("{output}");

            Ok(())
        }
        Commands::ImportGenesis { genesis_dir } => {
            let config = cli_config()?;
            import_genesis_to_db(&genesis_dir, &config)?;
            let base_dir = &config.node_config.base_directory;

            info!("Genesis imported from {}", genesis_dir.display());
            info!(
                "  Persisted to database at {}",
                config.node_config.irys_consensus_data_dir().display()
            );
            info!("  Saved to node base_directory {}", base_dir.display());

            Ok(())
        }
        Commands::DumpCommitments { output } => {
            use irys_database::reth_db::Database as _;
            let config = cli_config()?;

            let db_env = cli_init_irys_db(DatabaseEnvKind::RO)?;
            let read_tx = db_env.tx()?;

            let (snapshot, all_commitments) = replay_current_network_snapshot(&read_tx, &config)?;
            let json = serde_json::to_string_pretty(&all_commitments)
                .map_err(|e| eyre::eyre!("Failed to serialize commitments: {e}"))?;
            std::fs::write(&output, json)
                .map_err(|e| eyre::eyre!("Failed to write {}: {e}", output.display()))?;

            info!("Commitments written to {}", output.display());

            let output = cli_snapshot_output(
                "Latest Epoch Block",
                "Exported Commitments",
                &snapshot,
                &all_commitments,
            );
            print!("{output}");

            Ok(())
        }
        Commands::CompareGenesis {
            genesis_dir,
            list_retained_partition_hashes,
        } => {
            use irys_database::reth_db::Database as _;

            let config = cli_config()?;
            let db_env = cli_init_irys_db(DatabaseEnvKind::RO)?;
            let read_tx = db_env.tx()?;

            let (current_snapshot, current_commitments) =
                replay_current_network_snapshot(&read_tx, &config)?;
            let (target_snapshot, target_commitments) =
                snapshot_from_genesis_dir(&genesis_dir, &config)?;

            let output = cli_compare_output(
                "Current Network",
                &current_snapshot,
                &current_commitments,
                "Target Genesis",
                &target_snapshot,
                &target_commitments,
            );
            print!("{output}");
            if list_retained_partition_hashes {
                let retained_hashes = output.retained_partition_hashes();
                println!();
                println!(
                    "Retained Partition Hashes (all nodes): {}",
                    retained_hashes.len()
                );
                for hash in retained_hashes {
                    println!("{hash}");
                }
            }

            Ok(())
        }
        Commands::Snapshot { mode } => run_snapshot(mode),
        Commands::Tui {
            node_urls,
            config,
            record,
        } => {
            if node_urls.is_empty() && config.is_none() {
                eprintln!("Error: No nodes specified.");
                eprintln!("\nYou must provide nodes via one of the following methods:");
                eprintln!(
                    "  1. Command line arguments: irys-cli tui http://node1:port http://node2:port"
                );
                eprintln!("  2. Config file: irys-cli tui --config tui.toml");
                eprintln!("\nExample:");
                eprintln!("  irys-cli tui http://localhost:19080 http://localhost:19081");
                eprintln!("  irys-cli tui --config tui.toml");
                std::process::exit(1);
            }

            let mut terminal = irys_tui::utils::terminal::init()?;

            let app_result = async {
                if record {
                    let mut app = irys_tui::app::App::new(node_urls, config)?
                        .start_recording()
                        .await?;
                    app.run(&mut terminal).await
                } else {
                    let mut app = irys_tui::app::App::new(node_urls, config)?;
                    app.run(&mut terminal).await
                }
            }
            .await;

            irys_tui::utils::terminal::restore()?;

            app_result
        }
    }
}

fn find_block_height_by_hash(
    db: &irys_database::DatabaseProvider,
    latest: u64,
    hash: irys_types::BlockHash,
) -> eyre::Result<Option<u64>> {
    use irys_database::db::IrysDatabaseExt as _;

    db.view_eyre(|tx| {
        for h in 0..=latest {
            if irys_database::block_index_hash_by_height(tx, h)? == Some(hash) {
                return Ok(Some(h));
            }
        }
        Ok(None)
    })
}

/// Truncates the block index, clears canonical tx metadata and orphaned
/// tx/commitment header rows, and deletes block headers above `target_height`
/// in a single consensus DB transaction, deleting the `FinalizedBlock` record
/// when `target_height` rolls back below it.
fn rollback_block_index_to(
    db: &irys_database::DatabaseProvider,
    target_height: u64,
    num_blocks_in_epoch: u64,
) -> eyre::Result<()> {
    use irys_database::reth_db::transaction::{DbTx as _, DbTxMut as _};
    use irys_database::scoped_tx::{Consensus, begin_scoped_rw};

    let rw_tx = begin_scoped_rw::<Consensus>(db.consensus().as_ref())?;

    let Some(latest) = irys_database::block_index_latest_height(&rw_tx)? else {
        warn!("Block index is empty; skipping rollback without touching FinalizedBlock");
        return Ok(());
    };
    if target_height >= latest {
        warn!(
            "Block index is at {}, not above target height {}; skipping rollback",
            latest, target_height
        );
        return Ok(());
    }

    for h in (target_height + 1)..=latest {
        if let Some(block_hash) = irys_database::block_index_hash_by_height(&rw_tx, h)? {
            info!("Removing block {}@{}", &block_hash, h);
            if let Some(header) = irys_database::block_header_by_hash(&rw_tx, &block_hash, false)? {
                irys_database::clear_orphaned_block_tx_state(&rw_tx, &header, num_blocks_in_epoch)?;
            }
            rw_tx.delete::<irys_database::tables::IrysBlockHeaders>(block_hash, None)?;
        }
    }

    irys_database::delete_block_index_range(&rw_tx, (target_height + 1)..=latest)?;

    // A rollback below the finalized block rewinds finality. The node refuses
    // to start with a finalized block that is not in the index, so delete the
    // record; the node then derives finalized from the index again.
    if let Some(finalized) = irys_database::finalized_block(&rw_tx)?
        && finalized.height > target_height
    {
        warn!(
            "Rolling back below finalized block {}@{}; deleting the finalized block record",
            &finalized.block_hash, finalized.height
        );
        irys_database::delete_finalized_block(&rw_tx)?;
    }

    rw_tx.commit()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_database::{
        DatabaseProvider, DatabaseProviderTestExt as _, FinalizedBlock, advance_finalized_block,
        block_header_by_hash, db::IrysDatabaseExt as _, finalized_block, insert_block_header,
    };
    use irys_domain::BlockIndex;
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{H256, IrysBlockHeader};

    fn setup_index_with_finalized(
        tip_height: u64,
        finalized_height: u64,
    ) -> (
        irys_testing_utils::utils::tempfile::TempDir,
        DatabaseProvider,
        BlockIndex,
        Vec<IrysBlockHeader>,
    ) {
        let dir = TempDirBuilder::new().with_tracing().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = dir.path().to_path_buf();

        let db = DatabaseProvider::for_testing(
            &node_config.base_directory,
            &node_config.irys_cache_data_dir(),
        )
        .expect("open test db");
        let block_index = BlockIndex::new_for_testing(db.clone());

        let mut headers = Vec::new();
        for height in 0..=tip_height {
            let mut header = IrysBlockHeader::default();
            header.height = height;
            header.block_hash = H256::from_low_u64_be(height + 1);
            db.update_eyre_at("insert_block_header", |tx| insert_block_header(tx, &header))
                .expect("insert header");
            block_index
                .push_item(
                    &irys_types::BlockIndexItem {
                        block_hash: header.block_hash,
                        num_ledgers: 0,
                        ledgers: vec![],
                    },
                    height,
                )
                .expect("push block index item");
            headers.push(header);
        }

        let finalized_header = &headers[finalized_height as usize];
        db.update_eyre_at("advance_finalized_block", |tx| {
            advance_finalized_block(
                tx,
                &FinalizedBlock {
                    height: finalized_header.height,
                    block_hash: finalized_header.block_hash,
                },
            )
        })
        .expect("store finalized block");

        (dir, db, block_index, headers)
    }

    #[test]
    fn rollback_below_finalized_deletes_finalized_record_and_truncates_index() {
        let (_dir, db, block_index, headers) = setup_index_with_finalized(5, 3);
        let num_blocks_in_epoch = NodeConfig::testing()
            .consensus_config()
            .epoch
            .num_blocks_in_epoch;

        rollback_block_index_to(&db, 2, num_blocks_in_epoch).expect("rollback below finalized");

        assert_eq!(block_index.latest_height(), 2);
        assert!(block_index.get_item(3).is_none());
        assert_eq!(
            db.view_eyre(finalized_block).expect("read finalized"),
            None,
            "rolling back below finalized height must delete FinalizedBlock"
        );
        assert!(
            db.view_eyre(|tx| block_header_by_hash(tx, &headers[3].block_hash, false))
                .expect("read header 3")
                .is_none(),
            "removed block header must be deleted"
        );
        assert!(
            db.view_eyre(|tx| block_header_by_hash(tx, &headers[2].block_hash, false))
                .expect("read header 2")
                .is_some(),
            "target height header must remain"
        );
    }

    #[test]
    fn rollback_to_finalized_height_preserves_finalized_record() {
        let (_dir, db, block_index, headers) = setup_index_with_finalized(5, 3);
        let num_blocks_in_epoch = NodeConfig::testing()
            .consensus_config()
            .epoch
            .num_blocks_in_epoch;

        rollback_block_index_to(&db, 3, num_blocks_in_epoch).expect("rollback to finalized");

        assert_eq!(block_index.latest_height(), 3);
        assert!(block_index.get_item(4).is_none());
        assert_eq!(
            db.view_eyre(finalized_block).expect("read finalized"),
            Some(FinalizedBlock {
                height: 3,
                block_hash: headers[3].block_hash,
            }),
            "rolling back to finalized height must keep FinalizedBlock"
        );
    }

    /// Regression test for MC-003 (CLI): `rollback_block_index_to` clears orphaned
    /// tx metadata and deletes orphaned `IrysDataTxHeaders` / `IrysCommitments` in
    /// the same transaction as index truncation, while preserving canonical Submit
    /// headers (for Publish-only rollbacks) and canonical commitments re-listed in
    /// rolled-back epoch rollup blocks.
    #[test]
    fn rollback_clears_orphaned_tx_metadata_and_headers_preserving_canonical() {
        use irys_database::{
            commitment_tx_by_txid, get_commitment_tx_metadata, get_data_tx_metadata,
            insert_commitment_tx, insert_tx_header, set_commitment_tx_included_height,
            set_data_tx_included_height, set_data_tx_promoted_height, tx_header_by_txid,
        };
        use irys_types::{
            CommitmentTransaction, CommitmentTransactionV2, CommitmentV2WithMetadata, DataLedger,
            DataTransactionHeader, DataTransactionHeaderV1, DataTransactionHeaderV1WithMetadata,
            DataTransactionLedger, DataTransactionMetadata, H256List, SystemLedger,
            SystemTransactionLedger,
        };

        let dir = TempDirBuilder::new().with_tracing().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = dir.path().to_path_buf();
        let db = DatabaseProvider::for_testing(
            &node_config.base_directory,
            &node_config.irys_cache_data_dir(),
        )
        .expect("open test db");
        let block_index = BlockIndex::new_for_testing(db.clone());
        let num_blocks_in_epoch = 4_u64;

        let make_tx = |id: H256, ledger: DataLedger| {
            DataTransactionHeader::V1(DataTransactionHeaderV1WithMetadata {
                tx: DataTransactionHeaderV1 {
                    id,
                    ledger_id: u32::from(ledger),
                    ..Default::default()
                },
                metadata: DataTransactionMetadata::new(),
            })
        };
        let make_commit = |id: H256| {
            CommitmentTransaction::V2(CommitmentV2WithMetadata::new(CommitmentTransactionV2 {
                id,
                ..Default::default()
            }))
        };

        let kept_submit = make_tx(H256::random(), DataLedger::Publish);
        let orphan_submit = make_tx(H256::random(), DataLedger::Submit);
        let kept_commit = make_commit(H256::random());
        let orphan_commit = make_commit(H256::random());

        let ledger_entry = |ledger: DataLedger, ids: Vec<H256>| DataTransactionLedger {
            ledger_id: u32::from(ledger),
            tx_root: H256::zero(),
            tx_ids: H256List(ids),
            total_chunks: 0,
            expires: None,
            proofs: None,
            required_proof_count: None,
        };

        for height in 0..=4_u64 {
            let mut header = IrysBlockHeader::default();
            header.height = height;
            header.block_hash = H256::from_low_u64_be(height + 10);
            if height == 1 {
                header.data_ledgers = vec![ledger_entry(DataLedger::Submit, vec![kept_submit.id])];
                header.system_ledgers = vec![SystemTransactionLedger {
                    ledger_id: u32::from(SystemLedger::Commitment),
                    tx_ids: H256List(vec![kept_commit.id()]),
                }];
            } else if height == 3 {
                header.data_ledgers = vec![
                    ledger_entry(DataLedger::Publish, vec![kept_submit.id]),
                    ledger_entry(DataLedger::Submit, vec![orphan_submit.id]),
                ];
                header.system_ledgers = vec![SystemTransactionLedger {
                    ledger_id: u32::from(SystemLedger::Commitment),
                    tx_ids: H256List(vec![orphan_commit.id()]),
                }];
            } else if height == 4 {
                // Non-genesis epoch rollup block re-listing `kept_commit`.
                header.system_ledgers = vec![SystemTransactionLedger {
                    ledger_id: u32::from(SystemLedger::Commitment),
                    tx_ids: H256List(vec![kept_commit.id()]),
                }];
            }

            db.update_eyre_at("seed_block", |tx| insert_block_header(tx, &header))
                .expect("insert header");
            block_index
                .push_item(
                    &irys_types::BlockIndexItem {
                        block_hash: header.block_hash,
                        num_ledgers: 0,
                        ledgers: vec![],
                    },
                    height,
                )
                .expect("push block index item");
        }

        db.update_eyre_at("seed_txs", |tx| {
            insert_tx_header(tx, &kept_submit)?;
            insert_tx_header(tx, &orphan_submit)?;
            insert_commitment_tx(tx, &kept_commit)?;
            insert_commitment_tx(tx, &orphan_commit)?;
            set_data_tx_included_height(tx, &kept_submit.id, 1)?;
            set_data_tx_promoted_height(tx, &kept_submit.id, 3)?;
            set_data_tx_included_height(tx, &orphan_submit.id, 3)?;
            set_commitment_tx_included_height(tx, &kept_commit.id(), 1)?;
            set_commitment_tx_included_height(tx, &orphan_commit.id(), 3)?;
            Ok(())
        })
        .expect("seed txs");

        rollback_block_index_to(&db, 2, num_blocks_in_epoch).expect("rollback to height 2");

        assert_eq!(block_index.try_latest_height().expect("latest"), Some(2));
        db.view_eyre(|tx| {
            assert!(get_data_tx_metadata(tx, &orphan_submit.id)?.is_none());
            assert!(tx_header_by_txid(tx, &orphan_submit.id)?.is_none());
            assert!(get_commitment_tx_metadata(tx, &orphan_commit.id())?.is_none());
            assert!(commitment_tx_by_txid(tx, &orphan_commit.id())?.is_none());

            let kept_meta = get_data_tx_metadata(tx, &kept_submit.id)?
                .expect("canonical Submit metadata preserved");
            assert_eq!(kept_meta.included_height, Some(1));
            assert_eq!(kept_meta.promoted_height, None);
            assert!(tx_header_by_txid(tx, &kept_submit.id)?.is_some());

            let kept_commit_meta = get_commitment_tx_metadata(tx, &kept_commit.id())?
                .expect("canonical commitment metadata preserved across epoch rollup");
            assert_eq!(kept_commit_meta.included_height, Some(1));
            assert!(commitment_tx_by_txid(tx, &kept_commit.id())?.is_some());
            Ok(())
        })
        .expect("verify rolled-back tx state");
    }

    /// Regression test for MC-035: rolling back an empty index or a no-op target
    /// (`target_height >= latest`) must never delete `FinalizedBlock`.
    #[test]
    fn rollback_noop_and_empty_index_preserve_finalized_block() {
        let num_blocks_in_epoch = NodeConfig::testing()
            .consensus_config()
            .epoch
            .num_blocks_in_epoch;

        // Case 1: Empty block index with a stored FinalizedBlock record.
        let dir = TempDirBuilder::new().with_tracing().build();
        let mut node_config = NodeConfig::testing();
        node_config.base_directory = dir.path().to_path_buf();
        let empty_db = DatabaseProvider::for_testing(
            &node_config.base_directory,
            &node_config.irys_cache_data_dir(),
        )
        .expect("open empty db");
        let stored_finalized = FinalizedBlock {
            height: 3,
            block_hash: H256::from_low_u64_be(99),
        };
        empty_db
            .update_eyre_at("seed_finalized", |tx| {
                advance_finalized_block(tx, &stored_finalized)
            })
            .expect("store finalized");

        rollback_block_index_to(&empty_db, 0, num_blocks_in_epoch)
            .expect("empty-index rollback is a safe no-op");
        assert_eq!(
            empty_db.view_eyre(finalized_block).expect("read finalized"),
            Some(stored_finalized),
            "empty index must not delete FinalizedBlock"
        );

        // Case 2: Non-empty index where target_height >= latest.
        let (_dir2, db, block_index, headers) = setup_index_with_finalized(5, 3);
        rollback_block_index_to(&db, 5, num_blocks_in_epoch)
            .expect("no-op rollback at current tip");
        assert_eq!(block_index.try_latest_height().expect("latest"), Some(5));
        assert_eq!(
            db.view_eyre(finalized_block).expect("read finalized"),
            Some(FinalizedBlock {
                height: 3,
                block_hash: headers[3].block_hash,
            }),
            "no-op rollback must not touch FinalizedBlock"
        );
    }
}
