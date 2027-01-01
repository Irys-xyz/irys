use eyre::Context as _;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use irys_database::reth_db::mdbx::DatabaseArguments;
use irys_database::reth_db::{Database as _, DatabaseEnv, DatabaseEnvKind};
use irys_database::snapshot::{CopyFlags, copy_dir_recursive, copy_mdbx_env, strip_node_local};
use irys_database::tables::ConsensusTables;
use irys_database::{
    IrysDatabaseArgs as _, block_index_latest_height, database_schema_version, open_or_create_db,
};
use irys_reth_node_bridge::snapshot::snapshot_reth_state;
use irys_types::H256;
use reth_node_core::version::default_client_version;

use super::archive;
use super::manifest::{MANIFEST_FILENAME, SNAPSHOT_FORMAT_VERSION, SnapshotManifest};
use super::{
    BLOCK_INDEX_SUBDIR, GENESIS_COMMITMENTS_FILE, GENESIS_FILE, IRYS_CACHE_SUBDIR,
    IRYS_CONSENSUS_SUBDIR, RETH_SUBDIR, VerifiedGenesis, verify_consensus_db_genesis,
    verify_genesis_sidecars,
};

#[derive(Debug, Clone)]
pub(crate) struct ExportOpts {
    pub data_dir: PathBuf,
    pub output: PathBuf,
    pub include_caches: bool,
    pub chain_id: u64,
    pub expected_genesis_hash: Option<H256>,
    pub copy_flags: CopyFlags,
}

pub(crate) fn run_export(opts: ExportOpts) -> eyre::Result<()> {
    if !opts.data_dir.is_dir() {
        eyre::bail!(
            "source data dir {} does not exist or is not a directory",
            opts.data_dir.display()
        );
    }
    verify_output_path_disjoint_from_data_dir(&opts.data_dir, &opts.output)?;

    let staging = tempfile::TempDir::new().context("creating snapshot staging directory")?;
    let staging_path = staging.path();

    let (effective_schema_version, source_tip, verified_genesis) =
        snapshot_irys_consensus(&opts, staging_path)?;
    copy_block_index(&opts, staging_path)?;
    copy_genesis_files(&opts, staging_path)?;
    verify_genesis_sidecars(staging_path, &verified_genesis, opts.chain_id)?;
    let reth_tip = snapshot_reth(&opts, staging_path)?;

    let files = archive::build_file_list(staging_path)?;
    let manifest = SnapshotManifest {
        format_version: SNAPSHOT_FORMAT_VERSION,
        chain_id: opts.chain_id,
        genesis_block_hash: verified_genesis.block_hash,
        irys_schema_version: effective_schema_version,
        irys_tip_height: source_tip,
        reth_tip_height: reth_tip,
        includes_caches: opts.include_caches,
        created_at_unix_secs: now_unix_secs(),
        created_by: env!("CARGO_PKG_VERSION").to_owned(),
        files,
    };
    write_manifest(staging_path, &manifest)?;
    archive::pack(staging_path, &opts.output)
}

/// Resolve `path` to an absolute canonical path even when the leaf (or trailing
/// suffix) does not yet exist on disk. Existing prefixes (including symlinks)
/// are canonicalized via `std::fs::canonicalize`; non-existent trailing
/// components are normalized lexically.
fn resolve_path_for_overlap_check(path: &Path) -> eyre::Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .context("reading current working directory")?
            .join(path)
    };
    if absolute.exists() {
        return std::fs::canonicalize(&absolute)
            .with_context(|| format!("canonicalizing {}", absolute.display()));
    }
    let mut existing = absolute.as_path();
    let mut missing_tail: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        let Some(name) = existing.file_name() else {
            break;
        };
        missing_tail.push(name.to_os_string());
        let Some(parent) = existing.parent() else {
            break;
        };
        existing = parent;
    }
    let mut resolved = std::fs::canonicalize(existing)
        .with_context(|| format!("canonicalizing ancestor {}", existing.display()))?;
    for part in missing_tail.into_iter().rev() {
        for comp in Path::new(&part).components() {
            match comp {
                Component::Normal(seg) => resolved.push(seg),
                Component::ParentDir => {
                    resolved.pop();
                }
                Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            }
        }
    }
    Ok(resolved)
}

/// Refuse to write a snapshot output that targets a directory, aliases or lies
/// inside `--data-dir`, is an ancestor of `--data-dir`, or has a missing parent.
fn verify_output_path_disjoint_from_data_dir(data_dir: &Path, output: &Path) -> eyre::Result<()> {
    let canonical_data_dir = std::fs::canonicalize(data_dir)
        .with_context(|| format!("canonicalizing data dir {}", data_dir.display()))?;
    if output.is_dir() {
        eyre::bail!(
            "snapshot output path {} is a directory; provide a file path",
            output.display()
        );
    }
    let output_parent = match output.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !output_parent.is_dir() {
        eyre::bail!(
            "snapshot output parent directory {} does not exist or is not a directory",
            output_parent.display()
        );
    }
    let resolved_output = resolve_path_for_overlap_check(output)?;
    if resolved_output == canonical_data_dir
        || resolved_output.starts_with(&canonical_data_dir)
        || canonical_data_dir.starts_with(&resolved_output)
    {
        eyre::bail!(
            "snapshot output {} overlaps source --data-dir {}; choose an output path outside --data-dir",
            output.display(),
            data_dir.display()
        );
    }
    // Also reject a symlink inside `--data-dir` whose target points outside (or
    // a dangling symlink pointing into `--data-dir`).
    let canonical_parent = std::fs::canonicalize(output_parent)
        .with_context(|| format!("canonicalizing output parent {}", output_parent.display()))?;
    if canonical_parent == canonical_data_dir || canonical_parent.starts_with(&canonical_data_dir) {
        eyre::bail!(
            "snapshot output {} resides inside source --data-dir {}; choose an output path outside --data-dir",
            output.display(),
            data_dir.display()
        );
    }
    Ok(())
}

/// Open the source consensus DB read-only, verify its genesis block and
/// commitment `chain_id`, snapshot it into staging, then strip node-local
/// tables from the copy. Returns `(schema_version, tip_height, verified_genesis)`.
/// A source DB with no schema-version stamp is a hard error: stamping the
/// archive with this binary's version would let the importer's schema gate pass
/// for un-migrated state.
fn snapshot_irys_consensus(
    opts: &ExportOpts,
    staging: &Path,
) -> eyre::Result<(u32, Option<u64>, VerifiedGenesis)> {
    let src_path = opts.data_dir.join(IRYS_CONSENSUS_SUBDIR);
    if !src_path.is_dir() {
        eyre::bail!(
            "expected Irys consensus DB at {} (is --data-dir correct?)",
            src_path.display()
        );
    }

    let (schema_version, tip_height, verified_genesis) = {
        let src_db = open_irys_db_ro(&src_path)?;
        let mut tx = src_db.tx().context("begin source consensus RO tx")?;
        let schema = database_schema_version(&mut tx)
            .context("reading source schema version")?
            .ok_or_else(|| {
                eyre::eyre!(
                    "source consensus DB at {} has no schema-version stamp; start the \
                     node once so startup migrations write it, then re-run the export",
                    src_path.display()
                )
            })?;
        let verified_genesis =
            verify_consensus_db_genesis(&tx, opts.chain_id, opts.expected_genesis_hash)
                .with_context(|| {
                    format!(
                        "verifying genesis identity in source consensus DB at {}",
                        src_path.display()
                    )
                })?;
        let tip = block_index_latest_height(&tx).context("reading source tip height")?;

        let dest = staging.join(IRYS_CONSENSUS_SUBDIR);
        copy_mdbx_env(&src_db, &dest, opts.copy_flags).context("copying Irys consensus mdbx")?;

        if opts.include_caches && schema >= u32::from(irys_types::DatabaseVersion::V4) {
            let cache_src = opts.data_dir.join(IRYS_CACHE_SUBDIR);
            let cache = open_irys_db_ro(&cache_src).context("opening source cache DB")?;
            copy_mdbx_env(&cache, &staging.join(IRYS_CACHE_SUBDIR), opts.copy_flags)
                .context("copying Irys cache mdbx")?;
        }

        (schema, tip, verified_genesis)
    };

    let dest_path = staging.join(IRYS_CONSENSUS_SUBDIR);
    let copy_db = open_or_create_db(
        &dest_path,
        ConsensusTables::ALL,
        DatabaseArguments::irys_default(irys_types::DbSyncMode::SafeNoSync)
            .context("default db args for copy")?,
    )
    .with_context(|| format!("opening copied Irys consensus at {}", dest_path.display()))?;
    strip_node_local(&copy_db, opts.include_caches)
        .context("stripping node-local rows from Irys consensus copy")?;
    drop(copy_db);

    Ok((schema_version, tip_height, verified_genesis))
}

fn copy_block_index(opts: &ExportOpts, staging: &Path) -> eyre::Result<()> {
    let src = opts.data_dir.join(BLOCK_INDEX_SUBDIR);
    if !src.is_dir() {
        // Some Irys versions migrate block_index entries into the consensus DB
        // and stop maintaining the on-disk files. Absence is not an error.
        return Ok(());
    }
    let dest = staging.join(BLOCK_INDEX_SUBDIR);
    copy_dir_recursive(&src, &dest)
        .with_context(|| format!("copying block_index from {}", src.display()))
}

fn copy_genesis_files(opts: &ExportOpts, staging: &Path) -> eyre::Result<()> {
    for name in [GENESIS_FILE, GENESIS_COMMITMENTS_FILE] {
        let src = opts.data_dir.join(name);
        if !src.is_file() {
            continue;
        }
        let dest = staging.join(name);
        std::fs::copy(&src, &dest)
            .with_context(|| format!("copying {} to {}", src.display(), dest.display()))?;
    }
    Ok(())
}

fn snapshot_reth(opts: &ExportOpts, staging: &Path) -> eyre::Result<Option<u64>> {
    let src = opts.data_dir.join(RETH_SUBDIR);
    if !src.is_dir() {
        eyre::bail!(
            "expected Reth state dir at {} (is --data-dir correct?)",
            src.display()
        );
    }
    let dest = staging.join(RETH_SUBDIR);
    snapshot_reth_state(&src, &dest, opts.copy_flags).context("snapshotting Reth state")
}

fn open_irys_db_ro(path: &Path) -> eyre::Result<DatabaseEnv> {
    DatabaseEnv::open(
        path,
        DatabaseEnvKind::RO,
        DatabaseArguments::new(default_client_version())
            .with_log_level(None)
            .with_exclusive(Some(false)),
    )
    .with_context(|| format!("opening Irys DB RO at {}", path.display()))
}

fn write_manifest(staging: &Path, manifest: &SnapshotManifest) -> eyre::Result<()> {
    let path = staging.join(MANIFEST_FILENAME);
    let contents =
        serde_json::to_string_pretty(manifest).context("serializing snapshot manifest")?;
    std::fs::write(&path, contents)
        .with_context(|| format!("writing manifest to {}", path.display()))
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::archive::unpack;
    use crate::snapshot::test_fixtures::{insert_signed_genesis, signed_genesis};
    use irys_chain::genesis_utilities::save_genesis_block_to_disk;
    use irys_database::insert_peer_list_item;
    use irys_database::reth_db::cursor::DbCursorRO as _;
    use irys_database::reth_db::transaction::DbTx as _;
    use irys_database::tables::{IrysBlockHeaders, PeerListItems};
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{IrysAddress, IrysPeerId, PeerAddress, PeerListItem, PeerScore};
    use std::sync::Arc;

    fn make_peer(byte: u8) -> (IrysPeerId, PeerListItem) {
        let addr = IrysAddress::repeat_byte(byte);
        let peer_id = IrysPeerId::from(addr);
        let item = PeerListItem {
            peer_id,
            mining_address: addr,
            reputation_score: PeerScore::new(50),
            response_time: 5,
            address: PeerAddress {
                gossip: "127.0.0.1:1".parse().unwrap(),
                api: "127.0.0.1:2".parse().unwrap(),
                execution: Default::default(),
            },
            last_seen: 0,
            is_online: true,
            protocol_version: Default::default(),
            ..Default::default()
        };
        (peer_id, item)
    }

    fn populate_irys_db(env: &DatabaseEnv, chain_id: u64) -> irys_types::IrysBlockHeader {
        let (genesis, commitments) = signed_genesis(chain_id);
        env.update(|tx| insert_signed_genesis(tx, &genesis, &commitments))
            .expect("insert genesis outer")
            .expect("insert genesis inner");

        let (peer_a, item_a) = make_peer(0xA0);
        let (peer_b, item_b) = make_peer(0xB0);
        env.update(|tx| {
            insert_peer_list_item(tx, &peer_a, &item_a)?;
            insert_peer_list_item(tx, &peer_b, &item_b)?;
            Ok::<(), eyre::Report>(())
        })
        .expect("insert peers")
        .expect("insert peers ok");

        // Real nodes stamp this at startup via `ensure_db_version_compatible`;
        // export now hard-errors on its absence, so fixtures must stamp it too.
        env.update(|tx| {
            irys_database::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)
        })
        .expect("stamp schema outer")
        .expect("stamp schema inner");

        genesis
    }

    fn populate_reth_db(path: &Path) {
        let env = DatabaseEnv::open(
            path,
            DatabaseEnvKind::RW,
            DatabaseArguments::new(default_client_version())
                .with_log_level(None)
                .with_exclusive(Some(false)),
        )
        .expect("open reth rw");
        env.update(|_tx| Ok::<(), eyre::Report>(()))
            .expect("rw outer")
            .expect("rw inner");
    }

    fn build_fixture_data_dir(chain_id: u64) -> (tempfile::TempDir, PathBuf, irys_types::H256) {
        let dir = TempDirBuilder::new().build();
        let data_dir = dir.path().to_path_buf();

        let irys_path = data_dir.join(IRYS_CONSENSUS_SUBDIR);
        let irys_db = open_or_create_db(
            &irys_path,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open irys db");
        let genesis = populate_irys_db(&irys_db, chain_id);
        drop(irys_db);

        let block_index = data_dir.join(BLOCK_INDEX_SUBDIR);
        std::fs::create_dir(&block_index).expect("mk block_index");
        std::fs::write(block_index.join("supply_state.dat"), [0_u8; 50])
            .expect("write supply_state");

        save_genesis_block_to_disk(Arc::new(genesis.clone()), &data_dir).expect("write genesis");

        let reth_dir = data_dir.join(RETH_SUBDIR);
        let reth_db_dir = reth_dir.join("db");
        std::fs::create_dir_all(&reth_db_dir).expect("mk reth db");
        populate_reth_db(&reth_db_dir);
        let static_files = reth_dir.join("static_files");
        std::fs::create_dir(&static_files).expect("mk static_files");
        std::fs::write(static_files.join("headers.jf"), b"hdr").expect("write seg");

        // Node-local sidecars that must NOT survive.
        std::fs::write(reth_dir.join("jwt.hex"), b"secret").expect("write jwt");

        (dir, data_dir, genesis.block_hash)
    }

    fn peer_count(env: &DatabaseEnv) -> usize {
        let tx = env.tx().expect("ro tx");
        let mut cursor = tx.cursor_read::<PeerListItems>().expect("cursor");
        let mut n = 0;
        while cursor.next().expect("walk").is_some() {
            n += 1;
        }
        n
    }

    fn block_count(env: &DatabaseEnv) -> usize {
        let tx = env.tx().expect("ro tx");
        let mut cursor = tx.cursor_read::<IrysBlockHeaders>().expect("cursor");
        let mut n = 0;
        while cursor.next().expect("walk").is_some() {
            n += 1;
        }
        n
    }

    #[test]
    fn end_to_end_export_archive() {
        let (_data_keep, data_dir, block_hash) = build_fixture_data_dir(12345);
        let out_dir = TempDirBuilder::new().build();
        let archive_path = out_dir.path().join("snap.tar.zst");

        run_export(ExportOpts {
            data_dir,
            output: archive_path.clone(),
            include_caches: false,
            chain_id: 12345,
            expected_genesis_hash: Some(block_hash),
            copy_flags: CopyFlags {
                compact: true,
                throttle_mvcc: true,
            },
        })
        .expect("export runs");

        assert!(archive_path.is_file(), "archive produced");

        let unpack_dir = TempDirBuilder::new().build();
        let manifest = unpack(&archive_path, unpack_dir.path()).expect("unpack");
        assert_eq!(manifest.chain_id, 12345);
        assert_eq!(manifest.genesis_block_hash, block_hash);
        assert_eq!(manifest.format_version, SNAPSHOT_FORMAT_VERSION);
        assert!(!manifest.includes_caches);

        let extracted_irys = unpack_dir.path().join(IRYS_CONSENSUS_SUBDIR);
        let extracted_reth_db = unpack_dir.path().join(RETH_SUBDIR).join("db");
        let extracted_reth_seg = unpack_dir
            .path()
            .join(RETH_SUBDIR)
            .join("static_files/headers.jf");
        let extracted_genesis = unpack_dir.path().join(GENESIS_FILE);
        let extracted_supply = unpack_dir
            .path()
            .join(BLOCK_INDEX_SUBDIR)
            .join("supply_state.dat");

        assert!(extracted_irys.join("mdbx.dat").is_file());
        assert!(extracted_reth_db.join("mdbx.dat").is_file());
        assert!(extracted_reth_seg.is_file());
        assert!(extracted_genesis.is_file());
        assert!(extracted_supply.is_file());
        assert!(
            !unpack_dir.path().join(RETH_SUBDIR).join("jwt.hex").exists(),
            "node-local jwt.hex was not exported"
        );

        // Re-open the extracted Irys DB and verify that peers were stripped
        // but the specific block header survives.
        let copy_db = open_or_create_db(
            &extracted_irys,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open extracted irys db");
        assert_eq!(peer_count(&copy_db), 0, "peers stripped");
        assert_eq!(block_count(&copy_db), 1, "block header carried over");
        let tx = copy_db.tx().expect("ro tx");
        assert!(
            tx.get::<IrysBlockHeaders>(block_hash)
                .expect("get header")
                .is_some(),
            "specific block_hash {:?} preserved",
            block_hash
        );
    }

    #[test]
    fn export_fails_when_data_dir_missing() {
        let missing = std::path::PathBuf::from("/this/path/should/not/exist/at/all");
        let out_dir = TempDirBuilder::new().build();
        let err = run_export(ExportOpts {
            data_dir: missing,
            output: out_dir.path().join("snap.tar.zst"),
            include_caches: false,
            chain_id: 1,
            expected_genesis_hash: None,
            copy_flags: CopyFlags::default(),
        })
        .unwrap_err();
        assert!(err.to_string().contains("does not exist"), "got: {err}");
    }

    /// Fix #4: a source consensus DB with no `DBSchemaVersion` stamp must abort
    /// the export rather than silently label the archive with this binary's
    /// version (which would defeat the importer's schema gate).
    #[test]
    fn export_fails_when_source_db_has_no_schema_version() {
        let dir = TempDirBuilder::new().build();
        let data_dir = dir.path().to_path_buf();
        let irys_path = data_dir.join(IRYS_CONSENSUS_SUBDIR);
        let db = open_or_create_db(
            &irys_path,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open irys db");
        drop(db);

        let out_dir = TempDirBuilder::new().build();
        let err = run_export(ExportOpts {
            data_dir,
            output: out_dir.path().join("snap.tar.zst"),
            include_caches: false,
            chain_id: 1,
            expected_genesis_hash: None,
            copy_flags: CopyFlags::default(),
        })
        .unwrap_err();
        assert!(
            err.to_string().contains("no schema-version stamp"),
            "got: {err}"
        );
    }

    #[test]
    fn export_rejects_chain_id_and_genesis_mismatch_against_db() {
        let (_keep, data_dir, genesis_hash) = build_fixture_data_dir(12345);
        let out_dir = TempDirBuilder::new().build();

        // Wrong chain_id must be rejected even though .irys_genesis.json is untouched.
        let err = run_export(ExportOpts {
            data_dir: data_dir.clone(),
            output: out_dir.path().join("wrong-chain.tar.zst"),
            include_caches: false,
            chain_id: 99999,
            expected_genesis_hash: None,
            copy_flags: CopyFlags::default(),
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("chain_id"),
            "expected chain_id mismatch from DB commitment, got: {err:#}"
        );

        // Wrong expected_genesis_hash must be rejected.
        let err = run_export(ExportOpts {
            data_dir: data_dir.clone(),
            output: out_dir.path().join("wrong-genesis.tar.zst"),
            include_caches: false,
            chain_id: 12345,
            expected_genesis_hash: Some(H256::repeat_byte(0xEE)),
            copy_flags: CopyFlags::default(),
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("genesis"),
            "expected genesis mismatch, got: {err:#}"
        );

        // Tampered .irys_genesis.json sidecar that disagrees with the DB must be rejected.
        let (other_genesis, _) = signed_genesis(12345);
        save_genesis_block_to_disk(Arc::new(other_genesis), &data_dir).unwrap();
        let err = run_export(ExportOpts {
            data_dir,
            output: out_dir.path().join("tampered-sidecar.tar.zst"),
            include_caches: false,
            chain_id: 12345,
            expected_genesis_hash: Some(genesis_hash),
            copy_flags: CopyFlags::default(),
        })
        .unwrap_err();
        assert!(
            format!("{err:#}").contains(GENESIS_FILE),
            "expected sidecar mismatch error, got: {err:#}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn export_rejects_output_overlapping_data_dir_without_destroying_source() {
        let (_keep, data_dir, genesis_hash) = build_fixture_data_dir(12345);
        let original_mdbx = std::fs::read(data_dir.join(IRYS_CONSENSUS_SUBDIR).join("mdbx.dat"))
            .expect("read original mdbx");

        // 1. Direct path inside --data-dir (targeting live mdbx.dat).
        let err = run_export(ExportOpts {
            data_dir: data_dir.clone(),
            output: data_dir.join(IRYS_CONSENSUS_SUBDIR).join("mdbx.dat"),
            include_caches: false,
            chain_id: 12345,
            expected_genesis_hash: Some(genesis_hash),
            copy_flags: CopyFlags::default(),
        })
        .unwrap_err();
        assert!(err.to_string().contains("overlaps"), "got: {err}");
        assert_eq!(
            std::fs::read(data_dir.join(IRYS_CONSENSUS_SUBDIR).join("mdbx.dat")).unwrap(),
            original_mdbx,
            "source mdbx.dat must not be truncated"
        );

        // 2. Non-existent file inside --data-dir.
        let err = run_export(ExportOpts {
            data_dir: data_dir.clone(),
            output: data_dir.join("snap.tar.zst"),
            include_caches: false,
            chain_id: 12345,
            expected_genesis_hash: Some(genesis_hash),
            copy_flags: CopyFlags::default(),
        })
        .unwrap_err();
        assert!(err.to_string().contains("overlaps"), "got: {err}");

        // 3. Symlink outside --data-dir pointing into --data-dir.
        let link_dir = TempDirBuilder::new().build();
        let symlink_into_data = link_dir.path().join("alias");
        std::os::unix::fs::symlink(&data_dir, &symlink_into_data).expect("symlink");
        let err = run_export(ExportOpts {
            data_dir,
            output: symlink_into_data.join("snap.tar.zst"),
            include_caches: false,
            chain_id: 12345,
            expected_genesis_hash: Some(genesis_hash),
            copy_flags: CopyFlags::default(),
        })
        .unwrap_err();
        assert!(err.to_string().contains("overlaps"), "got: {err}");
    }
}
