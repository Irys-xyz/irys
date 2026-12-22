//! Snapshot export and import for Irys node state.
//!
//! Captures the chain-wide consensus and EVM state of a node so a different
//! node can be bootstrapped from the capture. Node-specific identity (signing
//! keys, peer reputation, partition packing) is excluded by design.

pub(crate) mod archive;
pub(crate) mod export;
pub(crate) mod import;
pub(crate) mod manifest;

pub(crate) const IRYS_CONSENSUS_SUBDIR: &str = "irys_consensus_data";
pub(crate) const IRYS_CACHE_SUBDIR: &str = "irys_cache_data";
pub(crate) const BLOCK_INDEX_SUBDIR: &str = "block_index";
pub(crate) const RETH_SUBDIR: &str = "reth";
pub(crate) const GENESIS_FILE: &str = ".irys_genesis.json";
pub(crate) const GENESIS_COMMITMENTS_FILE: &str = ".irys_genesis_commitments.json";
/// The node-local drive map. A snapshot never carries it.
#[cfg(test)]
pub(crate) const SUBMODULES_FILE: &str = ".irys_submodules.toml";
pub(crate) const STORAGE_MODULES_SUBDIR: &str = "storage_modules";

#[cfg(test)]
mod round_trip_tests {
    use super::export::{ExportOpts, run_export};
    use super::import::{ImportOpts, run_import};
    use super::{IRYS_CACHE_SUBDIR, IRYS_CONSENSUS_SUBDIR, SUBMODULES_FILE};
    use irys_database::db::IrysDatabaseExt as _;
    use irys_database::migration::DatabaseMigrationError;
    use irys_database::reth_db::cursor::DbCursorRO as _;
    use irys_database::reth_db::mdbx::DatabaseArguments;
    use irys_database::reth_db::tables::{RawKey, RawTable, RawValue};
    use irys_database::reth_db::transaction::{DbTx as _, DbTxMut as _};
    use irys_database::reth_db::{Database as _, DatabaseEnv, DatabaseEnvKind};
    use irys_database::tables::{
        CacheTables, CachedDataRoots, ConsensusTables, IrysBlockHeaders, PeerListItems,
    };
    use irys_database::{
        IrysDatabaseArgs as _, insert_peer_list_item, insert_tx_header, open_or_create_db,
        set_database_schema_version,
    };
    use irys_testing_utils::utils::TempDirBuilder;
    use irys_types::{
        Compact, ConsensusConfig, DataCommitment, DataTransactionHeader, DatabaseVersion, H256,
        IrysAddress, IrysBlockHeader, IrysPeerId, PeerAddress, PeerListItem, PeerScore,
    };
    use reth_node_core::version::default_client_version;
    use rstest::rstest;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    fn open_db(data_dir: &Path, cache: bool) -> DatabaseEnv {
        let args = DatabaseArguments::irys_testing().unwrap();
        if cache {
            open_or_create_db(data_dir.join(IRYS_CACHE_SUBDIR), CacheTables::ALL, args).unwrap()
        } else {
            open_or_create_db(
                data_dir.join(IRYS_CONSENSUS_SUBDIR),
                ConsensusTables::ALL,
                args,
            )
            .unwrap()
        }
    }

    /// Write a legacy (pre-V8) Compact header row without the V8 storage tag.
    fn put_legacy_header<Tx: irys_database::reth_db::transaction::DbTxMut>(
        tx: &Tx,
        block: &IrysBlockHeader,
    ) -> eyre::Result<()> {
        let mut bytes = Vec::new();
        Compact::to_compact(block, &mut bytes);
        tx.put::<RawTable<IrysBlockHeaders>>(
            RawKey::new(block.block_hash),
            RawValue::from_vec(bytes),
        )?;
        Ok(())
    }

    fn init_reth_and_genesis(data_dir: &Path, with_static_and_jwt: bool) {
        std::fs::write(data_dir.join(".irys_genesis.json"), b"{}").unwrap();
        let reth_db = data_dir.join("reth/db");
        std::fs::create_dir_all(&reth_db).unwrap();
        DatabaseEnv::open(
            &reth_db,
            DatabaseEnvKind::RW,
            DatabaseArguments::new(default_client_version())
                .with_log_level(None)
                .with_exclusive(Some(false)),
        )
        .unwrap()
        .update(|_tx| Ok::<(), eyre::Report>(()))
        .unwrap()
        .unwrap();
        if with_static_and_jwt {
            let static_files = data_dir.join("reth/static_files");
            std::fs::create_dir(&static_files).unwrap();
            std::fs::write(static_files.join("headers.jf"), b"hdr-payload").unwrap();
            // Node-local sidecar that must be excluded from the archive.
            std::fs::write(data_dir.join("reth/jwt.hex"), b"secret").unwrap();
        }
    }

    fn build_source(data_dir: &Path) -> H256 {
        let mut block = IrysBlockHeader::new_mock_header();
        block.block_hash.0[0] = 0xCE;
        let addr = IrysAddress::repeat_byte(0xC0);
        let peer_id = IrysPeerId::from(addr);
        let peer_item = PeerListItem {
            peer_id,
            mining_address: addr,
            reputation_score: PeerScore::new(60),
            response_time: 7,
            address: PeerAddress {
                gossip: "127.0.0.1:1".parse().unwrap(),
                api: "127.0.0.1:2".parse().unwrap(),
                execution: Default::default(),
            },
            is_online: true,
            ..Default::default()
        };
        // Real nodes stamp this at startup; export hard-errors on its absence.
        open_db(data_dir, false)
            .update_eyre(|tx| {
                irys_database::insert_block_header(tx, &block)?;
                insert_peer_list_item(tx, &peer_id, &peer_item)?;
                set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                Ok(())
            })
            .unwrap();
        open_db(data_dir, true)
            .update_eyre(|tx| {
                irys_database::set_cache_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                tx.put::<CachedDataRoots>(DataCommitment(block.block_hash), Default::default())?;
                Ok(())
            })
            .unwrap();
        init_reth_and_genesis(data_dir, true);
        block.block_hash
    }

    /// A V6 store using legacy Compact header rows. `with_data_tx` inserts one data tx header row.
    fn build_v6_source(data_dir: &Path, with_data_tx: bool) -> H256 {
        let mut block = IrysBlockHeader::new_mock_header();
        block.block_hash.0[0] = 0x6E;
        // A V6 row is the legacy Compact layout; a V6 stamp must not carry the V8 storage tag.
        open_db(data_dir, false)
            .update_eyre(|tx| {
                put_legacy_header(tx, &block)?;
                set_database_schema_version(tx, DatabaseVersion::V6)?;
                if with_data_tx {
                    insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
                }
                Ok(())
            })
            .unwrap();
        init_reth_and_genesis(data_dir, false);
        block.block_hash
    }

    fn build_snapshot(
        src_dir: &Path,
        chain_id: u64,
        include_caches: bool,
    ) -> (tempfile::TempDir, PathBuf) {
        let out = TempDirBuilder::new().build();
        let archive_path = out.path().join("snap.tar.zst");
        run_export(ExportOpts {
            data_dir: src_dir.to_path_buf(),
            output: archive_path.clone(),
            include_caches,
            chain_id,
            copy_flags: irys_database::snapshot::CopyFlags {
                compact: true,
                throttle_mvcc: true,
            },
        })
        .unwrap();
        (out, archive_path)
    }

    fn import_opts(input: PathBuf, data_dir: PathBuf, force: bool, chain_id: u64) -> ImportOpts {
        ImportOpts {
            input,
            data_dir,
            force,
            expected_chain_id: chain_id,
            expected_irys_schema_version: DatabaseVersion::CURRENT.into(),
        }
    }

    /// Unpack `original` into a staging dir, apply `edit_staging`, optionally
    /// rebuild `manifest.files`, apply `edit_manifest`, and repack as `.tar.zst`.
    fn repack_archive(
        original: &Path,
        rebuild_files: bool,
        edit_staging: impl FnOnce(&Path),
        edit_manifest: impl FnOnce(&mut super::manifest::SnapshotManifest),
    ) -> (tempfile::TempDir, PathBuf) {
        let staging = TempDirBuilder::new().build();
        let dec = zstd::Decoder::new(std::io::BufReader::new(
            std::fs::File::open(original).unwrap(),
        ))
        .unwrap();
        tar::Archive::new(dec).unpack(staging.path()).unwrap();
        edit_staging(staging.path());
        let manifest_path = staging.path().join("manifest.json");
        let mut manifest: super::manifest::SnapshotManifest =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).unwrap()).unwrap();
        if rebuild_files {
            manifest.files = super::archive::build_file_list(staging.path()).unwrap();
        }
        edit_manifest(&mut manifest);
        std::fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).unwrap(),
        )
        .unwrap();
        let out_dir = TempDirBuilder::new().build();
        let out_path = out_dir.path().join("edited.tar.zst");
        let enc = zstd::Encoder::new(
            std::io::BufWriter::new(std::fs::File::create(&out_path).unwrap()),
            3,
        )
        .unwrap();
        let mut builder = tar::Builder::new(enc);
        builder.follow_symlinks(false);
        builder.append_dir_all(".", staging.path()).unwrap();
        builder.into_inner().unwrap().finish().unwrap();
        (out_dir, out_path)
    }

    fn file_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let (mut files, mut stack) = (BTreeMap::new(), vec![root.to_path_buf()]);
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.insert(
                        path.strip_prefix(root).unwrap().to_path_buf(),
                        std::fs::read(&path).unwrap(),
                    );
                }
            }
        }
        files
    }

    fn populated_target() -> (tempfile::TempDir, PathBuf) {
        let keep = TempDirBuilder::new().build();
        let target = keep.path().join("node");
        std::fs::create_dir_all(target.join("storage_modules")).unwrap();
        std::fs::create_dir_all(target.join(IRYS_CONSENSUS_SUBDIR)).unwrap();
        for (rel, data) in [
            ("storage_modules/keep_me", b"untouched".as_slice()),
            ("notes.txt", b"keep"),
            (SUBMODULES_FILE, b"operator map"),
            ("irys_consensus_data/mdbx.dat", b"original-consensus"),
        ] {
            std::fs::write(target.join(rel), data).unwrap();
        }
        (keep, target)
    }

    fn count_table<T: irys_database::reth_db::table::Table>(env: &DatabaseEnv) -> usize {
        let tx = env.tx().unwrap();
        let mut cursor = tx.cursor_read::<T>().unwrap();
        let mut n = 0;
        while cursor.next().unwrap().is_some() {
            n += 1;
        }
        n
    }

    fn assert_forced_import_refused(archive: PathBuf, chain_id: u64) -> eyre::Report {
        let (_target_keep, target_dir) = populated_target();
        let before = file_bytes(&target_dir);
        let err = run_import(import_opts(archive, target_dir.clone(), true, chain_id)).unwrap_err();
        assert_eq!(file_bytes(&target_dir), before, "target was modified");
        err
    }

    #[rstest]
    #[case::without_cache(false)]
    #[case::with_cache(true)]
    fn export_then_import_round_trip(#[case] include_caches: bool) {
        assert_eq!(
            SUBMODULES_FILE,
            irys_types::submodules::SUBMODULES_CONFIG_FILE_NAME
        );
        let src = TempDirBuilder::new().build();
        let block_hash = build_source(src.path());
        let (_out, archive_path) = build_snapshot(src.path(), 7777, include_caches);

        let target_keep = TempDirBuilder::new().build();
        let target_dir = target_keep.path().join("new-node");
        run_import(import_opts(archive_path, target_dir.clone(), false, 7777)).unwrap();

        for rel in [
            "irys_consensus_data/mdbx.dat",
            "reth/db/mdbx.dat",
            "reth/static_files/headers.jf",
            ".irys_genesis.json",
        ] {
            assert!(target_dir.join(rel).is_file(), "missing {rel}");
        }
        assert!(!target_dir.join("manifest.json").exists());
        assert!(!target_dir.join("reth/jwt.hex").exists());

        let imported = open_db(&target_dir, false);
        assert_eq!(count_table::<PeerListItems>(&imported), 0, "peers stripped");
        assert_eq!(count_table::<IrysBlockHeaders>(&imported), 1);
        assert!(
            imported
                .tx()
                .unwrap()
                .get::<IrysBlockHeaders>(block_hash)
                .unwrap()
                .is_some()
        );
        let cache_path = target_dir.join(IRYS_CACHE_SUBDIR);
        assert_eq!(cache_path.exists(), include_caches);
        if include_caches {
            let cache = DatabaseEnv::open(
                &cache_path,
                DatabaseEnvKind::RO,
                DatabaseArguments::irys_testing().unwrap(),
            )
            .unwrap();
            assert!(
                cache
                    .tx()
                    .unwrap()
                    .get::<CachedDataRoots>(DataCommitment(block_hash))
                    .unwrap()
                    .is_some()
            );
        }
    }

    /// Non-force refuses an existing non-empty data dir; `--force` purges stale
    /// `storage_modules/` and cache so the new consensus DB does not meet stale
    /// packing params on boot, while preserving node-local `.irys_submodules.toml`.
    #[test]
    fn force_purges_stale_state_keeps_drive_map_and_non_force_rejects_non_empty() {
        let src = TempDirBuilder::new().build();
        build_source(src.path());
        let (_keep, archive) = build_snapshot(src.path(), 4243, false);

        let target_keep = TempDirBuilder::new().build();
        let target_dir = target_keep.path().join("populated");
        std::fs::create_dir_all(target_dir.join("storage_modules/sm0")).unwrap();
        std::fs::create_dir_all(target_dir.join(IRYS_CACHE_SUBDIR)).unwrap();
        for (rel, data) in [
            (
                "storage_modules/sm0/packing_params.toml",
                b"# previous tenant".as_slice(),
            ),
            (SUBMODULES_FILE, b"submodule_paths = [\"/mnt/drive-a\"]"),
            ("irys_cache_data/mdbx.dat", b"stale"),
        ] {
            std::fs::write(target_dir.join(rel), data).unwrap();
        }

        let err = run_import(import_opts(
            archive.clone(),
            target_dir.clone(),
            false,
            4243,
        ))
        .unwrap_err();
        assert!(err.to_string().contains("not empty"), "{err}");

        run_import(import_opts(archive, target_dir.clone(), true, 4243)).unwrap();
        assert!(!target_dir.join(IRYS_CACHE_SUBDIR).exists());
        assert!(!target_dir.join("storage_modules").exists());
        assert_eq!(
            std::fs::read(target_dir.join(SUBMODULES_FILE)).unwrap(),
            b"submodule_paths = [\"/mnt/drive-a\"]"
        );
        assert!(target_dir.join("irys_consensus_data/mdbx.dat").is_file());
    }

    /// Archives that smuggle undeclared files, declare forbidden/node-local
    /// paths (in any letter case), place a bare `block_index` file, or corrupt
    /// the consensus DB must be refused before any target file changes.
    #[test]
    fn import_refuses_smuggled_forbidden_and_corrupt_archives_without_touching_target() {
        let src = TempDirBuilder::new().build();
        build_source(src.path());
        let (_orig_keep, original) = build_snapshot(src.path(), 4246, false);

        // 1. CDX-1: smuggled undeclared file (`reth/jwt.hex` not in manifest.files).
        let (_k, smuggled) = repack_archive(
            &original,
            false,
            |s| std::fs::write(s.join("reth/jwt.hex"), b"ATTACKER_CONTROLLED_SECRET").unwrap(),
            |_| {},
        );
        let victim_keep = TempDirBuilder::new().build();
        let victim = victim_keep.path().join("victim");
        let err = run_import(import_opts(smuggled, victim.clone(), false, 4246)).unwrap_err();
        assert!(err.to_string().contains("reth/jwt.hex") && err.to_string().contains("undeclared"));
        assert!(!victim.join("reth/db/mdbx.dat").exists());

        // 2. Declared forbidden paths & CDX-4 corrupt DB (rebuilt manifest checksums).
        let write_cases: &[(&str, &[u8], &[&str])] = &[
            (
                SUBMODULES_FILE,
                b"submodule_paths = [\"/a\"]",
                &["not shared chain state"],
            ),
            (
                ".IRYS_SUBMODULES.TOML",
                b"submodule_paths = [\"/a\"]",
                &["not shared chain state"],
            ),
            (
                "irys_consensus_data/mdbx.dat",
                b"not-a-real-mdbx",
                &["sanity opening", "no block headers"],
            ),
            ("reth/jwt.hex", b"secret", &["not an exported Reth path"]),
            ("reth/db/other", b"sidecar", &["not an exported Reth path"]),
            ("reth/JWT.HEX", b"secret", &["not an exported Reth path"]),
            (
                "reth/db/MDBX.DAT",
                b"secret",
                &["not an exported Reth path"],
            ),
            ("block_index", b"not-a-directory", &["block_index"]),
        ];
        for (rel, payload, expected_any) in write_cases {
            let (_k, crafted) = repack_archive(
                &original,
                true,
                |s| std::fs::write(s.join(rel), payload).unwrap(),
                |_| {},
            );
            let msg = assert_forced_import_refused(crafted, 4246).to_string();
            assert!(expected_any.iter().any(|n| msg.contains(n)), "{rel}: {msg}");
            if *rel == "block_index" {
                assert!(msg.contains("directory"), "{rel}: {msg}");
            }
        }

        // 3. Declared descendant under a genesis plain file (`.irys_genesis.json/part`).
        let (_k, crafted) = repack_archive(
            &original,
            true,
            |s| {
                let g = s.join(".irys_genesis.json");
                std::fs::remove_file(&g).unwrap();
                std::fs::create_dir(&g).unwrap();
                std::fs::write(g.join("part"), b"part").unwrap();
            },
            |_| {},
        );
        assert!(
            assert_forced_import_refused(crafted, 4246)
                .to_string()
                .contains("plain file")
        );
    }

    #[test]
    fn forced_import_schema_v6_v7_and_v3_edge_cases() {
        // 1. V6 with a data transaction is refused without touching the target.
        let src_v6_tx = TempDirBuilder::new().build();
        build_v6_source(src_v6_tx.path(), true);
        let (_k, v6_tx_archive) = build_snapshot(src_v6_tx.path(), 4242, false);
        assert_eq!(
            assert_forced_import_refused(v6_tx_archive, 4242)
                .downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::DataTransactionsBeforeCurrentHeader),
        );

        // 2. Blocks-only V6: manifest schema mismatch is refused; valid V6 succeeds.
        let src_v6 = TempDirBuilder::new().build();
        let block_hash = build_v6_source(src_v6.path(), false);
        let (_k, v6_archive) = build_snapshot(src_v6.path(), 4242, false);
        let (_k2, bad_manifest) = repack_archive(
            &v6_archive,
            false,
            |_| {},
            |m| m.irys_schema_version = u32::from(DatabaseVersion::CURRENT),
        );
        assert!(
            assert_forced_import_refused(bad_manifest, 4242)
                .to_string()
                .contains("does not match")
        );

        let (_target_keep, target_dir) = populated_target();
        run_import(import_opts(v6_archive, target_dir.clone(), true, 4242)).unwrap();
        let imported = open_db(&target_dir, false);
        assert_eq!(count_table::<IrysBlockHeaders>(&imported), 1);
        let mut tx = imported.tx().unwrap();
        assert!(tx.get::<IrysBlockHeaders>(block_hash).unwrap().is_some());
        assert_eq!(
            irys_database::database_schema_version(&mut tx).unwrap(),
            Some(u32::from(DatabaseVersion::V6))
        );

        // 3. V3 archive carrying a cache directory is refused by cache validation.
        let src_v3 = TempDirBuilder::new().build();
        open_db(src_v3.path(), false)
            .update(|tx| set_database_schema_version(tx, DatabaseVersion::V3))
            .unwrap()
            .unwrap();
        init_reth_and_genesis(src_v3.path(), false);
        let (_k3, v3_archive) = build_snapshot(src_v3.path(), 4253, true);
        let (_k4, v3_with_cache) = repack_archive(
            &v3_archive,
            true,
            |s| {
                let cache = s.join(IRYS_CACHE_SUBDIR);
                std::fs::create_dir(&cache).unwrap();
                std::fs::write(cache.join("mdbx.dat"), b"cache").unwrap();
            },
            |_| {},
        );
        assert!(
            assert_forced_import_refused(v3_with_cache, 4253)
                .to_string()
                .contains("cache directory")
        );

        // 4. V7 cache with a tagged root must not replace the target or alter source stamps.
        let src_v7 = TempDirBuilder::new().build();
        let header = IrysBlockHeader::V1(irys_types::IrysBlockHeaderV1::default());
        open_db(src_v7.path(), false)
            .update_eyre(|tx| {
                put_legacy_header(tx, &header)?;
                set_database_schema_version(tx, DatabaseVersion::V7)?;
                Ok(())
            })
            .unwrap();
        open_db(src_v7.path(), true)
            .update_eyre(|tx| {
                irys_database::set_cache_database_schema_version(tx, DatabaseVersion::V7)?;
                tx.put::<RawTable<CachedDataRoots>>(
                    RawKey::new(DataCommitment(H256::repeat_byte(0x61))),
                    RawValue::from_vec(vec![0x00, 0x80]),
                )?;
                Ok(())
            })
            .unwrap();
        init_reth_and_genesis(src_v7.path(), false);

        let (_k5, v7_archive) = build_snapshot(src_v7.path(), 4242, true);
        assert!(
            assert_forced_import_refused(v7_archive, 4242)
                .to_string()
                .contains("CachedDataRoots")
        );
        assert_eq!(
            irys_database::database_schema_version(
                &mut open_db(src_v7.path(), false).tx().unwrap()
            )
            .unwrap(),
            Some(u32::from(DatabaseVersion::V7)),
        );
        assert_eq!(
            irys_database::cache_database_schema_version(
                &mut open_db(src_v7.path(), true).tx().unwrap()
            )
            .unwrap(),
            Some(u32::from(DatabaseVersion::V7)),
        );
    }
}
