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
    use irys_database::reth_db::cursor::DbCursorRO as _;
    use irys_database::reth_db::mdbx::DatabaseArguments;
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
        Compact, ConsensusConfig, DataCommitment, DataTransactionHeader, DatabaseVersion,
        IrysAddress, IrysBlockHeader, IrysPeerId, PeerAddress, PeerListItem, PeerScore,
    };
    use reth_node_core::version::default_client_version;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};

    fn make_peer(byte: u8) -> (IrysPeerId, PeerListItem) {
        let addr = IrysAddress::repeat_byte(byte);
        let peer_id = IrysPeerId::from(addr);
        let item = PeerListItem {
            peer_id,
            mining_address: addr,
            reputation_score: PeerScore::new(60),
            response_time: 7,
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

    fn build_source(data_dir: &Path) -> irys_types::H256 {
        let irys_path = data_dir.join(IRYS_CONSENSUS_SUBDIR);
        let irys_db = open_or_create_db(
            &irys_path,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open irys db");
        let mut block = IrysBlockHeader::new_mock_header();
        block.block_hash.0[0] = 0xCE;
        irys_db
            .update(|tx| irys_database::insert_block_header(tx, &block))
            .expect("insert outer")
            .expect("insert inner");
        let (peer, item) = make_peer(0xC0);
        irys_db
            .update(|tx| insert_peer_list_item(tx, &peer, &item))
            .expect("insert peer outer")
            .expect("insert peer inner");
        // Real nodes stamp this at startup; export now hard-errors on its
        // absence, so this fixture must stamp it too.
        irys_db
            .update(|tx| {
                irys_database::set_database_schema_version(tx, irys_types::DatabaseVersion::CURRENT)
            })
            .expect("stamp schema outer")
            .expect("stamp schema inner");
        drop(irys_db);

        let cache = open_or_create_db(
            data_dir.join(IRYS_CACHE_SUBDIR),
            CacheTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open cache db");
        cache
            .update(|tx| -> eyre::Result<()> {
                irys_database::set_cache_database_schema_version(
                    tx,
                    irys_types::DatabaseVersion::CURRENT,
                )?;
                tx.put::<CachedDataRoots>(DataCommitment(block.block_hash), Default::default())?;
                Ok(())
            })
            .expect("cache write")
            .expect("seed cache");
        drop(cache);

        write_genesis_and_reth(data_dir);

        let static_files = data_dir.join("reth/static_files");
        std::fs::create_dir(&static_files).expect("mk static_files");
        std::fs::write(static_files.join("headers.jf"), b"hdr-payload").expect("write seg");

        // Node-local sidecar that must be excluded from the archive.
        std::fs::write(data_dir.join("reth/jwt.hex"), b"secret").expect("write jwt");

        block.block_hash
    }

    /// A V6 store. `with_data_tx` inserts one data transaction header row.
    fn build_v6_source(data_dir: &Path, with_data_tx: bool) -> irys_types::H256 {
        let irys_path = data_dir.join(IRYS_CONSENSUS_SUBDIR);
        let irys_db = open_or_create_db(
            &irys_path,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open irys db");
        let mut block = IrysBlockHeader::new_mock_header();
        block.block_hash.0[0] = 0x6E;
        // A V6 row is the legacy Compact layout. The current writer sets the
        // storage tag, and a V6 stamp must not carry that tag.
        irys_db
            .update(|tx| {
                use irys_database::reth_db::tables::{RawKey, RawTable, RawValue};
                use irys_database::reth_db::transaction::DbTxMut as _;
                let mut bytes = Vec::new();
                Compact::to_compact(&block, &mut bytes);
                tx.put::<RawTable<IrysBlockHeaders>>(
                    RawKey::new(block.block_hash),
                    RawValue::from_vec(bytes),
                )?;
                Ok::<(), eyre::Report>(())
            })
            .expect("insert outer")
            .expect("insert inner");
        irys_db
            .update(|tx| {
                set_database_schema_version(tx, DatabaseVersion::V6)?;
                if with_data_tx {
                    insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
                }
                Ok::<(), eyre::Report>(())
            })
            .expect("stamp outer")
            .expect("stamp inner");
        drop(irys_db);
        write_genesis_and_reth(data_dir);
        block.block_hash
    }

    fn write_genesis_and_reth(data_dir: &Path) {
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
    }

    fn file_bytes(root: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
        let mut files = BTreeMap::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir).expect("read dir") {
                let entry = entry.expect("dir entry");
                let path = entry.path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    let rel = path.strip_prefix(root).expect("under root").to_path_buf();
                    files.insert(rel, std::fs::read(&path).expect("read file"));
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

    #[rstest::rstest]
    #[case::without_cache(false)]
    #[case::with_cache(true)]
    fn export_then_import_round_trip(#[case] include_caches: bool) {
        let src_keep = TempDirBuilder::new().build();
        let src_dir: PathBuf = src_keep.path().to_path_buf();
        let block_hash = build_source(&src_dir);

        let out_dir = TempDirBuilder::new().build();
        let archive_path = out_dir.path().join("snap.tar.zst");

        run_export(ExportOpts {
            data_dir: src_dir,
            output: archive_path.clone(),
            include_caches,
            chain_id: 7777,
            copy_flags: irys_database::snapshot::CopyFlags {
                compact: true,
                throttle_mvcc: true,
            },
        })
        .expect("export");

        let target_keep = TempDirBuilder::new().build();
        let target_dir = target_keep.path().join("new-node");

        run_import(ImportOpts {
            input: archive_path,
            data_dir: target_dir.clone(),
            force: false,
            expected_chain_id: 7777,
            expected_irys_schema_version: irys_types::DatabaseVersion::CURRENT.into(),
        })
        .expect("import");

        assert!(
            target_dir.join("irys_consensus_data/mdbx.dat").is_file(),
            "consensus mdbx placed"
        );
        assert!(
            target_dir.join("reth/db/mdbx.dat").is_file(),
            "reth mdbx placed"
        );
        assert!(
            target_dir.join("reth/static_files/headers.jf").is_file(),
            "static_files placed"
        );
        assert!(
            target_dir.join(".irys_genesis.json").is_file(),
            "genesis placed"
        );
        assert!(
            !target_dir.join("manifest.json").exists(),
            "archive manifest does not pollute the data dir"
        );
        assert!(
            !target_dir.join("reth/jwt.hex").exists(),
            "node-local jwt.hex not carried over"
        );

        let imported = open_or_create_db(
            target_dir.join(IRYS_CONSENSUS_SUBDIR),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open imported irys db");
        assert_eq!(count_table::<PeerListItems>(&imported), 0, "peers stripped");
        assert_eq!(
            count_table::<IrysBlockHeaders>(&imported),
            1,
            "block header carried over"
        );
        let tx = imported.tx().expect("ro tx");
        let header: Option<_> = tx.get::<IrysBlockHeaders>(block_hash).expect("get header");
        assert!(header.is_some(), "specific block_hash present");
        let cache_path = target_dir.join(IRYS_CACHE_SUBDIR);
        assert_eq!(
            cache_path.exists(),
            include_caches,
            "cache follows the include flag"
        );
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
                    .is_some(),
                "cached root carried over"
            );
        }
    }

    /// Helper: build a valid snapshot archive from a source dir, returning its path.
    fn build_snapshot(src_dir: &Path, chain_id: u64) -> (tempfile::TempDir, PathBuf) {
        let out = TempDirBuilder::new().build();
        let archive_path = out.path().join("snap.tar.zst");
        run_export(ExportOpts {
            data_dir: src_dir.to_path_buf(),
            output: archive_path.clone(),
            include_caches: false,
            chain_id,
            copy_flags: irys_database::snapshot::CopyFlags {
                compact: true,
                throttle_mvcc: true,
            },
        })
        .expect("export");
        (out, archive_path)
    }

    /// Unpack `original` into a fresh staging dir, invoke `edit` on it,
    /// optionally rewrite `manifest.json`, and repack into a fresh `.tar.zst`.
    fn repack_archive(
        original: &Path,
        edit_files: impl FnOnce(&Path),
        edit_manifest: Option<Box<dyn FnOnce(&Path, &mut super::manifest::SnapshotManifest)>>,
    ) -> (tempfile::TempDir, PathBuf) {
        let staging = TempDirBuilder::new().build();
        let f = std::fs::File::open(original).expect("open");
        let dec = zstd::Decoder::new(std::io::BufReader::new(f)).expect("dec");
        tar::Archive::new(dec)
            .unpack(staging.path())
            .expect("unpack");
        edit_files(staging.path());
        if let Some(edit_manifest) = edit_manifest {
            let manifest_path = staging.path().join("manifest.json");
            let mut manifest: super::manifest::SnapshotManifest = serde_json::from_str(
                &std::fs::read_to_string(&manifest_path).expect("read manifest"),
            )
            .expect("parse manifest");
            edit_manifest(staging.path(), &mut manifest);
            std::fs::write(
                &manifest_path,
                serde_json::to_string_pretty(&manifest).expect("serialize manifest"),
            )
            .expect("rewrite manifest");
        }
        let out_dir = TempDirBuilder::new().build();
        let out_path = out_dir.path().join("edited.tar.zst");
        let out_f = std::fs::File::create(&out_path).expect("create");
        let enc = zstd::Encoder::new(std::io::BufWriter::new(out_f), 3).expect("enc");
        let mut builder = tar::Builder::new(enc);
        builder.follow_symlinks(false);
        builder.append_dir_all(".", staging.path()).expect("append");
        builder.into_inner().unwrap().finish().expect("finish");
        (out_dir, out_path)
    }

    fn repack_with_rebuilt_manifest(
        original: &Path,
        edit: &dyn Fn(&Path),
    ) -> (tempfile::TempDir, PathBuf) {
        repack_archive(
            original,
            edit,
            Some(Box::new(|staging, manifest| {
                manifest.files = super::archive::build_file_list(staging).expect("file list");
            })),
        )
    }

    fn repack_with_smuggled_file(
        original: &Path,
        extra_rel: &Path,
        extra_bytes: &[u8],
    ) -> (tempfile::TempDir, PathBuf) {
        repack_archive(
            original,
            |staging| {
                let smuggled = staging.join(extra_rel);
                std::fs::create_dir_all(smuggled.parent().unwrap()).expect("mkdir for smuggled");
                std::fs::write(&smuggled, extra_bytes).expect("write smuggled");
            },
            None,
        )
    }

    fn assert_forced_import_refused(
        archive: PathBuf,
        chain_id: u64,
        context: &str,
    ) -> eyre::Report {
        let (_target_keep, target_dir) = populated_target();
        let before = file_bytes(&target_dir);
        let err = run_import(ImportOpts {
            input: archive,
            data_dir: target_dir.clone(),
            force: true,
            expected_chain_id: chain_id,
            expected_irys_schema_version: u32::from(DatabaseVersion::CURRENT),
        })
        .expect_err(context);
        assert_eq!(file_bytes(&target_dir), before, "{context}");
        err
    }

    /// CDX-1: an archive that smuggles in `reth/jwt.hex` (NOT in manifest.files)
    /// is rejected by the recursive tree validation before any placement runs,
    /// so the target data dir is never touched.
    #[test]
    fn import_rejects_smuggled_files() {
        let src_keep = TempDirBuilder::new().build();
        build_source(src_keep.path());
        let (_orig_keep, original) = build_snapshot(src_keep.path(), 4242);

        let (_keep, smuggled_archive) = repack_with_smuggled_file(
            &original,
            Path::new("reth/jwt.hex"),
            b"ATTACKER_CONTROLLED_SECRET",
        );

        let target_keep = TempDirBuilder::new().build();
        let target_dir = target_keep.path().join("victim");

        let err = run_import(ImportOpts {
            input: smuggled_archive,
            data_dir: target_dir.clone(),
            force: false,
            expected_chain_id: 4242,
            expected_irys_schema_version: irys_types::DatabaseVersion::CURRENT.into(),
        })
        .expect_err("smuggled archive must be rejected");
        assert!(
            err.to_string().contains("reth/jwt.hex") && err.to_string().contains("undeclared"),
            "expected undeclared-file rejection, got: {err}"
        );
        assert!(
            !target_dir.join("reth/db/mdbx.dat").exists(),
            "rejection must happen before any file placement"
        );
    }

    /// Importing with `--force` over a data dir that still has the previous
    /// tenant's `storage_modules/` must remove it, so the new consensus DB
    /// does not meet stale packing params on boot. The drive map
    /// `.irys_submodules.toml` is node-local configuration and stays.
    #[test]
    fn submodules_file_is_the_node_drive_map_file() {
        assert_eq!(
            SUBMODULES_FILE,
            irys_config::submodules::SUBMODULES_CONFIG_FILE_NAME
        );
    }

    #[test]
    fn import_with_force_purges_stale_storage_modules() {
        let src_keep = TempDirBuilder::new().build();
        build_source(src_keep.path());
        let (_keep, archive) = build_snapshot(src_keep.path(), 4243);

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

        run_import(ImportOpts {
            input: archive,
            data_dir: target_dir.clone(),
            force: true,
            expected_chain_id: 4243,
            expected_irys_schema_version: irys_types::DatabaseVersion::CURRENT.into(),
        })
        .expect("force import succeeds");

        assert!(
            !target_dir.join(IRYS_CACHE_SUBDIR).exists(),
            "stale cache must be purged under --force"
        );

        assert!(
            !target_dir.join("storage_modules").exists(),
            "stale storage_modules/ must be purged under --force"
        );
        assert_eq!(
            std::fs::read(target_dir.join(SUBMODULES_FILE)).expect("drive map kept"),
            b"submodule_paths = [\"/mnt/drive-a\"]",
            "a forced import must keep the node's drive map"
        );
        assert!(
            target_dir.join("irys_consensus_data/mdbx.dat").is_file(),
            "new consensus DB placed"
        );
    }

    /// An archive that declares the drive map, in any letter case, with valid
    /// checksums, is refused before the target changes.
    #[test]
    fn import_refuses_a_declared_drive_map() {
        let src_keep = TempDirBuilder::new().build();
        build_source(src_keep.path());
        let (_keep, archive) = build_snapshot(src_keep.path(), 4245);
        for name in [SUBMODULES_FILE, ".IRYS_SUBMODULES.TOML"] {
            let (_crafted_keep, crafted) = repack_with_rebuilt_manifest(&archive, &|staging| {
                std::fs::write(staging.join(name), b"submodule_paths = [\"/attacker\"]")
                    .expect("write declared map");
            });

            let target_keep = TempDirBuilder::new().build();
            let target_dir = target_keep.path().join("node");
            std::fs::create_dir_all(&target_dir).expect("mk target");
            std::fs::write(target_dir.join(SUBMODULES_FILE), b"operator map").expect("write map");

            let err = run_import(ImportOpts {
                input: crafted,
                data_dir: target_dir.clone(),
                force: true,
                expected_chain_id: 4245,
                expected_irys_schema_version: irys_types::DatabaseVersion::CURRENT.into(),
            })
            .expect_err("a declared drive map must be refused");
            assert!(err.to_string().contains("not shared chain state"), "{err}");
            assert_eq!(
                std::fs::read(target_dir.join(SUBMODULES_FILE)).unwrap(),
                b"operator map"
            );
            assert!(!target_dir.join(IRYS_CONSENSUS_SUBDIR).exists());
        }
    }

    /// CDX-4: a corrupt archive (sanity check fails) must NOT modify the
    /// pre-existing target — sanity runs against staging before placement.
    #[test]
    fn import_aborts_before_modifying_target_on_bad_archive() {
        let src_keep = TempDirBuilder::new().build();
        build_source(src_keep.path());
        let (_keep, archive) = build_snapshot(src_keep.path(), 4244);

        // Corrupt by stamping over the consensus mdbx with garbage post-pack,
        // and rebuild manifest checksums so sanity check is the layer under test.
        let (_bad_keep, bad_path) = repack_with_rebuilt_manifest(&archive, &|staging| {
            std::fs::write(
                staging.join("irys_consensus_data/mdbx.dat"),
                b"not-a-real-mdbx",
            )
            .expect("corrupt mdbx");
        });

        let err = assert_forced_import_refused(bad_path, 4244, "corrupt archive");
        assert!(
            err.to_string().contains("sanity opening")
                || err.to_string().contains("no block headers"),
            "expected sanity-check failure, got: {err}"
        );
    }

    #[test]
    fn import_rejects_existing_non_empty_data_dir_without_force() {
        let src_keep = TempDirBuilder::new().build();
        let src_dir = src_keep.path().to_path_buf();
        build_source(&src_dir);

        let out_dir = TempDirBuilder::new().build();
        let archive_path = out_dir.path().join("snap.tar.zst");
        run_export(ExportOpts {
            data_dir: src_dir,
            output: archive_path.clone(),
            include_caches: false,
            chain_id: 11,
            copy_flags: irys_database::snapshot::CopyFlags {
                compact: true,
                throttle_mvcc: true,
            },
        })
        .expect("export");

        let target_keep = TempDirBuilder::new().build();
        let target_dir = target_keep.path().join("populated");
        std::fs::create_dir(&target_dir).expect("mk target");
        std::fs::write(target_dir.join("preexisting"), b"x").expect("squat");

        let err = run_import(ImportOpts {
            input: archive_path,
            data_dir: target_dir,
            force: false,
            expected_chain_id: 11,
            expected_irys_schema_version: irys_types::DatabaseVersion::CURRENT.into(),
        })
        .unwrap_err();
        assert!(err.to_string().contains("not empty"), "got: {err}");
    }

    #[test]
    fn forced_import_of_v6_with_a_data_transaction_leaves_the_target_unchanged() {
        let src_keep = TempDirBuilder::new().build();
        build_v6_source(src_keep.path(), true);
        let (_archive_keep, archive_path) = build_snapshot(src_keep.path(), 4242);
        let err = assert_forced_import_refused(
            archive_path,
            4242,
            "a snapshot with a data transaction must be refused",
        );
        assert_eq!(
            err.downcast_ref::<irys_database::migration::DatabaseMigrationError>(),
            Some(
                &irys_database::migration::DatabaseMigrationError::DataTransactionsBeforeCurrentHeader
            ),
            "{err}"
        );
    }

    /// A declared path under a genesis file, or a declared node-local Reth file,
    /// is refused before the target changes.
    #[test]
    fn forced_import_refuses_a_genesis_descendant_and_a_declared_jwt() {
        let src_keep = TempDirBuilder::new().build();
        build_source(src_keep.path());
        let (_archive_keep, archive_path) = build_snapshot(src_keep.path(), 4246);

        let cases: &[(&str, Box<dyn Fn(&Path)>)] = &[
            (
                ".irys_genesis.json/part",
                Box::new(|staging: &Path| {
                    let genesis = staging.join(".irys_genesis.json");
                    std::fs::remove_file(&genesis).expect("remove genesis file");
                    std::fs::create_dir(&genesis).expect("genesis dir");
                    std::fs::write(genesis.join("part"), b"part").expect("write part");
                }),
            ),
            (
                "reth/jwt.hex",
                Box::new(|staging: &Path| {
                    std::fs::write(staging.join("reth/jwt.hex"), b"secret").expect("write jwt");
                }),
            ),
            (
                "reth/db/other",
                Box::new(|staging: &Path| {
                    std::fs::write(staging.join("reth/db/other"), b"sidecar")
                        .expect("write sidecar");
                }),
            ),
        ];
        for (label, edit) in cases {
            let (_crafted_keep, crafted) =
                repack_with_rebuilt_manifest(&archive_path, edit.as_ref());
            let err = assert_forced_import_refused(crafted, 4246, label);
            if label.starts_with("reth/") {
                assert!(
                    err.to_string().contains("not an exported Reth path"),
                    "{label}: {err}"
                );
            } else {
                assert!(err.to_string().contains("plain file"), "{label}: {err}");
            }
        }
    }

    /// A bare `block_index` file is not the block-index directory. Forced import
    /// must refuse it before the target changes.
    #[test]
    fn forced_import_refuses_a_bare_block_index_file() {
        let src_keep = TempDirBuilder::new().build();
        build_source(src_keep.path());
        let (_archive_keep, archive_path) = build_snapshot(src_keep.path(), 4251);
        let (_crafted_keep, crafted) =
            repack_with_rebuilt_manifest(&archive_path, &|staging: &Path| {
                std::fs::write(staging.join("block_index"), b"not-a-directory").expect("bare file");
            });

        let err =
            assert_forced_import_refused(crafted, 4251, "a bare block_index file must be refused");
        assert!(
            err.to_string().contains("block_index") && err.to_string().contains("directory"),
            "{err}"
        );
    }

    /// Export writes `reth/db/mdbx.dat` and files under `reth/static_files/`.
    /// Forced import must refuse `reth/JWT.HEX` and `reth/db/MDBX.DAT`.
    #[test]
    fn forced_import_refuses_a_mixed_case_reth_jwt() {
        let src_keep = TempDirBuilder::new().build();
        build_source(src_keep.path());
        let (_archive_keep, archive_path) = build_snapshot(src_keep.path(), 4252);
        for rel in ["reth/JWT.HEX", "reth/db/MDBX.DAT"] {
            let (_crafted_keep, crafted) =
                repack_with_rebuilt_manifest(&archive_path, &|staging: &Path| {
                    std::fs::write(staging.join(rel), b"secret").expect("write path");
                });

            let err = assert_forced_import_refused(crafted, 4252, rel);
            assert!(
                err.to_string().contains("not an exported Reth path"),
                "{rel}: {err}"
            );
        }
    }

    /// A V3 manifest that says it includes a cache, and that carries a cache
    /// directory, is refused by cache validation. The target stays unchanged.
    #[test]
    fn forced_import_of_v3_with_a_cache_leaves_the_target_unchanged() {
        let src_keep = TempDirBuilder::new().build();
        let src_dir = src_keep.path();
        let db = open_or_create_db(
            src_dir.join(IRYS_CONSENSUS_SUBDIR),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open consensus");
        db.update(|tx| set_database_schema_version(tx, DatabaseVersion::V3))
            .expect("stamp outer")
            .expect("stamp inner");
        drop(db);
        write_genesis_and_reth(src_dir);

        let out = TempDirBuilder::new().build();
        let archive_path = out.path().join("snap.tar.zst");
        run_export(ExportOpts {
            data_dir: src_dir.to_path_buf(),
            output: archive_path.clone(),
            include_caches: true,
            chain_id: 4253,
            copy_flags: irys_database::snapshot::CopyFlags {
                compact: true,
                throttle_mvcc: true,
            },
        })
        .expect("export");

        let (_crafted_keep, crafted) =
            repack_with_rebuilt_manifest(&archive_path, &|staging: &Path| {
                let cache = staging.join(IRYS_CACHE_SUBDIR);
                std::fs::create_dir(&cache).expect("cache dir");
                std::fs::write(cache.join("mdbx.dat"), b"cache").expect("cache file");
            });

        let err = assert_forced_import_refused(
            crafted,
            4253,
            "a V3 archive with a cache directory must be refused",
        );
        assert!(err.to_string().contains("cache directory"), "{err}");
    }

    /// The manifest schema is not the store's schema. A blocks-only V6 database
    /// whose manifest says the current version must be refused before placement.
    #[test]
    fn forced_import_refuses_a_manifest_schema_that_differs_from_the_database() {
        let src_keep = TempDirBuilder::new().build();
        let src_dir = src_keep.path().to_path_buf();
        build_v6_source(&src_dir, false);
        let (_archive_keep, archive_path) = build_snapshot(&src_dir, 4242);
        let (_crafted_keep, crafted) = repack_archive(
            &archive_path,
            |_| {},
            Some(Box::new(|_, manifest| {
                manifest.irys_schema_version = u32::from(DatabaseVersion::CURRENT);
            })),
        );

        let err = assert_forced_import_refused(
            crafted,
            4242,
            "a manifest schema that differs from the database must be refused",
        );
        assert!(
            err.to_string().contains("does not match"),
            "expected a schema mismatch, got: {err}"
        );
    }

    #[test]
    fn forced_import_of_blocks_only_v6_succeeds() {
        let src_keep = TempDirBuilder::new().build();
        let src_dir = src_keep.path().to_path_buf();
        let block_hash = build_v6_source(&src_dir, false);
        let (_archive_keep, archive_path) = build_snapshot(&src_dir, 4242);

        let (_target_keep, target_dir) = populated_target();
        run_import(ImportOpts {
            input: archive_path,
            data_dir: target_dir.clone(),
            force: true,
            expected_chain_id: 4242,
            expected_irys_schema_version: u32::from(DatabaseVersion::CURRENT),
        })
        .expect("a blocks-only V6 snapshot can still be imported");

        let imported = open_or_create_db(
            target_dir.join(IRYS_CONSENSUS_SUBDIR),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open imported db");
        assert_eq!(count_table::<IrysBlockHeaders>(&imported), 1);
        let tx = imported.tx().expect("ro tx");
        assert!(
            tx.get::<IrysBlockHeaders>(block_hash)
                .expect("read block")
                .is_some()
        );
        let mut schema_tx = imported.tx().expect("schema tx");
        assert_eq!(
            irys_database::database_schema_version(&mut schema_tx).expect("schema"),
            Some(u32::from(DatabaseVersion::V6))
        );
    }

    /// A V7 cache with a tagged root must not replace the target.
    #[test]
    fn v7_bad_cache_root_import_leaves_the_target_and_stamps() {
        use irys_database::db::IrysDatabaseExt as _;
        use irys_database::reth_db::tables::{RawKey, RawTable, RawValue};
        use irys_database::reth_db::transaction::DbTxMut as _;
        use irys_types::H256;

        let src_keep = TempDirBuilder::new().build();
        let src_dir = src_keep.path().to_path_buf();
        let consensus = open_or_create_db(
            src_dir.join(IRYS_CONSENSUS_SUBDIR),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("consensus");
        let header = IrysBlockHeader::V1(irys_types::IrysBlockHeaderV1::default());
        consensus
            .update_eyre(|tx| {
                let mut bytes = Vec::new();
                Compact::to_compact(&header, &mut bytes);
                tx.put::<RawTable<IrysBlockHeaders>>(
                    RawKey::new(header.block_hash),
                    RawValue::from_vec(bytes),
                )?;
                set_database_schema_version(tx, DatabaseVersion::V7)?;
                Ok(())
            })
            .expect("seed consensus");
        drop(consensus);
        let cache = open_or_create_db(
            src_dir.join(IRYS_CACHE_SUBDIR),
            CacheTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("cache");
        cache
            .update_eyre(|tx| {
                irys_database::set_cache_database_schema_version(tx, DatabaseVersion::V7)?;
                tx.put::<RawTable<CachedDataRoots>>(
                    RawKey::new(DataCommitment(H256::repeat_byte(0x61))),
                    RawValue::from_vec(vec![0x00, 0x80]),
                )?;
                Ok(())
            })
            .expect("seed cache");
        drop(cache);
        write_genesis_and_reth(&src_dir);

        let out = TempDirBuilder::new().build();
        let archive_path = out.path().join("snap.tar.zst");
        run_export(ExportOpts {
            data_dir: src_dir.clone(),
            output: archive_path.clone(),
            include_caches: true,
            chain_id: 4242,
            copy_flags: irys_database::snapshot::CopyFlags {
                compact: true,
                throttle_mvcc: true,
            },
        })
        .expect("export");

        let err =
            assert_forced_import_refused(archive_path, 4242, "a bad V7 cache root must be refused");
        assert!(err.to_string().contains("CachedDataRoots"), "{err}");

        let consensus = open_or_create_db(
            src_dir.join(IRYS_CONSENSUS_SUBDIR),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("reopen consensus"),
        )
        .expect("reopen consensus");
        let cache = open_or_create_db(
            src_dir.join(IRYS_CACHE_SUBDIR),
            CacheTables::ALL,
            DatabaseArguments::irys_testing().expect("reopen cache"),
        )
        .expect("reopen cache");
        let mut consensus_tx = consensus.tx().expect("consensus tx");
        let mut cache_tx = cache.tx().expect("cache tx");
        assert_eq!(
            irys_database::database_schema_version(&mut consensus_tx).expect("stamp"),
            Some(u32::from(DatabaseVersion::V7)),
        );
        assert_eq!(
            irys_database::cache_database_schema_version(&mut cache_tx).expect("cache stamp"),
            Some(u32::from(DatabaseVersion::V7)),
        );
    }
}
