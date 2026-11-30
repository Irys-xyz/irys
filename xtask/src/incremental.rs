//! Delete incremental-compilation caches that nothing has used recently.
//!
//! Cargo keeps one `incremental/<crate>-<hash>/` per unit, and rustc only cleans inside the
//! directory of a unit it is compiling. A directory whose unit changed hash, or whose unit the unit
//! prune removed, is never deleted, so these caches grow without bound (tens of GiB per worktree).
//! kache strips Cargo's incremental flag from cached builds and keeps its own state under
//! `incremental.kache-auto`, which this pass never touches; caches here come from builds without
//! kache and from before it.
//!
//! rustc writes a new session directory into `<crate>-<hash>/` every time it compiles that unit,
//! so the newest mtime of the directory and its entries is when rustc last compiled it. A unit that
//! cargo finds up to date does not touch it. Deleting a cache never makes a build wrong; it only
//! costs one non-incremental compile of that crate.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// What one incremental prune pass removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct IncrementalPruneReport {
    /// `<crate>-<hash>` cache directories removed.
    pub removed_dirs: usize,
    pub removed_bytes: u64,
}

/// Remove every `incremental/<crate>-<hash>/` directory under `target_dir` (both
/// `<profile>/incremental` and `<triple>/<profile>/incremental`) last written before
/// `unused_before`.
///
/// `target_dir` itself may be a symlink. Below it, no symlink found by the scan is followed: not at
/// the triple, the profile, the `incremental` directory or a cache directory, and
/// `fs::remove_dir_all` does not follow symlinks inside the cache. A directory swapped for a
/// symlink after the scan is not detected.
pub fn prune_incremental(
    target_dir: &Path,
    unused_before: SystemTime,
) -> io::Result<IncrementalPruneReport> {
    let mut report = IncrementalPruneReport::default();
    let target_dir = match target_dir.canonicalize() {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(report),
        Err(e) => return Err(e),
    };
    for dir in incremental_dirs(&target_dir)? {
        for entry in fs::read_dir(&dir)? {
            let cache = entry?.path();
            if !is_real_dir(&cache)? {
                continue;
            }
            if !is_unused(&cache, unused_before)? {
                tracing::debug!(cache = %cache.display(), "keeping incremental cache: written recently");
                continue;
            }
            let bytes = tree_size(&cache);
            // rustc can start a session in this cache while the size walk runs.
            if !is_unused(&cache, unused_before)? {
                tracing::debug!(cache = %cache.display(), "keeping incremental cache: written during the prune");
                continue;
            }
            tracing::debug!(cache = %cache.display(), "removing incremental cache");
            match fs::remove_dir_all(&cache) {
                Ok(()) => {
                    report.removed_dirs += 1;
                    report.removed_bytes += bytes;
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
    }
    Ok(report)
}

/// `true` when `cache` still exists and rustc last wrote it before `unused_before`. A cache that a
/// concurrent prune already removed is not unused.
fn is_unused(cache: &Path, unused_before: SystemTime) -> io::Result<bool> {
    Ok(last_written(cache)?.is_some_and(|written| written < unused_before))
}

/// The real `incremental` directories one or two levels below `target_dir`.
fn incremental_dirs(target_dir: &Path) -> io::Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    if !is_real_dir(target_dir)? {
        return Ok(found);
    }
    for entry in fs::read_dir(target_dir)? {
        let level1 = entry?.path();
        if !is_real_dir(&level1)? {
            continue;
        }
        let direct = level1.join("incremental");
        if is_real_dir(&direct)? {
            found.push(direct);
            continue;
        }
        // `<triple>/<profile>/incremental` for `--target` builds. `symlink_metadata` follows every
        // component but the last, so the profile is checked before `incremental` is appended.
        for entry in fs::read_dir(&level1)? {
            let level2 = entry?.path();
            if !is_real_dir(&level2)? {
                continue;
            }
            let nested = level2.join("incremental");
            if is_real_dir(&nested)? {
                found.push(nested);
            }
        }
    }
    Ok(found)
}

fn is_real_dir(path: &Path) -> io::Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(meta.is_dir()),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(false)
        }
        Err(e) => Err(e),
    }
}

/// The newest mtime of `dir` and its direct entries (rustc's session dirs and lock files), or
/// `None` when `dir` is gone.
fn last_written(dir: &Path) -> io::Result<Option<SystemTime>> {
    let mut latest = match fs::symlink_metadata(dir) {
        Ok(meta) => meta.modified()?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    for entry in entries {
        let entry = entry?;
        match entry.metadata() {
            Ok(meta) => latest = latest.max(meta.modified()?),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(Some(latest))
}

fn tree_size(dir: &Path) -> u64 {
    fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => tree_size(&e.path()),
            _ => e.metadata().map(|m| m.len()).unwrap_or(0),
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::TempDirBuilder;
    use std::time::Duration;

    const DAY: Duration = Duration::from_secs(86_400);

    fn age(path: &Path, by: Duration) {
        let then = SystemTime::now() - by;
        // Opened read-only so a directory can be aged too.
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(then).set_accessed(then))
            .unwrap();
    }

    /// `incremental/<name>/s-session/query-cache.bin`, with the session, the cache dir and its
    /// file all last written `by` ago.
    fn cache(incremental: &Path, name: &str, by: Duration) -> PathBuf {
        let dir = incremental.join(name);
        let session = dir.join("s-session");
        fs::create_dir_all(&session).unwrap();
        let file = session.join("query-cache.bin");
        fs::write(&file, vec![0_u8; 1000]).unwrap();
        age(&file, by);
        age(&session, by);
        age(&dir, by);
        dir
    }

    #[test]
    fn removes_old_caches_and_keeps_recent_ones() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let old = cache(&inc, "irys_types-1abc", 3 * DAY);
        let recent = cache(&inc, "irys_types-2def", Duration::from_secs(60));

        let report = prune_incremental(tmp.path(), SystemTime::now() - DAY).unwrap();

        assert_eq!(report.removed_dirs, 1);
        assert_eq!(report.removed_bytes, 1000);
        assert!(!old.exists());
        assert!(recent.exists());
    }

    #[test]
    fn a_new_session_keeps_an_old_cache_dir() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_actors-3ghi", 3 * DAY);
        // rustc compiled the unit again: a fresh session dir, while the cache dir's own mtime
        // is aged back to before the cut-off.
        fs::create_dir(dir.join("s-new-working")).unwrap();
        age(&dir, 3 * DAY);

        let report = prune_incremental(tmp.path(), SystemTime::now() - DAY).unwrap();

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.exists());
    }

    #[test]
    fn covers_target_triple_profiles() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp
            .path()
            .join("wasm32-unknown-unknown/release/incremental");
        let old = cache(&inc, "bundles-4jkl", 3 * DAY);

        let report = prune_incremental(tmp.path(), SystemTime::now() - DAY).unwrap();

        assert_eq!(report.removed_dirs, 1);
        assert!(!old.exists());
    }

    #[test]
    fn does_not_follow_symlinks() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let outside = cache(elsewhere.path(), "outside-5mno", 3 * DAY);
        let target = tmp.path().join("target");
        fs::create_dir_all(target.join("debug")).unwrap();
        // A symlinked `incremental` dir and a symlinked cache dir are both left alone.
        std::os::unix::fs::symlink(elsewhere.path(), target.join("debug/incremental")).unwrap();
        fs::create_dir_all(target.join("release/incremental")).unwrap();
        std::os::unix::fs::symlink(&outside, target.join("release/incremental/linked-6pqr"))
            .unwrap();

        let report = prune_incremental(&target, SystemTime::now() - DAY).unwrap();

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(outside.join("s-session/query-cache.bin").exists());
    }

    #[test]
    fn does_not_follow_a_symlinked_target_triple_profile() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let outside = cache(
            &elsewhere.path().join("incremental"),
            "outside-7stu",
            3 * DAY,
        );
        let target = tmp.path().join("target");
        fs::create_dir_all(target.join("x86_64-unknown-linux-gnu")).unwrap();
        // `<triple>/<profile>` is a symlink to a tree that has an old cache in `incremental/`.
        std::os::unix::fs::symlink(
            elsewhere.path(),
            target.join("x86_64-unknown-linux-gnu/debug"),
        )
        .unwrap();

        let report = prune_incremental(&target, SystemTime::now() - DAY).unwrap();

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(outside.exists());
    }

    #[test]
    fn follows_a_symlinked_target_dir_root() {
        let tmp = TempDirBuilder::new().build();
        let real = tmp.path().join("real-target");
        let old = cache(&real.join("debug/incremental"), "irys_vdf-8vwx", 3 * DAY);
        let link = tmp.path().join("target");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let report = prune_incremental(&link, SystemTime::now() - DAY).unwrap();

        assert_eq!(report.removed_dirs, 1);
        assert!(!old.exists());
    }

    #[test]
    fn missing_target_dir_is_a_no_op() {
        let tmp = TempDirBuilder::new().build();
        let report =
            prune_incremental(&tmp.path().join("absent"), SystemTime::now() - DAY).unwrap();
        assert_eq!(report, IncrementalPruneReport::default());
    }
}
