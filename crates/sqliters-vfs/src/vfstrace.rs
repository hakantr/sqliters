//! VFS tracing shim (`vfstrace`) ported from `sqlite/ext/misc/vfstrace.c:1-1224`
//! (`SQLITE_ENABLE_VFSTRACE`).
//!
//! Wraps an underlying [`Vfs`] and emits diagnostic trace lines for VFS and [`VfsFile`] calls
//! through a caller-supplied output callback (e.g., `stderr` in `sqliters -vfstrace`, or an
//! in-memory buffer in tests). Runtime filtering via `PRAGMA vfstrace(...)` (`-all, +Lock,Unlock`,
//! numeric bitmasks, etc.) is supported per `vfstrace.c:590-671`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;

use sqliters_types::{ErrorCode, LockGeometry, Result, extended};

use crate::{FetchPage, LockLevel, OpenFlags, ShmOpenOptions, SyncFlags, Vfs, VfsFile, WalShm};

/// Output sink callback (`int (*xOut)(const char*, void*)`, `vfstrace.c:21`).
pub type VfsTraceOut = Arc<dyn Fn(&str) + Send + Sync>;

// Bit values for `VfsTraceInfo.m_trace` (`vfstrace.c:180-208`).
pub const VTR_CLOSE: u32 = 0x0000_0001;
pub const VTR_READ: u32 = 0x0000_0002;
pub const VTR_WRITE: u32 = 0x0000_0004;
pub const VTR_TRUNC: u32 = 0x0000_0008;
pub const VTR_SYNC: u32 = 0x0000_0010;
pub const VTR_FSIZE: u32 = 0x0000_0020;
pub const VTR_LOCK: u32 = 0x0000_0040;
pub const VTR_UNLOCK: u32 = 0x0000_0080;
pub const VTR_CRL: u32 = 0x0000_0100;
pub const VTR_FCTRL: u32 = 0x0000_0200;
pub const VTR_SECSZ: u32 = 0x0000_0400;
pub const VTR_DEVCHAR: u32 = 0x0000_0800;
pub const VTR_SHMLOCK: u32 = 0x0000_1000;
pub const VTR_SHMMAP: u32 = 0x0000_2000;
pub const VTR_SHMBAR: u32 = 0x0000_4000;
pub const VTR_SHMUNMAP: u32 = 0x0000_8000;
pub const VTR_OPEN: u32 = 0x0001_0000;
pub const VTR_DELETE: u32 = 0x0002_0000;
pub const VTR_ACCESS: u32 = 0x0004_0000;
pub const VTR_FULLPATH: u32 = 0x0008_0000;
pub const VTR_DLOPEN: u32 = 0x0010_0000;
pub const VTR_DLERR: u32 = 0x0020_0000;
pub const VTR_DLSYM: u32 = 0x0040_0000;
pub const VTR_DLCLOSE: u32 = 0x0080_0000;
pub const VTR_RAND: u32 = 0x0100_0000;
pub const VTR_SLEEP: u32 = 0x0200_0000;
pub const VTR_CURTIME: u32 = 0x0400_0000;
pub const VTR_LASTERR: u32 = 0x0800_0000;
pub const VTR_FETCH: u32 = 0x1000_0000;

struct VfsTraceInfo {
    root: Arc<dyn Vfs>,
    name: String,
    out: VfsTraceOut,
    m_trace: AtomicU32,
}

impl VfsTraceInfo {
    fn emit(&self, mask: u32, msg: &str) {
        if (self.m_trace.load(Ordering::Relaxed) & mask) != 0 {
            (self.out)(msg);
        }
    }

    /// Parses the `PRAGMA vfstrace(...)` filter specification (`vfstrace.c:592-665`).
    fn apply_pragma_filter(&self, arg: &str) {
        let trimmed = arg.as_bytes();
        if trimmed.first().is_some_and(u8::is_ascii_digit) {
            let val = if let Some(hex) = arg.strip_prefix("0x").or_else(|| arg.strip_prefix("0X")) {
                u32::from_str_radix(hex, 16).unwrap_or(0)
            } else {
                arg.parse::<u32>().unwrap_or(0)
            };
            self.m_trace.store(val, Ordering::Relaxed);
            return;
        }
        const KEYWORDS: &[(&str, u32)] = &[
            ("all", 0xffff_ffff),
            ("close", VTR_CLOSE),
            ("read", VTR_READ),
            ("write", VTR_WRITE),
            ("truncate", VTR_TRUNC),
            ("sync", VTR_SYNC),
            ("filesize", VTR_FSIZE),
            ("lock", VTR_LOCK),
            ("unlock", VTR_UNLOCK),
            ("checkreservedlock", VTR_CRL),
            ("filecontrol", VTR_FCTRL),
            ("sectorsize", VTR_SECSZ),
            ("devicecharacteristics", VTR_DEVCHAR),
            ("shmlock", VTR_SHMLOCK),
            ("shmmap", VTR_SHMMAP),
            ("shmummap", VTR_SHMUNMAP),
            ("shmunmap", VTR_SHMUNMAP),
            ("shmbarrier", VTR_SHMBAR),
            ("open", VTR_OPEN),
            ("delete", VTR_DELETE),
            ("access", VTR_ACCESS),
            ("fullpathname", VTR_FULLPATH),
            ("dlopen", VTR_DLOPEN),
            ("dlerror", VTR_DLERR),
            ("dlsym", VTR_DLSYM),
            ("dlclose", VTR_DLCLOSE),
            ("randomness", VTR_RAND),
            ("sleep", VTR_SLEEP),
            ("currenttime", VTR_CURTIME),
            ("currenttimeint64", VTR_CURTIME),
            ("getlasterror", VTR_LASTERR),
            ("fetch", VTR_FETCH),
        ];

        let mut mask = self.m_trace.load(Ordering::Relaxed);
        let mut on_off = true;
        let bytes = arg.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            while i < bytes.len()
                && bytes[i] != b'-'
                && bytes[i] != b'+'
                && !bytes[i].is_ascii_alphabetic()
            {
                i += 1;
            }
            if i >= bytes.len() {
                break;
            }
            if bytes[i] == b'-' {
                on_off = false;
                i += 1;
            } else if bytes[i] == b'+' {
                on_off = true;
                i += 1;
            }
            while i < bytes.len() && !bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            if i + 1 < bytes.len() && bytes[i] == b'x' && bytes[i + 1].is_ascii_alphabetic() {
                i += 1;
            }
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
                i += 1;
            }
            let kw = &arg[start..i];
            if !kw.is_empty() {
                for &(k, bit) in KEYWORDS {
                    if k.len() >= kw.len() && k[..kw.len()].eq_ignore_ascii_case(kw) {
                        if on_off {
                            mask |= bit;
                        } else {
                            mask &= !bit;
                        }
                        break;
                    }
                }
            }
        }
        self.m_trace.store(mask, Ordering::Relaxed);
    }
}

/// `fileTail` (`vfstrace.c:248-254`).
fn file_tail(path: Option<&Path>) -> String {
    match path.and_then(Path::to_str) {
        None => "<temp>".to_owned(),
        Some(s) => s.rsplit('/').next().unwrap_or(s).to_owned(),
    }
}

/// `vfstrace_errcode_name` (`vfstrace.c:274-332`).
fn errcode_name(rc: i32) -> Option<&'static str> {
    Some(match rc {
        0 => "SQLITE_OK",
        1 => "SQLITE_ERROR",
        2 => "SQLITE_INTERNAL",
        3 => "SQLITE_PERM",
        4 => "SQLITE_ABORT",
        5 => "SQLITE_BUSY",
        6 => "SQLITE_LOCKED",
        7 => "SQLITE_NOMEM",
        8 => "SQLITE_READONLY",
        9 => "SQLITE_INTERRUPT",
        10 => "SQLITE_IOERR",
        11 => "SQLITE_CORRUPT",
        12 => "SQLITE_NOTFOUND",
        13 => "SQLITE_FULL",
        14 => "SQLITE_CANTOPEN",
        15 => "SQLITE_PROTOCOL",
        16 => "SQLITE_EMPTY",
        17 => "SQLITE_SCHEMA",
        18 => "SQLITE_TOOBIG",
        19 => "SQLITE_CONSTRAINT",
        20 => "SQLITE_MISMATCH",
        21 => "SQLITE_MISUSE",
        22 => "SQLITE_NOLFS",
        extended::SQLITE_IOERR_READ => "SQLITE_IOERR_READ",
        extended::SQLITE_IOERR_SHORT_READ => "SQLITE_IOERR_SHORT_READ",
        extended::SQLITE_IOERR_WRITE => "SQLITE_IOERR_WRITE",
        extended::SQLITE_IOERR_FSYNC => "SQLITE_IOERR_FSYNC",
        extended::SQLITE_IOERR_DIR_FSYNC => "SQLITE_IOERR_DIR_FSYNC",
        extended::SQLITE_IOERR_TRUNCATE => "SQLITE_IOERR_TRUNCATE",
        extended::SQLITE_IOERR_FSTAT => "SQLITE_IOERR_FSTAT",
        extended::SQLITE_IOERR_UNLOCK => "SQLITE_IOERR_UNLOCK",
        extended::SQLITE_IOERR_RDLOCK => "SQLITE_IOERR_RDLOCK",
        extended::SQLITE_IOERR_DELETE => "SQLITE_IOERR_DELETE",
        extended::SQLITE_IOERR_BLOCKED => "SQLITE_IOERR_BLOCKED",
        extended::SQLITE_IOERR_NOMEM => "SQLITE_IOERR_NOMEM",
        extended::SQLITE_IOERR_ACCESS => "SQLITE_IOERR_ACCESS",
        extended::SQLITE_IOERR_CHECKRESERVEDLOCK => "SQLITE_IOERR_CHECKRESERVEDLOCK",
        extended::SQLITE_IOERR_LOCK => "SQLITE_IOERR_LOCK",
        extended::SQLITE_IOERR_CLOSE => "SQLITE_IOERR_CLOSE",
        extended::SQLITE_IOERR_DIR_CLOSE => "SQLITE_IOERR_DIR_CLOSE",
        extended::SQLITE_IOERR_SHMOPEN => "SQLITE_IOERR_SHMOPEN",
        extended::SQLITE_IOERR_SHMSIZE => "SQLITE_IOERR_SHMSIZE",
        extended::SQLITE_IOERR_SHMLOCK => "SQLITE_IOERR_SHMLOCK",
        extended::SQLITE_IOERR_SHMMAP => "SQLITE_IOERR_SHMMAP",
        extended::SQLITE_IOERR_SEEK => "SQLITE_IOERR_SEEK",
        extended::SQLITE_IOERR_GETTEMPPATH => "SQLITE_IOERR_GETTEMPPATH",
        extended::SQLITE_IOERR_CONVPATH => "SQLITE_IOERR_CONVPATH",
        extended::SQLITE_READONLY_DBMOVED => "SQLITE_READONLY_DBMOVED",
        262 => "SQLITE_LOCKED_SHAREDCACHE",
        extended::SQLITE_BUSY_RECOVERY => "SQLITE_BUSY_RECOVERY",
        extended::SQLITE_CANTOPEN_NOTEMPDIR => "SQLITE_CANTOPEN_NOTEMPDIR",
        _ => return None,
    })
}

fn format_rc(rc: i32) -> String {
    if let Some(name) = errcode_name(rc) {
        name.to_owned()
    } else if let Some(base) = errcode_name(rc & 0xff) {
        format!("{base} | 0x{:x}", rc & 0x00ff_ff00)
    } else {
        format!("{rc} (0x{rc:x})")
    }
}

fn result_rc<T>(res: &Result<T>) -> i32 {
    match res {
        Ok(_) => ErrorCode::Ok as i32,
        Err(e) => e.extended_code,
    }
}

fn lock_name(level: LockLevel) -> &'static str {
    match level {
        LockLevel::NoLock => "NONE",
        LockLevel::Shared => "SHARED",
        LockLevel::Reserved => "RESERVED",
        LockLevel::Pending => "PENDING",
        LockLevel::Exclusive => "EXCLUSIVE",
    }
}

fn sync_flags_str(flags: SyncFlags) -> &'static str {
    match flags {
        SyncFlags::Normal => "NORMAL",
        SyncFlags::Full => "FULL",
        SyncFlags::DataOnly => "DATAONLY",
        SyncFlags::FullDataOnly => "FULL|DATAONLY",
    }
}

/// Tracing wrapper [`Vfs`] (`vfstrace_register`, `vfstrace.c:1141-1208`).
pub struct VfsTraceVfs {
    info: Arc<VfsTraceInfo>,
}

impl VfsTraceVfs {
    /// Creates a new tracing VFS shim wrapping `root` under name `trace_name`.
    pub fn new(trace_name: impl Into<String>, root: Arc<dyn Vfs>, out: VfsTraceOut) -> Self {
        let name = trace_name.into();
        let info = Arc::new(VfsTraceInfo {
            root,
            name,
            out,
            m_trace: AtomicU32::new(0xffff_ffff),
        });
        let banner = format!("{}.enabled_for(\"{}\")\n", info.name, info.root.name());
        (info.out)(&banner);
        Self { info }
    }
}

/// `vfstrace_register(zTraceName, zOldVfsName, xOut, pOutArg, makeDefault)` (`vfstrace.c:1141`).
pub fn vfstrace_register(
    trace_name: &str,
    orig_vfs_name: Option<&str>,
    out: VfsTraceOut,
    make_default: bool,
) -> Result<()> {
    let root = crate::vfs_find(orig_vfs_name).unwrap_or_else(|| Arc::new(crate::OsVfs::new()));
    let shim = Arc::new(VfsTraceVfs::new(trace_name, root, out));
    crate::vfs_register(shim, make_default);
    Ok(())
}

/// `vfstrace_unregister(zTraceName)` (`vfstrace.c:1218-1224`).
pub fn vfstrace_unregister(trace_name: &str) {
    crate::vfs_unregister(trace_name);
}

struct VfsTraceFile {
    info: Arc<VfsTraceInfo>,
    fname: String,
    real: Box<dyn VfsFile>,
}

impl VfsFile for VfsTraceFile {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let res = self.real.read_at(buf, offset);
        let rc = match &res {
            Ok(n) if *n < buf.len() => extended::SQLITE_IOERR_SHORT_READ,
            Ok(_) => ErrorCode::Ok as i32,
            Err(e) => e.extended_code,
        };
        self.info.emit(
            VTR_READ,
            &format!(
                "{}.xRead({},n={},ofst={}) -> {}\n",
                self.info.name,
                self.fname,
                buf.len(),
                offset,
                format_rc(rc)
            ),
        );
        res
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        let res = self.real.write_at(buf, offset);
        self.info.emit(
            VTR_WRITE,
            &format!(
                "{}.xWrite({},n={},ofst={}) -> {}\n",
                self.info.name,
                self.fname,
                buf.len(),
                offset,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn truncate(&self, size: u64) -> Result<()> {
        let res = self.real.truncate(size);
        self.info.emit(
            VTR_TRUNC,
            &format!(
                "{}.xTruncate({},{}) -> {}\n",
                self.info.name,
                self.fname,
                size,
                result_rc(&res)
            ),
        );
        res
    }

    fn sync(&self, flags: SyncFlags) -> Result<()> {
        let res = self.real.sync(flags);
        self.info.emit(
            VTR_SYNC,
            &format!(
                "{}.xSync({},{}) -> {}\n",
                self.info.name,
                self.fname,
                sync_flags_str(flags),
                result_rc(&res)
            ),
        );
        res
    }

    fn file_size(&self) -> Result<u64> {
        let res = self.real.file_size();
        let sz = res.as_ref().copied().unwrap_or(0);
        self.info.emit(
            VTR_FSIZE,
            &format!(
                "{}.xFileSize({}) -> {}, size={}\n",
                self.info.name,
                self.fname,
                format_rc(result_rc(&res)),
                sz
            ),
        );
        res
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        let res = self.real.lock(level);
        self.info.emit(
            VTR_LOCK,
            &format!(
                "{}.xLock({},{}) -> {}\n",
                self.info.name,
                self.fname,
                lock_name(level),
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        let res = self.real.unlock(level);
        self.info.emit(
            VTR_UNLOCK,
            &format!(
                "{}.xUnlock({},{}) -> {}\n",
                self.info.name,
                self.fname,
                lock_name(level),
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        let res = self.real.check_reserved_lock();
        let out = i32::from(res.as_ref().copied().unwrap_or(false));
        self.info.emit(
            VTR_CRL,
            &format!(
                "{}.xCheckReservedLock({}) -> {}, out={}\n",
                self.info.name,
                self.fname,
                format_rc(result_rc(&res)),
                out
            ),
        );
        res
    }

    fn lock_level(&self) -> LockLevel {
        self.real.lock_level()
    }

    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.real.lock_state_for_diagnostics()
    }

    fn close(&mut self) -> Result<()> {
        let res = self.real.close();
        self.info.emit(
            VTR_CLOSE,
            &format!(
                "{}.xClose({}) -> {}\n",
                self.info.name,
                self.fname,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn notify_sync(&self, super_journal: Option<&Path>) -> Result<()> {
        let res = self.real.notify_sync(super_journal);
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},SYNC) -> {}\n",
                self.info.name,
                self.fname,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn notify_commit_phase_two(&self) -> Result<()> {
        let res = self.real.notify_commit_phase_two();
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},COMMIT_PHASETWO) -> {}\n",
                self.info.name,
                self.fname,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn begin_atomic_write(&self) -> Result<()> {
        let res = self.real.begin_atomic_write();
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},BEGIN_ATOMIC_WRITE) -> {}\n",
                self.info.name,
                self.fname,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn commit_atomic_write(&self) -> Result<()> {
        let res = self.real.commit_atomic_write();
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},COMMIT_ATOMIC_WRITE) -> {}\n",
                self.info.name,
                self.fname,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn rollback_atomic_write(&self) -> Result<()> {
        let res = self.real.rollback_atomic_write();
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},ROLLBACK_ATOMIC_WRITE) -> {}\n",
                self.info.name,
                self.fname,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn null_io(&self) -> Result<()> {
        self.real.null_io()
    }

    fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        let arg_in = *mode;
        let res = self.real.persist_wal_mode(mode);
        let rc = match &res {
            None => ErrorCode::NotFound as i32,
            Some(r) => result_rc(r),
        };
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},PERSIST_WAL,{}) -> {}\n",
                self.info.name,
                self.fname,
                arg_in,
                format_rc(rc)
            ),
        );
        res
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        let res = self.real.powersafe_overwrite_mode(mode);
        let rc = match &res {
            None => ErrorCode::NotFound as i32,
            Some(r) => result_rc(r),
        };
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},POWERSAFE_OVERWRITE) -> {}\n",
                self.info.name,
                self.fname,
                format_rc(rc)
            ),
        );
        res
    }

    fn has_moved(&self) -> Result<bool> {
        let res = self.real.has_moved();
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},HAS_MOVED) -> {}\n",
                self.info.name,
                self.fname,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn vfs_name_stack(&self) -> Option<String> {
        let inner = self.real.vfs_name_stack()?;
        let out = format!("vfstrace.{}/{inner}", self.info.name);
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},VFSNAME) -> SQLITE_OK, {out}\n",
                self.info.name, self.fname
            ),
        );
        Some(out)
    }

    fn temp_filename(&self) -> Option<String> {
        self.real.temp_filename()
    }

    fn mmap_size(&self, new_limit: i64) -> Result<Option<i64>> {
        let res = self.real.mmap_size(new_limit);
        let rc = match &res {
            Ok(Some(_)) => ErrorCode::Ok as i32,
            Ok(None) => ErrorCode::NotFound as i32,
            Err(e) => e.extended_code,
        };
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},MMAP_SIZE,{}) -> {}\n",
                self.info.name,
                self.fname,
                new_limit,
                format_rc(rc)
            ),
        );
        res
    }

    fn set_chunk_size(&self, size: u32) -> Result<()> {
        let res = self.real.set_chunk_size(size);
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},CHUNK_SIZE,{}) -> {}\n",
                self.info.name,
                self.fname,
                size,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn file_control_int(&self, op: i32, arg: &mut i32) -> Option<Result<()>> {
        self.real.file_control_int(op, arg)
    }

    #[cfg(feature = "rbu-code")]
    fn file_control_rbu(&self, bridge: &Arc<crate::rbu_vfs::RbuVfsBridge>) -> Result<()> {
        self.real.file_control_rbu(bridge)
    }

    #[cfg(feature = "rbu-code")]
    fn file_control_rbucnt(&self, bridge: &Arc<crate::rbu_vfs::RbuVfsBridge>) -> Result<()> {
        self.real.file_control_rbucnt(bridge)
    }

    fn size_hint(&self, size: u64) -> Result<()> {
        let res = self.real.size_hint(size);
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},SIZE_HINT,{}) -> {}\n",
                self.info.name,
                self.fname,
                size,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn pragma_file_control(&self, name: &str, value: Option<&str>) -> Result<Option<String>> {
        if name.eq_ignore_ascii_case("vfstrace")
            && let Some(arg) = value
        {
            self.info.apply_pragma_filter(arg);
        }
        let res = self.real.pragma_file_control(name, value);
        let rc = match &res {
            Ok(Some(_)) => ErrorCode::Ok as i32,
            Ok(None) => ErrorCode::NotFound as i32,
            Err(e) => e.extended_code,
        };
        self.info.emit(
            VTR_FCTRL,
            &format!(
                "{}.xFileControl({},PRAGMA,[{},{}]) -> {}\n",
                self.info.name,
                self.fname,
                name,
                value.unwrap_or("(null)"),
                format_rc(rc)
            ),
        );
        res
    }

    fn io_methods_version(&self) -> i32 {
        self.real.io_methods_version()
    }

    fn supports_fetch(&self) -> bool {
        self.real.supports_fetch()
    }

    fn fetch(&self, offset: u64, amount: usize) -> Result<Option<FetchPage>> {
        let res = self.real.fetch(offset, amount);
        self.info.emit(
            VTR_FETCH,
            &format!(
                "{}.xFetch({},iOff={},nAmt={}) -> {}\n",
                self.info.name,
                self.fname,
                offset,
                amount,
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn unfetch_all(&self) -> Result<()> {
        self.real.unfetch_all()
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        self.real.open_wal_shm_with_options(options)
    }

    fn supports_wal_shm(&self) -> bool {
        self.real.supports_wal_shm()
    }

    fn device_characteristics(&self) -> u32 {
        let dc = self.real.device_characteristics();
        self.info.emit(
            VTR_DEVCHAR,
            &format!(
                "{}.xDeviceCharacteristics({}) -> 0x{dc:08x}\n",
                self.info.name, self.fname
            ),
        );
        dc
    }

    fn sector_size(&self) -> u32 {
        let sz = self.real.sector_size();
        self.info.emit(
            VTR_SECSZ,
            &format!(
                "{}.xSectorSize({}) -> {sz}\n",
                self.info.name, self.fname
            ),
        );
        sz
    }

    fn is_readonly(&self) -> bool {
        self.real.is_readonly()
    }

    #[cfg(feature = "filestat")]
    fn filestat(&self) -> Option<String> {
        self.real.filestat()
    }
}

impl Vfs for VfsTraceVfs {
    fn name(&self) -> &str {
        &self.info.name
    }

    fn is_sqlite_memdb(&self) -> bool {
        self.info.root.is_sqlite_memdb()
    }

    fn temporary_directory_writable(&self, path: &Path) -> bool {
        self.info.root.temporary_directory_writable(path)
    }

    fn lock_geometry(&self) -> LockGeometry {
        self.info.root.lock_geometry()
    }

    fn max_pathname(&self) -> usize {
        self.info.root.max_pathname()
    }

    fn open(&self, path: Option<&Path>, flags: OpenFlags) -> Result<Box<dyn VfsFile>> {
        let fname = file_tail(path);
        let res = self.info.root.open(path, flags);
        self.info.emit(
            VTR_OPEN,
            &format!(
                "{}.xOpen({},flags=0x{:x}) -> {}\n",
                self.info.name,
                fname,
                flags.0,
                format_rc(result_rc(&res))
            ),
        );
        let real = res?;
        Ok(Box::new(VfsTraceFile {
            info: Arc::clone(&self.info),
            fname,
            real,
        }))
    }

    fn delete(&self, path: &Path, sync_dir: bool) -> Result<()> {
        let res = self.info.root.delete(path, sync_dir);
        self.info.emit(
            VTR_DELETE,
            &format!(
                "{}.xDelete(\"{}\",{}) -> {}\n",
                self.info.name,
                path.display(),
                i32::from(sync_dir),
                format_rc(result_rc(&res))
            ),
        );
        res
    }

    fn exists(&self, path: &Path) -> Result<bool> {
        let res = self.info.root.exists(path);
        let out = i32::from(res.as_ref().copied().unwrap_or(false));
        self.info.emit(
            VTR_ACCESS,
            &format!(
                "{}.xAccess(\"{}\",0) -> {}, out={}\n",
                self.info.name,
                path.display(),
                format_rc(result_rc(&res)),
                out
            ),
        );
        res
    }

    fn full_pathname(&self, path: &Path) -> Result<PathBuf> {
        let res = self.info.root.full_pathname(path);
        let out = res
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        self.info.emit(
            VTR_FULLPATH,
            &format!(
                "{}.xFullPathname(\"{}\") -> {}, out=\"{}\"\n",
                self.info.name,
                path.display(),
                format_rc(result_rc(&res)),
                out
            ),
        );
        res
    }

    fn randomness(&self, buf: &mut [u8]) {
        self.info.emit(
            VTR_RAND,
            &format!("{}.xRandomness({})\n", self.info.name, buf.len()),
        );
        self.info.root.randomness(buf);
    }

    fn sleep(&self, microseconds: u64) {
        self.info.emit(
            VTR_SLEEP,
            &format!("{}.xSleep({})\n", self.info.name, microseconds),
        );
        self.info.root.sleep(microseconds);
    }

    fn current_time_int64(&self) -> i64 {
        let t = self.info.root.current_time_int64();
        self.info.emit(
            VTR_CURTIME,
            &format!("{}.xCurrentTimeInt64() -> {t}\n", self.info.name),
        );
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    #[test]
    fn vfstrace_logs_calls_and_respects_pragma_filter() {
        let log = Arc::new(Mutex::new(String::new()));
        let sink_log = Arc::clone(&log);
        let out: VfsTraceOut = Arc::new(move |s| {
            sink_log.lock().unwrap().push_str(s);
        });
        let root: Arc<dyn Vfs> = Arc::new(crate::MemoryVfs::new());
        let trace = VfsTraceVfs::new("trace", root, out);

        let mut f = trace
            .open(Some(Path::new("demo.db")), OpenFlags::READWRITE | OpenFlags::CREATE)
            .unwrap();
        f.write_at(b"abcd", 0).unwrap();
        let mut buf = [0u8; 4];
        assert_eq!(f.read_at(&mut buf, 0).unwrap(), 4);
        assert_eq!(&buf, b"abcd");

        // PRAGMA vfstrace('-all, +Lock,Unlock') silences writes/reads while logging locks
        let _ = f.pragma_file_control("vfstrace", Some("-all, +Lock,Unlock"));
        log.lock().unwrap().clear();
        f.write_at(b"efgh", 4).unwrap();
        f.lock(LockLevel::Shared).unwrap();
        f.unlock(LockLevel::NoLock).unwrap();
        let filtered = log.lock().unwrap().clone();
        assert!(!filtered.contains("xWrite"), "xWrite must be filtered out: {filtered}");
        assert!(filtered.contains("trace.xLock(demo.db,SHARED) -> SQLITE_OK"));
        assert!(filtered.contains("trace.xUnlock(demo.db,NONE) -> SQLITE_OK"));

        f.close().unwrap();
    }
}
