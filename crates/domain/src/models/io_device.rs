//! Physical I/O device identity and media classification (`Hdd` vs `Nvme`).
//!
//! Post-Fission, several `StorageModule` instances (e.g., 5 × 3.8 TB) share one
//! physical rotational HDD. Grouping storage modules by [`IoDeviceId`] lets a
//! single HDD device lane own sequential write quanta and serialized mining
//! recalls for that spindle, while non-rotational NVMe/SSD devices retain their
//! parallel per-module disk lanes.

use irys_types::MediaClass;
use std::fs::File;
use std::path::Path;

/// Stable identifier for a physical backing device (or filesystem device when
/// block-device resolution is unavailable).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IoDeviceId {
    /// Linux whole-disk block device `(major, minor)` resolved via sysfs.
    BlockDevice { major: u32, minor: u32 },
    /// Fallback filesystem device ID (`stat().st_dev`).
    FsDevice(u64),
}

impl std::fmt::Display for IoDeviceId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::BlockDevice { major, minor } => write!(f, "blk-{major}-{minor}"),
            Self::FsDevice(dev) => write!(f, "fs-{dev}"),
        }
    }
}

/// Detect the physical [`IoDeviceId`] and [`MediaClass`] for `path`.
///
/// On Linux, resolves `stat().st_dev` through `/sys/dev/block/<maj>:<min>` to
/// the parent whole-disk device (grouping both subdirectories on one mount and
/// multiple partitions on one physical HDD) and reads `queue/rotational`.
/// On non-Linux platforms, falls back to `FsDevice(st_dev)` and `Nvme`.
pub fn detect_io_device(
    path: &Path,
    media_override: Option<MediaClass>,
) -> (IoDeviceId, MediaClass) {
    #[cfg(target_os = "linux")]
    {
        detect_linux(path, media_override)
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        use std::os::unix::fs::MetadataExt as _;
        let id = std::fs::metadata(path)
            .map(|m| IoDeviceId::FsDevice(m.dev()))
            .unwrap_or_else(|_| fallback_fs_device_id(path));
        (id, media_override.unwrap_or(MediaClass::Nvme))
    }
    #[cfg(not(unix))]
    {
        (
            fallback_fs_device_id(path),
            media_override.unwrap_or(MediaClass::Nvme),
        )
    }
}

/// Issue a blocking range writeback (`SYNC_FILE_RANGE_WRITE | WAIT_AFTER`) on
/// Linux to clean dirty page-cache pages sequentially without flushing the
/// drive write cache or touching RocksDB.
///
/// Live Exos X22 benchmarks showed that calling this every 32 MiB inside a
/// 128–256 MiB HDD quantum:
/// - sustains ~234 MB/s sequential writes (no kernel-flusher interleaving),
/// - keeps the written pages 100% hot in page cache (~2.3 ms XOR read hit),
/// - prevents `mq-deadline` writeback phase-lock with `O_DIRECT` recalls, and
/// - cuts same-inode `fdatasync` latency from ~1163 ms down to ~87 ms.
///
/// No-op on non-Linux platforms.
pub(crate) fn sync_file_range_blocking(file: &File, offset: u64, len: u64) -> std::io::Result<()> {
    if len == 0 {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd as _;
        let off = libc::off64_t::try_from(offset).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "sync_file_range offset overflows off64_t",
            )
        })?;
        let nbytes = libc::off64_t::try_from(len).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "sync_file_range length overflows off64_t",
            )
        })?;
        if off.checked_add(nbytes).is_none() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "sync_file_range offset + length overflows off64_t",
            ));
        }
        let flags = libc::SYNC_FILE_RANGE_WRITE | libc::SYNC_FILE_RANGE_WAIT_AFTER;
        loop {
            // SAFETY: `file` is a valid open descriptor for the duration of this call.
            let rc = unsafe { libc::sync_file_range(file.as_raw_fd(), off, nbytes, flags) };
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, offset);
        Ok(())
    }
}

/// Stable non-zero fallback device id derived from the path when `stat` fails,
/// so unrelated un-stat-able paths do not accidentally collapse onto one shared
/// HDD lane when `media_class_override = Some(MediaClass::Hdd)`.
fn fallback_fs_device_id(path: &Path) -> IoDeviceId {
    use std::hash::{Hash as _, Hasher as _};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    path.hash(&mut hasher);
    IoDeviceId::FsDevice(hasher.finish().max(1))
}

#[cfg(target_os = "linux")]
fn detect_linux(path: &Path, media_override: Option<MediaClass>) -> (IoDeviceId, MediaClass) {
    use std::os::unix::fs::MetadataExt as _;

    let Ok(meta) = std::fs::metadata(path) else {
        return (
            fallback_fs_device_id(path),
            media_override.unwrap_or(MediaClass::Nvme),
        );
    };
    let dev = meta.dev();
    let major = libc::major(dev);
    let minor = libc::minor(dev);

    // Anonymous / virtual filesystems (tmpfs, overlayfs, fuse, and Btrfs/ZFS
    // subvolumes/datasets) report `major == 0`. Without a real block-device
    // major/minor in `/sys/dev/block`, fall back to `FsDevice(st_dev)` and
    // `Nvme` unless overridden.
    if major == 0 {
        return (
            IoDeviceId::FsDevice(dev),
            media_override.unwrap_or(MediaClass::Nvme),
        );
    }

    let (root_maj, root_min) = resolve_parent_block_device(major, minor);
    let id = IoDeviceId::BlockDevice {
        major: root_maj,
        minor: root_min,
    };

    let media = media_override.unwrap_or_else(|| {
        read_rotational(root_maj, root_min)
            .map(|rot| {
                if rot == 0 {
                    MediaClass::Nvme
                } else {
                    MediaClass::Hdd
                }
            })
            .unwrap_or(MediaClass::Nvme)
    });

    (id, media)
}

#[cfg(target_os = "linux")]
fn resolve_parent_block_device(mut major: u32, mut minor: u32) -> (u32, u32) {
    for _ in 0..16 {
        let sys_dir = format!("/sys/dev/block/{major}:{minor}");
        let sys_path = Path::new(&sys_dir);
        if !sys_path.exists() {
            break;
        }
        // Partition -> parent whole disk (e.g. /dev/sda1 -> /dev/sda).
        if sys_path.join("partition").exists()
            && let Some((pmaj, pmin)) = read_dev_pair(&sys_path.join("../dev"))
            && (pmaj, pmin) != (major, minor)
        {
            major = pmaj;
            minor = pmin;
            continue;
        }
        // Single-slave device-mapper / LVM -> underlying physical device.
        let slaves_dir = sys_path.join("slaves");
        if let Ok(entries) = std::fs::read_dir(&slaves_dir) {
            let mut slaves: Vec<std::path::PathBuf> =
                entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
            if slaves.len() == 1
                && let Some(slave) = slaves.pop()
                && let Some((smaj, smin)) = read_dev_pair(&slave.join("dev"))
                && (smaj, smin) != (major, minor)
            {
                major = smaj;
                minor = smin;
                continue;
            }
        }
        break;
    }
    (major, minor)
}

#[cfg(target_os = "linux")]
fn read_dev_pair(path: &Path) -> Option<(u32, u32)> {
    let raw = std::fs::read_to_string(path).ok()?;
    parse_dev_pair(&raw)
}

#[cfg(any(target_os = "linux", test))]
fn parse_dev_pair(raw: &str) -> Option<(u32, u32)> {
    let trimmed = raw.trim();
    let (maj, min) = trimmed.split_once(':')?;
    Some((maj.parse().ok()?, min.parse().ok()?))
}

#[cfg(target_os = "linux")]
fn read_rotational(major: u32, minor: u32) -> Option<u8> {
    let path = format!("/sys/dev/block/{major}:{minor}/queue/rotational");
    let raw = std::fs::read_to_string(path).ok()?;
    raw.trim().parse::<u8>().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use irys_testing_utils::utils::TempDirBuilder;

    #[test]
    fn parse_dev_pair_valid_and_invalid() {
        assert_eq!(parse_dev_pair("8:48\n"), Some((8, 48)));
        assert_eq!(parse_dev_pair("259:0"), Some((259, 0)));
        assert_eq!(parse_dev_pair("invalid"), None);
        assert_eq!(parse_dev_pair("8:"), None);
    }

    #[test]
    fn detect_io_device_respects_override_and_groups_sibling_dirs() {
        let root = TempDirBuilder::new().prefix("io_device_test").build();
        let a = root.path().join("sm_a");
        let b = root.path().join("sm_b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();

        let (id_a, media_a) = detect_io_device(&a, Some(MediaClass::Hdd));
        let (id_b, media_b) = detect_io_device(&b, Some(MediaClass::Hdd));
        assert_eq!(id_a, id_b, "sibling subdirs on one mount share IoDeviceId");
        assert_eq!(media_a, MediaClass::Hdd);
        assert_eq!(media_b, MediaClass::Hdd);

        let (_, media_nvme) = detect_io_device(&a, Some(MediaClass::Nvme));
        assert_eq!(media_nvme, MediaClass::Nvme);

        // Distinct non-existent paths must not collapse to the same fallback ID.
        let missing_a = root.path().join("does_not_exist_a");
        let missing_b = root.path().join("does_not_exist_b");
        assert_ne!(
            fallback_fs_device_id(&missing_a),
            fallback_fs_device_id(&missing_b)
        );
    }
}
