//! Port of `sqlite/src/test_multiplex.c`: a VFS shim that breaks a database (and its journal
//! and WAL files) into chunk files of at most `szChunk` bytes. Chunk 0 has the original name,
//! chunk N the name with the three-digit zero-padded number appended (`test.db001`).
//!
//! The shim is built on the `Vfs` / `VfsFile` traits: `MultiplexVfs` is `gMultiplex.sThisVfs`,
//! `MultiplexFile` is a `multiplexConn` and `Group` is a `multiplexGroup`. SQLITE_ENABLE_8_3_NAMES
//! is not compiled in (the test files skip themselves with it), so chunk names are always
//! the base name plus the number.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use sqliters_types::{ErrorCode, LockGeometry, Result, SqliteError, extended};
use sqliters_vfs::{LockLevel, OpenFlags, ShmOpenOptions, SyncFlags, Vfs, VfsFile, WalShm};

/// test_multiplex.h: the file controls this shim answers.
pub const MULTIPLEX_CTRL_ENABLE: i32 = 214014;
pub const MULTIPLEX_CTRL_SET_CHUNK_SIZE: i32 = 214015;
pub const MULTIPLEX_CTRL_SET_MAX_CHUNKS: i32 = 214016;

/// `MAX_PAGE_SIZE` (sqliteInt.h): chunk sizes are multiples of it.
const MAX_PAGE_SIZE: u32 = 0x10000;
/// `DEFAULT_SECTOR_SIZE`.
const DEFAULT_SECTOR_SIZE: u32 = 0x1000;
/// `MX_CHUNK_NUMBER`: the highest chunk number that gets a suffix.
const MX_CHUNK_NUMBER: usize = 299;
/// `SQLITE_MULTIPLEX_CHUNK_SIZE`.
const DEFAULT_CHUNK_SIZE: u32 = 2_147_418_112;

fn err(code: i32) -> SqliteError {
    SqliteError::with_extended(code, ErrorCode::from_raw_primary(code).as_str())
}

/// `multiplexFilename`: the name of chunk `i_chunk` of the group whose chunk 0 is `base`.
fn multiplex_filename(base: &str, i_chunk: usize) -> String {
    if i_chunk != 0 && i_chunk <= MX_CHUNK_NUMBER {
        format!("{base}{i_chunk:03}")
    } else {
        base.to_owned()
    }
}

/// One chunk (`struct multiplexReal`).
#[derive(Default)]
struct Real {
    file: Option<Box<dyn VfsFile>>,
    name: Option<String>,
}

/// `multiplexGroup`: the files that make up one database file.
struct Group {
    real: Vec<Real>,
    name: Option<String>,
    flags: OpenFlags,
    sz_chunk: u32,
    enabled: bool,
    truncate: bool,
}

/// The state `gMultiplex` shares with its files.
pub struct MultiplexShared {
    orig: Arc<dyn Vfs>,
    initialized: AtomicBool,
    /// The group of the main database file opened last (the harness hands it to the
    /// connection's `multiplex_control()` SQL function).
    last_main: Mutex<Option<Arc<MultiplexGroup>>>,
}

/// A group of chunk files shared by its file handle and by `multiplex_control()`.
pub struct MultiplexGroup {
    shared: Arc<MultiplexShared>,
    group: Mutex<Group>,
}

/// The multiplex VFS (`sqlite3_multiplex_initialize`).
pub struct MultiplexVfs {
    shared: Arc<MultiplexShared>,
}

/// `gMultiplex`: the one multiplex VFS of the process.
static G_MULTIPLEX: Mutex<Option<Arc<MultiplexVfs>>> = Mutex::new(None);

/// The VFS `sqlite3_multiplex_initialize()` registered, while it is initialized.
pub fn current() -> Option<Arc<MultiplexVfs>> {
    G_MULTIPLEX.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// `sqlite3_multiplex_initialize()` once the original VFS has been found: SQLITE_MISUSE when
/// it is initialized already; the shim becomes `gMultiplex`, and `multiplex_control()` becomes
/// available on every connection opened later (`sqlite3_auto_extension(multiplexFuncInit)`).
pub fn initialize(orig: Arc<dyn Vfs>) -> Result<Arc<MultiplexVfs>> {
    let mut g = G_MULTIPLEX.lock().unwrap_or_else(|e| e.into_inner());
    if g.is_some() {
        return Err(err(ErrorCode::Misuse as i32));
    }
    let vfs = Arc::new(MultiplexVfs::new(orig));
    *g = Some(Arc::clone(&vfs));
    drop(g);
    sqliters_core::auto_extension(&func_init_extension());
    Ok(vfs)
}

/// `sqlite3_multiplex_shutdown()`: SQLITE_MISUSE when it is not initialized.
pub fn shutdown() -> Result<()> {
    let mut g = G_MULTIPLEX.lock().unwrap_or_else(|e| e.into_inner());
    match g.take() {
        None => Err(err(ErrorCode::Misuse as i32)),
        Some(vfs) => {
            vfs.shared.initialized.store(false, Ordering::SeqCst);
            Ok(())
        }
    }
}

/// `multiplexFuncInit`: registers `multiplex_control(OP, VALUE)` (`multiplexControlFunc`),
/// which sends the file control to the main database file of the connection.
fn func_init_extension() -> sqliters_core::AutoExtension {
    static EXT: std::sync::OnceLock<sqliters_core::AutoExtension> = std::sync::OnceLock::new();
    Arc::clone(EXT.get_or_init(|| {
        Arc::new(|db: &sqliters_core::Connection| {
            db.create_scalar_function("multiplex_control", 2, sqliters_types::FunctionFlags::NONE, |args| {
                let mut val = args[1].value.to_integer_lossy() as i32;
                let op = match args[0].value.to_integer_lossy() as i32 {
                    1 => MULTIPLEX_CTRL_ENABLE,
                    2 => MULTIPLEX_CTRL_SET_CHUNK_SIZE,
                    3 => MULTIPLEX_CTRL_SET_MAX_CHUNKS,
                    _ => return Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str())),
                };
                // (sqlite3_file_control(db, 0, op, &iVal): the connection's main file - the
                // last main database file the multiplexor opened, which is the connection's
                // when one connection is open)
                let rc = match current().and_then(|v| v.last_main_group()) {
                    Some(group) => group.control(op, &mut val).unwrap_or_else(|| Err(err(ErrorCode::NotFound as i32))),
                    None => Err(err(ErrorCode::NotFound as i32)),
                };
                rc?;
                Ok(sqliters_core::RuntimeValue::null())
            })
            .map_err(|e| (e.extended_code, Some(e.message)))
        })
    }))
}

impl MultiplexVfs {
    /// The shim over the original VFS.
    fn new(orig: Arc<dyn Vfs>) -> Self {
        Self {
            shared: Arc::new(MultiplexShared {
                orig,
                initialized: AtomicBool::new(true),
                last_main: Mutex::new(None),
            }),
        }
    }

    /// The group of the main database file opened last.
    pub fn last_main_group(&self) -> Option<Arc<MultiplexGroup>> {
        self.shared.last_main.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Group {
    /// `multiplexSubFilename`: makes sure chunk `i_chunk` has a slot and a name.
    fn sub_filename(&mut self, i_chunk: usize) {
        if i_chunk >= self.real.len() {
            self.real.resize_with(i_chunk + 1, Real::default);
        }
        if let Some(base) = &self.name
            && self.real[i_chunk].name.is_none()
        {
            self.real[i_chunk].name = Some(multiplex_filename(base, i_chunk));
        }
    }

    /// `multiplexSubOpen`: the chunk's file index (its slot is open), `None` when it is not
    /// there (and is not to be created). `rc` is the in/out result code of C.
    fn sub_open(&mut self, orig: &Arc<dyn Vfs>, i_chunk: usize, rc: &mut Result<()>, create: bool) -> Option<usize> {
        if rc.is_err() {
            // (C overwrites *rc here: "*rc = multiplexSubFilename()", which cannot fail but
            // for memory)
        }
        *rc = Ok(());
        self.sub_filename(i_chunk);
        if self.real[i_chunk].file.is_some() {
            return Some(i_chunk);
        }
        let mut flags = self.flags;
        if create {
            flags = OpenFlags(flags.0 | OpenFlags::CREATE.0);
        } else if i_chunk == 0 {
            // (fall through)
        } else if self.real[i_chunk].name.is_none() {
            return None;
        } else {
            let z = self.real[i_chunk].name.clone().unwrap_or_default();
            match orig.exists(Path::new(&z)) {
                Ok(true) => {}
                Ok(false) => return None,
                Err(e) => {
                    *rc = Err(e);
                    return None;
                }
            }
            flags = OpenFlags(flags.0 & !OpenFlags::CREATE.0);
        }
        let z = self.real[i_chunk].name.clone();
        match orig.open(z.as_deref().map(Path::new), flags) {
            Ok(file) => {
                self.real[i_chunk].file = Some(file);
                Some(i_chunk)
            }
            Err(e) => {
                *rc = Err(e);
                None
            }
        }
    }

    /// `multiplexSubSize`: the size of a chunk, 0 when it does not exist.
    fn sub_size(&mut self, orig: &Arc<dyn Vfs>, i_chunk: usize, rc: &mut Result<()>) -> u64 {
        if rc.is_err() {
            return 0;
        }
        let Some(i) = self.sub_open(orig, i_chunk, rc, false) else { return 0 };
        match self.real[i].file.as_ref().map(|f| f.file_size()) {
            Some(Ok(sz)) => sz,
            Some(Err(e)) => {
                *rc = Err(e);
                0
            }
            None => 0,
        }
    }

    /// `multiplexSubClose`: closes a chunk; with `orig` the chunk's file is deleted too.
    fn sub_close(&mut self, i_chunk: usize, orig: Option<&Arc<dyn Vfs>>) {
        let real = &mut self.real[i_chunk];
        if let Some(mut file) = real.file.take() {
            let _ = file.close();
            if let (Some(vfs), Some(z)) = (orig, &real.name) {
                let _ = vfs.delete(Path::new(z), false);
            }
        }
        *real = Real::default();
    }

    /// `multiplexFreeComponents`.
    fn free_components(&mut self) {
        for i in 0..self.real.len() {
            self.sub_close(i, None);
        }
        self.real.clear();
    }

    /// `multiplexFileSize`.
    fn file_size(&mut self, orig: &Arc<dyn Vfs>) -> Result<u64> {
        let mut rc: Result<()> = Ok(());
        if !self.enabled {
            return match self.sub_open(orig, 0, &mut rc, false) {
                None => Err(err(extended::SQLITE_IOERR_FSTAT)),
                Some(i) => self.real[i].file.as_ref().map_or(Err(err(extended::SQLITE_IOERR_FSTAT)), |f| f.file_size()),
            };
        }
        let mut size = 0u64;
        let mut i = 0usize;
        while rc.is_ok() {
            let sz = self.sub_size(orig, i, &mut rc);
            if sz == 0 {
                break;
            }
            size = i as u64 * u64::from(self.sz_chunk) + sz;
            i += 1;
        }
        rc.map(|()| size)
    }
}

fn lock_group(group: &Mutex<Group>) -> MutexGuard<'_, Group> {
    group.lock().unwrap_or_else(|e| e.into_inner())
}

impl MultiplexGroup {
    /// `multiplexFileControl` for the `MULTIPLEX_CTRL_*` operations and the ones the shim
    /// ignores; `None` for any other, which goes on to the chunk-0 file.
    pub fn control(&self, op: i32, arg: &mut i32) -> Option<Result<()>> {
        if !self.shared.initialized.load(Ordering::SeqCst) {
            return Some(Err(err(ErrorCode::Misuse as i32)));
        }
        let mut g = lock_group(&self.group);
        match op {
            MULTIPLEX_CTRL_ENABLE => {
                g.enabled = (*arg & 0xff) != 0;
                Some(Ok(()))
            }
            MULTIPLEX_CTRL_SET_CHUNK_SIZE => {
                let sz = *arg as u32;
                if sz < 1 {
                    return Some(Err(err(ErrorCode::Misuse as i32)));
                }
                // (round up to the nearest multiple of MAX_PAGE_SIZE)
                g.sz_chunk = sz.wrapping_add(MAX_PAGE_SIZE - 1) & !(MAX_PAGE_SIZE - 1);
                Some(Ok(()))
            }
            MULTIPLEX_CTRL_SET_MAX_CHUNKS => Some(Ok(())),
            _ => None,
        }
    }
}

impl Vfs for MultiplexVfs {
    fn name(&self) -> &str {
        "multiplex"
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.shared.orig.lock_geometry()
    }

    fn max_pathname(&self) -> usize {
        self.shared.orig.max_pathname()
    }

    fn temporary_directory_writable(&self, path: &Path) -> bool {
        self.shared.orig.temporary_directory_writable(path)
    }

    /// `multiplexOpen`.
    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        let orig = &self.shared.orig;
        let name = path.map(|p| p.to_string_lossy().into_owned());
        // (zUri is the file name only for a URI open; the library hands the URI parameters of the
        // main database file to the VFS)
        let params = if flags.contains(OpenFlags::MAIN_DB) { sqliters_vfs::open_uri_params() } else { Vec::new() };
        let sz_chunk = params
            .iter()
            .find(|(k, _)| k == "chunksize")
            .and_then(|(_, v)| v.trim().parse::<i64>().ok())
            .unwrap_or(i64::from(DEFAULT_CHUNK_SIZE));
        let mut group = Group {
            real: Vec::new(),
            name,
            flags: OpenFlags(flags.0 & !OpenFlags::URI.0),
            // (pGroup->szChunk = (int)sqlite3_uri_int64(...); then rounded up to 64KiB)
            sz_chunk: ((sz_chunk as i32 as u32).wrapping_add(0xffff)) & !0xffff,
            enabled: true,
            truncate: sqliters_vfs::uri_boolean(&params, "truncate", !flags.contains(OpenFlags::MAIN_DB)),
        };
        // Make sure that the chunksize is such that the pending byte does not fall at the end
        // of a chunk: a region of up to 64K following it is never written.
        let pending_byte = self.shared.orig.lock_geometry().pending_byte_offset();
        if group.enabled && group.sz_chunk > 0 {
            while (pending_byte % u64::from(group.sz_chunk)) >= u64::from(group.sz_chunk).saturating_sub(65536) {
                group.sz_chunk = group.sz_chunk.wrapping_add(65536);
                if group.sz_chunk == 0 {
                    break;
                }
            }
        }
        group.sub_filename(1);
        let mut rc: Result<()> = Ok(());
        let sub = group.sub_open(orig, 0, &mut rc, false);
        let mut result = rc.clone_err();
        if result.is_ok() && sub.is_none() {
            result = Err(err(ErrorCode::CantOpen as i32));
        }
        if result.is_ok() {
            let sz64 = group.real[0].file.as_ref().map_or(Ok(0), |f| f.file_size());
            match sz64 {
                Err(e) => result = Err(e),
                Ok(sz64) => {
                    if group.name.is_some() {
                        if flags.contains(OpenFlags::SUPER_JOURNAL) {
                            group.enabled = false;
                        } else if sz64 == 0 {
                            if flags.contains(OpenFlags::MAIN_JOURNAL) {
                                // If opening a main journal file and the first chunk is zero
                                // bytes in size, delete any subsequent chunks from the
                                // file-system.
                                let mut i_chunk = 1usize;
                                loop {
                                    let z = group.real[i_chunk].name.clone().unwrap_or_default();
                                    let mut exists = false;
                                    match orig.exists(Path::new(&z)) {
                                        Ok(e) => exists = e,
                                        Err(e) => {
                                            result = Err(e);
                                        }
                                    }
                                    if result.is_ok() && exists {
                                        match orig.delete(Path::new(&z), false) {
                                            Ok(()) => {
                                                i_chunk += 1;
                                                group.sub_filename(i_chunk);
                                            }
                                            Err(e) => result = Err(e),
                                        }
                                    }
                                    if !(result.is_ok() && exists) {
                                        break;
                                    }
                                }
                            }
                        } else {
                            // If the first overflow file exists and if the size of the main
                            // file is different from the chunk size, that means the chunk size
                            // is set incorrectly.  So fix it.
                            //
                            // Or, if the first overflow file does not exist and the main file
                            // is larger than the chunk size, that means the chunk size is too
                            // small.  But we have no way of determining the intended chunk
                            // size, so just disable the multiplexor all together.
                            let z1 = group.real[1].name.clone().unwrap_or_default();
                            let mut rc2: Result<()> = orig.exists(Path::new(&z1)).map(|_| ());
                            let exists = group.sub_size(orig, 1, &mut rc2) > 0;
                            if rc2.is_ok() && exists && sz64 == (sz64 & 0xffff_0000) && sz64 > 0
                                && sz64 != u64::from(group.sz_chunk)
                            {
                                group.sz_chunk = sz64 as u32;
                            } else if rc2.is_ok() && !exists && sz64 > u64::from(group.sz_chunk) {
                                group.enabled = false;
                            }
                            result = rc2;
                        }
                    }
                }
            }
        }
        if let Err(e) = result {
            group.free_components();
            return Err(e);
        }
        let io_version = group.real[0].file.as_ref().map_or(1, |f| f.io_methods_version());
        let is_main = flags.contains(OpenFlags::MAIN_DB);
        let shared = Arc::new(MultiplexGroup { shared: Arc::clone(&self.shared), group: Mutex::new(group) });
        if is_main {
            *self.shared.last_main.lock().unwrap_or_else(|e| e.into_inner()) = Some(Arc::clone(&shared));
        }
        Ok(Box::new(MultiplexFile { group: shared, io_version: if io_version == 1 { 1 } else { 2 } }))
    }

    /// `multiplexDelete`.
    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
        let orig = &self.shared.orig;
        orig.delete(path, sync_dir)?;
        // If the main chunk was deleted successfully, also delete any subsequent chunks -
        // starting with the last (highest numbered).
        let base = path.to_string_lossy().into_owned();
        for _ in 0..2 {
            // (the journal's chunk names, then the WAL's: the same without 8.3 names)
            let mut i_chunk = 0usize;
            loop {
                i_chunk += 1;
                if !orig.exists(Path::new(&multiplex_filename(&base, i_chunk)))? {
                    break;
                }
            }
            while i_chunk > 1 {
                i_chunk -= 1;
                orig.delete(Path::new(&multiplex_filename(&base, i_chunk)), sync_dir)?;
            }
        }
        Ok(())
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        self.shared.orig.exists(path)
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        self.shared.orig.full_pathname(path)
    }

    fn randomness(&self, buf: &mut [u8]) {
        self.shared.orig.randomness(buf);
    }

    fn sleep(&self, microseconds: u64) {
        self.shared.orig.sleep(microseconds);
    }

    fn current_time_int64(&self) -> i64 {
        self.shared.orig.current_time_int64()
    }
}

trait CloneErr {
    fn clone_err(&self) -> Result<()>;
}

impl CloneErr for Result<()> {
    fn clone_err(&self) -> Result<()> {
        match self {
            Ok(()) => Ok(()),
            Err(e) => Err(e.clone()),
        }
    }
}

/// `multiplexConn`.
struct MultiplexFile {
    group: Arc<MultiplexGroup>,
    io_version: i32,
}

impl MultiplexFile {
    fn orig(&self) -> &Arc<dyn Vfs> {
        &self.group.shared.orig
    }

    /// Runs `f` on the chunk-0 file (`multiplexSubOpen(pGroup, 0, ...)`); `None` when it
    /// cannot be opened.
    fn with_sub0<T>(&self, f: impl FnOnce(&dyn VfsFile) -> T) -> Option<T> {
        let mut g = lock_group(&self.group.group);
        let mut rc: Result<()> = Ok(());
        let i = g.sub_open(self.orig(), 0, &mut rc, false)?;
        g.real[i].file.as_deref().map(f)
    }
}

impl VfsFile for MultiplexFile {
    /// `multiplexRead`.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let mut g = lock_group(&self.group.group);
        let orig = self.orig().clone();
        let mut rc: Result<()> = Ok(());
        if !g.enabled {
            let Some(i) = g.sub_open(&orig, 0, &mut rc, false) else {
                return Err(err(extended::SQLITE_IOERR_READ));
            };
            return g.real[i].file.as_ref().map_or(Err(err(extended::SQLITE_IOERR_READ)), |f| f.read_at(buf, offset));
        }
        let mut done = 0usize;
        let mut ofst = offset;
        while done < buf.len() {
            let sz = u64::from(g.sz_chunk);
            let i = (ofst / sz) as usize;
            let Some(sub) = g.sub_open(&orig, i, &mut rc, true) else {
                return Err(err(extended::SQLITE_IOERR_READ));
            };
            let in_chunk = ofst % sz;
            let n = (buf.len() - done).min((sz - in_chunk) as usize);
            let got = g.real[sub].file.as_ref().map_or(Err(err(extended::SQLITE_IOERR_READ)), |f| {
                f.read_at(&mut buf[done..done + n], in_chunk)
            })?;
            if got < n {
                // (a short read of a chunk is SQLITE_IOERR_SHORT_READ: the rest is zeroes)
                buf[done + got..].fill(0);
                return Ok(done + got);
            }
            done += n;
            ofst += n as u64;
        }
        Ok(done)
    }

    /// `multiplexWrite`.
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        let mut g = lock_group(&self.group.group);
        let orig = self.orig().clone();
        let mut rc: Result<()> = Ok(());
        if !g.enabled {
            let Some(i) = g.sub_open(&orig, 0, &mut rc, false) else {
                return Err(err(extended::SQLITE_IOERR_WRITE));
            };
            return g.real[i].file.as_ref().map_or(Err(err(extended::SQLITE_IOERR_WRITE)), |f| f.write_at(buf, offset));
        }
        let mut done = 0usize;
        let mut ofst = offset;
        while done < buf.len() {
            let sz = u64::from(g.sz_chunk);
            let i = (ofst / sz) as usize;
            let Some(sub) = g.sub_open(&orig, i, &mut rc, true) else {
                // (C loops while rc==SQLITE_OK: without a chunk and without an error code it
                // would not end; an error code is the result)
                return rc.and(Err(err(extended::SQLITE_IOERR_WRITE)));
            };
            let in_chunk = ofst % sz;
            let n = (buf.len() - done).min((sz - in_chunk) as usize);
            if let Some(f) = g.real[sub].file.as_ref() {
                f.write_at(&buf[done..done + n], in_chunk)?;
            }
            done += n;
            ofst += n as u64;
        }
        Ok(())
    }

    /// `multiplexTruncate`: chunks above the truncate mark are deleted.
    fn truncate(&self, size: u64) -> Result<()> {
        let mut g = lock_group(&self.group.group);
        let orig = self.orig().clone();
        let mut rc: Result<()> = Ok(());
        if !g.enabled {
            let Some(i) = g.sub_open(&orig, 0, &mut rc, false) else {
                return Err(err(extended::SQLITE_IOERR_TRUNCATE));
            };
            return g.real[i].file.as_ref().map_or(Err(err(extended::SQLITE_IOERR_TRUNCATE)), |f| f.truncate(size));
        }
        let sz = u64::from(g.sz_chunk);
        let base = (size / sz) as usize;
        // delete the chunks above the truncate limit
        let mut i = g.real.len();
        while i > base + 1 && rc.is_ok() {
            i -= 1;
            if g.truncate {
                g.sub_close(i, Some(&orig));
            } else if let Some(sub) = g.sub_open(&orig, i, &mut rc, false)
                && let Some(f) = g.real[sub].file.as_ref()
            {
                rc = f.truncate(0);
            }
        }
        if rc.is_ok() {
            if let Some(sub) = g.sub_open(&orig, base, &mut rc, false)
                && let Some(f) = g.real[sub].file.as_ref()
            {
                rc = f.truncate(size % sz);
            }
        }
        rc.map_err(|_| err(extended::SQLITE_IOERR_TRUNCATE))
    }

    /// `multiplexSync`: every open chunk.
    fn sync(&self, flags: SyncFlags) -> Result<()> {
        let g = lock_group(&self.group.group);
        let mut rc = Ok(());
        for real in &g.real {
            if let Some(f) = &real.file
                && let Err(e) = f.sync(flags)
            {
                rc = Err(e);
            }
        }
        rc
    }

    /// `multiplexFileSize`.
    fn file_size(&self) -> Result<u64> {
        let orig = self.orig().clone();
        lock_group(&self.group.group).file_size(&orig)
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        self.with_sub0(|f| f.lock(level)).unwrap_or_else(|| Err(err(ErrorCode::Busy as i32)))
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        self.with_sub0(|f| f.unlock(level)).unwrap_or_else(|| Err(err(extended::SQLITE_IOERR_UNLOCK)))
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        self.with_sub0(|f| f.check_reserved_lock())
            .unwrap_or_else(|| Err(err(extended::SQLITE_IOERR_CHECKRESERVEDLOCK)))
    }

    fn lock_level(&self) -> LockLevel {
        self.with_sub0(|f| f.lock_level()).unwrap_or(LockLevel::NoLock)
    }

    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.with_sub0(|f| f.lock_state_for_diagnostics()).unwrap_or(Ok(None))
    }

    /// `multiplexClose`: every chunk is closed (a chunk opened with DELETEONCLOSE goes away).
    fn close(&mut self) -> Result<()> {
        lock_group(&self.group.group).free_components();
        Ok(())
    }

    fn open_wal_shm(&self) -> Result<WalShm> {
        self.open_wal_shm_with_options(ShmOpenOptions::default())
    }

    /// `multiplexShmMap` and the other shared-memory methods go to chunk 0.
    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        self.with_sub0(|f| f.open_wal_shm_with_options(options))
            .unwrap_or_else(|| Err(err(ErrorCode::IoErr as i32)))
    }

    fn supports_wal_shm(&self) -> bool {
        self.io_version >= 2 && self.with_sub0(|f| f.supports_wal_shm()).unwrap_or(false)
    }

    fn io_methods_version(&self) -> i32 {
        self.io_version
    }

    fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.with_sub0(|f| f.persist_wal_mode(mode)).flatten()
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.with_sub0(|f| f.powersafe_overwrite_mode(mode)).flatten()
    }

    fn notify_sync(&self, super_journal: Option<&Path>) -> Result<()> {
        self.with_sub0(|f| f.notify_sync(super_journal))
            .unwrap_or_else(|| Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str())))
    }

    fn notify_commit_phase_two(&self) -> Result<()> {
        self.with_sub0(|f| f.notify_commit_phase_two())
            .unwrap_or_else(|| Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str())))
    }

    fn has_moved(&self) -> Result<bool> {
        self.with_sub0(|f| f.has_moved())
            .unwrap_or_else(|| Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str())))
    }

    fn lock_readonly_wal_exclusive(&self, shm: &WalShm) -> Option<Result<()>> {
        self.with_sub0(|f| f.lock_readonly_wal_exclusive(shm)).flatten()
    }

    fn mmap_size(&self, new_limit: i64) -> Result<Option<i64>> {
        self.with_sub0(|f| f.mmap_size(new_limit)).unwrap_or(Ok(None))
    }

    /// SQLITE_FCNTL_CHUNK_SIZE: "no-op these".
    fn set_chunk_size(&self, _size: u32) -> Result<()> {
        Ok(())
    }

    /// SQLITE_FCNTL_SIZE_HINT: "no-op these".
    fn size_hint(&self, _size: u64) -> Result<()> {
        Ok(())
    }

    /// multiplexFileControl SQLITE_FCNTL_VFSNAME: "multiplex/%z" over the chunk-0 file's name.
    fn vfs_name_stack(&self) -> Option<String> {
        self.with_sub0(|f| f.vfs_name_stack()).flatten().map(|n| format!("multiplex/{n}"))
    }

    fn temp_filename(&self) -> Option<String> {
        self.with_sub0(|f| f.temp_filename()).flatten()
    }

    fn device_characteristics(&self) -> u32 {
        self.with_sub0(|f| f.device_characteristics()).unwrap_or(0)
    }

    fn sector_size(&self) -> u32 {
        self.with_sub0(|f| f.sector_size()).unwrap_or(DEFAULT_SECTOR_SIZE)
    }

    fn file_control_int(&self, op: i32, arg: &mut i32) -> Option<Result<()>> {
        if let Some(r) = self.group.control(op, arg) {
            return Some(r);
        }
        self.with_sub0(|f| f.file_control_int(op, arg)).flatten()
    }

    /// `multiplexFileControl` for SQLITE_FCNTL_PRAGMA: the `multiplex_*` pragmas.
    fn pragma_file_control(&self, name: &str, value: Option<&str>) -> Result<Option<String>> {
        if !self.group.shared.initialized.load(Ordering::SeqCst) {
            return Err(err(ErrorCode::Misuse as i32));
        }
        if name.len() >= 10 && name.as_bytes()[..10].eq_ignore_ascii_case(b"multiplex_") {
            // (void)multiplexFileSize(pConn, &sz): it opens the chunks that exist
            let _ = self.file_size();
            let mut g = lock_group(&self.group.group);
            if name.eq_ignore_ascii_case("multiplex_truncate") {
                if let Some(v) = value.filter(|v| !v.is_empty()) {
                    if v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("1") {
                        g.truncate = true;
                    } else if v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("0") {
                        g.truncate = false;
                    }
                }
                return Ok(Some(if g.truncate { "on" } else { "off" }.to_owned()));
            }
            if name.eq_ignore_ascii_case("multiplex_enabled") {
                return Ok(Some(i32::from(g.enabled).to_string()));
            }
            if name.eq_ignore_ascii_case("multiplex_chunksize") && g.enabled {
                return Ok(Some(g.sz_chunk.to_string()));
            }
            if name.eq_ignore_ascii_case("multiplex_filecount") {
                let n = g.real.iter().filter(|r| r.file.is_some()).count();
                return Ok(Some(n.to_string()));
            }
        }
        // (the multiplexor does not handle the pragma: the chunk-0 file gets it)
        self.with_sub0(|f| f.pragma_file_control(name, value)).unwrap_or(Ok(None))
    }

    fn is_readonly(&self) -> bool {
        self.with_sub0(|f| f.is_readonly()).unwrap_or(false)
    }
}
