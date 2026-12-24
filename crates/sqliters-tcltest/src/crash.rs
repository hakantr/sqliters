//! Port of `sqlite/src/test6.c`: the "crash" VFS, which simulates the effect of an operating
//! system crash or power failure on the files of a database.
//!
//! Like the C file, this is a shim around the "real" VFS. A write or truncate is kept in an
//! ordered, process-wide write-list (`g.pWriteList`) instead of reaching the real file. A
//! read is answered from a cached image of the whole file (`CrashFile.zData`). `xSync`
//! (`cfSync`) flushes a subset of the list to the real files; when it is the N-th sync of the
//! file named by `sqlite3_crashparams`, it is a simulated crash: each buffered write is written
//! as is, dropped, or replaced by garbage sectors, and the process exits with `exit(-1)`.
//!
//! The garbage and the choice of which buffers survive come from `sqlite3_randomness()`, as in
//! C (test6.c:187, 227, 287).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use sqliters_types::{ErrorCode, LockGeometry, Result, SqliteError};
use sqliters_vfs::{
    LockLevel, OpenFlags, ShmOpenOptions, SyncFlags, Vfs, VfsFile, WalShm,
};

const IOCAP_ATOMIC: i32 = 0x01;
const IOCAP_SAFE_APPEND: i32 = 0x200;
const IOCAP_SEQUENTIAL: i32 = 0x400;
/// `SQLITE_DEFAULT_SECTOR_SIZE`.
const DEFAULT_SECTOR_SIZE: i32 = 4096;
/// `sizeof(g.zCrashFile)`.
const CRASH_FILE_MAX: usize = 500;

/// The "real" file of a `CrashFile` (`pRealFile`). The write-list may name a file other than the
/// one being synced, so the handle is shared (the C list holds a `CrashFile *`).
struct RealFile {
    file: Mutex<Option<Box<dyn VfsFile>>>,
}

impl RealFile {
    fn with<T>(&self, f: impl FnOnce(&dyn VfsFile) -> Result<T>) -> Result<T> {
        let guard = self.file.lock().unwrap_or_else(|e| e.into_inner());
        match guard.as_deref() {
            Some(file) => f(file),
            None => Err(SqliteError::new(ErrorCode::Misuse, "crash file is closed")),
        }
    }
}

/// `WriteBuffer`. `buf == None` is a call to `xTruncate()`: `offset` is the new size.
struct WriteBuffer {
    offset: i64,
    buf: Option<Vec<u8>>,
    /// `pFile`: the file id of the `CrashFile`.
    file_id: u64,
    real: Arc<RealFile>,
    /// Identity, for `pWrite==pFinal` once earlier entries have been removed.
    seq: u64,
}

/// `CrashGlobal`.
struct CrashGlobal {
    write_list: Vec<WriteBuffer>,
    next_seq: u64,
    sector_size: i32,
    device_characteristics: i32,
    /// Crash on the iCrash'th call to xSync().
    crash: i32,
    crash_file: String,
}

static G: Mutex<CrashGlobal> = Mutex::new(CrashGlobal {
    write_list: Vec::new(),
    next_seq: 0,
    sector_size: DEFAULT_SECTOR_SIZE,
    device_characteristics: 0,
    crash: 0,
    crash_file: String::new(),
});

fn g() -> MutexGuard<'static, CrashGlobal> {
    G.lock().unwrap_or_else(|e| e.into_inner())
}

/// The registered "crash" VFS (`crashVfs.pAppData != 0`).
static CRASH_VFS: Mutex<Option<Arc<CrashVfs>>> = Mutex::new(None);

/// The "crash" VFS while `sqlite3_crash_enable 1` is in effect.
pub fn current() -> Option<Arc<CrashVfs>> {
    CRASH_VFS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// `sqlite3_crash_enable`'s state change: `Some(registered)` when the VFS was added or removed
/// (the caller updates its VFS list), `None` when nothing changed (test6.c:937-939).
pub fn enable(on: bool, orig: impl FnOnce() -> Arc<dyn Vfs>) -> Option<bool> {
    let mut slot = CRASH_VFS.lock().unwrap_or_else(|e| e.into_inner());
    if on == slot.is_some() {
        return None;
    }
    if on {
        *slot = Some(Arc::new(CrashVfs { orig: Mutex::new(orig()) }));
    } else {
        *slot = None;
    }
    Some(on)
}

/// `sqlite3_crashparams`: `iDc`/`iSectorSize` below zero leave the setting alone.
pub fn set_params(
    device_characteristics: i32,
    sector_size: i32,
    delay: i32,
    crash_file: &str,
) -> std::result::Result<(), String> {
    if crash_file.len() >= CRASH_FILE_MAX {
        return Err(format!("Filename is too long: \"{crash_file}\""));
    }
    let mut g = g();
    if device_characteristics >= 0 {
        g.device_characteristics = device_characteristics;
    }
    if sector_size >= 0 {
        g.sector_size = sector_size;
    }
    g.crash = delay;
    g.crash_file = crash_file.to_owned();
    Ok(())
}

/// `sqlite3_crash_now`: `writeListSync(0, 1)`; does not return.
pub fn crash_now() {
    let _ = write_list_sync(&mut g(), None, true);
}

/// `writeDbFile()`.
fn write_db_file(real: &RealFile, z: &[u8], off: i64) -> Result<()> {
    if !z.is_empty() {
        real.with(|f| f.write_at(z, off as u64))?;
    }
    Ok(())
}

/// `writeListSync()` (test6.c:152): flush the write-list as if xSync() had been called on file
/// handle `file`. If `is_crash`, simulate a crash.
fn write_list_sync(g: &mut CrashGlobal, file: Option<u64>, is_crash: bool) -> Result<()> {
    let dc = g.device_characteristics;

    // If this is not a crash simulation, pFinal is the last element of the write-list that
    // belongs to pFile. If it is, pFinal is an arbitrarily selected element.
    let mut p_final: Option<u64> = None;
    if !is_crash {
        for w in &g.write_list {
            if Some(w.file_id) == file {
                p_final = Some(w.seq);
            }
        }
    } else if dc & (IOCAP_SEQUENTIAL | IOCAP_SAFE_APPEND) != 0 {
        let n_write = g.write_list.len() as i32;
        let mut r = [0u8; 4];
        sqliters_types::prng::randomness(&mut r);
        let i_final = i32::from_ne_bytes(r);
        let i_final = (i_final.unsigned_abs() % n_write as u32) as usize;
        p_final = Some(g.write_list[i_final].seq);
    }

    let mut rc: Result<()> = Ok(());
    let mut i = 0;
    while rc.is_ok() && i < g.write_list.len() {
        let seq = g.write_list[i].seq;
        let real = Arc::clone(&g.write_list[i].real);

        // (eAction==1) write block out normally, (==2) do nothing, (==3) trash sectors.
        let e_action;
        if !is_crash {
            e_action = if g.write_list[i].file_id == file.unwrap_or(u64::MAX)
                || dc & IOCAP_SEQUENTIAL != 0
            {
                1
            } else {
                2
            };
        } else {
            let mut r = [0u8; 1];
            sqliters_types::prng::randomness(&mut r);
            let mut random = r[0];

            // Do not select option 3 if IOCAP_ATOMIC is set or this is an OsTruncate().
            if dc & IOCAP_ATOMIC != 0 || g.write_list[i].buf.is_none() {
                random &= 0x01;
            }
            // IOCAP_SEQUENTIAL and not the final entry: always option 1.
            if dc & IOCAP_SEQUENTIAL != 0 && Some(seq) != p_final {
                random = 0;
            }
            // IOCAP_SAFE_APPEND and this write is an append: always option 1.
            if dc & IOCAP_SAFE_APPEND != 0 && g.write_list[i].buf.is_some() {
                let size = real.with(|f| f.file_size()).unwrap_or(0);
                if size as i64 == g.write_list[i].offset {
                    random = 0;
                }
            }
            e_action = if random & 0x06 == 0x06 {
                3
            } else if random & 0x01 != 0 {
                2
            } else {
                1
            };
        }

        match e_action {
            1 => {
                let w = g.write_list.remove(i);
                rc = match &w.buf {
                    Some(buf) => write_db_file(&w.real, buf, w.offset),
                    None => w.real.with(|f| f.truncate(w.offset as u64)),
                };
            }
            2 => {
                i += 1;
            }
            _ => {
                let (offset, n_buf) = {
                    let w = &g.write_list[i];
                    (w.offset, w.buf.as_ref().map_or(0, Vec::len) as i64)
                };
                let sector = i64::from(g.sector_size);
                let first = offset / sector;
                let last = (offset + n_buf - 1) / sector;
                let mut garbage = vec![0u8; g.sector_size as usize];
                let mut s = first;
                while rc.is_ok() && s <= last {
                    sqliters_types::prng::randomness(&mut garbage);
                    rc = write_db_file(&real, &garbage, s * sector);
                    s += 1;
                }
                i += 1;
            }
        }

        if Some(seq) == p_final {
            break;
        }
    }

    if rc.is_ok() && is_crash {
        // exit(-1)
        std::process::exit(-1);
    }
    rc
}

/// `writeListAppend()`.
fn write_list_append(
    g: &mut CrashGlobal,
    file_id: u64,
    real: &Arc<RealFile>,
    offset: i64,
    buf: Option<&[u8]>,
) {
    let seq = g.next_seq;
    g.next_seq += 1;
    g.write_list.push(WriteBuffer {
        offset,
        buf: buf.map(<[u8]>::to_vec),
        file_id,
        real: Arc::clone(real),
        seq,
    });
}

/// The VFS `sqlite3_crash_enable` registers (`crashVfs`): every call goes to the wrapped VFS,
/// except xOpen.
pub struct CrashVfs {
    /// `pAppData`. In C the pending byte is a global of the library, so the wrapped VFS follows
    /// it; here the lock geometry belongs to the VFS value, and [`rebase`] swaps it.
    orig: Mutex<Arc<dyn Vfs>>,
}

impl CrashVfs {
    fn orig(&self) -> Arc<dyn Vfs> {
        Arc::clone(&self.orig.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// `sqlite3_test_control(SQLITE_TESTCTRL_PENDING_BYTE)` changed the lock geometry: the wrapped
/// VFS is the new default one.
pub fn rebase(orig: Arc<dyn Vfs>) {
    if let Some(vfs) = current() {
        *vfs.orig.lock().unwrap_or_else(|e| e.into_inner()) = orig;
    }
}

impl Vfs for CrashVfs {
    fn name(&self) -> &str {
        "crash"
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.orig().lock_geometry()
    }

    fn max_pathname(&self) -> usize {
        self.orig().max_pathname()
    }

    fn temporary_directory_writable(&self, path: &Path) -> bool {
        self.orig().temporary_directory_writable(path)
    }

    /// `cfOpen` (test6.c:620).
    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        static NEXT_FILE: Mutex<u64> = Mutex::new(1);
        let real = self.orig().open(path, flags)?;
        let mut size = real.file_size()? as i64;
        let mut data = vec![0u8; (4096 + size) as usize];
        // os_unix.c asserts that no xRead() of the locking region or of 128KB or more is made:
        // the file is read in 512 byte pieces.
        let mut off = 0i64;
        while off < size {
            let n = ((size - off).min(512)) as usize;
            let o = off as usize;
            if let Err(e) = real.read_at(&mut data[o..o + n], off as u64) {
                let mut real = real;
                let _ = real.close();
                return Err(e);
            }
            off += 512;
        }
        if size < 0 {
            size = 0;
        }
        let id = {
            let mut n = NEXT_FILE.lock().unwrap_or_else(|e| e.into_inner());
            *n += 1;
            *n
        };
        Ok(Box::new(CrashFile {
            id,
            real: Arc::new(RealFile { file: Mutex::new(Some(real)) }),
            name: path.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            state: Mutex::new(CacheState { data, size }),
            closed: false,
        }))
    }

    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.orig().delete(path, sync_dir)
    }

    fn delete_existing(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.orig().delete_existing(path, sync_dir)
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        self.orig().exists(path)
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        self.orig().full_pathname(path)
    }

    fn randomness(&self, buf: &mut [u8]) {
        self.orig().randomness(buf);
    }

    fn sleep(&self, microseconds: u64) {
        self.orig().sleep(microseconds);
    }

    fn current_time_int64(&self) -> i64 {
        self.orig().current_time_int64()
    }
}

/// `CrashFile.zData` and `.iSize`: the cache of the entire file, which answers `cfRead` and
/// `cfFileSize`. `data` only ever grows (a truncate lowers `size` and leaves the bytes, as C).
struct CacheState {
    data: Vec<u8>,
    size: i64,
}

/// `CrashFile`.
struct CrashFile {
    id: u64,
    real: Arc<RealFile>,
    /// `zName`.
    name: String,
    state: Mutex<CacheState>,
    closed: bool,
}

impl CrashFile {
    fn real<T>(&self, f: impl FnOnce(&dyn VfsFile) -> Result<T>) -> Result<T> {
        self.real.with(f)
    }

    fn close_real(&mut self) -> Result<()> {
        // cfClose: writeListSync(pCrash, 0); sqlite3OsClose(pCrash->pRealFile); return SQLITE_OK
        if self.closed {
            return Ok(());
        }
        self.closed = true;
        let _ = write_list_sync(&mut g(), Some(self.id), false);
        let file = self.real.file.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut file) = file {
            let _ = file.close();
        }
        Ok(())
    }
}

impl Drop for CrashFile {
    fn drop(&mut self) {
        let _ = self.close_real();
    }
}

impl VfsFile for CrashFile {
    /// `cfRead`: from the cache; a short read zero-fills the tail.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let n_copy = (buf.len() as i64).min(st.size - offset as i64);
        let n = n_copy.max(0) as usize;
        if n > 0 {
            // (a size hint raises iSize without growing zData: C would read past the buffer)
            let o = offset as usize;
            let have = st.data.len().saturating_sub(o).min(n);
            buf[..have].copy_from_slice(&st.data[o..o + have]);
            buf[have..n].fill(0);
        }
        buf[n..].fill(0);
        Ok(n)
    }

    /// `cfWrite`.
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let end = buf.len() as i64 + offset as i64;
        if end > st.size {
            st.size = end;
        }
        if (st.size as usize) > st.data.len() {
            let n = st.size as usize;
            st.data.resize(n, 0);
        }
        let o = offset as usize;
        st.data[o..o + buf.len()].copy_from_slice(buf);
        write_list_append(&mut g(), self.id, &self.real, offset as i64, Some(buf));
        Ok(())
    }

    /// `cfTruncate`.
    fn truncate(&self, size: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.size > size as i64 {
            st.size = size as i64;
        }
        write_list_append(&mut g(), self.id, &self.real, size as i64, None);
        Ok(())
    }

    /// `cfSync` (test6.c:487).
    fn sync(&self, _flags: SyncFlags) -> Result<()> {
        let mut g = g();
        let name = self.name.as_bytes();
        let crash_file = g.crash_file.as_bytes();
        let mut n_name = name.len();
        let mut n_crash_file = crash_file.len();
        if n_crash_file > 0 && crash_file[n_crash_file - 1] == b'*' {
            n_crash_file -= 1;
            if n_name > n_crash_file {
                n_name = n_crash_file;
            }
        }
        let mut is_crash = false;
        if n_name == n_crash_file && name[..n_name] == crash_file[..n_name] {
            g.crash = g.crash.wrapping_sub(1);
            if g.crash == 0 {
                is_crash = true;
            }
        }
        write_list_sync(&mut g, Some(self.id), is_crash)
    }

    /// `cfFileSize`.
    fn file_size(&self) -> Result<u64> {
        Ok(self.state.lock().unwrap_or_else(|e| e.into_inner()).size as u64)
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        self.real(|f| f.lock(level))
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        self.real(|f| f.unlock(level))
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        self.real(|f| f.check_reserved_lock())
    }

    fn lock_level(&self) -> LockLevel {
        self.real(|f| Ok(f.lock_level())).unwrap_or(LockLevel::NoLock)
    }

    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.real(|f| f.lock_state_for_diagnostics())
    }

    /// `cfClose`.
    fn close(&mut self) -> Result<()> {
        self.close_real()
    }

    /// `cfFileControl` SQLITE_FCNTL_SIZE_HINT (test6.c:553).
    fn size_hint(&self, size: u64) -> Result<()> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if size as i64 > st.size {
            write_list_append(&mut g(), self.id, &self.real, size as i64, None);
            st.size = size as i64;
        }
        Ok(())
    }

    /// `cfSectorSize`.
    fn sector_size(&self) -> u32 {
        g().sector_size as u32
    }

    /// `cfDeviceCharacteristics`.
    fn device_characteristics(&self) -> u32 {
        g().device_characteristics as u32
    }

    // The shared-memory methods pass through to the real file (cfShmMap and friends).
    fn open_wal_shm(&self) -> Result<WalShm> {
        self.real(|f| f.open_wal_shm())
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        self.real(|f| f.open_wal_shm_with_options(options))
    }

    fn supports_wal_shm(&self) -> bool {
        self.real(|f| Ok(f.supports_wal_shm())).unwrap_or(false)
    }

    fn lock_readonly_wal_exclusive(&self, shm: &WalShm) -> Option<Result<()>> {
        self.real(|f| Ok(f.lock_readonly_wal_exclusive(shm))).ok().flatten()
    }

    /// `CrashFileVtab.iVersion`.
    fn io_methods_version(&self) -> i32 {
        2
    }

    // Every other file control goes to the real file (cfFileControl's last line).
    fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.real(|f| Ok(f.persist_wal_mode(mode))).ok().flatten()
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.real(|f| Ok(f.powersafe_overwrite_mode(mode))).ok().flatten()
    }

    fn notify_sync(&self, super_journal: Option<&Path>) -> Result<()> {
        self.real(|f| f.notify_sync(super_journal))
    }

    fn notify_commit_phase_two(&self) -> Result<()> {
        self.real(|f| f.notify_commit_phase_two())
    }

    fn has_moved(&self) -> Result<bool> {
        self.real(|f| f.has_moved())
    }

    fn vfs_name_stack(&self) -> Option<String> {
        self.real(|f| Ok(f.vfs_name_stack())).ok().flatten()
    }

    fn temp_filename(&self) -> Option<String> {
        self.real(|f| Ok(f.temp_filename())).ok().flatten()
    }

    fn mmap_size(&self, new_limit: i64) -> Result<Option<i64>> {
        self.real(|f| f.mmap_size(new_limit))
    }

    fn set_chunk_size(&self, size: u32) -> Result<()> {
        self.real(|f| f.set_chunk_size(size))
    }

    fn file_control_int(&self, op: i32, arg: &mut i32) -> Option<Result<()>> {
        self.real(|f| Ok(f.file_control_int(op, arg))).ok().flatten()
    }

    #[cfg(feature = "rbu")]
    fn file_control_rbu(&self, bridge: &Arc<sqliters_vfs::rbu_vfs::RbuVfsBridge>) -> Result<()> {
        self.real(|f| f.file_control_rbu(bridge))
    }

    #[cfg(feature = "rbu")]
    fn file_control_rbucnt(&self, bridge: &Arc<sqliters_vfs::rbu_vfs::RbuVfsBridge>) -> Result<()> {
        self.real(|f| f.file_control_rbucnt(bridge))
    }

    fn pragma_file_control(&self, name: &str, value: Option<&str>) -> Result<Option<String>> {
        self.real(|f| f.pragma_file_control(name, value))
    }

    fn is_readonly(&self) -> bool {
        self.real(|f| Ok(f.is_readonly())).unwrap_or(false)
    }
}

// ---------------------------------------------------------------------------------------------
// The "writecrash" VFS of test_devsym.c (writecrashOpen / writecrashWrite, test_devsym.c:349-420):
// every call goes to the real file, except that the N-th xWrite after `sqlite3_crash_on_write N`
// calls abort(). Nothing is buffered: the real file keeps every earlier write.

/// `g.nWriteCrash`.
static WRITE_CRASH: Mutex<i32> = Mutex::new(0);

static WRITECRASH_VFS: Mutex<Option<Arc<WriteCrashVfs>>> = Mutex::new(None);

/// The "writecrash" VFS, once `sqlite3_crash_on_write` registered it.
pub fn writecrash_current() -> Option<Arc<WriteCrashVfs>> {
    WRITECRASH_VFS.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// `devsym_crash_on_write(nWrite)`: registers the VFS on first use (the caller adds the name to
/// its VFS list when this returns true) and sets the countdown.
pub fn crash_on_write(n_write: i32, orig: impl FnOnce() -> Arc<dyn Vfs>) -> bool {
    let mut slot = WRITECRASH_VFS.lock().unwrap_or_else(|e| e.into_inner());
    let registered = slot.is_none();
    if registered {
        *slot = Some(Arc::new(WriteCrashVfs { orig: Mutex::new(orig()) }));
    }
    *WRITE_CRASH.lock().unwrap_or_else(|e| e.into_inner()) = n_write;
    registered
}

/// `devsym_unregister()`: the "writecrash" VFS goes away.
pub fn writecrash_unregister() {
    *WRITECRASH_VFS.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

/// The lock geometry changed: see [`rebase`].
pub fn writecrash_rebase(orig: Arc<dyn Vfs>) {
    if let Some(vfs) = writecrash_current() {
        *vfs.orig.lock().unwrap_or_else(|e| e.into_inner()) = orig;
    }
}

pub struct WriteCrashVfs {
    orig: Mutex<Arc<dyn Vfs>>,
}

impl WriteCrashVfs {
    fn orig(&self) -> Arc<dyn Vfs> {
        Arc::clone(&self.orig.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

impl Vfs for WriteCrashVfs {
    fn name(&self) -> &str {
        "writecrash"
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.orig().lock_geometry()
    }

    fn max_pathname(&self) -> usize {
        self.orig().max_pathname()
    }

    fn temporary_directory_writable(&self, path: &Path) -> bool {
        self.orig().temporary_directory_writable(path)
    }

    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        Ok(Box::new(WriteCrashFile { real: self.orig().open(path, flags)? }))
    }

    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.orig().delete(path, sync_dir)
    }

    fn delete_existing(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.orig().delete_existing(path, sync_dir)
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        self.orig().exists(path)
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        self.orig().full_pathname(path)
    }

    fn randomness(&self, buf: &mut [u8]) {
        self.orig().randomness(buf);
    }

    fn sleep(&self, microseconds: u64) {
        self.orig().sleep(microseconds);
    }

    fn current_time_int64(&self) -> i64 {
        self.orig().current_time_int64()
    }
}

struct WriteCrashFile {
    real: Box<dyn VfsFile>,
}

impl VfsFile for WriteCrashFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        self.real.read_at(buf, offset)
    }

    /// `writecrashWrite`.
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        {
            let mut n = WRITE_CRASH.lock().unwrap_or_else(|e| e.into_inner());
            if *n > 0 {
                *n -= 1;
                if *n == 0 {
                    std::process::abort();
                }
            }
        }
        self.real.write_at(buf, offset)
    }

    fn truncate(&self, size: u64) -> Result<()> {
        self.real.truncate(size)
    }

    fn sync(&self, flags: SyncFlags) -> Result<()> {
        self.real.sync(flags)
    }

    fn file_size(&self) -> Result<u64> {
        self.real.file_size()
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        self.real.lock(level)
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        self.real.unlock(level)
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        self.real.check_reserved_lock()
    }

    fn lock_level(&self) -> LockLevel {
        self.real.lock_level()
    }

    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.real.lock_state_for_diagnostics()
    }

    fn close(&mut self) -> Result<()> {
        self.real.close()
    }

    fn open_wal_shm(&self) -> Result<WalShm> {
        self.real.open_wal_shm()
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        self.real.open_wal_shm_with_options(options)
    }

    fn supports_wal_shm(&self) -> bool {
        self.real.supports_wal_shm()
    }

    fn lock_readonly_wal_exclusive(&self, shm: &WalShm) -> Option<Result<()>> {
        self.real.lock_readonly_wal_exclusive(shm)
    }

    /// `writecrash_io_methods.iVersion`.
    fn io_methods_version(&self) -> i32 {
        2
    }

    fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.real.persist_wal_mode(mode)
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.real.powersafe_overwrite_mode(mode)
    }

    fn notify_sync(&self, super_journal: Option<&Path>) -> Result<()> {
        self.real.notify_sync(super_journal)
    }

    fn notify_commit_phase_two(&self) -> Result<()> {
        self.real.notify_commit_phase_two()
    }

    fn has_moved(&self) -> Result<bool> {
        self.real.has_moved()
    }

    fn vfs_name_stack(&self) -> Option<String> {
        self.real.vfs_name_stack()
    }

    fn temp_filename(&self) -> Option<String> {
        self.real.temp_filename()
    }

    fn mmap_size(&self, new_limit: i64) -> Result<Option<i64>> {
        self.real.mmap_size(new_limit)
    }

    fn set_chunk_size(&self, size: u32) -> Result<()> {
        self.real.set_chunk_size(size)
    }

    fn size_hint(&self, size: u64) -> Result<()> {
        self.real.size_hint(size)
    }

    fn file_control_int(&self, op: i32, arg: &mut i32) -> Option<Result<()>> {
        self.real.file_control_int(op, arg)
    }

    #[cfg(feature = "rbu")]
    fn file_control_rbu(&self, bridge: &Arc<sqliters_vfs::rbu_vfs::RbuVfsBridge>) -> Result<()> {
        self.real.file_control_rbu(bridge)
    }

    #[cfg(feature = "rbu")]
    fn file_control_rbucnt(&self, bridge: &Arc<sqliters_vfs::rbu_vfs::RbuVfsBridge>) -> Result<()> {
        self.real.file_control_rbucnt(bridge)
    }

    fn pragma_file_control(&self, name: &str, value: Option<&str>) -> Result<Option<String>> {
        self.real.pragma_file_control(name, value)
    }

    fn device_characteristics(&self) -> u32 {
        self.real.device_characteristics()
    }

    fn sector_size(&self) -> u32 {
        self.real.sector_size()
    }

    fn is_readonly(&self) -> bool {
        self.real.is_readonly()
    }
}
