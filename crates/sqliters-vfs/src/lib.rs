//! Virtual File System (`sqlite3_vfs`, `sqlite3_file`, and protocol-safe `WalShm`) ported from
//! `sqlite/src/os.h`, `sqlite/src/os.c`, `sqlite/src/os_unix.c`, `sqlite/src/os_win.c`,
//! `sqlite/src/wal.c`, and `sqlite/src/memdb.c` for SQLite 3.54.1.
#![deny(unsafe_code, unsafe_op_in_unsafe_fn)]

mod sys {
    pub(crate) mod localtime;
    #[cfg(target_os = "macos")]
    pub(crate) mod macos;
    #[cfg(unix)]
    pub(crate) mod syscall;
    #[cfg(unix)]
    pub(crate) mod unix;
    #[cfg(windows)]
    pub(crate) mod windows;
}

pub use sqliters_types::prng;
pub mod shm;
mod registry;
pub use registry::{vfs_find, vfs_list, vfs_register, vfs_replace, vfs_unregister};

#[cfg(unix)]
pub use sys::syscall::{
    SyscallHook, next_system_call, set_system_call, system_call_exists,
};

pub use sys::localtime::local_time_parts;
/// `-DSQLITE_NO_SYNC=1` (os_unix.c `full_fsync()`): the process syncs nothing and only `fstat()`s.
#[cfg(unix)]
pub use sys::unix::set_no_sync;
/// POSIX signal and `poll`/`inotify` helpers for `sqlite3_rsync`.
#[cfg(unix)]
pub use sys::unix::{
    RsyncWalWatcher, rsync_ignore_ctrl_c, rsync_ignore_sigpipe, rsync_install_stop_signals,
    rsync_poll_flood, rsync_restore_default_signals, rsync_stop_requested,
};
/// `seekAndRead()`'s `osPread64()` (os_unix.c:3697): the `SQLITE_DEBUG` check of unixWrite
/// reads the change counter through the system-call table; the harness, which emulates that
/// check, asks here whether a test made the call fail (the result is ignored there).
#[cfg(unix)]
pub fn debug_counter_read_syscall() {
    let _ = sys::syscall::fails(sys::syscall::Sys::Pread64);
}
/// `osGetcwd()` of `unixFullPathname()` (os_unix.c:7060): whether a test made it fail. The Tcl
/// harness resolves a relative name against its own working directory, which stands for the
/// process's, and asks here where C's `unixFullPathname()` would call `getcwd()`.
#[cfg(unix)]
pub fn getcwd_fails() -> bool {
    sys::syscall::fails(sys::syscall::Sys::Getcwd).is_some()
}
#[cfg(unix)]
mod fetch;
/// `ext/misc/appendvfs.c`
#[cfg(feature = "appendvfs")]
pub mod appendvfs;
#[cfg(feature = "cksumvfs")]
pub mod cksumvfs;
/// `src/os_kv.c` (`SQLITE_OS_KV_OPTIONAL`)
#[cfg(feature = "kvvfs")]
pub mod kvvfs;
/// `ext/misc/vfstrace.c` (`SQLITE_ENABLE_VFSTRACE`)
#[cfg(feature = "vfstrace")]
pub mod vfstrace;
/// `src/test_multiplex.c` (`SQLITE_ENABLE_MULTIPLEX`)
#[cfg(feature = "multiplex-code")]
pub mod multiplex;
#[cfg(feature = "rbu-code")]
pub mod rbu_vfs;

use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering as AtomicOrdering};
#[cfg(all(unix, feature = "setlk-timeout"))]
use std::sync::atomic::AtomicU32;
#[cfg(windows)]
use std::sync::atomic::AtomicI64;
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sqliters_types::{ErrorCode, LockGeometry, Result, SqliteError, extended};

pub use shm::{
    CheckpointMode, CheckpointTxnGuard, CkptRecoveryGuard, HASHTABLE_HASH_PRIME, HASHTABLE_NPAGE,
    HASHTABLE_NPAGE_ONE, HASHTABLE_NSLOT, InitRecoveryGuard, MapView, OwnedInitWriteGuard,
    OwnedWalReadGuard, OwnedWriterTxnGuard, READMARK_NOT_USED, ReadonlyHeaderProbe,
    RecoveryTxnGuard, SHM_CHUNK_SIZE, ShmChunk, ShmDmsState, ShmError, ShmLockKind, ShmOpenOptions,
    WAL_CKPT_BACKFILL_ATTEMPTED_OFFSET, WAL_CKPT_INFO_OFFSET, WAL_CKPT_LOCK,
    WAL_CKPT_LOCK_ARRAY_OFFSET, WAL_CKPT_NBACKFILL_OFFSET, WAL_CKPT_READMARK_OFFSET,
    WAL_CKPT_RESERVED_OFFSET, WAL_LOCK_LEN, WAL_LOCK_OFFSET, WAL_NREADER, WAL_READ_LOCK_BASE,
    WAL_RECOVER_LOCK, WAL_SHM_DMS_OFFSET, WAL_SHM_NLOCK, WAL_WRITE_LOCK, WALINDEX_HDR_COPY_LEN,
    WALINDEX_HDR_COPY1_OFFSET, WALINDEX_HDR_COPY2_OFFSET, WALINDEX_HDR_TOTAL_SIZE,
    WALINDEX_MAX_VERSION, WalChecksumEndian, WalCkptGuard, WalCkptInfoSnapshot, WalIndexHeaderData,
    WalLockMode, WalLockState, WalReadGuard, WalShm, WalShmOps, WalWriteGuard,
    checked_region_byte_range, shm_barrier, wal_checksum_bytes, wal_checksum_with_endian,
    wal_frame_page, wal_hash_slot, wal_lock_byte_offset, wal_read_lock_slot,
};

/// Device characteristic bits for atomic writes (`SQLITE_IOCAP_ATOMIC*`, `sqlite.h.in`).
pub const IOCAP_ATOMIC: u32 = 0x0000_0001;
pub const IOCAP_ATOMIC512: u32 = 0x0000_0002;
pub const IOCAP_ATOMIC1K: u32 = 0x0000_0004;
pub const IOCAP_ATOMIC2K: u32 = 0x0000_0008;
pub const IOCAP_ATOMIC4K: u32 = 0x0000_0010;
pub const IOCAP_ATOMIC8K: u32 = 0x0000_0020;
pub const IOCAP_ATOMIC16K: u32 = 0x0000_0040;
pub const IOCAP_ATOMIC32K: u32 = 0x0000_0080;
pub const IOCAP_ATOMIC64K: u32 = 0x0000_0100;
/// Appended bytes are written before the file size grows (`SQLITE_IOCAP_SAFE_APPEND`).
pub const IOCAP_SAFE_APPEND: u32 = 0x0000_0200;
/// Device characteristic bit indicating writes occur sequentially (`SQLITE_IOCAP_SEQUENTIAL`).
pub const IOCAP_SEQUENTIAL: u32 = 0x0000_0400;
/// Device characteristic bit indicating power-safe overwrites (`SQLITE_IOCAP_POWERSAFE_OVERWRITE`).
pub const IOCAP_POWERSAFE_OVERWRITE: u32 = 0x0000_1000;
/// `SQLITE_IOCAP_BATCH_ATOMIC`: filesystem supports F2FS-style batch atomic commits.
pub const IOCAP_BATCH_ATOMIC: u32 = 0x0000_4000;
/// `SQLITE_IOCAP_SUBPAGE_READ`: a read of less than a page is fine (`sqlite3PagerDirectReadOk`).
pub const IOCAP_SUBPAGE_READ: u32 = 0x0000_8000;
/// `SQLITE_IOCAP_IMMUTABLE`: the file cannot change while open.
pub const IOCAP_IMMUTABLE: u32 = 0x0000_2000;
/// Device characteristic bit for files that cannot be unlinked while open.
pub const IOCAP_UNDELETABLE_WHEN_OPEN: u32 = 0x0000_0800;

/// SQLite Julian Day millisecond offset for `1970-01-01 00:00:00 UTC`.
/// `SQLITE_MAX_MMAP_SIZE` (sqliteInt.h:1135): 64GiB on 64-bit Linux; the default of
/// `sqlite3GlobalConfig.mxMmap`, which `SQLITE_FCNTL_MMAP_SIZE` clamps to (os_unix.c:4232).
pub const SQLITE_MAX_MMAP_SIZE: i64 = 0x10_0000_0000;

pub const UNIX_EPOCH_JD_MS: i64 = 210_866_760_000_000;

/// File lock states matching `NO_LOCK..EXCLUSIVE_LOCK` in `sqlite/src/os.h`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
#[repr(u8)]
pub enum LockLevel {
    #[default]
    NoLock = 0,
    Shared = 1,
    Reserved = 2,
    Pending = 3,
    Exclusive = 4,
}

impl LockLevel {
    /// Lowercase SQLite diagnostic lock name (`PRAGMA lock_status` in `sqlite/src/pragma.c`).
    pub const fn as_diagnostic_str(self) -> &'static str {
        match self {
            Self::NoLock => "unlocked",
            Self::Shared => "shared",
            Self::Reserved => "reserved",
            Self::Pending => "pending",
            Self::Exclusive => "exclusive",
        }
    }
}

/// Flags passed to [`Vfs::open`] (`SQLITE_OPEN_*` in `sqlite/src/sqlite.h.in` lines 603-629).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OpenFlags(pub u32);

impl OpenFlags {
    pub const READONLY: Self = Self(0x0000_0001);
    pub const READWRITE: Self = Self(0x0000_0002);
    pub const CREATE: Self = Self(0x0000_0004);
    pub const DELETEONCLOSE: Self = Self(0x0000_0008);
    pub const EXCLUSIVE: Self = Self(0x0000_0010);
    pub const AUTOPROXY: Self = Self(0x0000_0020);
    pub const URI: Self = Self(0x0000_0040);
    pub const MEMORY: Self = Self(0x0000_0080);
    pub const MAIN_DB: Self = Self(0x0000_0100);
    pub const TEMP_DB: Self = Self(0x0000_0200);
    pub const TRANSIENT_DB: Self = Self(0x0000_0400);
    pub const MAIN_JOURNAL: Self = Self(0x0000_0800);
    pub const TEMP_JOURNAL: Self = Self(0x0000_1000);
    pub const SUBJOURNAL: Self = Self(0x0000_2000);
    pub const SUPER_JOURNAL: Self = Self(0x0000_4000);
    /// Legacy alias for [`Self::SUPER_JOURNAL`] (`SQLITE_OPEN_MASTER_JOURNAL` in `sqlite.h.in:628`).
    pub const MASTER_JOURNAL: Self = Self::SUPER_JOURNAL;
    pub const NOMUTEX: Self = Self(0x0000_8000);
    pub const FULLMUTEX: Self = Self(0x0001_0000);
    pub const SHAREDCACHE: Self = Self(0x0002_0000);
    pub const PRIVATECACHE: Self = Self(0x0004_0000);
    pub const WAL: Self = Self(0x0008_0000);
    pub const NOFOLLOW: Self = Self(0x0100_0000);
    pub const EXRESCODE: Self = Self(0x0200_0000);

    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    #[inline]
    pub const fn is_readonly(self) -> bool {
        self.contains(Self::READONLY) && !self.contains(Self::READWRITE)
    }

    #[inline]
    pub const fn is_main_journal(self) -> bool {
        self.contains(Self::MAIN_JOURNAL)
    }

    #[inline]
    pub const fn is_super_journal(self) -> bool {
        self.contains(Self::SUPER_JOURNAL)
    }

    #[inline]
    pub const fn is_wal(self) -> bool {
        self.contains(Self::WAL)
    }

    /// Returns whether opening with `self` requires a one-shot parent-directory sync on the first
    /// [`VfsFile::sync`] call (`isNewJrnl` / `UNIXFILE_DIRSYNC` in `sqlite/src/os_unix.c:6557-6561`).
    #[inline]
    pub const fn requires_initial_dir_sync(self) -> bool {
        !self.is_readonly()
            && !self.contains(Self::DELETEONCLOSE)
            && self.contains(Self::CREATE)
            && (self.contains(Self::MAIN_JOURNAL)
                || self.contains(Self::SUPER_JOURNAL)
                || self.contains(Self::WAL))
    }
}

impl std::ops::BitOr for OpenFlags {
    type Output = Self;
    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

/// Flags for [`VfsFile::sync`] (`SQLITE_SYNC_*`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SyncFlags {
    Normal,
    Full,
    DataOnly,
    /// SQLITE_SYNC_FULL | SQLITE_SYNC_DATAONLY (0x13).
    FullDataOnly,
}

/// An `xFetch` result. Dropping it returns exactly one reference to its VFS.
/// The byte copy is immutable; the lease controls the underlying mapping's
/// lifetime independently of the caller's use of that copy.
pub struct FetchPage {
    data: Vec<u8>,
    _lease: Box<dyn Send + Sync>,
}

impl FetchPage {
    pub fn new(data: Vec<u8>, lease: Box<dyn Send + Sync>) -> Self {
        Self { data, _lease: lease }
    }

    pub fn data(&self) -> &[u8] {
        &self.data
    }
}

/// Read access to a pinned file range. No reference into mapped memory
/// escapes the VFS. Dropping the range releases its xFetch reference.
#[doc(hidden)]
pub struct FetchRange(FetchRangeSource);

enum FetchRangeSource {
    Bytes(FetchPage),
    #[cfg(unix)]
    Unix(fetch::RangeLease),
    // Release the fetch lease before the last reference can close the original descriptor.
    #[cfg(target_os = "linux")]
    KernelCopy(fetch::RangeLease, Arc<OsFile>),
}

impl FetchRange {
    /// A worker may return to buffered reads when the Linux kernel could not
    /// copy a named mapping. Bounds and lifecycle errors still propagate.
    #[doc(hidden)]
    pub fn can_buffer_after_copy_error(&self, error: &SqliteError) -> bool {
        #[cfg(target_os = "linux")]
        {
            matches!(&self.0, FetchRangeSource::KernelCopy(..))
                && matches!(error.extended_code, extended::SQLITE_IOERR_READ | extended::SQLITE_IOERR_SHORT_READ)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = error;
            false
        }
    }

    #[doc(hidden)]
    pub fn from_page(page: FetchPage) -> Self {
        Self(FetchRangeSource::Bytes(page))
    }

    #[doc(hidden)]
    pub fn copy_into(&self, offset: usize, output: &mut [u8]) -> Result<()> {
        match &self.0 {
            FetchRangeSource::Bytes(page) => {
                let input = page.data().get(offset..).and_then(|input| input.get(..output.len()))
                    .ok_or_else(|| SqliteError::misuse("fetch range out of bounds"))?;
                output.copy_from_slice(input);
                Ok(())
            }
            #[cfg(unix)]
            FetchRangeSource::Unix(range) => range.copy_into(offset, output),
            #[cfg(target_os = "linux")]
            FetchRangeSource::KernelCopy(range, owner) => {
                owner.ensure_file_open()?;
                range.copy_through_kernel(offset, output)
            }
        }
    }
}

/// Open file handle corresponding to `sqlite3_file` / `sqlite3_io_methods`.
pub trait VfsFile: Send + Sync {
    /// Reads up to `buf.len()` bytes starting at `offset`.
    ///
    /// Following SQLite's `unixRead` (`os_unix.c`), if fewer than `buf.len()` bytes
    /// exist before EOF, the unread tail `buf[n..]` MUST be zero-filled and `Ok(n)` returned.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize>;

    /// Writes all bytes of `buf` at `offset` (`xWrite`).
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()>;

    /// Returns `true` when this backend implements native scatter-gather vectored writes
    /// (`pwritev`) directly to the OS file without wrapper-level per-write observation.
    fn supports_vectored_write(&self) -> bool {
        false
    }

    /// Writes multiple contiguous slices starting at `offset` (default: sequential `write_at`).
    fn write_vectored_at(&self, bufs: &[&[u8]], mut offset: u64) -> Result<()> {
        for buf in bufs {
            self.write_at(buf, offset)?;
            offset = offset.saturating_add(buf.len() as u64);
        }
        Ok(())
    }

    /// Truncates (or extends) the file to `size` bytes (`xTruncate`).
    fn truncate(&self, size: u64) -> Result<()>;

    /// SQLITE_FCNTL_SYNC. Notifies the VFS before a database sync, including
    /// when synchronous=OFF omits xSync. Multi-database commits may supply
    /// the super-journal path. Unsupported backends return SQLITE_NOTFOUND.
    fn notify_sync(&self, _super_journal: Option<&Path>) -> Result<()> {
        Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))
    }

    /// SQLITE_FCNTL_COMMIT_PHASETWO. Notifies the database VFS after commit
    /// finalization and before unlocking. Unsupported backends return SQLITE_NOTFOUND.
    fn notify_commit_phase_two(&self) -> Result<()> {
        Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))
    }

    /// `SQLITE_FCNTL_BEGIN_ATOMIC_WRITE` (`pager.c:6743`, `os_unix.c:4165`).
    fn begin_atomic_write(&self) -> Result<()> {
        Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))
    }

    /// `SQLITE_FCNTL_COMMIT_ATOMIC_WRITE` (`pager.c:6754`, `os_unix.c:4169`).
    fn commit_atomic_write(&self) -> Result<()> {
        Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))
    }

    /// `SQLITE_FCNTL_ROLLBACK_ATOMIC_WRITE` (`pager.c:6757`, `os_unix.c:4173`).
    fn rollback_atomic_write(&self) -> Result<()> {
        Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))
    }

    /// `SQLITE_FCNTL_NULL_IO` (`os_unix.c:4179-4183`, trunk `fe0b2bc`): closes the underlying
    /// OS file descriptor while keeping the handle open until `xClose`.
    fn null_io(&self) -> Result<()> {
        Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))
    }

    /// `sqlite3JournalCreate` (`memjournal.c:399-424`): materializes an in-memory rollback
    /// journal onto disk. No-op for regular files.
    fn journal_create(&self) -> Result<()> {
        Ok(())
    }

    /// `sqlite3JournalIsInMemory` (`memjournal.c:432`): whether this journal handle currently
    /// resides only in heap memory.
    fn is_in_memory_journal(&self) -> bool {
        false
    }

    /// SQLITE_FCNTL_PERSIST_WAL. A negative mode queries the current
    /// per-handle flag, and a nonnegative mode updates it. None indicates
    /// that this VFS leaves ownership of the setting to the pager.
    fn persist_wal_mode(&self, _mode: &mut i32) -> Option<Result<()>> {
        None
    }

    /// SQLITE_FCNTL_POWERSAFE_OVERWRITE. A negative mode queries the per-handle flag, a
    /// nonnegative mode updates it. None: the VFS has no such setting.
    fn powersafe_overwrite_mode(&self, _mode: &mut i32) -> Option<Result<()>> {
        None
    }

    /// SQLITE_FCNTL_HAS_MOVED. Checks whether the open file's pathname
    /// still refers to the original file.
    fn has_moved(&self) -> Result<bool> {
        Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))
    }

    /// SQLITE_FCNTL_VFSNAME: the names of the stack of VFSes the file was opened through
    /// ("quota/unix"), or `None` (SQLITE_NOTFOUND) when the file does not answer it.
    fn vfs_name_stack(&self) -> Option<String> {
        None
    }

    /// SQLITE_FCNTL_TEMPFILENAME: the name of a new temporary file of this file's VFS, or
    /// `None` (SQLITE_NOTFOUND) when the VFS does not answer the file control.
    fn temp_filename(&self) -> Option<String> {
        None
    }

    /// [`Self::write_at`] for a caller that lends its connection to the VFS callbacks the write
    /// runs (Y-13 S4: C's `xWrite` of a test VFS runs SQL on `db` under the recursive
    /// `db->mutex`). A file without callbacks ignores `lent`.
    fn write_at_lent(&self, buf: &[u8], offset: u64, _lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        self.write_at(buf, offset)
    }

    /// [`Self::truncate`] with the connection lent (see [`Self::write_at_lent`]).
    fn truncate_lent(&self, size: u64, _lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        self.truncate(size)
    }

    /// [`Self::sync`] with the connection lent (see [`Self::write_at_lent`]).
    fn sync_lent(&self, flags: SyncFlags, _lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        self.sync(flags)
    }

    /// [`Self::size_hint`] with the connection lent (see [`Self::write_at_lent`]).
    fn size_hint_lent(&self, size: u64, _lent: &mut dyn sqliters_types::LentSql) -> Result<()> {
        self.size_hint(size)
    }

    /// Flushes OS buffers to persistent storage (`xSync`).
    fn sync(&self, flags: SyncFlags) -> Result<()>;

    /// The file part of [`Self::sync`] (`full_fsync`): unixSync checks its result (and the test
    /// fixture's `SimulateIOError( rc=1 )`) before it syncs the directory (os_unix.c:3929-3975).
    #[doc(hidden)]
    fn sync_file_only(&self, flags: SyncFlags) -> Result<()> {
        self.sync(flags)
    }

    /// The directory part of [`Self::sync`]: the one-shot `UNIXFILE_DIRSYNC` sync of the parent
    /// directory (os_unix.c:3961-3978). A no-op where [`Self::sync_file_only`] did everything.
    #[doc(hidden)]
    fn sync_dir_if_pending(&self) -> Result<()> {
        Ok(())
    }

    /// Returns the current file size in bytes (`xFileSize`).
    fn file_size(&self) -> Result<u64>;

    /// Reads the file size for an optional operation that can proceed without it.
    #[doc(hidden)]
    fn best_effort_file_size(&self) -> Result<u64> {
        self.file_size()
    }

    /// Upgrades the file lock to `level` (`xLock`).
    fn lock(&self, level: LockLevel) -> Result<()>;

    /// Tries the native SHARED-to-EXCLUSIVE lock for a read-only WAL exit.
    /// `shm` is the open WAL-index session attached to this file. VFS implementations
    /// without this capability retain their ordinary read-only behavior.
    #[doc(hidden)]
    fn lock_readonly_wal_exclusive(&self, _shm: &WalShm) -> Option<Result<()>> {
        None
    }

    /// Downgrades the file lock to `level` (`xUnlock`, where `level <= Shared`).
    fn unlock(&self, level: LockLevel) -> Result<()>;

    /// Checks whether any handle (in this process or another process) holds a `RESERVED`,
    /// `PENDING`, or `EXCLUSIVE` lock on this database file (`xCheckReservedLock`).
    fn check_reserved_lock(&self) -> Result<bool> {
        Ok(self.lock_level() >= LockLevel::Reserved)
    }

    /// Returns the current lock level held by this file handle.
    fn lock_level(&self) -> LockLevel;

    /// Queries lock state for `SQLITE_FCNTL_LOCKSTATE` / `PRAGMA lock_status`:
    /// returns `Ok(None)` when the VFS does not implement diagnostic lock reporting (matching
    /// `memdb`'s `SQLITE_NOTFOUND` -> `"unknown"`), `Ok(Some(level))` on OS files, or `Err` on
    /// closed/faulted handles.
    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        Ok(Some(self.lock_level()))
    }

    /// SQLITE_FCNTL_MMAP_SIZE. Return the previous limit; a negative argument
    /// only queries it. None means SQLITE_NOTFOUND for this VFS.
    fn mmap_size(&self, _new_limit: i64) -> Result<Option<i64>> {
        Ok(None)
    }

    /// SQLITE_FCNTL_CHUNK_SIZE for an explicitly mapped sorter file.
    #[doc(hidden)]
    fn set_chunk_size(&self, _size: u32) -> Result<()> {
        Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))
    }

    /// `xFileControl` for an operation whose argument is an `int *` that a VFS shim answers
    /// (the `MULTIPLEX_CTRL_*` operations of `test_multiplex.c`). `None` is SQLITE_NOTFOUND:
    /// the file does not know the operation.
    fn file_control_int(&self, _op: i32, _arg: &mut i32) -> Option<Result<()>> {
        None
    }

    /// SQLITE_FCNTL_SIZE_HINT. A backend may use it to prepare for upcoming writes.
    fn size_hint(&self, _size: u64) -> Result<()> {
        Ok(())
    }

    /// `SQLITE_FCNTL_PRAGMA`. A returned string supplies the column name and row.
    /// `Ok(None)` delegates to SQLite's ordinary pragma handling.
    fn pragma_file_control(&self, _name: &str, _value: Option<&str>) -> Result<Option<String>> {
        Ok(None)
    }

    /// Whether the file exposes the optional xFetch and xUnfetch methods.
    /// `pMethods->iVersion` of the file's `sqlite3_io_methods`: 1 has no shared memory, 2 no
    /// `xFetch` / `xUnfetch`.
    fn io_methods_version(&self) -> i32 {
        3
    }

    fn supports_fetch(&self) -> bool {
        false
    }

    /// `xFetch`: a read-only page and a lease that is released when the page is
    /// dropped. The owned bytes keep mapped memory out of the safe pager API.
    fn fetch(&self, _offset: u64, _amount: usize) -> Result<Option<FetchPage>> {
        Ok(None)
    }

    /// Whether this handle supports long-lived ranges for a sorter.
    #[doc(hidden)]
    fn supports_fetch_range(&self) -> bool {
        self.supports_fetch()
    }

    /// Pin a range for a sorter reader. The default adapts existing xFetch
    /// implementations. The OS VFS avoids copying the entire mapped file.
    #[doc(hidden)]
    fn fetch_range(&self, offset: u64, amount: usize) -> Result<Option<FetchRange>> {
        self.fetch(offset, amount).map(|page| page.map(FetchRange::from_page))
    }

    /// Sorter-specific range support. The default preserves existing custom VFS hooks.
    #[doc(hidden)]
    fn supports_sorter_range(&self) -> bool {
        self.supports_fetch_range()
    }

    #[doc(hidden)]
    fn set_sorter_chunk_size(&self, size: u32) -> Result<()> {
        self.set_chunk_size(size)
    }

    /// A sorter may retain its already-open VFS handle with the range.
    #[doc(hidden)]
    fn fetch_sorter_range(self: Arc<Self>, offset: u64, amount: usize) -> Result<Option<FetchRange>> {
        self.fetch_range(offset, amount)
    }

    /// Retain a range for a sorter batch running on a worker thread.
    #[doc(hidden)]
    fn fetch_worker_sorter_range(self: Arc<Self>, offset: u64, amount: usize) -> Result<Option<FetchRange>> {
        if self.supports_fetch_range() {
            self.fetch_range(offset, amount)
        } else {
            Ok(None)
        }
    }

    /// True when `[offset, offset + len)` is entirely covered by an active memory mapping so
    /// `read_at` returns from the mapping without invoking `seekAndRead` (`os_unix.c:3556-3559`).
    #[doc(hidden)]
    fn read_is_fully_mapped(&self, _offset: u64, _len: usize) -> bool {
        false
    }

    /// `xUnfetch(fd, 0, NULL)`: invalidate the mapping after all leases return.
    fn unfetch_all(&self) -> Result<()> {
        Ok(())
    }

    /// Explicitly releases locks, closes (or defers closing under active POSIX locks) the
    /// underlying OS handle, applies `DELETEONCLOSE`, and surfaces any unlock/close/unlink error
    /// (`xClose`). `Drop` serves only as the final safety net.
    fn close(&mut self) -> Result<()> {
        self.unlock(LockLevel::NoLock)
    }

    /// Opens a WAL-index (`-shm`) session bound to this open `.db` file handle's verified
    /// physical identity.
    fn open_wal_shm(&self) -> Result<WalShm> {
        self.open_wal_shm_with_options(ShmOpenOptions::default())
    }

    /// Opens a WAL-index (`-shm`) session bound to this open `.db` handle with [`ShmOpenOptions`].
    fn open_wal_shm_with_options(&self, _options: ShmOpenOptions) -> Result<WalShm> {
        Err(SqliteError::with_extended(
            extended::SQLITE_IOERR_SHMOPEN,
            "VFS file handle does not support WAL shared memory",
        ))
    }

    /// Returns whether this file handle implements WAL shared-memory primitives (`sqlite3PagerWalSupported`).
    fn supports_wal_shm(&self) -> bool {
        false
    }

    /// Returns device characteristics bitmask (`xDeviceCharacteristics`, default `0`).
    fn device_characteristics(&self) -> u32 {
        0
    }

    /// Returns device sector size in bytes (`xSectorSize`, default 4096).
    fn sector_size(&self) -> u32 {
        4096
    }

    /// Whether this handle was opened read-only.
    fn is_readonly(&self) -> bool;

    /// `SQLITE_FCNTL_FILESTAT` (`os_unix.c:4300-4357`, `SQLITE_ENABLE_FILESTAT`): returns a JSON
    /// diagnostic description of the open file handle, or `None` (`SQLITE_NOTFOUND`).
    #[cfg(feature = "filestat")]
    fn filestat(&self) -> Option<String> {
        None
    }

    /// `SQLITE_FCNTL_RBU` (`sqlite3rbu.c:5170`): attaches an RBU handle to the bottom-most RBU VFS
    /// file in the stack (`SQLITE_NOTFOUND` when no RBU VFS is present).
    #[cfg(feature = "rbu-code")]
    fn file_control_rbu(&self, _bridge: &Arc<rbu_vfs::RbuVfsBridge>) -> Result<()> {
        Err(SqliteError::new(
            ErrorCode::NotFound,
            ErrorCode::NotFound.as_str(),
        ))
    }

    /// `SQLITE_FCNTL_RBUCNT` (`sqlite3rbu.c:5196`): counts RBU VFS layers on the RBU source DB
    /// and disables EXCLUSIVE locks on its handle. Always falls through to `SQLITE_NOTFOUND`.
    #[cfg(feature = "rbu-code")]
    fn file_control_rbucnt(&self, _bridge: &Arc<rbu_vfs::RbuVfsBridge>) -> Result<()> {
        Err(SqliteError::new(
            ErrorCode::NotFound,
            ErrorCode::NotFound.as_str(),
        ))
    }

    /// `SQLITE_FCNTL_ZIPVFS` (`sqlite3rbu.c:5182`): probes for a zipvfs layer below RBU.
    #[cfg(feature = "rbu-code")]
    fn file_control_zipvfs(&self) -> Result<()> {
        Err(SqliteError::new(
            ErrorCode::NotFound,
            ErrorCode::NotFound.as_str(),
        ))
    }

    /// A file that wraps another one (the `sqlite3_io_methods` interposer of
    /// `ext/recover/sqlite3recover.c`, which swaps `pFd->pMethods`) gives the wrapped file
    /// back here, removing the wrapper (`recoverUninstallWrapper`). A file that wraps nothing
    /// returns `None`.
    fn take_wrapped(&mut self) -> Option<Box<dyn VfsFile>> {
        None
    }
}

/// Operating system VFS interface corresponding to `sqlite3_vfs`.
pub trait Vfs: Send + Sync {
    /// Name of this VFS (e.g. `"unix"`, `"win32"`, or `"memdb"`).
    fn name(&self) -> &str;

    /// SQLite's URI-selected `memdb` VFS uses an in-memory rollback journal by default.
    fn is_sqlite_memdb(&self) -> bool {
        false
    }

    /// Whether a path can be selected for temporary database files.
    fn temporary_directory_writable(&self, _path: &Path) -> bool {
        false
    }

    /// Byte-range lock geometry configured for this VFS (`LockGeometry::PRODUCTION` by default).
    fn lock_geometry(&self) -> LockGeometry {
        LockGeometry::PRODUCTION
    }

    /// `sqlite3_vfs.mxPathname`: the longest full path name the VFS accepts (os_unix.c
    /// MAX_PATHNAME, 512).
    fn max_pathname(&self) -> usize {
        512
    }

    /// Opens a file at `path` (or creates a temporary/anonymous file if `path` is `None`).
    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>>;

    /// Deletes a file at `path` (`xDelete`). If the file does not exist, returns `Ok(())`.
    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()>;

    /// Deletes an owned file. A native VFS reports `SQLITE_IOERR_DELETE_NOENT`
    /// if the file is already absent. Custom VFS implementations may use their
    /// ordinary `delete` behavior.
    #[doc(hidden)]
    fn delete_existing(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.delete(path, sync_dir)
    }

    /// Checks whether `path` exists (`xAccess`).
    fn exists(&self, path: &Path) -> Result<bool>;

    /// Resolves `path` into a canonical or absolute pathname (`xFullPathname`).
    fn full_pathname(&self, path: &Path) -> Result<PathBuf>;

    /// Fills `buf` with high-quality pseudo-random bytes (`xRandomness`).
    fn randomness(&self, buf: &mut [u8]) {
        fill_random_bytes(buf);
    }

    /// Sleeps for at least `microseconds` (`xSleep`).
    fn sleep(&self, microseconds: u64) {
        std::thread::sleep(Duration::from_micros(microseconds));
    }

    /// Current time as Julian Day milliseconds (`xCurrentTimeInt64` in `os_unix.c`).
    /// SQLite epoch offset: Unix epoch `1970-01-01 00:00:00 UTC` = `210_866_760_000_000` JD ms.
    fn current_time_int64(&self) -> i64 {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        UNIX_EPOCH_JD_MS + ms
    }

    /// Current UTC time as Unix epoch milliseconds derived from [`Vfs::current_time_int64`].
    fn current_unix_millis(&self) -> i64 {
        self.current_time_int64() - UNIX_EPOCH_JD_MS
    }
}

// ============================================================================
// Shared in-process lock table helper for 8-slot WAL lock arrays (`0..8`)
// ============================================================================

/// Hasher for the process-local, monotonically assigned `u64` connection ids keying
/// [`InProcessShmLocks::connections`]. The ids are never attacker controlled, so the keyed
/// SipHash of `RandomState` buys nothing here while costing two hash computations on every
/// WAL lock and unlock; a multiplicative (Fibonacci) mix spreads sequential ids across buckets.
#[derive(Default, Clone, Copy)]
struct ConnIdHasher(u64);

impl std::hash::Hasher for ConnIdHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        // Generic fallback (unused for `u64` keys): FNV-1a style byte fold.
        for &b in bytes {
            self.0 = (self.0 ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    #[inline]
    fn write_u64(&mut self, v: u64) {
        self.0 = (self.0 ^ v).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }
}

type ConnIdBuildHasher = std::hash::BuildHasherDefault<ConnIdHasher>;

#[derive(Default)]
struct InProcessShmLocks {
    /// Per-slot state (`0` = unlocked, `-1` = exclusive, `> 0` = shared holder count).
    slots: [i32; WAL_SHM_NLOCK as usize],
    /// Per-connection `(shared_mask, excl_mask)`.
    connections: HashMap<u64, (u16, u16), ConnIdBuildHasher>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalLockAction {
    AcquireOsLock,
    ReuseInProcessShared,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalUnlockAction {
    ReleaseOsLock,
    DecrementInProcessSharedOnly,
}

impl InProcessShmLocks {
    fn register_connection(&mut self, conn_id: u64) {
        self.connections.entry(conn_id).or_insert((0, 0));
    }

    fn precheck_lock(
        &self,
        conn_id: u64,
        lock_idx: u8,
        kind: ShmLockKind,
    ) -> Result<LocalLockAction> {
        if lock_idx >= WAL_SHM_NLOCK {
            return Err(SqliteError::misuse("WAL lock index out of range"));
        }
        let bit = 1u16 << lock_idx;
        let &(shared_mask, excl_mask) = self
            .connections
            .get(&conn_id)
            .ok_or_else(|| SqliteError::misuse("unregistered WAL-index connection"))?;
        if (shared_mask & bit) != 0 || (excl_mask & bit) != 0 {
            return Err(SqliteError::misuse(
                "duplicate or direct shared<->exclusive WAL lock transition on same connection",
            ));
        }

        let slot_state = self.slots[usize::from(lock_idx)];
        match kind {
            ShmLockKind::Shared => {
                if slot_state < 0 {
                    Err(SqliteError::new(
                        ErrorCode::Busy,
                        "WAL lock held exclusively",
                    ))
                } else if slot_state == 0 {
                    Ok(LocalLockAction::AcquireOsLock)
                } else {
                    Ok(LocalLockAction::ReuseInProcessShared)
                }
            }
            ShmLockKind::Exclusive => {
                if slot_state != 0 {
                    Err(SqliteError::new(ErrorCode::Busy, ErrorCode::Busy.as_str()))
                } else {
                    Ok(LocalLockAction::AcquireOsLock)
                }
            }
        }
    }

    fn commit_lock(&mut self, conn_id: u64, lock_idx: u8, kind: ShmLockKind) {
        let bit = 1u16 << lock_idx;
        if let Some((shared_mask, excl_mask)) = self.connections.get_mut(&conn_id) {
            match kind {
                ShmLockKind::Shared => {
                    *shared_mask |= bit;
                    self.slots[usize::from(lock_idx)] += 1;
                }
                ShmLockKind::Exclusive => {
                    *excl_mask |= bit;
                    self.slots[usize::from(lock_idx)] = -1;
                }
            }
        }
    }

    fn precheck_unlock(
        &self,
        conn_id: u64,
        lock_idx: u8,
        kind: ShmLockKind,
    ) -> Result<LocalUnlockAction> {
        if lock_idx >= WAL_SHM_NLOCK {
            return Err(SqliteError::misuse("WAL lock index out of range"));
        }
        let bit = 1u16 << lock_idx;
        let &(shared_mask, excl_mask) = self
            .connections
            .get(&conn_id)
            .ok_or_else(|| SqliteError::misuse("unregistered WAL-index connection"))?;
        let slot_state = self.slots[usize::from(lock_idx)];
        match kind {
            ShmLockKind::Shared => {
                if (shared_mask & bit) == 0 || slot_state < 1 {
                    return Err(SqliteError::misuse(
                        "connection does not hold shared WAL lock",
                    ));
                }
                if slot_state > 1 {
                    Ok(LocalUnlockAction::DecrementInProcessSharedOnly)
                } else {
                    Ok(LocalUnlockAction::ReleaseOsLock)
                }
            }
            ShmLockKind::Exclusive => {
                if (excl_mask & bit) == 0 || slot_state != -1 {
                    return Err(SqliteError::misuse(
                        "connection does not hold exclusive WAL lock",
                    ));
                }
                Ok(LocalUnlockAction::ReleaseOsLock)
            }
        }
    }

    fn commit_unlock(&mut self, conn_id: u64, lock_idx: u8, kind: ShmLockKind) {
        let bit = 1u16 << lock_idx;
        if let Some((shared_mask, excl_mask)) = self.connections.get_mut(&conn_id) {
            match kind {
                ShmLockKind::Shared => {
                    *shared_mask &= !bit;
                    self.slots[usize::from(lock_idx)] -= 1;
                }
                ShmLockKind::Exclusive => {
                    *excl_mask &= !bit;
                    self.slots[usize::from(lock_idx)] = 0;
                }
            }
        }
    }

    fn unregister_connection(&mut self, conn_id: u64) -> usize {
        if let Some((shared_mask, excl_mask)) = self.connections.remove(&conn_id) {
            for idx in 0..(WAL_SHM_NLOCK as usize) {
                let bit = 1u16 << idx;
                if (excl_mask & bit) != 0 && self.slots[idx] == -1 {
                    self.slots[idx] = 0;
                } else if (shared_mask & bit) != 0 && self.slots[idx] > 0 {
                    self.slots[idx] -= 1;
                }
            }
        }
        self.connections.len()
    }
}

// ============================================================================
// In-Memory VFS (`memdb.c` port with full per-handle lock + safe `WalShm`)
// ============================================================================

static NEXT_CONNECTION_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct MemLockState {
    shared_holders: HashSet<u64>,
    writer: Option<(u64, LockLevel)>,
    n_open_handles: usize,
    lock_geometry: Option<LockGeometry>,
}

struct MemShmNodeInner {
    locks: InProcessShmLocks,
    dms_initialized: bool,
    views: Vec<(Arc<MapView>, Arc<MapView>)>,
    allocated_regions: u32,
    regions_per_view: usize,
}

struct MemShmNode {
    inner: Mutex<MemShmNodeInner>,
}

impl MemShmNode {
    fn map_region(&self, region: u32, extend: bool, readonly: bool) -> Result<Option<ShmChunk>> {
        let _ = checked_region_byte_range(region, 1)?;
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned MemShmNode"))?;
        if region >= guard.allocated_regions {
            if !extend {
                return Ok(None);
            }
            if readonly {
                return Err(SqliteError::readonly(
                    "cannot extend read-only in-memory WAL-index",
                ));
            }
            let rpv = guard.regions_per_view as u32;
            let req_regions = ((region + rpv) / rpv) * rpv;
            let req_views = (req_regions / rpv) as usize;
            let view_bytes = guard.regions_per_view * SHM_CHUNK_SIZE;
            while guard.views.len() < req_views {
                let words = Arc::new(shm::mapping::MemRegionWords::new_zeroed(view_bytes)?);
                let rw_view = Arc::new(MapView::from_memory(Arc::clone(&words), true));
                let ro_view = Arc::new(MapView::from_memory(words, false));
                guard.views.push((rw_view, ro_view));
            }
            guard.allocated_regions = req_regions;
        }

        let rpv = guard.regions_per_view;
        let view_idx = (region as usize) / rpv;
        let sub_idx = (region as usize) % rpv;
        let subrange_offset = sub_idx * SHM_CHUNK_SIZE;
        let view = if readonly {
            Arc::clone(&guard.views[view_idx].1)
        } else {
            Arc::clone(&guard.views[view_idx].0)
        };
        drop(guard);

        Ok(Some(ShmChunk::try_new(view, subrange_offset, region)?))
    }

    fn new(min_granularity: usize) -> Self {
        let gran = min_granularity.max(SHM_CHUNK_SIZE);
        let regions_per_view = (gran / SHM_CHUNK_SIZE).max(1);
        Self {
            inner: Mutex::new(MemShmNodeInner {
                locks: InProcessShmLocks::default(),
                dms_initialized: false,
                views: Vec::new(),
                allocated_regions: 0,
                regions_per_view,
            }),
        }
    }
}

struct MemShmSession {
    node: Arc<MemShmNode>,
    entry: Arc<MemEntry>,
    readonly: bool,
}

impl shm::ShmBackend for MemShmSession {
    fn is_readonly(&self) -> bool {
        self.readonly
    }

    fn dms_state(&self) -> ShmDmsState {
        let Ok(guard) = self.node.inner.lock() else {
            return ShmDmsState::ReadonlyCantInit;
        };
        if guard.dms_initialized {
            ShmDmsState::ActiveShared
        } else {
            ShmDmsState::ReadonlyCantInit
        }
    }

    fn ensure_dms_ready(&self) -> Result<()> {
        let mut guard = self
            .node
            .inner
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned MemShmNode"))?;
        if guard.dms_initialized {
            return Ok(());
        }
        if self.readonly {
            return Err(SqliteError::with_extended(
                extended::SQLITE_READONLY_CANTINIT,
                "cannot initialize read-only in-memory WAL-index",
            ));
        }
        guard.dms_initialized = true;
        guard.views.clear();
        guard.allocated_regions = 0;
        Ok(())
    }

    fn lock_slot(&self, connection_id: u64, lock_idx: u8, kind: ShmLockKind) -> Result<()> {
        let mut guard = self
            .node
            .inner
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned MemShmNode"))?;
        let _ = guard.locks.precheck_lock(connection_id, lock_idx, kind)?;
        guard.locks.commit_lock(connection_id, lock_idx, kind);
        Ok(())
    }

    fn unlock_slot(&self, connection_id: u64, lock_idx: u8, kind: ShmLockKind) -> Result<()> {
        let mut guard = self
            .node
            .inner
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned MemShmNode"))?;
        let _ = guard.locks.precheck_unlock(connection_id, lock_idx, kind)?;
        guard.locks.commit_unlock(connection_id, lock_idx, kind);
        Ok(())
    }

    fn supports_atomic_range_locks(&self) -> bool {
        true
    }

    fn update_exclusive_range(
        &self,
        connection_id: u64,
        range: std::ops::Range<u8>,
        acquire: bool,
    ) -> Result<()> {
        let mut guard = self.node.inner.lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned MemShmNode"))?;
        let kind = ShmLockKind::Exclusive;
        if acquire {
            for slot in range.clone() {
                guard.locks.precheck_lock(connection_id, slot, kind)?;
            }
            for slot in range {
                guard.locks.commit_lock(connection_id, slot, kind);
            }
        } else {
            for slot in range.clone() {
                guard.locks.precheck_unlock(connection_id, slot, kind)?;
            }
            for slot in range {
                guard.locks.commit_unlock(connection_id, slot, kind);
            }
        }
        Ok(())
    }

    fn map_region(&self, region: u32, extend: bool) -> Result<Option<ShmChunk>> {
        self.node.map_region(region, extend, self.readonly)
    }

    fn mapped_region_count(&self) -> Result<u32> {
        let guard = self
            .node
            .inner
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned MemShmNode"))?;
        Ok(guard.allocated_regions)
    }

    fn close_session(&self, connection_id: u64, delete_on_last: bool) -> Result<()> {
        let mut dropped_views = Vec::new();
        {
            // Strict lock order: `entry.shm_node` -> `node.inner` (matching `open_wal_shm_with_options`)
            // so a concurrent `open_wal_shm_with_options` can never attach to a node mid-teardown.
            let mut shm_slot =
                self.entry.shm_node.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned entry shm mutex")
                })?;
            let mut guard = self
                .node
                .inner
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned MemShmNode"))?;
            let rem = guard.locks.unregister_connection(connection_id);
            if rem == 0 {
                guard.dms_initialized = false;
                if delete_on_last {
                    dropped_views = std::mem::take(&mut guard.views);
                    guard.allocated_regions = 0;
                    if let Some(ref cur) = *shm_slot
                        && Arc::ptr_eq(cur, &self.node)
                    {
                        *shm_slot = None;
                    }
                }
            }
        }
        // Drop region buffers outside both `entry.shm_node` and `node.inner` mutexes.
        drop(dropped_views);
        Ok(())
    }
}

/// The heap-memory wal-index of one file (`unixShmNode` with `hShm<0`, os_unix.c:5034; the memory
/// VFS's only kind): `entry` owns the node shared by every connection of the file.
fn open_heap_wal_shm(
    entry: &Arc<MemEntry>,
    file_readonly: bool,
    min_shm_granularity: usize,
    options: ShmOpenOptions,
) -> Result<WalShm> {
    {
        let shm_readonly = file_readonly || options.readonly_shm;
        let conn_id = NEXT_CONNECTION_ID.fetch_add(1, AtomicOrdering::Relaxed);

        let mut views_to_drop_outside = Vec::new();
        let node = {
            // Strict lock order: `entry.shm_node` -> `node.inner` (matching `MemShmSession::close_session`)
            // so DMS initialization + connection registration is atomic with `entry.shm_node` lookup.
            let mut slot =
                entry.shm_node.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned entry shm mutex")
                })?;
            match *slot {
                Some(ref existing) => {
                    let node = Arc::clone(existing);
                    let mut inner = node.inner.lock().map_err(|_| {
                        SqliteError::new(ErrorCode::Internal, "poisoned MemShmNode")
                    })?;
                    if !inner.dms_initialized {
                        if shm_readonly {
                            if !options.allow_unreliable_readonly {
                                return Err(SqliteError::with_extended(
                                    extended::SQLITE_READONLY_CANTINIT,
                                    "cannot initialize read-only in-memory WAL-index",
                                ));
                            }
                        } else {
                            inner.dms_initialized = true;
                            views_to_drop_outside = std::mem::take(&mut inner.views);
                            inner.allocated_regions = 0;
                        }
                    }
                    inner.locks.register_connection(conn_id);
                    drop(inner);
                    node
                }
                None => {
                    if shm_readonly && !options.allow_unreliable_readonly {
                        return Err(SqliteError::with_extended(
                            extended::SQLITE_READONLY_CANTINIT,
                            "cannot initialize read-only in-memory WAL-index",
                        ));
                    }
                    let created = Arc::new(MemShmNode::new(min_shm_granularity));
                    {
                        let mut inner = created.inner.lock().map_err(|_| {
                            SqliteError::new(ErrorCode::Internal, "poisoned MemShmNode")
                        })?;
                        if !shm_readonly {
                            inner.dms_initialized = true;
                        }
                        inner.locks.register_connection(conn_id);
                    }
                    *slot = Some(Arc::clone(&created));
                    created
                }
            }
        };
        drop(views_to_drop_outside);

        let session = Arc::new(MemShmSession {
            node,
            entry: Arc::clone(&entry),
            readonly: shm_readonly,
        });
        Ok(WalShm::new(conn_id, session))
    }
}

struct MemEntry {
    data: RwLock<Vec<u8>>,
    lock: Mutex<MemLockState>,
    shm_node: Mutex<Option<Arc<MemShmNode>>>,
    /// `MemStore.szMax` (0: no limit): memdbEnlarge() refuses to grow past it.
    size_max: std::sync::atomic::AtomicU64,
    /// `SQLITE_DESERIALIZE_RESIZEABLE` (`memdb.c:522`): `memdbFetch()` returns NULL while set.
    resizeable: std::sync::atomic::AtomicBool,
}

impl MemEntry {
    fn new() -> Self {
        Self {
            data: RwLock::new(Vec::new()),
            lock: Mutex::new(MemLockState::default()),
            shm_node: Mutex::new(None),
            size_max: std::sync::atomic::AtomicU64::new(0),
            resizeable: std::sync::atomic::AtomicBool::new(true),
        }
    }
}

struct MemFile {
    id: u64,
    entry: Arc<MemEntry>,
    readonly: bool,
    min_shm_granularity: usize,
    sqlite_memdb: bool,
    held_lock: Mutex<LockLevel>,
    closed: Mutex<bool>,
}

impl MemFile {
    fn ensure_open(&self) -> Result<()> {
        let is_closed = self
            .closed
            .lock()
            .map(|g| *g)
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned closed lock"))?;
        if is_closed {
            return Err(SqliteError::misuse("memdb file handle already closed"));
        }
        Ok(())
    }
}

impl Drop for MemFile {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl VfsFile for MemFile {
    /// As the default unix VFS (`unixDeviceCharacteristics` with UNIXFILE_PSOW): power-safe
    /// overwrites, so `setSectorSize` uses 512 and a new database keeps the default page size.
    fn device_characteristics(&self) -> u32 {
        IOCAP_POWERSAFE_OVERWRITE
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        self.ensure_open()?;
        let guard = self
            .entry
            .data
            .read()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned memdb lock"))?;
        let start = usize::try_from(offset).unwrap_or(usize::MAX);
        if start >= guard.len() {
            buf.fill(0);
            return Ok(0);
        }
        let avail = (guard.len() - start).min(buf.len());
        buf[..avail].copy_from_slice(&guard[start..start + avail]);
        if avail < buf.len() {
            buf[avail..].fill(0);
        }
        Ok(avail)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        self.ensure_open()?;
        if self.readonly {
            return Err(SqliteError::readonly("attempt to write a readonly memdb"));
        }
        let mut guard = self
            .entry
            .data
            .write()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned memdb lock"))?;
        let start = usize::try_from(offset).map_err(|_| {
            SqliteError::with_extended(extended::SQLITE_IOERR_WRITE, "offset overflow")
        })?;
        let end = start.checked_add(buf.len()).ok_or_else(|| {
            SqliteError::with_extended(extended::SQLITE_IOERR_WRITE, "write size overflow")
        })?;
        if end > guard.len() {
            let max = self.entry.size_max.load(std::sync::atomic::Ordering::Relaxed);
            if max > 0 && end as u64 > max {
                // memdbEnlarge(): SQLITE_FULL past MemStore.szMax
                return Err(SqliteError::new(ErrorCode::Full, "database or disk is full"));
            }
            guard.resize(end, 0);
        }
        guard[start..end].copy_from_slice(buf);
        Ok(())
    }

    fn truncate(&self, size: u64) -> Result<()> {
        self.ensure_open()?;
        if self.readonly {
            return Err(SqliteError::readonly(
                "attempt to truncate a readonly memdb",
            ));
        }
        let mut guard = self
            .entry
            .data
            .write()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned memdb lock"))?;
        let sz = usize::try_from(size).map_err(|_| {
            SqliteError::with_extended(extended::SQLITE_IOERR_TRUNCATE, "truncate size overflow")
        })?;
        if self.sqlite_memdb && sz > guard.len() {
            // memdbTruncate(): "if( size>p->sz ){ /* This can only happen with a corrupt wal
            // mode db */ rc = SQLITE_CORRUPT; }"
            return Err(SqliteError::new(ErrorCode::Corrupt, ErrorCode::Corrupt.as_str()));
        }
        guard.resize(sz, 0);
        Ok(())
    }

    fn sync(&self, _flags: SyncFlags) -> Result<()> {
        self.ensure_open()
    }

    fn file_size(&self) -> Result<u64> {
        self.ensure_open()?;
        let guard = self
            .entry
            .data
            .read()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned memdb lock"))?;
        Ok(guard.len() as u64)
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        self.ensure_open()?;
        if level == LockLevel::NoLock {
            return Ok(());
        }
        let mut held = self
            .held_lock
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned lock"))?;
        if *held >= level {
            return Ok(());
        }
        let mut state = self
            .entry
            .lock
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned lock"))?;

        // Ensure SHARED is acquired first if jumping from NoLock
        if *held == LockLevel::NoLock {
            if let Some((wid, wlvl)) = state.writer
                && wid != self.id
                && (self.sqlite_memdb || wlvl >= LockLevel::Pending)
            {
                return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
            }
            state.shared_holders.insert(self.id);
            *held = LockLevel::Shared;
            if level == LockLevel::Shared {
                return Ok(());
            }
        }

        match level {
            LockLevel::NoLock | LockLevel::Shared => Ok(()),
            LockLevel::Reserved | LockLevel::Pending => {
                if let Some((wid, _)) = state.writer
                    && wid != self.id
                {
                    return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
                }
                state.writer = Some((self.id, level));
                *held = level;
                Ok(())
            }
            LockLevel::Exclusive => {
                if let Some((wid, _)) = state.writer
                    && wid != self.id
                {
                    return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
                }
                if *held == LockLevel::Reserved && !self.sqlite_memdb {
                    state.writer = Some((self.id, LockLevel::Pending));
                    *held = LockLevel::Pending;
                }
                if state.shared_holders.iter().any(|&hid| hid != self.id) {
                    return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
                }
                state.shared_holders.insert(self.id);
                state.writer = Some((self.id, LockLevel::Exclusive));
                *held = LockLevel::Exclusive;
                Ok(())
            }
        }
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        self.ensure_open()?;
        let target = level.min(LockLevel::Shared);
        let mut held = self
            .held_lock
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned lock"))?;
        if *held <= target {
            return Ok(());
        }
        let mut state = self
            .entry
            .lock
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned lock"))?;

        if state.writer.is_some_and(|(wid, _)| wid == self.id) {
            state.writer = None;
        }
        if target == LockLevel::NoLock {
            state.shared_holders.remove(&self.id);
        } else {
            state.shared_holders.insert(self.id);
        }
        *held = target;
        Ok(())
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        self.ensure_open()?;
        let state = self
            .entry
            .lock
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned lock"))?;
        Ok(state.writer.is_some())
    }

    fn lock_level(&self) -> LockLevel {
        self.held_lock
            .lock()
            .map(|g| *g)
            .unwrap_or(LockLevel::NoLock)
    }

    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.ensure_open()?;
        // Matches `memdbFileControl` returning `SQLITE_NOTFOUND` -> `PRAGMA lock_status` `"unknown"`.
        Ok(None)
    }

    fn close(&mut self) -> Result<()> {
        let already_closed = {
            let g = self
                .closed
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned closed lock"))?;
            *g
        };
        if already_closed {
            return Ok(());
        }
        let unlock_res = self.unlock(LockLevel::NoLock);
        {
            let mut g = self
                .closed
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned closed lock"))?;
            *g = true;
        }
        {
            let mut state = self
                .entry
                .lock
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned lock"))?;
            state.n_open_handles = state.n_open_handles.saturating_sub(1);
            if state.n_open_handles == 0 {
                state.lock_geometry = None;
            }
        }
        unlock_res
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        self.ensure_open()?;
        open_heap_wal_shm(&self.entry, self.readonly, self.min_shm_granularity, options)
    }

    fn is_readonly(&self) -> bool {
        self.readonly
    }

    fn supports_wal_shm(&self) -> bool {
        !self.sqlite_memdb
    }

    fn supports_fetch(&self) -> bool {
        self.sqlite_memdb
    }

    /// `memdbFetch()` (`memdb.c:513-530`, trunk `cef6400`): only non-resizeable memdb stores
    /// allow direct page fetch, and at least 256 bytes must remain after the returned page so a
    /// corrupt final page cannot overread past the end of a deserialized buffer.
    fn fetch(&self, offset: u64, amount: usize) -> Result<Option<FetchPage>> {
        self.ensure_open()?;
        if !self.sqlite_memdb
            || self.entry.resizeable.load(std::sync::atomic::Ordering::Acquire)
        {
            return Ok(None);
        }
        const N_EOF_BUFFER: u64 = 256;
        let guard = self
            .entry
            .data
            .read()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned memdb lock"))?;
        let end = offset.checked_add(amount as u64);
        let needed = end.and_then(|e| e.checked_add(N_EOF_BUFFER));
        match (end, needed) {
            (Some(end), Some(needed)) if needed <= guard.len() as u64 => {
                let start = offset as usize;
                let end = end as usize;
                Ok(Some(FetchPage::new(guard[start..end].to_vec(), Box::new(()))))
            }
            _ => Ok(None),
        }
    }
}

/// In-memory VFS supporting anonymous (`None` / `":memory:"`) and named files (e.g. journals & WAL).
pub struct MemoryVfs {
    files: RwLock<HashMap<PathBuf, Arc<MemEntry>>>,
    lock_geometry: LockGeometry,
    min_shm_granularity: usize,
    sqlite_memdb: bool,
}

impl Default for MemoryVfs {
    fn default() -> Self {
        Self::new()
    }
}

impl MemoryVfs {
    pub fn new() -> Self {
        Self::with_lock_geometry(LockGeometry::PRODUCTION)
    }

    pub fn with_lock_geometry(lock_geometry: LockGeometry) -> Self {
        Self {
            files: RwLock::new(HashMap::new()),
            lock_geometry,
            min_shm_granularity: SHM_CHUNK_SIZE,
            sqlite_memdb: false,
        }
    }

    /// `SQLITE_FCNTL_SIZE_LIMIT` on the store at `path` (memdbFileControl): a limit below
    /// the current size becomes the current size. Returns the limit in force.
    /// test_vfs.c `TESTVFS shm FILE ?VALUE?`: the wal-index content of `path` (every mapped
    /// 32 KiB region), after overwriting it from `new` (allocating regions as needed). `None`
    /// when `path` has no wal-index.
    pub fn test_shm_contents(&self, path: &Path, new: Option<&[u8]>) -> Result<Option<Vec<u8>>> {
        let entry = {
            let files = self.files.read().map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned"))?;
            let Some(e) = files.get(path) else { return Ok(None) };
            Arc::clone(e)
        };
        let node = {
            let guard = entry.shm_node.lock().map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned"))?;
            let Some(n) = guard.as_ref() else { return Ok(None) };
            Arc::clone(n)
        };
        if let Some(data) = new {
            for (i, page) in data.chunks(SHM_CHUNK_SIZE).enumerate() {
                let Some(chunk) = node.map_region(i as u32, true, false)? else { continue };
                for (w, word) in page.chunks(4).enumerate() {
                    // (bytes 120..128 of region 0 are the lock bytes, never data)
                    if i == 0 && (120..128).contains(&(w * 4)) {
                        continue;
                    }
                    let mut b = [0u8; 4];
                    b[..word.len()].copy_from_slice(word);
                    if word.len() < 4 {
                        let cur = chunk.load_u32(w * 4, std::sync::atomic::Ordering::SeqCst)?.to_ne_bytes();
                        b[word.len()..].copy_from_slice(&cur[word.len()..]);
                    }
                    chunk.store_u32(w * 4, u32::from_ne_bytes(b), std::sync::atomic::Ordering::SeqCst)?;
                }
            }
        }
        let mut out = Vec::new();
        let mut region = 0u32;
        while let Some(chunk) = node.map_region(region, false, true)? {
            for w in 0..SHM_CHUNK_SIZE / 4 {
                if region == 0 && (120..128).contains(&(w * 4)) {
                    out.extend_from_slice(&[0; 4]);
                    continue;
                }
                out.extend_from_slice(&chunk.load_u32(w * 4, std::sync::atomic::Ordering::SeqCst)?.to_ne_bytes());
            }
            region += 1;
        }
        Ok(Some(out))
    }

    pub fn set_size_limit(&self, path: &Path, limit: i64) -> Option<i64> {
        let files = self.files.read().ok()?;
        let entry = files.get(path)?;
        let sz = entry.data.read().ok()?.len() as i64;
        let cur = entry.size_max.load(std::sync::atomic::Ordering::Relaxed) as i64;
        let mut limit = limit;
        if limit < sz {
            limit = if limit < 0 { cur } else { sz };
        }
        entry.size_max.store(limit.max(0) as u64, std::sync::atomic::Ordering::Relaxed);
        Some(limit)
    }

    /// Sets whether the store at `path` has `SQLITE_DESERIALIZE_RESIZEABLE` (`memdb.c:522`).
    pub fn set_resizeable(&self, path: &Path, resizeable: bool) {
        if let Ok(files) = self.files.read()
            && let Some(entry) = files.get(path)
        {
            entry
                .resizeable
                .store(resizeable, std::sync::atomic::Ordering::Release);
        }
    }

    /// A `vfs=memdb` database. A slash-prefixed name shares storage only while a
    /// connection holds it, following `memdbOpen` and `memdbClose`.
    pub fn for_sqlite_uri(name: &str, lock_geometry: LockGeometry) -> Arc<Self> {
        static NAMED: OnceLock<Mutex<HashMap<String, Weak<MemoryVfs>>>> = OnceLock::new();
        let new = || Arc::new(Self { sqlite_memdb: true, ..Self::with_lock_geometry(lock_geometry) });
        if name.len() <= 1 || !name.starts_with(['/', '\\']) {
            return new();
        }
        let mut named = NAMED.get_or_init(Mutex::default).lock().unwrap_or_else(|error| error.into_inner());
        named.retain(|_, vfs| vfs.strong_count() != 0);
        if let Some(open) = named.get(name).and_then(Weak::upgrade) {
            return open;
        }
        let vfs = new();
        named.insert(name.to_owned(), Arc::downgrade(&vfs));
        vfs
    }

    /// Configures minimum `MapView` granularity in bytes (e.g. `65_536` to test 64 KiB page chunk
    /// grouping where two 32 KiB [`ShmChunk`]s share one [`MapView`]).
    pub fn with_min_shm_granularity(mut self, min_shm_granularity: usize) -> Self {
        assert!(
            min_shm_granularity >= SHM_CHUNK_SIZE && min_shm_granularity.is_power_of_two(),
            "min_shm_granularity must be a power of two >= 32768"
        );
        self.min_shm_granularity = min_shm_granularity;
        self
    }

    /// Shares `entry_from` under `alias_path` (used in tests to simulate hardlinks/aliases).
    pub fn create_hardlink(&self, existing: &Path, alias: &Path) -> Result<()> {
        let mut map = self
            .files
            .write()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned memvfs"))?;
        let entry = map
            .get(existing)
            .cloned()
            .ok_or_else(|| SqliteError::new(ErrorCode::CantOpen, "source file does not exist"))?;
        map.insert(alias.to_path_buf(), entry);
        Ok(())
    }

    /// Opens `path` using a caller-supplied `override_geometry` against this `MemoryVfs`'s shared
    /// file table (used to test conflicting `LockGeometry` rejection on the same active file).
    pub fn open_with_lock_geometry(
        &self,
        path: Option<&Path>,
        flags: OpenFlags,
        override_geometry: LockGeometry,
    ) -> Result<Box<dyn VfsFile>> {
        self.open_internal(path, flags, override_geometry)
    }

    fn open_internal(
        &self,
        path: Option<&Path>,
        flags: OpenFlags,
        geometry: LockGeometry,
    ) -> Result<Box<dyn VfsFile>> {
        let readonly = flags.is_readonly();
        let entry = match path {
            None => Arc::new(MemEntry::new()),
            Some(p) if p == Path::new(":memory:") => Arc::new(MemEntry::new()),
            Some(p) => {
                let mut map = self
                    .files
                    .write()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned memvfs"))?;
                if let Some(existing) = map.get(p) {
                    if flags.contains(OpenFlags::EXCLUSIVE) && flags.contains(OpenFlags::CREATE) {
                        return Err(SqliteError::new(
                            ErrorCode::CantOpen,
                            format!("exclusive file already exists: {}", p.display()),
                        ));
                    }
                    Arc::clone(existing)
                } else if flags.contains(OpenFlags::CREATE) {
                    let e = Arc::new(MemEntry::new());
                    if !flags.contains(OpenFlags::DELETEONCLOSE) {
                        map.insert(p.to_path_buf(), Arc::clone(&e));
                    }
                    e
                } else {
                    return Err(SqliteError::new(
                        ErrorCode::CantOpen,
                        format!("unable to open in-memory file: {}", p.display()),
                    ));
                }
            }
        };

        {
            let mut state = entry
                .lock
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned memdb lock"))?;
            if state.n_open_handles > 0
                && let Some(active_geom) = state.lock_geometry
                && active_geom != geometry
            {
                return Err(SqliteError::misuse(format!(
                    "conflicting LockGeometry on active in-memory file ({:#x} vs {:#x})",
                    active_geom.pending_byte_offset(),
                    geometry.pending_byte_offset()
                )));
            }
            state.lock_geometry = Some(geometry);
            state.n_open_handles += 1;
        }

        Ok(Box::new(MemFile {
            id: NEXT_CONNECTION_ID.fetch_add(1, AtomicOrdering::Relaxed),
            entry,
            readonly,
            min_shm_granularity: self.min_shm_granularity,
            sqlite_memdb: self.sqlite_memdb,
            held_lock: Mutex::new(LockLevel::NoLock),
            closed: Mutex::new(false),
        }))
    }
}

impl Vfs for MemoryVfs {
    fn name(&self) -> &str {
        "memdb"
    }

    fn is_sqlite_memdb(&self) -> bool {
        self.sqlite_memdb
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.lock_geometry
    }

    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        self.open_internal(path, flags, self.lock_geometry)
    }

    fn delete(&self, path: &Path, _sync_dir: bool) -> Result<()> {
        let mut map = self
            .files
            .write()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned memvfs"))?;
        map.remove(path);
        Ok(())
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        let map = self
            .files
            .read()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned memvfs"))?;
        Ok(map.contains_key(path))
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        Ok(path.to_path_buf())
    }
}

// ============================================================================
// Unix Central Inode & Shared `UnixShmNode` Manager (`sqlite/src/os_unix.c`)
// ============================================================================

#[cfg(unix)]
struct UnixShmNodeState {
    locks: InProcessShmLocks,
    is_unlocked: bool,
    chunks: Vec<ShmChunk>,
    regions_per_map: usize,
}

#[cfg(unix)]
struct UnixShmNode {
    db_inode_key: (u64, u64),
    db_inode_info: Arc<Mutex<UnixInodeInfo>>,
    shm_init_lock: Arc<Mutex<()>>,
    backing: Arc<sys::unix::SysShmBacking>,
    state: Mutex<UnixShmNodeState>,
    /// Per-slot lock mutexes matching `UnixShmNode::aMutex[SQLITE_SHM_NLOCK]`
    /// (`os_unix.c:5380-5405`) so blocking `F_SETLK` retries on one slot do not stall
    /// other slots or deadlock sibling threads in the same process.
    #[cfg(feature = "setlk-timeout")]
    slot_mutexes: [Mutex<()>; 8],
    /// Lock-free mirror of `!state.is_unlocked`. `is_unlocked` only ever transitions
    /// `true -> false` (the shared DMS lock is then held until the node is torn down), and this
    /// flag is raised under the `state` mutex right after that transition, so a `true` reading
    /// lets [`Self::ensure_dms_locked`] return without taking the mutex.
    dms_locked: AtomicBool,
}

#[cfg(unix)]
impl UnixShmNode {
    #[inline]
    fn ensure_dms_locked(&self, #[cfg(feature = "setlk-timeout")] timeout_ms: u32) -> Result<()> {
        if self.dms_locked.load(AtomicOrdering::Acquire) {
            return Ok(());
        }
        self.ensure_dms_locked_slow(
            #[cfg(feature = "setlk-timeout")]
            timeout_ms,
        )
    }

    #[cold]
    #[inline(never)]
    fn ensure_dms_locked_slow(&self, #[cfg(feature = "setlk-timeout")] timeout_ms: u32) -> Result<()> {
        use std::os::fd::AsRawFd;

        let mut guard = self
            .state
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;
        if !guard.is_unlocked {
            return Ok(());
        }

        let res = self.backing.with_file(|file| {
            let fd = file.as_raw_fd();
            let lock_type = sys::unix::get_posix_lock_type(
                fd,
                sys::unix::UNIX_SHM_DMS,
                1,
                extended::SQLITE_IOERR_LOCK,
            )?;
            if lock_type == sys::unix::F_WRLCK {
                return Err(SqliteError::new(
                    ErrorCode::Busy,
                    "WAL-index DMS locked exclusively by another process",
                ));
            }
            if lock_type == sys::unix::F_UNLCK {
                if self.backing.is_readonly() {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_READONLY_CANTINIT,
                        "cannot initialize read-only WAL-index (-shm)",
                    ));
                }
                sys::unix::set_posix_lock(
                    fd,
                    sys::unix::F_WRLCK,
                    sys::unix::UNIX_SHM_DMS,
                    1,
                    extended::SQLITE_IOERR_SHMLOCK,
                )?;
                if let Err(e) = sys::unix::ftruncate_fd(fd, 3, extended::SQLITE_IOERR_SHMOPEN) {
                    let _ = sys::unix::set_posix_lock(
                        fd,
                        sys::unix::F_UNLCK,
                        sys::unix::UNIX_SHM_DMS,
                        1,
                        extended::SQLITE_IOERR_SHMLOCK,
                    );
                    return Err(e);
                }
            }
            #[cfg(feature = "setlk-timeout")]
            {
                sys::unix::set_posix_lock_timeout(
                    fd,
                    sys::unix::F_RDLCK,
                    sys::unix::UNIX_SHM_DMS,
                    1,
                    timeout_ms,
                    extended::SQLITE_IOERR_SHMLOCK,
                )
            }
            #[cfg(not(feature = "setlk-timeout"))]
            sys::unix::set_posix_lock(
                fd,
                sys::unix::F_RDLCK,
                sys::unix::UNIX_SHM_DMS,
                1,
                extended::SQLITE_IOERR_SHMLOCK,
            )
        });

        res?;
        guard.is_unlocked = false;
        self.dms_locked.store(true, AtomicOrdering::Release);
        Ok(())
    }
}

#[cfg(unix)]
struct UnixShmSession {
    node: Arc<UnixShmNode>,
    db_fd: std::os::fd::RawFd,
    #[cfg(feature = "setlk-timeout")]
    busy_timeout: Arc<AtomicU32>,
}

#[cfg(unix)]
impl shm::ShmBackend for UnixShmSession {
    fn unix_backing(&self, db_fd: std::os::fd::RawFd) -> Option<&sys::unix::SysShmBacking> {
        (self.db_fd == db_fd).then_some(self.node.backing.as_ref())
    }

    fn external_reader(&self) -> Result<bool> {
        // (F_GETLK on UNIX_SHM_BASE+3 .. +SQLITE_SHM_NLOCK: only other processes' locks show)
        let _guard = self.node.state.lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;
        let l_type = self.node.backing.with_file(|file| {
            sys::unix::get_posix_lock_type(
                std::os::fd::AsRawFd::as_raw_fd(file),
                sys::unix::UNIX_SHM_BASE + 3,
                8 - 3,
                extended::SQLITE_IOERR_LOCK,
            )
        })?;
        Ok(l_type != sys::unix::F_UNLCK)
    }

    fn is_readonly(&self) -> bool {
        self.node.backing.is_readonly()
    }

    fn dms_state(&self) -> ShmDmsState {
        let Ok(guard) = self.node.state.lock() else {
            return ShmDmsState::ReadonlyCantInit;
        };
        if guard.is_unlocked {
            ShmDmsState::ReadonlyCantInit
        } else {
            ShmDmsState::ActiveShared
        }
    }

    fn ensure_dms_ready(&self) -> Result<()> {
        self.node.ensure_dms_locked(
            #[cfg(feature = "setlk-timeout")]
            self.busy_timeout.load(AtomicOrdering::Relaxed),
        )
    }

    fn lock_slot(&self, connection_id: u64, lock_idx: u8, kind: ShmLockKind) -> Result<()> {
        use std::os::fd::AsRawFd;

        #[cfg(feature = "setlk-timeout")]
        {
            // os_unix.c:5380-5405: per-slot mutex (`aMutex[lock_idx]`) serializes sibling threads
            // on the same slot without holding `state` across potentially-blocking `F_SETLK` retries.
            let slot_mtx = &self.node.slot_mutexes[usize::from(lock_idx)];
            let _slot_guard = if kind == ShmLockKind::Exclusive {
                match slot_mtx.try_lock() {
                    Ok(g) => g,
                    Err(std::sync::TryLockError::WouldBlock) => {
                        return Err(SqliteError::new(ErrorCode::Busy, ErrorCode::Busy.as_str()));
                    }
                    Err(std::sync::TryLockError::Poisoned(_)) => {
                        return Err(SqliteError::new(
                            ErrorCode::Internal,
                            "poisoned UnixShmNode slot mutex",
                        ));
                    }
                }
            } else {
                slot_mtx.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode slot mutex")
                })?
            };

            let action = {
                let guard = self
                    .node
                    .state
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;
                guard.locks.precheck_lock(connection_id, lock_idx, kind)?
            };
            if action == LocalLockAction::AcquireOsLock {
                let l_type = match kind {
                    ShmLockKind::Shared => sys::unix::F_RDLCK,
                    ShmLockKind::Exclusive => sys::unix::F_WRLCK,
                };
                let offset = sys::unix::UNIX_SHM_BASE + i64::from(lock_idx);
                self.node.backing.with_file(|file| {
                    let tm = self.busy_timeout.load(AtomicOrdering::Relaxed);
                    sys::unix::set_posix_lock_timeout(
                        file.as_raw_fd(),
                        l_type,
                        offset,
                        1,
                        tm,
                        extended::SQLITE_IOERR_SHMLOCK,
                    )
                })?;
            }
            let mut guard = self
                .node
                .state
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;
            guard.locks.commit_lock(connection_id, lock_idx, kind);
            Ok(())
        }
        #[cfg(not(feature = "setlk-timeout"))]
        {
            // os_unix.c:5386: hold `pShmNode->pShmMutex` (`self.node.state`) uninterrupted across
            // `precheck_lock -> fcntl(F_SETLK) -> commit_lock` so sibling threads in the same
            // process cannot race into the same POSIX advisory lock (`walthread.test`).
            let mut guard = self
                .node
                .state
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;
            let action = guard.locks.precheck_lock(connection_id, lock_idx, kind)?;
            if action == LocalLockAction::AcquireOsLock {
                let l_type = match kind {
                    ShmLockKind::Shared => sys::unix::F_RDLCK,
                    ShmLockKind::Exclusive => sys::unix::F_WRLCK,
                };
                let offset = sys::unix::UNIX_SHM_BASE + i64::from(lock_idx);
                self.node.backing.with_file(|file| {
                    sys::unix::set_posix_lock(
                        file.as_raw_fd(),
                        l_type,
                        offset,
                        1,
                        extended::SQLITE_IOERR_SHMLOCK,
                    )
                })?;
            }
            guard.locks.commit_lock(connection_id, lock_idx, kind);
            Ok(())
        }
    }

    fn unlock_slot(&self, connection_id: u64, lock_idx: u8, kind: ShmLockKind) -> Result<()> {
        use std::os::fd::AsRawFd;

        #[cfg(feature = "setlk-timeout")]
        {
            let _slot_guard = self.node.slot_mutexes[usize::from(lock_idx)]
                .lock()
                .map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode slot mutex")
                })?;

            let action = {
                let guard = self
                    .node
                    .state
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;
                guard.locks.precheck_unlock(connection_id, lock_idx, kind)?
            };
            if action == LocalUnlockAction::ReleaseOsLock {
                let offset = sys::unix::UNIX_SHM_BASE + i64::from(lock_idx);
                self.node.backing.with_file(|file| {
                    sys::unix::set_posix_lock(
                        file.as_raw_fd(),
                        sys::unix::F_UNLCK,
                        offset,
                        1,
                        extended::SQLITE_IOERR_SHMLOCK,
                    )
                })?;
            }
            let mut guard = self
                .node
                .state
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;
            guard.locks.commit_unlock(connection_id, lock_idx, kind);
            Ok(())
        }
        #[cfg(not(feature = "setlk-timeout"))]
        {
            let mut guard = self
                .node
                .state
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;
            let action = guard.locks.precheck_unlock(connection_id, lock_idx, kind)?;
            if action == LocalUnlockAction::ReleaseOsLock {
                let offset = sys::unix::UNIX_SHM_BASE + i64::from(lock_idx);
                self.node.backing.with_file(|file| {
                    sys::unix::set_posix_lock(
                        file.as_raw_fd(),
                        sys::unix::F_UNLCK,
                        offset,
                        1,
                        extended::SQLITE_IOERR_SHMLOCK,
                    )
                })?;
            }
            guard.locks.commit_unlock(connection_id, lock_idx, kind);
            Ok(())
        }
    }

    fn map_region(&self, region: u32, extend: bool) -> Result<Option<ShmChunk>> {
        let _ = checked_region_byte_range(region, 1)?;
        self.node.ensure_dms_locked(
            #[cfg(feature = "setlk-timeout")]
            self.busy_timeout.load(AtomicOrdering::Relaxed),
        )?;

        let mut guard = self
            .node
            .state
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;

        let region_usize = region as usize;
        if region_usize < guard.chunks.len() {
            return Ok(Some(guard.chunks[region_usize].clone()));
        }

        let n_per_map = guard.regions_per_map;
        let req_regions = ((region_usize + n_per_map) / n_per_map) * n_per_map;
        let (_, req_total_bytes_usize) = checked_region_byte_range(0, req_regions)?;
        let req_total_bytes = req_total_bytes_usize as u64;

        let file_large_enough = self.node.backing.with_file(|file| {
            // unixShmMap: "if( osFstat(pShmNode->hShm, &sStat) ){ rc = SQLITE_IOERR_SHMSIZE;"
            // (os_unix.c:5174)
            let cur_size = sys::unix::fstat(file)
                .map_err(|e| {
                    store_last_errno(&e);
                    SqliteError::with_extended(extended::SQLITE_IOERR_SHMSIZE, ErrorCode::IoErr.as_str())
                })?
                .len();
            if cur_size < req_total_bytes {
                if !extend {
                    return Ok(false);
                }
                if self.node.backing.is_readonly() {
                    return Err(SqliteError::readonly("cannot extend read-only -shm file"));
                }
                // Matches `unixShmMap` (`os_unix.c:5180-5187`): write 1 zero byte to the end of
                // each newly allocated 4096-byte page so disk blocks are materialized immediately,
                // reducing `SIGBUS` hazard on sparse filesystems!
                const ALLOC_PAGE: u64 = 4096;
                let mut page_idx = cur_size / ALLOC_PAGE;
                let end_page = req_total_bytes / ALLOC_PAGE;
                while page_idx < end_page {
                    let byte_pos = page_idx * ALLOC_PAGE + (ALLOC_PAGE - 1);
                    sys::unix::pwrite_all(file, &[0u8], byte_pos, extended::SQLITE_IOERR_SHMSIZE)?;
                    page_idx += 1;
                }
            }
            Ok(true)
        })?;

        if !file_large_enough {
            return Ok(None);
        }

        let writable = !self.node.backing.is_readonly();
        while guard.chunks.len() < req_regions {
            let base_region = guard.chunks.len() as u32;
            let (file_offset, map_bytes) = checked_region_byte_range(base_region, n_per_map)?;
            let sys_view = sys::unix::SysMapView::map(
                Arc::clone(&self.node.backing),
                file_offset,
                map_bytes,
                writable,
            )?;
            let map_view = Arc::new(MapView::from_os(sys_view));
            for sub in 0..n_per_map {
                let chunk = ShmChunk::try_new(
                    Arc::clone(&map_view),
                    sub * SHM_CHUNK_SIZE,
                    base_region + (sub as u32),
                )?;
                guard.chunks.push(chunk);
            }
        }

        Ok(Some(guard.chunks[region_usize].clone()))
    }

    fn mapped_region_count(&self) -> Result<u32> {
        let guard = self
            .node
            .state
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;
        Ok(guard.chunks.len() as u32)
    }

    fn close_session(&self, connection_id: u64, delete_on_last: bool) -> Result<()> {
        use std::os::fd::AsRawFd;

        // Strict lock order: `shm_init_lock` -> (`UnixInodeInfo` OR `UnixShmNode.state`).
        // Holding `shm_init_lock` across `remaining == 0`, `inode.shm_node.take()`,
        // `has_active_shm_node = false`, and `close_explicit` prevents any concurrent
        // `open_wal_shm_with_options` from attaching to a closing `UnixShmNode`.
        let shm_init_guard = self
            .node
            .shm_init_lock
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned shm init mutex"))?;

        let mut chunks_to_drop: Vec<ShmChunk> = Vec::new();
        let mut release_os_masks: Vec<u8> = Vec::new();
        let remaining = {
            let mut guard = self
                .node
                .state
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode"))?;
            if let Some(&(s_mask, e_mask)) = guard.locks.connections.get(&connection_id) {
                for idx in 0..WAL_SHM_NLOCK {
                    let bit = 1u16 << idx;
                    if (e_mask & bit) != 0
                        || ((s_mask & bit) != 0 && guard.locks.slots[usize::from(idx)] == 1)
                    {
                        release_os_masks.push(idx);
                    }
                }
            }
            let rem = guard.locks.unregister_connection(connection_id);
            if rem == 0 {
                chunks_to_drop = std::mem::take(&mut guard.chunks);
            }
            rem
        };

        let mut first_err: Option<SqliteError> = None;
        for idx in release_os_masks {
            let offset = sys::unix::UNIX_SHM_BASE + i64::from(idx);
            if let Err(e) = self.node.backing.with_file(|file| {
                sys::unix::set_posix_lock(
                    file.as_raw_fd(),
                    sys::unix::F_UNLCK,
                    offset,
                    1,
                    extended::SQLITE_IOERR_SHMLOCK,
                )
            }) && first_err.is_none()
            {
                first_err = Some(e);
            }
        }

        // Drop `ShmChunk`s OUTSIDE the `UnixShmNode` mutex so `munmap` runs before FD closes!
        drop(chunks_to_drop);

        let mut prune_targets = None;
        if remaining == 0 {
            let shm_inode_key = self.node.backing.inode_key();
            if delete_on_last {
                self.node.backing.mark_delete_on_close();
            }
            let detach_node = {
                let mut inode =
                    self.node.db_inode_info.lock().map_err(|_| {
                        SqliteError::new(ErrorCode::Internal, "poisoned inode mutex")
                    })?;
                if let Some(ref cur) = inode.shm_node
                    && Arc::ptr_eq(cur, &self.node)
                {
                    inode.shm_node.take()
                } else {
                    None
                }
            };
            // Drop `Arc<UnixShmNode>` OUTSIDE `UnixInodeInfo` mutex!
            drop(detach_node);

            let shm_info = lookup_inode_info(shm_inode_key);
            {
                let mut inode = shm_info.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned shm inode mutex")
                })?;
                inode.has_active_shm_node = false;
            }

            if Arc::strong_count(&self.node.backing) == 1
                && let Err(e) = self.node.backing.close_explicit(delete_on_last)
                && first_err.is_none()
            {
                first_err = Some(e);
            }
            let deferred_close = {
                let mut inode = shm_info.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned shm inode mutex")
                })?;
                if inode.n_lock == 0 && !inode.has_active_shm_node {
                    close_unix_files(inode.take_pending_files())
                } else {
                    Ok(())
                }
            };
            if let Err(e) = deferred_close
                && first_err.is_none()
            {
                first_err = Some(e);
            }
            prune_targets = Some((shm_inode_key, shm_info));
        }

        // Release `shm_init_guard` BEFORE calling `maybe_prune_unix_inode`!
        drop(shm_init_guard);

        if let Some((shm_inode_key, shm_info)) = prune_targets {
            maybe_prune_unix_inode(shm_inode_key, &shm_info);
            maybe_prune_unix_inode(self.node.db_inode_key, &self.node.db_inode_info);
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }
}

/// Process-wide per-inode lock and WAL-index state (`unixInodeInfo` in `sqlite/src/os_unix.c`).
#[cfg(unix)]
#[derive(Default)]
struct UnixInodeInfo {
    e_file_lock: LockLevel,
    n_shared: usize,
    n_lock: usize,
    n_open_handles: usize,
    lock_geometry: Option<LockGeometry>,
    pending_close_fds: Vec<File>,
    reusable_db_fds: Vec<(File, bool)>,
    shm_node: Option<Arc<UnixShmNode>>,
    shm_init_lock: Arc<Mutex<()>>,
    has_active_shm_node: bool,
    /// `unixInodeInfo.bProcessLock`: a `unix-excl` file holds the process-wide exclusive lock.
    b_process_lock: bool,
    /// The heap-memory wal-index of a `unix-excl` file (`unixShmNode` with `hShm<0`, used while
    /// `bProcessLock` is set: os_unix.c:5034, 5139).
    heap_shm_entry: Option<Arc<MemEntry>>,
}

#[cfg(unix)]
impl UnixInodeInfo {
    fn take_pending_files(&mut self) -> Vec<File> {
        let mut files = std::mem::take(&mut self.pending_close_fds);
        files.extend(self.reusable_db_fds.drain(..).map(|(file, _)| file));
        files
    }

    fn take_reusable_db_fd(&mut self, readonly: bool) -> Option<File> {
        let position = self.reusable_db_fds.iter().rposition(|(_, access)| *access == readonly)?;
        Some(self.reusable_db_fds.swap_remove(position).0)
    }
}

#[cfg(unix)]
type UnixInodeTable = HashMap<(u64, u64), Arc<Mutex<UnixInodeInfo>>>;

#[cfg(unix)]
fn inode_table() -> &'static Mutex<UnixInodeTable> {
    static TABLE: OnceLock<Mutex<UnixInodeTable>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(unix)]
fn lookup_inode_info(key: (u64, u64)) -> Arc<Mutex<UnixInodeInfo>> {
    let mut map = inode_table().lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(UnixInodeInfo::default()))),
    )
}

#[cfg(unix)]
fn maybe_prune_unix_inode(key: (u64, u64), info: &Arc<Mutex<UnixInodeInfo>>) {
    let mut map = inode_table().lock().unwrap_or_else(|e| e.into_inner());
    let can_prune = if let Ok(guard) = info.lock() {
        guard.n_open_handles == 0
            && guard.n_lock == 0
            && guard.pending_close_fds.is_empty()
            && guard.reusable_db_fds.is_empty()
            && guard.shm_node.is_none()
            && !guard.has_active_shm_node
            && Arc::strong_count(&guard.shm_init_lock) == 1
    } else {
        false
    };
    if can_prune
        && let Some(existing) = map.get(&key)
        && Arc::ptr_eq(existing, info)
    {
        map.remove(&key);
    }
}

#[cfg(unix)]
fn close_unix_files(files: Vec<File>) -> Result<()> {
    let mut first_err: Option<SqliteError> = None;
    for f in files {
        if let Err(e) = sys::unix::close_file_fd(f)
            && first_err.is_none()
        {
            first_err = Some(e);
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

#[cfg(unix)]
fn safe_close_shm_fd(shm_inode_key: (u64, u64), file: File) -> Result<()> {
    let shm_info = lookup_inode_info(shm_inode_key);
    let res = {
        let mut guard = shm_info
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned shm inode mutex"))?;
        if guard.n_lock > 0 || guard.has_active_shm_node {
            guard.pending_close_fds.push(file);
            Ok(())
        } else {
            sys::unix::close_file_fd(file)
        }
    };
    maybe_prune_unix_inode(shm_inode_key, &shm_info);
    res
}

// ============================================================================
// Windows Central File-ID Registry & Per-HANDLE `WinShmNode` (`os_win.c`)
// ============================================================================

#[cfg(windows)]
#[derive(Default)]
struct WinFileIdentityInfo {
    n_open_handles: usize,
    lock_geometry: Option<LockGeometry>,
    shm_node: Option<Arc<WinShmNode>>,
    shm_init_lock: Arc<Mutex<()>>,
}

#[cfg(windows)]
type WinFileIdentityTable = HashMap<(u64, u64), Arc<Mutex<WinFileIdentityInfo>>>;

#[cfg(windows)]
fn win_file_table() -> &'static Mutex<WinFileIdentityTable> {
    static TABLE: OnceLock<Mutex<WinFileIdentityTable>> = OnceLock::new();
    TABLE.get_or_init(|| Mutex::new(HashMap::new()))
}

#[cfg(windows)]
fn lookup_win_file_info(key: (u64, u64)) -> Arc<Mutex<WinFileIdentityInfo>> {
    let mut map = win_file_table().lock().unwrap_or_else(|e| e.into_inner());
    Arc::clone(
        map.entry(key)
            .or_insert_with(|| Arc::new(Mutex::new(WinFileIdentityInfo::default()))),
    )
}

#[cfg(windows)]
fn maybe_prune_win_file_info(key: (u64, u64), info: &Arc<Mutex<WinFileIdentityInfo>>) {
    let mut map = win_file_table().lock().unwrap_or_else(|e| e.into_inner());
    let can_prune = if let Ok(guard) = info.lock() {
        guard.n_open_handles == 0
            && guard.shm_node.is_none()
            && Arc::strong_count(&guard.shm_init_lock) == 1
    } else {
        false
    };
    if can_prune
        && let Some(existing) = map.get(&key)
        && Arc::ptr_eq(existing, info)
    {
        map.remove(&key);
    }
}

#[cfg(windows)]
struct WinShmNodeState {
    n_ref: usize,
    is_unlocked: bool,
    chunks: Vec<ShmChunk>,
}

#[cfg(windows)]
struct WinShmNode {
    db_file_id: (u64, u64),
    db_info: Arc<Mutex<WinFileIdentityInfo>>,
    shm_init_lock: Arc<Mutex<()>>,
    backing: Arc<sys::windows::SysShmBacking>,
    state: Mutex<WinShmNodeState>,
}

#[cfg(windows)]
impl WinShmNode {
    fn ensure_dms_locked(&self) -> Result<()> {
        use std::os::windows::io::AsRawHandle;

        let mut guard = self
            .state
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned WinShmNode"))?;
        if !guard.is_unlocked {
            return Ok(());
        }

        self.backing.with_file(|file| {
            let h = file.as_raw_handle();
            match sys::windows::lock_file_range(
                h,
                sys::windows::WIN_SHM_DMS,
                1,
                true,
                extended::SQLITE_IOERR_SHMLOCK,
            ) {
                Ok(()) => {
                    let init_res = if self.backing.is_readonly() {
                        Err(SqliteError::with_extended(
                            extended::SQLITE_READONLY_CANTINIT,
                            "cannot initialize read-only WAL-index (-shm)",
                        ))
                    } else if sys::windows::truncate_handle(h, 0, extended::SQLITE_IOERR_SHMSIZE)
                        .is_err()
                    {
                        sys::windows::zero_first_eight_bytes(h)
                    } else {
                        Ok(())
                    };
                    let _ = sys::windows::unlock_file_range(
                        h,
                        sys::windows::WIN_SHM_DMS,
                        1,
                        extended::SQLITE_IOERR_SHMLOCK,
                    );
                    init_res?;
                }
                Err(e) if e.code == ErrorCode::Busy => {}
                Err(other) => return Err(other),
            }

            sys::windows::lock_file_range(
                h,
                sys::windows::WIN_SHM_DMS,
                1,
                false,
                extended::SQLITE_IOERR_SHMLOCK,
            )
        })?;

        guard.is_unlocked = false;
        Ok(())
    }
}

/// Windows local model (`bUseSharedLockHandle == 0` in `sqlite/src/os_win.c`):
/// each connection owns its own `lock_file` HANDLE on `-shm` and tracks only its own masks!
#[cfg(windows)]
struct WinShmSession {
    node: Arc<WinShmNode>,
    lock_file: Mutex<Option<File>>,
    held_masks: Mutex<(u16, u16)>,
}

#[cfg(windows)]
impl shm::ShmBackend for WinShmSession {
    fn is_readonly(&self) -> bool {
        self.node.backing.is_readonly()
    }

    fn dms_state(&self) -> ShmDmsState {
        let Ok(guard) = self.node.state.lock() else {
            return ShmDmsState::ReadonlyCantInit;
        };
        if guard.is_unlocked {
            ShmDmsState::ReadonlyCantInit
        } else {
            ShmDmsState::ActiveShared
        }
    }

    fn ensure_dms_ready(&self) -> Result<()> {
        self.node.ensure_dms_locked()
    }

    fn lock_slot(&self, _connection_id: u64, lock_idx: u8, kind: ShmLockKind) -> Result<()> {
        use std::os::windows::io::AsRawHandle;

        if lock_idx >= WAL_SHM_NLOCK {
            return Err(SqliteError::misuse("WAL lock index out of range"));
        }
        let bit = 1u16 << lock_idx;
        let mut masks = self
            .held_masks
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned WinShmSession masks"))?;
        if (masks.0 & bit) != 0 || (masks.1 & bit) != 0 {
            return Err(SqliteError::misuse(
                "duplicate WAL lock request on same Windows HANDLE",
            ));
        }

        let file_guard = self
            .lock_file
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned WinShmSession file"))?;
        let f = file_guard
            .as_ref()
            .ok_or_else(|| SqliteError::misuse("WinShmSession already closed"))?;
        let offset = sys::windows::WIN_SHM_BASE + u64::from(lock_idx);
        sys::windows::lock_file_range(
            f.as_raw_handle(),
            offset,
            1,
            kind == ShmLockKind::Exclusive,
            extended::SQLITE_IOERR_SHMLOCK,
        )?;
        match kind {
            ShmLockKind::Shared => masks.0 |= bit,
            ShmLockKind::Exclusive => masks.1 |= bit,
        }
        Ok(())
    }

    fn unlock_slot(&self, _connection_id: u64, lock_idx: u8, kind: ShmLockKind) -> Result<()> {
        use std::os::windows::io::AsRawHandle;

        if lock_idx >= WAL_SHM_NLOCK {
            return Err(SqliteError::misuse("WAL lock index out of range"));
        }
        let bit = 1u16 << lock_idx;
        let mut masks = self
            .held_masks
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned WinShmSession masks"))?;
        let held = match kind {
            ShmLockKind::Shared => (masks.0 & bit) != 0,
            ShmLockKind::Exclusive => (masks.1 & bit) != 0,
        };
        if !held {
            return Err(SqliteError::misuse(
                "Windows HANDLE does not hold requested WAL lock",
            ));
        }

        let file_guard = self
            .lock_file
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned WinShmSession file"))?;
        let f = file_guard
            .as_ref()
            .ok_or_else(|| SqliteError::misuse("WinShmSession already closed"))?;
        let offset = sys::windows::WIN_SHM_BASE + u64::from(lock_idx);
        sys::windows::unlock_file_range(
            f.as_raw_handle(),
            offset,
            1,
            extended::SQLITE_IOERR_SHMLOCK,
        )?;
        match kind {
            ShmLockKind::Shared => masks.0 &= !bit,
            ShmLockKind::Exclusive => masks.1 &= !bit,
        }
        Ok(())
    }

    fn map_region(&self, region: u32, extend: bool) -> Result<Option<ShmChunk>> {
        use std::os::windows::io::AsRawHandle;

        let _ = checked_region_byte_range(region, 1)?;
        self.node.ensure_dms_locked()?;

        let mut guard = self
            .node
            .state
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned WinShmNode"))?;
        let region_usize = region as usize;
        if region_usize < guard.chunks.len() {
            return Ok(Some(guard.chunks[region_usize].clone()));
        }

        let (_, min_bytes_usize) = checked_region_byte_range(0, region_usize + 1)?;
        let min_bytes = min_bytes_usize as u64;
        let file_large_enough = self.node.backing.with_file(|file| {
            let sz = file
                .metadata()
                .map_err(|e| {
                    SqliteError::with_extended(extended::SQLITE_IOERR_SHMSIZE, ErrorCode::IoErr.as_str())
                })?
                .len();
            if sz < min_bytes {
                if !extend {
                    return Ok(false);
                }
                if self.node.backing.is_readonly() {
                    return Err(SqliteError::readonly("cannot extend read-only -shm file"));
                }
                sys::windows::truncate_handle(
                    file.as_raw_handle(),
                    min_bytes,
                    extended::SQLITE_IOERR_SHMSIZE,
                )?;
            }
            Ok(true)
        })?;
        if !file_large_enough {
            return Ok(None);
        }

        let gran = sys::windows::allocation_granularity();
        let writable = !self.node.backing.is_readonly();
        while guard.chunks.len() <= region_usize {
            let next_region = guard.chunks.len() as u32;
            let (raw_off, _) = checked_region_byte_range(next_region, 1)?;
            let shift = (raw_off as usize) % gran;
            let aligned_off = raw_off - (shift as u64);
            let map_len = SHM_CHUNK_SIZE + shift;
            let sys_view = sys::windows::SysMapView::map(
                Arc::clone(&self.node.backing),
                aligned_off,
                map_len,
                writable,
            )?;
            let view = Arc::new(MapView::from_os(sys_view));
            let chunk = ShmChunk::try_new(view, shift, next_region)?;
            guard.chunks.push(chunk);
        }
        Ok(Some(guard.chunks[region_usize].clone()))
    }

    fn mapped_region_count(&self) -> Result<u32> {
        let guard = self
            .node
            .state
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned WinShmNode"))?;
        Ok(guard.chunks.len() as u32)
    }

    fn close_session(&self, _connection_id: u64, delete_on_last: bool) -> Result<()> {
        use std::os::windows::io::AsRawHandle;

        // Strict lock order: `shm_init_lock` -> (`WinFileIdentityInfo` OR `WinShmNode.state`),
        // preventing any concurrent `open_wal_shm_with_options` from attaching to a closing node.
        let shm_init_guard =
            self.node.shm_init_lock.lock().map_err(|_| {
                SqliteError::new(ErrorCode::Internal, "poisoned win shm init mutex")
            })?;

        let mut first_err: Option<SqliteError> = None;
        let maybe_lock_file = {
            let mut fg = self.lock_file.lock().map_err(|_| {
                SqliteError::new(ErrorCode::Internal, "poisoned WinShmSession file")
            })?;
            fg.take()
        };
        if let Some(f) = maybe_lock_file {
            if let Ok(mut masks) = self.held_masks.lock() {
                let combined = masks.0 | masks.1;
                for idx in 0..WAL_SHM_NLOCK {
                    if (combined & (1u16 << idx)) != 0 {
                        let _ = sys::windows::unlock_file_range(
                            f.as_raw_handle(),
                            sys::windows::WIN_SHM_BASE + u64::from(idx),
                            1,
                            extended::SQLITE_IOERR_SHMLOCK,
                        );
                    }
                }
                *masks = (0, 0);
            }
            if let Err(e) = sys::windows::close_file_handle(f) {
                first_err = Some(e);
            }
        }

        let mut chunks_to_drop = Vec::new();
        let remaining = {
            let mut guard = self
                .node
                .state
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned WinShmNode"))?;
            guard.n_ref = guard.n_ref.saturating_sub(1);
            if guard.n_ref == 0 {
                chunks_to_drop = std::mem::take(&mut guard.chunks);
            }
            guard.n_ref
        };
        drop(chunks_to_drop);

        if remaining == 0 {
            if delete_on_last {
                self.node.backing.mark_delete_on_close();
            }
            let detach = {
                let mut db_info = self.node.db_info.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned WinFileIdentity")
                })?;
                if let Some(ref cur) = db_info.shm_node
                    && Arc::ptr_eq(cur, &self.node)
                {
                    let removed = db_info.shm_node.take();
                    if db_info.n_open_handles == 0 {
                        db_info.lock_geometry = None;
                    }
                    removed
                } else {
                    None
                }
            };
            drop(detach);
            if Arc::strong_count(&self.node.backing) == 1
                && let Err(e) = self.node.backing.close_explicit(delete_on_last)
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }

        // Release `shm_init_guard` BEFORE calling `maybe_prune_win_file_info`!
        drop(shm_init_guard);

        if remaining == 0 {
            maybe_prune_win_file_info(self.node.db_file_id, &self.node.db_info);
        }

        if let Some(e) = first_err {
            return Err(e);
        }
        Ok(())
    }
}

// ============================================================================
// Standard OS Filesystem VFS (`OsFile` & `OsVfs`)

static TEMPORARY_DIRECTORY: RwLock<Option<String>> = RwLock::new(None);

/// The process-wide temporary directory configured by SQLite's directory pragma.
pub fn temporary_directory() -> Option<String> {
    TEMPORARY_DIRECTORY.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// Replaces the process-wide directory. An empty pragma clears the override.
pub fn set_temporary_directory(directory: Option<String>) {
    *TEMPORARY_DIRECTORY.write().unwrap_or_else(std::sync::PoisonError::into_inner) = directory;
}
// ============================================================================

#[cfg(test)]
thread_local! {
    static TEST_OS_DIR_SYNC_COUNT: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

struct OsFile {
    file: RwLock<Option<File>>,
    closed: AtomicBool,
    path: Option<PathBuf>,
    /// The locking style of the VFS the file was opened with (`pLockingStyle`).
    style: UnixLockStyle,
    /// `pFile->lockingContext` of `dotlockIoMethods`: `<db>.lock`.
    dot_lock_path: Option<PathBuf>,
    delete_on_close: bool,
    readonly: bool,
    persist_wal: AtomicBool,
    /// UNIXFILE_PSOW: `psow` URI parameter of the main database (default
    /// SQLITE_POWERSAFE_OVERWRITE = 1), changed by SQLITE_FCNTL_POWERSAFE_OVERWRITE.
    psow: AtomicBool,
    pending_dir_sync: AtomicBool,
    /// `!(ctrlFlags & UNIXFILE_NOLOCK)`: only a main database (`verifyDbFile()` runs for it).
    verify_db_file: bool,
    /// `8_3_names=1` URI flag (`SQLITE_ENABLE_8_3_NAMES`, `os_unix.c:4544` -> `sqlite3FileSuffix3`).
    #[cfg(feature = "8-3-names")]
    enable_8_3_names: bool,
    #[cfg(windows)]
    mmap_size_max: AtomicI64,
    #[cfg(unix)]
    fetch_state: Arc<Mutex<fetch::FetchState>>,
    #[cfg(unix)]
    private_sorter_inode: bool,
    #[cfg(unix)]
    unlinked_sorter_file: bool,
    #[cfg(unix)]
    reusable_db_fd: bool,
    lock_geometry: LockGeometry,
    min_shm_granularity: usize,
    lock_level: Mutex<LockLevel>,
    #[cfg(feature = "setlk-timeout")]
    busy_timeout: Arc<AtomicU32>,
    #[cfg(feature = "setlk-timeout")]
    block_on_connect: AtomicBool,
    #[cfg(unix)]
    inode_key: (u64, u64),
    #[cfg(unix)]
    inode_info: Arc<Mutex<UnixInodeInfo>>,
    #[cfg(windows)]
    file_id: (u64, u64),
    #[cfg(windows)]
    file_info: Arc<Mutex<WinFileIdentityInfo>>,
}

impl OsFile {
    #[inline]
    fn file_guard(&self) -> Result<std::sync::RwLockReadGuard<'_, Option<File>>> {
        let guard = self
            .file
            .read()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
        if guard.is_none() {
            return Err(SqliteError::misuse("file handle already closed"));
        }
        Ok(guard)
    }

    #[inline]
    fn ensure_file_open(&self) -> Result<()> {
        drop(self.file_guard()?);
        Ok(())
    }

    #[inline]
    fn with_file<T>(&self, f: impl FnOnce(&File) -> Result<T>) -> Result<T> {
        let guard = self.file_guard()?;
        f(guard.as_ref().expect("file_guard checked is_some"))
    }
}

#[cfg(unix)]
impl OsFile {
    /// `unixFileLock()` (os_unix.c:1803-1845): a `unix-excl` file that is not read-only takes
    /// one process-wide write lock on the shared range instead of the byte-range lock asked
    /// for; the later calls do nothing. Any other file passes the request to `fcntl()`.
    fn posix_lock(
        &self,
        inode: &mut UnixInodeInfo,
        fd: std::os::fd::RawFd,
        l_type: i16,
        l_start: i64,
        l_len: i64,
        fallback_ioerr: i32,
    ) -> Result<()> {
        // posixUnlock reports a failed F_UNLCK request as the fixed SQLITE_IOERR_UNLOCK and a
        // failed downgrade to a shared lock as the fixed SQLITE_IOERR_RDLOCK (os_unix.c:2037-2042,
        // 2209-2218, 2227-2229, 2252-2258): sqliteErrorFromPosixError() is not applied, so
        // EAGAIN and friends do not become SQLITE_BUSY there.
        let fixed_error = l_type == sys::unix::F_UNLCK || fallback_ioerr == extended::SQLITE_IOERR_RDLOCK;
        let on_unlock_failure = |e: SqliteError| {
            if fixed_error { SqliteError::with_extended(fallback_ioerr, ErrorCode::IoErr.as_str()) } else { e }
        };
        if self.style == UnixLockStyle::Excl && !self.readonly {
            if !inode.b_process_lock {
                #[cfg(feature = "setlk-timeout")]
                let res = {
                    let tm = self.busy_timeout.load(AtomicOrdering::Relaxed);
                    sys::unix::set_posix_lock_timeout(
                        fd,
                        sys::unix::F_WRLCK,
                        self.lock_geometry.shared_first_offset() as i64,
                        self.lock_geometry.shared_size() as i64,
                        tm,
                        fallback_ioerr,
                    )
                };
                #[cfg(not(feature = "setlk-timeout"))]
                let res = sys::unix::set_posix_lock(
                    fd,
                    sys::unix::F_WRLCK,
                    self.lock_geometry.shared_first_offset() as i64,
                    self.lock_geometry.shared_size() as i64,
                    fallback_ioerr,
                );
                res.map_err(on_unlock_failure)?;
                inode.b_process_lock = true;
                inode.n_lock += 1;
            }
            return Ok(());
        }
        #[cfg(feature = "setlk-timeout")]
        {
            if self.block_on_connect.load(AtomicOrdering::Relaxed)
                && l_type == sys::unix::F_RDLCK
                && l_start == self.lock_geometry.shared_first_offset() as i64
                && l_len == self.lock_geometry.shared_size() as i64
            {
                return sys::unix::set_posix_lock_blocking(fd, l_type, l_start, l_len, fallback_ioerr)
                    .map_err(on_unlock_failure);
            }
            let tm = self.busy_timeout.load(AtomicOrdering::Relaxed);
            return sys::unix::set_posix_lock_timeout(fd, l_type, l_start, l_len, tm, fallback_ioerr)
                .map_err(on_unlock_failure);
        }
        #[cfg(not(feature = "setlk-timeout"))]
        sys::unix::set_posix_lock(fd, l_type, l_start, l_len, fallback_ioerr).map_err(on_unlock_failure)
    }
}

#[cfg(unix)]
impl OsFile {
    /// `dotlockLock()` (os_unix.c:2504-2550): "With dotfile locking, we really only support
    /// state (4): EXCLUSIVE. But we track the other locking levels internally."
    fn dotlock_lock(&self, level: LockLevel) -> Result<()> {
        let Some(lock_file) = self.dot_lock_path.as_deref() else {
            return Ok(());
        };
        let mut cur = self
            .lock_level
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
        // "If we have any lock, then the lock file already exists. All we have to do is adjust
        // our internal record of the lock level."
        if *cur > LockLevel::NoLock {
            *cur = level;
            return Ok(());
        }
        // "grab an exclusive lock": osMkdir(zLockFile, 0777)
        match sys::unix::dotlock_mkdir(lock_file) {
            Ok(()) => {
                *cur = level;
                Ok(())
            }
            Err(e) => {
                if e.raw_os_error() == Some(17) {
                    // EEXIST
                    return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
                }
                // sqliteErrorFromPosixError(tErrno, SQLITE_IOERR_LOCK)
                Err(match e.raw_os_error() {
                    Some(13 | 11 | 110 | 16 | 4 | 37) => {
                        SqliteError::new(ErrorCode::Busy, "database is locked")
                    }
                    Some(1) => SqliteError::new(ErrorCode::Perm, "access permission denied"),
                    _ => {
                        store_last_errno(&e);
                        SqliteError::with_extended(extended::SQLITE_IOERR_LOCK, ErrorCode::IoErr.as_str())
                    }
                })
            }
        }
    }

    /// `dotlockUnlock()` (os_unix.c:2562-2607): to downgrade to SHARED only the internal
    /// level changes; to NO_LOCK the lock directory is removed.
    fn dotlock_unlock(&self, target: LockLevel) -> Result<()> {
        let Some(lock_file) = self.dot_lock_path.as_deref() else {
            return Ok(());
        };
        let mut cur = self
            .lock_level
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
        if *cur == target {
            return Ok(());
        }
        if target == LockLevel::Shared {
            *cur = LockLevel::Shared;
            return Ok(());
        }
        // osRmdir(zLockFile)
        match sys::unix::dotlock_rmdir(lock_file) {
            Ok(()) => {}
            Err(e) if e.raw_os_error() == Some(2) => return Ok(()),
            Err(e) => {
                store_last_errno(&e);
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_UNLOCK,
                    ErrorCode::IoErr.as_str(),
                ));
            }
        }
        *cur = LockLevel::NoLock;
        Ok(())
    }
}

impl Drop for OsFile {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl VfsFile for OsFile {
    #[cfg(unix)]
    fn lock_readonly_wal_exclusive(&self, shm: &WalShm) -> Option<Result<()>> {
        use std::os::fd::AsRawFd;

        if !self.readonly {
            return None;
        }
        let fd = match self.with_file(|file| Ok(file.as_raw_fd())) {
            Ok(fd) => fd,
            Err(error) => return Some(Err(error)),
        };
        shm.with_unix_backing(fd, |backing| {
            let mut file_lock = self
                .lock_level
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
            if *file_lock != LockLevel::Shared {
                return Ok(None);
            }
            let mut inode = self
                .inode_info
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode lock"))?;
            if !inode.shm_node.as_ref().is_some_and(|node| {
                std::ptr::eq(backing, node.backing.as_ref())
                    && node.dms_locked.load(AtomicOrdering::Acquire)
            }) {
                return Ok(None);
            }

            // unixLock checks local sharing before consulting the attached SHM DMS.
            if inode.e_file_lock != *file_lock || inode.n_shared > 1 {
                return Err(SqliteError::new(ErrorCode::Busy, ErrorCode::Busy.as_str()));
            }
            let peer = backing.with_file(|file| {
                let probe = sys::unix::get_posix_lock_type(
                    file.as_raw_fd(),
                    sys::unix::UNIX_SHM_DMS,
                    1,
                    extended::SQLITE_IOERR_LOCK,
                );
                // unixIsSharingShmNode treats an inconclusive probe as sharing.
                Ok(!matches!(probe, Ok(sys::unix::F_UNLCK)))
            })?;
            if peer {
                return Err(SqliteError::new(ErrorCode::Busy, ErrorCode::Busy.as_str()));
            }

            // C upgrades from SHARED directly on the shared byte range. Only a
            // RESERVED-to-EXCLUSIVE upgrade takes the Pending byte first.
            sys::unix::set_posix_lock(
                fd,
                sys::unix::F_WRLCK,
                self.lock_geometry.shared_first_offset() as i64,
                self.lock_geometry.shared_size() as i64,
                extended::SQLITE_IOERR_LOCK,
            )?;
            *file_lock = LockLevel::Exclusive;
            inode.e_file_lock = LockLevel::Exclusive;
            Ok(Some(()))
        })
    }

    fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        if let Err(error) = self.ensure_file_open() {
            return Some(Err(error));
        }
        if *mode < 0 {
            *mode = i32::from(self.persist_wal.load(AtomicOrdering::Relaxed));
        } else {
            self.persist_wal.store(*mode != 0, AtomicOrdering::Relaxed);
        }
        Some(Ok(()))
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        if *mode < 0 {
            *mode = i32::from(self.psow.load(AtomicOrdering::Relaxed));
        } else {
            self.psow.store(*mode != 0, AtomicOrdering::Relaxed);
        }
        Some(Ok(()))
    }

    /// unixFileControl(SQLITE_FCNTL_VFSNAME): `sqlite3_mprintf("%s", pFile->pVfs->zName)`.
    #[cfg(unix)]
    fn vfs_name_stack(&self) -> Option<String> {
        Some("unix".to_owned())
    }

    /// unixFileControl(SQLITE_FCNTL_TEMPFILENAME): "unixGetTempname(pFile->pVfs->mxPathname,
    /// zTFile); *(char**)pArg = zTFile; return SQLITE_OK;" (an empty name when it fails)
    #[cfg(unix)]
    fn temp_filename(&self) -> Option<String> {
        Some(sys::unix::unix_get_tempname().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default())
    }

    #[cfg(unix)]
    fn null_io(&self) -> Result<()> {
        // os_unix.c:4179-4183 (trunk fe0b2bc): close the OS descriptor immediately so later
        // close() sees `h < 0` and does not park a reused fd on pending_close_fds.
        let mut guard = self
            .file
            .write()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
        let _ = guard.take();
        Ok(())
    }

    #[cfg(feature = "filestat")]
    fn filestat(&self) -> Option<String> {
        use std::fmt::Write;
        const LOCK_NAMES: [&str; 4] = ["SHARED", "RESERVED", "PENDING", "EXCLUSIVE"];
        let mut out = String::new();
        #[cfg(unix)]
        let fd: i32 = {
            use std::os::fd::AsRawFd;
            self.file
                .read()
                .ok()
                .and_then(|g| g.as_ref().map(AsRawFd::as_raw_fd))
                .unwrap_or(-1)
        };
        #[cfg(not(unix))]
        let fd: i32 = -1;
        let _ = write!(out, "{{\"h\":{fd},\"vfs\":\"{}\"", self.style.vfs_name());
        let level = self.lock_level();
        if level != LockLevel::NoLock {
            let idx = (level as usize).saturating_sub(1).min(3);
            let _ = write!(out, ",\"eFileLock\":\"{}\"", LOCK_NAMES[idx]);
            #[cfg(unix)]
            if fd >= 0
                && let Some(pal) = unix_posix_advisory_locks(fd, self.lock_geometry.pending_byte_offset() as i64)
            {
                let _ = write!(out, ",\"pal\":\"{pal}\"");
            }
        }
        #[cfg(unix)]
        if let Ok(inode) = self.inode_info.lock() {
            let _ = write!(
                out,
                ",\"inode\":{{\"nRef\":{},\"nShared\":{}",
                inode.n_open_handles, inode.n_shared
            );
            if inode.e_file_lock != LockLevel::NoLock {
                let idx = (inode.e_file_lock as usize).saturating_sub(1).min(3);
                let _ = write!(out, ",\"eFileLock\":\"{}\"", LOCK_NAMES[idx]);
            }
            if !inode.pending_close_fds.is_empty() || !inode.reusable_db_fds.is_empty() {
                use std::os::fd::AsRawFd;
                out.push_str(",\"unusedFd\":[");
                let mut first = true;
                for f in inode
                    .pending_close_fds
                    .iter()
                    .chain(inode.reusable_db_fds.iter().map(|(f, _)| f))
                {
                    if !first {
                        out.push(',');
                    }
                    first = false;
                    let ufd = f.as_raw_fd();
                    let _ = write!(out, "{{\"fd\":{ufd}");
                    if let Some(pal) =
                        unix_posix_advisory_locks(ufd, self.lock_geometry.pending_byte_offset() as i64)
                    {
                        let _ = write!(out, ",\"pal\":\"{pal}\"");
                    }
                    out.push('}');
                }
                out.push(']');
            }
            out.push('}');
        }
        out.push('}');
        Some(out)
    }

    #[cfg(unix)]
    fn has_moved(&self) -> Result<bool> {
        use std::os::unix::fs::MetadataExt;

        self.ensure_file_open()?;
        Ok(self.path.as_deref().is_some_and(|path| {
            // Unix fileHasMoved compares the current path's inode with the
            // inode recorded from the open descriptor.
            std::fs::metadata(path).map_or(true, |meta| meta.ino() != self.inode_key.1)
        }))
    }

    #[cfg(feature = "setlk-timeout")]
    fn file_control_int(&self, op: i32, arg: &mut i32) -> Option<Result<()>> {
        // os_unix.c:4227-4244 (`SQLITE_ENABLE_SETLK_TIMEOUT=1`)
        match op {
            sqliters_types::SQLITE_FCNTL_LOCK_TIMEOUT => {
                let old = self.busy_timeout.load(AtomicOrdering::Relaxed) as i32;
                let new_val = if *arg < 0 { 0x7fff_ffff } else { *arg as u32 };
                self.busy_timeout.store(new_val, AtomicOrdering::Relaxed);
                *arg = old;
                Some(Ok(()))
            }
            sqliters_types::SQLITE_FCNTL_BLOCK_ON_CONNECT => {
                self.block_on_connect.store(*arg != 0, AtomicOrdering::Relaxed);
                Some(Ok(()))
            }
            _ => None,
        }
    }

    fn set_chunk_size(&self, size: u32) -> Result<()> {
        self.ensure_file_open()?;
        #[cfg(unix)]
        {
            // unixFileControl(): "case SQLITE_FCNTL_CHUNK_SIZE: pFile->szChunk = *(int *)pArg;"
            fetch::set_chunk_size(&self.fetch_state, size)
        }
        #[cfg(windows)]
        {
            let _ = size;
            Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))
        }
    }

    fn size_hint(&self, size: u64) -> Result<()> {
        #[cfg(unix)]
        {
            self.with_file(|file| fetch::size_hint(&self.fetch_state, file, size))
        }
        #[cfg(windows)]
        {
            let _ = size;
            Ok(())
        }
    }

    fn supports_fetch(&self) -> bool {
        cfg!(unix)
    }

    fn mmap_size(&self, new_limit: i64) -> Result<Option<i64>> {
        self.with_file(|file| {
            #[cfg(unix)]
            {
                fetch::set_limit(&self.fetch_state, file, new_limit).map(Some)
            }
            #[cfg(windows)]
            {
                let _ = file;
                let old = if new_limit >= 0 {
                    self.mmap_size_max.swap(new_limit.min(SQLITE_MAX_MMAP_SIZE), AtomicOrdering::Relaxed)
                } else {
                    self.mmap_size_max.load(AtomicOrdering::Relaxed)
                };
                Ok(Some(old))
            }
        })
    }

    fn fetch(&self, offset: u64, amount: usize) -> Result<Option<FetchPage>> {
        self.with_file(|file| {
            #[cfg(unix)]
            {
                fetch::fetch(&self.fetch_state, file, offset, amount)
            }
            #[cfg(windows)]
            {
                let _ = (file, offset, amount);
                Ok(None)
            }
        })
    }

    fn supports_fetch_range(&self) -> bool {
        #[cfg(unix)]
        { self.private_sorter_inode }
        #[cfg(windows)]
        { false }
    }

    fn fetch_range(&self, offset: u64, amount: usize) -> Result<Option<FetchRange>> {
        self.with_file(|file| {
            #[cfg(unix)]
            {
                // Long-lived live ranges are confined to anonymous O_TMPFILE
                // inodes that have never had a name. Their truncate path shares
                // the fetch-state mutex with every range copy.
                if !self.private_sorter_inode {
                    return Ok(None);
                }
                fetch::fetch_range(&self.fetch_state, file, offset, amount)
                    .map(|range| range.map(|range| FetchRange(FetchRangeSource::Unix(range))))
            }
            #[cfg(windows)]
            { let _ = (file, offset, amount); Ok(None) }
        })
    }

    fn supports_sorter_range(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.unlinked_sorter_file {
            return sys::unix::can_copy_self_bytes();
        }
        self.supports_fetch_range()
    }

    fn set_sorter_chunk_size(&self, size: u32) -> Result<()> {
        #[cfg(unix)]
        if self.unlinked_sorter_file {
            self.ensure_file_open()?;
            return fetch::set_chunk_size(&self.fetch_state, size);
        }
        self.set_chunk_size(size)
    }

    fn fetch_sorter_range(self: Arc<Self>, offset: u64, amount: usize) -> Result<Option<FetchRange>> {
        #[cfg(target_os = "linux")]
        if self.unlinked_sorter_file {
            if !sys::unix::can_copy_self_bytes() {
                return Ok(None);
            }
            // Keep the named mapping lease but copy only through the kernel.
            let range = self.with_file(|file| fetch::fetch_range(&self.fetch_state, file, offset, amount))?;
            return Ok(range.map(|range| FetchRange(FetchRangeSource::KernelCopy(range, self))));
        }
        self.fetch_range(offset, amount)
    }

    fn fetch_worker_sorter_range(self: Arc<Self>, offset: u64, amount: usize) -> Result<Option<FetchRange>> {
        #[cfg(target_os = "linux")]
        if self.unlinked_sorter_file {
            return self.fetch_sorter_range(offset, amount);
        }
        if self.supports_fetch_range() {
            self.fetch_range(offset, amount)
        } else {
            Ok(None)
        }
    }

    fn unfetch_all(&self) -> Result<()> {
        self.ensure_file_open()?;
        #[cfg(unix)]
        fetch::unfetch_all(&self.fetch_state)?;
        Ok(())
    }
    fn read_is_fully_mapped(&self, offset: u64, len: usize) -> bool {
        #[cfg(unix)]
        {
            fetch::is_fully_mapped(&self.fetch_state, offset, len)
        }
        #[cfg(windows)]
        {
            let _ = (offset, len);
            false
        }
    }

    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        self.with_file(|file| {
            #[cfg(unix)]
            {
                // os_unix.c:3553-3568 (`unixRead`): serve mapped prefix from pMapRegion before
                // falling back to seekAndRead (`pread`).
                let mapped = fetch::read_mapped(&self.fetch_state, buf, offset)?;
                if mapped == buf.len() {
                    return Ok(mapped);
                }
                let tail = sys::unix::pread_until_eof(file, &mut buf[mapped..], offset + mapped as u64)?;
                Ok(mapped + tail)
            }
            #[cfg(windows)]
            {
                sys::windows::pread_until_eof(file, buf, offset)
            }
        })
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        if self.readonly {
            return Err(SqliteError::readonly("attempt to write a readonly file"));
        }
        self.with_file(|file| {
            #[cfg(unix)]
            {
                if self.private_sorter_inode || self.unlinked_sorter_file {
                    fetch::write_private_sorter(&self.fetch_state, file, buf, offset)
                } else {
                    sys::unix::pwrite_all(file, buf, offset, extended::SQLITE_IOERR_WRITE)
                }
            }
            #[cfg(windows)]
            {
                sys::windows::pwrite_all(file, buf, offset, extended::SQLITE_IOERR_WRITE)
            }
        })
    }

    #[cfg(unix)]
    fn supports_vectored_write(&self) -> bool {
        !self.readonly && !self.private_sorter_inode && !self.unlinked_sorter_file
    }

    #[cfg(unix)]
    fn write_vectored_at(&self, bufs: &[&[u8]], offset: u64) -> Result<()> {
        if self.readonly {
            return Err(SqliteError::readonly("attempt to write a readonly file"));
        }
        self.with_file(|file| {
            if self.private_sorter_inode || self.unlinked_sorter_file {
                let mut cur = offset;
                for buf in bufs {
                    fetch::write_private_sorter(&self.fetch_state, file, buf, cur)?;
                    cur = cur.saturating_add(buf.len() as u64);
                }
                Ok(())
            } else {
                sys::unix::pwritev_all(file, bufs, offset, extended::SQLITE_IOERR_WRITE)
            }
        })
    }

    fn truncate(&self, size: u64) -> Result<()> {
        if self.readonly {
            return Err(SqliteError::readonly("attempt to truncate a readonly file"));
        }
        self.with_file(|file| {
            #[cfg(unix)]
            {
                fetch::truncate(&self.fetch_state, file, size)
            }
            #[cfg(windows)]
            {
                use std::os::windows::io::AsRawHandle;
                sys::windows::truncate_handle(
                    file.as_raw_handle(),
                    size,
                    extended::SQLITE_IOERR_TRUNCATE,
                )
            }
        })
    }

    fn sync(&self, flags: SyncFlags) -> Result<()> {
        self.sync_file_only(flags)?;
        self.sync_dir_if_pending()
    }

    fn sync_file_only(&self, flags: SyncFlags) -> Result<()> {
        self.with_file(|file| {
            #[cfg(unix)]
            {
                sys::unix::sync_fd(
                    file,
                    matches!(flags, SyncFlags::Full | SyncFlags::FullDataOnly),
                    matches!(flags, SyncFlags::DataOnly | SyncFlags::FullDataOnly),
                )?;
            }
            #[cfg(windows)]
            {
                let res = match flags {
                    SyncFlags::DataOnly | SyncFlags::FullDataOnly => file.sync_data(),
                    SyncFlags::Normal | SyncFlags::Full => file.sync_all(),
                };
                res.map_err(|_e| {
                    SqliteError::with_extended(extended::SQLITE_IOERR_FSYNC, ErrorCode::IoErr.as_str())
                })?;
            }
            Ok(())
        })
    }

    fn sync_dir_if_pending(&self) -> Result<()> {
        if self.pending_dir_sync.swap(false, AtomicOrdering::SeqCst)
            && let Some(ref p) = self.path
            && let Some(parent) = p.parent()
        {
            let dir_target = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            // (unixSync: "Many systems (examples: AIX) are unable to fsync a directory, so
            // ignore errors on the fsync")
            #[cfg(unix)]
            {
                let _ = sys::unix::sync_directory(dir_target);
            }
            #[cfg(not(unix))]
            {
                if let Ok(dir) = File::open(dir_target) {
                    let _ = dir.sync_all();
                }
            }
            #[cfg(test)]
            TEST_OS_DIR_SYNC_COUNT.with(|c| c.set(c.get() + 1));
        }
        Ok(())
    }

    fn file_size(&self) -> Result<u64> {
        let meta = self
            .with_file(|f| {
                #[cfg(unix)]
                {
                    Ok(sys::unix::fstat(f))
                }
                #[cfg(not(unix))]
                {
                    Ok(f.metadata())
                }
            })?
            .map_err(|e| {
                store_last_errno(&e);
                SqliteError::with_extended(extended::SQLITE_IOERR_FSTAT, ErrorCode::IoErr.as_str())
            })?;
        // unixFileSize() (os_unix.c:4018-4034): "*pSize = buf.st_size; ... if( *pSize==1 )
        // *pSize = 0;" (a one-byte file counts as empty, ticket #3260)
        Ok(if meta.len() == 1 { 0 } else { meta.len() })
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        if level == LockLevel::NoLock {
            return Ok(());
        }
        #[cfg(unix)]
        match self.style {
            // nolockLock(): "return SQLITE_OK"
            UnixLockStyle::None => return Ok(()),
            UnixLockStyle::Dotfile => return self.dotlock_lock(level),
            UnixLockStyle::Posix | UnixLockStyle::Excl => {}
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let fd = self.with_file(|f| Ok(f.as_raw_fd()))?;
            let pending_byte = self.lock_geometry.pending_byte_offset() as i64;
            let reserved_byte = self.lock_geometry.reserved_byte_offset() as i64;
            let shared_first = self.lock_geometry.shared_first_offset() as i64;
            let shared_size = self.lock_geometry.shared_size() as i64;

            // Follow SQLite's transition rule: always enter SHARED before RESERVED/EXCLUSIVE.
            {
                let file_lock = self
                    .lock_level
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
                if *file_lock >= level {
                    return Ok(());
                }
                if *file_lock == LockLevel::NoLock && level > LockLevel::Shared {
                    drop(file_lock);
                    self.lock(LockLevel::Shared)?;
                }
            }

            let mut file_lock = self
                .lock_level
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
            if *file_lock >= level {
                return Ok(());
            }

            let mut inode = self
                .inode_info
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode lock"))?;

            // In-process conflict check (`unixLock` in `sqlite/src/os_unix.c`)
            if *file_lock != inode.e_file_lock
                && (inode.e_file_lock >= LockLevel::Pending || level > LockLevel::Shared)
            {
                return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
            }

            // In-process shared lock reuse
            if level == LockLevel::Shared
                && (inode.e_file_lock == LockLevel::Shared
                    || inode.e_file_lock == LockLevel::Reserved)
            {
                *file_lock = LockLevel::Shared;
                inode.n_shared += 1;
                inode.n_lock += 1;
                return Ok(());
            }

            // PENDING_BYTE is taken when entering SHARED and when upgrading RESERVED -> EXCLUSIVE
            // (`unixLock`, os_unix.c:1972-1991: `eFileLock==SHARED_LOCK || (eFileLock==
            // EXCLUSIVE_LOCK && pFile->eFileLock==RESERVED_LOCK)`). A direct SHARED -> EXCLUSIVE
            // request takes no PENDING, so `nShared>1` (os_unix.c:2030) leaves the file lock level
            // unchanged (pendingrace-1.3).
            if level == LockLevel::Shared
                || (level == LockLevel::Exclusive && *file_lock == LockLevel::Reserved)
            {
                let l_type = if level == LockLevel::Shared {
                    sys::unix::F_RDLCK
                } else {
                    sys::unix::F_WRLCK
                };
                self.posix_lock(&mut inode, 
                    fd,
                    l_type,
                    pending_byte,
                    1,
                    extended::SQLITE_IOERR_LOCK,
                )?;
                if level == LockLevel::Exclusive {
                    *file_lock = LockLevel::Pending;
                    inode.e_file_lock = LockLevel::Pending;
                }
            }

            if level == LockLevel::Shared {
                let shared_res = self.posix_lock(&mut inode, 
                    fd,
                    sys::unix::F_RDLCK,
                    shared_first,
                    shared_size,
                    extended::SQLITE_IOERR_LOCK,
                );
                let unlock_pending_res = self.posix_lock(&mut inode, 
                    fd,
                    sys::unix::F_UNLCK,
                    pending_byte,
                    1,
                    extended::SQLITE_IOERR_UNLOCK,
                );
                shared_res?;
                unlock_pending_res?;

                *file_lock = LockLevel::Shared;
                inode.e_file_lock = LockLevel::Shared;
                inode.n_lock += 1;
                inode.n_shared = 1;
                return Ok(());
            }

            if level == LockLevel::Exclusive && inode.n_shared > 1 {
                return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
            }

            let (start, len) = match level {
                LockLevel::Reserved => (reserved_byte, 1),
                LockLevel::Pending => (pending_byte, 1),
                LockLevel::Exclusive => (shared_first, shared_size),
                LockLevel::NoLock | LockLevel::Shared => unreachable!(),
            };
            self.posix_lock(&mut inode, 
                fd,
                sys::unix::F_WRLCK,
                start,
                len,
                extended::SQLITE_IOERR_LOCK,
            )?;

            *file_lock = level;
            inode.e_file_lock = level;
            Ok(())
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;

            let raw = self.file_ref()?.as_raw_handle();
            let pending_byte = self.lock_geometry.pending_byte_offset();
            let reserved_byte = self.lock_geometry.reserved_byte_offset();
            let shared_first = self.lock_geometry.shared_first_offset();
            let shared_size = self.lock_geometry.shared_size();

            {
                let cur = self
                    .lock_level
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
                if *cur >= level {
                    return Ok(());
                }
                if *cur == LockLevel::NoLock && level > LockLevel::Shared {
                    drop(cur);
                    self.lock(LockLevel::Shared)?;
                }
            }

            let mut cur = self
                .lock_level
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
            if *cur >= level {
                return Ok(());
            }

            if level == LockLevel::Shared {
                sys::windows::lock_file_range(
                    raw,
                    pending_byte,
                    1,
                    false,
                    extended::SQLITE_IOERR_LOCK,
                )?;
                let shared_res = sys::windows::lock_file_range(
                    raw,
                    shared_first,
                    shared_size,
                    false,
                    extended::SQLITE_IOERR_LOCK,
                );
                let unlock_pending = sys::windows::unlock_file_range(
                    raw,
                    pending_byte,
                    1,
                    extended::SQLITE_IOERR_UNLOCK,
                );
                shared_res?;
                unlock_pending?;
                *cur = LockLevel::Shared;
                return Ok(());
            }

            if level == LockLevel::Reserved {
                sys::windows::lock_file_range(
                    raw,
                    reserved_byte,
                    1,
                    true,
                    extended::SQLITE_IOERR_LOCK,
                )?;
                *cur = LockLevel::Reserved;
                return Ok(());
            }

            if *cur < LockLevel::Pending {
                sys::windows::lock_file_range(
                    raw,
                    pending_byte,
                    1,
                    true,
                    extended::SQLITE_IOERR_LOCK,
                )?;
                *cur = LockLevel::Pending;
            }
            if level == LockLevel::Pending {
                return Ok(());
            }

            // Win32 cannot upgrade SHARED->EXCLUSIVE in place: release SHARED first (`winLock`).
            sys::windows::unlock_file_range(
                raw,
                shared_first,
                shared_size,
                extended::SQLITE_IOERR_UNLOCK,
            )?;
            match sys::windows::lock_file_range(
                raw,
                shared_first,
                shared_size,
                true,
                extended::SQLITE_IOERR_LOCK,
            ) {
                Ok(()) => {
                    *cur = LockLevel::Exclusive;
                    Ok(())
                }
                Err(err) => {
                    let _ = sys::windows::lock_file_range(
                        raw,
                        shared_first,
                        shared_size,
                        false,
                        extended::SQLITE_IOERR_LOCK,
                    );
                    Err(err)
                }
            }
        }
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        let target = level.min(LockLevel::Shared);
        #[cfg(unix)]
        match self.style {
            // nolockUnlock(): "return SQLITE_OK"
            UnixLockStyle::None => return Ok(()),
            UnixLockStyle::Dotfile => return self.dotlock_unlock(target),
            UnixLockStyle::Posix | UnixLockStyle::Excl => {}
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let pending_byte = self.lock_geometry.pending_byte_offset() as i64;
            let shared_first = self.lock_geometry.shared_first_offset() as i64;
            let shared_size = self.lock_geometry.shared_size() as i64;

            let mut file_lock = self
                .lock_level
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
            if *file_lock <= target {
                return Ok(());
            }
            let fd = self.with_file(|f| Ok(f.as_raw_fd()))?;

            let unlock_res = {
                let mut inode = self
                    .inode_info
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode lock"))?;

                if *file_lock > LockLevel::Shared {
                    if target == LockLevel::Shared {
                        self.posix_lock(&mut inode, 
                            fd,
                            sys::unix::F_RDLCK,
                            shared_first,
                            shared_size,
                            extended::SQLITE_IOERR_RDLOCK,
                        )?;
                    }
                    // Release both PENDING_BYTE and RESERVED_BYTE (contiguous 2-byte range)
                    self.posix_lock(&mut inode, 
                        fd,
                        sys::unix::F_UNLCK,
                        pending_byte,
                        2,
                        extended::SQLITE_IOERR_UNLOCK,
                    )?;
                    inode.e_file_lock = LockLevel::Shared;
                    *file_lock = LockLevel::Shared;
                }

                let mut res = Ok(());
                if target == LockLevel::NoLock {
                    inode.n_shared = inode.n_shared.saturating_sub(1);
                    if inode.n_shared == 0 {
                        res = self.posix_lock(&mut inode, 
                            fd,
                            sys::unix::F_UNLCK,
                            0,
                            0,
                            extended::SQLITE_IOERR_UNLOCK,
                        );
                        inode.e_file_lock = LockLevel::NoLock;
                    }
                    inode.n_lock = inode.n_lock.saturating_sub(1);
                    if inode.n_lock == 0 && !inode.has_active_shm_node {
                        // Closing a descriptor releases process-wide POSIX locks. Keep lock
                        // acquisition serialized until all descriptors have been closed.
                        let closed = close_unix_files(inode.take_pending_files());
                        res = res.and(closed);
                    }
                    *file_lock = LockLevel::NoLock;
                }
                res
            };

            drop(file_lock);
            maybe_prune_unix_inode(self.inode_key, &self.inode_info);
            unlock_res
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;

            let mut cur = self
                .lock_level
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
            if *cur <= target {
                return Ok(());
            }
            let raw = self.file_ref()?.as_raw_handle();
            let pending_byte = self.lock_geometry.pending_byte_offset();
            let reserved_byte = self.lock_geometry.reserved_byte_offset();
            let shared_first = self.lock_geometry.shared_first_offset();
            let shared_size = self.lock_geometry.shared_size();

            if *cur == LockLevel::Exclusive {
                sys::windows::unlock_file_range(
                    raw,
                    shared_first,
                    shared_size,
                    extended::SQLITE_IOERR_UNLOCK,
                )?;
                if target == LockLevel::Shared {
                    sys::windows::lock_file_range(
                        raw,
                        shared_first,
                        shared_size,
                        false,
                        extended::SQLITE_IOERR_RDLOCK,
                    )?;
                }
                *cur = LockLevel::Pending;
            }
            if *cur >= LockLevel::Pending {
                let _ = sys::windows::unlock_file_range(
                    raw,
                    pending_byte,
                    1,
                    extended::SQLITE_IOERR_UNLOCK,
                );
            }
            if *cur >= LockLevel::Reserved {
                let _ = sys::windows::unlock_file_range(
                    raw,
                    reserved_byte,
                    1,
                    extended::SQLITE_IOERR_UNLOCK,
                );
            }
            if target == LockLevel::NoLock && *cur >= LockLevel::Shared {
                sys::windows::unlock_file_range(
                    raw,
                    shared_first,
                    shared_size,
                    extended::SQLITE_IOERR_UNLOCK,
                )?;
            }
            *cur = target;
            Ok(())
        }
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        #[cfg(unix)]
        match self.style {
            // nolockCheckReservedLock(): "*pResOut = 0; return SQLITE_OK"
            UnixLockStyle::None => return Ok(false),
            // dotlockCheckReservedLock() (os_unix.c:2445-2460)
            UnixLockStyle::Dotfile => {
                if self.lock_level() >= LockLevel::Shared {
                    return Ok(false);
                }
                return Ok(self
                    .dot_lock_path
                    .as_deref()
                    .is_some_and(|p| sys::unix::access_exists(p)));
            }
            UnixLockStyle::Posix | UnixLockStyle::Excl => {}
        }
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            let fd = self.with_file(|f| Ok(f.as_raw_fd()))?;
            {
                let inode = self
                    .inode_info
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode lock"))?;
                if inode.e_file_lock > LockLevel::Shared {
                    return Ok(true);
                }
                // unixCheckReservedLock(): "if( !reserved && !pFile->pInode->bProcessLock )"
                if inode.b_process_lock {
                    return Ok(false);
                }
            }
            sys::unix::check_reserved_lock(fd, self.lock_geometry.reserved_byte_offset())
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawHandle;
            if self.lock_level() >= LockLevel::Reserved {
                return Ok(true);
            }
            let raw = self.file_ref()?.as_raw_handle();
            let reserved_byte = self.lock_geometry.reserved_byte_offset();
            match sys::windows::lock_file_range(
                raw,
                reserved_byte,
                1,
                true,
                extended::SQLITE_IOERR_CHECKRESERVEDLOCK,
            ) {
                Ok(()) => {
                    let _ = sys::windows::unlock_file_range(
                        raw,
                        reserved_byte,
                        1,
                        extended::SQLITE_IOERR_CHECKRESERVEDLOCK,
                    );
                    Ok(false)
                }
                Err(e) if e.code == ErrorCode::Busy => Ok(true),
                Err(other) => Err(other),
            }
        }
    }

    fn lock_level(&self) -> LockLevel {
        self.lock_level
            .lock()
            .map(|g| *g)
            .unwrap_or(LockLevel::NoLock)
    }

    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.ensure_file_open()?;
        let guard = self
            .lock_level
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned file lock"))?;
        Ok(Some(*guard))
    }

    fn close(&mut self) -> Result<()> {
        if self.closed.swap(true, AtomicOrdering::AcqRel) {
            return Ok(());
        }

        // unixClose: "verifyDbFile(pFile);" first (os_unix.c:2349)
        #[cfg(unix)]
        if self.verify_db_file {
            sys::unix::verify_db_file_fstat();
        }
        // unixClose unmaps before closing the descriptor. A caller must return
        // all xFetch leases first; retain their owner defensively if it did not.
        #[cfg(unix)]
        let _ = fetch::unfetch_all(&self.fetch_state);
        let unlock_res = self.unlock(LockLevel::NoLock);
        let mut first_err = unlock_res.err();

        let maybe_file = self
            .file
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .take();

        #[cfg(unix)]
        {
            let close_res = {
                let mut inode = self
                    .inode_info
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode lock"))?;
                inode.n_open_handles = inode.n_open_handles.saturating_sub(1);
                if inode.n_open_handles == 0 && inode.b_process_lock {
                    // releaseInodeInfo(): the last reference closes the descriptor, which ends
                    // the process-wide lock
                    inode.b_process_lock = false;
                    inode.n_lock = inode.n_lock.saturating_sub(1);
                }
                // os_unix.c:2359 (trunk fe0b2bc): `if( pFile->h >= 0 )` — if the descriptor was
                // already closed by SQLITE_FCNTL_NULL_IO, do not park it on the pending-close
                // list (otherwise a reused fd number would be closed when the last lock drops).
                if let Some(f) = maybe_file {
                    if inode.n_lock > 0 || inode.has_active_shm_node {
                        if self.reusable_db_fd {
                            inode.reusable_db_fds.push((f, self.readonly));
                        } else {
                            inode.pending_close_fds.push(f);
                        }
                        Ok(())
                    } else {
                        let mut closed = inode.take_pending_files();
                        closed.push(f);
                        if inode.n_open_handles == 0 && inode.shm_node.is_none() {
                            inode.lock_geometry = None;
                        }
                        close_unix_files(closed)
                    }
                } else {
                    if inode.n_open_handles == 0 && inode.shm_node.is_none() {
                        inode.lock_geometry = None;
                    }
                    Ok(())
                }
            };
            if let Err(e) = close_res
                && first_err.is_none()
            {
                first_err = Some(e);
            }
            maybe_prune_unix_inode(self.inode_key, &self.inode_info);
        }

        #[cfg(windows)]
        if let Some(f) = maybe_file {
            if let Ok(mut info) = self.file_info.lock() {
                info.n_open_handles = info.n_open_handles.saturating_sub(1);
                if info.n_open_handles == 0 && info.shm_node.is_none() {
                    info.lock_geometry = None;
                }
            }
            maybe_prune_win_file_info(self.file_id, &self.file_info);
            if let Err(e) = sys::windows::close_file_handle(f)
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }

        if self.delete_on_close
            && let Some(ref p) = self.path
            && let Err(e) = fs::remove_file(p)
            && e.kind() != ErrorKind::NotFound
            && first_err.is_none()
        {
            first_err = Some(SqliteError::with_extended(
                extended::SQLITE_IOERR_DELETE,
                ErrorCode::IoErr.as_str(),
            ));
        }

        match first_err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        let file_guard = self.file_guard()?;
        let db_file = file_guard.as_ref().expect("file_guard checked is_some");
        let db_path = self
            .path
            .as_ref()
            .ok_or_else(|| SqliteError::misuse("cannot open WAL-index on unnamed OS file"))?;

        let mut shm_os = db_path.as_os_str().to_os_string();
        shm_os.push("-shm");
        #[cfg(feature = "8-3-names")]
        if self.enable_8_3_names
            && let Some(s) = shm_os.to_str()
        {
            let mut shortened = s.to_owned();
            apply_8_3_suffix_vfs(&mut shortened);
            shm_os = std::ffi::OsString::from(shortened);
        }
        let shm_path = PathBuf::from(shm_os);
        let conn_id = NEXT_CONNECTION_ID.fetch_add(1, AtomicOrdering::Relaxed);

        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            use std::os::unix::fs::MetadataExt;

            // Verify `.db` FD still corresponds to `self.inode_key` and resides on a local FS.
            let db_meta = db_file.metadata().map_err(|e| {
                store_last_errno(&e);
                SqliteError::with_extended(extended::SQLITE_IOERR_FSTAT, ErrorCode::IoErr.as_str())
            })?;
            if (db_meta.dev(), db_meta.ino()) != self.inode_key {
                return Err(SqliteError::with_extended(
                    extended::SQLITE_READONLY_DBMOVED,
                    "database file identity changed since open",
                ));
            }
            // `if( pInode->bProcessLock==0 ){ ...open the -shm file... }`: with the process-wide
            // lock (`unix-excl`) the wal-index lives in heap memory, no -shm file exists
            // (os_unix.c:5034, 5139).
            let heap_entry = {
                let mut inode = self
                    .inode_info
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode mutex"))?;
                // unixOpenSharedMemory (os_unix.c:5003): "if( osFstat(pDbFd->h, &sStat) ){ rc =
                // SQLITE_IOERR_FSTAT;" runs where C has no shm node yet for the inode
                if inode.heap_shm_entry.is_none()
                    && inode.b_process_lock
                    && sys::unix::verify_db_file_fstat_fails()
                {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_FSTAT,
                        ErrorCode::IoErr.as_str(),
                    ));
                }
                if inode.b_process_lock {
                    Some(Arc::clone(
                        inode.heap_shm_entry.get_or_insert_with(|| Arc::new(MemEntry::new())),
                    ))
                } else {
                    None
                }
            };
            if let Some(entry) = heap_entry {
                return open_heap_wal_shm(&entry, self.readonly, SHM_CHUNK_SIZE, options);
            }
            sys::unix::verify_local_filesystem_for_shm(db_file.as_raw_fd())?;

            // Serialize `UnixShmNode` attachment per `.db` inode WITHOUT holding `UnixInodeInfo`
            // across blocking OS syscalls (`open`, `ftruncate`, `fcntl`).
            let shm_init_mutex = {
                let inode = self
                    .inode_info
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode mutex"))?;
                Arc::clone(&inode.shm_init_lock)
            };
            let _shm_init_guard = shm_init_mutex
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned shm init mutex"))?;

            // Fast path: check if an active `UnixShmNode` is already attached to this `.db` inode.
            let existing_node = {
                let inode = self
                    .inode_info
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode mutex"))?;
                inode.shm_node.clone()
            };

            if existing_node.is_none() && sys::unix::verify_db_file_fstat_fails() {
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_FSTAT,
                    ErrorCode::IoErr.as_str(),
                ));
            }
            if let Some(node) = existing_node {
                // Prevent split-brain across hardlinks / moved `-shm` sidecars!
                if node.backing.shm_path() != shm_path {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_SHMOPEN,
                        format!(
                            "conflicting -shm sidecar path for active database inode ({} vs {})",
                            node.backing.shm_path().display(),
                            shm_path.display()
                        ),
                    ));
                }
                // Verify on-disk `-shm` via `lstat` (NEVER `open`+`close`!) so we never drop
                // process-scoped POSIX `fcntl` locks on `-shm`!
                let lmeta = fs::symlink_metadata(&shm_path).map_err(|e| {
                    store_last_errno(&e);
                    SqliteError::with_extended(extended::SQLITE_IOERR_SHMOPEN, ErrorCode::IoErr.as_str())
                })?;
                if lmeta.file_type().is_symlink()
                    || (lmeta.dev(), lmeta.ino()) != node.backing.inode_key()
                {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_SHMOPEN,
                        "active -shm file was replaced, unlinked, or turned into a symlink",
                    ));
                }

                if let Err(err) = node.ensure_dms_locked(
                    #[cfg(feature = "setlk-timeout")]
                    self.busy_timeout.load(AtomicOrdering::Relaxed),
                )
                    && (err.extended_code != extended::SQLITE_READONLY_CANTINIT
                        || !options.allow_unreliable_readonly)
                {
                    return Err(err);
                }

                {
                    let mut st = node.state.lock().map_err(|_| {
                        SqliteError::new(ErrorCode::Internal, "poisoned UnixShmNode")
                    })?;
                    st.locks.register_connection(conn_id);
                }
                let session = Arc::new(UnixShmSession {
                    node,
                    db_fd: db_file.as_raw_fd(),
                    #[cfg(feature = "setlk-timeout")]
                    busy_timeout: Arc::clone(&self.busy_timeout),
                });
                return Ok(WalShm::new(conn_id, session));
            }

            // Reject pre-existing `-shm` symlink or `-shm` hardlinked to `.db` BEFORE opening!
            if let Ok(pre_meta) = fs::symlink_metadata(&shm_path) {
                if pre_meta.file_type().is_symlink() {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_SHMOPEN,
                        "refusing to follow symlink for -shm sidecar",
                    ));
                }
                if (pre_meta.dev(), pre_meta.ino()) == self.inode_key {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_SHMOPEN,
                        "-shm sidecar is hardlinked to the main database file",
                    ));
                }
            }

            // Open `-shm` OUTSIDE the `UnixInodeInfo` mutex (`os_unix.c:5032-5044`).
            let mut shm_readonly = options.readonly_shm;
            let shm_file = if !shm_readonly {
                // `unixOpenSharedMemory`: `robust_open(zShm, O_RDWR|O_CREAT|O_NOFOLLOW,
                // sStat.st_mode & 0777)` + `robustFchown` — the `-shm` file takes the mode and
                // owner of the database file.
                let mut shm_opts = OpenOptions::new();
                shm_opts.read(true).write(true).create(true).truncate(false);
                let shm_mode = db_meta.mode() & 0o777;
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    shm_opts.mode(shm_mode);
                    if sys::unix::O_NOFOLLOW != 0 {
                        shm_opts.custom_flags(sys::unix::O_NOFOLLOW);
                    }
                }
                sqliters_types::dtrace!("TR|open|mode|o=shm-db-mode m={:o}", shm_mode);
                match sys::unix::robust_open(&shm_opts, &shm_path, true).inspect(|f| {
                    sys::unix::apply_created_file_mode(
                        f,
                        shm_mode,
                        Some((db_meta.uid(), db_meta.gid())),
                    );
                }) {
                    Ok(f) => f,
                    Err(e)
                        if e.kind() == ErrorKind::PermissionDenied
                            || e.kind() == ErrorKind::ReadOnlyFilesystem =>
                    {
                        shm_readonly = true;
                        sys::unix::robust_open(OpenOptions::new().read(true), &shm_path, true)
                            .map_err(|err| {
                                SqliteError::new(
                                    ErrorCode::CantOpen,
                                    format!("unable to open {}: {err}", shm_path.display()),
                                )
                            })?
                    }
                    Err(e) => {
                        return Err(SqliteError::new(
                            ErrorCode::CantOpen,
                            format!("unable to open {}: {e}", shm_path.display()),
                        ));
                    }
                }
            } else {
                sys::unix::robust_open(OpenOptions::new().read(true), &shm_path, true).map_err(|e| {
                    SqliteError::new(
                        ErrorCode::CantOpen,
                        format!("unable to open {}: {e}", shm_path.display()),
                    )
                })?
            };

            let fmeta = match shm_file.metadata() {
                Ok(m) => m,
                Err(e) => {
                    store_last_errno(&e);
                    let _ = sys::unix::close_file_fd(shm_file);
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_FSTAT,
                        ErrorCode::IoErr.as_str(),
                    ));
                }
            };
            let shm_inode_key = (fmeta.dev(), fmeta.ino());
            let post_lmeta = fs::symlink_metadata(&shm_path);
            let bad_identity = match post_lmeta {
                Ok(lm) => {
                    lm.file_type().is_symlink()
                        || !fmeta.is_file()
                        || (lm.dev(), lm.ino()) != shm_inode_key
                        || shm_inode_key == self.inode_key
                }
                Err(_) => true,
            };
            if bad_identity {
                let _ = safe_close_shm_fd(shm_inode_key, shm_file);
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_SHMOPEN,
                    "invalid -shm file identity or symlink race detected",
                ));
            }
            if let Err(e) = sys::unix::verify_local_filesystem_for_shm(shm_file.as_raw_fd()) {
                let _ = safe_close_shm_fd(shm_inode_key, shm_file);
                return Err(e);
            }

            // Perform Unix DMS (`unixLockSharedMemory`, `os_unix.c:4872-4914`) OUTSIDE `UnixInodeInfo`!
            let fd = shm_file.as_raw_fd();
            let mut is_unlocked = false;
            let dms_res: Result<()> = (|| {
                let lock_type = sys::unix::get_posix_lock_type(
                    fd,
                    sys::unix::UNIX_SHM_DMS,
                    1,
                    extended::SQLITE_IOERR_LOCK,
                )?;
                if lock_type == sys::unix::F_WRLCK {
                    return Err(SqliteError::new(
                        ErrorCode::Busy,
                        "WAL-index DMS held exclusively by another process",
                    ));
                }
                if lock_type == sys::unix::F_UNLCK {
                    if shm_readonly {
                        is_unlocked = true;
                        return Err(SqliteError::with_extended(
                            extended::SQLITE_READONLY_CANTINIT,
                            "cannot initialize read-only WAL-index (-shm)",
                        ));
                    }
                    sys::unix::set_posix_lock(
                        fd,
                        sys::unix::F_WRLCK,
                        sys::unix::UNIX_SHM_DMS,
                        1,
                        extended::SQLITE_IOERR_SHMLOCK,
                    )?;
                    if let Err(e) = sys::unix::ftruncate_fd(fd, 3, extended::SQLITE_IOERR_SHMOPEN) {
                        let _ = sys::unix::set_posix_lock(
                            fd,
                            sys::unix::F_UNLCK,
                            sys::unix::UNIX_SHM_DMS,
                            1,
                            extended::SQLITE_IOERR_SHMLOCK,
                        );
                        return Err(e);
                    }
                }
                #[cfg(feature = "setlk-timeout")]
                {
                    let tm = self.busy_timeout.load(AtomicOrdering::Relaxed);
                    sys::unix::set_posix_lock_timeout(
                        fd,
                        sys::unix::F_RDLCK,
                        sys::unix::UNIX_SHM_DMS,
                        1,
                        tm,
                        extended::SQLITE_IOERR_SHMLOCK,
                    )
                }
                #[cfg(not(feature = "setlk-timeout"))]
                sys::unix::set_posix_lock(
                    fd,
                    sys::unix::F_RDLCK,
                    sys::unix::UNIX_SHM_DMS,
                    1,
                    extended::SQLITE_IOERR_SHMLOCK,
                )
            })();

            if let Err(err) = dms_res {
                let keep_unreliable = err.extended_code == extended::SQLITE_READONLY_CANTINIT
                    && options.allow_unreliable_readonly;
                if !keep_unreliable {
                    let _ = safe_close_shm_fd(shm_inode_key, shm_file);
                    return Err(err);
                }
            }

            let shm_inode_info_for_hook = lookup_inode_info(shm_inode_key);
            {
                let mut sg = shm_inode_info_for_hook.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned shm inode mutex")
                })?;
                sg.has_active_shm_node = true;
            }
            let defer_hook: sys::unix::DeferFileCloseHook = Box::new(move |file_to_close| {
                if let Ok(mut guard) = shm_inode_info_for_hook.lock()
                    && (guard.n_lock > 0 || guard.has_active_shm_node)
                {
                    guard.pending_close_fds.push(file_to_close);
                    return None;
                }
                Some(file_to_close)
            });

            let backing = Arc::new(sys::unix::SysShmBacking::new(
                shm_file,
                shm_path,
                shm_inode_key,
                shm_readonly,
                Some(defer_hook),
            ));

            let eff_gran = self
                .min_shm_granularity
                .max(sys::unix::current_page_size())
                .max(SHM_CHUNK_SIZE);
            let regions_per_map = (eff_gran / SHM_CHUNK_SIZE).max(1);

            let mut locks = InProcessShmLocks::default();
            locks.register_connection(conn_id);

            let node = Arc::new(UnixShmNode {
                db_inode_key: self.inode_key,
                db_inode_info: Arc::clone(&self.inode_info),
                shm_init_lock: Arc::clone(&shm_init_mutex),
                backing,
                state: Mutex::new(UnixShmNodeState {
                    locks,
                    is_unlocked,
                    chunks: Vec::new(),
                    regions_per_map,
                }),
                #[cfg(feature = "setlk-timeout")]
                slot_mutexes: std::array::from_fn(|_| Mutex::new(())),
                dms_locked: AtomicBool::new(!is_unlocked),
            });

            {
                let mut inode = self
                    .inode_info
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode mutex"))?;
                inode.shm_node = Some(Arc::clone(&node));
            }

            let session = Arc::new(UnixShmSession {
                node,
                db_fd: db_file.as_raw_fd(),
                #[cfg(feature = "setlk-timeout")]
                busy_timeout: Arc::clone(&self.busy_timeout),
            });
            Ok(WalShm::new(conn_id, session))
        }

        #[cfg(windows)]
        {
            let cur_db_id = sys::windows::file_id_by_handle(db_file)?;
            if cur_db_id != self.file_id {
                return Err(SqliteError::with_extended(
                    extended::SQLITE_READONLY_DBMOVED,
                    "database file identity changed since open",
                ));
            }
            sys::windows::verify_local_path_for_shm(&shm_path)?;

            // Serialize `WinShmNode` attachment & teardown per `.db` file ID without holding
            // `WinFileIdentityInfo` across blocking Win32 file/lock operations.
            let shm_init_mutex = {
                let info = self.file_info.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned WinFileIdentity")
                })?;
                Arc::clone(&info.shm_init_lock)
            };
            let _shm_init_guard = shm_init_mutex.lock().map_err(|_| {
                SqliteError::new(ErrorCode::Internal, "poisoned win shm init mutex")
            })?;

            let existing_node = {
                let info = self.file_info.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned WinFileIdentity")
                })?;
                info.shm_node.clone()
            };

            if let Some(node) = existing_node {
                if node.backing.shm_path() != shm_path {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_SHMOPEN,
                        "conflicting -shm sidecar path for active Windows database file",
                    ));
                }
                let (conn_file, _) =
                    sys::windows::open_shm_handle(&shm_path, !node.backing.is_readonly())?;
                let conn_fid = sys::windows::file_id_by_handle(&conn_file)?;
                if conn_fid != node.backing.file_id() || conn_fid == self.file_id {
                    let _ = sys::windows::close_file_handle(conn_file);
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_SHMOPEN,
                        "-shm file identity mismatch on secondary Windows handle",
                    ));
                }
                if let Err(err) = node.ensure_dms_locked(
                    #[cfg(feature = "setlk-timeout")]
                    self.busy_timeout.load(AtomicOrdering::Relaxed),
                )
                    && (err.extended_code != extended::SQLITE_READONLY_CANTINIT
                        || !options.allow_unreliable_readonly)
                {
                    let _ = sys::windows::close_file_handle(conn_file);
                    return Err(err);
                }
                {
                    let mut st = node.state.lock().map_err(|_| {
                        SqliteError::new(ErrorCode::Internal, "poisoned WinShmNode")
                    })?;
                    st.n_ref += 1;
                }
                let session = Arc::new(WinShmSession {
                    node,
                    lock_file: Mutex::new(Some(conn_file)),
                    held_masks: Mutex::new((0, 0)),
                });
                return Ok(WalShm::new(conn_id, session));
            }

            let create_writable = !options.readonly_shm;
            let (shared_file, shm_readonly) =
                sys::windows::open_shm_handle(&shm_path, create_writable)?;
            let shm_fid = match sys::windows::file_id_by_handle(&shared_file) {
                Ok(id) => id,
                Err(e) => {
                    let _ = sys::windows::close_file_handle(shared_file);
                    return Err(e);
                }
            };
            if shm_fid == self.file_id {
                let _ = sys::windows::close_file_handle(shared_file);
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_SHMOPEN,
                    "-shm sidecar has same file ID as main database file",
                ));
            }
            let (conn_file, _) = match sys::windows::open_shm_handle(&shm_path, !shm_readonly) {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = sys::windows::close_file_handle(shared_file);
                    return Err(e);
                }
            };

            let backing = Arc::new(sys::windows::SysShmBacking::new(
                shared_file,
                shm_path,
                shm_fid,
                shm_readonly,
            ));
            let node = Arc::new(WinShmNode {
                db_file_id: self.file_id,
                db_info: Arc::clone(&self.file_info),
                shm_init_lock: Arc::clone(&shm_init_mutex),
                backing,
                state: Mutex::new(WinShmNodeState {
                    n_ref: 1,
                    is_unlocked: true,
                    chunks: Vec::new(),
                }),
            });

            if let Err(err) = node.ensure_dms_locked()
                && (err.extended_code != extended::SQLITE_READONLY_CANTINIT
                    || !options.allow_unreliable_readonly)
            {
                let _ = sys::windows::close_file_handle(conn_file);
                return Err(err);
            }

            {
                let mut info = self.file_info.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned WinFileIdentity")
                })?;
                info.shm_node = Some(Arc::clone(&node));
            }

            let session = Arc::new(WinShmSession {
                node,
                lock_file: Mutex::new(Some(conn_file)),
                held_masks: Mutex::new((0, 0)),
            });
            Ok(WalShm::new(conn_id, session))
        }
    }

    fn is_readonly(&self) -> bool {
        self.readonly
    }

    fn supports_wal_shm(&self) -> bool {
        // nolockIoMethods and dotlockIoMethods are version 1: no xShmMap
        self.path.is_some() && !matches!(self.style, UnixLockStyle::None | UnixLockStyle::Dotfile)
    }

    fn device_characteristics(&self) -> u32 {
        // (setDeviceCharacteristics, os_unix.c:4387-4391: SQLITE_IOCAP_POWERSAFE_OVERWRITE while
        // UNIXFILE_PSOW is set, and SQLITE_IOCAP_SUBPAGE_READ)
        IOCAP_SUBPAGE_READ | if self.psow.load(AtomicOrdering::Relaxed) { IOCAP_POWERSAFE_OVERWRITE } else { 0 }
    }
}

/// The locking style of a unix VFS: `UNIXVFS("unix", posixIoFinder)`, `"unix-none"`
/// (`nolockIoFinder`), `"unix-dotfile"` (`dotlockIoFinder`) and `"unix-excl"` (`posixIoFinder`
/// with `UNIXFILE_EXCL`), os_unix.c:8526-8536.
/// `unixPosixAdvisoryLocks` (`os_unix.c:601-712`): parses `/proc/<pid>/fdinfo/<fd>` into
/// the 15-character `AAA/B.CCC.DDDDD` POSIX advisory lock summary string.
#[cfg(all(unix, feature = "filestat"))]
fn unix_posix_advisory_locks(fd: i32, pending_byte: i64) -> Option<String> {
    let text = fs::read_to_string(format!("/proc/{}/fdinfo/{fd}", std::process::id())).ok()?;
    let mut a = *b"---/-.---.-----";
    for line in text.lines() {
        let Some(rest) = line.strip_prefix("lock:\t") else {
            continue;
        };
        let c_type = if rest.contains(" READ ") {
            b'r'
        } else if rest.contains(" WRITE ") {
            b'w'
        } else {
            continue;
        };
        let mut parts = rest.split_whitespace().rev();
        let i_last = parts.next()?.parse::<i64>().ok()?;
        let i_first = parts.next()?.parse::<i64>().ok()?;
        if i_last >= pending_byte {
            if i_first <= pending_byte && i_last >= pending_byte {
                a[0] = c_type;
            }
            if i_first <= pending_byte + 1 && i_last >= pending_byte + 1 {
                a[1] = c_type;
            }
            if i_first <= pending_byte + 2 && i_last >= pending_byte + 510 {
                a[2] = c_type;
            }
        } else if i_last <= 128 {
            if i_first <= 128 && i_last >= 128 {
                a[4] = c_type;
            }
            for (slot, idx) in [
                (120, 6),
                (121, 7),
                (122, 8),
                (123, 10),
                (124, 11),
                (125, 12),
                (126, 13),
                (127, 14),
            ] {
                if i_first <= slot && i_last >= slot {
                    a[idx] = c_type;
                }
            }
        }
    }
    std::str::from_utf8(&a).ok().map(str::to_owned)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UnixLockStyle {
    #[default]
    Posix,
    /// `nolockIoMethods`: `xLock`/`xUnlock` do nothing, no shared memory (iVersion 1).
    None,
    /// `dotlockIoMethods`: the lock is the directory `<db>.lock`, no shared memory (iVersion 1).
    Dotfile,
    /// `posixIoMethods` with `UNIXFILE_EXCL` (not ported: behaves like `Posix`).
    Excl,
}

impl UnixLockStyle {
    /// `aVfs[i].zName`.
    pub const fn vfs_name(self) -> &'static str {
        match self {
            Self::Posix => "unix",
            Self::None => "unix-none",
            Self::Dotfile => "unix-dotfile",
            Self::Excl => "unix-excl",
        }
    }
}

/// Default OS filesystem VFS (`"unix"` on Unix platforms, `"win32"` on Windows).
#[derive(Debug, Clone, Copy)]
pub struct OsVfs {
    lock_geometry: LockGeometry,
    min_shm_granularity: usize,
    style: UnixLockStyle,
}

impl Default for OsVfs {
    fn default() -> Self {
        Self::new()
    }
}

impl OsVfs {
    pub const fn new() -> Self {
        Self::with_lock_geometry(LockGeometry::PRODUCTION)
    }

    pub const fn with_lock_geometry(lock_geometry: LockGeometry) -> Self {
        Self {
            lock_geometry,
            min_shm_granularity: SHM_CHUNK_SIZE,
            style: UnixLockStyle::Posix,
        }
    }

    /// The unix VFS with the locking style of `UNIXVFS(name, finder)`.
    #[must_use]
    pub const fn with_lock_style(mut self, style: UnixLockStyle) -> Self {
        self.style = style;
        self
    }

    /// Overrides the minimum `MapView` mapping granularity in bytes (must be a power of two
    /// `>= 32768`; e.g. `65_536` to test 64 KiB OS page chunk grouping on 4 KiB page hosts).
    pub const fn with_min_shm_granularity(mut self, min_shm_granularity: usize) -> Self {
        assert!(
            min_shm_granularity >= SHM_CHUNK_SIZE && min_shm_granularity.is_power_of_two(),
            "min_shm_granularity must be a power of two >= 32768"
        );
        self.min_shm_granularity = min_shm_granularity;
        self
    }

    fn delete_path(path: &Path, sync_dir: bool, require_entry: bool) -> Result<()> {
        // osUnlink(zPath) (os_unix.c:6861)
        #[cfg(unix)]
        let removed = match sys::syscall::fails(sys::syscall::Sys::Unlink) {
            Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
            None => fs::remove_file(path),
        };
        #[cfg(not(unix))]
        let removed = fs::remove_file(path);
        match removed {
            Ok(()) => {
                if sync_dir && let Some(parent) = path.parent() {
                    let dir_target = if parent.as_os_str().is_empty() {
                        Path::new(".")
                    } else {
                        parent
                    };
                    #[cfg(unix)]
                    {
                        sys::unix::sync_directory(dir_target)?;
                    }
                    #[cfg(not(unix))]
                    {
                        if let Ok(dir) = File::open(dir_target) {
                            let _ = dir.sync_all();
                        }
                    }
                }
                Ok(())
            }
            Err(e) if e.kind() == ErrorKind::NotFound => {
                if require_entry {
                    Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_DELETE_NOENT,
                        ErrorCode::IoErr.as_str(),
                    ))
                } else {
                    Ok(())
                }
            }
            Err(e) => {
                // unixDelete: unixLogError(SQLITE_IOERR_DELETE, "unlink", zPath)
                unix_log_error(extended::SQLITE_IOERR_DELETE, "unlink", &path.to_string_lossy(), 6863, &e);
                Err(SqliteError::with_extended(extended::SQLITE_IOERR_DELETE, ErrorCode::IoErr.as_str()))
            }
        }
    }
}

thread_local! {
    static LAST_ERRNO: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// `storeLastErrno()` (os_unix.c:1464): remembers the OS error of the failed call for
/// `sqlite3_system_errno()` / `xGetLastError`. (C keeps it in `unixFile.lastErrno`; the port
/// keeps the most recent one of the calling thread.)
pub fn store_last_errno(error: &std::io::Error) {
    LAST_ERRNO.with(|c| c.set(error.raw_os_error().unwrap_or(0)));
}

/// The errno stored by [`store_last_errno`] (`unixGetLastError`, os_unix.c).
#[must_use]
pub fn last_errno() -> i32 {
    LAST_ERRNO.with(std::cell::Cell::get)
}

/// `unixLogErrorAtLine()` (os_unix.c:1384): logs "os_unix.c:LINE: (errno) func(path) - strerror"
/// through `sqlite3_log()` and remembers the errno. `line` is the C source line of the call.
pub fn unix_log_error(code: i32, func: &str, path: &str, line: u32, error: &std::io::Error) {
    store_last_errno(error);
    let errno = error.raw_os_error().unwrap_or(0);
    let mut text = error.to_string();
    if let Some(i) = text.rfind(" (os error ") {
        text.truncate(i);
    }
    sqliters_types::log::log(code, || format!("os_unix.c:{line}: ({errno}) {func}({path}) - {text}"));
}

/// unixOpen(): a file that cannot be opened is SQLITE_CANTOPEN ("unable to open database
/// file"; C writes the OS error to the log, unixLogError).
fn native_open_error(error: std::io::Error, path: Option<&Path>) -> SqliteError {
    // os_unix.c:6721: unixLogError(SQLITE_CANTOPEN_BKPT, "open", zName)
    let name = path.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    unix_log_error(ErrorCode::CantOpen as i32, "open", &name, 6721, &error);
    SqliteError::new(ErrorCode::CantOpen, ErrorCode::CantOpen.as_str())
}

thread_local! {
    static RELATIVE_BASE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

thread_local! {
    static OPEN_URI_PARAMS: std::cell::RefCell<Vec<(String, String)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The URI query parameters of the main database file being opened on this thread
/// (sqlite3ParseUri's list after the file name, which a VFS reads in xOpen through
/// `sqlite3_uri_parameter`). Set by the library around the open of a URI database.
pub fn set_open_uri_params(params: Vec<(String, String)>) {
    OPEN_URI_PARAMS.with(|p| *p.borrow_mut() = params);
}

/// `sqlite3_uri_boolean`: the first value of `key` read as a boolean, `default` when absent
/// or not a boolean word.
#[must_use]
pub fn uri_boolean(params: &[(String, String)], key: &str, default: bool) -> bool {
    let Some((_, v)) = params.iter().find(|(k, _)| k == key) else { return default };
    let v = v.trim();
    if v.eq_ignore_ascii_case("yes") || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("on") {
        return true;
    }
    if v.eq_ignore_ascii_case("no") || v.eq_ignore_ascii_case("false") || v.eq_ignore_ascii_case("off") {
        return false;
    }
    match v.parse::<i64>() {
        Ok(n) => n != 0,
        Err(_) => default,
    }
}

/// `sqlite3FileSuffix3` (`util.c:2047`, `SQLITE_ENABLE_8_3_NAMES`): shortens an extension longer
/// than 3 characters to its last 3 ASCII bytes (e.g. `test.db-shm` -> `test.shm`).
#[cfg(feature = "8-3-names")]
fn apply_8_3_suffix_vfs(target: &mut String) {
    let bytes = target.as_bytes();
    let sz = bytes.len();
    if sz == 0 {
        return;
    }
    let mut i = sz - 1;
    while i > 0 && bytes[i] != b'/' && bytes[i] != b'\\' && bytes[i] != b'.' {
        i -= 1;
    }
    if bytes[i] == b'.' && sz > i + 4 && target.is_char_boundary(sz - 3) {
        let tail = [bytes[sz - 3], bytes[sz - 2], bytes[sz - 1]];
        if let Ok(tail_str) = std::str::from_utf8(&tail) {
            target.replace_range((i + 1)..sz, tail_str);
        }
    }
}

/// See [`set_open_uri_params`].
#[must_use]
pub fn open_uri_params() -> Vec<(String, String)> {
    OPEN_URI_PARAMS.with(|p| p.borrow().clone())
}

/// Sets the directory the OS VFS resolves relative paths against on this thread (`None`: the
/// process working directory, as the OS does). The Tcl test harness keeps its own working
/// directory per interpreter instead of calling chdir, and sets it here so that relative names
/// read back from files (super-journal names) resolve as they would in testfixture.
pub fn set_thread_relative_base(dir: Option<PathBuf>) {
    RELATIVE_BASE.with(|b| *b.borrow_mut() = dir);
}

/// `path` against the directory of [`set_thread_relative_base`] when it is relative (the
/// working directory the OS would apply when it is not set).
pub fn rebase_relative(path: &Path) -> std::borrow::Cow<'_, Path> {
    if path.is_relative()
        && !path.as_os_str().is_empty()
        && let Some(base) = RELATIVE_BASE.with(|b| b.borrow().clone())
    {
        return std::borrow::Cow::Owned(base.join(path));
    }
    std::borrow::Cow::Borrowed(path)
}

impl Vfs for OsVfs {
    fn name(&self) -> &str {
        if cfg!(unix) {
            self.style.vfs_name()
        } else if cfg!(windows) {
            "win32"
        } else {
            "os"
        }
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.lock_geometry
    }

    fn temporary_directory_writable(&self, path: &Path) -> bool {
        #[cfg(unix)]
        {
            sys::unix::temporary_directory_writable(path)
        }
        #[cfg(not(unix))]
        {
            fs::metadata(path).is_ok_and(|meta| meta.is_dir() && !meta.permissions().readonly())
        }
    }

    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        #[cfg(unix)]
        prng::unix_open_pid_check();
        if flags.contains(OpenFlags::AUTOPROXY) {
            return Err(SqliteError::new(
                ErrorCode::CantOpen,
                "SQLITE_OPEN_AUTOPROXY locking style is not supported",
            ));
        }
        let rebased = path.map(rebase_relative);
        let path = rebased.as_deref();

        #[cfg(unix)]
        let anonymous_temp = path.is_none() && !flags.is_readonly()
            // os_unix.c:6649-6669: "else if( !zName )": whatever file type asks for a temp file
            // (statement/sub-journal, sorter, transient db ...) tries O_TMPFILE first.
            && flags.contains(OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE | OpenFlags::DELETEONCLOSE);
        #[cfg(unix)]
        let (temp_path, unnamed) = if anonymous_temp {
            let (path, file) = sys::unix::open_anonymous_temp()?;
            (Some(path), file)
        } else {
            (None, None)
        };
        #[cfg(not(unix))]
        let (temp_path, unnamed): (Option<PathBuf>, Option<File>) = (None, None);

        let target_path = match path {
            Some(p) => {
                #[cfg(unix)]
                {
                    if flags.contains(OpenFlags::NOFOLLOW)
                        && let Ok(lm) = fs::symlink_metadata(p)
                        && lm.file_type().is_symlink()
                    {
                        return Err(SqliteError::with_extended(
                            extended::SQLITE_CANTOPEN_SYMLINK,
                            format!("unable to open database file (symlink): {}", p.display()),
                        ));
                    }
                    let (resolved, traversed_symlink) = sys::unix::unix_full_pathname(p)?;
                    if flags.contains(OpenFlags::NOFOLLOW) && traversed_symlink {
                        return Err(SqliteError::with_extended(
                            extended::SQLITE_CANTOPEN_SYMLINK,
                            format!("unable to open database file (symlink): {}", p.display()),
                        ));
                    }
                    resolved
                }
                #[cfg(windows)]
                {
                    sys::windows::win_full_pathname(p)?
                }
            }
            None => match temp_path {
                Some(p) => p,
                None => make_temp_file_path()?,
            },
        };

        let delete_on_close = flags.contains(OpenFlags::DELETEONCLOSE) || path.is_none();
        let mut readonly = flags.is_readonly();
        #[cfg(unix)]
        let mut reused_file = None;
        #[cfg(not(unix))]
        let reused_file = None;
        #[cfg(unix)]
        let reusable_db_fd = path.is_some()
            && !delete_on_close
            && !flags.contains(OpenFlags::EXCLUSIVE)
            && flags.contains(OpenFlags::MAIN_DB);

        // Pre-open geometry conflict check on existing Unix inodes so we don't even open a
        // descriptor when an active inode uses a different `LockGeometry`!
        #[cfg(unix)]
        if unnamed.is_none() && let Ok(existing_meta) = fs::metadata(&target_path) {
            use std::os::unix::fs::MetadataExt;
            let pre_key = (existing_meta.dev(), existing_meta.ino());
            let pre_info = lookup_inode_info(pre_key);
            let conflict = {
                let mut guard = pre_info
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode mutex"))?;
                let conflict = guard.n_open_handles > 0
                    && guard.lock_geometry.is_some_and(|g| g != self.lock_geometry);
                // Like findReusableFd, avoid opening another descriptor while other handles
                // keep this inode's POSIX locks. Only a normal database open can inherit one.
                if reusable_db_fd
                    && !conflict
                    && guard.lock_geometry == Some(self.lock_geometry)
                    && !guard.reusable_db_fds.is_empty()
                    && fs::symlink_metadata(&target_path).is_ok_and(|meta| {
                        meta.is_file() && (meta.dev(), meta.ino()) == pre_key
                    })
                {
                    reused_file = guard.take_reusable_db_fd(readonly);
                }
                conflict
            };
            maybe_prune_unix_inode(pre_key, &pre_info);
            if conflict {
                return Err(SqliteError::misuse(format!(
                    "conflicting LockGeometry on active file {}",
                    target_path.display()
                )));
            }
        }

        // `findCreateFileMode` + `robust_open` (`os_unix.c`): a new file is created 0644 (minus
        // the umask); a rollback journal or WAL file gets the mode and owner of its database
        // file, a delete-on-close file 0600. Every open carries `O_NOFOLLOW`.
        #[cfg(unix)]
        let modeof: Option<String> = if flags.contains(OpenFlags::MAIN_DB) {
            open_uri_params().into_iter().find(|(k, _)| k == "modeof").map(|(_, v)| v)
        } else {
            None
        };
        #[cfg(unix)]
        let created_mode: Option<(u32, Option<(u32, u32)>)> = sys::unix::find_create_file_mode(
            &target_path,
            flags.contains(OpenFlags::MAIN_JOURNAL) || flags.contains(OpenFlags::WAL),
            delete_on_close,
            modeof.as_deref(),
        );
        #[cfg(unix)]
        if !delete_on_close {
            sqliters_types::dtrace!(
                "TR|open|mode|o={} m={:o}",
                if created_mode.is_some() {
                    "db-mode"
                } else {
                    "default-0644"
                },
                created_mode.map_or(sys::unix::DEFAULT_FILE_PERMISSIONS, |(m, _)| m)
            );
        }

        #[cfg(unix)]
        let has_unnamed_inode = unnamed.is_some();
        let file = if let Some(file) = unnamed.or(reused_file) {
            file
        } else if !readonly {
            let mut opts = OpenOptions::new();
            opts.read(true).write(true);
            if flags.contains(OpenFlags::CREATE) || path.is_none() {
                if flags.contains(OpenFlags::EXCLUSIVE) {
                    opts.create_new(true);
                } else {
                    opts.create(true);
                }
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(created_mode.map_or(sys::unix::DEFAULT_FILE_PERMISSIONS, |(m, _)| m));
                if sys::unix::O_NOFOLLOW != 0 {
                    opts.custom_flags(sys::unix::O_NOFOLLOW);
                }
            }
            #[cfg(unix)]
            let opened = sys::unix::robust_open(&opts, &target_path, created_mode.is_some());
            #[cfg(not(unix))]
            let opened = opts.open(&target_path);
            match opened {
                Ok(f) => {
                    #[cfg(unix)]
                    if let Some((mode, owner)) = created_mode {
                        sys::unix::apply_created_file_mode(&f, mode, owner);
                    }
                    f
                }
                // (isNewJrnl && errno==EACCES && the file does not exist: the directory is
                // not writable)
                Err(err)
                    if err.kind() == ErrorKind::PermissionDenied
                        && flags.contains(OpenFlags::CREATE)
                        && (flags.contains(OpenFlags::MAIN_JOURNAL)
                            || flags.contains(OpenFlags::SUPER_JOURNAL)
                            || flags.contains(OpenFlags::WAL))
                        && fs::symlink_metadata(&target_path).is_err() =>
                {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_READONLY_DIRECTORY,
                        ErrorCode::ReadOnly.as_str(),
                    ));
                }
                Err(err)
                    // (os_unix.c:6707 "else if( errno!=EISDIR && isReadWrite )": any other failure
                    // of the read-write open, for the WAL and journals too)
                    if err.kind() != ErrorKind::IsADirectory
                        && path.is_some()
                        && !flags.contains(OpenFlags::EXCLUSIVE)
                        && !flags.contains(OpenFlags::DELETEONCLOSE) =>
                {
                    // Fallback to read-only for existing non-exclusive database opens (`unixOpen` in `os_unix.c:6692`).
                    readonly = true;
                    // (os_unix.c:6730 "pReadonly = findReusableFd(zName, flags)": the read-only
                    // retry reuses a parked read-only descriptor of the same inode)
                    #[cfg(unix)]
                    let mut parked = None;
                    #[cfg(unix)]
                    if reusable_db_fd && let Ok(meta) = fs::metadata(&target_path) {
                        use std::os::unix::fs::MetadataExt;
                        let key = (meta.dev(), meta.ino());
                        let info = lookup_inode_info(key);
                        if let Ok(mut guard) = info.lock()
                            && guard.lock_geometry == Some(self.lock_geometry)
                            && fs::symlink_metadata(&target_path)
                                .is_ok_and(|m| m.is_file() && (m.dev(), m.ino()) == key)
                        {
                            parked = guard.take_reusable_db_fd(true);
                        }
                    }
                    #[cfg(unix)]
                    if let Some(f) = parked {
                        f
                    } else {
                        let mut ro = OpenOptions::new();
                        ro.read(true);
                        sys::unix::robust_open(&ro, &target_path, created_mode.is_some())
                            .map_err(|error| native_open_error(error, Some(&target_path)))?
                    }
                    #[cfg(not(unix))]
                    {
                        let mut ro = OpenOptions::new();
                        ro.read(true);
                        ro.open(&target_path)
                            .map_err(|error| native_open_error(error, Some(&target_path)))?
                    }
                }
                Err(error) => return Err(native_open_error(error, Some(&target_path))),
            }
        } else {
            let mut ro = OpenOptions::new();
            ro.read(true);
            #[cfg(unix)]
            let opened = sys::unix::robust_open(&ro, &target_path, created_mode.is_some());
            #[cfg(not(unix))]
            let opened = ro.open(&target_path);
            opened.map_err(|error| native_open_error(error, Some(&target_path)))?
        };

        #[cfg(unix)]
        // os_unix.c:6759-6770: "if( isDelete ){ ... osUnlink(zName); }" right after the
        // open, for every SQLITE_OPEN_DELETEONCLOSE file (the result is ignored there).
        let linked = !has_unnamed_inode && (!delete_on_close || fs::remove_file(&target_path).is_err());
        #[cfg(not(unix))]
        let linked = true;

        #[cfg(unix)]
        let (file, inode_key, inode_info) = {
            use std::os::unix::fs::MetadataExt;
            // findInodeInfo() runs only for `posixIoMethods`; every file that is not a main
            // database gets `nolockIoMethods` (os_unix.c:6795-6796, 6140-6146), so only a main
            // database consults the fstat() override here.
            let meta = match if flags.contains(OpenFlags::MAIN_DB) {
                sys::unix::fstat(&file)
            } else {
                file.metadata()
            } {
                Ok(m) => m,
                Err(e) => {
                    store_last_errno(&e);
                    let _ = sys::unix::close_file_fd(file);
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_IOERR_FSTAT,
                        ErrorCode::IoErr.as_str(),
                    ));
                }
            };
            // fillInUnixFile() ends with verifyDbFile(pNew) (os_unix.c:6282): one more osFstat()
            // of a main database whose failure is only logged
            if flags.contains(OpenFlags::MAIN_DB) {
                sys::unix::verify_db_file_fstat();
            }
            // (unixOpen: a directory opened read-only is a file descriptor like any other; the
            // first read of it fails - EISDIR - with SQLITE_IOERR_READ. A read-write open of
            // it failed with EISDIR above.)
            if meta.is_dir() && !readonly {
                let _ = sys::unix::close_file_fd(file);
                return Err(SqliteError::with_extended(
                    extended::SQLITE_CANTOPEN_ISDIR,
                    format!(
                        "unable to open directory as database: {}",
                        target_path.display()
                    ),
                ));
            }
            let key = (meta.dev(), meta.ino());
            // Register the handle before pruning can remove its inode from the table.
            let mut table = inode_table().lock().unwrap_or_else(|e| e.into_inner());
            let info = Arc::clone(table.entry(key).or_default());
            {
                let mut guard = info
                    .lock()
                    .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned inode mutex"))?;
                if guard.n_open_handles > 0
                    && let Some(active_geom) = guard.lock_geometry
                    && active_geom != self.lock_geometry
                {
                    let conflict = SqliteError::misuse(format!(
                        "conflicting LockGeometry on active inode {:?} ({:#x} vs {:#x})",
                        key,
                        active_geom.pending_byte_offset(),
                        self.lock_geometry.pending_byte_offset()
                    ));
                    if guard.n_lock > 0 || guard.has_active_shm_node {
                        // Defer closing the rejected FD so we NEVER drop active POSIX locks!
                        guard.pending_close_fds.push(file);
                    } else {
                        let _ = sys::unix::close_file_fd(file);
                    }
                    return Err(conflict);
                }
                guard.lock_geometry = Some(self.lock_geometry);
                guard.n_open_handles += 1;
            }
            drop(table);
            (file, key, info)
        };

        #[cfg(windows)]
        let (file_id, file_info) = {
            let fid = match sys::windows::file_id_by_handle(&file) {
                Ok(id) => id,
                Err(e) => {
                    let _ = sys::windows::close_file_handle(file);
                    return Err(e);
                }
            };
            let info = lookup_win_file_info(fid);
            {
                let mut guard = info.lock().map_err(|_| {
                    SqliteError::new(ErrorCode::Internal, "poisoned WinFileIdentity")
                })?;
                if guard.n_open_handles > 0
                    && let Some(active_geom) = guard.lock_geometry
                    && active_geom != self.lock_geometry
                {
                    drop(guard);
                    let _ = sys::windows::close_file_handle(file);
                    return Err(SqliteError::misuse(
                        "conflicting LockGeometry on active Windows database file",
                    ));
                }
                guard.lock_geometry = Some(self.lock_geometry);
                guard.n_open_handles += 1;
            }
            (fid, info)
        };

        let pending_dir_sync = !delete_on_close && !readonly && flags.requires_initial_dir_sync();
        let target_for_log = target_path.to_string_lossy().into_owned();

        // fillInUnixFile(): a file without a name gets `nolockIoMethods`; the dot-file lock is
        // the name of the main database plus ".lock" (os_unix.c:6141-6180)
        let style = if path.is_none() { UnixLockStyle::None } else { self.style };
        let dot_lock_path = (style == UnixLockStyle::Dotfile && flags.contains(OpenFlags::MAIN_DB))
            .then(|| {
                let mut z = target_path.as_os_str().to_owned();
                z.push(".lock");
                PathBuf::from(z)
            });
        Ok(Box::new(OsFile {
            file: RwLock::new(Some(file)),
            closed: AtomicBool::new(false),
            style,
            dot_lock_path,
            path: linked.then_some(target_path),
            delete_on_close,
            readonly,
            persist_wal: AtomicBool::new(false),
            // (unixOpen: sqlite3_uri_boolean(zName, "psow", SQLITE_POWERSAFE_OVERWRITE) for a
            // URI database)
            psow: AtomicBool::new(!flags.contains(OpenFlags::MAIN_DB) || uri_boolean(&open_uri_params(), "psow", true)),
            pending_dir_sync: AtomicBool::new(pending_dir_sync),
            verify_db_file: flags.contains(OpenFlags::MAIN_DB),
            #[cfg(feature = "8-3-names")]
            enable_8_3_names: flags.contains(OpenFlags::MAIN_DB)
                && uri_boolean(&open_uri_params(), "8_3_names", false),
            #[cfg(windows)]
            mmap_size_max: AtomicI64::new(0),
            #[cfg(unix)]
            fetch_state: Arc::new(Mutex::new(fetch::FetchState::new(target_for_log))),
            #[cfg(unix)]
            private_sorter_inode: has_unnamed_inode && flags.contains(OpenFlags::TEMP_JOURNAL),
            #[cfg(unix)]
            unlinked_sorter_file: cfg!(target_os = "linux") && anonymous_temp && !has_unnamed_inode && !linked
                && flags.contains(OpenFlags::TEMP_JOURNAL),
            #[cfg(unix)]
            reusable_db_fd,
            lock_geometry: self.lock_geometry,
            min_shm_granularity: self.min_shm_granularity,
            lock_level: Mutex::new(LockLevel::NoLock),
            #[cfg(feature = "setlk-timeout")]
            busy_timeout: Arc::new(AtomicU32::new(0)),
            #[cfg(feature = "setlk-timeout")]
            block_on_connect: AtomicBool::new(false),
            #[cfg(unix)]
            inode_key,
            #[cfg(unix)]
            inode_info,
            #[cfg(windows)]
            file_id,
            #[cfg(windows)]
            file_info,
        }))
    }

    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
        Self::delete_path(&rebase_relative(path), sync_dir, false)
    }

    fn delete_existing(&self, path: &Path, sync_dir: bool) -> Result<()> {
        Self::delete_path(&rebase_relative(path), sync_dir, true)
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        let path = &*rebase_relative(path);
        #[cfg(unix)]
        {
            // unixAccess (os_unix.c:6899): xAccess treats an empty regular
            // file as absent, even when its directory entry still exists.
            Ok(fs::metadata(path).is_ok_and(|meta| !meta.is_file() || meta.len() != 0))
        }
        #[cfg(not(unix))]
        match fs::metadata(path) {
            // winAccess (os_win.c:4655–4663) uses the reported size for EXISTS.
            Ok(meta) => Ok(meta.len() != 0),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
            Err(e) => Err(SqliteError::with_extended(
                extended::SQLITE_IOERR_ACCESS,
                ErrorCode::IoErr.as_str(),
            )),
        }
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        let path = &*rebase_relative(path);
        #[cfg(unix)]
        {
            let (resolved, _) = sys::unix::unix_full_pathname(path)?;
            Ok(resolved)
        }
        #[cfg(windows)]
        {
            sys::windows::win_full_pathname(path)
        }
    }
}

fn fill_random_bytes(buf: &mut [u8]) {
    if let Ok(mut f) = File::open("/dev/urandom")
        && f.read_exact(buf).is_ok()
    {
        return;
    }
    // SplitMix64 fallback seeded from system clock & stack address
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0x9e37_79b9_7f4a_7c15);
    let mut state = nanos ^ (buf.as_ptr() as usize as u64);
    for chunk in buf.chunks_mut(8) {
        state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let bytes = z.to_le_bytes();
        chunk.copy_from_slice(&bytes[..chunk.len()]);
    }
}

/// The name of a temporary file (`unixGetTempname`, os_unix.c:6312): the directory's
/// "etilqs_" prefix and a `%llx` of 8 bytes drawn from the `sqlite3_randomness` stream
/// (os_unix.c:6331).
fn make_temp_file_path() -> Result<PathBuf> {
    #[cfg(unix)]
    {
        sys::unix::unix_get_tempname()
    }
    #[cfg(not(unix))]
    {
        // Prefix "etilqs_" matches SQLITE_TEMP_FILE_PREFIX in sqlite/src/os.h!
        let mut rnd = [0u8; 8];
        prng::randomness(&mut rnd);
        let directory = temporary_directory().map(PathBuf::from)
            .filter(|path| OsVfs::new().temporary_directory_writable(path))
            .unwrap_or_else(std::env::temp_dir);
        Ok(directory.join(format!("etilqs_{:x}", u64::from_ne_bytes(rnd))))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_open_flags_super_journal_and_bitmasks() {
        assert_eq!(OpenFlags::SUPER_JOURNAL.0, 0x0000_4000);
        assert_eq!(OpenFlags::MASTER_JOURNAL, OpenFlags::SUPER_JOURNAL);
        assert_eq!(OpenFlags::NOFOLLOW.0, 0x0100_0000);
        let flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::SUPER_JOURNAL;
        assert!(flags.contains(OpenFlags::SUPER_JOURNAL));
        assert!(!flags.is_readonly());
    }

    #[test]
    fn test_wal_index_exact_byte_offsets_and_constants() {
        assert_eq!(WALINDEX_HDR_COPY1_OFFSET, 0);
        assert_eq!(WALINDEX_HDR_COPY_LEN, 48);
        assert_eq!(WALINDEX_HDR_COPY2_OFFSET, 48);
        assert_eq!(WAL_CKPT_INFO_OFFSET, 96);
        assert_eq!(WAL_CKPT_NBACKFILL_OFFSET, 96);
        assert_eq!(WAL_CKPT_READMARK_OFFSET, 100);
        assert_eq!(WAL_CKPT_LOCK_ARRAY_OFFSET, 120);
        assert_eq!(WAL_LOCK_OFFSET, 120);
        assert_eq!(WAL_LOCK_LEN, 8);
        assert_eq!(WAL_SHM_DMS_OFFSET, 128);
        assert_eq!(WAL_CKPT_BACKFILL_ATTEMPTED_OFFSET, 128);
        assert_eq!(WAL_CKPT_RESERVED_OFFSET, 132);
        assert_eq!(WALINDEX_HDR_TOTAL_SIZE, 136);
        assert_eq!(READMARK_NOT_USED, 0xffff_ffff);

        assert_eq!(wal_lock_byte_offset(WAL_WRITE_LOCK), Some(120));
        assert_eq!(wal_lock_byte_offset(WAL_CKPT_LOCK), Some(121));
        assert_eq!(wal_lock_byte_offset(WAL_RECOVER_LOCK), Some(122));
        for slot in 0..=4u8 {
            let idx = wal_read_lock_slot(slot).unwrap();
            assert_eq!(wal_lock_byte_offset(idx), Some(123 + u64::from(slot)));
        }
        assert_eq!(wal_read_lock_slot(5), None);
        assert_eq!(wal_lock_byte_offset(8), None);

        // Hash block frame boundaries: 1..=4062 -> 0, 4063..=8158 -> 1, 8159..=12254 -> 2, 12255 -> 3
        assert_eq!(wal_frame_page(1), 0);
        assert_eq!(wal_frame_page(4062), 0);
        assert_eq!(wal_frame_page(4063), 1);
        assert_eq!(wal_frame_page(8158), 1);
        assert_eq!(wal_frame_page(8159), 2);
        assert_eq!(wal_frame_page(12_254), 2);
        assert_eq!(wal_frame_page(12_255), 3);
    }

    #[test]
    fn test_wal_index_header_64k_page_size_codec_and_checksum() {
        let hdr = WalIndexHeaderData::new(
            65_536,
            42,
            10,
            7,
            true,
            [0x1122_3344, 0x5566_7788],
            [0xdead_beef, 0xcafe_babe],
        )
        .unwrap();

        let (raw, normalized) = hdr.encode_for_publish().unwrap();
        assert_eq!(normalized.version, WALINDEX_MAX_VERSION);
        assert_eq!(normalized.is_init, 1);
        assert_eq!(normalized.page_size, 65_536);

        // `WalIndexHdr.szPage` at bytes 14..16 MUST encode 65536 as native-endian `1u16`!
        let encoded_sz_page = u16::from_ne_bytes([raw[14], raw[15]]);
        assert_eq!(encoded_sz_page, 1);
        assert_eq!(&raw[32..36], &0xdead_beefu32.to_be_bytes());
        assert_eq!(&raw[36..40], &0xcafe_babeu32.to_be_bytes());

        let decoded = WalIndexHeaderData::decode_verified_pair(&raw, &raw).unwrap();
        assert_eq!(decoded, normalized);
        assert_eq!(decoded.page_size, 65_536);

        // Corrupting 1 bit in copy 2 or checksum must fail closed
        let mut dirty_copy2 = raw;
        dirty_copy2[16] ^= 0x01;
        assert!(WalIndexHeaderData::decode_verified_pair(&raw, &dirty_copy2).is_err());

        let mut bad_cksum = raw;
        bad_cksum[40] ^= 0x80;
        assert!(WalIndexHeaderData::decode_verified_pair(&bad_cksum, &bad_cksum).is_err());

        // Valid checksum with unsupported version -> CantOpen (`wal.c:2828`)
        let mut future_ver = raw;
        future_ver[0..4].copy_from_slice(&3_008_000u32.to_ne_bytes());
        let new_ck = wal_checksum_bytes(true, &future_ver[0..40], None).unwrap();
        future_ver[40..44].copy_from_slice(&new_ck[0].to_ne_bytes());
        future_ver[44..48].copy_from_slice(&new_ck[1].to_ne_bytes());
        assert_eq!(
            WalIndexHeaderData::decode_verified_pair(&future_ver, &future_ver)
                .unwrap_err()
                .code,
            ErrorCode::CantOpen
        );
    }

    #[test]
    fn test_region0_lock_byte_firewall_and_nbackfill_attempted_128() {
        let vfs = MemoryVfs::new();
        let db = vfs
            .open(
                Some(Path::new("firewall.db")),
                OpenFlags::READWRITE | OpenFlags::CREATE,
            )
            .unwrap();
        assert_eq!(db.lock_state_for_diagnostics().unwrap(), None);

        let shm = db.open_wal_shm().unwrap();
        let mut writer = shm.acquire_writer().unwrap();
        let chunk0 = writer.ensure_region(0).unwrap();

        // Accessing bytes 120..128 (`aLock[0..8]`) MUST fail closed!
        for forbidden_off in [120usize, 122, 124, 126] {
            assert!(
                chunk0
                    .load_u16(forbidden_off, AtomicOrdering::Relaxed)
                    .is_err()
            );
            assert!(
                chunk0
                    .store_u16(forbidden_off, 1, AtomicOrdering::Relaxed)
                    .is_err()
            );
        }
        assert!(chunk0.load_u32(120, AtomicOrdering::Relaxed).is_err());
        assert!(chunk0.load_u32(124, AtomicOrdering::Relaxed).is_err());
        assert!(chunk0.store_u32(120, 1, AtomicOrdering::Relaxed).is_err());
        assert!(chunk0.store_u32(124, 1, AtomicOrdering::Relaxed).is_err());
        assert!(chunk0.zero_aligned_u32_range(116, 132).is_err());

        // Meanwhile `nBackfillAttempted` at `128..132` MUST succeed as normal mapped data!
        let hdr = WalIndexHeaderData::new(4096, 12, 5, 1, false, [1, 2], [3, 4]).unwrap();
        writer.publish_header(&hdr).unwrap();
        writer.release().unwrap();

        let mut ckpt = shm.acquire_checkpoint(CheckpointMode::Full).unwrap();
        ckpt.set_backfill_attempted(9).unwrap();
        ckpt.set_backfill_completed(7).unwrap();
        let info = ckpt.read_ckpt_info().unwrap();
        assert_eq!(info.n_backfill, 7);
        assert_eq!(info.n_backfill_attempted, 9);
        ckpt.release().unwrap();
    }

    #[test]
    fn test_64k_granularity_chunk_grouping_and_non_relocation_across_12255_frames() {
        // Test BOTH MemoryVfs and OsVfs with 64 KiB `min_shm_granularity` so two 32 KiB
        // `ShmChunk`s share one `Arc<MapView>` without relocating chunk 0 when growing to chunk 2/3!
        let mem_vfs = MemoryVfs::new().with_min_shm_granularity(65_536);
        let mem_db = mem_vfs
            .open(
                Some(Path::new("grow64k.db")),
                OpenFlags::READWRITE | OpenFlags::CREATE,
            )
            .unwrap();
        verify_chunk_grouping_and_growth(&*mem_db);

        let os_vfs = OsVfs::new().with_min_shm_granularity(65_536);
        let tmp_db = make_temp_file_path().unwrap();
        let mut os_db = os_vfs
            .open(
                Some(&tmp_db),
                OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
            )
            .unwrap();
        assert_eq!(
            os_db.lock_state_for_diagnostics().unwrap(),
            Some(LockLevel::NoLock)
        );
        verify_chunk_grouping_and_growth(&*os_db);
        os_db.close().unwrap();
        let mut shm_p = tmp_db.as_os_str().to_os_string();
        shm_p.push("-shm");
        let _ = os_vfs.delete(&PathBuf::from(shm_p), false);
        os_vfs.delete(&tmp_db, false).unwrap();
    }

    fn verify_chunk_grouping_and_growth(db: &dyn VfsFile) {
        let mut shm = db.open_wal_shm().unwrap();
        let mut writer = shm.acquire_writer().unwrap();

        let chunk0_before = writer.ensure_region(0).unwrap();
        let chunk1_before = shm.inspect_mapped_chunk(1).unwrap().unwrap();
        assert!(chunk0_before.shares_view_with(&chunk1_before));
        assert_eq!(chunk0_before.subrange_offset(), 0);
        assert_eq!(chunk1_before.subrange_offset(), 32_768);
        assert_eq!(chunk0_before.view().len(), 65_536);
        let orig_view0_id = chunk0_before.view().debug_view_id();

        // Populate frames up to 12,255 (spanning chunk 0: 1..=4062, chunk 1: 4063..=8158,
        // chunk 2: 8159..=12254, chunk 3: 12255).
        for frame in 1..=12_255u32 {
            let pgno = (frame % 500) + 1;
            writer.record_frame(frame, pgno, 0).unwrap();
        }
        let hdr =
            WalIndexHeaderData::new(65_536, 12_255, 500, 1, false, [10, 20], [30, 40]).unwrap();
        writer.publish_header(&hdr).unwrap();

        let chunk0_after = shm.inspect_mapped_chunk(0).unwrap().unwrap();
        let chunk1_after = shm.inspect_mapped_chunk(1).unwrap().unwrap();
        let chunk2_after = shm.inspect_mapped_chunk(2).unwrap().unwrap();
        let chunk3_after = shm.inspect_mapped_chunk(3).unwrap().unwrap();

        // Chunk 0 and 1 MUST NOT have relocated when chunks 2 & 3 were mapped!
        assert_eq!(chunk0_after.view().debug_view_id(), orig_view0_id);
        assert!(chunk0_after.shares_view_with(&chunk0_before));
        assert!(chunk0_after.shares_view_with(&chunk1_after));
        assert!(chunk2_after.shares_view_with(&chunk3_after));
        assert!(!chunk0_after.shares_view_with(&chunk2_after));

        // Verify boundary frame lookups (4063, 8159, 12255)
        let pg_4063 = (4063 % 500) + 1;
        let pg_8159 = (8159 % 500) + 1;
        let pg_12255 = (12_255 % 500) + 1;
        assert_eq!(
            writer.lookup_page_in_range(pg_4063, 1, 4063).unwrap(),
            Some(4063)
        );
        assert_eq!(
            writer.lookup_page_in_range(pg_8159, 1, 8159).unwrap(),
            Some(8159)
        );
        assert_eq!(
            writer.lookup_page_in_range(pg_12255, 1, 12_255).unwrap(),
            Some(12_255)
        );

        // Truncating above 8158 removes frames 8159..=12255 while keeping <= 8158 intact!
        writer.truncate_frames_above(8158).unwrap();
        assert_eq!(
            writer.lookup_page_in_range(pg_8159, 1, 12_255).unwrap(),
            Some(8159 - 500)
        );

        drop(chunk0_before);
        drop(chunk1_before);
        drop(chunk0_after);
        drop(chunk1_after);
        drop(chunk2_after);
        drop(chunk3_after);
        writer.release().unwrap();
        shm.close(true).unwrap();
    }

    #[test]
    fn test_memory_vfs_wal_shm_multi_connection_conflicts_and_recovery_marks() {
        let vfs = MemoryVfs::new();
        let path = Path::new("multi_wal.db");
        let db1 = vfs
            .open(Some(path), OpenFlags::READWRITE | OpenFlags::CREATE)
            .unwrap();
        let db2 = vfs.open(Some(path), OpenFlags::READWRITE).unwrap();
        let db3 = vfs.open(Some(path), OpenFlags::READWRITE).unwrap();

        let shm1 = db1.open_wal_shm().unwrap();
        let shm2 = db2.open_wal_shm().unwrap();
        let shm3 = db3.open_wal_shm().unwrap();

        // Initialize header with mx_frame = 25
        {
            let mut w1 = shm1.acquire_writer().unwrap();
            assert_eq!(shm2.acquire_writer().unwrap_err().code, ErrorCode::Busy);
            for f in 1..=25u32 {
                w1.record_frame(f, f, 0).unwrap();
            }
            let hdr = WalIndexHeaderData::new(4096, 25, 25, 1, false, [1, 1], [10, 20]).unwrap();
            w1.publish_header(&hdr).unwrap();
            w1.release().unwrap();
        }

        // Reader 2 holds slot 2 with mark 15; Reader 3 holds slot 0 (DB-only)
        let r2 = shm2.acquire_read_slot_with_mark(2, Some(15)).unwrap();
        let r3 = shm3.acquire_read_slot(0).unwrap();

        // Recovery on shm1 (`WRITE -> CKPT + RECOVER` WITHOUT locking `READ(0)`!):
        // r3 holds `READ(0)` and MUST NOT block recovery!
        // r2 holds `READ(2)`, so recovery MUST skip slot 2 (`BUSY`) leaving mark=15 untouched,
        // while setting slot 1 = mx_frame (25) and slots 3,4 = READMARK_NOT_USED!
        let w1 = shm1.acquire_writer().unwrap();
        let mut rec = w1.enter_recovery().unwrap_or_else(|(_, e)| panic!("{e}"));
        let hdr = WalIndexHeaderData::new(4096, 25, 25, 2, false, [1, 1], [10, 20]).unwrap();
        let (_, updated) = rec.finish_recovery_header_and_marks(&hdr).unwrap();
        assert_eq!(updated, [true, true, false, true, true]);

        let ckpt_info = r2.read_ckpt_info().unwrap();
        assert_eq!(ckpt_info.n_backfill, 0);
        assert_eq!(ckpt_info.n_backfill_attempted, 25);
        assert_eq!(ckpt_info.read_marks[0], 0);
        assert_eq!(ckpt_info.read_marks[1], 25);
        assert_eq!(ckpt_info.read_marks[2], 15);
        assert_eq!(ckpt_info.read_marks[3], READMARK_NOT_USED);
        assert_eq!(ckpt_info.read_marks[4], READMARK_NOT_USED);

        rec.release().unwrap();
        r2.release().unwrap();
        r3.release().unwrap();
    }

    /// Reference `walChecksumBytes`: one byte-assembled 32-bit word at a time.
    fn reference_wal_checksum(
        endian: WalChecksumEndian,
        data: &[u8],
        initial: Option<[u32; 2]>,
    ) -> [u32; 2] {
        let [mut s1, mut s2] = initial.unwrap_or([0, 0]);
        let word = |b: &[u8]| -> u32 {
            let be = (u32::from(b[0]) << 24)
                | (u32::from(b[1]) << 16)
                | (u32::from(b[2]) << 8)
                | u32::from(b[3]);
            let big = match endian {
                WalChecksumEndian::Big => true,
                WalChecksumEndian::Little => false,
                WalChecksumEndian::Native => cfg!(target_endian = "big"),
            };
            if big { be } else { be.swap_bytes() }
        };
        let mut i = 0;
        while i < data.len() {
            s1 = s1.wrapping_add(word(&data[i..i + 4])).wrapping_add(s2);
            s2 = s2.wrapping_add(word(&data[i + 4..i + 8])).wrapping_add(s1);
            i += 8;
        }
        [s1, s2]
    }

    #[test]
    fn test_wal_checksum_matches_reference_for_every_byte_order_and_length() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut data = vec![0u8; 65_536];
        for b in &mut data {
            seed = seed
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            *b = (seed >> 56) as u8;
        }
        for endian in [
            WalChecksumEndian::Native,
            WalChecksumEndian::Big,
            WalChecksumEndian::Little,
        ] {
            for len in [8usize, 16, 24, 40, 48, 512, 4096, 65_536] {
                for start in [0usize, 1, 3] {
                    if start + len > data.len() {
                        continue;
                    }
                    let slice = &data[start..start + len];
                    for initial in [None, Some([0xdead_beef, 0x0bad_f00d])] {
                        assert_eq!(
                            wal_checksum_with_endian(endian, slice, initial).unwrap(),
                            reference_wal_checksum(endian, slice, initial),
                            "endian={endian:?} len={len} start={start} initial={initial:?}"
                        );
                    }
                }
            }
        }
        // Chaining a split buffer equals checksumming it whole (header 8 bytes + page payload).
        let whole =
            wal_checksum_with_endian(WalChecksumEndian::Little, &data[..4104], None).unwrap();
        let head = wal_checksum_with_endian(WalChecksumEndian::Little, &data[..8], None).unwrap();
        let tail = wal_checksum_with_endian(WalChecksumEndian::Little, &data[8..4104], Some(head))
            .unwrap();
        assert_eq!(whole, tail);

        assert_eq!(
            wal_checksum_bytes(true, &data[..40], None).unwrap(),
            reference_wal_checksum(WalChecksumEndian::Native, &data[..40], None)
        );
        for bad in [0usize, 4, 7, 12, 4097] {
            assert_eq!(
                wal_checksum_with_endian(WalChecksumEndian::Native, &data[..bad], None)
                    .unwrap_err()
                    .code,
                ErrorCode::Misuse
            );
        }
    }

    #[test]
    fn test_shm_chunk_offset_validation_accepts_exactly_the_documented_accesses() {
        use std::sync::atomic::Ordering as AO;

        let vfs = MemoryVfs::new();
        let path = Path::new("offsets.db");
        let db = vfs
            .open(Some(path), OpenFlags::READWRITE | OpenFlags::CREATE)
            .unwrap();
        let shm = db.open_wal_shm().unwrap();
        let mut writer = shm.acquire_writer().unwrap();
        let chunk0 = writer.ensure_region(0).unwrap();
        let chunk1 = writer.ensure_region(1).unwrap();

        let offsets: Vec<usize> = (0..200)
            .chain(16_380..16_390)
            .chain(32_756..32_776)
            .chain([usize::MAX - 3, usize::MAX - 1, usize::MAX])
            .collect();
        for (region, chunk) in [(0u32, &chunk0), (1u32, &chunk1)] {
            for &off in &offsets {
                for width in [4usize, 2] {
                    let in_range = off % width == 0
                        && off.checked_add(width).is_some_and(|e| e <= SHM_CHUNK_SIZE);
                    let firewalled = region == 0
                        && off < WAL_LOCK_OFFSET + WAL_LOCK_LEN
                        && off.saturating_add(width) > WAL_LOCK_OFFSET;
                    let expect_ok = in_range && !firewalled;
                    let (load_ok, store_ok) = if width == 4 {
                        (
                            chunk.load_u32(off, AO::Acquire).is_ok(),
                            chunk.store_u32(off, 0, AO::Release).is_ok(),
                        )
                    } else {
                        (
                            chunk.load_u16(off, AO::Acquire).is_ok(),
                            chunk.store_u16(off, 0, AO::Release).is_ok(),
                        )
                    };
                    assert_eq!(
                        load_ok, expect_ok,
                        "load region={region} off={off} w={width}"
                    );
                    assert_eq!(
                        store_ok, expect_ok,
                        "store region={region} off={off} w={width}"
                    );
                    if !expect_ok {
                        let err = if width == 4 {
                            chunk.load_u32(off, AO::Acquire).unwrap_err()
                        } else {
                            chunk.load_u16(off, AO::Acquire).unwrap_err()
                        };
                        assert_eq!(err.code, ErrorCode::Misuse);
                    }
                }
            }
        }

        // Values round-trip through the accepted fast path at the region edges.
        chunk1
            .store_u32(SHM_CHUNK_SIZE - 4, 0xa1b2_c3d4, AO::Release)
            .unwrap();
        assert_eq!(
            chunk1.load_u32(SHM_CHUNK_SIZE - 4, AO::Acquire).unwrap(),
            0xa1b2_c3d4
        );
        chunk1
            .store_u16(SHM_CHUNK_SIZE - 6, 0xbeef, AO::Release)
            .unwrap();
        assert_eq!(
            chunk1.load_u16(SHM_CHUNK_SIZE - 6, AO::Acquire).unwrap(),
            0xbeef
        );
        chunk0.store_u32(128, 77, AO::Release).unwrap();
        assert_eq!(chunk0.load_u32(128, AO::Acquire).unwrap(), 77);
        writer.release().unwrap();

        // A read-only `-shm` view still loads but reports `SQLITE_READONLY` on stores.
        let ro_db = vfs.open(Some(path), OpenFlags::READONLY).unwrap();
        let ro_shm = ro_db.open_wal_shm().unwrap();
        let ro_chunk = ro_shm.inspect_mapped_chunk(1).unwrap().unwrap();
        assert_eq!(
            ro_chunk.load_u32(SHM_CHUNK_SIZE - 4, AO::Acquire).unwrap(),
            0xa1b2_c3d4
        );
        assert_eq!(
            ro_chunk.store_u32(0, 1, AO::Release).unwrap_err().code,
            ErrorCode::ReadOnly
        );
        assert_eq!(
            ro_chunk.store_u16(2, 1, AO::Release).unwrap_err().code,
            ErrorCode::ReadOnly
        );
    }

    #[test]
    fn test_wal_shm_post_read_lock_verify_matches_separate_steps_and_cache_is_released_on_close() {
        let vfs = MemoryVfs::new();
        let path = Path::new("postlock.db");
        let db1 = vfs
            .open(Some(path), OpenFlags::READWRITE | OpenFlags::CREATE)
            .unwrap();
        let db2 = vfs.open(Some(path), OpenFlags::READWRITE).unwrap();
        let shm1 = Arc::new(db1.open_wal_shm().unwrap());
        let shm2 = Arc::new(db2.open_wal_shm().unwrap());

        // Before region 0 exists: no header, and nothing is cached.
        assert!(shm2.try_read_header_and_ckpt_info().unwrap().is_none());

        let hdr = {
            let mut w1 = shm1.acquire_writer().unwrap();
            for f in 1..=25u32 {
                w1.record_frame(f, f, f - 1).unwrap();
            }
            let hdr = WalIndexHeaderData::new(4096, 25, 25, 1, false, [1, 1], [10, 20]).unwrap();
            let published = w1.publish_header(&hdr).unwrap();
            w1.release().unwrap();
            published
        };

        // The first probe above saw an unmapped region 0; later probes must see the new mapping.
        let (live, ckpt) = shm2.try_read_header_and_ckpt_info().unwrap().unwrap();
        assert_eq!(live, hdr);
        assert_eq!(ckpt.n_backfill, 0);

        assert!(shm2.try_claim_read_mark(1, 25, false).unwrap());
        let rg = WalShm::acquire_owned_read_slot_with_mark(&shm2, 1, None, false).unwrap();
        assert_eq!(
            shm2.lock_state().unwrap().mode(),
            WalLockMode::Reading { slot: 1 }
        );
        assert!(
            shm2.lock_state()
                .unwrap()
                .holds_shared(wal_read_lock_slot(1).unwrap())
        );

        let mut other = hdr;
        other.change_counter += 1;
        for (mark, expected_hdr) in [(25u32, hdr), (24, hdr), (25, other), (7, other)] {
            let separate = (
                rg.read_ckpt_info().unwrap().n_backfill,
                rg.verify_post_lock(Some(mark), &expected_hdr).unwrap(),
            );
            let combined = rg
                .read_backfill_and_verify_post_lock(mark, &expected_hdr)
                .unwrap();
            assert_eq!(combined, separate, "mark={mark}");
            assert_eq!(combined.1, mark == 25 && expected_hdr == hdr);
        }

        // A concurrent commit (new header published by the other connection) is detected by both.
        let hdr2 = {
            let mut w1 = shm1.acquire_writer().unwrap();
            w1.record_frame(26, 3, 25).unwrap();
            let next = WalIndexHeaderData::new(4096, 26, 25, 2, false, [2, 2], [10, 20]).unwrap();
            let published = w1.publish_header(&next).unwrap();
            w1.release().unwrap();
            published
        };
        assert!(!rg.verify_post_lock(Some(25), &hdr).unwrap());
        assert_eq!(
            rg.read_backfill_and_verify_post_lock(25, &hdr).unwrap(),
            (0, false)
        );
        assert_eq!(
            rg.read_backfill_and_verify_post_lock(25, &hdr2).unwrap(),
            (0, true)
        );
        assert_eq!(rg.read_header_verified().unwrap(), hdr2);
        rg.unlock().unwrap();
        assert_eq!(shm2.lock_state().unwrap().mode(), WalLockMode::Idle);
        assert_eq!(shm2.lock_state().unwrap().held_mask(), 0);

        // The cached region-0 mapping is dropped by `close_shared`, and a closed handle refuses
        // further reads instead of repopulating it.
        let probe = shm1.inspect_mapped_chunk(0).unwrap().unwrap();
        let refs_with_cache = Arc::strong_count(probe.view());
        shm2.close_shared(false).unwrap();
        assert_eq!(Arc::strong_count(probe.view()), refs_with_cache - 1);
        assert_eq!(
            shm2.try_read_header_and_ckpt_info().unwrap_err().code,
            ErrorCode::Misuse
        );
        assert_eq!(
            WalShm::acquire_owned_read_slot_with_mark(&shm2, 0, None, false)
                .unwrap_err()
                .code,
            ErrorCode::Misuse
        );
        assert_eq!(Arc::strong_count(probe.view()), refs_with_cache - 1);
        drop(probe);
        shm1.close_shared(true).unwrap();
    }

    #[test]
    fn test_lock_geometry_mismatch_rejected_on_memory_and_os_vfs() {
        let mem_vfs = MemoryVfs::with_lock_geometry(LockGeometry::PRODUCTION);
        let h1 = mem_vfs
            .open(
                Some(Path::new("geom.db")),
                OpenFlags::READWRITE | OpenFlags::CREATE,
            )
            .unwrap();
        let err = mem_vfs
            .open_with_lock_geometry(
                Some(Path::new("geom.db")),
                OpenFlags::READWRITE,
                LockGeometry::TEST_64K,
            )
            .err()
            .expect("conflicting LockGeometry must be rejected");
        assert_eq!(err.code, ErrorCode::Misuse);
        drop(h1);
        // Once all handles close, opening with TEST_64K succeeds!
        let _h2 = mem_vfs
            .open_with_lock_geometry(
                Some(Path::new("geom.db")),
                OpenFlags::READWRITE,
                LockGeometry::TEST_64K,
            )
            .unwrap();

        // Same enforcement on physical OsVfs inode!
        let vfs_prod = OsVfs::with_lock_geometry(LockGeometry::PRODUCTION);
        let vfs_test = OsVfs::with_lock_geometry(LockGeometry::TEST_64K);
        let tmp = make_temp_file_path().unwrap();
        let mut os_h1 = vfs_prod
            .open(Some(&tmp), OpenFlags::READWRITE | OpenFlags::CREATE)
            .unwrap();
        os_h1.lock(LockLevel::Shared).unwrap();
        os_h1.lock(LockLevel::Reserved).unwrap();
        assert_eq!(
            vfs_test
                .open(Some(&tmp), OpenFlags::READWRITE)
                .err()
                .expect("conflicting LockGeometry on physical inode must be rejected")
                .code,
            ErrorCode::Misuse
        );
        // Existing RESERVED lock must remain intact after rejected open!
        assert!(os_h1.check_reserved_lock().unwrap());
        os_h1.close().unwrap();

        let mut os_h2 = vfs_test.open(Some(&tmp), OpenFlags::READWRITE).unwrap();
        os_h2.close().unwrap();
        vfs_prod.delete(&tmp, false).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_private_sorter_fetch_range_stays_within_truncated_length() {
        let flags = OpenFlags::TEMP_JOURNAL | OpenFlags::READWRITE | OpenFlags::CREATE
            | OpenFlags::EXCLUSIVE | OpenFlags::DELETEONCLOSE;
        let mut file = OsVfs::default().open(None, flags).unwrap();
        if !file.supports_fetch_range() {
            return; // This filesystem uses the named fallback.
        }
        file.mmap_size(8192).unwrap();
        file.set_chunk_size(4096).unwrap();
        file.size_hint(2000).unwrap();
        assert_eq!(file.file_size().unwrap(), 4096);
        assert!(file.fetch_range(0, 2000).unwrap().is_none());

        let mapping = file.fetch_range(0, 1024).unwrap().unwrap();
        let mut bytes = [0; 16];
        file.write_at(&[57; 16], 500).unwrap();
        mapping.copy_into(500, &mut bytes).unwrap();
        assert_eq!(bytes, [57; 16]);
        assert!(file.unfetch_all().is_err());
        // (unixTruncate() rounds the size up to the chunk size: clear it to truncate to 508)
        file.set_chunk_size(0).unwrap();
        file.truncate(508).unwrap();
        assert!(mapping.copy_into(500, &mut bytes).is_err());
        mapping.copy_into(500, &mut bytes[..8]).unwrap();
        drop(mapping);
        file.unfetch_all().unwrap();
        file.close().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_unlinked_sorter_kernel_copy_keeps_open_handle_and_current_bytes() {
        let flags = OpenFlags::TEMP_JOURNAL | OpenFlags::READWRITE | OpenFlags::CREATE
            | OpenFlags::EXCLUSIVE | OpenFlags::DELETEONCLOSE;
        let file: Arc<dyn VfsFile> = Arc::from(OsVfs::default().open(None, flags).unwrap());
        if !file.supports_sorter_range() || file.supports_fetch_range() {
            return;
        }
        file.mmap_size(8192).unwrap();
        file.set_sorter_chunk_size(4096).unwrap();
        file.size_hint(2000).unwrap();
        assert_eq!(file.file_size().unwrap(), 4096);
        assert!(file.fetch_range(0, 1024).unwrap().is_none());
        let range = Arc::clone(&file).fetch_sorter_range(0, 1024).unwrap().unwrap();
        let worker_range = Arc::clone(&file).fetch_worker_sorter_range(0, 1024).unwrap().unwrap();
        let copy_error = SqliteError::with_extended(extended::SQLITE_IOERR_READ, ErrorCode::IoErr.as_str());
        assert!(worker_range.can_buffer_after_copy_error(&copy_error));
        assert!(!worker_range.can_buffer_after_copy_error(&SqliteError::misuse("fetch range out of bounds")));
        file.write_at(&[57; 16], 500).unwrap();
        let mut bytes = [0; 16];
        range.copy_into(500, &mut bytes).unwrap();
        assert_eq!(bytes, [57; 16]);
        file.truncate(508).unwrap();
        assert!(range.copy_into(500, &mut bytes).is_err());
        assert!(file.unfetch_all().is_err());
        drop(file);
        range.copy_into(500, &mut bytes[..8]).unwrap();
        worker_range.copy_into(500, &mut bytes[..8]).unwrap();
        assert_eq!(bytes, [57; 16]);
    }

    #[test]
    fn test_memory_vfs_read_write_short_read_zero_fill() {
        let vfs = MemoryVfs::new();
        let path = Path::new("test.db");
        let file = vfs
            .open(Some(path), OpenFlags::READWRITE | OpenFlags::CREATE)
            .unwrap();

        file.write_at(b"hello", 0).unwrap();
        assert_eq!(file.file_size().unwrap(), 5);

        let mut buf = [0xffu8; 8];
        let n = file.read_at(&mut buf, 0).unwrap();
        assert_eq!(n, 5);
        assert_eq!(&buf, b"hello\0\0\0");

        file.truncate(2).unwrap();
        assert_eq!(file.file_size().unwrap(), 2);
        vfs.delete(path, false).unwrap();
        assert!(!vfs.exists(path).unwrap());
    }

    #[test]
    fn test_memory_vfs_lock_conflicts() {
        let vfs = MemoryVfs::new();
        let path = Path::new("locks.db");
        let h1 = vfs
            .open(Some(path), OpenFlags::READWRITE | OpenFlags::CREATE)
            .unwrap();
        let h2 = vfs.open(Some(path), OpenFlags::READWRITE).unwrap();

        h1.lock(LockLevel::Shared).unwrap();
        h2.lock(LockLevel::Shared).unwrap();
        assert!(!h2.check_reserved_lock().unwrap());

        h1.lock(LockLevel::Reserved).unwrap();
        assert!(h2.check_reserved_lock().unwrap());
        assert_eq!(
            h2.lock(LockLevel::Reserved).unwrap_err().code,
            ErrorCode::Busy
        );

        assert_eq!(
            h1.lock(LockLevel::Exclusive).unwrap_err().code,
            ErrorCode::Busy
        );
        assert_eq!(h1.lock_level(), LockLevel::Pending);

        h2.unlock(LockLevel::NoLock).unwrap();
        h1.lock(LockLevel::Exclusive).unwrap();
        assert_eq!(
            h2.lock(LockLevel::Shared).unwrap_err().code,
            ErrorCode::Busy
        );

        h1.unlock(LockLevel::Shared).unwrap();
        h2.lock(LockLevel::Shared).unwrap();
    }

    #[test]
    fn test_os_vfs_temp_file_and_in_process_locks() {
        let vfs = OsVfs::new();
        let tmp = make_temp_file_path().unwrap();
        let h1 = vfs
            .open(Some(&tmp), OpenFlags::READWRITE | OpenFlags::CREATE)
            .unwrap();
        let h2 = vfs.open(Some(&tmp), OpenFlags::READWRITE).unwrap();

        h1.write_at(b"SQLite format 3\0", 0).unwrap();
        let mut hdr = [0u8; 16];
        assert_eq!(h2.read_at(&mut hdr, 0).unwrap(), 16);
        assert_eq!(&hdr, b"SQLite format 3\0");

        h1.lock(LockLevel::Shared).unwrap();
        h1.lock(LockLevel::Reserved).unwrap();
        h2.lock(LockLevel::Shared).unwrap();
        assert!(h2.check_reserved_lock().unwrap());
        assert_eq!(
            h2.lock(LockLevel::Reserved).unwrap_err().code,
            ErrorCode::Busy
        );

        h2.unlock(LockLevel::NoLock).unwrap();
        drop(h2);
        assert!(h1.check_reserved_lock().unwrap());

        h1.unlock(LockLevel::NoLock).unwrap();
        drop(h1);
        vfs.delete(&tmp, false).unwrap();
    }

    #[test]
    fn test_super_journal_open_flags_and_one_shot_dir_sync() {
        assert_eq!(OpenFlags::SUPER_JOURNAL, OpenFlags::MASTER_JOURNAL);
        assert_eq!(OpenFlags::SUPER_JOURNAL.0, 0x0000_4000);
        assert!(
            (OpenFlags::READWRITE
                | OpenFlags::CREATE
                | OpenFlags::EXCLUSIVE
                | OpenFlags::SUPER_JOURNAL)
                .requires_initial_dir_sync()
        );
        assert!(
            (OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_JOURNAL)
                .requires_initial_dir_sync()
        );
        assert!(
            (OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::WAL).requires_initial_dir_sync()
        );
        assert!(!(OpenFlags::READONLY | OpenFlags::SUPER_JOURNAL).requires_initial_dir_sync());
        assert!(
            !(OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB)
                .requires_initial_dir_sync()
        );
        assert!(
            !(OpenFlags::READWRITE
                | OpenFlags::CREATE
                | OpenFlags::DELETEONCLOSE
                | OpenFlags::SUPER_JOURNAL)
                .requires_initial_dir_sync()
        );

        // Verify MemoryVfs exclusive creation + readonly open for SUPER_JOURNAL
        let mem_vfs = MemoryVfs::new();
        let mem_sj = Path::new("main.db-mj1234569AB");
        let mut w_mem = mem_vfs
            .open(
                Some(mem_sj),
                OpenFlags::READWRITE
                    | OpenFlags::CREATE
                    | OpenFlags::EXCLUSIVE
                    | OpenFlags::SUPER_JOURNAL,
            )
            .unwrap();
        assert_eq!(
            mem_vfs
                .open(
                    Some(mem_sj),
                    OpenFlags::READWRITE
                        | OpenFlags::CREATE
                        | OpenFlags::EXCLUSIVE
                        | OpenFlags::SUPER_JOURNAL,
                )
                .err()
                .unwrap()
                .code,
            ErrorCode::CantOpen
        );
        w_mem
            .write_at(b"main.db-journal\0aux.db-journal\0", 0)
            .unwrap();
        w_mem.sync(SyncFlags::Normal).unwrap();
        w_mem.close().unwrap();

        let mut r_mem = mem_vfs
            .open(Some(mem_sj), OpenFlags::READONLY | OpenFlags::SUPER_JOURNAL)
            .unwrap();
        assert!(r_mem.is_readonly());
        let mut rbuf = vec![0u8; r_mem.file_size().unwrap() as usize];
        assert_eq!(r_mem.read_at(&mut rbuf, 0).unwrap(), rbuf.len());
        assert_eq!(&rbuf, b"main.db-journal\0aux.db-journal\0");
        assert_eq!(
            r_mem.write_at(b"x", 0).unwrap_err().code,
            ErrorCode::ReadOnly
        );
        r_mem.close().unwrap();
        mem_vfs.delete(mem_sj, true).unwrap();
        assert!(!mem_vfs.exists(mem_sj).unwrap());

        // Verify OsVfs exclusive creation, readonly open, and one-shot parent-directory sync
        let os_vfs = OsVfs::new();
        for (suffix, kind_flag, expected_dir_sync) in [
            ("-mjABCDEF901", OpenFlags::SUPER_JOURNAL, 1usize),
            ("-journal", OpenFlags::MAIN_JOURNAL, 1usize),
            ("-wal", OpenFlags::WAL, 1usize),
            ("", OpenFlags::MAIN_DB, 0usize),
        ] {
            let base = make_temp_file_path().unwrap();
            let target = PathBuf::from(format!("{}{suffix}", base.display()));
            let _ = os_vfs.delete(&target, false);
            TEST_OS_DIR_SYNC_COUNT.with(|c| c.set(0));

            let mut wf = os_vfs
                .open(
                    Some(&target),
                    OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::EXCLUSIVE | kind_flag,
                )
                .unwrap();
            if kind_flag == OpenFlags::SUPER_JOURNAL {
                assert_eq!(
                    os_vfs
                        .open(
                            Some(&target),
                            OpenFlags::READWRITE
                                | OpenFlags::CREATE
                                | OpenFlags::EXCLUSIVE
                                | OpenFlags::SUPER_JOURNAL,
                        )
                        .err()
                        .unwrap()
                        .code,
                    ErrorCode::CantOpen
                );
            }
            wf.write_at(b"payload\0", 0).unwrap();
            // First sync fires parent-directory sync iff `requires_initial_dir_sync()`.
            wf.sync(SyncFlags::Normal).unwrap();
            assert_eq!(
                TEST_OS_DIR_SYNC_COUNT.with(std::cell::Cell::get),
                expected_dir_sync
            );
            // Second sync on the same handle must NOT re-sync the parent directory.
            wf.write_at(b"more\0", 8).unwrap();
            wf.sync(SyncFlags::Normal).unwrap();
            assert_eq!(
                TEST_OS_DIR_SYNC_COUNT.with(std::cell::Cell::get),
                expected_dir_sync
            );
            wf.close().unwrap();

            if kind_flag == OpenFlags::SUPER_JOURNAL {
                let mut rf = os_vfs
                    .open(
                        Some(&target),
                        OpenFlags::READONLY | OpenFlags::SUPER_JOURNAL,
                    )
                    .unwrap();
                assert!(rf.is_readonly());
                let mut out = [0u8; 8];
                assert_eq!(rf.read_at(&mut out, 0).unwrap(), 8);
                assert_eq!(&out, b"payload\0");
                rf.close().unwrap();
            }

            os_vfs.delete(&target, true).unwrap();
            assert!(!os_vfs.exists(&target).unwrap());
        }
    }

    /// Port of `sqlite/test/c/unix-nullio1.c` (trunk `fe0b2bc`, bug af7f95a83f3be11d):
    /// After `SQLITE_FCNTL_NULL_IO` closes a handle's OS file descriptor, closing that handle
    /// while another handle holds a lock must NOT park a pending fd that would later close an
    /// unrelated descriptor reusing the same fd number.
    #[cfg(unix)]
    #[test]
    fn unix_nullio1_fe0b2bc() {
        use std::io::Read;
        use std::os::fd::AsRawFd;

        let dir = std::env::temp_dir().join(format!(
            "sqliters-nullio1-{}-{}",
            std::process::id(),
            NEXT_CONNECTION_ID.fetch_add(1, AtomicOrdering::Relaxed)
        ));
        let _ = fs::create_dir_all(&dir);
        let db_path = dir.join("unix-nullio1.db");

        let vfs = OsVfs::new();
        let mut h_b = vfs
            .open(
                Some(&db_path),
                OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
            )
            .unwrap();
        h_b.write_at(b"hello-nullio-fe0b2bc", 0).unwrap();
        h_b.lock(LockLevel::Shared).unwrap();

        let mut h_a = vfs
            .open(
                Some(&db_path),
                OpenFlags::READWRITE | OpenFlags::MAIN_DB,
            )
            .unwrap();
        let mut tmp = [0u8; 5];
        assert_eq!(h_a.read_at(&mut tmp, 0).unwrap(), 5);
        assert_eq!(&tmp, b"hello");
        // Drop h_a's OS fd via SQLITE_FCNTL_NULL_IO, then close h_a while h_b holds SHARED lock.
        h_a.null_io().unwrap();
        h_a.close().unwrap();

        // Open an unrelated descriptor which may reuse the fd number h_a released.
        let mut reused = File::open(&db_path).unwrap();
        let reused_fd = reused.as_raw_fd();
        assert!(reused_fd >= 0);

        // Releasing the last lock and closing h_b drains any pending-close fds.
        h_b.unlock(LockLevel::NoLock).unwrap();
        h_b.close().unwrap();

        // `reused` must still be open and readable (not closed by SQLite).
        let mut content = String::new();
        reused.read_to_string(&mut content).expect("reused fd must remain open");
        assert_eq!(content, "hello-nullio-fe0b2bc");

        let _ = fs::remove_dir_all(&dir);
    }
}
