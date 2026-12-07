//! Deletes under the cargo target directory through open directory handles.
//!
//! Each directory below the target directory is opened without following a symlink and must be on
//! the device of the target directory. Each delete is relative to an open directory, so a directory
//! that another process swaps for a symlink after a check cannot move the delete to another tree.

use std::ffi::CString;
use std::io;
use std::path::{Component, Path, PathBuf};

use rustix::fd::{AsFd, OwnedFd};
use rustix::fs::{AtFlags, CWD, Dir, FileType, Mode, OFlags};
use rustix::io::Errno;

/// An open cargo target directory used for handle-relative deletes.
pub(crate) struct TargetDir {
    fd: OwnedFd,
    path: PathBuf,
    device: u64,
}

impl TargetDir {
    /// Open `path` by its resolved path. `None` means that it does not exist or is not a real
    /// directory.
    pub(crate) fn open(path: &Path) -> io::Result<Option<Self>> {
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let Some(fd) = open_dir_nofollow(CWD, &path)? else {
            return Ok(None);
        };
        let device = device_of(&fd)?;
        Ok(Some(Self { fd, path, device }))
    }

    pub(crate) fn fd(&self) -> &OwnedFd {
        &self.fd
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Open a directory below the target without following symlinks.
    pub(crate) fn open_dir(&self, path: &Path) -> io::Result<Option<OwnedFd>> {
        let Ok(relative) = path.strip_prefix(&self.path) else {
            return Ok(None);
        };
        let mut opened = None;
        for component in relative.components() {
            let Component::Normal(name) = component else {
                return Ok(None);
            };
            let Some(next) = open_real_dir(opened.as_ref().unwrap_or(&self.fd), name, self.device)?
            else {
                return Ok(None);
            };
            opened = Some(next);
        }
        Ok(opened)
    }

    /// Delete `path` through the open target directory. Returns the bytes whose last hard link
    /// was removed. `None` means that the path was skipped or was already gone.
    pub(crate) fn delete(&self, path: &Path) -> io::Result<Option<u64>> {
        match self.delete_inner(path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                tracing::debug!(path = %path.display(), "skip delete: path is already gone");
                Ok(None)
            }
            result => result,
        }
    }

    fn delete_inner(&self, path: &Path) -> io::Result<Option<u64>> {
        let relative = match path.strip_prefix(&self.path) {
            Ok(relative) => relative,
            Err(_) => {
                tracing::debug!(path = %path.display(), "skip delete: path is outside the target dir");
                return Ok(None);
            }
        };
        let mut names = Vec::new();
        for component in relative.components() {
            match component {
                Component::Normal(name) => names.push(name),
                _ => {
                    tracing::debug!(path = %path.display(), "skip delete: path is not below the target dir");
                    return Ok(None);
                }
            }
        }
        let Some((name, parents)) = names.split_last() else {
            tracing::debug!(path = %path.display(), "skip delete: target dir cannot delete itself");
            return Ok(None);
        };

        let mut opened = None;
        for parent_name in parents {
            let parent = opened.as_ref().unwrap_or(&self.fd);
            let Some(next) = open_real_dir(parent, *parent_name, self.device)? else {
                tracing::debug!(path = %path.display(), component = ?parent_name, "skip delete: parent is not a real directory on the target device");
                return Ok(None);
            };
            opened = Some(next);
        }
        let parent = opened.as_ref().unwrap_or(&self.fd);
        let stat = match rustix::fs::statat(parent, *name, AtFlags::SYMLINK_NOFOLLOW) {
            Ok(stat) => stat,
            Err(Errno::NOENT) => {
                tracing::debug!(path = %path.display(), "skip delete: path is already gone");
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };
        if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
            let Some(dir) = open_real_dir(parent, *name, self.device)? else {
                tracing::debug!(path = %path.display(), "skip delete: entry is not a real directory on the target device");
                return Ok(None);
            };
            remove_dir(parent, *name, &dir, self.device).map(Some)
        } else {
            rustix::fs::unlinkat(parent, *name, AtFlags::empty())?;
            let bytes = if stat_int::<_, u64>(stat.st_nlink) == 1 {
                stat_int::<_, u64>(stat.st_size)
            } else {
                0
            };
            Ok(Some(bytes))
        }
    }
}

/// Hold Cargo's profile lock through deletion. `None` means a build holds it.
pub(crate) fn try_lock_profile(profile: &OwnedFd) -> io::Result<Option<OwnedFd>> {
    let flags = OFlags::RDWR | OFlags::CREATE | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let lock = rustix::fs::openat(profile, c".cargo-lock", flags, Mode::from_raw_mode(0o666))?;
    match rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive) {
        Ok(()) => Ok(Some(lock)),
        Err(Errno::WOULDBLOCK) => {
            tracing::debug!("skip profile: cargo holds the build lock");
            Ok(None)
        }
        Err(e) => Err(e.into()),
    }
}

/// Open the directory `name` in `parent`. `None` when it is missing, is a symlink, is not a
/// directory, or is on another device than `device` (a mount point).
pub(crate) fn open_real_dir(
    parent: impl AsFd,
    name: impl rustix::path::Arg,
    device: u64,
) -> io::Result<Option<OwnedFd>> {
    let Some(dir) = open_dir_nofollow(parent, name)? else {
        return Ok(None);
    };
    if device_of(&dir)? != device {
        tracing::debug!("not opened: a directory on another device");
        return Ok(None);
    }
    Ok(Some(dir))
}

/// The device of the filesystem that holds `dir`.
pub(crate) fn device_of(dir: &OwnedFd) -> io::Result<u64> {
    Ok(stat_int(rustix::fs::fstat(dir)?.st_dev))
}

/// Open the directory `name` in `parent`. `None` when it is missing, is a symlink or is not a
/// directory.
pub(crate) fn open_dir_nofollow(
    parent: impl AsFd,
    name: impl rustix::path::Arg,
) -> io::Result<Option<OwnedFd>> {
    let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    match rustix::fs::openat(parent, name, flags, Mode::empty()) {
        Ok(dir) => Ok(Some(dir)),
        Err(Errno::NOENT | Errno::NOTDIR | Errno::LOOP) => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The names in `dir`, without `.` and `..`, in sorted order.
pub(crate) fn entry_names(dir: &OwnedFd) -> io::Result<Vec<CString>> {
    let mut names = Vec::new();
    for entry in Dir::read_from(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        if name != c"." && name != c".." {
            names.push(name.to_owned());
        }
    }
    names.sort();
    Ok(names)
}

/// A `Stat` field as the integer type the caller needs. The field types are not the same on
/// every platform, so a cast would be a no-op on some of them.
pub(crate) fn stat_int<T: TryInto<U>, U: Default>(field: T) -> U {
    field.try_into().unwrap_or_default()
}

/// Delete the directory `name` in `parent`, which is open as `dir`. Returns the bytes removed.
pub(crate) fn remove_dir(
    parent: &OwnedFd,
    name: impl rustix::path::Arg,
    dir: &OwnedFd,
    device: u64,
) -> io::Result<u64> {
    let bytes = remove_entries(dir, device)?;
    rustix::fs::unlinkat(parent, name, AtFlags::REMOVEDIR)?;
    Ok(bytes)
}

/// Delete everything in `dir`. A symlink is unlinked, not followed. A directory on another device
/// than `device` is an error, and nothing in it is deleted. Returns the sum of the lengths of the
/// files whose last hard link this removed.
pub(crate) fn remove_entries(dir: &OwnedFd, device: u64) -> io::Result<u64> {
    remove_listed_entries(dir, device, entry_names(dir)?)
}

fn remove_listed_entries(dir: &OwnedFd, device: u64, names: Vec<CString>) -> io::Result<u64> {
    let mut bytes = 0;
    for name in names {
        let result = (|| -> io::Result<u64> {
            let stat = rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)?;
            if FileType::from_raw_mode(stat.st_mode) == FileType::Directory {
                let Some(child) = open_real_dir(dir, &name, device)? else {
                    // A missing entry is harmless; a changed type or device is not.
                    rustix::fs::statat(dir, &name, AtFlags::SYMLINK_NOFOLLOW)?;
                    return Err(io::Error::other(format!(
                        "{name:?} is a mount point, or is not a directory any more"
                    )));
                };
                remove_dir(dir, &name, &child, device)
            } else {
                rustix::fs::unlinkat(dir, &name, AtFlags::empty())?;
                // Count bytes only when the last hard link goes.
                Ok(if stat_int::<_, u64>(stat.st_nlink) == 1 {
                    stat_int::<_, u64>(stat.st_size)
                } else {
                    0
                })
            }
        })();
        match result {
            Ok(removed) => bytes += removed,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(bytes)
}

/// A failed filesystem operation with its path.
pub(crate) fn failure(path: &Path, error: &io::Error) -> String {
    format!("{}: {error}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::TempDirBuilder;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn a_parent_swapped_for_a_symlink_does_not_move_the_delete() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let target_path = tmp.path().join("target");
        let parent = target_path.join("parent");
        fs::create_dir_all(&parent).unwrap();
        fs::write(parent.join("file"), b"inside").unwrap();
        fs::write(elsewhere.path().join("file"), b"outside").unwrap();
        let target = TargetDir::open(&target_path).unwrap().unwrap();
        fs::rename(&parent, target_path.join("moved")).unwrap();
        symlink(elsewhere.path(), &parent).unwrap();
        let parent = target.path().join("parent");

        assert_eq!(target.delete(&parent.join("file")).unwrap(), None);
        assert!(target.path().join("moved/file").exists());
        assert!(elsewhere.path().join("file").exists());
    }

    #[test]
    fn a_symlink_at_the_last_component_is_unlinked() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let target_path = tmp.path().join("target");
        fs::create_dir_all(&target_path).unwrap();
        let kept = elsewhere.path().join("kept");
        fs::write(&kept, b"kept").unwrap();
        let link = target_path.join("link");
        symlink(&kept, &link).unwrap();
        let target = TargetDir::open(&target_path).unwrap().unwrap();
        let link = target.path().join("link");

        assert!(target.delete(&link).unwrap().is_some());
        assert!(!link.exists());
        assert!(kept.exists());
    }

    #[test]
    fn a_path_outside_the_target_is_skipped() {
        let tmp = TempDirBuilder::new().build();
        let elsewhere = TempDirBuilder::new().build();
        let target_path = tmp.path().join("target");
        fs::create_dir_all(&target_path).unwrap();
        let outside = elsewhere.path().join("outside");
        fs::write(&outside, b"outside").unwrap();
        let target = TargetDir::open(&target_path).unwrap().unwrap();

        assert_eq!(target.delete(&outside).unwrap(), None);
        assert!(outside.exists());
    }

    #[test]
    fn a_missing_listed_entry_does_not_stop_the_delete() {
        let tmp = TempDirBuilder::new().build();
        let target = TargetDir::open(tmp.path()).unwrap().unwrap();
        let gone = tmp.path().join("a-gone");
        let next = tmp.path().join("b-next");
        fs::write(&gone, b"gone").unwrap();
        fs::write(&next, b"next").unwrap();
        let names = entry_names(target.fd()).unwrap();
        fs::remove_file(&gone).unwrap();

        assert_eq!(
            remove_listed_entries(target.fd(), target.device, names).unwrap(),
            4
        );
        assert!(!next.exists());
    }

    #[test]
    fn a_missing_path_is_ok() {
        let tmp = TempDirBuilder::new().build();
        let target_path = tmp.path().join("target");
        fs::create_dir_all(&target_path).unwrap();
        let target = TargetDir::open(&target_path).unwrap().unwrap();

        assert_eq!(target.delete(&target.path().join("missing")).unwrap(), None);
    }
}
