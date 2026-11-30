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
//! # Caches of units in use
//!
//! A unit in use that stays up to date has an old cache, and its next edit needs that cache. So
//! an old cache is kept when a unit in use wrote it. The cache name has rustc's hash of
//! `-C metadata`, which is not the hash in cargo's file names, so the name does not show the
//! unit. The times do: cargo writes `invoked.timestamp` in the unit's `.fingerprint` directory
//! before it starts rustc, and the fingerprint JSON after rustc ends, and rustc writes the cache
//! between the two. A cache is kept when a unit in use of the same crate has that time span around
//! the last write of the cache. Two units of one crate that compiled at the same time keep the
//! caches of each other; that only keeps more. The units in use are those of the unit prune
//! ([`crate::prune::units_in_use`]). With no live usage record, only the age counts.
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

use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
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
    /// The sum of the lengths of the removed files. A file with a hard link outside the removed
    /// cache is not counted, and one with more links inside it is counted once. A file that shares
    /// blocks with another file (a reflink) is counted in full.
    pub removed_bytes: u64,
    /// The directories that the pass could not read and the caches that it could not delete, each
    /// with the error. The pass continued with the next one.
    pub failures: Vec<String>,
}

/// Remove every `incremental/<crate>-<hash>/` directory of the cargo profiles of `target_dir`
/// (both `<profile>/incremental` and `<triple>/<profile>/incremental`) last written before
/// `unused_before`, unless a unit in use wrote it or a compiler holds one of its session locks.
/// A cargo target directory inside `target_dir` is not scanned.
///
/// `target_dir` itself may be a symlink. Below it, no symlink is followed: not at the triple, the
/// profile, the `incremental` directory or a cache directory, and not inside a cache.
///
/// An error at one directory or cache goes into the report, and the pass continues with the next
/// one. When the units in use cannot be read, the pass deletes nothing.
pub fn prune_incremental(target_dir: &Path, unused_before: SystemTime) -> IncrementalPruneReport {
    let mut report = IncrementalPruneReport::default();
    if let Err(e) = prune_target(target_dir, unused_before, &mut report) {
        report.failures.push(failure(target_dir, &e));
    }
    report
}

fn failure(path: &Path, error: &io::Error) -> String {
    format!("{}: {error}", path.display())
}

fn prune_target(
    target_dir: &Path,
    unused_before: SystemTime,
    report: &mut IncrementalPruneReport,
) -> io::Result<()> {
    let target_dir = match target_dir.canonicalize() {
        Ok(dir) => dir,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let Some(target) = open_real_dir(CWD, &target_dir)? else {
        return Ok(());
    };
    let in_use = crate::prune::units_in_use(&target_dir, unused_before)?;
    for (profile, incremental) in incremental_dirs(&target, &target_dir, &mut report.failures)? {
        let compiles = in_use
            .get(&profile)
            .map(|units| compiles_in_use(&profile, units))
            .unwrap_or_default();
        let incremental_path = profile.join("incremental");
        let mut names = match entry_names(&incremental) {
            Ok(names) => names,
            Err(e) => {
                report.failures.push(failure(&incremental_path, &e));
                continue;
            }
        };
        // Leftovers first: a cache cannot take the name of a leftover that still exists.
        names.sort_by_key(|name| !is_tombstone(name));
        for name in names {
            match prune_entry(&incremental, &name, unused_before, &compiles) {
                Ok(Some(bytes)) => {
                    report.removed_dirs += 1;
                    report.removed_bytes += bytes;
                }
                Ok(None) => {}
                Err(e) => {
                    let cache = incremental_path.join(OsStr::from_bytes(name.to_bytes()));
                    report.failures.push(failure(&cache, &e));
                }
            }
        }
    }
    Ok(())
}

/// Remove the cache `name` in `incremental` when it is unused. Returns the bytes removed, or
/// `None` when the entry was kept.
fn prune_entry(
    incremental: &OwnedFd,
    name: &CStr,
    unused_before: SystemTime,
    compiles: &[Compile],
) -> io::Result<Option<u64>> {
    let Some(cache) = open_real_dir(incremental, name)? else {
        return Ok(None);
    };
    if is_tombstone(name) {
        tracing::debug!(cache = ?name, "removing the rest of a cache that a prune renamed");
        return remove_dir(incremental, name, &cache).map(Some);
    }
    let mut locks = SessionLocks::new();
    if !is_unused(&cache, name, unused_before, compiles, &mut locks)? {
        return Ok(None);
    }
    let mut tombstone = name.to_bytes().to_vec();
    tombstone.extend_from_slice(TOMBSTONE_SUFFIX.as_bytes());
    let tombstone = CString::new(tombstone).map_err(io::Error::other)?;
    rustix::fs::renameat(incremental, name, incremental, &tombstone)?;
    // A compiler that started between the checks and the rename has its session in the renamed
    // directory, and its lock is not in `locks`. No compiler can start there after the rename.
    if !is_unused(&cache, name, unused_before, compiles, &mut locks)? {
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

/// `true` when rustc last wrote `cache` before `unused_before`, no unit in use wrote it and no
/// compiler holds a session lock in it. Then `locks` holds every session lock of the cache.
fn is_unused(
    cache: &OwnedFd,
    name: &CStr,
    unused_before: SystemTime,
    compiles: &[Compile],
    locks: &mut SessionLocks,
) -> io::Result<bool> {
    // The locks go last: a lock that this pass takes makes a compiler ignore that session, and
    // a cache in use must not lose a session that way.
    let written = last_written(cache)?;
    if written >= unused_before {
        tracing::debug!(cache = ?name, "keeping incremental cache: written recently");
        return Ok(false);
    }
    let crate_name = name.to_str().ok().and_then(|name| name.rsplit_once('-'));
    if let Some((crate_name, _)) = crate_name
        && compiles.iter().any(|c| c.wrote(crate_name, written))
    {
        tracing::debug!(cache = ?name, "keeping incremental cache: a unit in use wrote it");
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

/// The last compile of one unit in use.
struct Compile {
    /// The fingerprint file stems of the unit (`lib-irys_types`, `bin-irys`), with `_` for `-`.
    /// A stem ends with the crate name.
    targets: Vec<String>,
    /// When cargo started rustc.
    started: SystemTime,
    /// When cargo recorded the end of the compile. `None` when the compile failed or still runs.
    ended: Option<SystemTime>,
}

impl Compile {
    /// `true` when this compile can have written, at `written`, the cache of `crate_name`.
    fn wrote(&self, crate_name: &str, written: SystemTime) -> bool {
        self.started <= written
            && self.ended.is_none_or(|ended| written <= ended)
            && self.targets.iter().any(|target| {
                target
                    .strip_suffix(crate_name)
                    .is_some_and(|kind| kind.is_empty() || kind.ends_with('_'))
            })
    }
}

/// The last compile of each unit of `profile` whose hash is in `units`, from its `.fingerprint`
/// directory. These files only decide that a cache is kept, so they are read by path. A unit
/// whose files cannot be read keeps nothing.
fn compiles_in_use(profile: &Path, units: &HashSet<String>) -> Vec<Compile> {
    let modified = |path: &Path| fs::metadata(path).and_then(|meta| meta.modified()).ok();
    let mut compiles = Vec::new();
    for unit in fs::read_dir(profile.join(".fingerprint"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let in_use = unit
            .file_name()
            .to_str()
            .and_then(|name| name.rsplit_once('-'))
            .is_some_and(|(_, hash)| units.contains(hash));
        let Some(started) = modified(&unit.path().join("invoked.timestamp")).filter(|_| in_use)
        else {
            continue;
        };
        let mut targets = Vec::new();
        let mut ended = None;
        for file in fs::read_dir(unit.path()).into_iter().flatten().flatten() {
            if let Some(target) = file
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
            {
                targets.push(target.replace('-', "_"));
                ended = ended.max(modified(&file.path()));
            }
        }
        compiles.push(Compile {
            targets,
            started,
            ended: ended.filter(|ended| *ended >= started),
        });
    }
    compiles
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

/// The `incremental` directory of each cargo profile directory of `target` (`<profile>` and
/// `<triple>/<profile>`), with the path of the profile directory. `target_dir` is the path of
/// `target`.
///
/// A profile directory has a `.fingerprint` entry. Other directories named `incremental` are not
/// caches, for example the rustdoc output of a module with that name. A cargo target directory
/// inside `target` (`target/rust-analyzer`) is left alone: its builds are not xtask runs, so no
/// usage record shows which of its units are in use.
///
/// An entry of `target` that cannot be read goes into `failures`, and the scan continues.
fn incremental_dirs(
    target: &OwnedFd,
    target_dir: &Path,
    failures: &mut Vec<String>,
) -> io::Result<Vec<(PathBuf, OwnedFd)>> {
    let mut found = Vec::new();
    for name in entry_names(target)? {
        let path = target_dir.join(OsStr::from_bytes(name.to_bytes()));
        if let Err(e) = profile_incremental_dirs(target, &name, &path, &mut found) {
            failures.push(failure(&path, &e));
        }
    }
    Ok(found)
}

/// Add to `found` the `incremental` directory of the entry `name` of the target directory when it
/// is a profile, or of each profile in it when it is a target triple. `path` is the path of the
/// entry.
fn profile_incremental_dirs(
    target: &OwnedFd,
    name: &CStr,
    path: &Path,
    found: &mut Vec<(PathBuf, OwnedFd)>,
) -> io::Result<()> {
    let has = |dir: &OwnedFd, name: &CStr| {
        rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).is_ok()
    };
    let mut add = |profile: &OwnedFd, path: PathBuf| -> io::Result<()> {
        if let Some(incremental) = open_real_dir(profile, c"incremental")? {
            found.push((path, incremental));
        }
        Ok(())
    };
    let Some(level1) = open_real_dir(target, name)? else {
        return Ok(());
    };
    if has(&level1, c"CACHEDIR.TAG") {
        tracing::debug!(dir = %path.display(), "not scanned: another cargo target dir");
        return Ok(());
    }
    if has(&level1, c".fingerprint") {
        return add(&level1, path.to_path_buf());
    }
    // `<triple>/<profile>` for `--target` builds.
    for name in entry_names(&level1)? {
        if let Some(level2) = open_real_dir(&level1, &name)?
            && has(&level2, c".fingerprint")
        {
            add(&level2, path.join(OsStr::from_bytes(name.to_bytes())))?;
        }
    }
    Ok(())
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

/// Delete everything in `dir`. A symlink is unlinked, not followed. Returns the sum of the lengths
/// of the files whose last hard link this removed.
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
            // The bytes of a file with another hard link stay in use. When all its links are in
            // the cache, the last one to go has a link count of 1.
            if stat_int::<_, u64>(stat.st_nlink) == 1 {
                bytes += stat_int::<_, u64>(stat.st_size);
            }
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::TempDirBuilder;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    const DAY: Duration = Duration::from_secs(86_400);
    /// The last compile of the unit in use started `STARTED` ago and ended `ENDED` ago. `DURING`
    /// is between the two.
    const STARTED: Duration = Duration::from_secs(3 * 86_400 + 120);
    const DURING: Duration = Duration::from_secs(3 * 86_400 + 60);
    const ENDED: Duration = Duration::from_secs(3 * 86_400);

    fn age(path: &Path, by: Duration) {
        let then = SystemTime::now() - by;
        // Opened read-only so a directory can be aged too.
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(then).set_accessed(then))
            .unwrap();
    }

    /// `incremental/<name>/s-session/query-cache.bin`, with the session, the cache dir and its
    /// file all last written `by` ago. A directory named `incremental` gets the `.fingerprint`
    /// directory that a cargo profile has next to it.
    fn cache(incremental: &Path, name: &str, by: Duration) -> PathBuf {
        if incremental.ends_with("incremental") {
            fs::create_dir_all(incremental.with_file_name(".fingerprint")).unwrap();
        }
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

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.removed_dirs, 1);
        assert_eq!(report.removed_bytes, 1000);
        assert!(!old.exists());
        assert!(recent.exists());
        assert!(!inc.join("irys_types-1abc.xtask-prune").exists());
    }

    #[test]
    fn counts_a_hard_linked_file_once_and_only_when_its_last_link_goes() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        // rustc hard-links the files of the old session into the new one.
        fs::create_dir(dir.join("s-next")).unwrap();
        fs::hard_link(
            dir.join("s-session/query-cache.bin"),
            dir.join("s-next/query-cache.bin"),
        )
        .unwrap();
        // This file keeps a link outside the cache, so its bytes stay in use.
        fs::write(dir.join("s-next/shared.o"), vec![0_u8; 500]).unwrap();
        fs::hard_link(dir.join("s-next/shared.o"), tmp.path().join("shared.o")).unwrap();
        age(&dir.join("s-session"), 3 * DAY);
        age(&dir.join("s-next"), 3 * DAY);
        age(&dir, 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.removed_dirs, 1);
        assert_eq!(report.removed_bytes, 1000);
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

        let report = prune_incremental(tmp.path(), day_ago());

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

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.join("s-session/query-cache.bin").exists());

        drop(held);
        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.removed_dirs, 1);
        assert!(!dir.exists());
    }

    #[test]
    fn removes_a_renamed_cache_at_any_age() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let leftover = cache(&inc, "irys_types-1abc.xtask-prune", Duration::from_secs(60));

        let report = prune_incremental(tmp.path(), day_ago());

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

        let other = cache(&inc, "irys_actors-3ghi", 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago());

        // The pass names the cache that it could not delete, and still removes the other one.
        let renamed = inc.join("irys_types-1abc.xtask-prune");
        let [failure] = report.failures.as_slice() else {
            panic!("expected one failure, got {:?}", report.failures);
        };
        let named = inc.canonicalize().unwrap().join("irys_types-1abc: ");
        assert!(failure.starts_with(named.to_str().unwrap()), "{failure}");
        assert_eq!(report.removed_dirs, 1);
        assert!(!other.exists());
        // rustc does not read the renamed directory, so it cannot use a cache with missing files.
        assert!(!dir.exists());
        assert!(renamed.join("s-session/query-cache.bin").exists());

        let writable = fs::Permissions::from_mode(0o755);
        fs::set_permissions(renamed.join("s-session"), writable).unwrap();
        let report = prune_incremental(tmp.path(), day_ago());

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
        let opened = open_real_dir(CWD, &target).unwrap().unwrap();
        let scanned = incremental_dirs(&opened, &target, &mut Vec::new()).unwrap();
        fs::rename(target.join("debug"), target.join("moved")).unwrap();
        symlink(elsewhere.path(), target.join("debug")).unwrap();

        let removed = prune_entry(&scanned[0].1, c"irys_types-1abc", day_ago(), &[]).unwrap();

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

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.removed_dirs, 1);
        assert!(!dir.exists());
        assert!(outside.join("s-session/query-cache.bin").exists());
    }

    const UNIT_HASH: &str = "0123456789abcdef";

    /// A unit of package `irys-types` in `profile` with the fingerprint file `<target>.json`:
    /// cargo started rustc `started` ago and the compile ended `finished` ago. Returns the
    /// unit's file in `deps/`.
    fn unit(profile: &Path, target: &str, started: Duration, finished: Duration) -> PathBuf {
        let fingerprint = profile.join(format!(".fingerprint/irys-types-{UNIT_HASH}"));
        fs::create_dir_all(&fingerprint).unwrap();
        for (file, by) in [
            ("invoked.timestamp".to_owned(), started),
            (format!("{target}.json"), finished),
        ] {
            fs::write(fingerprint.join(&file), b"{}").unwrap();
            age(&fingerprint.join(&file), by);
        }
        fs::create_dir_all(profile.join("deps")).unwrap();
        let artifact = profile.join(format!("deps/libirys_types-{UNIT_HASH}.rmeta"));
        fs::write(&artifact, b"").unwrap();
        artifact
    }

    #[rstest::rstest]
    #[case::library("lib-irys_types", "irys_types-1abc")]
    #[case::binary("bin-irys-node", "irys_node-1abc")]
    #[case::build_script("build-script-build-script-build", "build_script_build-1abc")]
    fn keeps_an_old_cache_of_a_unit_that_a_live_usage_record_names(
        #[case] target: &str,
        #[case] cache_name: &str,
    ) {
        let tmp = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        // The unit is up to date, so cargo has not started rustc for three days.
        let artifact = unit(&profile, target, STARTED, ENDED);
        let dir = cache(&profile.join("incremental"), cache_name, DURING);
        crate::prune::record_usage(tmp.path(), "check", &[artifact]).unwrap();

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.exists());
    }

    #[test]
    fn removes_an_old_cache_that_no_unit_in_use_wrote() {
        let tmp = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        let artifact = unit(&profile, "lib-irys_types", STARTED, ENDED);
        let inc = profile.join("incremental");
        // The same crate, but not written while the unit in use was compiled: units with another
        // hash wrote these.
        let before = cache(&inc, "irys_types-1abc", 5 * DAY);
        let after = cache(&inc, "irys_types-2def", 2 * DAY);
        let other_crate = cache(&inc, "irys_actors-3ghi", DURING);
        crate::prune::record_usage(tmp.path(), "check", &[artifact]).unwrap();

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.removed_dirs, 3);
        assert!(!before.exists() && !after.exists() && !other_crate.exists());
    }

    #[test]
    fn removes_an_old_cache_when_no_usage_record_is_live() {
        let tmp = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        unit(&profile, "lib-irys_types", STARTED, ENDED);
        let dir = cache(&profile.join("incremental"), "irys_types-1abc", DURING);

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.removed_dirs, 1);
        assert!(!dir.exists());
    }

    #[test]
    fn keeps_an_old_cache_written_after_a_compile_that_did_not_end() {
        let tmp = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        // The last compile failed: cargo started rustc after it last wrote the fingerprint.
        let artifact = unit(&profile, "lib-irys_types", 3 * DAY, 5 * DAY);
        let dir = cache(&profile.join("incremental"), "irys_types-1abc", 2 * DAY);
        crate::prune::record_usage(tmp.path(), "check", &[artifact]).unwrap();

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.exists());
    }

    /// The names and the lock protocol belong to rustc. This test fails when a toolchain changes
    /// the layout that the pass reads.
    #[test]
    fn a_cache_that_rustc_wrote_has_the_layout_the_pass_reads() {
        let tmp = TempDirBuilder::new().build();
        let source = tmp.path().join("probe.rs");
        fs::write(&source, "pub fn probe() {}\n").unwrap();
        let inc = tmp.path().join("target/debug/incremental");
        fs::create_dir_all(inc.with_file_name(".fingerprint")).unwrap();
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

        let report = prune_incremental(&tmp.path().join("target"), day_ago());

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

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.removed_dirs, 1);
        assert!(!old.exists());
    }

    #[test]
    fn a_directory_that_cannot_be_read_does_not_stop_the_pass() {
        let tmp = TempDirBuilder::new().build();
        let old = cache(
            &tmp.path().join("debug/incremental"),
            "irys_types-1abc",
            3 * DAY,
        );
        let closed = tmp.path().join("closed");
        fs::create_dir(&closed).unwrap();
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&closed).is_ok() {
            // This user (root) can read a directory without permissions.
            return;
        }

        let report = prune_incremental(tmp.path(), day_ago());

        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
        let [failure] = report.failures.as_slice() else {
            panic!("expected one failure, got {:?}", report.failures);
        };
        let named = closed.canonicalize().unwrap();
        assert!(failure.starts_with(named.to_str().unwrap()), "{failure}");
        assert_eq!(report.removed_dirs, 1);
        assert!(!old.exists());
    }

    #[test]
    fn leaves_a_cargo_target_dir_inside_the_target_dir_alone() {
        let tmp = TempDirBuilder::new().build();
        // rust-analyzer builds into its own target dir here, and never takes the xtask run lock.
        let nested = tmp.path().join("rust-analyzer");
        let old = cache(
            &nested.join("debug/incremental"),
            "irys_types-1abc",
            3 * DAY,
        );
        fs::write(nested.join("CACHEDIR.TAG"), b"").unwrap();

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(old.exists());
    }

    #[rstest::rstest]
    // `target/doc/<crate>/incremental/` is the rustdoc output of a module named `incremental`.
    #[case::rustdoc_module("doc/xtask/incremental")]
    #[case::not_a_profile("tmp/incremental")]
    #[case::inside_a_profile("debug/build/incremental")]
    fn leaves_an_incremental_dir_that_is_not_in_a_profile_alone(#[case] incremental: &str) {
        let tmp = TempDirBuilder::new().build();
        fs::create_dir_all(tmp.path().join("debug/.fingerprint")).unwrap();
        let dir = tmp.path().join(incremental).join("index-1abc");
        fs::create_dir_all(&dir).unwrap();
        age(&dir, 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.exists());
    }

    #[test]
    fn does_not_follow_symlinks() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let outside = cache(elsewhere.path(), "outside-5mno", 3 * DAY);
        let target = tmp.path().join("target");
        fs::create_dir_all(target.join("debug/.fingerprint")).unwrap();
        // A symlinked `incremental` dir and a symlinked cache dir are both left alone.
        symlink(elsewhere.path(), target.join("debug/incremental")).unwrap();
        fs::create_dir_all(target.join("release/.fingerprint")).unwrap();
        fs::create_dir_all(target.join("release/incremental")).unwrap();
        symlink(&outside, target.join("release/incremental/linked-6pqr")).unwrap();

        let report = prune_incremental(&target, day_ago());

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

        let report = prune_incremental(&target, day_ago());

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

        let report = prune_incremental(&link, day_ago());

        assert_eq!(report.removed_dirs, 1);
        assert!(!old.exists());
    }

    #[test]
    fn missing_target_dir_is_a_no_op() {
        let tmp = TempDirBuilder::new().build();
        let report = prune_incremental(&tmp.path().join("absent"), day_ago());
        assert_eq!(report, IncrementalPruneReport::default());
    }
}
