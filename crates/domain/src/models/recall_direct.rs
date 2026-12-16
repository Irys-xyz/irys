//! Mining-recall reads through an `O_DIRECT` descriptor.
//!
//! A one-shot buffered `pread` fills the page cache and evicts reused file
//! data, including RocksDB SST pages. Serving, the entropy sweep, and packing
//! validation stay on the buffered descriptor.
//!
//! Linux writes dirty pages back before the direct read, so the bytes are the
//! last `pwrite`, not the last `fdatasync`. The caller overlays `pending.chunks`
//! after the read. `written_ahead` is left to this read. The checksum uses
//! these bytes, not the page cache.

use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::unix::fs::FileExt as _;
use std::path::Path;
use std::sync::{Arc, Mutex, Once};

use eyre::Context as _;

/// Logical-block alignment required for an `O_DIRECT` recall `pread`.
///
/// Recall ranges are whole chunks. A 256 KiB chunk is a multiple of this.
pub(super) const RECALL_DIRECT_ALIGN: usize = 4096;

pub(super) const MODE_DIRECT: &str = "direct";
pub(super) const MODE_BUFFERED: &str = "buffered";
pub(super) const MODE_FALLBACK: &str = "fallback";

#[cfg(test)]
thread_local! {
    static FORCE_DIRECT_OPEN_ERRNO: std::cell::Cell<Option<i32>> = const { std::cell::Cell::new(None) };
}

/// Test hook. The next `open_recall_direct` on this thread fails with `EINVAL`.
#[cfg(test)]
pub(super) fn force_recall_direct_open_einval(force: bool) {
    force_recall_direct_open_errno(force.then_some(libc::EINVAL));
}

/// Test hook. `Some(errno)` makes the next `open_recall_direct` on this thread fail.
#[cfg(test)]
pub(super) fn force_recall_direct_open_errno(errno: Option<i32>) {
    FORCE_DIRECT_OPEN_ERRNO.with(|cell| cell.set(errno));
}

/// `true` when `file` was opened with `O_DIRECT`.
///
/// Production recall does not need this. The bench checks the descriptor
/// before it stores it, and tests check the descriptor they opened.
#[cfg(any(test, feature = "bench"))]
pub(super) fn fd_is_direct(file: &File) -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd as _;
        // Safety: `file` owns a live descriptor. `F_GETFL` does not change it.
        let flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        flags >= 0 && (flags & libc::O_DIRECT) != 0
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = file;
        false
    }
}

/// Open `path` read-only with `O_DIRECT`.
///
/// `Ok(None)` means the filesystem rejected `O_DIRECT` (`EINVAL` or
/// `EOPNOTSUPP`). The caller keeps the buffered descriptor. One warning
/// is logged for the process. Any other error is returned.
pub fn open_recall_direct(path: &Path) -> eyre::Result<Option<File>> {
    match open_direct_file(path) {
        Ok(file) => Ok(Some(file)),
        Err(error) if direct_open_unsupported(&error) => {
            warn_direct_open_unsupported(path, &error);
            Ok(None)
        }
        Err(error) => {
            Err(error).wrap_err_with(|| format!("failed to open {} with O_DIRECT", path.display()))
        }
    }
}

fn direct_open_unsupported(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP))
}

fn warn_direct_open_unsupported(path: &Path, error: &io::Error) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::warn!(
            path = %path.display(),
            error = %error,
            "O_DIRECT open failed; mining recall stays on the buffered descriptor"
        );
    });
}

#[cfg(target_os = "linux")]
fn open_direct_file(path: &Path) -> io::Result<File> {
    #[cfg(test)]
    if let Some(errno) = FORCE_DIRECT_OPEN_ERRNO.with(std::cell::Cell::get) {
        return Err(io::Error::from_raw_os_error(errno));
    }
    use std::os::unix::fs::OpenOptionsExt as _;
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECT)
        .open(path)
}

#[cfg(not(target_os = "linux"))]
fn open_direct_file(path: &Path) -> io::Result<File> {
    let _ = path;
    #[cfg(test)]
    if let Some(errno) = FORCE_DIRECT_OPEN_ERRNO.with(std::cell::Cell::get) {
        return Err(io::Error::from_raw_os_error(errno));
    }
    Err(io::Error::from_raw_os_error(libc::EINVAL))
}

/// Safe reusable buffer pool for mining-recall `pread`s.
///
/// Each recall reads up to ~100 MiB across `RECALL_INFLIGHT` pieces. Reusing
/// already-faulted buffers eliminates per-recall `mmap`, page-faulting,
/// zero-filling, and `munmap` TLB shootdowns while staying 100% safe Rust
/// (every buffer is zero-initialized once on initial allocation and fully
/// overwritten by `read_exact_aligned` / `read_exact_at` before exposure).
#[derive(Debug)]
pub(super) struct RecallBufferPool {
    buffers: Mutex<Vec<Vec<u8>>>,
    max_pooled: usize,
}

impl RecallBufferPool {
    pub(super) fn new(max_pooled: usize) -> Self {
        Self {
            buffers: Mutex::new(Vec::with_capacity(max_pooled)),
            max_pooled,
        }
    }

    fn checkout(self: &Arc<Self>, min_len: usize) -> PooledVec {
        let mut buf = self
            .buffers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop()
            .unwrap_or_default();
        if buf.len() < min_len {
            buf.resize(min_len, 0);
        }
        PooledVec {
            pool: Some(Arc::clone(self)),
            buf,
        }
    }

    fn checkin(&self, buf: Vec<u8>) {
        if buf.capacity() == 0 || self.max_pooled == 0 {
            return;
        }
        let mut guard = self
            .buffers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.len() < self.max_pooled {
            guard.push(buf);
        }
    }

    #[cfg(test)]
    pub(super) fn pooled_count(&self) -> usize {
        self.buffers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }
}

/// RAII handle that returns a recall scratch buffer to [`RecallBufferPool`] on
/// drop, including error and `O_DIRECT`-fallback paths.
pub(super) struct PooledVec {
    pool: Option<Arc<RecallBufferPool>>,
    buf: Vec<u8>,
}

impl Drop for PooledVec {
    fn drop(&mut self) {
        if let Some(pool) = self.pool.take() {
            pool.checkin(std::mem::take(&mut self.buf));
        }
    }
}

/// Bytes from one recall `pread`, and the mode that produced them.
pub(super) struct RecallBytes {
    storage: PooledVec,
    start: usize,
    end: usize,
    pub mode: &'static str,
}

impl RecallBytes {
    fn exact(storage: PooledVec, nbytes: usize, mode: &'static str) -> Self {
        Self {
            storage,
            start: 0,
            end: nbytes,
            mode,
        }
    }

    fn aligned(storage: PooledVec, start: usize, end: usize) -> Self {
        Self {
            storage,
            start,
            end,
            mode: MODE_DIRECT,
        }
    }

    pub(super) fn bytes(&self) -> &[u8] {
        &self.storage.buf[self.start..self.end]
    }
}

/// One mining-recall `pread`.
///
/// See the module comment for the dirty-page rule. An unaligned offset or
/// length, or `EINVAL` from the direct read, uses `buffered` and is `fallback`.
/// `direct == None` with `direct_requested` is the open-failure fallback.
pub(super) fn read_recall_piece(
    buffered: &File,
    direct: Option<&File>,
    direct_requested: bool,
    offset: u64,
    nbytes: usize,
    pool: &Arc<RecallBufferPool>,
) -> io::Result<RecallBytes> {
    if !direct_requested {
        return recall_from_buffered(buffered, offset, nbytes, MODE_BUFFERED, pool);
    }
    let Some(direct) = direct else {
        return recall_from_buffered(buffered, offset, nbytes, MODE_FALLBACK, pool);
    };
    if !range_is_direct_aligned(offset, nbytes) {
        return recall_from_buffered(buffered, offset, nbytes, MODE_FALLBACK, pool);
    }
    match read_direct(direct, offset, nbytes, pool) {
        Ok(bytes) => Ok(bytes),
        Err(DirectReadError::Rejected(error)) => {
            warn_direct_read_rejected(offset, &error);
            recall_from_buffered(buffered, offset, nbytes, MODE_FALLBACK, pool)
        }
        Err(DirectReadError::Io(error)) => Err(error),
    }
}

pub(super) fn range_is_direct_aligned(offset: u64, len: usize) -> bool {
    let Ok(len) = u64::try_from(len) else {
        return false;
    };
    let align = RECALL_DIRECT_ALIGN as u64;
    len > 0 && len.is_multiple_of(align) && offset.is_multiple_of(align)
}

fn recall_from_buffered(
    file: &File,
    offset: u64,
    nbytes: usize,
    mode: &'static str,
    pool: &Arc<RecallBufferPool>,
) -> io::Result<RecallBytes> {
    let mut storage = pool.checkout(nbytes);
    file.read_exact_at(&mut storage.buf[..nbytes], offset)?;
    Ok(RecallBytes::exact(storage, nbytes, mode))
}

enum DirectReadError {
    Rejected(io::Error),
    Io(io::Error),
}

fn read_direct(
    file: &File,
    offset: u64,
    nbytes: usize,
    pool: &Arc<RecallBufferPool>,
) -> Result<RecallBytes, DirectReadError> {
    let needed = nbytes.saturating_add(RECALL_DIRECT_ALIGN);
    let mut storage = pool.checkout(needed);
    let align = storage.buf.as_mut_ptr().align_offset(RECALL_DIRECT_ALIGN);
    if align == usize::MAX || align.saturating_add(nbytes) > storage.buf.len() {
        return Err(DirectReadError::Rejected(io::Error::new(
            ErrorKind::InvalidInput,
            "could not align the O_DIRECT recall buffer to 4096 bytes",
        )));
    }
    let end = align + nbytes;
    read_exact_aligned(file, &mut storage.buf[align..end], offset)?;
    Ok(RecallBytes::aligned(storage, align, end))
}

/// `pread` loop that keeps the buffer pointer and the offset 4096-aligned.
///
/// `read_exact_at` advances by whatever the kernel returned. A short count
/// that is not a multiple of the alignment makes the next `O_DIRECT` call
/// invalid. That short count is a rejection, and the caller reads the whole
/// range from the buffered descriptor.
fn read_exact_aligned(file: &File, buf: &mut [u8], mut offset: u64) -> Result<(), DirectReadError> {
    let mut done = 0;
    while done < buf.len() {
        match file.read_at(&mut buf[done..], offset) {
            Ok(0) => {
                return Err(DirectReadError::Io(io::Error::new(
                    ErrorKind::UnexpectedEof,
                    "O_DIRECT recall read returned 0",
                )));
            }
            Ok(n) => {
                let next = done + n;
                if next != buf.len() && !n.is_multiple_of(RECALL_DIRECT_ALIGN) {
                    return Err(DirectReadError::Rejected(io::Error::new(
                        ErrorKind::InvalidInput,
                        "O_DIRECT recall read returned a short count that is not 4096-aligned",
                    )));
                }
                done = next;
                offset += u64::try_from(n).unwrap_or(u64::MAX);
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {}
            Err(error) if error.raw_os_error() == Some(libc::EINVAL) => {
                return Err(DirectReadError::Rejected(error));
            }
            Err(error) => return Err(DirectReadError::Io(error)),
        }
    }
    Ok(())
}

fn warn_direct_read_rejected(offset: u64, error: &io::Error) {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        tracing::warn!(
            offset,
            error = %error,
            "O_DIRECT recall read was rejected; this read used the buffered descriptor"
        );
    });
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::{force_recall_direct_open_errno, open_recall_direct, range_is_direct_aligned};
    use irys_testing_utils::utils::TempDirBuilder;

    #[test]
    fn alignment_rejects_a_short_or_shifted_range() {
        assert!(range_is_direct_aligned(0, 4096));
        assert!(range_is_direct_aligned(262_144, 262_144));
        assert!(!range_is_direct_aligned(0, 32));
        assert!(!range_is_direct_aligned(512, 4096));
        assert!(!range_is_direct_aligned(0, 0));
    }

    #[test]
    fn eopnotsupp_falls_back_like_einval() {
        let dir = TempDirBuilder::new().prefix("recall_eopnotsupp").build();
        let path = dir.path().join("chunks.dat");
        std::fs::File::create(&path)
            .expect("chunks.dat")
            .write_all(&[0])
            .expect("seed");

        force_recall_direct_open_errno(Some(libc::EOPNOTSUPP));
        let opened = open_recall_direct(&path).expect("EOPNOTSUPP falls back");
        assert!(
            opened.is_none(),
            "EOPNOTSUPP must keep the buffered descriptor"
        );
        force_recall_direct_open_errno(None);

        force_recall_direct_open_errno(Some(libc::EPERM));
        let err = open_recall_direct(&path).expect_err("EPERM stays fatal");
        let message = format!("{err:#}");
        assert!(message.contains(&path.display().to_string()), "{message}");
        force_recall_direct_open_errno(None);
    }
}
