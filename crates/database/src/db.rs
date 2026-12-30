use crate::reth_db::DatabaseError;
use crate::scoped_tx::{
    Cache, Consensus, Reth, ScopedTx, ScopedTxMut, begin_scoped_rw, enter_rw_tx_span,
};
use metrics::Label;
use reth_db::mdbx::TransactionKind;
use reth_db::mdbx::cursor::Cursor;
use reth_db::table::{Decode, Decompress, DupSort, Table, TableRow};
use reth_db::transaction::DbTx as _;
use reth_db::{Database, DatabaseEnv};
use reth_db_api::database_metrics::DatabaseMetrics;
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard};
use std::time::Instant;
use tracing::info;

use irys_utils::DB_WRITER_GATE_WAIT_SECONDS;

/// Per-environment writer gates for `DatabaseEnv` MDBX environments.
///
/// MDBX allows one RW transaction per env; concurrent `begin_rw_txn` callers hit
/// `Error::Busy` and sleep 250 ms in reth-irys libmdbx. Waiting on the gate (an
/// OS mutex) parks waiters until the previous writer commits, so residual Busy
/// sleeps are rare when every production writer takes the gate before `tx_mut`.
///
/// Gates are keyed by the Rust wrapper address (`ptr::from_ref(env)`), not the
/// intrinsic MDBX env pointer. Independent wrappers therefore get independent
/// queues (consensus vs each submodule). Two wrappers over **one** MDBX env
/// would under-serialise and restore Busy sleeps — that happens once at
/// startup when `ensure_db_version_compatible` runs on a stack-local env
/// before it is moved into `Arc` (`init_irys_db`); that window is single-
/// threaded and ends before concurrent writers start. An address reused by a
/// later environment shares the earlier gate, which merely merges queues and
/// stays correct. Gate values are leaked (`&'static`) so guards borrow no
/// registry lock; the registry is append-only, bounded by environments opened
/// over the process lifetime.
static WRITER_GATES: LazyLock<Mutex<std::collections::HashMap<usize, &'static Mutex<()>>>> =
    LazyLock::new(Default::default);

fn writer_gate_for(env: &DatabaseEnv) -> &'static Mutex<()> {
    let key = std::ptr::from_ref(env) as usize;
    WRITER_GATES
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(key)
        .or_insert_with(|| Box::leak(Box::new(Mutex::new(()))))
}

/// Force-sync an MDBX environment to durable storage.
///
/// `SafeNoSync` commits do not fsync. Call this after a write that a later
/// Durable operation on another environment depends on (for example a V3→V4
/// cache copy that must land before the consensus table is cleared).
pub fn sync_mdbx_env(env: &DatabaseEnv) -> eyre::Result<()> {
    let tx = env.tx()?;
    let environment = tx.inner().env().clone();
    drop(tx);
    environment
        .sync(true)
        .map_err(|err| eyre::eyre!("mdbx env sync: {err}"))?;
    Ok(())
}

fn read_mdbx_env_flags(env: &DatabaseEnv) -> eyre::Result<std::ffi::c_uint> {
    use reth_db::mdbx::ffi;

    let mut flags: std::ffi::c_uint = 0;
    let rc = env.with_raw_env_ptr(|ptr| unsafe { ffi::mdbx_env_get_flags(ptr, &mut flags) });
    if rc != ffi::MDBX_SUCCESS {
        eyre::bail!("mdbx_env_get_flags failed: rc={rc}");
    }
    Ok(flags)
}

/// RAII guard that temporarily enables `MDBX_SAFE_NOSYNC` on an MDBX
/// environment during bulk crash-resumable migration batches, and clears every
/// flag bit libmdbx added (including `MDBX_NOMETASYNC`, which libmdbx sets
/// implicitly alongside `MDBX_SAFE_NOSYNC` but does not clear unless asked).
///
/// Call [`Self::restore`] on the success path so restoration failures are
/// propagated before syncing or stamping. `Drop` serves as an error-path
/// fallback so a `Durable` environment returns to its original durability flags
/// on early return or panic.
///
/// If the environment already has `MDBX_SAFE_NOSYNC` or `MDBX_UTTERLY_NOSYNC`
/// set, the guard is a no-op on creation, [`Self::restore`], and drop.
pub(crate) struct SafeNoSyncGuard<'a> {
    env: &'a DatabaseEnv,
    before_flags: std::ffi::c_uint,
    added_bits: std::ffi::c_uint,
}

impl<'a> SafeNoSyncGuard<'a> {
    pub(crate) fn new(env: &'a DatabaseEnv) -> eyre::Result<Self> {
        use reth_db::mdbx::ffi;

        let before_flags = read_mdbx_env_flags(env)?;
        let already_nosync =
            (before_flags & (ffi::MDBX_SAFE_NOSYNC | ffi::MDBX_UTTERLY_NOSYNC)) != 0;
        if already_nosync {
            return Ok(Self {
                env,
                before_flags,
                added_bits: 0,
            });
        }
        let rc = env.with_raw_env_ptr(|ptr| unsafe {
            ffi::mdbx_env_set_flags(ptr, ffi::MDBX_SAFE_NOSYNC, true)
        });
        if rc != ffi::MDBX_SUCCESS {
            eyre::bail!("mdbx_env_set_flags(MDBX_SAFE_NOSYNC, true) failed: rc={rc}");
        }
        let after_flags = match read_mdbx_env_flags(env) {
            Ok(flags) => flags,
            Err(err) => {
                let fallback_bits = (ffi::MDBX_SAFE_NOSYNC | ffi::MDBX_NOMETASYNC) & !before_flags;
                if fallback_bits != 0 {
                    let _ = env.with_raw_env_ptr(|ptr| unsafe {
                        ffi::mdbx_env_set_flags(ptr, fallback_bits, false)
                    });
                }
                return Err(err);
            }
        };
        let added_bits = after_flags & !before_flags;
        Ok(Self {
            env,
            before_flags,
            added_bits,
        })
    }

    /// Explicitly clear every flag bit added by [`Self::new`] and verify the
    /// environment's complete flag mask matches its original value.
    pub(crate) fn restore(mut self) -> eyre::Result<()> {
        use reth_db::mdbx::ffi;

        let bits = std::mem::take(&mut self.added_bits);
        if bits == 0 {
            return Ok(());
        }
        let rc = self
            .env
            .with_raw_env_ptr(|ptr| unsafe { ffi::mdbx_env_set_flags(ptr, bits, false) });
        if rc != ffi::MDBX_SUCCESS {
            eyre::bail!("mdbx_env_set_flags(0x{bits:x}, false) failed: rc={rc}");
        }
        let current = read_mdbx_env_flags(self.env)?;
        if (current & bits) != 0 || current != self.before_flags {
            eyre::bail!(
                "mdbx env flags not restored: before=0x{:x}, cleared=0x{:x}, current=0x{:x}",
                self.before_flags,
                bits,
                current
            );
        }
        Ok(())
    }
}

impl Drop for SafeNoSyncGuard<'_> {
    fn drop(&mut self) {
        let bits = std::mem::take(&mut self.added_bits);
        if bits != 0 {
            use reth_db::mdbx::ffi;

            let rc = self
                .env
                .with_raw_env_ptr(|ptr| unsafe { ffi::mdbx_env_set_flags(ptr, bits, false) });
            if rc != ffi::MDBX_SUCCESS {
                tracing::error!(
                    rc,
                    bits = format_args!("0x{bits:x}"),
                    "mdbx_env_set_flags(added_bits, false) failed on SafeNoSyncGuard drop"
                );
                return;
            }
            match read_mdbx_env_flags(self.env) {
                Ok(current) if (current & bits) == 0 && current == self.before_flags => {}
                Ok(current) => {
                    tracing::error!(
                        before = format_args!("0x{:x}", self.before_flags),
                        cleared = format_args!("0x{bits:x}"),
                        current = format_args!("0x{current:x}"),
                        "mdbx env flags not restored on SafeNoSyncGuard drop"
                    );
                }
                Err(err) => {
                    tracing::error!(
                        %err,
                        "mdbx_env_get_flags failed after SafeNoSyncGuard drop restore"
                    );
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) fn env_flags(env: &DatabaseEnv) -> std::ffi::c_uint {
    read_mdbx_env_flags(env).expect("mdbx_env_get_flags failed")
}

/// RAII guard for [`lock_writer_gate`]. Drop to release the gate.
pub type WriterGateGuard = MutexGuard<'static, ()>;

/// Acquire `env`'s writer gate. Prefer [`IrysDatabaseExt::update_eyre`] /
/// [`IrysDatabaseExt::update_scoped`] for normal writes. Use this only when a
/// raw `tx_mut` must join the same serialization (long multi-statement writers,
/// tests that hold the lock across other work).
///
/// # Poisoning
///
/// Recovers from a poisoned mutex so one panicked writer does not permanently
/// wedge writes to this environment.
///
/// # Reentrancy
///
/// The gate is not reentrant. While a thread holds this guard, it must not call
/// [`IrysDatabaseExt::update_eyre`], [`IrysDatabaseExt::update_eyre_at`], or
/// [`IrysDatabaseExt::update_scoped`] on the same environment; those methods take
/// the same gate and the thread would deadlock.
pub fn lock_writer_gate(env: &DatabaseEnv, call_site: &'static str) -> WriterGateGuard {
    let start = Instant::now();
    let mutex = writer_gate_for(env);
    // try_lock first so a contended (or nested same-thread) wait is visible in
    // debug builds; a nested lock on this non-reentrant mutex still deadlocks,
    // but the log names the waiter `call_site` before the park.
    let guard = match mutex.try_lock() {
        Ok(g) => g,
        Err(std::sync::TryLockError::WouldBlock) => {
            #[cfg(debug_assertions)]
            tracing::debug!(
                call_site,
                "writer gate contended; parking (nested same-thread acquire deadlocks)"
            );
            mutex
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
        Err(std::sync::TryLockError::Poisoned(p)) => p.into_inner(),
    };
    metrics::histogram!(
        DB_WRITER_GATE_WAIT_SECONDS,
        "call_site" => call_site,
    )
    .record(start.elapsed().as_secs_f64());
    guard
}

/// In the reth library, there's a nested circular Arc reference. This circular dependency prevents
/// the DB connection from being dropped even when external references are removed, thereby making
/// it impossible to reopen the connection once all services has been stopped. As a workaround, this
/// DB wrapper forcibly disconnects the underlying database by taking the DB value out of its Option
/// once all associated services have been terminated. This is not the best solution to the problem,
/// but it was adopted after extensive analysis without a viable alternative.
///
/// If you wish to work on this a little bit more and solve this problem once and for all:
/// - One option to find where the circular dependency is and break it is to implement
///   `Drop` and `Clone` for the `RethDbWrapper` manually and see where it is cloned and dropped.
///   This will give you a better understanding of where it is used, and then you can do the same
///   for the structures that own `RethDbWrapper` to see whether or not they have any circular
///   links to each other.
#[derive(Clone, Debug)]
pub struct RethDbWrapper {
    db: Arc<RwLock<Option<DatabaseEnv>>>,
}

impl RethDbWrapper {
    #[must_use]
    pub fn new(db: DatabaseEnv) -> Self {
        Self {
            db: Arc::new(RwLock::new(Some(db))),
        }
    }

    /// Close underlying DB connection
    pub fn close(&self) {
        info!("Closing underlying DB connection");
        if let Ok(mut db) = self.db.write() {
            db.take();
        }
        info!("Connection Closed");
    }
}

fn db_read_error(_e: PoisonError<RwLockReadGuard<'_, Option<DatabaseEnv>>>) -> DatabaseError {
    DatabaseError::Other("Failed to acquire read lock on DB".to_string())
}

fn db_connection_closed_error() -> DatabaseError {
    DatabaseError::Other("DB connection has been closed".to_string())
}

impl reth_db::Database for RethDbWrapper {
    type TX = <DatabaseEnv as reth_db::Database>::TX;
    type TXMut = <DatabaseEnv as reth_db::Database>::TXMut;

    fn tx(&self) -> Result<Self::TX, DatabaseError> {
        let guard = self.db.read().map_err(db_read_error)?;
        guard.as_ref().ok_or_else(db_connection_closed_error)?.tx()
    }

    fn tx_mut(&self) -> Result<Self::TXMut, DatabaseError> {
        let _span = enter_rw_tx_span::<Reth>();
        let guard = self.db.read().map_err(db_read_error)?;
        guard
            .as_ref()
            .ok_or_else(db_connection_closed_error)?
            .tx_mut()
    }

    fn view<T, F>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&mut Self::TX) -> T,
    {
        let guard = self.db.read().map_err(db_read_error)?;
        guard
            .as_ref()
            .ok_or_else(db_connection_closed_error)?
            .view(f)
    }

    fn update<T, F>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&Self::TXMut) -> T,
    {
        let _span = enter_rw_tx_span::<Reth>();
        let guard = self.db.read().map_err(db_read_error)?;
        guard
            .as_ref()
            .ok_or_else(db_connection_closed_error)?
            .update(f)
    }

    fn path(&self) -> PathBuf {
        let guard = self.db.read().expect("failed to acquire read lock on DB");
        guard.as_ref().map(Database::path).unwrap_or_default()
    }
}

pub trait IrysDatabaseExt: reth_db::Database {
    fn update_eyre<T, F>(&self, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&Self::TXMut) -> eyre::Result<T>;

    /// Like [`Self::update_eyre`] but labels the per-env writer-gate wait with
    /// `call_site` (histogram `db.writer_gate_wait_seconds`) on [`DatabaseEnv`].
    ///
    /// On [`RethDbWrapper`] `call_site` is ignored: that impl takes no writer
    /// gate (separate MDBX environment) and records only reth-EVM scope spans
    /// and the reth `tx_mut` acquire histogram.
    fn update_eyre_at<T, F>(&self, call_site: &'static str, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&Self::TXMut) -> eyre::Result<T>;

    /// Takes a function and passes a read-only transaction into it, making sure it's closed in the
    /// end of the execution. This functions allows for `eyre` results.
    fn view_eyre<T, F>(&self, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&Self::TX) -> eyre::Result<T>;

    /// Drop-in replacement for [`reth_db::Database::update`] that attributes any
    /// libmdbx writer-lock stall warning fired during `begin_rw_txn` to the
    /// caller's database scope via a tracing span. Without this wrapper, the
    /// stall counter records `scope="unknown"` because Reth's `Database::update`
    /// impl on `DatabaseEnv` lives upstream and cannot be intercepted directly.
    /// Use this for every consensus-DB write that doesn't return an
    /// `eyre::Result` (those can use [`update_eyre`] instead).
    ///
    /// On [`DatabaseEnv`] this also takes the per-environment writer gate so
    /// concurrent writers park on an app mutex instead of the 250 ms Busy poll.
    /// On [`RethDbWrapper`] there is no gate (separate env).
    fn update_scoped<T, F>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&Self::TXMut) -> T;
}

impl IrysDatabaseExt for RethDbWrapper {
    fn update_eyre<T, F>(&self, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&Self::TXMut) -> eyre::Result<T>,
    {
        self.update_eyre_at("reth_evm.update_eyre", f)
    }

    fn update_eyre_at<T, F>(&self, _call_site: &'static str, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&Self::TXMut) -> eyre::Result<T>,
    {
        // Inline rather than delegating to `DatabaseEnv::update_eyre` so the
        // stall span and acquire histogram are attributed to `Reth` instead of
        // the `Consensus` scope the inner helper bakes in.
        // No consensus writer gate: this is a separate MDBX environment.
        let guard = self.db.read().map_err(db_read_error)?;
        let db = guard.as_ref().ok_or_else(db_connection_closed_error)?;
        let tx = begin_scoped_rw::<Reth>(db)?;
        let res = f(&tx)?;
        tx.commit()?;
        Ok(res)
    }

    /// Takes a function and passes a read-only transaction into it, making sure it's closed in the
    /// end of the execution. This functions allows for `eyre` results.
    fn view_eyre<T, F>(&self, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&Self::TX) -> eyre::Result<T>,
    {
        let guard = self.db.read().map_err(db_read_error)?;
        guard
            .as_ref()
            .ok_or_else(db_connection_closed_error)?
            .view_eyre(f)
    }

    fn update_scoped<T, F>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&Self::TXMut) -> T,
    {
        // RethDbWrapper's own Database::update impl already wraps the call in
        // an `mdbx_rw_tx` span carrying `db_scope=reth-evm`, so this trait
        // method just delegates — no second span or consensus gate.
        <Self as Database>::update(self, f)
    }
}

impl IrysDatabaseExt for DatabaseEnv {
    fn update_eyre<T, F>(&self, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&Self::TXMut) -> eyre::Result<T>,
    {
        self.update_eyre_at("update_eyre", f)
    }

    fn update_eyre_at<T, F>(&self, call_site: &'static str, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&Self::TXMut) -> eyre::Result<T>,
    {
        // Take this env's gate before begin_rw_txn so concurrent writers park
        // here instead of Busy-sleeping 250 ms in libmdbx.
        let _gate = lock_writer_gate(self, call_site);
        let tx = crate::scoped_tx::begin_scoped_rw::<Consensus>(self)?;
        let res = f(&tx)?;
        tx.commit()?;
        Ok(res)
    }

    /// Takes a function and passes a read-only transaction into it, making sure it's closed in the
    /// end of the execution. This functions allows for `eyre` results.
    fn view_eyre<T, F>(&self, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&Self::TX) -> eyre::Result<T>,
    {
        let tx = self.tx()?;

        let res = f(&tx)?;
        tx.commit()?;
        Ok(res)
    }

    fn update_scoped<T, F>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&Self::TXMut) -> T,
    {
        let _gate = lock_writer_gate(self, "update_scoped");
        let tx = crate::scoped_tx::begin_scoped_rw::<Consensus>(self)?;
        let res = f(&tx);
        tx.commit()?;
        Ok(res)
    }
}

impl RethDbWrapper {
    fn with_inner<R: Default>(&self, op: &'static str, f: impl FnOnce(&DatabaseEnv) -> R) -> R {
        let guard = match self.db.read() {
            Ok(g) => g,
            Err(_) => {
                tracing::warn!(op, "RethDbWrapper metrics unavailable: read lock poisoned");
                return R::default();
            }
        };
        match guard.as_ref() {
            Some(db) => f(db),
            None => {
                tracing::debug!(op, "RethDbWrapper metrics unavailable: inner DB closed");
                R::default()
            }
        }
    }
}

impl DatabaseMetrics for RethDbWrapper {
    fn report_metrics(&self) {
        self.with_inner("report_metrics", DatabaseMetrics::report_metrics);
    }

    fn gauge_metrics(&self) -> Vec<(&'static str, f64, Vec<Label>)> {
        self.with_inner("gauge_metrics", DatabaseMetrics::gauge_metrics)
    }

    fn counter_metrics(&self) -> Vec<(&'static str, u64, Vec<Label>)> {
        self.with_inner("counter_metrics", DatabaseMetrics::counter_metrics)
    }

    fn histogram_metrics(&self) -> Vec<(&'static str, f64, Vec<Label>)> {
        self.with_inner("histogram_metrics", DatabaseMetrics::histogram_metrics)
    }
}

pub trait IrysDupCursorExt<T: DupSort> {
    /// Count the number of dupilicates.
    fn dup_count(&mut self, key: T::Key) -> Result<Option<u32>, DatabaseError>;
}

pub fn decoder<'a, T>((k, v): (Cow<'a, [u8]>, Cow<'a, [u8]>)) -> Result<TableRow<T>, DatabaseError>
where
    T: Table,
    T::Key: Decode,
    T::Value: Decompress,
{
    Ok((
        match k {
            Cow::Borrowed(k) => Decode::decode(k)?,
            Cow::Owned(k) => Decode::decode_owned(k)?,
        },
        match v {
            Cow::Borrowed(v) => Decompress::decompress(v)?,
            Cow::Owned(v) => Decompress::decompress_owned(v)?,
        },
    ))
}

/// Cache-env accessors on [`crate::DatabaseProvider`].
///
/// Import this trait to call `view_cache` / `update_cache` (and the `_eyre`
/// variants). The methods are an explicit import so cache writes stay a
/// deliberate choice rather than blending into the consensus `Deref` surface.
pub trait DatabaseProviderCacheExt {
    fn update_cache_eyre<T, F>(&self, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&ScopedTxMut<Cache>) -> eyre::Result<T>;

    /// Runs a cache write while attributing its writer-gate wait to `call_site`.
    fn update_cache_eyre_at<T, F>(&self, call_site: &'static str, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&ScopedTxMut<Cache>) -> eyre::Result<T>;

    fn view_cache_eyre<T, F>(&self, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&ScopedTx<Cache>) -> eyre::Result<T>;

    fn update_cache<T, F>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&ScopedTxMut<Cache>) -> T;

    fn view_cache<T, F>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&ScopedTx<Cache>) -> T;
}

impl DatabaseProviderCacheExt for crate::DatabaseProvider {
    fn update_cache_eyre<T, F>(&self, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&ScopedTxMut<Cache>) -> eyre::Result<T>,
    {
        self.update_cache_eyre_at("update_cache_eyre", f)
    }

    fn update_cache_eyre_at<T, F>(&self, call_site: &'static str, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&ScopedTxMut<Cache>) -> eyre::Result<T>,
    {
        let _gate = lock_writer_gate(self.cache(), call_site);
        let tx = self.cache().begin_rw()?;
        let res = f(&tx)?;
        tx.commit()?;
        Ok(res)
    }

    fn view_cache_eyre<T, F>(&self, f: F) -> eyre::Result<T>
    where
        F: FnOnce(&ScopedTx<Cache>) -> eyre::Result<T>,
    {
        let tx = self.cache().begin_ro()?;
        let res = f(&tx)?;
        tx.commit()?;
        Ok(res)
    }

    fn update_cache<T, F>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&ScopedTxMut<Cache>) -> T,
    {
        let _gate = lock_writer_gate(self.cache(), "update_cache");
        let tx = self.cache().begin_rw()?;
        let res = f(&tx);
        tx.commit()?;
        Ok(res)
    }

    fn view_cache<T, F>(&self, f: F) -> Result<T, DatabaseError>
    where
        F: FnOnce(&ScopedTx<Cache>) -> T,
    {
        let tx = self.cache().begin_ro()?;
        let res = f(&tx);
        tx.commit()?;
        Ok(res)
    }
}

pub trait DatabaseProviderTestExt {
    fn for_testing(
        consensus_path: &std::path::Path,
        cache_path: &std::path::Path,
    ) -> eyre::Result<Self>
    where
        Self: Sized;
}

impl DatabaseProviderTestExt for crate::DatabaseProvider {
    fn for_testing(
        consensus_path: &std::path::Path,
        cache_path: &std::path::Path,
    ) -> eyre::Result<Self> {
        use crate::IrysDatabaseArgs as _;
        use crate::tables::{CacheTables, ConsensusTables};
        use reth_db::mdbx::DatabaseArguments;
        let args = DatabaseArguments::irys_testing()?;
        let preflight = crate::migration::preflight_existing_store_pair(
            consensus_path,
            cache_path,
            args.clone(),
            args.clone(),
        )?;
        let consensus =
            crate::open_or_create_db(consensus_path, ConsensusTables::ALL, args.clone())?;
        let cache = crate::open_or_create_db(cache_path, CacheTables::ALL, args)?;
        preflight.ensure_db_version_compatible(&consensus, &cache)?;
        Ok(Self::new(
            std::sync::Arc::new(consensus),
            std::sync::Arc::new(cache),
        ))
    }
}

use reth_db::cursor::DbCursorRO as _;

impl<K: TransactionKind, T: DupSort> IrysDupCursorExt<T> for Cursor<K, T> {
    fn dup_count(&mut self, key: <T>::Key) -> Result<Option<u32>, DatabaseError> {
        Ok(
            // we seek to the key & check the key exists
            // if we pass a nonexistent key to get_dup_count, it'll panic
            match self.seek_exact(key)? {
                Some(_v) => Some(
                    self.inner
                        .get_dup_count()
                        .map_err(|e| DatabaseError::Read(e.into()))?,
                ),
                None => None,
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tables::ConsensusTables;
    use crate::{IrysDatabaseArgs as _, open_or_create_db};
    use reth_db::mdbx::DatabaseArguments;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::thread;
    use std::time::Duration;

    #[derive(Clone, Copy)]
    enum CacheWriteMethod {
        Plain,
        Eyre,
        EyreAt,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum EnvWriteMethod {
        Scoped,
        Eyre,
        Rollback,
    }

    #[test]
    fn for_testing_does_not_create_a_cache_for_a_populated_v4_store() {
        use crate::tables::ConsensusTables;
        use crate::{insert_tx_header, set_database_schema_version};
        use irys_types::{ConsensusConfig, DataTransactionHeader, DatabaseVersion};

        let root = irys_testing_utils::TempDirBuilder::new().build();
        let consensus_path = root.path().join("consensus");
        let cache_path = root.path().join("cache");
        let consensus = open_or_create_db(
            &consensus_path,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open consensus");
        consensus
            .update_eyre(|tx| {
                set_database_schema_version(tx, DatabaseVersion::V4)?;
                insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
                Ok(())
            })
            .expect("seed V4 data transaction");
        drop(consensus);
        std::fs::remove_file(consensus_path.join("database.version")).expect("remove version file");

        let err = crate::DatabaseProvider::for_testing(&consensus_path, &cache_path)
            .expect_err("populated V4 must be refused");
        assert_eq!(
            err.downcast_ref::<crate::migration::DatabaseMigrationError>(),
            Some(&crate::migration::DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        assert!(
            !cache_path.exists(),
            "refusing the consensus store must not create the cache"
        );
        assert!(
            !consensus_path.join("database.version").exists(),
            "refusing the consensus store must not write database.version"
        );
    }

    #[test]
    fn for_testing_opens_an_empty_store_with_no_named_tables() {
        let root = irys_testing_utils::TempDirBuilder::new().build();
        let consensus_path = root.path().join("consensus");
        let cache_path = root.path().join("cache");
        open_env_with_no_named_tables(&consensus_path);

        crate::DatabaseProvider::for_testing(&consensus_path, &cache_path)
            .expect("an empty store with no named tables must open");
    }

    #[test]
    fn for_testing_refuses_a_populated_v3_store() {
        use crate::{insert_tx_header, set_database_schema_version};
        use irys_types::{ConsensusConfig, DataTransactionHeader, DatabaseVersion};

        let root = irys_testing_utils::TempDirBuilder::new().build();
        let consensus_path = root.path().join("consensus");
        let cache_path = root.path().join("cache");
        let consensus = open_or_create_db(
            &consensus_path,
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().expect("testing args"),
        )
        .expect("open consensus");
        consensus
            .update_eyre(|tx| {
                set_database_schema_version(tx, DatabaseVersion::V3)?;
                insert_tx_header(tx, &DataTransactionHeader::new(&ConsensusConfig::testing()))?;
                Ok(())
            })
            .expect("seed V3 data transaction");
        drop(consensus);

        let err = crate::DatabaseProvider::for_testing(&consensus_path, &cache_path)
            .expect_err("a populated V3 store must be refused");
        assert_eq!(
            err.downcast_ref::<crate::migration::DatabaseMigrationError>(),
            Some(&crate::migration::DatabaseMigrationError::DataTransactionsBeforeDataTreeV2)
        );
        assert!(!cache_path.exists(), "refusal must not create the cache");
    }

    #[test]
    fn for_testing_refuses_rows_when_the_metadata_table_is_missing() {
        use reth_db::Database as _;

        let root = irys_testing_utils::TempDirBuilder::new().build();
        let consensus_path = root.path().join("consensus");
        let cache_path = root.path().join("cache");
        std::fs::create_dir_all(&consensus_path).expect("consensus dir");
        let env = reth_db::DatabaseEnv::open(
            &consensus_path,
            reth_db::DatabaseEnvKind::RW,
            DatabaseArguments::new(reth_db::ClientVersion::default())
                .with_log_level(None)
                .with_exclusive(Some(false))
                .with_geometry_max_size(Some(irys_types::TEST_DB_GEOMETRY_MAX_SIZE)),
        )
        .expect("create an env with no named tables");
        env.update(|tx| {
            let db = tx
                .inner()
                .create_db(
                    Some("IrysBlockHeaders"),
                    reth_db::mdbx::DatabaseFlags::empty(),
                )
                .map_err(|err| eyre::eyre!("create table: {err}"))?;
            tx.inner()
                .put(db.dbi(), b"k", b"v", reth_db::mdbx::WriteFlags::empty())
                .map_err(|err| eyre::eyre!("put row: {err}"))?;
            Ok::<(), eyre::Report>(())
        })
        .expect("write txn")
        .expect("seed one block-header row");
        drop(env);

        let err = crate::DatabaseProvider::for_testing(&consensus_path, &cache_path)
            .expect_err("a named table with a row and no metadata table must be refused");
        assert!(
            err.downcast_ref::<reth_db::DatabaseError>().is_some()
                || err
                    .chain()
                    .any(|cause| cause.downcast_ref::<reth_db::DatabaseError>().is_some()),
            "got: {err}"
        );
        assert!(!cache_path.exists(), "refusal must not create the cache");
    }

    fn open_env_with_no_named_tables(path: &std::path::Path) {
        std::fs::create_dir_all(path).expect("dir");
        let env = reth_db::DatabaseEnv::open(
            path,
            reth_db::DatabaseEnvKind::RW,
            DatabaseArguments::new(reth_db::ClientVersion::default())
                .with_log_level(None)
                .with_exclusive(Some(false))
                .with_geometry_max_size(Some(irys_types::TEST_DB_GEOMETRY_MAX_SIZE)),
        )
        .expect("create an env with no named tables");
        drop(env);
        assert!(path.join("mdbx.dat").is_file());
    }

    #[rstest::rstest]
    #[case::scoped(EnvWriteMethod::Scoped)]
    #[case::eyre(EnvWriteMethod::Eyre)]
    #[case::rollback(EnvWriteMethod::Rollback)]
    fn scoped_env_updates_hold_and_release_writer_gate(
        #[case] method: EnvWriteMethod,
    ) -> eyre::Result<()> {
        use crate::metadata::MetadataKey;
        use crate::tables::{ConsensusTables, Metadata};
        use reth_db::transaction::DbTxMut as _;

        let tmp = irys_testing_utils::TempDirBuilder::new().build();
        let env = crate::Env::<crate::Consensus>::new(Arc::new(crate::open_or_create_db(
            tmp.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing()?,
        )?));
        let gate = writer_gate_for(&env);
        let write = |tx: &<DatabaseEnv as Database>::TXMut| {
            assert!(matches!(
                gate.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            tx.put::<Metadata>(MetadataKey::SubmoduleResetInProgress, vec![1_u8])?;
            Ok(())
        };
        match method {
            EnvWriteMethod::Scoped => env.update_scoped(write)??,
            EnvWriteMethod::Eyre => env.update_eyre(write)?,
            EnvWriteMethod::Rollback => {
                let result: eyre::Result<()> = env.update_eyre(|tx| {
                    write(tx)?;
                    eyre::bail!("abort scoped write");
                });
                assert!(result.is_err());
            }
        }
        assert!(gate.try_lock().is_ok(), "writer gate was not released");
        assert_eq!(
            env.view_eyre(|tx| Ok(tx
                .get::<Metadata>(MetadataKey::SubmoduleResetInProgress)?
                .is_some()))?,
            method != EnvWriteMethod::Rollback
        );
        Ok(())
    }

    #[rstest::rstest]
    #[case::plain(CacheWriteMethod::Plain)]
    #[case::eyre(CacheWriteMethod::Eyre)]
    #[case::eyre_at(CacheWriteMethod::EyreAt)]
    fn cache_writers_wait_for_the_cache_gate(#[case] method: CacheWriteMethod) -> eyre::Result<()> {
        let tmp = irys_testing_utils::TempDirBuilder::new().build();
        let db = crate::DatabaseProvider::for_testing(tmp.path(), &tmp.path().join("cache"))?;
        let writer_spawned = Barrier::new(2);
        let entered_closure = AtomicBool::new(false);

        thread::scope(|scope| -> eyre::Result<()> {
            let gate = lock_writer_gate(db.cache(), "test.hold_cache_gate");
            let writer = scope.spawn(|| -> eyre::Result<()> {
                writer_spawned.wait();
                let write = || {
                    entered_closure.store(true, Ordering::SeqCst);
                    Ok(())
                };
                match method {
                    CacheWriteMethod::Plain => db.update_cache(|_| write())?,
                    CacheWriteMethod::Eyre => db.update_cache_eyre(|_| write()),
                    CacheWriteMethod::EyreAt => {
                        db.update_cache_eyre_at("test.gated_cache_writer", |_| write())
                    }
                }
            });

            writer_spawned.wait();
            thread::sleep(Duration::from_millis(50));
            let entered_while_locked = entered_closure.load(Ordering::SeqCst);
            drop(gate);
            writer.join().expect("cache writer thread panicked")?;
            assert!(!entered_while_locked, "cache writer bypassed its gate");
            assert!(entered_closure.load(Ordering::SeqCst));
            Ok(())
        })
    }

    /// Two overlapping `update_eyre` writers must be mutually exclusive.
    ///
    /// Overlap is guaranteed: the first writer signals from *inside* its write
    /// closure and the second writer starts only after that signal, so the gate
    /// is provably contended. Exclusion is asserted structurally via an
    /// occupancy counter rather than wall-clock arithmetic.
    ///
    /// Exclusion alone does not attribute the serialization to the gate —
    /// libmdbx enforces it too, after the loser pays the 250 ms Busy sleep.
    /// `writer_gate_blocks_txn_start_so_libmdbx_never_sees_a_busy_writer`
    /// covers that half.
    #[test]
    fn writer_gate_serializes_overlapping_writers_without_busy_floor() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            tmp.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        let db = Arc::new(db);
        let first_writer_in_tx = Arc::new(Barrier::new(2));
        let occupancy = Arc::new(AtomicUsize::new(0));
        let max_occupancy = Arc::new(AtomicUsize::new(0));
        let hold = Duration::from_millis(10);

        let enter = |occupancy: &AtomicUsize, max_occupancy: &AtomicUsize| {
            let now = occupancy.fetch_add(1, Ordering::SeqCst) + 1;
            max_occupancy.fetch_max(now, Ordering::SeqCst);
        };

        let mut joins = Vec::new();
        for i in 0..2 {
            let db = Arc::clone(&db);
            let first_writer_in_tx = Arc::clone(&first_writer_in_tx);
            let occupancy = Arc::clone(&occupancy);
            let max_occupancy = Arc::clone(&max_occupancy);
            joins.push(thread::spawn(move || {
                if i == 0 {
                    db.update_eyre_at("test.concurrent_writer", |_tx| {
                        enter(&occupancy, &max_occupancy);
                        first_writer_in_tx.wait();
                        thread::sleep(hold);
                        occupancy.fetch_sub(1, Ordering::SeqCst);
                        Ok(())
                    })
                    .unwrap();
                } else {
                    first_writer_in_tx.wait();
                    db.update_eyre_at("test.concurrent_writer", |_tx| {
                        enter(&occupancy, &max_occupancy);
                        occupancy.fetch_sub(1, Ordering::SeqCst);
                        Ok(())
                    })
                    .unwrap();
                }
            }));
        }

        for j in joins {
            j.join().expect("writer thread panicked");
        }

        // Occupancy alone proves serialization; a wall-clock bound on gate wait
        // is load-sensitive under CI and is not required.
        assert_eq!(
            max_occupancy.load(Ordering::SeqCst),
            1,
            "two writers were inside their write closures at once; gate failed to serialize"
        );
    }

    /// A writer must park on the gate *before* `begin_rw_txn`, so libmdbx never
    /// sees two concurrent writers and the 250 ms Busy retry is unreachable.
    ///
    /// Asserted as a negative under a held gate rather than as a duration
    /// bound: the contended writer must not have entered its closure while the
    /// gate is held. A slow or loaded machine only delays that thread further,
    /// so load cannot turn a passing run into a failing one — only an actual
    /// regression (a writer reaching libmdbx while another writer is open) can.
    #[test]
    fn writer_gate_blocks_txn_start_so_libmdbx_never_sees_a_busy_writer() {
        let tmp = irys_testing_utils::utils::TempDirBuilder::new().build();
        let db = open_or_create_db(
            tmp.path(),
            ConsensusTables::ALL,
            DatabaseArguments::irys_testing().unwrap(),
        )
        .unwrap();
        let db = Arc::new(db);
        let writer_spawned = Arc::new(Barrier::new(2));
        let entered_closure = Arc::new(AtomicBool::new(false));

        let gate = lock_writer_gate(&db, "test.hold_gate");

        let writer = thread::spawn({
            let db = Arc::clone(&db);
            let writer_spawned = Arc::clone(&writer_spawned);
            let entered_closure = Arc::clone(&entered_closure);
            move || {
                writer_spawned.wait();
                db.update_eyre_at("test.gated_writer", |_tx| {
                    entered_closure.store(true, Ordering::SeqCst);
                    Ok(())
                })
                .unwrap();
            }
        });

        // The writer is running and can only be inside `lock_writer_gate`.
        writer_spawned.wait();
        thread::sleep(Duration::from_millis(50));
        assert!(
            !entered_closure.load(Ordering::SeqCst),
            "writer opened a txn while the gate was held; it would reach libmdbx contended and pay the Busy sleep"
        );

        drop(gate);
        writer.join().expect("writer thread panicked");
        assert!(
            entered_closure.load(Ordering::SeqCst),
            "writer never ran after the gate was released"
        );
    }
}
