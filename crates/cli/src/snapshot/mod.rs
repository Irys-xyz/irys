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
        ConsensusConfig, DataCommitment, DataTransactionHeader, DatabaseVersion, H256, IrysAddress,
        IrysBlockHeader, IrysPeerId, PeerAddress, PeerListItem, PeerScore,
    };
    use reth_node_core::version::default_client_version;
    use rstest::rstest;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    fn open_consensus(data_dir: &Path) -> DatabaseEnv {
        open_or_create_db(
            data_dir.join(IRYS_CONSENSUS_SUBDIR),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open irys db")
    }

    fn init_reth_and_genesis(data_dir: &Path, with_static_and_jwt: bool) {
        std::fs::write(data_dir.join(".irys_genesis.json"), b"{}").expect("write genesis");
        let reth_db = data_dir.join("reth/db");
        std::fs::create_dir_all(&reth_db).expect("mk reth db");
        let env = DatabaseEnv::open(
            &reth_db,
            DatabaseEnvKind::RW,
            DatabaseArguments::new(default_client_version())
                .with_log_level(None)
                .with_exclusive(Some(false)),
        )
        .expect("open reth rw");
        env.update(|_tx| Ok::<(), eyre::Report>(()))
            .expect("rw outer")
            .expect("rw inner");
        drop(env);
        if with_static_and_jwt {
            let static_files = data_dir.join("reth/static_files");
            std::fs::create_dir(&static_files).expect("mk static_files");
            std::fs::write(static_files.join("headers.jf"), b"hdr-payload").expect("write seg");
            // Node-local sidecar that must be excluded from the archive.
            std::fs::write(data_dir.join("reth/jwt.hex"), b"secret").expect("write jwt");
        }
    }

    fn build_source(data_dir: &Path) -> H256 {
        let irys_db = open_consensus(data_dir);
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
        irys_db
            .update_eyre(|tx| {
                irys_database::insert_block_header(tx, &block)?;
                insert_peer_list_item(tx, &peer_id, &peer_item)?;
                set_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                Ok(())
            })
            .expect("seed consensus");
        drop(irys_db);

        let cache = open_or_create_db(
            data_dir.join(IRYS_CACHE_SUBDIR),
            CacheTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open cache db");
        cache
            .update_eyre(|tx| {
                irys_database::set_cache_database_schema_version(tx, DatabaseVersion::CURRENT)?;
                tx.put::<CachedDataRoots>(DataCommitment(block.block_hash), Default::default())?;
                Ok(())
            })
            .expect("seed cache");
        drop(cache);

        init_reth_and_genesis(data_dir, true);
        block.block_hash
    }

    fn build_stamped_source(data_dir: &Path, version: DatabaseVersion, with_data_tx: bool) -> H256 {
        let irys_db = open_consensus(data_dir);
        let mut block = IrysBlockHeader::new_mock_header();
        block.block_hash.0[0] = 0x6E;
        irys_db
            .update_eyre(|tx| {
                irys_database::insert_block_header(tx, &block)?;
                set_database_schema_version(tx, version)?;
                if with_data_tx {
                    insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
                }
                Ok(())
            })
            .expect("seed stamped source");
        drop(irys_db);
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
        .expect("export");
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
            std::fs::File::open(original).expect("open"),
        ))
        .expect("zstd dec");
        tar::Archive::new(dec)
            .unpack(staging.path())
            .expect("unpack");
        edit_staging(staging.path());
        let manifest_path = staging.path().join("manifest.json");
        let mut manifest: super::manifest::SnapshotManifest =
            serde_json::from_str(&std::fs::read_to_string(&manifest_path).expect("read manifest"))
                .expect("parse manifest");
        if rebuild_files {
            manifest.files = super::archive::build_file_list(staging.path()).expect("file list");
        }
        edit_manifest(&mut manifest);
        std::fs::write(
            &manifest_path,
            serde_json::to_string_pretty(&manifest).expect("serialize manifest"),
        )
        .expect("rewrite manifest");
        let out_dir = TempDirBuilder::new().build();
        let out_path = out_dir.path().join("edited.tar.zst");
        let enc = zstd::Encoder::new(
            std::io::BufWriter::new(std::fs::File::create(&out_path).expect("create")),
            3,
        )
        .expect("zstd enc");
        let mut builder = tar::Builder::new(enc);
        builder.follow_symlinks(false);
        builder.append_dir_all(".", staging.path()).expect("append");
        builder.into_inner().unwrap().finish().expect("finish");
        (out_dir, out_path)
    }

    fn file_bytes(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read dir") {
                let path = entry.expect("dir entry").path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.insert(
                        path.strip_prefix(root).expect("under root").to_path_buf(),
                        std::fs::read(&path).expect("read file"),
                    );
                }
            }
        }
        files
    }

    fn populated_target() -> (tempfile::TempDir, PathBuf) {
        let keep = TempDirBuilder::new().build();
        let target = keep.path().join("node");
        std::fs::create_dir_all(target.join("storage_modules")).expect("mk storage");
        std::fs::create_dir_all(target.join(IRYS_CONSENSUS_SUBDIR)).expect("mk consensus");
        std::fs::write(target.join("storage_modules/keep_me"), b"untouched").expect("witness");
        std::fs::write(target.join("notes.txt"), b"keep").expect("notes");
        std::fs::write(target.join(SUBMODULES_FILE), b"operator map").expect("write map");
        std::fs::write(
            target.join(IRYS_CONSENSUS_SUBDIR).join("mdbx.dat"),
            b"original-consensus",
        )
        .expect("original consensus");
        (keep, target)
    }

    fn count_table<T: irys_database::reth_db::table::Table>(env: &DatabaseEnv) -> usize {
        let tx = env.tx().expect("ro tx");
        let mut cursor = tx.cursor_read::<T>().expect("cursor");
        let mut n = 0;
        while cursor.next().expect("walk").is_some() {
            n += 1;
        }
        n
    }

    fn assert_forced_import_fails_untouched(archive: PathBuf, chain_id: u64) -> eyre::Report {
        let (_target_keep, target_dir) = populated_target();
        let before = file_bytes(&target_dir);
        let err = run_import(import_opts(archive, target_dir.clone(), true, chain_id))
            .expect_err("expected import refusal");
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
        let src_keep = TempDirBuilder::new().build();
        let block_hash = build_source(src_keep.path());
        let (_out, archive_path) = build_snapshot(src_keep.path(), 7777, include_caches);

        let target_keep = TempDirBuilder::new().build();
        let target_dir = target_keep.path().join("new-node");
        run_import(import_opts(archive_path, target_dir.clone(), false, 7777)).expect("import");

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

        let imported = open_consensus(&target_dir);
        assert_eq!(count_table::<PeerListItems>(&imported), 0, "peers stripped");
        assert_eq!(count_table::<IrysBlockHeaders>(&imported), 1);
        assert!(
            imported
                .tx()
                .expect("ro tx")
                .get::<IrysBlockHeaders>(block_hash)
                .expect("get header")
                .is_some()
        );
        let cache_path = target_dir.join(IRYS_CACHE_SUBDIR);
        assert_eq!(cache_path.exists(), include_caches);
        if include_caches {
            let cache = DatabaseEnv::open(
                &cache_path,
                DatabaseEnvKind::RO,
                DatabaseArguments::irys_testing().expect("testing args"),
            )
            .expect("open imported cache");
            assert!(
                cache
                    .tx()
                    .expect("cache read")
                    .get::<CachedDataRoots>(DataCommitment(block_hash))
                    .expect("read imported cached root")
                    .is_some()
            );
        }
    }

    #[test]
    fn force_purges_stale_state_keeps_drive_map_and_non_force_rejects_non_empty() {
        let src_keep = TempDirBuilder::new().build();
        build_source(src_keep.path());
        let (_keep, archive) = build_snapshot(src_keep.path(), 4243, false);

        // Non-force refuses existing non-empty target.
        let target_keep = TempDirBuilder::new().build();
        let target_dir = target_keep.path().join("populated");
        std::fs::create_dir_all(target_dir.join("storage_modules/sm0")).expect("mk stale sm");
        std::fs::write(
            target_dir.join("storage_modules/sm0/packing_params.toml"),
            b"# previous tenant",
        )
        .expect("write stale params");
        std::fs::write(
            target_dir.join(SUBMODULES_FILE),
            b"submodule_paths = [\"/mnt/drive-a\"]",
        )
        .expect("write drive map");
        std::fs::create_dir_all(target_dir.join(IRYS_CACHE_SUBDIR)).expect("mk stale cache");
        std::fs::write(
            target_dir.join(IRYS_CACHE_SUBDIR).join("mdbx.dat"),
            b"stale",
        )
        .expect("write stale cache");

        let err = run_import(import_opts(
            archive.clone(),
            target_dir.clone(),
            false,
            4243,
        ))
        .unwrap_err();
        assert!(err.to_string().contains("not empty"), "got: {err}");

        // `--force` purges stale cache & storage_modules/ while keeping `.irys_submodules.toml`.
        run_import(import_opts(archive, target_dir.clone(), true, 4243))
            .expect("force import succeeds");
        assert!(!target_dir.join(IRYS_CACHE_SUBDIR).exists());
        assert!(!target_dir.join("storage_modules").exists());
        assert_eq!(
            std::fs::read(target_dir.join(SUBMODULES_FILE)).expect("drive map kept"),
            b"submodule_paths = [\"/mnt/drive-a\"]"
        );
        assert!(target_dir.join("irys_consensus_data/mdbx.dat").is_file());
    }

    /// Archives that smuggle undeclared files, declare forbidden/node-local
    /// paths (in any letter case), place a bare `block_index` file, or corrupt
    /// the consensus DB must be refused before any target file changes.
    #[test]
    fn import_refuses_smuggled_forbidden_and_corrupt_archives_without_touching_target() {
        let src_keep = TempDirBuilder::new().build();
        build_source(src_keep.path());
        let (_orig_keep, original) = build_snapshot(src_keep.path(), 4246, false);

        // 1. Smuggled undeclared file (`reth/jwt.hex` not in manifest.files).
        let (_k, smuggled) = repack_archive(
            &original,
            false,
            |s| std::fs::write(s.join("reth/jwt.hex"), b"ATTACKER_SECRET").expect("write"),
            |_| {},
        );
        let victim_keep = TempDirBuilder::new().build();
        let victim = victim_keep.path().join("victim");
        let err = run_import(import_opts(smuggled, victim.clone(), false, 4246))
            .expect_err("smuggled must fail");
        assert!(err.to_string().contains("reth/jwt.hex") && err.to_string().contains("undeclared"));
        assert!(!victim.join("reth/db/mdbx.dat").exists());

        // 2. Declared forbidden paths & corrupt DB (rebuilt checksums).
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
            let msg = assert_forced_import_fails_untouched(crafted, 4246).to_string();
            assert!(expected_any.iter().any(|n| msg.contains(n)), "{rel}: {msg}");
            if *rel == "block_index" {
                assert!(msg.contains("directory"), "{rel}: {msg}");
            }
        }
        // Genesis file replaced by a directory with descendant `.irys_genesis.json/part`.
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
            assert_forced_import_fails_untouched(crafted, 4246)
                .to_string()
                .contains("plain file")
        );
    }

    #[rstest]
    #[case::v4(
        DatabaseVersion::V4,
        DatabaseMigrationError::DataTransactionsBeforeDataTreeV2
    )]
    #[case::v5(
        DatabaseVersion::V5,
        DatabaseMigrationError::DataTransactionsBeforeCurrentHeader
    )]
    #[case::v6(
        DatabaseVersion::V6,
        DatabaseMigrationError::DataTransactionsBeforeCurrentHeader
    )]
    fn forced_import_refuses_legacy_schema_with_data_transactions(
        #[case] version: DatabaseVersion,
        #[case] expected: DatabaseMigrationError,
    ) {
        let src_keep = TempDirBuilder::new().build();
        build_stamped_source(src_keep.path(), version, true);
        let (_k, archive) = build_snapshot(src_keep.path(), 4247, false);
        let err = assert_forced_import_fails_untouched(archive, 4247);
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&expected),
            "{version:?}: {err}"
        );
    }

    #[test]
    fn forced_import_schema_v6_v5_and_v3_edge_cases() {
        // 1. Blocks-only V6: manifest schema mismatch is refused; valid V6 succeeds.
        let src_v6 = TempDirBuilder::new().build();
        let block_hash = build_stamped_source(src_v6.path(), DatabaseVersion::V6, false);
        let (_k, v6_archive) = build_snapshot(src_v6.path(), 4242, false);

        let (_k2, bad_manifest) = repack_archive(
            &v6_archive,
            false,
            |_| {},
            |m| {
                m.irys_schema_version = u32::from(DatabaseVersion::CURRENT);
            },
        );
        let err = assert_forced_import_fails_untouched(bad_manifest, 4242);
        assert!(err.to_string().contains("does not match"), "{err}");

        let (_target_keep, target_dir) = populated_target();
        run_import(import_opts(v6_archive, target_dir.clone(), true, 4242))
            .expect("blocks-only V6 succeeds");
        let imported = open_consensus(&target_dir);
        assert_eq!(count_table::<IrysBlockHeaders>(&imported), 1);
        let mut tx = imported.tx().expect("ro tx");
        assert!(tx.get::<IrysBlockHeaders>(block_hash).unwrap().is_some());
        assert_eq!(
            irys_database::database_schema_version(&mut tx).unwrap(),
            Some(u32::from(DatabaseVersion::V6))
        );

        // 2. V5 with a clean lowest block-hash key and a later legacy V1 proof header is refused.
        let src_v5 = TempDirBuilder::new().build();
        let db = open_consensus(src_v5.path());
        let mut zero_block = IrysBlockHeader::new_mock_header();
        zero_block.block_hash = H256::zero();
        db.update_eyre(|tx| {
            irys_database::insert_block_header(tx, &zero_block)?;
            tx.put::<RawTable<IrysBlockHeaders>>(
                RawKey::new(H256::repeat_byte(0x22)),
                RawValue::from_vec(
                    include_bytes!("../../../database/fixtures/v5_publish_v1_proof_header.bin")
                        .to_vec(),
                ),
            )?;
            set_database_schema_version(tx, DatabaseVersion::V5)?;
            Ok(())
        })
        .expect("seed V5 legacy proof");
        drop(db);
        init_reth_and_genesis(src_v5.path(), false);
        let (_k3, v5_archive) = build_snapshot(src_v5.path(), 4242, false);
        let err = assert_forced_import_fails_untouched(v5_archive, 4242);
        assert_eq!(
            err.downcast_ref::<DatabaseMigrationError>(),
            Some(&DatabaseMigrationError::BlockHeadersWithIngressProofV1)
        );

        // 3. V3 archive carrying a cache directory is refused by cache validation.
        let src_v3 = TempDirBuilder::new().build();
        let db = open_consensus(src_v3.path());
        db.update_eyre(|tx| {
            set_database_schema_version(tx, DatabaseVersion::V3)?;
            Ok(())
        })
        .expect("stamp V3");
        drop(db);
        init_reth_and_genesis(src_v3.path(), false);
        let (_k4, v3_archive) = build_snapshot(src_v3.path(), 4253, true);
        let (_k5, v3_with_cache) = repack_archive(
            &v3_archive,
            true,
            |s| {
                let cache = s.join(IRYS_CACHE_SUBDIR);
                std::fs::create_dir(&cache).unwrap();
                std::fs::write(cache.join("mdbx.dat"), b"cache").unwrap();
            },
            |_| {},
        );
        let err = assert_forced_import_fails_untouched(v3_with_cache, 4253);
        assert!(err.to_string().contains("cache directory"), "{err}");
    }
}
