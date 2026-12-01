//! Delete incremental-compilation caches that nothing has used recently.
//!
//! Cargo keeps one `incremental/<crate>-<hash>/` per unit, and rustc only cleans inside the
//! directory of a unit it is compiling. A directory whose unit changed hash, or whose unit the unit
//! prune removed, is never deleted, so these caches grow without bound (tens of GiB per worktree).
//!
//! rustc writes a new session directory into `<crate>-<hash>/` every time it compiles that unit,
//! so the newest mtime of the directory and its entries is when rustc last compiled it. A unit that
//! cargo finds up to date does not touch it. A deleted cache does not make a later build wrong:
//! that build compiles the crate one time without a cache. A build that runs during the pass is
//! protected by the session locks (see below), under the conditions that this text gives.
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
//! caches of each other; that only keeps more. A unit in use whose last compile has no recorded
//! end (it failed or still runs) keeps each cache of its crate: its cache can be from an earlier
//! compile. The units in use are those of the unit prune (`prune::units_in_use`). With no live
//! usage record, only the age counts. When the units in use of a profile are not known (a
//! fingerprint cannot be read, or `.fingerprint` does not resolve inside the target directory),
//! the pass deletes nothing in that profile.
//!
//! # Compilers that run during the prune
//!
//! The pass holds Cargo's profile lock and skips a profile while cargo builds in it. A direct
//! rustc invocation can still use a cache. The pass follows rustc's garbage collection
//! (`rustc_incremental::persist::fs`). rustc holds an exclusive lock on `s-<session>.lock` while
//! it writes the session directory `s-<session>-working`, and a shared lock while it copies from a
//! finished session `s-<session>-<hash>`.
//!
//! For an old cache, the pass reads the entries one time. The age and the sessions come from that
//! list. The pass then takes the lock of each session that has a session directory in the list,
//! exclusive and without waiting. It does not touch a lock file that has no session directory: a
//! compiler makes its lock file first and locks it after that.
//!
//! The pass deletes nothing in a cache when a compiler holds one of these locks, or when the
//! entries are not the same after the locks are taken. If not, it deletes each session while it
//! holds the lock of that session: the session directory first, then the lock file, which is the
//! order of rustc. A compiler that starts in that time cannot copy from a locked session. It
//! makes its own session, and the pass does not touch that one.
//!
//! A finished session is renamed to `s-<session>-working` before its files are deleted. rustc
//! never copies from a `-working` directory, and its garbage collection removes one whose lock is
//! free. So a delete that stops halfway cannot leave a session with missing files in use. The
//! rest of that session makes the cache look new, so it stays for one more window unless a
//! compiler removes it first. A lock file stays when its session directory stays.
//!
//! The `<crate>-<hash>` directory itself is never renamed or removed, also when it is empty. A
//! compiler that starts has that directory before it has a lock, so no check can show that the
//! directory is free.
//!
//! # Symlinks
//!
//! Each directory below the target directory is opened without following a symlink, and each
//! lock, rename and delete is relative to an open directory. A directory that is swapped for a
//! symlink during the pass cannot move a delete to another tree. The usage records and the
//! fingerprints are read by path. They only decide that a cache is kept.
//!
//! This holds below the target directory. The target directory itself is opened by its resolved
//! path, so the directories above it must not change during the pass. A directory that is moved
//! to another place after the pass opened it is still deleted through the open directory.
//!
//! # Mount points
//!
//! The pass does not go into a directory on another device than the target directory, at any
//! level, so it does not delete in a filesystem that is mounted below the target directory. A
//! bind mount of a directory of the same filesystem has the same device and is not detected.

use std::collections::{BTreeMap, HashSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rustix::fd::OwnedFd;
use rustix::fs::{AtFlags, CWD, FlockOperation, Mode, OFlags, Stat};
use rustix::io::Errno;

use crate::prune::UnitsInUse;
#[cfg(test)]
use crate::target_fs::remove_entries;
use crate::target_fs::{
    device_of, entry_names, failure, open_dir_nofollow, open_real_dir, remove_dir, stat_int,
    try_lock_profile,
};

/// What one incremental prune pass removed.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct IncrementalPruneReport {
    /// The caches that lost their sessions. The empty `<crate>-<hash>` directory stays.
    pub pruned_caches: usize,
    /// The sum of the lengths of the removed files. A file with a hard link outside the removed
    /// cache is not counted, and one with more links inside it is counted once. A file that shares
    /// blocks with another file (a reflink) is counted in full. The number is an estimate when
    /// another process changes the files during the pass: the link count and the length are read
    /// just before the file is removed.
    pub removed_bytes: u64,
    /// The directories that the pass could not read and the caches that it could not delete, each
    /// with the error. The pass continued with the next one.
    pub failures: Vec<String>,
}

/// Remove the sessions of every `incremental/<crate>-<hash>/` cache of the cargo profiles of
/// `target_dir` (both `<profile>/incremental` and `<triple>/<profile>/incremental`) that was last
/// written before `unused_before`, unless a unit in use wrote it or a compiler holds one of its
/// session locks.
/// The same goes for a cargo target directory that is directly inside `target_dir`, such as
/// `target/rust-analyzer`. No usage record names its units, so there only the age counts.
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
    let Some(target) = open_dir_nofollow(CWD, &target_dir)? else {
        return Ok(());
    };
    let device = device_of(&target)?;
    for (profile, incremental, profile_dir) in
        incremental_dirs(&target, &target_dir, device, &mut report.failures)?
    {
        let _lock = match try_lock_profile(&profile_dir) {
            Ok(Some(lock)) => lock,
            Ok(None) => continue,
            Err(e) => {
                report
                    .failures
                    .push(failure(&profile.join(".cargo-lock"), &e));
                continue;
            }
        };
        let in_use = crate::prune::units_in_use(&target_dir, &profile, unused_before)?;
        let compiles = match &in_use {
            // No live usage record names this profile.
            None => Ok(Vec::new()),
            Some(UnitsInUse::Known(units)) => compiles_in_use(&profile, units),
            Some(UnitsInUse::Unknown) => Err(io::Error::other("the units in use are not known")),
        };
        let compiles = match compiles {
            Ok(compiles) => compiles,
            // Without them the pass cannot know which caches to keep.
            Err(e) => {
                let fingerprints = profile.join(".fingerprint");
                report.failures.push(failure(&fingerprints, &e));
                continue;
            }
        };
        let incremental_path = profile.join("incremental");
        let names = match entry_names(&incremental) {
            Ok(names) => names,
            Err(e) => {
                report.failures.push(failure(&incremental_path, &e));
                continue;
            }
        };
        for name in names {
            let cache = incremental_path.join(OsStr::from_bytes(name.to_bytes()));
            match prune_cache(
                &incremental,
                &name,
                unused_before,
                &compiles,
                device,
                &cache,
                &mut report.failures,
            ) {
                Ok((bytes, pruned)) => {
                    report.pruned_caches += usize::from(pruned);
                    report.removed_bytes += bytes;
                }
                Err(e) => {
                    report.failures.push(failure(&cache, &e));
                }
            }
        }
    }
    Ok(())
}

/// Remove the sessions of the cache `name` in `incremental` when the cache is unused. The cache
/// directory itself stays. Returns the bytes removed, and `true` when a session was removed.
fn prune_cache(
    incremental: &OwnedFd,
    name: &CStr,
    unused_before: SystemTime,
    compiles: &[Compile],
    device: u64,
    path: &Path,
    failures: &mut Vec<String>,
) -> io::Result<(u64, bool)> {
    const KEPT: (u64, bool) = (0, false);
    let Some(cache) = open_real_dir(incremental, name, device)? else {
        return Ok(KEPT);
    };
    // The age and the sessions come from one list of the entries. An entry that a compiler makes
    // after this is not in the list, so the pass does not lock or delete it.
    let entries = entry_names(&cache)?;
    if !is_unused(&cache, &entries, name, unused_before, compiles)? {
        return Ok(KEPT);
    }
    // The locks go after the age: a lock that this pass takes makes a compiler ignore that
    // session, and a cache in use must not lose a session that way.
    let Some(sessions) = lock_sessions(&cache, &entries)? else {
        tracing::debug!(cache = ?name, "keeping incremental cache: a compiler uses it");
        return Ok(KEPT);
    };
    if !is_unchanged(&cache, &entries, unused_before)? {
        tracing::debug!(cache = ?name, "keeping incremental cache: changed during the prune");
        return Ok(KEPT);
    }
    tracing::debug!(cache = ?name, "removing the sessions of an incremental cache");
    let mut bytes = 0;
    let mut pruned = false;
    for session in &sessions {
        match remove_session(&cache, session, device) {
            Ok(removed) => {
                bytes += removed;
                pruned = true;
            }
            Err(e) => failures.push(failure(&path.join(OsStr::from_bytes(&session.prefix)), &e)),
        }
    }
    Ok((bytes, pruned))
}

/// `true` when `cache` still has exactly the entries `entries`, all last written before
/// `unused_before`. A compiler that started after the entries were listed made a new entry.
fn is_unchanged(
    cache: &OwnedFd,
    entries: &[CString],
    unused_before: SystemTime,
) -> io::Result<bool> {
    Ok(entry_names(cache)? == entries && last_written(cache, entries)? < unused_before)
}

/// `true` when rustc last wrote `cache`, which has the entries `entries`, before `unused_before`
/// and no unit in use wrote it.
fn is_unused(
    cache: &OwnedFd,
    entries: &[CString],
    name: &CStr,
    unused_before: SystemTime,
    compiles: &[Compile],
) -> io::Result<bool> {
    let written = last_written(cache, entries)?;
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
    Ok(true)
}

/// The last compile of one unit in use.
struct Compile {
    /// The fingerprint file stems of the unit (`lib-irys_types`, `bin-irys`), with `_` for `-`.
    targets: Vec<String>,
    /// When cargo started rustc.
    started: SystemTime,
    /// When cargo recorded the end of the compile. `None` when the compile failed or still runs.
    ended: Option<SystemTime>,
}

impl Compile {
    /// `true` when this compile can have written, at `written`, the cache of `crate_name`. A
    /// compile with no recorded end gives no time span, and the cache of its unit can be from an
    /// earlier compile, so it keeps each cache of the crate. With no target name either, the crate
    /// is not known, so it keeps each cache.
    fn wrote(&self, crate_name: &str, written: SystemTime) -> bool {
        self.ended
            .is_none_or(|ended| self.started <= written && written <= ended)
            && (self.targets.is_empty()
                || self.targets.iter().any(|target| {
                    // Strip the full kind: a crate name can contain another crate's name.
                    const KINDS: &[&str] = &[
                        "test_integration_test_",
                        "test_example_",
                        "test_bench_",
                        "test_lib_",
                        "test_bin_",
                        "run_build_script_",
                        "build_script_",
                        "integration_test_",
                        "example_",
                        "bench_",
                        "lib_",
                        "bin_",
                    ];
                    KINDS
                        .iter()
                        .find_map(|kind| target.strip_prefix(kind))
                        // An unknown cargo name cannot rule out this cache.
                        .is_none_or(|name| name == crate_name)
                }))
    }
}

/// The last compile of each unit of `profile` whose hash is in `units`, from its `.fingerprint`
/// directory. These files only decide that a cache is kept, so they are read by path.
fn compiles_in_use(profile: &Path, units: &HashSet<String>) -> io::Result<Vec<Compile>> {
    let modified = |path: &Path| fs::metadata(path)?.modified();
    let mut compiles = Vec::new();
    for unit in fs::read_dir(profile.join(".fingerprint"))? {
        let unit = unit?;
        let in_use = unit
            .file_name()
            .to_str()
            .and_then(|name| name.rsplit_once('-'))
            .is_some_and(|(_, hash)| units.contains(hash));
        if !in_use {
            continue;
        }
        let started = match modified(&unit.path().join("invoked.timestamp")) {
            Ok(started) => started,
            // Cargo did not start rustc for this unit: it is the run of a build script.
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        let mut targets = Vec::new();
        let mut ended = None;
        for file in fs::read_dir(unit.path())? {
            let file = file?;
            if let Some(target) = file
                .file_name()
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
            {
                targets.push(target.replace('-', "_"));
                ended = ended.max(Some(modified(&file.path())?));
            }
        }
        compiles.push(Compile {
            targets,
            started,
            ended: ended.filter(|ended| *ended >= started),
        });
    }
    Ok(compiles)
}

/// The directories of one rustc session in a cache, and its lock. rustc names a session
/// directory `s-<timestamp>-<random>-working`, or `s-<timestamp>-<random>-<hash>` when it is
/// finished, and its lock file `s-<timestamp>-<random>.lock`.
struct Session {
    /// `s-<timestamp>-<random>`.
    prefix: Vec<u8>,
    dirs: Vec<CString>,
    /// The locked lock file. `None` when the session has no lock file: rustc makes the lock file
    /// first and removes it last, so no compiler uses that session.
    lock: Option<OwnedFd>,
}

impl Session {
    fn name(&self, suffix: &str) -> io::Result<CString> {
        CString::new([&self.prefix, suffix.as_bytes()].concat()).map_err(io::Error::other)
    }
}

const LOCK_SUFFIX: &str = ".lock";
const WORKING_SUFFIX: &str = "-working";

/// rustc names a session lock `s-<timestamp>-<random>.lock`.
fn is_session_lock(name: &CStr) -> bool {
    let name = name.to_bytes();
    name.starts_with(b"s-") && name.ends_with(LOCK_SUFFIX.as_bytes())
}

/// The `s-<timestamp>-<random>` of a session directory name. `None` for a name that rustc does
/// not give to a session directory: rustc writes each part after `s-` in base 36.
fn session_prefix(name: &[u8]) -> Option<&[u8]> {
    let parts: Vec<&[u8]> = name.strip_prefix(b"s-")?.split(|&b| b == b'-').collect();
    let base_36 = |part: &&[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_alphanumeric);
    (parts.len() == 3 && parts.iter().all(base_36))
        .then(|| &name[..2 + parts[0].len() + 1 + parts[1].len()])
}

/// Take the lock of each session of `cache` that has a session directory in `entries`. `None`
/// when a compiler holds one, or removed a lock file that is in `entries`: then a compiler uses
/// the cache.
///
/// A lock file without a session directory is not locked and not in the result. It can be the
/// lock file that a compiler made and has not locked yet, and a lock that this pass takes there
/// makes that compiler fail.
fn lock_sessions(cache: &OwnedFd, entries: &[CString]) -> io::Result<Option<Vec<Session>>> {
    let mut dirs_of: BTreeMap<Vec<u8>, Vec<CString>> = BTreeMap::new();
    let mut with_lock_file = HashSet::new();
    for name in entries {
        let bytes = name.to_bytes();
        if is_session_lock(name) {
            with_lock_file.insert(bytes[..bytes.len() - LOCK_SUFFIX.len()].to_vec());
        } else if let Some(prefix) = session_prefix(bytes) {
            dirs_of
                .entry(prefix.to_vec())
                .or_default()
                .push(name.clone());
        }
    }
    let mut sessions = Vec::new();
    for (prefix, dirs) in dirs_of {
        let mut session = Session {
            prefix,
            dirs,
            lock: None,
        };
        match try_lock_session(cache, &session.name(LOCK_SUFFIX)?)? {
            SessionLock::Locked(lock) => session.lock = Some(lock),
            SessionLock::Held => return Ok(None),
            SessionLock::Missing if with_lock_file.contains(&session.prefix) => return Ok(None),
            SessionLock::Missing => {}
        }
        sessions.push(session);
    }
    Ok(Some(sessions))
}

enum SessionLock {
    Locked(OwnedFd),
    /// A compiler holds the lock.
    Held,
    /// There is no lock file.
    Missing,
}

/// Take the exclusive lock on a session lock file without waiting.
///
/// rustc locks with `flock` on Linux and with `fcntl` on other Unix systems
/// (`rustc_data_structures::flock`). On Linux the two kinds do not see each other, so this uses
/// the kind that rustc uses.
fn try_lock_session(cache: &OwnedFd, name: &CStr) -> io::Result<SessionLock> {
    let flags = OFlags::RDWR | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let file = match rustix::fs::openat(cache, name, flags, Mode::empty()) {
        Ok(file) => file,
        Err(Errno::NOENT) => return Ok(SessionLock::Missing),
        Err(e) => return Err(e.into()),
    };
    #[cfg(target_os = "linux")]
    let locked = rustix::fs::flock(&file, FlockOperation::NonBlockingLockExclusive);
    #[cfg(not(target_os = "linux"))]
    let locked = rustix::fs::fcntl_lock(&file, FlockOperation::NonBlockingLockExclusive);
    match locked {
        Ok(()) => Ok(SessionLock::Locked(file)),
        Err(Errno::WOULDBLOCK | Errno::ACCESS) => Ok(SessionLock::Held),
        Err(e) => Err(e.into()),
    }
}

/// Delete the directories of `session` in `cache`, and then its lock file. The caller holds the
/// lock until this returns. Returns the bytes removed.
///
/// The lock file stays when a session directory stays: rustc deletes a session directory that
/// has no lock file. A session directory that cannot be opened (a mount point, or not a
/// directory) is an error.
fn remove_session(cache: &OwnedFd, session: &Session, device: u64) -> io::Result<u64> {
    let working = session.name(WORKING_SUFFIX)?;
    let mut bytes = 0;
    for dir in &session.dirs {
        let Some(opened) = open_real_dir(cache, dir, device)? else {
            if has(cache, dir) {
                return Err(io::Error::other(format!(
                    "{dir:?} is a mount point, or is not a directory; its lock file is kept"
                )));
            }
            continue;
        };
        // rustc never copies from a `-working` directory, so it cannot use this one when the
        // delete stops halfway.
        if *dir != working {
            rustix::fs::renameat(cache, dir, cache, &working)?;
        }
        bytes += remove_dir(cache, &working, &opened, device)?;
    }
    if session.lock.is_some() {
        rustix::fs::unlinkat(cache, session.name(LOCK_SUFFIX)?, AtFlags::empty())?;
    }
    Ok(bytes)
}

/// The `incremental` directory of each cargo profile directory of `target` (`<profile>` and
/// `<triple>/<profile>`), with the path of the profile directory. `target_dir` is the path of
/// `target`.
///
/// A profile directory has a `.fingerprint` entry. Other directories named `incremental` are not
/// caches, for example the rustdoc output of a module with that name.
///
/// A directory in `target` with `CACHEDIR.TAG` is another cargo target directory, for example
/// `target/rust-analyzer`. Its profiles are found in the same way. A target directory inside that
/// one is not scanned.
///
/// An entry of a target directory, or a profile of a target triple, that cannot be read goes into
/// `failures`, and the scan continues with the next one.
fn incremental_dirs(
    target: &OwnedFd,
    target_dir: &Path,
    device: u64,
    failures: &mut Vec<String>,
) -> io::Result<Vec<(PathBuf, OwnedFd, OwnedFd)>> {
    let mut found = Vec::new();
    target_incremental_dirs(target, target_dir, device, false, &mut found, failures)?;
    Ok(found)
}

/// Add to `found` the `incremental` directories of the target directory `target` at `target_dir`.
/// `inside_target` is `true` when `target` is a target directory inside the one that is pruned.
fn target_incremental_dirs(
    target: &OwnedFd,
    target_dir: &Path,
    device: u64,
    inside_target: bool,
    found: &mut Vec<(PathBuf, OwnedFd, OwnedFd)>,
    failures: &mut Vec<String>,
) -> io::Result<()> {
    for name in entry_names(target)? {
        let path = target_dir.join(OsStr::from_bytes(name.to_bytes()));
        let scanned =
            profile_incremental_dirs(target, &name, &path, device, inside_target, found, failures);
        if let Err(e) = scanned {
            failures.push(failure(&path, &e));
        }
    }
    Ok(())
}

/// Add to `found` the `incremental` directory of the entry `name` of the target directory when it
/// is a profile, or of each profile in it when it is a target triple or, without `inside_target`,
/// another target directory. `path` is the path of the entry.
fn profile_incremental_dirs(
    target: &OwnedFd,
    name: &CStr,
    path: &Path,
    device: u64,
    inside_target: bool,
    found: &mut Vec<(PathBuf, OwnedFd, OwnedFd)>,
    failures: &mut Vec<String>,
) -> io::Result<()> {
    let Some(level1) = open_real_dir(target, name, device)? else {
        return Ok(());
    };
    if has(&level1, c"CACHEDIR.TAG") {
        if inside_target {
            tracing::debug!(dir = %path.display(), "not scanned: a target dir two levels down");
            return Ok(());
        }
        return target_incremental_dirs(&level1, path, device, true, found, failures);
    }
    if has(&level1, c".fingerprint") {
        return add_profile(&level1, path, device, found);
    }
    // `<triple>/<profile>` for `--target` builds.
    for name in entry_names(&level1)? {
        let path = path.join(OsStr::from_bytes(name.to_bytes()));
        let added = open_real_dir(&level1, &name, device).and_then(|level2| match level2 {
            Some(level2) if has(&level2, c".fingerprint") => {
                add_profile(&level2, &path, device, found)
            }
            _ => Ok(()),
        });
        if let Err(e) = added {
            failures.push(failure(&path, &e));
        }
    }
    Ok(())
}

fn has(dir: &OwnedFd, name: &CStr) -> bool {
    rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).is_ok()
}

/// Add to `found` the `incremental` directory of the profile directory `profile` at `path`.
fn add_profile(
    profile: &OwnedFd,
    path: &Path,
    device: u64,
    found: &mut Vec<(PathBuf, OwnedFd, OwnedFd)>,
) -> io::Result<()> {
    if let Some(incremental) = open_real_dir(profile, c"incremental", device)? {
        found.push((path.to_path_buf(), incremental, rustix::io::dup(profile)?));
    }
    Ok(())
}

/// The newest mtime of `dir` and its direct entries `entries` (rustc's session dirs and lock
/// files).
fn last_written(dir: &OwnedFd, entries: &[CString]) -> io::Result<SystemTime> {
    let mut latest = modified(&rustix::fs::fstat(dir)?);
    for name in entries {
        match rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) {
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

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::TempDirBuilder;
    use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _, symlink};

    const DAY: Duration = Duration::from_secs(86_400);
    /// The last compile of the unit in use started `STARTED` ago and ended `ENDED` ago. `DURING`
    /// is between the two.
    const STARTED: Duration = Duration::from_secs(3 * 86_400 + 120);
    const DURING: Duration = Duration::from_secs(3 * 86_400 + 60);
    const ENDED: Duration = Duration::from_secs(3 * 86_400);

    /// The names that rustc gives to one finished session, to its lock file, and to the session
    /// while a compiler writes it.
    const SESSION: &str = "s-hond61b5m7-1ou68uz-ajen328gyqvjb4z2peu01exr6";
    const SESSION_LOCK: &str = "s-hond61b5m7-1ou68uz.lock";
    const SESSION_WORKING: &str = "s-hond61b5m7-1ou68uz-working";
    /// A second session without a lock file.
    const OTHER_SESSION: &str = "s-hond62nr19-01y6vbi-8c63iwk2ui4eebq61tv4p9tit";

    fn age(path: &Path, by: Duration) {
        let then = SystemTime::now() - by;
        // Opened read-only so a directory can be aged too.
        fs::File::open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(then).set_accessed(then))
            .unwrap();
    }

    /// `incremental/<name>/` with one finished session (`query-cache.bin`, 1000 bytes) and its
    /// lock file, all last written `by` ago. A directory named `incremental` gets the
    /// `.fingerprint` directory that a cargo profile has next to it.
    fn cache(incremental: &Path, name: &str, by: Duration) -> PathBuf {
        if incremental.ends_with("incremental") {
            fs::create_dir_all(incremental.with_file_name(".fingerprint")).unwrap();
        }
        let dir = incremental.join(name);
        let session = dir.join(SESSION);
        fs::create_dir_all(&session).unwrap();
        let file = session.join("query-cache.bin");
        fs::write(&file, vec![0_u8; 1000]).unwrap();
        fs::write(dir.join(SESSION_LOCK), b"").unwrap();
        for path in [&file, &session, &dir.join(SESSION_LOCK), &dir] {
            age(path, by);
        }
        dir
    }

    /// The pass leaves the `<crate>-<hash>` directory of a cache that it removed.
    fn is_empty(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap().next().is_none()
    }

    fn day_ago() -> SystemTime {
        SystemTime::now() - DAY
    }

    #[test]
    fn fingerprint_targets_match_the_whole_crate_name() {
        let written = SystemTime::now();
        for kind in [
            "lib",
            "bin",
            "test-lib",
            "test-bin",
            "test-integration-test",
            "test-bench",
            "test-example",
            "bench",
            "example",
            "build-script",
            "run-build-script",
        ] {
            let compile = Compile {
                targets: vec![format!("{kind}-irys_testing_utils").replace('-', "_")],
                started: written,
                ended: Some(written),
            };
            assert!(compile.wrote("irys_testing_utils", written), "{kind}");
            assert!(!compile.wrote("irys_utils", written), "{kind}");
            assert!(!compile.wrote("testing_utils", written), "{kind}");
            assert!(!compile.wrote("utils", written), "{kind}");
        }
        let unknown = Compile {
            targets: vec!["unknown_irys_testing_utils".into()],
            started: written,
            ended: Some(written),
        };
        assert!(unknown.wrote("irys_utils", written));
    }

    #[test]
    fn removes_old_caches_and_keeps_recent_ones() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let old = cache(&inc, "irys_types-1abc", 3 * DAY);
        let recent = cache(&inc, "irys_types-2def", Duration::from_secs(60));

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert_eq!(report.removed_bytes, 1000);
        assert!(is_empty(&old));
        assert!(recent.join(SESSION).join("query-cache.bin").exists());
        assert!(recent.join(SESSION_LOCK).exists());
    }

    #[rstest::rstest]
    #[case::busy(false)]
    #[case::unreadable(true)]
    fn a_cargo_lock_keeps_one_profile_and_allows_the_next(#[case] unreadable: bool) {
        let tmp = TempDirBuilder::new().build();
        let mut artifacts = Vec::new();
        let mut old_units = Vec::new();
        let mut caches = Vec::new();
        for name in ["debug", "release"] {
            let profile = tmp.path().join(name);
            artifacts.push(unit(&profile, "lib-irys_types", STARTED, ENDED));
            let old = profile.join("deps/libold-fedcba9876543210.rlib");
            fs::write(&old, b"old").unwrap();
            age(&old, 3 * DAY);
            old_units.push(old);
            caches.push(cache(&profile.join("incremental"), "old-1abc", 3 * DAY));
        }
        crate::prune::record_usage(tmp.path(), "check", &artifacts).unwrap();
        let lock_path = tmp.path().join("debug/.cargo-lock");
        let held = if unreadable {
            // A directory cannot be opened as a lock file, even by root.
            fs::create_dir(&lock_path).unwrap();
            None
        } else {
            let held = fs::File::create(&lock_path).unwrap();
            held.lock().unwrap();
            Some(held)
        };

        let units = crate::prune::prune_unused_units(tmp.path(), day_ago()).unwrap();
        let caches_report = prune_incremental(tmp.path(), day_ago());

        assert!(old_units[0].exists());
        assert!(!old_units[1].exists());
        assert!(caches[0].join(SESSION).exists());
        assert!(is_empty(&caches[1]));
        assert_eq!(units.removed_units, 1);
        assert_eq!(caches_report.pruned_caches, 1);
        assert_eq!(units.failures.len(), usize::from(unreadable));
        assert_eq!(caches_report.failures.len(), usize::from(unreadable));
        drop(held);
    }

    #[test]
    fn counts_a_hard_linked_file_once_and_only_when_its_last_link_goes() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        // rustc hard-links the files of the old session into the new one.
        let next = dir.join(OTHER_SESSION);
        fs::create_dir(&next).unwrap();
        fs::hard_link(
            dir.join(SESSION).join("query-cache.bin"),
            next.join("query-cache.bin"),
        )
        .unwrap();
        // This file keeps a link outside the cache, so its bytes stay in use.
        fs::write(next.join("shared.o"), vec![0_u8; 500]).unwrap();
        fs::hard_link(next.join("shared.o"), tmp.path().join("shared.o")).unwrap();
        age(&next, 3 * DAY);
        age(&dir, 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert_eq!(report.removed_bytes, 1000);
    }

    #[test]
    fn a_new_session_keeps_an_old_cache_dir() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_actors-3ghi", 3 * DAY);
        // rustc compiled the unit again: a fresh session dir, while the cache dir's own mtime
        // is aged back to before the cut-off.
        fs::create_dir(dir.join("s-hond62nr19-01y6vbi-working")).unwrap();
        age(&dir, 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.join(SESSION).join("query-cache.bin").exists());
    }

    // rustc and this pass lock with `flock` on Linux. Elsewhere they use `fcntl` locks, which do
    // not conflict inside one process, so this test cannot hold one against the pass.
    #[cfg(target_os = "linux")]
    #[rstest::rstest]
    #[case::a_compiler_that_writes_the_session(false)]
    #[case::a_compiler_that_copies_from_the_session(true)]
    fn deletes_nothing_in_an_old_cache_while_a_session_lock_is_held(#[case] shared: bool) {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        // A second session that no compiler uses.
        fs::create_dir(dir.join(OTHER_SESSION)).unwrap();
        age(&dir.join(OTHER_SESSION), 3 * DAY);
        age(&dir, 3 * DAY);
        let held = fs::File::open(dir.join(SESSION_LOCK)).unwrap();
        if shared {
            held.lock_shared().unwrap();
        } else {
            held.lock().unwrap();
        }

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.join(SESSION).join("query-cache.bin").exists());
        assert!(dir.join(OTHER_SESSION).exists());

        drop(held);
        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&dir));
    }

    #[test]
    fn removes_a_session_without_a_lock_file_and_leaves_a_lock_file_without_a_session() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        fs::remove_dir_all(dir.join(SESSION)).unwrap();
        fs::create_dir(dir.join(OTHER_SESSION)).unwrap();
        age(&dir.join(OTHER_SESSION), 3 * DAY);
        age(&dir, 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert!(!dir.join(OTHER_SESSION).exists());
        // A compiler makes its lock file before it locks it and before it makes the session.
        assert!(dir.join(SESSION_LOCK).exists());
    }

    #[test]
    fn does_not_lock_a_lock_file_without_a_session_directory() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        fs::write(dir.join("s-hond62nr19-01y6vbi.lock"), b"").unwrap();
        let cache = open_dir_nofollow(CWD, &dir).unwrap().unwrap();

        let sessions = lock_sessions(&cache, &entry_names(&cache).unwrap())
            .unwrap()
            .unwrap();

        let [session] = sessions.as_slice() else {
            panic!("expected one session, got {}", sessions.len());
        };
        assert_eq!(
            session.name(LOCK_SUFFIX).unwrap().to_str(),
            Ok(SESSION_LOCK)
        );
        assert!(session.lock.is_some());
    }

    #[test]
    fn sees_a_new_entry_that_does_not_change_the_newest_time() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        let cache = open_dir_nofollow(CWD, &dir).unwrap().unwrap();
        let entries = entry_names(&cache).unwrap();
        assert!(is_unchanged(&cache, &entries, day_ago()).unwrap());

        fs::write(dir.join("s-hond62nr19-01y6vbi.lock"), b"").unwrap();
        age(&dir.join("s-hond62nr19-01y6vbi.lock"), 3 * DAY);
        age(&dir, 3 * DAY);

        assert!(!is_unchanged(&cache, &entries, day_ago()).unwrap());
    }

    #[test]
    fn keeps_the_lock_file_of_a_session_directory_that_it_cannot_delete() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        let cache = open_dir_nofollow(CWD, &dir).unwrap().unwrap();
        let sessions = lock_sessions(&cache, &entry_names(&cache).unwrap())
            .unwrap()
            .unwrap();
        // With another device, the session directory looks like a mount point.
        let other_device = device_of(&cache).unwrap() + 1;

        remove_session(&cache, &sessions[0], other_device).unwrap_err();

        // rustc deletes a session directory that has no lock file, so the lock file must stay.
        assert!(dir.join(SESSION).join("query-cache.bin").exists());
        assert!(dir.join(SESSION_LOCK).exists());
    }

    #[test]
    fn leaves_an_entry_that_is_not_a_session_and_keeps_its_cache_dir() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        fs::write(dir.join("notes.txt"), b"keep").unwrap();
        fs::create_dir(dir.join("s-unknown")).unwrap();
        fs::create_dir(dir.join("s-not_a_timestamp-local-backup")).unwrap();
        for entry in [
            "notes.txt",
            "s-unknown",
            "s-not_a_timestamp-local-backup",
            ".",
        ] {
            age(&dir.join(entry), 3 * DAY);
        }

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert_eq!(report.removed_bytes, 1000);
        assert!(report.failures.is_empty());
        assert!(dir.join("notes.txt").exists());
        assert!(dir.join("s-unknown").exists());
        assert!(dir.join("s-not_a_timestamp-local-backup").exists());
        assert!(!dir.join(SESSION).exists());
        assert!(!dir.join(SESSION_LOCK).exists());
    }

    #[test]
    fn a_failed_session_keeps_other_sessions_removed_and_their_bytes() {
        for failed in [SESSION, OTHER_SESSION] {
            let tmp = TempDirBuilder::new().build();
            let inc = tmp.path().join("debug/incremental");
            let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
            fs::create_dir(dir.join(OTHER_SESSION)).unwrap();
            fs::write(dir.join(OTHER_SESSION).join("data"), vec![0; 1000]).unwrap();
            // A file with a session name cannot be opened as a session directory.
            fs::remove_dir_all(dir.join(failed)).unwrap();
            fs::write(dir.join(failed), b"keep").unwrap();
            for entry in fs::read_dir(&dir).unwrap() {
                age(&entry.unwrap().path(), 3 * DAY);
            }
            age(&dir, 3 * DAY);

            let report = prune_incremental(tmp.path(), day_ago());

            assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
            assert_eq!(report.pruned_caches, 1);
            assert_eq!(report.removed_bytes, 1000);
            assert!(dir.join(failed).exists());
            let removed = if failed == SESSION {
                OTHER_SESSION
            } else {
                SESSION
            };
            assert!(!dir.join(removed).exists());
        }
    }

    #[test]
    fn a_delete_that_fails_leaves_a_session_that_rustc_does_not_copy_from() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        let read_only = fs::Permissions::from_mode(0o555);
        fs::set_permissions(dir.join(SESSION), read_only).unwrap();
        if fs::write(dir.join(SESSION).join("probe"), b"").is_ok() {
            // This user (root) can write to a read-only directory, so the delete cannot fail.
            return;
        }
        let other = cache(&inc, "irys_actors-3ghi", 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago());

        // The pass names the cache that it could not delete, and still removes the other one.
        let [failure] = report.failures.as_slice() else {
            panic!("expected one failure, got {:?}", report.failures);
        };
        let named = inc
            .canonicalize()
            .unwrap()
            .join("irys_types-1abc/s-hond61b5m7-1ou68uz: ");
        assert!(failure.starts_with(named.to_str().unwrap()), "{failure}");
        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&other));
        // The session has its `-working` name again, and its lock file is still there, so the
        // garbage collection of rustc removes it.
        assert!(!dir.join(SESSION).exists());
        let working = dir.join(SESSION_WORKING);
        assert!(working.join("query-cache.bin").exists());
        assert!(dir.join(SESSION_LOCK).exists());

        fs::set_permissions(&working, fs::Permissions::from_mode(0o755)).unwrap();
        // The failed delete wrote to the cache directory.
        age(&dir, 3 * DAY);
        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&dir));
    }

    #[test]
    fn a_profile_swapped_for_a_symlink_after_the_scan_does_not_move_the_delete() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let target = tmp.path().join("target");
        let inside = target.join("debug/incremental");
        cache(&inside, "irys_types-1abc", 3 * DAY);
        let outside = elsewhere.path().join("incremental");
        let outside = cache(&outside, "irys_types-1abc", 3 * DAY);
        let opened = open_dir_nofollow(CWD, &target).unwrap().unwrap();
        let device = device_of(&opened).unwrap();
        let scanned = incremental_dirs(&opened, &target, device, &mut Vec::new()).unwrap();
        fs::rename(target.join("debug"), target.join("moved")).unwrap();
        symlink(elsewhere.path(), target.join("debug")).unwrap();

        let cache = &scanned[0].1;
        let removed = prune_cache(
            cache,
            c"irys_types-1abc",
            day_ago(),
            &[],
            device,
            &inside,
            &mut Vec::new(),
        )
        .unwrap();

        assert_eq!(removed, (1000, true));
        assert!(outside.join(SESSION).join("query-cache.bin").exists());
        assert!(is_empty(&target.join("moved/incremental/irys_types-1abc")));
    }

    /// A test cannot mount a filesystem, so the pass gets a device that is not the one of the
    /// directory: each directory then looks like a mount point.
    #[test]
    fn does_not_go_into_a_directory_on_another_device() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        let file = dir.join(SESSION).join("query-cache.bin");
        let opened = open_dir_nofollow(CWD, &inc).unwrap().unwrap();
        let other_device = device_of(&opened).unwrap() + 1;

        assert!(open_real_dir(CWD, &inc, other_device).unwrap().is_none());
        let scanned = incremental_dirs(
            &open_dir_nofollow(CWD, tmp.path()).unwrap().unwrap(),
            tmp.path(),
            other_device,
            &mut Vec::new(),
        );
        assert!(scanned.unwrap().is_empty());
        let kept = prune_cache(
            &opened,
            c"irys_types-1abc",
            day_ago(),
            &[],
            other_device,
            &dir,
            &mut Vec::new(),
        );
        assert_eq!(kept.unwrap(), (0, false));
        // The session directory inside the cache is the mount point.
        let cache = open_dir_nofollow(&opened, c"irys_types-1abc")
            .unwrap()
            .unwrap();
        remove_entries(&cache, other_device).unwrap_err();
        assert!(file.exists());
    }

    #[test]
    fn unlinks_a_symlink_inside_a_cache() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let outside = cache(elsewhere.path(), "outside-5mno", 3 * DAY);
        let inc = tmp.path().join("debug/incremental");
        let dir = cache(&inc, "irys_types-1abc", 3 * DAY);
        symlink(&outside, dir.join(SESSION).join("link")).unwrap();
        age(&dir.join(SESSION), 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&dir));
        assert!(outside.join(SESSION).join("query-cache.bin").exists());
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
        assert!(dir.join(SESSION).exists());
    }

    #[test]
    fn keeps_an_old_cache_of_a_build_script_that_a_live_usage_record_names() {
        let tmp = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        let library = unit(&profile, "lib-irys_types", STARTED, ENDED);
        // Cargo reports a build script's executable by its unhashed name, in the unit's dir.
        let script_unit = "irys-types-fedcba9876543210";
        let fingerprint = profile.join(".fingerprint").join(script_unit);
        fs::create_dir_all(&fingerprint).unwrap();
        for (file, by) in [
            ("invoked.timestamp", STARTED),
            ("build-script-build-script-build.json", ENDED),
        ] {
            fs::write(fingerprint.join(file), b"{}").unwrap();
            age(&fingerprint.join(file), by);
        }
        let script = profile
            .join("build")
            .join(script_unit)
            .join("build-script-build");
        fs::create_dir_all(script.parent().unwrap()).unwrap();
        fs::write(&script, b"").unwrap();
        let dir = cache(
            &profile.join("incremental"),
            "build_script_build-1abc",
            DURING,
        );
        crate::prune::record_usage(tmp.path(), "check", &[library, script]).unwrap();

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.join(SESSION).exists());
    }

    #[test]
    fn keeps_an_old_cache_when_a_unit_in_use_has_no_target_name() {
        let tmp = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        let artifact = unit(&profile, "lib-irys_types", STARTED, ENDED);
        // Cargo started rustc, but the compile did not end: it wrote no fingerprint JSON.
        let fingerprint = profile.join(format!(".fingerprint/irys-types-{UNIT_HASH}"));
        fs::remove_file(fingerprint.join("lib-irys_types.json")).unwrap();
        let dir = cache(&profile.join("incremental"), "irys_types-1abc", DURING);
        crate::prune::record_usage(tmp.path(), "check", &[artifact]).unwrap();

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.join(SESSION).exists());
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

        assert_eq!(report.pruned_caches, 3);
        assert!(is_empty(&before) && is_empty(&after) && is_empty(&other_crate));
    }

    #[test]
    fn removes_an_old_cache_when_no_usage_record_is_live() {
        let tmp = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        unit(&profile, "lib-irys_types", STARTED, ENDED);
        let dir = cache(&profile.join("incremental"), "irys_types-1abc", DURING);

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&dir));
    }

    #[test]
    fn deletes_nothing_in_a_profile_whose_fingerprints_are_outside_the_target_dir() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        fs::create_dir_all(profile.join("deps")).unwrap();
        // The unit prune does not read these fingerprints, so the units in use are not known.
        symlink(elsewhere.path(), profile.join(".fingerprint")).unwrap();
        let artifact = profile.join(format!("deps/libirys_types-{UNIT_HASH}.rmeta"));
        fs::write(&artifact, b"").unwrap();
        let dir = cache(&profile.join("incremental"), "irys_actors-3ghi", 3 * DAY);
        crate::prune::record_usage(tmp.path(), "check", &[artifact]).unwrap();

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 0);
        assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
        assert!(dir.join(SESSION).exists());
    }

    #[test]
    fn leaves_an_expired_usage_record_for_the_unit_prune() {
        let tmp = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        let artifact = unit(&profile, "lib-irys_types", STARTED, ENDED);
        let dir = cache(&profile.join("incremental"), "irys_types-1abc", DURING);
        crate::prune::record_usage(tmp.path(), "check", &[artifact]).unwrap();
        let records: Vec<PathBuf> = fs::read_dir(tmp.path().join("xtask-usage"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        assert_eq!(records.len(), 1);
        age(&records[0], 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago());

        // An expired record keeps no cache, and this pass does not delete the record.
        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&dir));
        assert!(records[0].exists());
    }

    #[rstest::rstest]
    #[case::written_after_the_compile_started(2 * DAY)]
    // The compile failed before rustc wrote the cache, so the cache is from an earlier compile.
    #[case::written_before_the_compile_started(4 * DAY)]
    fn keeps_each_old_cache_of_a_crate_whose_unit_in_use_did_not_end_its_last_compile(
        #[case] written: Duration,
    ) {
        let tmp = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        // The last compile failed: cargo started rustc after it last wrote the fingerprint.
        let artifact = unit(&profile, "lib-irys_types", 3 * DAY, 5 * DAY);
        let dir = cache(&profile.join("incremental"), "irys_types-1abc", written);
        crate::prune::record_usage(tmp.path(), "check", &[artifact]).unwrap();

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(dir.join(SESSION).exists());
    }

    #[test]
    fn deletes_nothing_in_a_profile_whose_fingerprints_cannot_be_read() {
        let tmp = TempDirBuilder::new().build();
        let profile = tmp.path().join("debug");
        let artifact = unit(&profile, "lib-irys_types", STARTED, ENDED);
        let dir = cache(&profile.join("incremental"), "irys_actors-3ghi", 3 * DAY);
        let other_profile = tmp.path().join("release/incremental");
        let other = cache(&other_profile, "irys_actors-3ghi", 3 * DAY);
        crate::prune::record_usage(tmp.path(), "check", &[artifact]).unwrap();
        let fingerprint = profile.join(format!(".fingerprint/irys-types-{UNIT_HASH}"));
        fs::set_permissions(&fingerprint, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&fingerprint).is_ok() {
            // This user (root) can read a directory without permissions.
            return;
        }

        let report = prune_incremental(tmp.path(), day_ago());

        fs::set_permissions(&fingerprint, fs::Permissions::from_mode(0o755)).unwrap();
        // The pass cannot know which caches the unit in use wrote, so it keeps them all.
        assert_eq!(report.failures.len(), 1, "{:?}", report.failures);
        assert!(dir.join(SESSION).exists());
        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&other));
    }

    /// The names belong to rustc. This test fails when a toolchain changes the layout that the
    /// pass reads.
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
        let (mut locks, mut sessions) = (Vec::new(), Vec::new());
        for entry in fs::read_dir(cache).unwrap() {
            let entry = entry.unwrap();
            let name = entry.file_name().into_encoded_bytes();
            if let Some(prefix) = name.strip_suffix(LOCK_SUFFIX.as_bytes()) {
                locks.push(prefix.to_vec());
            } else {
                assert!(entry.file_type().unwrap().is_dir(), "{entry:?}");
                assert!(!name.ends_with(WORKING_SUFFIX.as_bytes()), "{entry:?}");
                sessions.push(session_prefix(&name).unwrap().to_vec());
            }
            age(&entry.path(), 3 * DAY);
        }
        assert_eq!(locks.len(), 1);
        assert_eq!(locks, sessions);
        age(cache, 3 * DAY);

        let report = prune_incremental(&tmp.path().join("target"), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(cache));
    }

    /// rustc holds the lock of its session in another process. This test fails when a toolchain
    /// changes the lock that rustc takes, or when the pass does not see that lock.
    #[test]
    fn deletes_nothing_in_a_cache_while_rustc_compiles_into_it() {
        let tmp = TempDirBuilder::new().build();
        // rustc reads this pipe when it expands the macro, after it made its session. It waits
        // there until the test writes to the pipe.
        let pipe = tmp.path().join("pipe");
        let made = std::process::Command::new("mkfifo").arg(&pipe).status();
        if !made.is_ok_and(|status| status.success()) {
            // No `mkfifo` on this system.
            return;
        }
        let source = tmp.path().join("probe.rs");
        fs::write(
            &source,
            format!("pub const WAIT: &str = include_str!({pipe:?});\n"),
        )
        .unwrap();
        let inc = tmp.path().join("target/debug/incremental");
        fs::create_dir_all(inc.with_file_name(".fingerprint")).unwrap();
        let mut rustc = std::process::Command::new("rustc")
            .args(["--crate-type=lib", "--crate-name=probe", "--emit=metadata"])
            .arg("-C")
            .arg(format!("incremental={}", inc.display()))
            .arg("--out-dir")
            .arg(tmp.path().join("out"))
            .arg(&source)
            .spawn()
            .unwrap();
        // Wait for the session directory and its lock file.
        let entries = |dir: &Path| -> Vec<PathBuf> {
            fs::read_dir(dir)
                .map(|entries| entries.map(|entry| entry.unwrap().path()).collect())
                .unwrap_or_default()
        };
        let waited = std::time::Instant::now();
        let (cache, session) = loop {
            let caches = entries(&inc);
            let session = caches.first().map(|cache| entries(cache));
            if let Some(session) = session.filter(|session| session.len() == 2) {
                break (caches[0].clone(), session);
            }
            let status = rustc.try_wait();
            if waited.elapsed() > Duration::from_secs(60) || !matches!(status, Ok(None)) {
                let _ = rustc.kill();
                let _ = rustc.wait();
                panic!("rustc made no session in {}: {status:?}", inc.display());
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        for path in session.iter().chain([&cache]) {
            age(path, 3 * DAY);
        }

        let report = prune_incremental(&tmp.path().join("target"), day_ago());

        // Let rustc continue before the asserts, so that a failure does not leave it there.
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        let writer = loop {
            let status = rustc.try_wait();
            if !matches!(status, Ok(None)) || std::time::Instant::now() >= deadline {
                let _ = rustc.kill();
                let _ = rustc.wait();
                panic!("rustc did not open the FIFO before the deadline: {status:?}");
            }
            // Without NONBLOCK, an exited reader leaves open waiting forever. With it, open fails
            // with ENXIO until rustc opens the FIFO for reading.
            match fs::OpenOptions::new()
                .write(true)
                .custom_flags(OFlags::NONBLOCK.bits() as i32)
                .open(&pipe)
            {
                Ok(writer) => break writer,
                Err(e)
                    if [Errno::NXIO, Errno::INTR]
                        .iter()
                        .any(|errno| e.raw_os_error() == Some(errno.raw_os_error())) =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => {
                    let _ = rustc.kill();
                    let _ = rustc.wait();
                    panic!("could not open the FIFO: {e}");
                }
            }
        };
        use std::io::Write as _;
        let mut writer = writer;
        let written = writer.write_all(b"text");
        drop(writer);
        if let Err(e) = written {
            let _ = rustc.kill();
            let _ = rustc.wait();
            panic!("could not write to the FIFO: {e}");
        }
        let compiled = rustc.wait().unwrap();
        assert_eq!(report, IncrementalPruneReport::default());
        assert!(compiled.success());
        // rustc finished the session that it started before the prune.
        let finished = entries(&cache);
        assert_eq!(finished.len(), 2, "{finished:?}");
        for path in &session {
            let name = path.file_name().unwrap().as_encoded_bytes();
            if !name.ends_with(LOCK_SUFFIX.as_bytes()) {
                assert!(name.ends_with(WORKING_SUFFIX.as_bytes()), "{path:?}");
                assert!(!path.exists());
            }
        }
    }

    #[test]
    fn covers_target_triple_profiles() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp
            .path()
            .join("wasm32-unknown-unknown/release/incremental");
        let old = cache(&inc, "bundles-4jkl", 3 * DAY);

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&old));
    }

    #[test]
    fn a_directory_that_cannot_be_read_does_not_stop_the_pass() {
        let tmp = TempDirBuilder::new().build();
        let inc = tmp.path().join("debug/incremental");
        let old = cache(&inc, "irys_types-1abc", 3 * DAY);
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
        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&old));
    }

    #[test]
    fn a_profile_of_a_target_triple_that_cannot_be_read_does_not_skip_the_other_profiles() {
        let tmp = TempDirBuilder::new().build();
        let triple = tmp.path().join("wasm32-unknown-unknown");
        let old = cache(&triple.join("release/incremental"), "bundles-4jkl", 3 * DAY);
        let also_old = cache(&triple.join("debug/incremental"), "bundles-4jkl", 3 * DAY);
        let closed = triple.join("closed");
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
        assert_eq!(report.pruned_caches, 2);
        assert!(is_empty(&old) && is_empty(&also_old));
    }

    #[rstest::rstest]
    #[case::profile("rust-analyzer/debug/incremental")]
    #[case::target_triple("rust-analyzer/wasm32-unknown-unknown/release/incremental")]
    fn removes_old_caches_of_a_cargo_target_dir_inside_the_target_dir(#[case] incremental: &str) {
        let tmp = TempDirBuilder::new().build();
        // rust-analyzer builds into its own target dir here.
        fs::create_dir(tmp.path().join("rust-analyzer")).unwrap();
        fs::write(tmp.path().join("rust-analyzer/CACHEDIR.TAG"), b"").unwrap();
        let inc = tmp.path().join(incremental);
        let old = cache(&inc, "irys_types-1abc", 3 * DAY);
        let recent = cache(&inc, "irys_types-2def", Duration::from_secs(60));

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&old));
        assert!(recent.join(SESSION).exists());
    }

    #[test]
    fn leaves_a_cargo_target_dir_two_levels_down_alone() {
        let tmp = TempDirBuilder::new().build();
        let nested = tmp.path().join("rust-analyzer/deeper");
        let old = cache(
            &nested.join("debug/incremental"),
            "irys_types-1abc",
            3 * DAY,
        );
        fs::write(tmp.path().join("rust-analyzer/CACHEDIR.TAG"), b"").unwrap();
        fs::write(nested.join("CACHEDIR.TAG"), b"").unwrap();

        let report = prune_incremental(tmp.path(), day_ago());

        assert_eq!(report, IncrementalPruneReport::default());
        assert!(old.join(SESSION).exists());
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
        assert!(outside.join(SESSION).join("query-cache.bin").exists());
    }

    #[test]
    fn does_not_follow_a_symlinked_target_triple_profile() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let outside = elsewhere.path().join("incremental");
        let outside = cache(&outside, "outside-7stu", 3 * DAY);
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
        assert!(outside.join(SESSION).exists());
    }

    #[test]
    fn follows_a_symlinked_target_dir_root() {
        let tmp = TempDirBuilder::new().build();
        let real = tmp.path().join("real-target");
        let old = cache(&real.join("debug/incremental"), "irys_vdf-8vwx", 3 * DAY);
        let link = tmp.path().join("target");
        symlink(&real, &link).unwrap();

        let report = prune_incremental(&link, day_ago());

        assert_eq!(report.pruned_caches, 1);
        assert!(is_empty(&old));
    }

    #[test]
    fn missing_target_dir_is_a_no_op() {
        let tmp = TempDirBuilder::new().build();
        let report = prune_incremental(&tmp.path().join("absent"), day_ago());
        assert_eq!(report, IncrementalPruneReport::default());
    }
}
