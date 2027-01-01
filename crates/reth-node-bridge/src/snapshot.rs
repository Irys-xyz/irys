//! Reth execution-layer snapshotting.
//!
//! Produces a portable copy of the chain-wide Reth state from a stopped or
//! running data directory. The output layout mirrors the input layout for
//! `db/` and `static_files/` so a fresh Reth instance can pick it up by
//! dropping the snapshot into place.
//!
//! In this build, the persistent rocksdb history dir is unused
//! (`RocksDBProvider` is a zero-sized stub — see `crates/cli/src/db_utils.rs`).
//! Only `db/` (mdbx) and `static_files/` are required for bootstrap.
//!
//! A snapshot carries `db/mdbx.dat` and the files under `static_files/`.
//! The importer allows those paths and no others. These entries stay on the
//! node:
//! * `blobstore/` — mempool blob cache, re-downloaded on sync
//! * `discovery-secret`, `jwt.hex`, `known-peers.json` — node network identity
//! * `reth.toml` — node-specific config
//! * `invalid_block_hooks/` — debug artifacts
//! * `logs/` — runtime logs
//! * `rocksdb/` — unused in this build

use eyre::Context as _;
use irys_database::snapshot::{CopyFlags, copy_dir_recursive, copy_mdbx_env};
use reth_db::mdbx::DatabaseArguments;
use reth_db::transaction::DbTx as _;
use reth_db::{Database as _, DatabaseEnv, DatabaseEnvKind, DatabaseError, StageCheckpoints};
use reth_node_core::version::default_client_version;
use std::path::Path;

pub const RETH_DB_DIR: &str = "db";
pub const RETH_STATIC_FILES_DIR: &str = "static_files";

/// `rel` is relative to the `reth/` directory, with `/` separators.
///
/// Export writes `db/mdbx.dat` and files below `static_files/`. The importer
/// allows the same paths.
pub fn is_exported_reth_path(rel: &str) -> bool {
    let Some((head, tail)) = rel.split_once('/') else {
        return false;
    };
    match head {
        RETH_DB_DIR => tail == "mdbx.dat",
        RETH_STATIC_FILES_DIR => !tail.is_empty(),
        _ => false,
    }
}
/// Stage ID whose checkpoint marks the highest fully-processed Reth block.
/// Mirrors `reth_stages_types::StageId::Finish.as_ref()`, hard-coded here to
/// avoid pulling another crate just for one constant.
const RETH_FINISH_STAGE: &str = "Finish";
/// MDBX error code returned by `mdbx_dbi_open` when the named subdb has never
/// been created — e.g., reading from `StageCheckpoints` in a DB that has not
/// yet completed any stages. Treated as "no checkpoint" rather than an error.
const MDBX_NOTFOUND: i32 = -30798;

/// Snapshot the chain-wide Reth state under `src_reth_dir` into `dest_reth_dir`.
///
/// `src_reth_dir` is the `.irys/reth/` directory of a node (stopped or running).
/// `dest_reth_dir` is a fresh (empty or non-existent) destination. On success,
/// `dest_reth_dir` will contain:
///
/// ```text
/// dest_reth_dir/
///   db/mdbx.dat
///   static_files/<segments>
/// ```
///
/// Returns the highest fully-processed Reth block number read from the source
/// `StageCheckpoints` table at copy time. `None` if the source has not yet
/// completed any blocks (e.g., a freshly initialized node).
///
/// # Consistency caveat (running node)
///
/// `db/` is copied via `mdbx_env_copy(2)` (MVCC-consistent at its own instant)
/// while `static_files/` is a plain recursive file copy taken slightly later.
/// The two are NOT a single atomic snapshot: against a *running* node that
/// advances between the two copies, the static-file segments can be ahead of
/// the mdbx tip. Export against a stopped node for a guaranteed-consistent
/// pair; the running-node path trades that guarantee for availability.
pub fn snapshot_reth_state(
    src_reth_dir: &Path,
    dest_reth_dir: &Path,
    flags: CopyFlags,
) -> eyre::Result<Option<u64>> {
    let src_db = src_reth_dir.join(RETH_DB_DIR);
    if !src_db.is_dir() {
        eyre::bail!(
            "expected reth db at {} (is the path correct?)",
            src_db.display()
        );
    }

    if dest_reth_dir.exists() {
        let mut entries = std::fs::read_dir(dest_reth_dir)
            .with_context(|| format!("reading destination {}", dest_reth_dir.display()))?;
        if entries.next().is_some() {
            eyre::bail!("destination {} is not empty", dest_reth_dir.display());
        }
    } else {
        std::fs::create_dir_all(dest_reth_dir)
            .with_context(|| format!("creating dest {}", dest_reth_dir.display()))?;
    }

    let db = open_reth_db_read_only(&src_db)?;
    let tip = read_finish_checkpoint(&db).context("reading Reth Finish stage checkpoint")?;
    let dest_db = dest_reth_dir.join(RETH_DB_DIR);
    copy_mdbx_env(&db, &dest_db, flags)
        .with_context(|| format!("copying reth mdbx to {}", dest_db.display()))?;

    let src_static = src_reth_dir.join(RETH_STATIC_FILES_DIR);
    if src_static.is_dir() {
        let dest_static = dest_reth_dir.join(RETH_STATIC_FILES_DIR);
        copy_dir_recursive(&src_static, &dest_static).with_context(|| {
            format!(
                "copying static_files from {} to {}",
                src_static.display(),
                dest_static.display()
            )
        })?;
        if tip.is_some() && !dir_contains_regular_file(&dest_static)? {
            eyre::bail!(
                "reth static_files at {} is empty despite Finish checkpoint {:?}",
                src_static.display(),
                tip
            );
        }
    } else if let Some(finish_tip) = tip {
        eyre::bail!(
            "expected reth static_files at {} for Finish checkpoint {finish_tip}",
            src_static.display()
        );
    }

    // Check the files this copy wrote. A sample path can stay allowed while a
    // new sidecar is not.
    refuse_unexported_reth_files(dest_reth_dir)?;

    Ok(tip)
}

/// Returns `true` when `dir` contains at least one regular file (recursively).
pub fn dir_contains_regular_file(dir: &Path) -> eyre::Result<bool> {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(current) = pending.pop() {
        for entry in
            std::fs::read_dir(&current).with_context(|| format!("reading {}", current.display()))?
        {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_file() {
                return Ok(true);
            }
            if file_type.is_dir() {
                pending.push(entry.path());
            }
        }
    }
    Ok(false)
}

/// Every regular file under `dest_reth_dir` must be an exported Reth path.
fn refuse_unexported_reth_files(dest_reth_dir: &Path) -> eyre::Result<()> {
    let mut pending = vec![dest_reth_dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in
            std::fs::read_dir(&dir).with_context(|| format!("reading {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            let file_type = entry.file_type()?;
            if file_type.is_dir() {
                pending.push(path);
                continue;
            }
            if !file_type.is_file() {
                eyre::bail!(
                    "reth snapshot wrote a non-regular file at {}",
                    path.display()
                );
            }
            let rel = path
                .strip_prefix(dest_reth_dir)
                .expect("path is under the snapshot");
            let Some(rel) = rel.to_str() else {
                eyre::bail!("reth snapshot path is not UTF-8: {}", path.display());
            };
            if !is_exported_reth_path(rel) {
                eyre::bail!("reth snapshot wrote {rel}, which is not an exported Reth path");
            }
        }
    }
    Ok(())
}

pub(crate) fn read_finish_checkpoint(db: &DatabaseEnv) -> eyre::Result<Option<u64>> {
    let tx = db.tx().context("opening RO tx for stage checkpoint")?;
    match tx.get::<StageCheckpoints>(RETH_FINISH_STAGE.to_owned()) {
        Ok(cp) => Ok(cp.map(|c| c.block_number)),
        Err(DatabaseError::Open(info)) if info.code == MDBX_NOTFOUND => Ok(None),
        Err(e) => Err(eyre::Report::new(e).wrap_err("reading StageCheckpoints[Finish]")),
    }
}

pub(crate) fn open_reth_db_read_only(db_path: &Path) -> eyre::Result<DatabaseEnv> {
    DatabaseEnv::open(
        db_path,
        DatabaseEnvKind::RO,
        DatabaseArguments::new(default_client_version())
            .with_log_level(None)
            .with_exclusive(Some(false)),
    )
    .with_context(|| format!("opening reth db at {}", db_path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::utils::TempDirBuilder;
    use reth_db::mdbx::DatabaseArguments;
    use reth_db::transaction::DbTxMut as _;
    use reth_stages_types::StageCheckpoint;

    fn write_static_file(dir: &Path, name: &str, content: &[u8]) {
        std::fs::write(dir.join(name), content).expect("write static file");
    }

    fn open_reth_db_rw(path: &Path) -> DatabaseEnv {
        DatabaseEnv::open(
            path,
            DatabaseEnvKind::RW,
            DatabaseArguments::new(default_client_version())
                .with_log_level(None)
                .with_exclusive(Some(false)),
        )
        .expect("open rw")
    }

    fn populate_reth_db(env: &DatabaseEnv) {
        env.update(|_tx| Ok::<(), eyre::Report>(()))
            .expect("rw txn outer")
            .expect("rw txn inner");
    }

    /// Open RW, create the Reth table schema, write a Finish checkpoint, drop.
    /// Mirrors the on-disk layout Reth's `init_db` would produce so that
    /// `read_finish_checkpoint` finds a real subdb to read from.
    fn write_finish_checkpoint(src_db: &Path, block_number: u64) {
        let mut env = open_reth_db_rw(src_db);
        env.create_tables().expect("create tables");
        env.update(|tx| {
            tx.put::<StageCheckpoints>(
                RETH_FINISH_STAGE.to_owned(),
                StageCheckpoint::new(block_number),
            )
        })
        .expect("put checkpoint outer")
        .expect("put checkpoint inner");
    }

    #[test]
    fn snapshot_copies_db_and_static_files() {
        let src_dir = TempDirBuilder::new().build();
        let src_reth = src_dir.path().join("reth");
        let src_db = src_reth.join("db");
        let src_static = src_reth.join("static_files");
        std::fs::create_dir_all(&src_db).expect("create src db");
        std::fs::create_dir_all(&src_static).expect("create src static");

        let env = open_reth_db_rw(&src_db);
        populate_reth_db(&env);
        drop(env);
        write_finish_checkpoint(&src_db, 4_242);

        // Static file fixtures of different sizes so the copy walks more than one entry.
        write_static_file(&src_static, "headers.jf", b"some-headers-payload");
        write_static_file(&src_static, "headers.idx", b"idx");
        std::fs::create_dir(src_static.join("sub")).expect("create sub");
        write_static_file(&src_static.join("sub"), "deep.dat", b"\x00\x01\x02");

        // Add a node-local sidecar that the snapshot must NOT copy.
        std::fs::write(src_reth.join("jwt.hex"), b"secret").expect("write jwt");
        std::fs::write(src_reth.join("discovery-secret"), b"sec").expect("write disc");

        let dest_dir = TempDirBuilder::new().build();
        let dest_reth = dest_dir.path().join("dest-reth");

        let tip =
            snapshot_reth_state(&src_reth, &dest_reth, CopyFlags::default()).expect("snapshot");
        assert_eq!(tip, Some(4_242), "Finish checkpoint surfaced");

        assert!(dest_reth.join("db/mdbx.dat").is_file(), "mdbx.dat copied");
        assert_eq!(
            std::fs::read(dest_reth.join("static_files/headers.jf")).expect("read"),
            b"some-headers-payload"
        );
        assert_eq!(
            std::fs::read(dest_reth.join("static_files/headers.idx")).expect("read"),
            b"idx"
        );
        assert_eq!(
            std::fs::read(dest_reth.join("static_files/sub/deep.dat")).expect("read"),
            b"\x00\x01\x02"
        );
        assert!(
            !dest_reth.join("jwt.hex").exists(),
            "node-local jwt.hex must NOT be copied"
        );
        assert!(
            !dest_reth.join("discovery-secret").exists(),
            "node-local discovery-secret must NOT be copied"
        );
    }

    #[test]
    fn finish_stage_constant_matches_reth() {
        assert_eq!(
            RETH_FINISH_STAGE,
            reth_stages_types::StageId::Finish.to_string(),
            "RETH_FINISH_STAGE drifted from reth_stages_types::StageId::Finish — \
             tip extraction would silently start returning None"
        );
    }

    #[test]
    fn snapshot_fails_when_src_db_missing() {
        let src_dir = TempDirBuilder::new().build();
        let dest_dir = TempDirBuilder::new().build();
        let err = snapshot_reth_state(
            src_dir.path(),
            &dest_dir.path().join("d"),
            CopyFlags::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("expected reth db"), "got: {err}");
    }

    #[test]
    fn snapshot_returns_none_tip_when_finish_checkpoint_absent() {
        let src_dir = TempDirBuilder::new().build();
        let src_reth = src_dir.path().join("reth");
        let src_db = src_reth.join("db");
        std::fs::create_dir_all(&src_db).expect("create src db");
        let env = open_reth_db_rw(&src_db);
        populate_reth_db(&env);
        drop(env);

        let dest_dir = TempDirBuilder::new().build();
        let dest_reth = dest_dir.path().join("dest-reth");

        let tip =
            snapshot_reth_state(&src_reth, &dest_reth, CopyFlags::default()).expect("snapshot");
        assert_eq!(
            tip, None,
            "fresh DB without Finish checkpoint reports no tip"
        );
    }

    #[test]
    fn snapshot_fails_when_dest_not_empty() {
        let src_dir = TempDirBuilder::new().build();
        let src_db = src_dir.path().join("db");
        std::fs::create_dir(&src_db).expect("create db dir");
        let _env = open_reth_db_rw(&src_db);

        let dest_dir = TempDirBuilder::new().build();
        std::fs::write(dest_dir.path().join("squatter"), b"x").expect("write squatter");

        let err =
            snapshot_reth_state(src_dir.path(), dest_dir.path(), CopyFlags::default()).unwrap_err();
        assert!(err.to_string().contains("not empty"), "got: {err}");
    }

    #[test]
    fn snapshot_fails_when_finish_checkpoint_present_but_static_files_missing_or_empty() {
        let src_dir = TempDirBuilder::new().build();
        let src_reth = src_dir.path().join("reth");
        let src_db = src_reth.join("db");
        std::fs::create_dir_all(&src_db).expect("create src db");
        let env = open_reth_db_rw(&src_db);
        populate_reth_db(&env);
        drop(env);
        write_finish_checkpoint(&src_db, 10);

        let dest_dir = TempDirBuilder::new().build();
        let err = snapshot_reth_state(
            &src_reth,
            &dest_dir.path().join("missing-static"),
            CopyFlags::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("static_files"), "got: {err}");

        std::fs::create_dir_all(src_reth.join("static_files")).expect("create empty static_files");
        let err = snapshot_reth_state(
            &src_reth,
            &dest_dir.path().join("empty-static"),
            CopyFlags::default(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("empty"), "got: {err}");
    }

    #[test]
    fn snapshot_refuses_a_db_sidecar_and_a_mixed_case_db_name() {
        let other = TempDirBuilder::new().build();
        std::fs::create_dir_all(other.path().join("db")).expect("db dir");
        std::fs::write(other.path().join("db/other"), b"x").expect("write other");
        let err = refuse_unexported_reth_files(other.path()).unwrap_err();
        assert!(err.to_string().contains("db/other"), "{err}");

        let mixed = TempDirBuilder::new().build();
        std::fs::create_dir_all(mixed.path().join("db")).expect("db dir");
        std::fs::write(mixed.path().join("db/MDBX.DAT"), b"x").expect("write mixed");
        let err = refuse_unexported_reth_files(mixed.path()).unwrap_err();
        assert!(err.to_string().contains("MDBX.DAT"), "{err}");

        let allowed = TempDirBuilder::new().build();
        std::fs::create_dir_all(allowed.path().join("db")).expect("db dir");
        std::fs::create_dir_all(allowed.path().join("static_files/sub")).expect("static dir");
        std::fs::write(allowed.path().join("db/mdbx.dat"), b"db").expect("write db");
        std::fs::write(allowed.path().join("static_files/sub/deep.dat"), b"s")
            .expect("write static");
        refuse_unexported_reth_files(allowed.path()).expect("exported paths");
    }
}
