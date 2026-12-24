//! `appendvfs`: a VFS shim that lets a database live at the end of another file (a port of
//! `sqlite/ext/misc/appendvfs.c`; the shell builds it in, `sqlite3_appendvfs_init()` registers
//! it as "apndvfs" on top of the default VFS).
//!
//! The file ends with the 25-byte append mark `Start-Of-SQLite3-NNNNNNNN` (`NNNNNNNN` = the
//! big-endian offset of page 1, a multiple of 512). A file that is an ordinary database is
//! passed through to the underlying VFS untouched (rule 3 of the file header).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};

use sqliters_types::{ErrorCode, LockGeometry, Result, SqliteError};

use crate::{FetchPage, LockLevel, OpenFlags, ShmOpenOptions, SyncFlags, Vfs, VfsFile, WalShm};

/// `APND_MARK_PREFIX`
const APND_MARK_PREFIX: &[u8; 17] = b"Start-Of-SQLite3-";
const APND_MARK_PREFIX_SZ: usize = 17;
/// `APND_MARK_FOS_SZ`
const APND_MARK_FOS_SZ: usize = 8;
/// `APND_MARK_SIZE`
pub const APND_MARK_SIZE: usize = APND_MARK_PREFIX_SZ + APND_MARK_FOS_SZ;
/// `APND_MAX_SIZE`
const APND_MAX_SIZE: i64 = 0x4000_0000;
/// `APND_ROUNDUP`
const APND_ROUNDUP: i64 = 4096;
const APND_ALIGN_MASK: i64 = APND_ROUNDUP - 1;
/// `apvfsSqliteHdr`
const APVFS_SQLITE_HDR: &[u8; 16] = b"SQLite format 3\0";

/// `APND_START_ROUNDUP`
fn start_roundup(fsz: i64) -> i64 {
    (fsz + APND_ALIGN_MASK) & !APND_ALIGN_MASK
}

/// An `xRead` that must return all the bytes: a short read is `SQLITE_IOERR_SHORT_READ`.
fn read_full(f: &dyn VfsFile, buf: &mut [u8], offset: i64) -> bool {
    offset >= 0 && matches!(f.read_at(buf, offset as u64), Ok(n) if n == buf.len())
}

/// `apndReadMark` (appendvfs.c:508): the start of the appended database when the file ends with
/// a valid append mark, else -1.
fn read_mark(sz: i64, f: &dyn VfsFile) -> i64 {
    let mut a = [0u8; APND_MARK_SIZE];
    if APND_MARK_SIZE as i64 != (sz & 0x1ff) {
        return -1;
    }
    if !read_full(f, &mut a, sz - APND_MARK_SIZE as i64) {
        return -1;
    }
    if &a[..APND_MARK_PREFIX_SZ] != APND_MARK_PREFIX {
        return -1;
    }
    let mut msbs = 8 * (APND_MARK_FOS_SZ as u32 - 1);
    let mut i_mark = i64::from(a[APND_MARK_PREFIX_SZ] & 0x7f) << msbs;
    for i in 1..8 {
        msbs -= 8;
        i_mark |= i64::from(a[APND_MARK_PREFIX_SZ + i]) << msbs;
    }
    if i_mark > sz - APND_MARK_SIZE as i64 - 512 {
        return -1;
    }
    if i_mark & 0x1ff != 0 {
        return -1;
    }
    i_mark
}

/// `apndIsAppendvfsDatabase` (appendvfs.c:537)
fn is_appendvfs_database(sz: i64, f: &dyn VfsFile) -> bool {
    let i_mark = read_mark(sz, f);
    if i_mark >= 0 {
        let mut hdr = [0u8; 16];
        // (the header is compared with its 16 bytes, "SQLite format 3" and its NUL)
        if read_full(f, &mut hdr, i_mark)
            && hdr == *APVFS_SQLITE_HDR
            && (sz & 0x1ff) == APND_MARK_SIZE as i64
            && sz >= 512 + APND_MARK_SIZE as i64
        {
            return true;
        }
    }
    false
}

/// `apndIsOrdinaryDatabaseFile` (appendvfs.c:562)
fn is_ordinary_database_file(sz: i64, f: &dyn VfsFile) -> bool {
    let mut hdr = [0u8; 16];
    !(is_appendvfs_database(sz, f) || (sz & 0x1ff) != 0 || !read_full(f, &mut hdr, 0) || hdr != *APVFS_SQLITE_HDR)
}

/// `apnd_vfs`: the shim registered as "apndvfs" on top of `orig` (the default VFS).
pub struct AppendVfs {
    orig: Arc<dyn Vfs>,
}

impl AppendVfs {
    /// `sqlite3_appendvfs_init()`: the shim over the default VFS `orig`.
    pub fn new(orig: Arc<dyn Vfs>) -> Self {
        Self { orig }
    }
}

impl Vfs for AppendVfs {
    fn name(&self) -> &str {
        "apndvfs"
    }

    fn is_sqlite_memdb(&self) -> bool {
        self.orig.is_sqlite_memdb()
    }

    fn temporary_directory_writable(&self, path: &Path) -> bool {
        self.orig.temporary_directory_writable(path)
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.orig.lock_geometry()
    }

    /// `apnd_vfs.mxPathname`
    fn max_pathname(&self) -> usize {
        1024
    }

    /// `apndOpen` (appendvfs.c:604)
    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        if !flags.contains(OpenFlags::MAIN_DB) {
            // not for transient or temporary databases: the base VFS opens the file
            return self.orig.open(path, flags);
        }
        let mut base = self.orig.open(path, flags)?;
        let sz = match base.file_size() {
            Ok(sz) => sz as i64,
            Err(e) => {
                let _ = base.close();
                return Err(e);
            }
        };
        if is_ordinary_database_file(sz, &*base) {
            // the instance mimics the base file
            return Ok(Box::new(AppendFile { inner: Some(base), pg_one: 0, mark: AtomicI64::new(-1), plain: true }));
        }
        let pg_one = read_mark(sz, &*base);
        if pg_one >= 0 {
            // append mark found
            return Ok(Box::new(AppendFile {
                inner: Some(base),
                pg_one,
                mark: AtomicI64::new(sz - APND_MARK_SIZE as i64),
                plain: false,
            }));
        }
        if !flags.contains(OpenFlags::CREATE) {
            let _ = base.close();
            return Err(SqliteError::new(ErrorCode::CantOpen, ErrorCode::CantOpen.as_str()));
        }
        // round the new location to a page boundary; nothing is written until the first write
        Ok(Box::new(AppendFile {
            inner: Some(base),
            pg_one: start_roundup(sz),
            mark: AtomicI64::new(-1),
            plain: false,
        }))
    }

    /// `apndDelete`: the underlying file is deleted too.
    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.orig.delete(path, sync_dir)
    }

    fn delete_existing(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.orig.delete_existing(path, sync_dir)
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        self.orig.exists(path)
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        self.orig.full_pathname(path)
    }

    fn randomness(&self, buf: &mut [u8]) {
        self.orig.randomness(buf);
    }

    fn sleep(&self, microseconds: u64) {
        self.orig.sleep(microseconds);
    }

    fn current_time_int64(&self) -> i64 {
        self.orig.current_time_int64()
    }

    fn current_unix_millis(&self) -> i64 {
        self.orig.current_unix_millis()
    }
}

/// `ApndFile`: an open appended database (or, for an ordinary database, the base file itself).
struct AppendFile {
    inner: Option<Box<dyn VfsFile>>,
    /// `iPgOne`: the offset to the start of the database
    pg_one: i64,
    /// `iMark`: the offset of the append mark, -1 if unwritten
    mark: AtomicI64,
    /// an ordinary database file: every method is the base file's
    plain: bool,
}

impl AppendFile {
    fn sub(&self) -> &dyn VfsFile {
        self.inner.as_deref().expect("appendvfs file used after close")
    }

    /// `apndWriteMark` (appendvfs.c:259): `i_write_end` is the appendvfs-relative offset of the
    /// new mark; `iMark` is updated only when the write succeeds.
    fn write_mark(&self, i_write_end: i64) -> Result<()> {
        let mut i_pg_one = self.pg_one;
        let mut a = [0u8; APND_MARK_SIZE];
        a[..APND_MARK_PREFIX_SZ].copy_from_slice(APND_MARK_PREFIX);
        for i in (0..APND_MARK_FOS_SZ).rev() {
            a[APND_MARK_PREFIX_SZ + i] = (i_pg_one & 0xff) as u8;
            i_pg_one >>= 8;
        }
        let i_write_end = i_write_end + self.pg_one;
        self.sub().write_at(&a, i_write_end as u64)?;
        self.mark.store(i_write_end, Ordering::Relaxed);
        Ok(())
    }
}

impl VfsFile for AppendFile {
    /// `apndRead`
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        self.sub().read_at(buf, offset + self.pg_one as u64)
    }

    /// `apndWrite` (appendvfs.c:287)
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        if self.plain {
            return self.sub().write_at(buf, offset);
        }
        let i_write_end = offset as i64 + buf.len() as i64;
        if i_write_end + self.pg_one >= APND_MAX_SIZE - APND_MARK_SIZE as i64 {
            return Err(SqliteError::new(ErrorCode::Full, ErrorCode::Full.as_str()));
        }
        // if the append mark is absent or will be overwritten, write it
        let mark = self.mark.load(Ordering::Relaxed);
        if mark < 0 || self.pg_one + i_write_end > mark {
            self.write_mark(i_write_end)?;
        }
        self.sub().write_at(buf, offset + self.pg_one as u64)
    }

    /// `apndTruncate`: the mark goes out first so a truncate failure does not lose it
    fn truncate(&self, size: u64) -> Result<()> {
        if self.plain {
            return self.sub().truncate(size);
        }
        if self.write_mark(size as i64).is_err() {
            return Err(SqliteError::new(ErrorCode::IoErr, ErrorCode::IoErr.as_str()));
        }
        let mark = self.mark.load(Ordering::Relaxed);
        self.sub().truncate((mark + APND_MARK_SIZE as i64) as u64)
    }

    fn sync(&self, flags: SyncFlags) -> Result<()> {
        self.sub().sync(flags)
    }

    /// `apndFileSize`: 0 while the append mark is not there
    fn file_size(&self) -> Result<u64> {
        if self.plain {
            return self.sub().file_size();
        }
        let mark = self.mark.load(Ordering::Relaxed);
        Ok(if mark >= 0 { (mark - self.pg_one) as u64 } else { 0 })
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        self.sub().lock(level)
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        self.sub().unlock(level)
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        self.sub().check_reserved_lock()
    }

    fn lock_level(&self) -> LockLevel {
        self.sub().lock_level()
    }

    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.sub().lock_state_for_diagnostics()
    }

    fn lock_readonly_wal_exclusive(&self, shm: &WalShm) -> Option<Result<()>> {
        self.sub().lock_readonly_wal_exclusive(shm)
    }

    fn notify_sync(&self, super_journal: Option<&Path>) -> Result<()> {
        self.sub().notify_sync(super_journal)
    }

    fn notify_commit_phase_two(&self) -> Result<()> {
        self.sub().notify_commit_phase_two()
    }

    fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.sub().persist_wal_mode(mode)
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.sub().powersafe_overwrite_mode(mode)
    }

    fn has_moved(&self) -> Result<bool> {
        self.sub().has_moved()
    }

    /// `apndFileControl` SQLITE_FCNTL_VFSNAME: `sqlite3_mprintf("apnd(%lld)/%z", iPgOne, ...)`
    fn vfs_name_stack(&self) -> Option<String> {
        let inner = self.sub().vfs_name_stack()?;
        Some(if self.plain { inner } else { format!("apnd({})/{inner}", self.pg_one) })
    }

    fn temp_filename(&self) -> Option<String> {
        self.sub().temp_filename()
    }

    fn mmap_size(&self, new_limit: i64) -> Result<Option<i64>> {
        self.sub().mmap_size(new_limit)
    }

    fn set_chunk_size(&self, size: u32) -> Result<()> {
        self.sub().set_chunk_size(size)
    }

    fn file_control_int(&self, op: i32, arg: &mut i32) -> Option<Result<()>> {
        self.sub().file_control_int(op, arg)
    }

    #[cfg(feature = "rbu-code")]
    fn file_control_rbu(&self, bridge: &Arc<crate::rbu_vfs::RbuVfsBridge>) -> Result<()> {
        self.sub().file_control_rbu(bridge)
    }

    #[cfg(feature = "rbu-code")]
    fn file_control_rbucnt(&self, bridge: &Arc<crate::rbu_vfs::RbuVfsBridge>) -> Result<()> {
        self.sub().file_control_rbucnt(bridge)
    }

    /// `apndFileControl` SQLITE_FCNTL_SIZE_HINT: the hint is relative to the start of the file
    fn size_hint(&self, size: u64) -> Result<()> {
        self.sub().size_hint(size + self.pg_one as u64)
    }

    fn pragma_file_control(&self, name: &str, value: Option<&str>) -> Result<Option<String>> {
        self.sub().pragma_file_control(name, value)
    }

    fn io_methods_version(&self) -> i32 {
        if self.plain { self.sub().io_methods_version() } else { 3 }
    }

    fn supports_fetch(&self) -> bool {
        self.sub().supports_fetch()
    }

    /// `apndFetch` (appendvfs.c:455): nothing that is not there yet
    fn fetch(&self, offset: u64, amount: usize) -> Result<Option<FetchPage>> {
        if self.plain {
            return self.sub().fetch(offset, amount);
        }
        let mark = self.mark.load(Ordering::Relaxed);
        if mark < 0 || offset as i64 + amount as i64 > mark {
            return Err(SqliteError::new(ErrorCode::IoErr, ErrorCode::IoErr.as_str()));
        }
        self.sub().fetch(offset + self.pg_one as u64, amount)
    }

    fn unfetch_all(&self) -> Result<()> {
        self.sub().unfetch_all()
    }

    fn close(&mut self) -> Result<()> {
        match self.inner.take() {
            Some(mut f) => f.close(),
            None => Ok(()),
        }
    }

    fn open_wal_shm(&self) -> Result<WalShm> {
        self.sub().open_wal_shm()
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        self.sub().open_wal_shm_with_options(options)
    }

    fn supports_wal_shm(&self) -> bool {
        self.sub().supports_wal_shm()
    }

    fn device_characteristics(&self) -> u32 {
        self.sub().device_characteristics()
    }

    fn sector_size(&self) -> u32 {
        self.sub().sector_size()
    }

    fn is_readonly(&self) -> bool {
        self.sub().is_readonly()
    }
}
