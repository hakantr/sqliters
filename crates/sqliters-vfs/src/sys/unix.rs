//! Unix/POSIX FFI boundary for advisory byte-range locking (`fcntl`), memory-mapped
//! WAL-index views (`mmap`/`munmap`), component-by-component pathname/symlink resolution
//! (`unixFullPathname`), durability (`fsync`/`fdatasync`), and explicit close error reporting.
#![allow(unsafe_code)]

#[cfg(not(all(
    target_pointer_width = "64",
    target_has_atomic = "16",
    target_has_atomic = "32"
)))]
compile_error!(
    "sqliters-vfs Unix sys backend requires 64-bit pointer width and native 16/32-bit atomics"
);

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
compile_error!(
    "sqliters-vfs Unix sys backend is currently verified only on 64-bit Linux and macOS"
);

use std::ffi::{CString, OsStr, OsString, c_char};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::os::fd::{AsRawFd, IntoRawFd, RawFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering, fence};
use std::sync::{Arc, Mutex, OnceLock};

use sqliters_types::{ErrorCode, Result, SqliteError, extended};

use super::syscall::{self, Sys};

const SEEK_SET: i16 = 0;

/// `O_NOFOLLOW` of `open(2)` (C passes it on every open in `unixOpen` and for the `-shm` file):
/// the final path component must not be a symbolic link. `0` on targets whose value is not
/// listed here (the flag is then not applied; the explicit symlink checks still run).
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "x86_64",
        target_arch = "x86",
        target_arch = "riscv64",
        target_arch = "s390x",
        target_arch = "loongarch64"
    )
))]
pub(crate) const O_NOFOLLOW: i32 = 0o400_000;
#[cfg(all(
    target_os = "linux",
    any(
        target_arch = "aarch64",
        target_arch = "arm",
        target_arch = "powerpc64"
    )
))]
pub(crate) const O_NOFOLLOW: i32 = 0o100_000;
#[cfg(target_os = "macos")]
pub(crate) const O_NOFOLLOW: i32 = 0x0100;
#[cfg(not(any(
    all(
        target_os = "linux",
        any(
            target_arch = "x86_64",
            target_arch = "x86",
            target_arch = "riscv64",
            target_arch = "s390x",
            target_arch = "loongarch64",
            target_arch = "aarch64",
            target_arch = "arm",
            target_arch = "powerpc64"
        )
    ),
    target_os = "macos"
)))]
pub(crate) const O_NOFOLLOW: i32 = 0;

/// Selects the first usable directory in the Unix temporary-file search.
fn temp_file_dir() -> Option<PathBuf> {
    crate::temporary_directory()
        .map(std::ffi::OsString::from)
        .into_iter()
        .chain(std::env::var_os("SQLITE_TMPDIR"))
        .chain(std::env::var_os("TMPDIR"))
        .map(PathBuf::from)
        .chain(["/var/tmp", "/usr/tmp", "/tmp", "."].map(PathBuf::from))
        .find(|dir| temporary_directory_writable(dir))
}

pub(crate) fn temporary_directory_writable(path: &Path) -> bool {
    const W_OK: i32 = 2;
    const X_OK: i32 = 1;
    path.is_dir() && path_access(path, W_OK | X_OK)
}

fn path_access(path: &Path, mode: i32) -> bool {
    CString::new(path.as_os_str().as_bytes()).is_ok_and(|path| {
        // SAFETY: path is a valid NUL-terminated string for this access(2) call.
        unsafe { access(path.as_ptr(), mode) == 0 }
    })
}

/// `unixGetTempname` allows one NUL for the filename and a second for the VFS.
fn named_temp_path(directory: &Path) -> Result<PathBuf> {
    for _ in 0..11 {
        let mut random = [0; 8];
        // unixGetTempname(): sqlite3_randomness(sizeof(r), &r)
        crate::prng::randomness(&mut random);
        let mut name = directory.as_os_str().to_os_string();
        name.push("/etilqs_");
        name.push(format!("{:x}", u64::from_ne_bytes(random)));
        if name.as_bytes().len() > MAX_PATHNAME - 2 {
            break;
        }
        let path = PathBuf::from(name);
        const F_OK: i32 = 0;
        if !path_access(&path, F_OK) {
            return Ok(path);
        }
    }
    Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()))
}

/// `unixGetTempname()`: a name for a temporary file in the first usable temporary directory
/// (SQLITE_IOERR_GETTEMPPATH when there is none).
pub(crate) fn unix_get_tempname() -> Result<PathBuf> {
    let Some(dir) = temp_file_dir() else {
        return Err(SqliteError::new(ErrorCode::IoErr, ErrorCode::IoErr.as_str()));
    };
    named_temp_path(&dir)
}

/// `unixOpen` first tries an unnamed inode, then constructs its named fallback.
pub(crate) fn open_anonymous_temp() -> Result<(PathBuf, Option<File>)> {
    #[cfg(target_os = "linux")]
    if let Some(dir) = temp_file_dir()
        && let Some(file) = open_unnamed_temp(&dir)
    {
        return Ok((dir, Some(file)));
    }
    let directory = temp_file_dir().ok_or_else(|| {
        SqliteError::with_extended(extended::SQLITE_IOERR_GETTEMPPATH, "disk I/O error")
    })?;
    Ok((named_temp_path(&directory)?, None))
}

/// `unixOpen` first tries an unnamed inode for disposable temporary files.
#[cfg(target_os = "linux")]
fn open_unnamed_temp(directory: &Path) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt;

    if O_NOFOLLOW == 0 {
        return None;
    }
    // In the Linux flag layouts listed above, O_DIRECTORY is directly below
    // O_NOFOLLOW. O_TMPFILE combines it with the common __O_TMPFILE bit.
    let tmpfile = 0o20_000_000 | (O_NOFOLLOW >> 1);
    const O_EXCL: i32 = 0o200;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(tmpfile | O_EXCL)
        .open(directory)
        .ok()?;
    apply_created_file_mode(&file, 0o600, None);
    Some(file)
}

/// `SQLITE_DEFAULT_FILE_PERMISSIONS` (`os_unix.c`): permission bits requested for a new
/// database file (the process umask still applies).
pub(crate) const DEFAULT_FILE_PERMISSIONS: u32 = 0o644;

/// `findCreateFileMode` (`os_unix.c`): the permission bits a file about to be created must
/// get, and the owner it should get. A rollback journal or WAL file takes the mode and owner
/// of its database file (found by cutting the name at its last `-`); a delete-on-close file
/// gets 0600; a main database opened with a `modeof=` URI parameter takes the mode and owner of
/// that file; any other file gets the default (`None`).
pub(crate) fn find_create_file_mode(
    path: &Path,
    is_journal_or_wal: bool,
    delete_on_close: bool,
    modeof: Option<&str>,
) -> Option<(u32, Option<(u32, u32)>)> {
    use std::os::unix::fs::MetadataExt;
    if is_journal_or_wal {
        let bytes = path.as_os_str().as_bytes();
        let (db_bytes, _) = bytes.rsplit_once(|&b| b == b'-')?;
        let db_path = Path::new(OsStr::from_bytes(db_bytes));
        let meta = fs::metadata(db_path).ok()?;
        return Some((meta.mode() & 0o777, Some((meta.uid(), meta.gid()))));
    }
    if delete_on_close {
        return Some((0o600, None));
    }
    // "else if( flags & SQLITE_OPEN_URI ){ ... z = sqlite3_uri_parameter(zPath, "modeof");
    //  if( z ){ (void)getFileMode(z, pMode, pUid, pGid); } }": a main database opened by a URI
    // takes the mode and owner of the file named by `modeof=`; a name that cannot be read is
    // ignored, not an error (trunk a3d05a5).
    let meta = fs::metadata(crate::rebase_relative(Path::new(modeof?))).ok()?;
    Some((meta.mode() & 0o777, Some((meta.uid(), meta.gid()))))
}

/// The tail of `robust_open` plus `robustFchown`: a file that was just created empty with an
/// explicit mode gets exactly that mode (the umask may have removed bits), and a journal or WAL
/// file gets the owner of its database (which only succeeds for a privileged process, as in C).
pub(crate) fn apply_created_file_mode(file: &File, mode: u32, owner: Option<(u32, u32)>) {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let Ok(meta) = file.metadata() else {
        return;
    };
    if meta.len() == 0 && (meta.mode() & 0o777) != mode {
        let _ = file.set_permissions(fs::Permissions::from_mode(mode));
    }
    if let Some((uid, gid)) = owner
        && (meta.uid() != uid || meta.gid() != gid)
    {
        let _ = std::os::unix::fs::fchown(file, Some(uid), Some(gid));
    }
}

/// Maximum pathname length for the Unix VFS (`MAX_PATHNAME` in `sqlite/src/os_unix.c:180`).
pub(crate) const MAX_PATHNAME: usize = 512;

/// Maximum symlink expansions allowed during pathname resolution (`SQLITE_MAX_SYMLINK` in `sqlite/src/os.h:46`).
pub(crate) const SQLITE_MAX_SYMLINK: usize = 200;

/// Byte offset of the Deadman Switch lock in `-shm` (`UNIX_SHM_DMS` in `sqlite/src/os_unix.c:4674`).
pub(crate) const UNIX_SHM_DMS: i64 = 128;

/// Base byte offset of `WalCkptInfo.aLock[0..8]` in `-shm` (`UNIX_SHM_BASE` in `sqlite/src/os_unix.c:4673`).
pub(crate) const UNIX_SHM_BASE: i64 = 120;

const WAL_LOCK_BYTES_START: usize = 120;
const WAL_LOCK_BYTES_END: usize = 128;
const SHM_LOGICAL_REGION_BYTES: usize = 32_768;

#[cfg(target_os = "linux")]
mod platform {
    pub(crate) const F_RDLCK: i16 = 0;
    pub(crate) const F_WRLCK: i16 = 1;
    pub(crate) const F_UNLCK: i16 = 2;
    pub(crate) const F_GETLK: i32 = 5;
    pub(crate) const F_SETLK: i32 = 6;
    #[cfg(feature = "setlk-timeout")]
    pub(crate) const F_SETLKW: i32 = 7;

    pub(crate) const EINTR: i32 = 4;
    pub(crate) const ENOSPC: i32 = 28;

    pub(crate) const PROT_READ: i32 = 0x01;
    pub(crate) const PROT_WRITE: i32 = 0x02;
    pub(crate) const MAP_SHARED: i32 = 0x01;
    pub(crate) const SC_PAGESIZE: i32 = 30;

    /// Linux `<bits/fcntl.h>` 64-bit `struct flock`.
    #[repr(C)]
    pub(crate) struct PosixFlock {
        pub(crate) l_type: i16,
        pub(crate) l_whence: i16,
        pub(crate) l_start: i64,
        pub(crate) l_len: i64,
        pub(crate) l_pid: i32,
    }

    impl PosixFlock {
        #[inline]
        pub(crate) const fn new(l_type: i16, l_whence: i16, l_start: i64, l_len: i64) -> Self {
            Self {
                l_type,
                l_whence,
                l_start,
                l_len,
                l_pid: 0,
            }
        }
    }
}

#[cfg(target_os = "macos")]
use super::macos as platform;

use platform::{
    EINTR, ENOSPC, F_GETLK, F_SETLK, MAP_SHARED, PROT_READ, PROT_WRITE, PosixFlock,
    SC_PAGESIZE,
};
#[cfg(feature = "setlk-timeout")]
use platform::F_SETLKW;
pub(crate) use platform::{F_RDLCK, F_UNLCK, F_WRLCK};

const MAP_FAILED_ADDR: usize = usize::MAX;

#[cfg(target_os = "linux")]
#[repr(C, align(8))]
struct LinuxStatfsBuf([usize; 32]);

#[cfg(target_os = "linux")]
#[repr(C)]
struct ProcessIoVec {
    base: *mut core::ffi::c_void,
    len: usize,
}

// SAFETY: Standard POSIX/Linux libc C ABI declarations for file locking, ftruncate, fsync,
// mmap/munmap, sysconf, fstatfs, access, and process_vm_readv; every call site validates
// descriptors, pointer alignment, and buffer bounds.
unsafe extern "C" {
    #[cfg(target_os = "linux")]
    fn getpid() -> i32;
    #[cfg(target_os = "linux")]
    fn process_vm_readv(
        pid: i32,
        local: *const ProcessIoVec,
        local_count: usize,
        remote: *const ProcessIoVec,
        remote_count: usize,
        flags: usize,
    ) -> isize;
    fn access(path: *const c_char, mode: i32) -> i32;
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn ftruncate(fd: i32, length: i64) -> i32;
    fn close(fd: i32) -> i32;
    fn fsync(fd: i32) -> i32;
    fn pwritev(fd: i32, iov: *const ProcessIoVec, iovcnt: i32, offset: i64) -> isize;
    #[cfg(target_os = "linux")]
    fn fdatasync(fd: i32) -> i32;
    fn mmap(
        addr: *mut core::ffi::c_void,
        length: usize,
        prot: i32,
        flags: i32,
        fd: i32,
        offset: i64,
    ) -> *mut core::ffi::c_void;
    fn munmap(addr: *mut core::ffi::c_void, length: usize) -> i32;
    fn sysconf(name: i32) -> isize;
    #[cfg(target_os = "linux")]
    fn fstatfs(fd: i32, buf: *mut LinuxStatfsBuf) -> i32;
}

/// `robust_open()` (`os_unix.c:830-880`): "Invoke open(). Do so multiple times, until it either
/// succeeds or fails for some reason other than EINTR."
pub(crate) fn robust_open(opts: &std::fs::OpenOptions, path: &Path, has_mode: bool) -> std::io::Result<File> {
    loop {
        // fd = osOpen(z, f|O_CLOEXEC, m2)
        let res = match syscall::fails(Sys::Open) {
            Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
            None => opts.open(path),
        };
        match res {
            Err(ref e) if e.raw_os_error() == Some(EINTR) => continue,
            Ok(f) => {
                // robust_open() (os_unix.c:861-868): "if( m!=0 ){ if( osFstat(fd, &statbuf)==0 &&
                // ..." is one more fstat() for an open with a creation mode (a journal, WAL,
                // temp file, `modeof` database or -shm; a plain main database has m==0, as has
                // a directory); its failure is ignored.
                if has_mode {
                    let _ = syscall::fails(Sys::Fstat);
                }
                return Ok(f);
            }
            other => return other,
        }
    }
}

/// `osMkdir(zLockFile, 0777)` of `dotlockLock()`.
pub(crate) fn dotlock_mkdir(path: &Path) -> std::io::Result<()> {
    match syscall::fails(Sys::Mkdir) {
        Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
        None => {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o777).create(path)
        }
    }
}

/// `osRmdir(zLockFile)` of `dotlockUnlock()`.
pub(crate) fn dotlock_rmdir(path: &Path) -> std::io::Result<()> {
    match syscall::fails(Sys::Rmdir) {
        Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
        None => fs::remove_dir(path),
    }
}

/// `osAccess(zPath, 0)==0` (`F_OK`).
pub(crate) fn access_exists(path: &Path) -> bool {
    match syscall::fails(Sys::Access) {
        Some(_) => false,
        None => path_access(path, 0),
    }
}

/// `osFstat(fd, &buf)` of a file that is open: the metadata, or the failure (`errno`).
pub(crate) fn fstat(file: &File) -> std::io::Result<fs::Metadata> {
    match syscall::fails(Sys::Fstat) {
        Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
        None => file.metadata(),
    }
}

/// `verifyDbFile()` (os_unix.c:1646): "rc = osFstat(pFile->h, &buf)"; a failure only logs a
/// warning, but it counts as a system call a test can make fail.
pub(crate) fn verify_db_file_fstat() {
    let _ = syscall::fails(Sys::Fstat);
}

/// An `osFstat()` of an open descriptor whose failure the caller reports: whether a test made
/// it fail.
pub(crate) fn verify_db_file_fstat_fails() -> bool {
    syscall::fails(Sys::Fstat).is_some()
}

/// Applies a non-blocking POSIX advisory byte-range lock (`F_SETLK`) on `fd`.
pub(crate) fn set_posix_lock(
    fd: RawFd,
    l_type: i16,
    l_start: i64,
    l_len: i64,
    fallback_ioerr: i32,
) -> Result<()> {
    if l_start < 0 || l_len < 0 {
        return Err(SqliteError::misuse("negative POSIX lock offset or length"));
    }
    let mut fl = PosixFlock::new(l_type, SEEK_SET, l_start, l_len);
    // osFcntl(h, F_SETLK, pLock): an installed override may fail the call
    let injected = syscall::fails(Sys::Fcntl);
    // SAFETY: `fl` is a stack-owned, fully initialized, naturally aligned `#[repr(C)]`
    // `PosixFlock` valid for read/write for the duration of this `fcntl(F_SETLK)` call;
    // `fd` is an open file descriptor kept alive by the caller; `F_SETLK` is non-blocking
    // and safe across Rust threads and cross-process C SQLite 3.54.1 advisory locks; on
    // error no memory ownership changes.
    let rc = if injected.is_some() { -1 } else { unsafe { fcntl(fd, F_SETLK, &mut fl as *mut PosixFlock) } };
    if rc == 0 {
        return Ok(());
    }
    let err = injected.map_or_else(std::io::Error::last_os_error, std::io::Error::from_raw_os_error);
    // sqliteErrorFromPosixError() (os_unix.c:1026-1048): EACCES, EAGAIN, ETIMEDOUT, EBUSY,
    // EINTR and ENOLCK are SQLITE_BUSY, EPERM is SQLITE_PERM, anything else is the I/O
    // error code of the caller. unixLock() does not retry an EINTR.
    Err(match err.raw_os_error() {
        Some(13 | 11 | 110 | 16 | 4 | 37) => SqliteError::new(ErrorCode::Busy, "database is locked"),
        Some(1) => SqliteError::new(ErrorCode::Perm, "access permission denied"),
        _ => SqliteError::with_extended(fallback_ioerr, ErrorCode::IoErr.as_str()),
    })
}

/// Applies a blocking POSIX advisory byte-range lock (`F_SETLKW`, `os_unix.c:1829`) on `fd`,
/// used when `SQLITE_SETLK_BLOCK_ON_CONNECT` (`bBlockOnConnect`) is active for a SHARED lock.
#[cfg(feature = "setlk-timeout")]
pub(crate) fn set_posix_lock_blocking(
    fd: RawFd,
    l_type: i16,
    l_start: i64,
    l_len: i64,
    fallback_ioerr: i32,
) -> Result<()> {
    if l_start < 0 || l_len < 0 {
        return Err(SqliteError::misuse("negative POSIX lock offset or length"));
    }
    loop {
        let mut fl = PosixFlock::new(l_type, SEEK_SET, l_start, l_len);
        let injected = syscall::fails(Sys::Fcntl);
        // SAFETY: `fl` is a stack-owned, fully initialized, naturally aligned `#[repr(C)]`
        // `PosixFlock` valid for read/write for the duration of this `fcntl(F_SETLKW)` call;
        // `fd` is an open file descriptor kept alive by the caller; `F_SETLKW` blocks until
        // the advisory lock is acquired or interrupted by a signal (`EINTR` is retried).
        let rc = if injected.is_some() {
            -1
        } else {
            unsafe { fcntl(fd, F_SETLKW, &mut fl as *mut PosixFlock) }
        };
        if rc == 0 {
            return Ok(());
        }
        let err = injected.map_or_else(std::io::Error::last_os_error, std::io::Error::from_raw_os_error);
        if err.raw_os_error() == Some(EINTR) {
            continue;
        }
        return Err(match err.raw_os_error() {
            Some(13 | 11 | 110 | 16 | 37) => SqliteError::new(ErrorCode::Busy, "database is locked"),
            Some(1) => SqliteError::new(ErrorCode::Perm, "access permission denied"),
            _ => SqliteError::with_extended(fallback_ioerr, ErrorCode::IoErr.as_str()),
        });
    }
}

/// `osSetPosixAdvisoryLock()` (`os_unix.c:1739-1781`, `SQLITE_ENABLE_SETLK_TIMEOUT=1`):
/// when `timeout_ms == 0`, performs a single non-blocking `F_SETLK` returning `SQLITE_BUSY`;
/// when `timeout_ms > 0`, retries `F_SETLK` once per millisecond up to `timeout_ms` ms and
/// returns `SQLITE_BUSY_TIMEOUT` (`os_unix.c:4774`) if the lock still cannot be acquired.
#[cfg(feature = "setlk-timeout")]
pub(crate) fn set_posix_lock_timeout(
    fd: RawFd,
    l_type: i16,
    l_start: i64,
    l_len: i64,
    timeout_ms: u32,
    fallback_ioerr: i32,
) -> Result<()> {
    if timeout_ms == 0 || l_type == F_UNLCK {
        return set_posix_lock(fd, l_type, l_start, l_len, fallback_ioerr);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(u64::from(timeout_ms));
    loop {
        match set_posix_lock(fd, l_type, l_start, l_len, fallback_ioerr) {
            Ok(()) => return Ok(()),
            Err(e) if e.code == ErrorCode::Busy => {
                if std::time::Instant::now() >= deadline {
                    return Err(SqliteError::with_extended(
                        extended::SQLITE_BUSY_TIMEOUT,
                        "database is locked",
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            Err(e) => return Err(e),
        }
    }
}

/// Queries POSIX advisory byte-range lock state (`F_GETLK`) on `[l_start, l_start + l_len)`,
/// returning the conflicting `l_type` (`F_UNLCK`, `F_RDLCK`, or `F_WRLCK`).
///
/// Following `unixLockSharedMemory` and `unixCheckReservedLock` in `sqlite/src/os_unix.c`,
/// probes with `F_WRLCK` so BOTH foreign `F_RDLCK` and foreign `F_WRLCK` holders are reported!
pub(crate) fn get_posix_lock_type(
    fd: RawFd,
    l_start: i64,
    l_len: i64,
    fallback_ioerr: i32,
) -> Result<i16> {
    if l_start < 0 || l_len <= 0 {
        return Err(SqliteError::misuse("invalid F_GETLK byte range"));
    }
    let mut fl = PosixFlock::new(F_WRLCK, SEEK_SET, l_start, l_len);
    // osFcntl(h, F_GETLK, &lock): an installed override may fail the call
    let injected = syscall::fails(Sys::Fcntl);
    // SAFETY: `fl` is a stack-owned, fully initialized, naturally aligned `#[repr(C)]`
    // `PosixFlock` valid for kernel read/write during `fcntl(F_GETLK)`; `fd` is a valid
    // open file descriptor kept alive by the caller; `F_GETLK` does not mutate file state
    // or block and is safe concurrently with C SQLite processes.
    let rc = if injected.is_some() { -1 } else { unsafe { fcntl(fd, F_GETLK, &mut fl as *mut PosixFlock) } };
    if rc == 0 {
        return Ok(fl.l_type);
    }
    let err = injected.map_or_else(std::io::Error::last_os_error, std::io::Error::from_raw_os_error);
    // unixCheckReservedLock(): "if( osFcntl(pFile->h, F_GETLK, &lock) ){ rc =
    // SQLITE_IOERR_CHECKRESERVEDLOCK; storeLastErrno(pFile, errno); }" - no EINTR retry
    crate::store_last_errno(&err);
    Err(SqliteError::with_extended(fallback_ioerr, ErrorCode::IoErr.as_str()))
}

/// Checks whether another process holds a lock on `reserved_byte_offset`.
pub(crate) fn check_reserved_lock(fd: RawFd, reserved_byte_offset: u64) -> Result<bool> {
    let offset = i64::try_from(reserved_byte_offset)
        .map_err(|_| SqliteError::misuse("reserved_byte_offset overflows i64"))?;
    let l_type = get_posix_lock_type(fd, offset, 1, extended::SQLITE_IOERR_CHECKRESERVEDLOCK)?;
    Ok(l_type != F_UNLCK)
}

/// Reads from `file` at `offset` until `buf` is filled or EOF is reached, zero-filling any
/// unread tail (`unixRead` in `sqlite/src/os_unix.c`).
pub(crate) fn pread_until_eof(file: &File, buf: &mut [u8], offset: u64) -> Result<usize> {
    let mut total = 0usize;
    while total < buf.len() {
        let cur_off = offset.checked_add(total as u64).ok_or_else(|| {
            SqliteError::with_extended(extended::SQLITE_IOERR_READ, "read offset overflow")
        })?;
        // osPread64(id->h, pBuf, cnt, offset)
        let got = match syscall::fails(Sys::Pread64) {
            Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
            None => file.read_at(&mut buf[total..], cur_off),
        };
        match got {
            Ok(0) => break,
            Ok(n) => total += n,
            Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                crate::store_last_errno(&e);
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_READ,
                    ErrorCode::IoErr.as_str(),
                ));
            }
        }
    }
    if total < buf.len() {
        buf[total..].fill(0);
    }
    Ok(total)
}

/// Writes all of `buf` at `offset` (`seekAndWriteFd` in `sqlite/src/os_unix.c`), looping across
/// partial writes and `EINTR`, translating `ENOSPC` to `SQLITE_FULL`, and reporting persistent
/// write errors with `ioerr_code` (e.g. `SQLITE_IOERR_WRITE` or `SQLITE_IOERR_SHMSIZE`).
pub(crate) fn pwrite_all(file: &File, buf: &[u8], offset: u64, ioerr_code: i32) -> Result<()> {
    let mut written = 0usize;
    while written < buf.len() {
        let cur_off = offset
            .checked_add(written as u64)
            .ok_or_else(|| SqliteError::with_extended(ioerr_code, "write offset overflow"))?;
        // osPwrite64(fd, pBuf, nBuf, iOff)
        let put = match syscall::fails(Sys::Pwrite64) {
            Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
            None => file.write_at(&buf[written..], cur_off),
        };
        match put {
            Ok(0) => {
                return Err(SqliteError::with_extended(
                    ioerr_code,
                    "pwrite returned 0 bytes written",
                ));
            }
            Ok(n) => written += n,
            Err(ref e) if e.kind() == ErrorKind::Interrupted => continue,
            Err(e) => {
                if e.raw_os_error() == Some(ENOSPC) {
                    return Err(SqliteError::new(ErrorCode::Full, ErrorCode::Full.as_str()));
                }
                return Err(SqliteError::with_extended(ioerr_code, ErrorCode::IoErr.as_str()));
            }
        }
    }
    Ok(())
}

/// Writes multiple contiguous slices starting at `offset` using POSIX `pwritev(2)` to
/// collapse multi-frame WAL appends into a single kernel syscall, handling partial writes,
/// `EINTR`, `ENOSPC` -> `SQLITE_FULL`, and `Sys::Pwrite64` fault injection.
pub(crate) fn pwritev_all(
    file: &File,
    bufs: &[&[u8]],
    offset: u64,
    ioerr_code: i32,
) -> Result<()> {
    if bufs.is_empty() {
        return Ok(());
    }
    if bufs.len() == 1 {
        return pwrite_all(file, bufs[0], offset, ioerr_code);
    }
    const MAX_IOV: usize = 512;
    let fd = file.as_raw_fd();
    let mut cur_off = offset;
    let mut idx = 0usize;
    let mut iov_buf: Vec<ProcessIoVec> = Vec::with_capacity(bufs.len().min(MAX_IOV));
    while idx < bufs.len() {
        let chunk_end = (idx + MAX_IOV).min(bufs.len());
        let mut sub_idx = idx;
        let mut sub_off = 0usize;
        while sub_idx < chunk_end {
            if bufs[sub_idx].len() <= sub_off {
                sub_idx += 1;
                sub_off = 0;
                continue;
            }
            if let Some(errno) = syscall::fails(Sys::Pwrite64) {
                return if errno == ENOSPC {
                    Err(SqliteError::new(ErrorCode::Full, ErrorCode::Full.as_str()))
                } else {
                    Err(SqliteError::with_extended(ioerr_code, ErrorCode::IoErr.as_str()))
                };
            }
            let off_i64 = i64::try_from(cur_off)
                .map_err(|_| SqliteError::with_extended(ioerr_code, "write offset overflow"))?;
            iov_buf.clear();
            let first = &bufs[sub_idx][sub_off..];
            iov_buf.push(ProcessIoVec {
                base: first.as_ptr() as *mut core::ffi::c_void,
                len: first.len(),
            });
            for b in &bufs[sub_idx + 1..chunk_end] {
                if !b.is_empty() {
                    iov_buf.push(ProcessIoVec {
                        base: b.as_ptr() as *mut core::ffi::c_void,
                        len: b.len(),
                    });
                }
            }
            // SAFETY: `fd` is an open writable file descriptor owned by `file`, `iov_buf`
            // points to valid immutable slice memory for the duration of this call, and
            // `iov_buf.len() <= MAX_IOV <= IOV_MAX` (1024 on Linux/POSIX). `pwritev` only
            // reads from the provided `iovec` buffers and never mutates them.
            let rc = unsafe { pwritev(fd, iov_buf.as_ptr(), iov_buf.len() as i32, off_i64) };
            if rc < 0 {
                let err = std::io::Error::last_os_error();
                if err.kind() == ErrorKind::Interrupted {
                    continue;
                }
                if err.raw_os_error() == Some(ENOSPC) {
                    return Err(SqliteError::new(ErrorCode::Full, ErrorCode::Full.as_str()));
                }
                return Err(SqliteError::with_extended(ioerr_code, ErrorCode::IoErr.as_str()));
            }
            if rc == 0 {
                return Err(SqliteError::with_extended(
                    ioerr_code,
                    "pwritev returned 0 bytes written",
                ));
            }
            let mut adv = rc as usize;
            cur_off = cur_off
                .checked_add(adv as u64)
                .ok_or_else(|| SqliteError::with_extended(ioerr_code, "write offset overflow"))?;
            while adv > 0 && sub_idx < chunk_end {
                let rem = bufs[sub_idx].len() - sub_off;
                if adv >= rem {
                    adv -= rem;
                    sub_idx += 1;
                    sub_off = 0;
                } else {
                    sub_off += adv;
                    adv = 0;
                }
            }
        }
        idx = chunk_end;
    }
    Ok(())
}

/// Resizes `fd` to `size` bytes via `ftruncate`, retrying `EINTR` and mapping `ENOSPC` to `SQLITE_FULL`.
pub(crate) fn ftruncate_fd(fd: RawFd, size: u64, ioerr_code: i32) -> Result<()> {
    let len = i64::try_from(size)
        .map_err(|_| SqliteError::with_extended(ioerr_code, "ftruncate length overflows i64"))?;
    loop {
        // robust_ftruncate(): "do{ rc = osFtruncate(h,sz); }while( rc<0 && errno==EINTR );"
        let injected = syscall::fails(Sys::Ftruncate);
        // SAFETY: `fd` is a valid open writable file descriptor borrowed from the caller, and
        // `len >= 0` was validated via `i64::try_from`; `ftruncate` touches no user pointers,
        // is safe across threads when coordinated by SQLite/DMS locks, and safely retries `EINTR`.
        let rc = if injected.is_some() { -1 } else { unsafe { ftruncate(fd, len) } };
        if rc == 0 {
            return Ok(());
        }
        let err = injected.map_or_else(std::io::Error::last_os_error, std::io::Error::from_raw_os_error);
        match err.raw_os_error() {
            Some(e) if e == EINTR => continue,
            Some(e) if e == ENOSPC => {
                return Err(SqliteError::new(ErrorCode::Full, ErrorCode::Full.as_str()));
            }
            _ => return Err(SqliteError::with_extended(ioerr_code, ErrorCode::IoErr.as_str())),
        }
    }
}

/// `-DSQLITE_NO_SYNC=1` (main.mk:1865: the reference testfixture is built with it): `full_fsync()`
/// "is a no-op. But go ahead and call fstat() to validate the file descriptor as we need a
/// method to provoke a failure during coverage testing" (os_unix.c:3826-3832).
static NO_SYNC: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Selects the `SQLITE_NO_SYNC` behaviour of `full_fsync()` for the process (a compile option in C).
pub fn set_no_sync(on: bool) {
    NO_SYNC.store(on, std::sync::atomic::Ordering::Relaxed);
}

/// `rc = osFstat(fd, &buf)` of `full_fsync()` under `SQLITE_NO_SYNC`.
fn no_sync_fstat(file: &File) -> std::io::Result<()> {
    fstat(file).map(|_| ())
}

/// Flushes `file` to persistent storage (`unixSync` / `full_fsync` in `sqlite/src/os_unix.c`).
pub(crate) fn sync_fd(file: &File, full: bool, data_only: bool) -> Result<()> {
    if NO_SYNC.load(std::sync::atomic::Ordering::Relaxed) {
        return no_sync_fstat(file).map_err(|_| {
            SqliteError::with_extended(extended::SQLITE_IOERR_FSYNC, ErrorCode::IoErr.as_str())
        });
    }
    let fd = file.as_raw_fd();
    #[cfg(target_os = "macos")]
    {
        return platform::sync_fd_macos(fd, full, data_only);
    }
    #[cfg(target_os = "linux")]
    {
        let _ = full;
        loop {
            // SAFETY: `fd` is a valid open file descriptor borrowed from `file` for the duration
            // of this syscall; `fdatasync` and `fsync` touch no user-space memory, are thread-
            // and process-safe, and safely retry `EINTR`.
            let rc = unsafe { if data_only { fdatasync(fd) } else { fsync(fd) } };
            if rc == 0 {
                return Ok(());
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(EINTR) {
                continue;
            }
            return Err(SqliteError::with_extended(
                extended::SQLITE_IOERR_FSYNC,
                ErrorCode::IoErr.as_str(),
            ));
        }
    }
}

/// Flushes a parent directory entry after file creation or deletion (`unixSync` / `unixDelete`
/// in `sqlite/src/os_unix.c`).
pub(crate) fn sync_directory(dir_path: &Path) -> Result<()> {
    // openDirectory() opens through robust_open() -> osOpen(): a call a test can make fail
    let opened = match syscall::fails(Sys::Open) {
        Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
        None => File::open(dir_path),
    };
    let dir = match opened {
        Ok(d) => d,
        // `osOpenDirectory` fails with SQLITE_CANTOPEN whatever the errno (ENOENT, EACCES,
        // EMFILE ...), which unixSync and unixDelete both treat as benign (`os_unix.c`
        // 3945-3952, 6859-6868); a real `fsync` error is SQLITE_IOERR_DIR_FSYNC.
        Err(_) => return Ok(()),
    };
    let fd = dir.as_raw_fd();
    if NO_SYNC.load(std::sync::atomic::Ordering::Relaxed) {
        // unixSync: "full_fsync(dirfd, 0, 0);" (its result is ignored), robust_close()
        let _ = no_sync_fstat(&dir);
        return close_file_fd(dir).map_err(|e| SqliteError::with_extended(extended::SQLITE_IOERR_DIR_CLOSE, e.message));
    }
    let sync_res = loop {
        // SAFETY: `fd` is a valid open directory descriptor owned by `dir`; `fsync` touches no
        // user memory, is thread-safe, and safely retries `EINTR`.
        let rc = unsafe { fsync(fd) };
        if rc == 0 {
            break Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() == Some(EINTR) {
            continue;
        }
        break Err(SqliteError::with_extended(
            extended::SQLITE_IOERR_DIR_FSYNC,
            ErrorCode::IoErr.as_str(),
        ));
    };
    let close_res = close_file_fd(dir);
    sync_res?;
    if let Err(e) = close_res {
        return Err(SqliteError::with_extended(
            extended::SQLITE_IOERR_DIR_CLOSE,
            e.message,
        ));
    }
    Ok(())
}

/// Explicitly closes `file` and surfaces any OS close error (`SQLITE_IOERR_CLOSE`), never
/// retrying `close()` on `EINTR` (since Linux and Darwin deallocate the FD table entry before
/// returning `EINTR`, so retrying could close a concurrently opened descriptor).
pub(crate) fn close_file_fd(file: File) -> Result<()> {
    let fd = file.into_raw_fd();
    // SAFETY: `into_raw_fd()` transferred unique ownership of the open OS file descriptor `fd`
    // out of `File` without running `Drop`. We invoke `close(fd)` exactly once and never touch
    // `fd` afterward, preventing double-close or concurrent FD-reuse races across threads.
    let rc = unsafe { close(fd) };
    // ts_close(): "Even if simulating an error, close the original file-descriptor" and then
    // report the failure
    let injected = syscall::fails(Sys::Close);
    if rc == 0 && injected.is_none() {
        return Ok(());
    }
    let err = injected.map_or_else(std::io::Error::last_os_error, std::io::Error::from_raw_os_error);
    if err.raw_os_error() == Some(EINTR) {
        return Ok(());
    }
    Err(SqliteError::with_extended(
        extended::SQLITE_IOERR_CLOSE,
        ErrorCode::IoErr.as_str(),
    ))
}

/// Returns the OS virtual-memory page size (`sysconf(_SC_PAGESIZE)`), guaranteed to be a power
/// of two `>= 4096`.
/// `osGetpagesize()` as `unixShmRegionPerMap()` calls it: the `test_syscall pagesize` override
/// (aSyscall "getpagesize", whose wrapper returns the page size) or the real page size.
pub(crate) fn current_page_size() -> usize {
    match syscall::fails(Sys::Getpagesize) {
        Some(sz) if sz > 0 => sz as usize,
        _ => os_page_size(),
    }
}

pub(crate) fn os_page_size() -> usize {
    static PAGE_SIZE: OnceLock<usize> = OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        // SAFETY: `sysconf(SC_PAGESIZE)` reads a process-constant kernel configuration value,
        // takes no pointers, mutates no state, and is thread-safe.
        let raw = unsafe { sysconf(SC_PAGESIZE) };
        let sz = usize::try_from(raw).unwrap_or(4096);
        if sz >= 4096 && sz.is_power_of_two() {
            sz
        } else {
            4096
        }
    })
}

/// Best-effort verification that `fd` resides on a local filesystem suitable for shared
/// memory-mapped WAL-index access (`implementation_plan.md` line 30 & line 92).
pub(crate) fn verify_local_filesystem_for_shm(fd: RawFd) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        return platform::verify_local_filesystem_macos(fd);
    }
    #[cfg(target_os = "linux")]
    {
        let mut buf = LinuxStatfsBuf([0usize; 32]);
        loop {
            // SAFETY: `buf` is a 256-byte, 8-byte-aligned stack buffer (`>= sizeof(struct statfs)`
            // which is 120 bytes on 64-bit Linux), valid for kernel writes during `fstatfs`;
            // `fd` is a valid open descriptor borrowed from the caller; no external aliases exist.
            let rc = unsafe { fstatfs(fd, &mut buf as *mut LinuxStatfsBuf) };
            if rc == 0 {
                break;
            }
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() == Some(EINTR) {
                continue;
            }
            return Err(SqliteError::with_extended(
                extended::SQLITE_IOERR_SHMOPEN,
                ErrorCode::IoErr.as_str(),
            ));
        }

        // First field of Linux `struct statfs` (`__fsword_t f_type`) at byte offset 0.
        let f_type = (buf.0[0] as u64) & 0xffff_ffff;
        const REMOTE_FS_MAGICS: &[u64] = &[
            0x0000_6969, // NFS_SUPER_MAGIC
            0x0000_517b, // SMB_SUPER_MAGIC
            0xfe53_4d42, // SMB2_SUPER_MAGIC
            0xff53_4d42, // CIFS_MAGIC_NUMBER
            0x5346_414f, // AFS_SUPER_MAGIC
            0x6b41_4653, // kAFS_SUPER_MAGIC
            0x7375_7245, // CODA_SUPER_MAGIC
            0x0000_564c, // NCP_SUPER_MAGIC
            0x00c3_6400, // CEPH_SUPER_MAGIC
            0x0116_1970, // GFS2_MAGIC
            0x7461_636f, // OCFS2_SUPER_MAGIC
            0x0bd0_0bd0, // LUSTRE_SUPER_MAGIC
        ];
        if REMOTE_FS_MAGICS.contains(&f_type) {
            return Err(SqliteError::with_extended(
                extended::SQLITE_IOERR_SHMOPEN,
                format!("shared WAL-index is not supported on network filesystem ({f_type:#x})"),
            ));
        }
        Ok(())
    }
}

struct DbPathBuilder {
    out: Vec<u8>,
    n_symlink: usize,
    err: Option<SqliteError>,
}

impl DbPathBuilder {
    fn new() -> Self {
        Self {
            out: Vec::with_capacity(MAX_PATHNAME),
            n_symlink: 0,
            err: None,
        }
    }

    fn append_one_element(&mut self, elem: &[u8]) {
        if self.err.is_some() || elem.is_empty() {
            return;
        }
        if elem == b"." {
            return;
        }
        if elem == b".." {
            if self.out.len() > 1 {
                debug_assert_eq!(self.out[0], b'/');
                while let Some(b) = self.out.pop() {
                    if b == b'/' {
                        break;
                    }
                }
            }
            return;
        }

        // Matches `if (pPath->nUsed + nName + 2 >= pPath->nOut)` in `os_unix.c:6943`
        // (`unixFullPathname` returns `SQLITE_CANTOPEN_BKPT` at `os_unix.c:7033`).
        if self.out.len().saturating_add(elem.len()).saturating_add(2) > MAX_PATHNAME {
            self.err = Some(SqliteError::new(
                ErrorCode::CantOpen,
                "unable to open database file: pathname exceeds MAX_PATHNAME",
            ));
            return;
        }

        self.out.push(b'/');
        self.out.extend_from_slice(elem);

        let current = Path::new(OsStr::from_bytes(&self.out));
        // osLstat(zIn, &buf)
        let stat = match syscall::fails(Sys::Lstat) {
            Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
            None => fs::symlink_metadata(current),
        };
        match stat {
            Err(e) => {
                // "if( errno!=ENOENT ){ pPath->rc = unixLogError(SQLITE_CANTOPEN_BKPT, "lstat",
                // zIn); }" (os_unix.c:6974-6976)
                if e.raw_os_error() != Some(2) {
                    crate::unix_log_error(
                        ErrorCode::CantOpen as i32,
                        "lstat",
                        &current.to_string_lossy(),
                        6975,
                        &e,
                    );
                    self.err = Some(SqliteError::new(
                        ErrorCode::CantOpen,
                        ErrorCode::CantOpen.as_str(),
                    ));
                }
            }
            Ok(meta) if meta.file_type().is_symlink() => {
                let prev_symlinks = self.n_symlink;
                self.n_symlink += 1;
                if prev_symlinks > SQLITE_MAX_SYMLINK {
                    self.err = Some(SqliteError::new(
                        ErrorCode::CantOpen,
                        "unable to open database file: too many symbolic links",
                    ));
                    return;
                }
                // osReadlink(zIn, zLnk, sizeof(zLnk)-2)
                let link_target = match match syscall::fails(Sys::Readlink) {
                    Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
                    None => fs::read_link(current),
                } {
                    Ok(t) => t,
                    Err(e) => {
                        // "pPath->rc = unixLogError(SQLITE_CANTOPEN_BKPT, "readlink", zIn);"
                        // (os_unix.c:6986)
                        crate::unix_log_error(
                            ErrorCode::CantOpen as i32,
                            "readlink",
                            &current.to_string_lossy(),
                            6986,
                            &e,
                        );
                        self.err = Some(SqliteError::new(
                            ErrorCode::CantOpen,
                            ErrorCode::CantOpen.as_str(),
                        ));
                        return;
                    }
                };
                let target_bytes = link_target.as_os_str().as_bytes();
                if target_bytes.is_empty()
                    || target_bytes.contains(&0)
                    || target_bytes.len() >= 4096
                {
                    self.err = Some(SqliteError::new(
                        ErrorCode::CantOpen,
                        "unable to open database file: invalid symlink target",
                    ));
                    return;
                }
                if target_bytes[0] == b'/' {
                    self.out.clear();
                } else {
                    self.out.truncate(self.out.len() - (elem.len() + 1));
                }
                self.append_all_elements(target_bytes);
            }
            Ok(_) => {}
        }
    }

    fn append_all_elements(&mut self, raw_path: &[u8]) {
        for elem in raw_path.split(|&b| b == b'/') {
            if !elem.is_empty() {
                self.append_one_element(elem);
                if self.err.is_some() {
                    return;
                }
            }
        }
    }
}

/// Resolves `path` into a canonicalized SQLite pathname matching `unixFullPathname` in
/// `sqlite/src/os_unix.c:7011-7036`, returning `(resolved_path, traversed_any_symlink)`.
pub(crate) fn unix_full_pathname(path: &Path) -> Result<(PathBuf, bool)> {
    let raw = path.as_os_str().as_bytes();
    if raw.is_empty() || raw.contains(&0) {
        return Err(SqliteError::new(
            ErrorCode::CantOpen,
            "unable to open database file",
        ));
    }

    let mut builder = DbPathBuilder::new();
    if raw[0] != b'/' {
        // osGetcwd(zPwd, sizeof(zPwd)-2)
        let cwd = match syscall::fails(Sys::Getcwd) {
            Some(errno) => Err(std::io::Error::from_raw_os_error(errno)),
            None => std::env::current_dir(),
        }
        .map_err(|e| {
            // "return unixLogError(SQLITE_CANTOPEN_BKPT, "getcwd", zPath);" (os_unix.c:7044)
            crate::unix_log_error(
                ErrorCode::CantOpen as i32,
                "getcwd",
                &path.to_string_lossy(),
                7044,
                &e,
            );
            SqliteError::new(ErrorCode::CantOpen, ErrorCode::CantOpen.as_str())
        })?;
        let cwd_bytes = cwd.as_os_str().as_bytes();
        if cwd_bytes.is_empty() || cwd_bytes.contains(&0) {
            return Err(SqliteError::new(
                ErrorCode::CantOpen,
                "unable to open database file",
            ));
        }
        builder.append_all_elements(cwd_bytes);
    }
    builder.append_all_elements(raw);

    if let Some(err) = builder.err {
        return Err(err);
    }
    if builder.out.len() < 2 {
        return Err(SqliteError::new(
            ErrorCode::CantOpen,
            "unable to open database file",
        ));
    }
    let resolved = PathBuf::from(OsString::from_vec(builder.out));
    Ok((resolved, builder.n_symlink > 0))
}

/// Callback type that inspects whether `File` must be deferred in `pending_close_fds`:
/// returns `None` if ownership of `File` was stored for deferred close, or `Some(file)` if
/// it is safe to close immediately.
pub(crate) type DeferFileCloseHook = Box<dyn Fn(File) -> Option<File> + Send + Sync>;

/// Shared `-shm` file descriptor owner that outlives every [`SysMapView`] created from it.
///
/// Guarantees that all `mmap` views are `munmap`ped before the underlying `-shm` file
/// descriptor is unlocked (DMS byte 128) and closed.
pub(crate) struct SysShmBacking {
    file: Mutex<Option<File>>,
    shm_path: PathBuf,
    inode_key: (u64, u64),
    readonly: bool,
    delete_on_drop: Mutex<bool>,
    defer_close_fn: Option<DeferFileCloseHook>,
}

impl SysShmBacking {
    pub(crate) fn new(
        file: File,
        shm_path: PathBuf,
        inode_key: (u64, u64),
        readonly: bool,
        defer_close_fn: Option<DeferFileCloseHook>,
    ) -> Self {
        Self {
            file: Mutex::new(Some(file)),
            shm_path,
            inode_key,
            readonly,
            delete_on_drop: Mutex::new(false),
            defer_close_fn,
        }
    }

    #[inline]
    pub(crate) fn inode_key(&self) -> (u64, u64) {
        self.inode_key
    }

    #[inline]
    pub(crate) fn shm_path(&self) -> &Path {
        &self.shm_path
    }

    #[inline]
    pub(crate) fn is_readonly(&self) -> bool {
        self.readonly
    }

    pub(crate) fn mark_delete_on_close(&self) {
        if let Ok(mut guard) = self.delete_on_drop.lock() {
            *guard = true;
        }
    }

    pub(crate) fn with_file<T>(&self, f: impl FnOnce(&File) -> Result<T>) -> Result<T> {
        let guard = self
            .file
            .lock()
            .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned shm backing mutex"))?;
        let file = guard
            .as_ref()
            .ok_or_else(|| SqliteError::misuse("WAL-index backing file already closed"))?;
        f(file)
    }

    /// Explicitly unlocks DMS, optionally unlinks `-shm`, and closes (or defers) the `-shm` FD.
    /// Must only be called once all [`SysMapView`] instances have been dropped.
    pub(crate) fn close_explicit(&self, delete_file: bool) -> Result<()> {
        let maybe_file = {
            let mut guard = self
                .file
                .lock()
                .map_err(|_| SqliteError::new(ErrorCode::Internal, "poisoned shm backing mutex"))?;
            guard.take()
        };
        let should_delete = delete_file || self.delete_on_drop.lock().map(|g| *g).unwrap_or(false);

        let mut first_err: Option<SqliteError> = None;
        if let Some(file) = maybe_file {
            // Release DMS lock on byte 128 before unlinking/closing (`unixShmPurge` in `os_unix.c`).
            if let Err(e) = set_posix_lock(
                file.as_raw_fd(),
                F_UNLCK,
                UNIX_SHM_DMS,
                1,
                extended::SQLITE_IOERR_SHMLOCK,
            ) {
                first_err = Some(e);
            }

            if should_delete
                && !self.readonly
                && let Err(e) = fs::remove_file(&self.shm_path)
                && e.kind() != ErrorKind::NotFound
                && first_err.is_none()
            {
                first_err = Some(SqliteError::with_extended(
                    extended::SQLITE_IOERR_DELETE,
                    ErrorCode::IoErr.as_str(),
                ));
            }

            let maybe_to_close = match self.defer_close_fn {
                Some(ref hook) => hook(file),
                None => Some(file),
            };
            if let Some(file_to_close) = maybe_to_close
                && let Err(e) = close_file_fd(file_to_close)
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(())
    }
}

impl Drop for SysShmBacking {
    fn drop(&mut self) {
        let _ = self.close_explicit(false);
    }
}

/// Read-only database mapping used by unixFetch. Raw pointers remain inside
/// the FFI boundary; upper layers receive owned bytes and a separate lease.
pub(crate) struct ReadMapping {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: the mapping owns its address range until Drop. Moving the owner
// between threads cannot invalidate it; access is serialized by FetchState's
// mutex. No reference into mapped memory is exposed to Rust callers.
unsafe impl Send for ReadMapping {}

#[cfg(target_os = "linux")]
fn copy_self_bytes(mut from: *const u8, mut output: &mut [u8]) -> Result<()> {
    while !output.is_empty() {
        let local = ProcessIoVec { base: output.as_mut_ptr().cast(), len: output.len() };
        let remote = ProcessIoVec { base: from.cast_mut().cast(), len: output.len() };
        // SAFETY: both iovec structs and the writable output are live for the call.
        // The source address is never dereferenced in Rust. The kernel checks its
        // range in this process; access failure is reported as a short copy or error.
        let read = unsafe { process_vm_readv(getpid(), &local, 1, &remote, 1, 0) };
        if read < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == ErrorKind::Interrupted {
                continue;
            }
            return Err(SqliteError::with_extended(extended::SQLITE_IOERR_READ, ErrorCode::IoErr.as_str()));
        }
        let read = read as usize;
        if read == 0 || read > output.len() {
            return Err(SqliteError::with_extended(extended::SQLITE_IOERR_SHORT_READ, ErrorCode::IoErr.as_str()));
        }
        from = from.wrapping_add(read);
        output = &mut output[read..];
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn self_copy_syscall_unfiltered() -> bool {
    // A syscall filter may terminate the thread instead of returning an error.
    // Decline this optional operation on filtered or unverifiable threads.
    fs::read("/proc/thread-self/status").is_ok_and(|status| {
        status.split(|&byte| byte == b'\n').any(|line| {
            line.strip_prefix(b"Seccomp:").is_some_and(|value| value.trim_ascii() == b"0")
        })
    })
}

#[cfg(target_os = "linux")]
pub(crate) fn can_copy_self_bytes() -> bool {
    if !self_copy_syscall_unfiltered() {
        return false;
    }
    let input = [57u8];
    let mut output = [0u8];
    copy_self_bytes(input.as_ptr(), &mut output).is_ok() && input == output
}

impl ReadMapping {
    pub(crate) fn map(file: &File, len: usize) -> std::io::Result<Self> {
        debug_assert!(len > 0 && len as u64 <= crate::SQLITE_MAX_MMAP_SIZE as u64);
        // SAFETY: the caller established a nonzero file-backed length; offset
        // zero is page aligned. The kernel chooses the address. The successful
        // mapping is owned here and unmapped exactly once in Drop.
        // osMmap(0, nNew, flags, MAP_SHARED, h, 0)
        let injected = syscall::fails(Sys::Mmap);
        let raw = if injected.is_some() {
            MAP_FAILED_ADDR as *mut core::ffi::c_void
        } else {
            unsafe {
                mmap(core::ptr::null_mut(), len, PROT_READ, MAP_SHARED, file.as_raw_fd(), 0)
            }
        };
        if raw as usize == MAP_FAILED_ADDR {
            return Err(injected.map_or_else(std::io::Error::last_os_error, std::io::Error::from_raw_os_error));
        }
        let Some(ptr) = NonNull::new(raw.cast::<u8>()) else {
            // SAFETY: even a null successful mapping must be unmapped before
            // declining it; Rust's NonNull cannot represent that address.
            let _ = unsafe { munmap(raw, len) };
            return Err(std::io::Error::from_raw_os_error(12));
        };
        Ok(Self { ptr, len })
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    fn byte(&self, offset: usize) -> u8 {
        // SAFETY: callers check bounds against the live mapping. Atomic loads
        // expose no references to bytes the OS page cache can also update.
        unsafe {
            (&*self.ptr.as_ptr().add(offset).cast::<std::sync::atomic::AtomicU8>())
                .load(Ordering::Relaxed)
        }
    }

    pub(crate) fn copy_into(&self, offset: usize, output: &mut [u8]) {
        assert!(offset <= self.len && output.len() <= self.len - offset);
        for (index, byte) in output.iter_mut().enumerate() {
            *byte = self.byte(offset + index);
        }
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn copy_through_kernel(&self, offset: usize, output: &mut [u8]) -> Result<()> {
        if offset > self.len || output.len() > self.len - offset {
            return Err(SqliteError::misuse("fetch range out of bounds"));
        }
        if !output.is_empty() && !self_copy_syscall_unfiltered() {
            return Err(SqliteError::with_extended(extended::SQLITE_IOERR_READ, "kernel range copy unavailable"));
        }
        copy_self_bytes(self.ptr.as_ptr().wrapping_add(offset), output)
    }

    pub(crate) fn copy(&self, offset: usize, amount: usize) -> Vec<u8> {
        assert!(offset <= self.len && amount <= self.len - offset);
        let mut bytes = Vec::with_capacity(amount);
        for i in offset..offset + amount {
            bytes.push(self.byte(i));
        }
        bytes
    }
}

impl Drop for ReadMapping {
    fn drop(&mut self) {
        // SAFETY: this object exclusively owns the successful mmap address
        // and length; FetchState never drops it while a fetch lease is held.
        let _ = unsafe { munmap(self.ptr.as_ptr().cast(), self.len) };
    }
}

/// OS page-aligned `mmap` view over a portion of the `-shm` file (`MapView` OS backend).
///
/// Raw pointers never leave this struct: upper layers access WAL-index fields strictly through
/// bounds-, alignment-, and firewall-checked short-lived 16/32-bit atomic operations.
pub(crate) struct SysMapView {
    ptr: NonNull<u8>,
    len: usize,
    writable: bool,
    // Declared AFTER `ptr`/`len` so `Drop::drop` runs `munmap` strictly BEFORE `_backing` drops!
    _backing: Arc<SysShmBacking>,
}

// SAFETY: `SysMapView` owns a `MAP_SHARED` OS virtual memory mapping (`[ptr, ptr + len)`) whose
// lifetime is tied to `self` (`munmap`ped in `Drop` only after the last `Arc<MapView>` drops,
// while `_backing: Arc<SysShmBacking>` keeps the underlying `-shm` FD alive past `munmap`).
// No `&[u8]` or `&mut [u8]` or raw pointer is ever exposed outside `SysMapView`; all concurrent
// reads and writes from Rust threads use naturally aligned `AtomicU16`/`AtomicU32` operations,
// and cross-process concurrency with C SQLite 3.54.1 is coordinated by WAL byte-range locks
// (`120..128`), `shm_barrier` (`SeqCst` fence), and double-header + checksum verification.
unsafe impl Send for SysMapView {}

// SAFETY: Every method on `&SysMapView` validates bounds, overflow, natural alignment, write
// permission, and the region-0 `120..128` lock-byte firewall before performing an atomic
// 16-bit or 32-bit operation, making concurrent shared access across Rust threads sound.
unsafe impl Sync for SysMapView {}

impl SysMapView {
    /// Creates a page-aligned `MAP_SHARED` view of `[file_offset, file_offset + len)` on `backing`.
    pub(crate) fn map(
        backing: Arc<SysShmBacking>,
        file_offset: u64,
        len: usize,
        writable: bool,
    ) -> Result<Self> {
        let page_sz = os_page_size() as u64;
        if len == 0 || !file_offset.is_multiple_of(page_sz) {
            return Err(SqliteError::with_extended(
                extended::SQLITE_IOERR_SHMMAP,
                "invalid mmap length or unaligned file_offset",
            ));
        }
        if writable && backing.is_readonly() {
            return Err(SqliteError::readonly(
                "cannot map readonly -shm as writable",
            ));
        }
        let end_offset = file_offset
            .checked_add(u64::try_from(len).map_err(|_| {
                SqliteError::with_extended(extended::SQLITE_IOERR_SHMMAP, "mmap len overflow")
            })?)
            .ok_or_else(|| {
                SqliteError::with_extended(extended::SQLITE_IOERR_SHMMAP, "mmap end overflow")
            })?;
        let off_i64 = i64::try_from(file_offset).map_err(|_| {
            SqliteError::with_extended(extended::SQLITE_IOERR_SHMMAP, "mmap offset overflows i64")
        })?;
        let _ = i64::try_from(end_offset).map_err(|_| {
            SqliteError::with_extended(extended::SQLITE_IOERR_SHMMAP, "mmap end overflows i64")
        })?;

        let ptr = backing.with_file(|file| {
            let meta = file.metadata().map_err(|e| {
                crate::store_last_errno(&e);
                SqliteError::with_extended(extended::SQLITE_IOERR_SHMSIZE, ErrorCode::IoErr.as_str())
            })?;
            if meta.len() < end_offset {
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_SHMSIZE,
                    "backing -shm file shorter than requested mmap view",
                ));
            }

            let prot = if writable {
                PROT_READ | PROT_WRITE
            } else {
                PROT_READ
            };
            // SAFETY: `file` is a valid open `-shm` descriptor whose size was verified to cover
            // `[file_offset, end_offset)`; `off_i64 >= 0` is a multiple of `os_page_size()`, and
            // `len > 0`; `addr = null_mut()` asks the kernel to choose a fresh page-aligned
            // virtual address range without clobbering existing mappings; `MAP_SHARED` shares
            // coherent page-cache pages with C SQLite processes; we check `MAP_FAILED` and null
            // before constructing `NonNull<u8>`.
            // osMmap(0, nMap, ..., pShmNode->hShm, szRegion*iRegion) (os_unix.c:5209)
            let injected = syscall::fails(Sys::Mmap);
            let raw = if injected.is_some() {
                MAP_FAILED_ADDR as *mut core::ffi::c_void
            } else {
                unsafe {
                    mmap(
                        core::ptr::null_mut(),
                        len,
                        prot,
                        MAP_SHARED,
                        file.as_raw_fd(),
                        off_i64,
                    )
                }
            };
            if (raw as usize) == MAP_FAILED_ADDR {
                // os_unix.c:5212: unixLogError(SQLITE_IOERR_SHMMAP, "mmap", pShmNode->zFilename)
                let err = injected.map_or_else(std::io::Error::last_os_error, std::io::Error::from_raw_os_error);
                crate::unix_log_error(extended::SQLITE_IOERR_SHMMAP, "mmap", "", 5212, &err);
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_SHMMAP,
                    ErrorCode::IoErr.as_str(),
                ));
            }
            let nn = NonNull::new(raw.cast::<u8>()).ok_or_else(|| {
                SqliteError::with_extended(extended::SQLITE_IOERR_SHMMAP, "mmap returned null")
            })?;
            if !(nn.as_ptr() as usize).is_multiple_of(4) {
                // SAFETY: `raw` was just returned by `mmap` with length `len` and is not yet
                // stored in `SysMapView`, so we unmap it once before returning an error.
                let _ = unsafe { munmap(raw, len) };
                return Err(SqliteError::with_extended(
                    extended::SQLITE_IOERR_SHMMAP,
                    "mmap returned unaligned base address",
                ));
            }
            Ok(nn)
        })?;

        Ok(Self {
            ptr,
            len,
            writable,
            _backing: backing,
        })
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub(crate) fn is_writable(&self) -> bool {
        self.writable
    }

    /// Opaque numeric identifier of the underlying OS view (used only by tests to assert that
    /// grouped 32 KiB chunks share one OS mapping and that existing chunks never relocate).
    #[inline]
    pub(crate) fn debug_view_id(&self) -> usize {
        self.ptr.as_ptr() as usize
    }

    /// Hot-path offset validation: a single well-predicted branch that accepts exactly the
    /// accesses [`Self::validate_offset_checked`] accepts (write permission, 2/4-byte width,
    /// natural alignment, 32 KiB region bound, region-0 `120..128` lock-byte firewall, and
    /// `MapView` bounds). Anything else is re-validated by the outlined checked routine so the
    /// reported error is identical. `#[inline(always)]` lets the constant `width`/`write`
    /// arguments (and usually `rel_offset`) fold away at every call site.
    #[inline(always)]
    fn validate_offset(
        &self,
        subrange_offset: usize,
        region_index: u32,
        rel_offset: usize,
        width: usize,
        write: bool,
    ) -> Result<usize> {
        if (!write || self.writable)
            && (width == 2 || width == 4)
            && rel_offset & (width - 1) == 0
            && rel_offset <= SHM_LOGICAL_REGION_BYTES - width
            && !(region_index == 0
                && rel_offset < WAL_LOCK_BYTES_END
                && rel_offset + width > WAL_LOCK_BYTES_START)
            && let Some(abs_end) = subrange_offset.checked_add(rel_offset + width)
            && abs_end <= self.len
        {
            let abs_offset = abs_end - width;
            debug_assert_eq!((self.ptr.as_ptr() as usize + abs_offset) % width, 0);
            return Ok(abs_offset);
        }
        self.validate_offset_checked(subrange_offset, region_index, rel_offset, width, write)
    }

    /// Fully itemized validation (cold): produces the precise error for a rejected access.
    #[cold]
    #[inline(never)]
    fn validate_offset_checked(
        &self,
        subrange_offset: usize,
        region_index: u32,
        rel_offset: usize,
        width: usize,
        write: bool,
    ) -> Result<usize> {
        if write && !self.writable {
            return Err(SqliteError::readonly(
                "attempt to write to a read-only WAL-index mapping",
            ));
        }
        if (width != 2 && width != 4) || !rel_offset.is_multiple_of(width) {
            return Err(SqliteError::misuse(
                "unaligned or unsupported WAL-index atomic width",
            ));
        }
        let rel_end = rel_offset
            .checked_add(width)
            .ok_or_else(|| SqliteError::misuse("WAL-index relative offset overflow"))?;
        if rel_end > SHM_LOGICAL_REGION_BYTES {
            return Err(SqliteError::misuse(
                "WAL-index relative offset exceeds 32 KiB region",
            ));
        }
        // Region 0 lock-byte firewall: `WalCkptInfo.aLock[0..8]` occupies bytes `120..128` and
        // MUST NEVER be read or written as memory (`implementation_plan.md` lines 25, 90, 101).
        // Bytes `128..132` (`nBackfillAttempted`) ARE normal mapped data despite DMS OS lock at 128!
        if region_index == 0 && rel_offset < WAL_LOCK_BYTES_END && rel_end > WAL_LOCK_BYTES_START {
            return Err(SqliteError::misuse(
                "access to reserved WAL lock byte range 120..128 is forbidden",
            ));
        }
        let abs_offset = subrange_offset
            .checked_add(rel_offset)
            .ok_or_else(|| SqliteError::misuse("WAL-index view offset overflow"))?;
        let abs_end = abs_offset
            .checked_add(width)
            .ok_or_else(|| SqliteError::misuse("WAL-index view end overflow"))?;
        if abs_end > self.len {
            return Err(SqliteError::misuse(
                "WAL-index access out of MapView bounds",
            ));
        }
        debug_assert_eq!((self.ptr.as_ptr() as usize + abs_offset) % width, 0);
        Ok(abs_offset)
    }

    #[inline]
    pub(crate) fn load_u32(
        &self,
        subrange_offset: usize,
        region_index: u32,
        rel_offset: usize,
        ordering: Ordering,
    ) -> Result<u32> {
        let abs_offset =
            self.validate_offset(subrange_offset, region_index, rel_offset, 4, false)?;
        // SAFETY: `abs_offset..abs_offset + 4` was checked against `self.len`, does not overlap
        // `aLock` (`120..128` in region 0), and `(ptr + abs_offset)` is 4-byte aligned because
        // both `self.ptr` (page-aligned) and `abs_offset` are multiples of 4. The mapping stays
        // valid for `&self`'s lifetime (`munmap` only runs in `Drop`), and `AtomicU32::from_ptr`
        // forms a transient atomic reference confined to this single hardware load instruction
        // (valid on `PROT_READ` and `PROT_READ|PROT_WRITE` mappings on 64-bit `target_has_atomic="32"`
        // platforms, interoperating with C SQLite 3.54.1 via WAL locks, `shm_barrier`, and
        // double-header + checksum validation).
        let word = unsafe {
            let p = self.ptr.as_ptr().add(abs_offset).cast::<u32>();
            AtomicU32::from_ptr(p).load(ordering)
        };
        Ok(word)
    }

    #[inline]
    pub(crate) fn store_u32(
        &self,
        subrange_offset: usize,
        region_index: u32,
        rel_offset: usize,
        value: u32,
        ordering: Ordering,
    ) -> Result<()> {
        let abs_offset =
            self.validate_offset(subrange_offset, region_index, rel_offset, 4, true)?;
        // SAFETY: `self.writable` was verified (`PROT_READ | PROT_WRITE`), `abs_offset..abs_offset + 4`
        // is in-bounds of `[self.ptr, self.ptr + self.len)`, 4-byte aligned, and outside `120..128`
        // in region 0. The mapping outlives `&self`, callers hold the required WAL protocol lock
        // (`WRITE`, `CKPT`, `RECOVER`, or `READ(slot)` exclusive), and `AtomicU32::from_ptr` is
        // confined strictly to this single atomic store without exposing references to callers.
        unsafe {
            let p = self.ptr.as_ptr().add(abs_offset).cast::<u32>();
            AtomicU32::from_ptr(p).store(value, ordering);
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn load_u16(
        &self,
        subrange_offset: usize,
        region_index: u32,
        rel_offset: usize,
        ordering: Ordering,
    ) -> Result<u16> {
        let abs_offset =
            self.validate_offset(subrange_offset, region_index, rel_offset, 2, false)?;
        // SAFETY: `abs_offset..abs_offset + 2` is verified in-bounds of `self.len`, 2-byte
        // aligned, and outside region-0 `120..128`. On 64-bit `target_has_atomic="16"` platforms,
        // `AtomicU16::load` is a pure lock-free read safe on both `PROT_READ` and `PROT_WRITE`
        // mappings and interoperating with C SQLite `ht_slot` (`volatile u16`) accesses.
        let half = unsafe {
            let p = self.ptr.as_ptr().add(abs_offset).cast::<u16>();
            AtomicU16::from_ptr(p).load(ordering)
        };
        Ok(half)
    }

    #[inline]
    pub(crate) fn store_u16(
        &self,
        subrange_offset: usize,
        region_index: u32,
        rel_offset: usize,
        value: u16,
        ordering: Ordering,
    ) -> Result<()> {
        let abs_offset =
            self.validate_offset(subrange_offset, region_index, rel_offset, 2, true)?;
        // SAFETY: `self.writable` was verified, `abs_offset..abs_offset + 2` is in-bounds,
        // 2-byte aligned, and outside region-0 `120..128`. The transient `AtomicU16` reference
        // lives only for this store and publishes `ht_slot` updates atomically to concurrent
        // readers in Rust threads and C SQLite processes.
        unsafe {
            let p = self.ptr.as_ptr().add(abs_offset).cast::<u16>();
            AtomicU16::from_ptr(p).store(value, ordering);
        }
        Ok(())
    }

    /// Zeroes `[start_rel, end_rel)` in 4-byte atomic stores, rejecting unaligned ranges or any
    /// overlap with `120..128` in region 0.
    pub(crate) fn zero_aligned_u32_range(
        &self,
        subrange_offset: usize,
        region_index: u32,
        start_rel: usize,
        end_rel: usize,
    ) -> Result<()> {
        if start_rel > end_rel || !start_rel.is_multiple_of(4) || !end_rel.is_multiple_of(4) {
            return Err(SqliteError::misuse("invalid WAL-index zero range"));
        }
        let mut off = start_rel;
        while off < end_rel {
            self.store_u32(subrange_offset, region_index, off, 0, Ordering::Relaxed)?;
            off += 4;
        }
        Ok(())
    }
}

impl Drop for SysMapView {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` come from a successful `mmap` in `SysMapView::map`,
        // no `ShmChunk` or external reference can outlive `self` (since `ShmChunk` holds
        // `Arc<MapView>`), and `_backing: Arc<SysShmBacking>` has not yet been dropped so the
        // underlying `-shm` file descriptor is still open during `munmap`.
        let _ = unsafe { munmap(self.ptr.as_ptr().cast::<core::ffi::c_void>(), self.len) };
    }
}

/// Full hardware memory barrier (`xShmBarrier` / `unixShmBarrier` in `sqlite/src/os_unix.c`).
#[inline]
pub(crate) fn shm_barrier() {
    fence(Ordering::SeqCst);
}

// ---------------------------------------------------------------------------
// Minimal POSIX signal + poll/inotify helpers for `sqlite3_rsync`
// (`sqlite/tool/sqlite3_rsync.c`: watchSignal, watchIgnoreCtrlC, watchOpen,
// watchWait, replicaFlood). Kept exclusively in `sqliters-vfs/src/sys/unix.rs`
// so `sqliters-cli` maintains `#![forbid(unsafe_code)]`.
// ---------------------------------------------------------------------------

const SIGINT: std::ffi::c_int = 2;
const SIGPIPE: std::ffi::c_int = 13;
const SIGTERM: std::ffi::c_int = 15;
const SIG_DFL: usize = 0;
const SIG_IGN: usize = 1;

const POLLIN: i16 = 0x0001;
const POLLOUT: i16 = 0x0004;

#[cfg(target_os = "linux")]
type NfdsT = u64;
#[cfg(target_os = "macos")]
type NfdsT = u32;

#[repr(C)]
#[derive(Clone, Copy)]
struct PollFd {
    fd: std::ffi::c_int,
    events: i16,
    revents: i16,
}

// SAFETY: Standard POSIX/Linux libc C ABI declarations for `signal`, `poll`, `read`, and
// `inotify_*` used by `sqlite3_rsync`; every call site validates descriptors and buffer lengths.
unsafe extern "C" {
    fn signal(sig: std::ffi::c_int, handler: usize) -> usize;
    fn poll(fds: *mut PollFd, nfds: NfdsT, timeout: std::ffi::c_int) -> std::ffi::c_int;
    fn read(fd: std::ffi::c_int, buf: *mut std::ffi::c_void, count: usize) -> isize;
    #[cfg(target_os = "linux")]
    fn inotify_init1(flags: std::ffi::c_int) -> std::ffi::c_int;
    #[cfg(target_os = "linux")]
    fn inotify_add_watch(
        fd: std::ffi::c_int,
        pathname: *const c_char,
        mask: u32,
    ) -> std::ffi::c_int;
}

static RSYNC_WATCH_STOP: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

extern "C" fn rsync_watch_signal_handler(_sig: std::ffi::c_int) {
    RSYNC_WATCH_STOP.store(true, Ordering::Relaxed);
}

/// Ignores `SIGPIPE` so writing to a closed peer pipe returns `EPIPE` rather than terminating
/// (`sqlite3_rsync.c:309`).
pub fn rsync_ignore_sigpipe() {
    // SAFETY: `SIG_IGN` is a valid disposition for `SIGPIPE`.
    unsafe {
        let _ = signal(SIGPIPE, SIG_IGN);
    }
}

/// `watchIgnoreCtrlC(bIgnore)` (`sqlite3_rsync.c:1691`).
pub fn rsync_ignore_ctrl_c(ignore: bool) {
    let disp = if ignore { SIG_IGN } else { SIG_DFL };
    // SAFETY: `SIG_IGN` and `SIG_DFL` are valid dispositions for `SIGINT`.
    unsafe {
        let _ = signal(SIGINT, disp);
    }
}

/// Installs async-signal-safe `SIGINT`/`SIGTERM` handlers setting the stop flag
/// (`sqlite3_rsync.c:2002-2003`).
pub fn rsync_install_stop_signals() {
    RSYNC_WATCH_STOP.store(false, Ordering::Relaxed);
    let handler = rsync_watch_signal_handler as *const () as usize;
    // SAFETY: `rsync_watch_signal_handler` performs only a lock-free `AtomicBool::store`.
    unsafe {
        let _ = signal(SIGINT, handler);
        let _ = signal(SIGTERM, handler);
    }
}

/// Restores default `SIGINT`/`SIGTERM` handlers (`sqlite3_rsync.c:2548-2549`).
pub fn rsync_restore_default_signals() {
    // SAFETY: `SIG_DFL` is a valid disposition for `SIGINT` and `SIGTERM`.
    unsafe {
        let _ = signal(SIGINT, SIG_DFL);
        let _ = signal(SIGTERM, SIG_DFL);
    }
}

/// Returns `true` if `SIGINT` or `SIGTERM` was received (`watchStop`).
pub fn rsync_stop_requested() -> bool {
    RSYNC_WATCH_STOP.load(Ordering::Relaxed)
}

/// File-modification watcher for a WAL file (`watchOpen`/`watchWait`, `sqlite3_rsync.c:1866-1953`).
pub struct RsyncWalWatcher {
    fd: Option<std::os::fd::OwnedFd>,
}

impl RsyncWalWatcher {
    /// Opens a watcher on `wal_path` (Linux `inotify(7)` `IN_MODIFY`; no-op fallback elsewhere).
    pub fn open(wal_path: &Path) -> Self {
        #[cfg(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        {
            const IN_NONBLOCK: std::ffi::c_int = 0o4000;
            const IN_CLOEXEC: std::ffi::c_int = 0o2_000_000;
            const IN_MODIFY: u32 = 0x0000_0002;
            if let Ok(cpath) = CString::new(wal_path.as_os_str().as_bytes()) {
                // SAFETY: `inotify_init1` takes valid flags and returns a new fd or -1.
                let fd = unsafe { inotify_init1(IN_NONBLOCK | IN_CLOEXEC) };
                if fd >= 0 {
                    // SAFETY: `fd` is a valid inotify fd and `cpath` is NUL-terminated.
                    let wd = unsafe { inotify_add_watch(fd, cpath.as_ptr(), IN_MODIFY) };
                    if wd >= 0 {
                        // SAFETY: `fd` is freshly owned by this struct.
                        let owned = unsafe { <std::os::fd::OwnedFd as std::os::fd::FromRawFd>::from_raw_fd(fd) };
                        return Self { fd: Some(owned) };
                    }
                    // SAFETY: `fd` is valid and unowned on error path.
                    unsafe {
                        let _ = close(fd);
                    }
                }
            }
            Self { fd: None }
        }
        #[cfg(not(all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )))]
        {
            let _ = wal_path;
            Self { fd: None }
        }
    }

    /// Waits up to `ms` milliseconds for `in_fd` to become readable/closed (`0x01`) or for the
    /// WAL file to be modified (`0x02`).
    pub fn wait(&self, in_fd: RawFd, mut ms: i32) -> u8 {
        let mut pfds = [
            PollFd {
                fd: in_fd,
                events: POLLIN,
                revents: 0,
            },
            PollFd {
                fd: -1,
                events: POLLIN,
                revents: 0,
            },
        ];
        let nfds: NfdsT = if let Some(ref owned) = self.fd {
            pfds[1].fd = owned.as_raw_fd();
            2
        } else {
            if ms > 100 {
                ms = 100;
            }
            1
        };
        // SAFETY: `pfds` has `nfds` valid entries.
        let rc = unsafe { poll(pfds.as_mut_ptr(), nfds, ms) };
        if rc <= 0 {
            return 0;
        }
        let mut res = 0u8;
        if pfds[0].revents != 0 {
            res |= 0x01;
        }
        if nfds == 2 && pfds[1].revents != 0 {
            let mut buf = [0u8; 1024];
            let wfd = pfds[1].fd;
            loop {
                // SAFETY: `wfd` is a non-blocking inotify fd; `buf` is valid writable memory.
                let n = unsafe { read(wfd, buf.as_mut_ptr().cast(), buf.len()) };
                if n <= 0 {
                    break;
                }
            }
            res |= 0x02;
        }
        res
    }
}

/// Polls `in_fd` (`POLLIN`) and `out_fd` (`POLLOUT`) for `--flood-replica`
/// (`sqlite3_rsync.c:2755-2774`). Returns `1` if input arrived or output errored, `0` if output
/// is ready to write with no input, or `-1` on poll error.
pub fn rsync_poll_flood(in_fd: RawFd, out_fd: RawFd) -> i32 {
    let mut pfds = [
        PollFd {
            fd: in_fd,
            events: POLLIN,
            revents: 0,
        },
        PollFd {
            fd: out_fd,
            events: POLLOUT,
            revents: 0,
        },
    ];
    loop {
        pfds[0].revents = 0;
        pfds[1].revents = 0;
        // SAFETY: `pfds` has 2 valid entries.
        let rc = unsafe { poll(pfds.as_mut_ptr(), 2, -1) };
        if rc < 0 {
            if std::io::Error::last_os_error().kind() == ErrorKind::Interrupted {
                continue;
            }
            return -1;
        }
        if pfds[0].revents != 0 || (pfds[1].revents & !POLLOUT) != 0 {
            return 1;
        }
        return 0;
    }
}
