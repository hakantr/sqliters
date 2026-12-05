//! Port of `sqlite/src/test_quota.c`: a VFS shim that limits the total size of the files that
//! match a glob pattern (a "quota group"), plus the `quota_FILE` stdio-like API and the Tcl
//! commands that drive it (`sqlite3_quota_*`).
//!
//! `Quota` is `gQuota`: the original VFS and the list of groups, behind one mutex
//! (`gQuota.pMutex`). Groups and the files of a group are kept newest first, like the C linked
//! lists, so `sqlite3_quota_dump` lists them in C order. An open connection (`QuotaConn`) and
//! a `quota_FILE` name their file by group pattern and file name.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use sqliters_types::{ErrorCode, LockGeometry, Result, SqliteError};
use sqliters_vfs::{LockLevel, OpenFlags, ShmOpenOptions, SyncFlags, Vfs, VfsFile, WalShm};

use crate::harness::quota_strglob;
use crate::list::{format_list, parse_list};

/// `quotaFile`.
struct QFile {
    name: String,
    size: i64,
    n_ref: i32,
    delete_on_close: bool,
}

/// `quotaGroup`. The callback is the Tcl script of `sqlite3_quota_set` (`tclQuotaCallback`).
struct QGroup {
    pattern: String,
    limit: i64,
    size: i64,
    callback: Option<String>,
    files: Vec<QFile>,
}

/// `gQuota`.
struct Quota {
    orig: Option<Arc<dyn Vfs>>,
    vfs: Option<Arc<QuotaVfs>>,
    groups: Vec<QGroup>,
}

static G_QUOTA: Mutex<Quota> = Mutex::new(Quota { orig: None, vfs: None, groups: Vec::new() });

/// `quotaEnter()`.
fn enter() -> MutexGuard<'static, Quota> {
    G_QUOTA.lock().unwrap_or_else(|e| e.into_inner())
}

fn err(code: i32) -> SqliteError {
    SqliteError::with_extended(code, ErrorCode::from_raw_primary(code).as_str())
}

impl QGroup {
    /// `quotaGroupOpenFileCount`.
    fn open_file_count(&self) -> usize {
        self.files.iter().filter(|f| f.n_ref != 0).count()
    }

    fn file_mut(&mut self, name: &str) -> Option<&mut QFile> {
        self.files.iter_mut().find(|f| f.name == name)
    }
}

impl Quota {
    fn group_mut(&mut self, pattern: &str) -> Option<&mut QGroup> {
        self.groups.iter_mut().find(|g| g.pattern == pattern)
    }

    /// `quotaGroupFind`: the first group whose pattern matches the file name.
    fn group_find(&self, name: &str) -> Option<usize> {
        self.groups.iter().position(|g| quota_strglob(g.pattern.as_bytes(), name.as_bytes()))
    }

    /// `quotaFindFile` with the create flag: new files go to the head of the group's list.
    fn find_file(&mut self, gi: usize, name: &str, create: bool) -> bool {
        let g = &mut self.groups[gi];
        if g.files.iter().any(|f| f.name == name) {
            return true;
        }
        if create {
            g.files.insert(0, QFile { name: name.to_owned(), size: 0, n_ref: 0, delete_on_close: false });
            return true;
        }
        false
    }

    /// `quotaRemoveFile`.
    fn remove_file(&mut self, gi: usize, name: &str) {
        let g = &mut self.groups[gi];
        if let Some(i) = g.files.iter().position(|f| f.name == name) {
            g.size -= g.files[i].size;
            g.files.remove(i);
        }
    }

    /// `quotaGroupDeref`: a group with no limit and no open file goes away.
    fn group_deref(&mut self, pattern: &str) {
        if let Some(i) = self.groups.iter().position(|g| g.pattern == pattern)
            && self.groups[i].limit == 0
            && self.groups[i].open_file_count() == 0
        {
            self.groups.remove(i);
        }
    }

    /// `quotaClose`/`sqlite3_quota_fclose` after the last reference: the file of a group is
    /// released, deleted first when it is marked.
    fn release(&mut self, pattern: &str, name: &str) {
        let orig = self.orig.clone();
        let Some(gi) = self.groups.iter().position(|g| g.pattern == pattern) else { return };
        let Some(f) = self.groups[gi].file_mut(name) else { return };
        f.n_ref -= 1;
        if f.n_ref == 0 {
            if f.delete_on_close {
                if let Some(o) = &orig {
                    let _ = o.delete(Path::new(name), false);
                }
                self.remove_file(gi, name);
            }
            self.group_deref(pattern);
        }
    }
}

/// `tclQuotaCallback` (test_quota.c): runs `script FILENAME VARNAME SIZE` globally, with
/// `::piLimit_N` holding the current limit; the variable's value afterwards is the new limit.
fn tcl_quota_callback(script: &str, filename: &str, limit: &mut i64, size: i64) {
    use crate::harness::eval_global_in_active_interp as eval;
    static COUNTER: AtomicU32 = AtomicU32::new(0x2545_f491);
    let mut rnd = [0u8; 4];
    rnd.copy_from_slice(&COUNTER.fetch_add(0x9e37_79b9, Ordering::Relaxed).to_le_bytes());
    let var = format!("::piLimit_{}", u32::from_le_bytes(rnd) & 0x7fff_ffff);
    let _ = eval(&format_list(&["set", &var, &limit.to_string()]));
    let mut words = parse_list(script).unwrap_or_else(|_| vec![script.to_owned()]);
    words.extend([filename.to_owned(), var.clone(), size.to_string()]);
    let mut failed = None;
    match eval(&format_list(&words)) {
        Some((Ok(_), _)) => match eval(&format!("set {var}")) {
            Some((Ok(text), _)) => match crate::expr::parse_tcl_int(text.trim()) {
                Some(x) => {
                    *limit = x;
                    let _ = eval(&format_list(&["unset", &var]));
                }
                None => {
                    failed = Some(format!("expected integer but got \"{text}\""));
                    let _ = eval(&format_list(&["unset", &var]));
                }
            },
            _ => {}
        },
        Some((Err(e), _)) => {
            failed = Some(e.err_msg());
            let _ = eval(&format_list(&["unset", "-nocomplain", &var]));
        }
        None => {}
    }
    if let Some(msg) = failed {
        let _ = eval(&format_list(&["bgerror", &msg]));
    }
}

/// The quota VFS (`gQuota.sThisVfs`).
pub struct QuotaVfs {
    orig: Arc<dyn Vfs>,
}

/// The VFS `sqlite3_quota_initialize()` registered, while it is initialized.
pub fn current() -> Option<Arc<QuotaVfs>> {
    enter().vfs.clone()
}

/// `sqlite3_quota_initialize()` once the original VFS has been found: SQLITE_MISUSE when the
/// shim is initialized already.
pub fn initialize(orig: Arc<dyn Vfs>) -> Result<Arc<QuotaVfs>> {
    let mut q = enter();
    if q.vfs.is_some() {
        return Err(err(ErrorCode::Misuse as i32));
    }
    let vfs = Arc::new(QuotaVfs { orig: Arc::clone(&orig) });
    q.orig = Some(orig);
    q.vfs = Some(Arc::clone(&vfs));
    Ok(vfs)
}

/// `sqlite3_quota_shutdown()`: SQLITE_MISUSE when not initialized or a group has open files.
pub fn shutdown() -> i32 {
    let mut q = enter();
    if q.vfs.is_none() || q.groups.iter().any(|g| g.open_file_count() > 0) {
        return ErrorCode::Misuse as i32;
    }
    q.groups.clear();
    q.vfs = None;
    q.orig = None;
    0
}

/// `sqlite3_quota_set()`.
pub fn set(pattern: &str, limit: i64, callback: Option<String>) -> i32 {
    let mut q = enter();
    if q.group_mut(pattern).is_none() {
        if limit <= 0 {
            return 0;
        }
        q.groups.insert(
            0,
            QGroup { pattern: pattern.to_owned(), limit: 0, size: 0, callback: None, files: Vec::new() },
        );
    }
    if let Some(g) = q.group_mut(pattern) {
        g.limit = limit;
        g.callback = callback;
    }
    q.group_deref(pattern);
    0
}

/// `sqlite3_quota_file()`: brings the file under quota management or updates its size.
pub fn file(name: &str) -> i32 {
    let Some(vfs) = current() else { return ErrorCode::Misuse as i32 };
    let full = match vfs.orig.full_pathname(Path::new(name)) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(e) => return e.extended_code,
    };
    match vfs.open(Some(Path::new(&full)), OpenFlags(OpenFlags::READONLY.0 | OpenFlags::MAIN_DB.0)) {
        Ok(mut f) => {
            let _ = f.file_size();
            let _ = f.close();
            0
        }
        Err(e) => {
            if e.code == ErrorCode::CantOpen {
                let mut q = enter();
                if let Some(gi) = q.group_find(&full) {
                    q.remove_file(gi, &full);
                }
            }
            e.extended_code
        }
    }
}

/// `sqlite3_quota_dump` (test_quota.c test_quota_dump).
pub fn dump() -> String {
    let q = enter();
    let groups: Vec<String> = q
        .groups
        .iter()
        .map(|g| {
            let mut terms = vec![g.pattern.clone(), g.limit.to_string(), g.size.to_string()];
            for f in &g.files {
                terms.push(format_list(&[
                    f.name.replace('\\', "/"),
                    f.size.to_string(),
                    f.n_ref.to_string(),
                    i32::from(f.delete_on_close).to_string(),
                ]));
            }
            format_list(&terms)
        })
        .collect();
    format_list(&groups)
}

/// `sqlite3_quota_remove()`.
pub fn remove(name: &str) -> i32 {
    let Some(vfs) = current() else { return ErrorCode::Misuse as i32 };
    let mut full = match vfs.orig.full_pathname(Path::new(name)) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(e) => return e.extended_code,
    };
    if full.ends_with('/') || full.ends_with('\\') {
        full.pop();
    }
    let n_full = full.len();
    let mut q = enter();
    let Some(gi) = q.group_find(&full) else { return 0 };
    let pattern = q.groups[gi].pattern.clone();
    let names: Vec<String> = q.groups[gi].files.iter().map(|f| f.name.clone()).collect();
    for fname in names {
        let b = fname.as_bytes();
        let matches = b.len() >= n_full
            && &b[..n_full] == full.as_bytes()
            && (b.len() == n_full || b[n_full] == b'/' || b[n_full] == b'\\');
        if !matches {
            continue;
        }
        let Some(gi) = q.groups.iter().position(|g| g.pattern == pattern) else { break };
        if q.groups[gi].file_mut(&fname).is_some_and(|f| f.n_ref != 0) {
            if let Some(f) = q.groups[gi].file_mut(&fname) {
                f.delete_on_close = true;
            }
        } else {
            let rc = vfs.orig.delete(Path::new(&fname), false);
            q.remove_file(gi, &fname);
            q.group_deref(&pattern);
            if let Err(e) = rc {
                return e.extended_code;
            }
        }
    }
    0
}

impl Vfs for QuotaVfs {
    fn name(&self) -> &str {
        "quota"
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.orig.lock_geometry()
    }

    fn max_pathname(&self) -> usize {
        self.orig.max_pathname()
    }

    fn temporary_directory_writable(&self, path: &Path) -> bool {
        self.orig.temporary_directory_writable(path)
    }

    /// `quotaOpen`.
    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        let orig = &self.orig;
        // (not a main database file or a WAL: the normal xOpen)
        if flags.0 & (OpenFlags::MAIN_DB.0 | OpenFlags::WAL.0) == 0 {
            return orig.open(path, flags);
        }
        let name = path.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
        let mut q = enter();
        let Some(gi) = q.group_find(&name) else {
            return orig.open(path, flags);
        };
        let sub = orig.open(path, flags)?;
        q.find_file(gi, &name, true);
        let pattern = q.groups[gi].pattern.clone();
        if let Some(f) = q.groups[gi].file_mut(&name) {
            f.delete_on_close = flags.contains(OpenFlags::DELETEONCLOSE);
            f.n_ref += 1;
        }
        let io_version = sub.io_methods_version();
        Ok(Box::new(QuotaConn {
            sub: Some(sub),
            pattern,
            name,
            io_version: if io_version == 1 { 1 } else { 2 },
        }))
    }

    /// `quotaDelete`.
    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
        self.orig.delete(path, sync_dir)?;
        let name = path.to_string_lossy().into_owned();
        let mut q = enter();
        if let Some(gi) = q.group_find(&name) {
            let pattern = q.groups[gi].pattern.clone();
            if q.groups[gi].files.iter().any(|f| f.name == name) {
                if let Some(f) = q.groups[gi].file_mut(&name)
                    && f.n_ref != 0
                {
                    f.delete_on_close = true;
                } else {
                    q.remove_file(gi, &name);
                    q.group_deref(&pattern);
                }
            }
        }
        Ok(())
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
}

/// `quotaConn`.
struct QuotaConn {
    sub: Option<Box<dyn VfsFile>>,
    pattern: String,
    name: String,
    io_version: i32,
}

impl QuotaConn {
    fn sub(&self) -> &dyn VfsFile {
        self.sub.as_deref().expect("quota file is open")
    }

    /// Sets the file's size and adjusts its group (`pGroup->iSize -= pFile->iSize; ...`).
    fn set_size(&self, size: i64) {
        let mut q = enter();
        if let Some(g) = q.group_mut(&self.pattern) {
            let old = g.file_mut(&self.name).map_or(0, |f| f.size);
            g.size = g.size - old + size;
            if let Some(f) = g.file_mut(&self.name) {
                f.size = size;
            }
        }
    }
}

impl VfsFile for QuotaConn {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        self.sub().read_at(buf, offset)
    }

    /// `quotaWrite`: a write that enlarges the file is checked against the limit; over it the
    /// callback may raise the limit, otherwise the write fails with SQLITE_FULL.
    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        let end = offset as i64 + buf.len() as i64;
        {
            let mut q = enter();
            if let Some(g) = q.group_mut(&self.pattern) {
                let fsize = g.files.iter().find(|f| f.name == self.name).map_or(0, |f| f.size);
                if fsize < end {
                    let sz_new = g.size - fsize + end;
                    if sz_new > g.limit && g.limit > 0 {
                        if let Some(script) = g.callback.clone() {
                            tcl_quota_callback(&script, &self.name, &mut g.limit, sz_new);
                        }
                        if sz_new > g.limit && g.limit > 0 {
                            return Err(err(ErrorCode::Full as i32));
                        }
                    }
                    g.size = sz_new;
                    if let Some(f) = g.file_mut(&self.name) {
                        f.size = end;
                    }
                }
            }
        }
        self.sub().write_at(buf, offset)
    }

    /// `quotaTruncate`.
    fn truncate(&self, size: u64) -> Result<()> {
        self.sub().truncate(size)?;
        self.set_size(size as i64);
        Ok(())
    }

    fn sync(&self, flags: SyncFlags) -> Result<()> {
        self.sub().sync(flags)
    }

    /// `quotaFileSize`: the quota group learns the size.
    fn file_size(&self) -> Result<u64> {
        let sz = self.sub().file_size()?;
        self.set_size(sz as i64);
        Ok(sz)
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

    /// `quotaClose`.
    fn close(&mut self) -> Result<()> {
        let rc = match self.sub.take() {
            Some(mut f) => f.close(),
            None => Ok(()),
        };
        enter().release(&self.pattern, &self.name);
        rc
    }

    fn open_wal_shm(&self) -> Result<WalShm> {
        self.sub().open_wal_shm()
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        self.sub().open_wal_shm_with_options(options)
    }

    fn supports_wal_shm(&self) -> bool {
        self.io_version >= 2 && self.sub().supports_wal_shm()
    }

    fn io_methods_version(&self) -> i32 {
        self.io_version
    }

    fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.sub().persist_wal_mode(mode)
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.sub().powersafe_overwrite_mode(mode)
    }

    fn notify_sync(&self, super_journal: Option<&Path>) -> Result<()> {
        self.sub().notify_sync(super_journal)
    }

    fn notify_commit_phase_two(&self) -> Result<()> {
        self.sub().notify_commit_phase_two()
    }

    fn has_moved(&self) -> Result<bool> {
        self.sub().has_moved()
    }

    fn lock_readonly_wal_exclusive(&self, shm: &WalShm) -> Option<Result<()>> {
        self.sub().lock_readonly_wal_exclusive(shm)
    }

    fn mmap_size(&self, new_limit: i64) -> Result<Option<i64>> {
        self.sub().mmap_size(new_limit)
    }

    fn set_chunk_size(&self, size: u32) -> Result<()> {
        self.sub().set_chunk_size(size)
    }

    fn size_hint(&self, size: u64) -> Result<()> {
        self.sub().size_hint(size)
    }

    /// quotaFileControl SQLITE_FCNTL_VFSNAME: "quota/%z".
    fn vfs_name_stack(&self) -> Option<String> {
        self.sub().vfs_name_stack().map(|n| format!("quota/{n}"))
    }

    fn temp_filename(&self) -> Option<String> {
        self.sub().temp_filename()
    }

    fn device_characteristics(&self) -> u32 {
        self.sub().device_characteristics()
    }

    fn sector_size(&self) -> u32 {
        self.sub().sector_size()
    }

    fn file_control_int(&self, op: i32, arg: &mut i32) -> Option<Result<()>> {
        self.sub().file_control_int(op, arg)
    }

    fn pragma_file_control(&self, name: &str, value: Option<&str>) -> Result<Option<String>> {
        self.sub().pragma_file_control(name, value)
    }

    fn is_readonly(&self) -> bool {
        self.sub().is_readonly()
    }
}

// ---------------------------------------------------------------------------------------------
// quota_FILE: sqlite3_quota_fopen() and friends

/// `quota_FILE`.
struct QuotaStdio {
    f: File,
    /// The quota file it counts against: (group pattern, file name).
    file: Option<(String, String)>,
    error: bool,
}

static HANDLES: Mutex<Option<HashMap<u64, QuotaStdio>>> = Mutex::new(None);
static NEXT_HANDLE: AtomicU64 = AtomicU64::new(1);
const HANDLE_BASE: u64 = 0x5620_0000_0000;

fn handle_text(id: u64) -> String {
    format!("ptr:0x{:x}", HANDLE_BASE + id * 0x40)
}

/// Runs `f` on the `quota_FILE` named by the handle text (`sqlite3TestTextToPtr`).
fn with_handle<T>(text: &str, f: impl FnOnce(&mut QuotaStdio) -> T) -> std::result::Result<T, String> {
    let id = text
        .strip_prefix("ptr:0x")
        .and_then(|h| u64::from_str_radix(h, 16).ok())
        .and_then(|a| a.checked_sub(HANDLE_BASE))
        .filter(|o| o % 0x40 == 0)
        .map(|o| o / 0x40);
    let mut g = HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    match id.and_then(|id| g.as_mut().and_then(|m| m.get_mut(&id))) {
        Some(h) => Ok(f(h)),
        None => Err(format!("bad handle: {text}")),
    }
}

/// `sqlite3_quota_fopen`: the handle text, or "0" when the file cannot be opened.
pub fn fopen(name: &str, mode: &str) -> String {
    let Some(vfs) = current() else { return "0".to_owned() };
    let Ok(full) = vfs.orig.full_pathname(Path::new(name)) else { return "0".to_owned() };
    let full = full.to_string_lossy().into_owned();
    let plus = mode.contains('+');
    let mut o = OpenOptions::new();
    let append = mode.starts_with('a');
    match mode.as_bytes().first() {
        Some(b'r') => {
            o.read(true).write(plus);
        }
        Some(b'w') => {
            o.write(true).read(plus).create(true).truncate(true);
        }
        Some(b'a') => {
            o.append(true).read(plus).create(true);
        }
        _ => return "0".to_owned(),
    }
    let Ok(mut f) = o.open(&full) else { return "0".to_owned() };
    if append {
        // (glibc positions an append stream at the end of the file)
        let _ = f.seek(SeekFrom::End(0));
    }
    let mut file = None;
    {
        let mut q = enter();
        if let Some(gi) = q.group_find(&full) {
            q.find_file(gi, &full, true);
            let pattern = q.groups[gi].pattern.clone();
            if let Some(fl) = q.groups[gi].file_mut(&full) {
                fl.n_ref += 1;
            }
            file = Some((pattern, full));
        }
    }
    let id = NEXT_HANDLE.fetch_add(1, Ordering::Relaxed);
    HANDLES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get_or_insert_with(HashMap::new)
        .insert(id, QuotaStdio { f, file, error: false });
    handle_text(id)
}

/// `sqlite3_quota_fread`: the bytes of the elements read.
pub fn fread(handle: &str, size: i64, nmemb: i64) -> std::result::Result<Vec<u8>, String> {
    with_handle(handle, |h| {
        let want = (size.max(0) * nmemb.max(0)) as usize;
        let mut buf = vec![0u8; want];
        let mut got = 0;
        while got < want {
            match h.f.read(&mut buf[got..]) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(_) => {
                    h.error = true;
                    break;
                }
            }
        }
        // (the result is the elements read: zBuf[got*sz] = 0)
        let elems = if size > 0 { got / size as usize } else { 0 };
        buf.truncate(elems * size.max(0) as usize);
        buf
    })
}

/// `sqlite3_quota_fwrite`: the number of elements written.
pub fn fwrite(handle: &str, size: i64, mut nmemb: i64, data: &[u8]) -> std::result::Result<i64, String> {
    with_handle(handle, |h| {
        let i_ofst = h.f.stream_position().map(|p| p as i64).unwrap_or(-1);
        let mut i_end = i_ofst + size * nmemb;
        let mut pfile = None;
        if let Some((pattern, name)) = &h.file {
            let mut q = enter();
            if let Some(g) = q.group_mut(pattern) {
                let fsize = g.files.iter().find(|f| &f.name == name).map_or(0, |f| f.size);
                if fsize < i_end {
                    let mut sz_new = g.size - fsize + i_end;
                    if sz_new > g.limit && g.limit > 0 {
                        if let Some(script) = g.callback.clone() {
                            tcl_quota_callback(&script, name, &mut g.limit, sz_new);
                        }
                        if sz_new > g.limit && g.limit > 0 {
                            i_end = g.limit - g.size + fsize;
                            nmemb = (i_end - i_ofst) / size;
                            i_end = i_ofst + size * nmemb;
                            sz_new = g.size - fsize + i_end;
                        }
                    }
                    g.size = sz_new;
                    if let Some(f) = g.file_mut(name) {
                        f.size = i_end;
                    }
                    pfile = Some((pattern.clone(), name.clone()));
                }
            }
        }
        let want = (size.max(0) * nmemb.max(0)) as usize;
        let mut padded = data.to_vec();
        padded.resize(want.max(padded.len()), 0);
        let mut written = 0usize;
        while written < want {
            match h.f.write(&padded[written..want]) {
                Ok(0) | Err(_) => {
                    h.error = true;
                    break;
                }
                Ok(n) => written += n,
            }
        }
        let rc = if size > 0 { (written as i64) / size } else { 0 };
        // If the write was incomplete, adjust the file size and group size downward
        if rc < nmemb
            && let Some((pattern, name)) = pfile
        {
            let mut i_new_end = i_ofst + size * rc;
            if i_new_end < i_end {
                i_new_end = i_end;
            }
            let mut q = enter();
            if let Some(g) = q.group_mut(&pattern) {
                let fsize = g.files.iter().find(|f| f.name == name).map_or(0, |f| f.size);
                g.size += i_new_end - fsize;
                if let Some(f) = g.file_mut(&name) {
                    f.size = i_new_end;
                }
            }
        }
        rc
    })
}

/// `sqlite3_quota_fclose`.
pub fn fclose(handle: &str) -> std::result::Result<i32, String> {
    let id = handle
        .strip_prefix("ptr:0x")
        .and_then(|h| u64::from_str_radix(h, 16).ok())
        .and_then(|a| a.checked_sub(HANDLE_BASE))
        .filter(|o| o % 0x40 == 0)
        .map(|o| o / 0x40);
    let h = id.and_then(|id| HANDLES.lock().unwrap_or_else(|e| e.into_inner()).as_mut().and_then(|m| m.remove(&id)));
    let Some(h) = h else { return Err(format!("bad handle: {handle}")) };
    drop(h.f);
    if let Some((pattern, name)) = h.file {
        enter().release(&pattern, &name);
    }
    Ok(0)
}

/// `sqlite3_quota_fflush`: 1 when the flush or the fsync fails.
pub fn fflush(handle: &str, do_fsync: bool) -> std::result::Result<i32, String> {
    with_handle(handle, |h| {
        let ok = h.f.flush().is_ok() && (!do_fsync || h.f.sync_all().is_ok());
        i32::from(!ok)
    })
}

/// `sqlite3_quota_fseek`.
pub fn fseek(handle: &str, offset: i64, whence: &str) -> std::result::Result<i32, String> {
    with_handle(handle, |h| {
        let pos = match whence {
            "SEEK_SET" => match u64::try_from(offset) {
                Ok(o) => SeekFrom::Start(o),
                Err(_) => return -1,
            },
            "SEEK_CUR" => SeekFrom::Current(offset),
            _ => SeekFrom::End(offset),
        };
        if h.f.seek(pos).is_ok() { 0 } else { -1 }
    })
}

/// `sqlite3_quota_rewind`.
pub fn rewind(handle: &str) -> std::result::Result<(), String> {
    with_handle(handle, |h| {
        let _ = h.f.seek(SeekFrom::Start(0));
    })
}

/// `sqlite3_quota_ftell`.
pub fn ftell(handle: &str) -> std::result::Result<i64, String> {
    with_handle(handle, |h| h.f.stream_position().map_or(-1, |p| p as i64))
}

/// `sqlite3_quota_ferror`.
pub fn ferror(handle: &str) -> std::result::Result<i32, String> {
    with_handle(handle, |h| i32::from(h.error))
}

/// `sqlite3_quota_ftruncate`.
pub fn ftruncate(handle: &str, sz_new: i64) -> std::result::Result<i32, String> {
    with_handle(handle, |h| {
        let pfile = h.file.clone();
        if let Some((pattern, name)) = &pfile {
            let mut q = enter();
            let fsize = q.group_mut(pattern).and_then(|g| g.file_mut(name).map(|f| f.size)).unwrap_or(0);
            if fsize < sz_new {
                // This routine cannot be used to extend a file that is under quota
                // management. Only true truncation is allowed.
                return -1;
            }
        }
        let rc = i32::from(h.f.set_len(sz_new.max(0) as u64).is_err()) * -1;
        if rc == 0
            && let Some((pattern, name)) = &pfile
        {
            let mut q = enter();
            if let Some(g) = q.group_mut(pattern) {
                let fsize = g.files.iter().find(|f| &f.name == name).map_or(0, |f| f.size);
                g.size += sz_new - fsize;
                if let Some(f) = g.file_mut(name) {
                    f.size = sz_new;
                }
            }
        }
        rc
    })
}

/// `sqlite3_quota_file_mtime`: seconds since 1970 (0 on error).
pub fn file_mtime(handle: &str) -> std::result::Result<i64, String> {
    with_handle(handle, |h| {
        h.f.metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs() as i64)
    })
}

/// `sqlite3_quota_file_truesize`: the size the operating system reports, -1 on error.
pub fn file_truesize(handle: &str) -> std::result::Result<i64, String> {
    with_handle(handle, |h| h.f.metadata().map_or(-1, |m| m.len() as i64))
}

/// `sqlite3_quota_file_size`: the size known to the quota system, -1 outside a group.
pub fn file_size(handle: &str) -> std::result::Result<i64, String> {
    with_handle(handle, |h| match &h.file {
        Some((pattern, name)) => {
            let mut q = enter();
            q.group_mut(pattern).and_then(|g| g.file_mut(name).map(|f| f.size)).unwrap_or(-1)
        }
        None => -1,
    })
}

/// `sqlite3_quota_file_available`: bytes from the current position to the end, -1 on error.
pub fn file_available(handle: &str) -> std::result::Result<i64, String> {
    with_handle(handle, |h| {
        let Ok(pos1) = h.f.stream_position() else { return -1 };
        let Ok(pos2) = h.f.seek(SeekFrom::End(0)) else { return -1 };
        if h.f.seek(SeekFrom::Start(pos1)).is_err() {
            return -1;
        }
        pos2 as i64 - pos1 as i64
    })
}
