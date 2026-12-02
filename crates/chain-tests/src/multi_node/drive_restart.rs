//! Restarting with a changed `.irys_submodules.toml` must not change what any
//! drive holds. Placement keyed on the configured path order let the removal
//! of one dead drive's path move every later drive onto a new partition and
//! wipe it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use irys_chain::IrysNodeCtx;
use irys_config::submodules::StorageSubmodulesConfig;
use irys_domain::{ChunkType, PACKING_PARAMS_FILE_NAME, PACKING_PARAMS_VERSION, PackingParams};
use irys_types::storage::Interval;
use irys_types::{DataLedger, H256, LedgerChunkOffset, NodeConfig, PartitionChunkOffset};

use crate::utils::IrysNodeTest;

const SECONDS_TO_WAIT: usize = 30;
const NUM_SUBMODULES: usize = 5;
/// Enough drives that the genesis miner holds at least three capacity
/// partitions (the other four take one data-ledger slot each).
const NUM_SUBMODULES_WITH_CAPACITY: usize = 8;
const NUM_BLOCKS_IN_EPOCH: u64 = 3;
const MIGRATION_DEPTH: u32 = 2;

/// What a drive holds, keyed by its configured path.
#[derive(Debug, Clone, PartialEq, Eq)]
struct DriveState {
    partition_hash: Option<H256>,
    entropy: Vec<Interval<PartitionChunkOffset>>,
    data: Vec<Interval<PartitionChunkOffset>>,
    reset_incomplete: bool,
    packing_params: Vec<u8>,
    parsed_packing_params: PackingParams,
}

fn drive_states(
    node: &IrysNodeTest<IrysNodeCtx>,
    paths: &[PathBuf],
) -> BTreeMap<PathBuf, DriveState> {
    let base = node.node_ctx.config.node_config.base_directory.clone();
    node.node_ctx
        .storage_modules_guard
        .read()
        .iter()
        .map(|sm| {
            // A module's id is its index in the configured path list.
            let path = paths[sm.id].clone();
            let params_path = base.join(&path).join(PACKING_PARAMS_FILE_NAME);
            let params = std::fs::read(&params_path).expect("packing params file");
            (
                path,
                DriveState {
                    partition_hash: sm.partition_hash(),
                    entropy: sm.get_intervals(ChunkType::Entropy),
                    data: sm.get_intervals(ChunkType::Data),
                    reset_incomplete: sm.reset_incomplete(),
                    packing_params: params,
                    parsed_packing_params: PackingParams::from_toml(params_path)
                        .expect("packing params to parse"),
                },
            )
        })
        .collect()
}

/// Rewrites `.irys_submodules.toml` the way an operator edits it.
fn write_submodule_paths(base: &Path, paths: &[PathBuf]) -> eyre::Result<()> {
    StorageSubmodulesConfig {
        is_using_hardcoded_paths: true,
        submodule_paths: paths.to_vec(),
    }
    .write_to(base)?;
    Ok(())
}

/// One 32-byte chunk stored as `Data` at Submit ledger offset 0. A drive that
/// was wiped and packed again holds entropy there, not these bytes.
const SENTINEL: [u8; 32] = [0x5A; 32];

/// A genesis node with `num_submodules` drives, mined through two epochs with
/// every drive packed and the [`SENTINEL`] chunk stored. Returns the node, its
/// base directory, the configured paths and what each drive holds.
async fn mined_node(
    num_submodules: usize,
) -> eyre::Result<(
    IrysNodeTest<IrysNodeCtx>,
    PathBuf,
    Vec<PathBuf>,
    BTreeMap<PathBuf, DriveState>,
)> {
    let mut config = NodeConfig::testing_with_epochs(NUM_BLOCKS_IN_EPOCH as usize);
    config.consensus.get_mut().chunk_size = 32;
    config.consensus.get_mut().block_migration_depth = MIGRATION_DEPTH;

    let node = IrysNodeTest::new_genesis(config);
    let base = node.cfg.base_directory.clone();
    let paths =
        StorageSubmodulesConfig::load_for_test(base.clone(), num_submodules)?.submodule_paths;
    let node = node
        .start_and_wait_for_packing("GENESIS", SECONDS_TO_WAIT)
        .await;

    let signer = node.node_ctx.config.irys_signer();
    let tx = node
        .post_data_tx(node.get_anchor().await?, SENTINEL.to_vec(), &signer)
        .await;
    node.post_chunk_32b(&tx, 0, &[SENTINEL]).await;

    // Two epochs, then migrate the last epoch block so the restarted node
    // computes the same epoch snapshot it stopped with.
    let last_epoch = 2 * NUM_BLOCKS_IN_EPOCH;
    node.mine_blocks(last_epoch as usize + MIGRATION_DEPTH as usize)
        .await?;
    node.wait_for_block_in_index(last_epoch, false, SECONDS_TO_WAIT)
        .await?;
    node.wait_for_packing(SECONDS_TO_WAIT).await;
    node.verify_migrated_chunk_32b(
        DataLedger::Submit,
        LedgerChunkOffset::from(0),
        &SENTINEL,
        SENTINEL.len() as u64,
    )
    .await;

    let before = drive_states(&node, &paths);
    assert_eq!(before.len(), num_submodules, "{before:#?}");
    for (path, state) in &before {
        assert!(
            state.partition_hash.is_some(),
            "{path:?} holds no partition before the restart: {before:#?}"
        );
        assert!(!state.entropy.is_empty(), "{path:?} is not packed");
    }
    assert!(
        before.values().any(|state| !state.data.is_empty()),
        "a drive holds the sentinel chunk as Data: {before:#?}"
    );
    Ok((node, base, paths, before))
}

#[derive(Debug, Clone, Copy)]
enum PackingParamsComparison {
    Exact,
    AllowV2Stamp,
}

/// Every drive in `after` holds what it held in `before`, and none was reset.
fn assert_unchanged(
    before: &BTreeMap<PathBuf, DriveState>,
    after: &BTreeMap<PathBuf, DriveState>,
    packing_params_comparison: PackingParamsComparison,
    chain_id: u64,
    genesis_hash: H256,
) {
    for (path, state) in after {
        let old = &before[path];
        assert_eq!(
            state.partition_hash, old.partition_hash,
            "{path:?} changed partition"
        );
        assert_eq!(state.entropy, old.entropy, "{path:?} entropy changed");
        assert_eq!(state.data, old.data, "{path:?} Data intervals changed");
        assert!(!state.reset_incomplete, "{path:?} was reset");
        match packing_params_comparison {
            PackingParamsComparison::Exact => assert_eq!(
                String::from_utf8_lossy(&state.packing_params),
                String::from_utf8_lossy(&old.packing_params),
                "{path:?} packing params file changed"
            ),
            PackingParamsComparison::AllowV2Stamp => {
                let old_params = old.parsed_packing_params;
                let new_params = state.parsed_packing_params;
                assert_eq!(
                    new_params.packing_address, old_params.packing_address,
                    "{path:?} packing address changed"
                );
                assert_eq!(
                    new_params.partition_hash, old_params.partition_hash,
                    "{path:?} packing params partition changed"
                );
                assert_eq!(
                    new_params.ledger, old_params.ledger,
                    "{path:?} packing params ledger changed"
                );
                assert_eq!(
                    new_params.slot, old_params.slot,
                    "{path:?} packing params slot changed"
                );

                let mut normalized = new_params;
                match new_params.version {
                    None => {}
                    Some(PACKING_PARAMS_VERSION) => {
                        assert_eq!(
                            new_params.chain_id,
                            Some(chain_id),
                            "{path:?} stamped with the wrong chain id"
                        );
                        assert_eq!(
                            new_params.genesis_hash,
                            Some(genesis_hash),
                            "{path:?} stamped with the wrong genesis hash"
                        );
                        normalized.version = old_params.version;
                        normalized.chain_id = old_params.chain_id;
                        normalized.genesis_hash = old_params.genesis_hash;
                        normalized.assigned_height = old_params.assigned_height;
                        normalized.last_updated_height = old_params.last_updated_height;
                    }
                    version => panic!("{path:?} has unexpected packing params version {version:?}"),
                }
                assert_eq!(
                    normalized, old_params,
                    "{path:?} packing params changed by more than a v2 stamp"
                );
            }
        }
    }
}

/// Starts a genesis node with five drives, mines through two epochs, stops it,
/// rewrites the submodule list with `edit`, starts it again and checks that
/// every configured drive kept its partition, entropy and packing file.
async fn restart_with_edited_paths(
    edit: impl FnOnce(&[PathBuf]) -> Vec<PathBuf>,
) -> eyre::Result<()> {
    restart_with_edited_paths_after_stop(
        NUM_SUBMODULES,
        |paths, _| edit(paths),
        |_, _, _| Ok(()),
        PackingParamsComparison::Exact,
    )
    .await
}

async fn restart_with_edited_paths_after_stop(
    num_submodules: usize,
    edit: impl FnOnce(&[PathBuf], &BTreeMap<PathBuf, DriveState>) -> Vec<PathBuf>,
    after_stop: impl FnOnce(&Path, &[PathBuf], &mut BTreeMap<PathBuf, DriveState>) -> eyre::Result<()>,
    packing_params_comparison: PackingParamsComparison,
) -> eyre::Result<()> {
    let (node, base, paths_before, mut before) = mined_node(num_submodules).await?;
    let chain_id = node.node_ctx.config.consensus.chain_id;
    let genesis_hash = node.node_ctx.genesis_hash;

    let stopped = node.stop().await;
    after_stop(&base, &paths_before, &mut before)?;
    let paths_after = edit(&paths_before, &before);
    let removed_files: Vec<_> = paths_before
        .iter()
        .filter(|path| !paths_after.contains(path))
        .map(|path| Ok((path.clone(), files_under(&base.join(path))?)))
        .collect::<eyre::Result<_>>()?;
    write_submodule_paths(&base, &paths_after)?;
    let node = stopped.start().await;
    node.wait_for_packing(SECONDS_TO_WAIT).await;

    let after = drive_states(&node, &paths_after);
    assert_eq!(
        after.keys().collect::<Vec<_>>(),
        {
            let mut kept: Vec<_> = paths_after.iter().collect();
            kept.sort();
            kept
        },
        "every configured drive is opened"
    );
    assert_unchanged(
        &before,
        &after,
        packing_params_comparison,
        chain_id,
        genesis_hash,
    );
    // When every drive that held Data is still configured, the sentinel is
    // served with the same bytes: its Data was kept, not regenerated as
    // entropy by a wipe and repack.
    let sentinel_kept = before
        .iter()
        .filter(|(_, state)| !state.data.is_empty())
        .all(|(path, _)| after.contains_key(path));
    if sentinel_kept {
        node.verify_migrated_chunk_32b(
            DataLedger::Submit,
            LedgerChunkOffset::from(0),
            &SENTINEL,
            SENTINEL.len() as u64,
        )
        .await;
    }
    for (path, files_before) in removed_files {
        assert_eq!(
            files_under(&base.join(&path))?,
            files_before,
            "removed drive {path:?} changed during restart"
        );
    }

    node.stop().await;
    Ok(())
}

/// Every file under `dir`, by path relative to it, with its bytes.
fn files_under(dir: &Path) -> eyre::Result<BTreeMap<PathBuf, Vec<u8>>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(path.strip_prefix(dir)?.to_path_buf(), std::fs::read(&path)?);
            }
        }
    }
    Ok(files)
}

/// A drive whose packing file is garbage at startup stops the node: startup
/// fails with an error naming that drive, and no drive is skipped. Nothing on
/// the corrupt drive changes (no reset marker, no rewritten file). (A second
/// start in the same process is not attempted: the failed start's Reth
/// database lock outlives it in this harness.)
#[test_log::test(tokio::test)]
async fn heavy_restart_with_a_corrupt_drive_file_fails_naming_the_drive() -> eyre::Result<()> {
    let (node, base, paths, _before) = mined_node(NUM_SUBMODULES).await?;

    let stopped = node.stop().await;
    let corrupt = paths[1].clone();
    let corrupt_dir = base.join(&corrupt);
    let params_path = corrupt_dir.join(PACKING_PARAMS_FILE_NAME);
    let garbage: &[u8] = b"partition_hash = [[[ not toml \xff\x00";
    std::fs::write(&params_path, garbage)?;
    let corrupt_files = files_under(&corrupt_dir)?;

    let Err((err, _stopped)) = stopped.try_start().await else {
        panic!("a node with a corrupt drive file must not start");
    };
    let message = format!("{err:#}");
    assert!(
        message.contains(&format!("drive {}", corrupt.display())),
        "the startup error does not name the drive: {message}"
    );
    assert!(
        message.contains("cannot be read"),
        "the startup error does not give the reason: {message}"
    );
    assert_eq!(
        std::fs::read(&params_path)?,
        garbage,
        "the corrupt packing file is left as it was"
    );
    assert!(
        files_under(&corrupt_dir)? == corrupt_files,
        "nothing on the corrupt drive changed (no reset marker, no write)"
    );
    Ok(())
}

/// Removing one drive's path leaves every other drive as it was.
#[test_log::test(tokio::test)]
async fn heavy_restart_with_a_path_removed_changes_no_drive() -> eyre::Result<()> {
    restart_with_edited_paths(|paths| {
        let mut kept = paths.to_vec();
        kept.remove(1);
        kept
    })
    .await
}

/// Rewrites a drive's packing file in the v1 format older releases wrote: no
/// version, chain id, genesis hash or assigned height, and the given
/// `last_updated_height`. Records the new file in `before`.
fn rewrite_as_v1(
    base: &Path,
    path: &Path,
    last_updated_height: impl FnOnce(Option<u64>) -> Option<u64>,
    before: &mut BTreeMap<PathBuf, DriveState>,
) -> eyre::Result<()> {
    let params_path = base.join(path).join(PACKING_PARAMS_FILE_NAME);
    let mut params = PackingParams::from_toml(&params_path)?;
    params.version = None;
    params.chain_id = None;
    params.genesis_hash = None;
    params.assigned_height = None;
    params.last_updated_height = last_updated_height(params.last_updated_height);
    params.write_to_disk(&params_path)?;

    let written = PackingParams::from_toml(&params_path)?;
    assert_eq!(written.version, None, "{path:?} was not written as v1");
    let old = before.get_mut(path).expect("every drive was recorded");
    old.packing_params = std::fs::read(&params_path)?;
    old.parsed_packing_params = written;
    Ok(())
}

/// Legacy v1 drive files remain assigned when one configured path is removed.
#[test_log::test(tokio::test)]
async fn heavy_restart_with_v1_drive_files_and_a_path_removed_changes_no_drive() -> eyre::Result<()>
{
    restart_with_edited_paths_after_stop(
        NUM_SUBMODULES,
        |paths, _| {
            let mut kept = paths.to_vec();
            kept.remove(1);
            kept
        },
        |base, paths, before| {
            for (index, path) in paths.iter().enumerate() {
                rewrite_as_v1(
                    base,
                    path,
                    |height| match index % 3 {
                        0 => None,
                        1 => Some(height.expect("v2 packing params have a height")),
                        _ => Some(1_000_000),
                    },
                    before,
                )?;
            }
            Ok(())
        },
        PackingParamsComparison::AllowV2Stamp,
    )
    .await
}

/// Three capacity drives or more, v1 files with no height, and the drive that
/// holds the lowest capacity partition hash removed. Placement that walked
/// capacity partitions in hash order and stopped at the first one no drive
/// holds left every later capacity drive unassigned, and opening it wiped it.
#[test_log::test(tokio::test)]
async fn heavy_restart_with_the_first_capacity_drive_removed_changes_no_drive() -> eyre::Result<()>
{
    restart_with_edited_paths_after_stop(
        NUM_SUBMODULES_WITH_CAPACITY,
        |paths, before| {
            let mut capacity: Vec<_> = before
                .iter()
                .filter(|(_, state)| state.parsed_packing_params.ledger.is_none())
                .map(|(path, state)| (state.partition_hash, path.clone()))
                .collect();
            capacity.sort();
            assert!(
                capacity.len() >= 3,
                "two capacity drives or more follow the removed one: {before:#?}"
            );
            let removed = &capacity[0].1;
            paths
                .iter()
                .filter(|path| *path != removed)
                .cloned()
                .collect()
        },
        |base, paths, before| {
            for path in paths {
                rewrite_as_v1(base, path, |_| None, before)?;
            }
            Ok(())
        },
        PackingParamsComparison::AllowV2Stamp,
    )
    .await
}

/// Reversing the drive list leaves every drive as it was.
#[test_log::test(tokio::test)]
async fn heavy_restart_with_paths_reordered_changes_no_drive() -> eyre::Result<()> {
    restart_with_edited_paths(|paths| paths.iter().rev().cloned().collect()).await
}
