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
//!
//! # Compilers that run during the prune
//!
//! A plain `cargo` build or rust-analyzer does not take the xtask run lock, so rustc can use a
//! cache while this pass runs. rustc holds a lock on `s-<session>.lock` while it writes the session
//! directory `s-<session>-working`, and while it copies from a finished session
//! (`rustc_incremental::persist::fs`). This pass takes the same locks, in the same way as rustc's
//! own garbage collection: exclusive and without waiting. It leaves the cache alone when one is
//! held, and holds them until the cache is gone.
//!
//! A cache is renamed to `<crate>-<hash>.xtask-prune` before its files are deleted. rustc never
//! reads that name, so a compiler sees the full cache or no cache, also when the delete stops
//! halfway. A later pass deletes a leftover of that name at any age.
//!
//! One window stays open: a compiler that has made the cache directory and has not yet made its
//! session directory when the rename happens (a few system calls). That compile can fail with an
//! incremental-compilation error; the next one works.
//!
//! # Symlinks
//!
//! Each directory below the target directory is opened without following a symlink, and each
//! check, rename and delete is relative to an open directory. A directory that is swapped for a
//! symlink during the pass cannot move a delete to another tree.

use std::collections::HashMap;
use std::ffi::{CStr, CString};
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime};

use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{AtFlags, CWD, Dir, FileType, FlockOperation, Mode, OFlags, Stat};
use rustix::io::Errno;

/// The suffix of a cache that a prune renamed and has not fully deleted. A crate name has no `.`,
/// so rustc never uses a directory with this name.
const TOMBSTONE_SUFFIX: &str = ".xtask-prune";

/// What one incremental prune pass removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct IncrementalPruneReport {
    /// `<crate>-<hash>` cache directories removed.
    pub removed_dirs: usize,
    pub removed_bytes: u64,
}

/// Remove every `incremental/<crate>-<hash>/` directory under `target_dir` (both
/// `<profile>/incremental` and `<triple>/<profile>/incremental`) last written before
/// `unused_before`, unless a compiler holds one of its session locks.
///
/// `target_dir` itself may be a symlink. Below it, no symlink is followed: not at the triple, the
/// profile, the `incremental` directory or a cache directory, and not inside a cache.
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
    let Some(target) = open_real_dir(CWD, &target_dir)? else {
        return Ok(report);
    };
    for incremental in incremental_dirs(&target)? {
        let mut names = entry_names(&incremental)?;
        // Leftovers first: a cache cannot take the name of a leftover that still exists.
        names.sort_by_key(|name| !is_tombstone(name));
        for name in names {
            if let Some(bytes) = prune_entry(&incremental, &name, unused_before)? {
                report.removed_dirs += 1;
                report.removed_bytes += bytes;
            }
        }
    }
    Ok(report)
}

/// Remove the cache `name` in `incremental` when it is unused. Returns the bytes removed, or
/// `None` when the entry was kept.
fn prune_entry(
    incremental: &OwnedFd,
    name: &CStr,
    unused_before: SystemTime,
) -> io::Result<Option<u64>> {
    let Some(cache) = open_real_dir(incremental, name)? else {
        return Ok(None);
    };
    if is_tombstone(name) {
        tracing::debug!(cache = ?name, "removing the rest of a cache that a prune renamed");
        return remove_dir(incremental, name, &cache).map(Some);
    }
    let mut locks = SessionLocks::new();
    if !is_unused(&cache, name, unused_before, &mut locks)? {
        return Ok(None);
    }
    let mut tombstone = name.to_bytes().to_vec();
    tombstone.extend_from_slice(TOMBSTONE_SUFFIX.as_bytes());
    let tombstone = CString::new(tombstone).map_err(io::Error::other)?;
    rustix::fs::renameat(incremental, name, incremental, &tombstone)?;
    // A compiler that started between the checks and the rename has its session in the renamed
    // directory, and its lock is not in `locks`. No compiler can start there after the rename.
    if !is_unused(&cache, name, unused_before, &mut locks)? {
        match rustix::fs::renameat(incremental, &tombstone, incremental, name) {
            Ok(()) => return Ok(None),
            // The compiler made the cache directory again after the rename. Nothing uses the
            // renamed one.
            Err(e) => tracing::debug!(cache = ?name, "renamed cache not put back: {e}"),
        }
    }
    tracing::debug!(cache = ?name, "removing incremental cache");
    remove_dir(incremental, &tombstone, &cache).map(Some)
}

/// The session locks this pass holds on one cache, by lock file name. Closing a file releases
/// its lock.
type SessionLocks = HashMap<CString, OwnedFd>;

/// `true` when rustc last wrote `cache` before `unused_before` and no compiler holds a session
/// lock in it. Then `locks` holds every session lock of the cache.
fn is_unused(
    cache: &OwnedFd,
    name: &CStr,
    unused_before: SystemTime,
    locks: &mut SessionLocks,
) -> io::Result<bool> {
    // The age goes first: a lock that this pass takes makes a compiler ignore that session, and
    // a cache in use must not lose a session that way.
    if last_written(cache)? >= unused_before {
        tracing::debug!(cache = ?name, "keeping incremental cache: written recently");
        return Ok(false);
    }
    for lock_name in entry_names(cache)? {
        if !is_session_lock(&lock_name) || locks.contains_key(&lock_name) {
            continue;
        }
        let Some(lock) = try_lock_session(cache, &lock_name)? else {
            tracing::debug!(cache = ?name, "keeping incremental cache: a compiler uses it");
            return Ok(false);
        };
        locks.insert(lock_name, lock);
    }
    Ok(true)
}

/// rustc names a session lock `s-<timestamp>-<random>.lock`.
fn is_session_lock(name: &CStr) -> bool {
    let name = name.to_bytes();
    name.starts_with(b"s-") && name.ends_with(b".lock")
}

fn is_tombstone(name: &CStr) -> bool {
    name.to_bytes().ends_with(TOMBSTONE_SUFFIX.as_bytes())
}

/// Take the exclusive lock on a session lock file without waiting. `None` when a compiler holds
/// it, or removed the file after the directory was listed.
///
/// rustc locks with `flock` on Linux and with `fcntl` on other Unix systems
/// (`rustc_data_structures::flock`). On Linux the two kinds do not see each other, so this uses
/// the kind that rustc uses.
fn try_lock_session(cache: &OwnedFd, name: &CStr) -> io::Result<Option<OwnedFd>> {
    let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = match rustix::fs::openat(cache, name, flags, Mode::empty()) {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    #[cfg(target_os = "linux")]
    let locked = rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive);
    #[cfg(not(target_os = "linux"))]
    let locked = rustix::fs::fcntl_lock(&file, FlockOperation::NonBlockingLockExclusive);
    match locked {
        Ok(()) => Ok(Some(file)),
        Err(Errno::WOULDBLOCK | Errno::ACCESS) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The `incremental` directories one or two levels below `target`.
fn incremental_dirs(target: &OwnedFd) -> io::Result<Vec<OwnedFd>> {
    let mut found = Vec::new();
    for name in entry_names(target)? {
        let Some(level1) = open_real_dir(target, &name)? else {
            continue;
        };
        if let Some(direct) = open_real_dir(&level1, c"incremental")? {
            found.push(direct);
            continue;
        }
        // `<triple>/<profile>/incremental` for `--target` builds.
        for name in entry_names(&level1)? {
            let Some(level2) = open_real_dir(&level1, &name)? else {
                continue;
            };
            if let Some(nested) = open_real_dir(&level2, c"incremental")? {
                found.push(nested);
            }
        }
    }
    Ok(found)
}

/// Open the directory `name` in `parent`. `None` when it is missing, is a symlink or is not a
/// directory.
fn open_real_dir(parent: impl AsFd, name: impl rustix::path::Arg) -> io::Result<Option<OwnedFd>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::openat(parent, name, flags, Mode::empty()) {
        Ok(dir) => Ok(Some(dir)),
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The names in `dir`, without `.` and `..`.
fn entry_names(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
    Ok(names)
}

/// The newest mtime of `dir` and its direct entries (rustc's session dirs and lock files).
fn last_written(dir: &OwnedFd) -> io::Result<SystemTime> {
    let mut latest = modified(&rustix::fs::fstat(dir)?);
    for name in entry_names(dir)? {
        match rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => latest = latest.max(modified(&stat)),
            Err(Errno::NOENT) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(latest)
}

fn modified(stat: &Stat) -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::new(stat_int(stat.st_mtime), stat_int(stat.st_mtime_nsec))
}

/// A `Stat` field as the integer type the caller needs. The field types are not the same on
/// every platform, so a cast would be a no-op on some of them.
fn stat_int<T: TryInto<U>, U: Default>(field: T) -> U {
    field.try_into().unwrap_or_default()
}

/// Delete the directory `name` in `parent`, which is open as `dir`. Returns the bytes removed.
fn remove_dir(parent: &OwnedFd, name: &CStr, dir: &OwnedFd) -> io::Result<u64> {
    let bytes = remove_entries(dir)?;
    rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    Ok(bytes)
}

/// Delete everything in `dir`. A symlink is unlinked, not followed. Returns the sum of the file
/// lengths.
fn remove_entries(dir: &OwnedFd) -> io::Result<u64> {
    let mut bytes = 0;
    for name in entry_names(dir)? {
        let stat = rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            let Some(child) = open_real_dir(dir, &name)? else {
                return Err(io::Error::other(format!(
                    "{name:?} is not a directory any more"
                )));
            };
            bytes += remove_dir(dir, &name, &child)?;
        } else {
            rustix::fs::unlinkat(dir, &name, AtFlags::empty())?;
            bytes += stat_int::<_, u64>(stat.st_size);
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::TempDirBuilder;
    use std::fs;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::PathBuf;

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

    fn day_ago() -> SystemTime {
        SystemTime::now() - DAY
    }

    #[test]
    fn removes_old_caches_and_keeps_recent_ones() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let old = cache(&inc, "irys_types-1abc", 3 * DAY);
        let recent = cache(&inc, "irys_types-2def", Duration::from_secs(60));

        let report = prune_incremental(tmp.path(), day_ago()).unwrap();

        assert_eq!(report.removed_dirs, 1);
        assert_eq!(report.removed_bytes, 1000);
        assert!(!old.exists());
        assert!(recent.exists());
        assert!(!inc.join("irys_types-1abc.xtask-prune").exists());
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

        let report = prune_incremental(tmp.path(), day_ago()).unwrap();

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.exists());
    }

    // rustc and this pass lock with `flock` on Linux. Elsewhere they use `fcntl` locks, which do
    // not conflict inside one process, so this test cannot hold one against the pass.
    #[cfg(target_os = "linux")]
    #[rstest::rstest]
    #[case::a_compiler_that_writes_the_session(false)]
    #[case::a_compiler_that_copies_from_the_session(true)]
    fn keeps_an_old_cache_while_a_session_lock_is_held(#[case] shared: bool) {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        let lock = dir.join("s-hond61b5m7-1ou68uz.lock");
        fs::write(&lock, b"").unwrap();
        age(&lock, 3 * DAY);
        age(&dir, 3 * DAY);
        let held = fs::File::open(&lock).unwrap();
        if shared {
            held.lock_shared().unwrap();
        } else {
            held.lock().unwrap();
        }

        let report = prune_incremental(tmp.path(), day_ago()).unwrap();

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.join("s-session/query-cache.bin").exists());

        drop(held);
        let report = prune_incremental(tmp.path(), day_ago()).unwrap();

        assert_eq!(report.removed_dirs, 1);
        assert!(!dir.exists());
    }

    #[test]
    fn removes_a_renamed_cache_at_any_age() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let leftover = cache(&inc, "irys_types-1abc.xtask-prune", Duration::from_secs(60));

        let report = prune_incremental(tmp.path(), day_ago()).unwrap();

        assert_eq!(report.removed_dirs, 1);
        assert!(!leftover.exists());
    }

    #[test]
    fn a_delete_that_fails_leaves_a_renamed_cache_for_the_next_pass() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        let read_only = fs::Permissions::from_mode(0o555);
        fs::set_permissions(dir.join("s-session"), read_only).unwrap();
        if fs::write(dir.join("s-session/probe"), b"").is_ok() {
            // This user (root) can write to a read-only directory, so the delete cannot fail.
            return;
        }

        prune_incremental(tmp.path(), day_ago()).unwrap_err();

        // rustc does not read the renamed directory, so it cannot use a cache with missing files.
        let renamed = inc.join("irys_types-1abc.xtask-prune");
        assert!(!dir.exists());
        assert!(renamed.join("s-session/query-cache.bin").exists());

        let writable = fs::Permissions::from_mode(0o755);
        fs::set_permissions(renamed.join("s-session"), writable).unwrap();
        let report = prune_incremental(tmp.path(), day_ago()).unwrap();

        assert_eq!(report.removed_dirs, 1);
        assert!(!renamed.exists());
    }

    #[test]
    fn a_profile_swapped_for_a_symlink_after_the_scan_does_not_move_the_delete() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let target = tmp.path().join("target");
        cache(
            &target.join("debug/incremental"),
            "irys_types-1abc",
            3 * DAY,
        );
        let outside = cache(
            &elsewhere.path().join("incremental"),
            "irys_types-1abc",
            3 * DAY,
        );
        let scanned = incremental_dirs(&open_real_dir(CWD, &target).unwrap().unwrap()).unwrap();
        fs::rename(target.join("debug"), target.join("moved")).unwrap();
        symlink(elsewhere.path(), target.join("debug")).unwrap();

        let removed = prune_entry(&scanned[0], c"irys_types-1abc", day_ago()).unwrap();

        assert_eq!(removed, Some(1000));
        assert!(outside.join("s-session/query-cache.bin").exists());
        assert!(!target.join("moved/incremental/irys_types-1abc").exists());
    }

    #[test]
    fn unlinks_a_symlink_inside_a_cache() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let outside = cache(elsewhere.path(), "outside-5mno", 3 * DAY);
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        symlink(&outside, dir.join("s-session/link")).unwrap();
        age(&dir.join("s-session"), 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago()).unwrap();

        assert_eq!(report.removed_dirs, 1);
        assert!(!dir.exists());
        assert!(outside.join("s-session/query-cache.bin").exists());
    }

    /// The names and the lock protocol belong to rustc. This test fails when a toolchain changes
    /// the layout that the pass reads.
    #[test]
    fn a_cache_that_rustc_wrote_has_the_layout_the_pass_reads() {
        let tmp = TempDirBuilder::new().build();
        let source = tmp.path().join("probe.rs");
        fs::write(&source, "pub fn probe() {}\n").unwrap();
        let inc = tmp.path().join("target/debug/incremental");
        let compiled = std::process::Command::new("rustc")
            .args(["--crate-type=lib", "--crate-name=probe", "--emit=metadata"])
            .arg("-C")
            .arg(format!("incremental={}", inc.display()))
            .arg("--out-dir")
            .arg(tmp.path().join("out"))
            .arg(&source)
            .status()
            .unwrap();
        assert!(compiled.success());

        let caches: Vec<PathBuf> = fs::read_dir(&inc)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let [cache] = caches.as_slice() else {
            panic!("expected one cache dir, got {caches:?}");
        };
        let name = cache.file_name().unwrap().to_str().unwrap();
        assert!(name.starts_with("probe-") && !name.contains('.'), "{name}");
        let mut locks = 0;
        for entry in fs::read_dir(cache).unwrap() {
            let entry = entry.unwrap();
            let name = CString::new(entry.file_name().into_encoded_bytes()).unwrap();
            if is_session_lock(&name) {
                locks += 1;
            } else {
                assert!(entry.file_type().unwrap().is_dir(), "{name:?}");
                assert!(name.to_bytes().starts_with(b"s-"), "{name:?}");
            }
            age(&entry.path(), 3 * DAY);
        }
        assert_eq!(locks, 1);
        age(cache, 3 * DAY);

        let report = prune_incremental(&tmp.path().join("target"), day_ago()).unwrap();

        assert_eq!(report.removed_dirs, 1);
        assert!(!cache.exists());
    }

    #[test]
    fn covers_target_triple_profiles() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp
            .path()
            .join("wasm32-unknown-unknown/release/incremental");
        let old = cache(&inc, "bundles-4jkl", 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago()).unwrap();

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
        symlink(elsewhere.path(), target.join("debug/incremental")).unwrap();
        fs::create_dir_all(target.join("release/incremental")).unwrap();
        symlink(&outside, target.join("release/incremental/linked-6pqr")).unwrap();

        let report = prune_incremental(&target, day_ago()).unwrap();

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
        symlink(
            elsewhere.path(),
            target.join("x86_64-unknown-linux-gnu/debug"),
        )
        .unwrap();

        let report = prune_incremental(&target, day_ago()).unwrap();

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(outside.exists());
    }

    #[test]
    fn follows_a_symlinked_target_dir_root() {
        let tmp = TempDirBuilder::new().build();
        let real = tmp.path().join("real-target");
        let old = cache(&real.join("debug/incremental"), "irys_vdf-8vwx", 3 * DAY);
        let link = tmp.path().join("target");
        symlink(&real, &link).unwrap();

        let report = prune_incremental(&link, day_ago()).unwrap();

        assert_eq!(report.removed_dirs, 1);
        assert!(!old.exists());
    }

    #[test]
    fn missing_target_dir_is_a_no_op() {
        let tmp = TempDirBuilder::new().build();
        let report = prune_incremental(&tmp.path().join("absent"), day_ago()).unwrap();
        assert_eq!(report, IncrementalPruneReport::default());
    }
}
