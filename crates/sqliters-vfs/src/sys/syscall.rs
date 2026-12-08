//! The overridable system-call table of the unix VFS (`aSyscall[]` of `os_unix.c:425-597`,
//! `unixSetSystemCall` :733, `unixGetSystemCall` :776, `unixNextSystemCall` :795).
//!
//! C routes every system call of the VFS through `aSyscall[i].pCurrent` so that
//! `sqlite3_vfs.xSetSystemCall()` can replace it. Here the port performs the call itself
//! (through `std`); an installed override only decides whether the call is made at all: it is
//! consulted exactly where C would invoke the wrapper, and it either lets the real call
//! happen (`None`) or makes it fail with an errno (`Some(errno)`), which is everything the
//! wrappers of `test_syscall.c` do (`tsIsFail()`).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

/// An installed replacement for one system call: `Some(errno)` makes the call fail with that
/// errno without performing it; `None` performs the real call. `test_syscall.c`: `tsIsFail()`
/// and `tsIsFailErrno()`.
pub type SyscallHook = Arc<dyn Fn() -> Option<i32> + Send + Sync>;

/// The entries of `aSyscall[]` in C's order (`os_unix.c:428-597`). The index is the number in
/// the `osXxx` macros there.
/// Entries C never calls on this platform (`read`, `pread`, `write`, `pwrite`, `fallocate`,
/// `ioctl`) have no call site, as in C.
#[allow(dead_code)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(usize)]
pub(crate) enum Sys {
    Open,
    Close,
    Access,
    Getcwd,
    Stat,
    Fstat,
    Ftruncate,
    Fcntl,
    Read,
    Pread,
    Pread64,
    Write,
    Pwrite,
    Pwrite64,
    Fchmod,
    Fallocate,
    Unlink,
    OpenDirectory,
    Mkdir,
    Rmdir,
    Fchown,
    Geteuid,
    Mmap,
    Munmap,
    Mremap,
    Getpagesize,
    Readlink,
    Lstat,
    Ioctl,
}

/// `{ zName, pCurrent, pDefault }` per entry. `available` is "`pDefault`/`pCurrent` is not 0
/// in this build": on Linux with `USE_PREAD64` and no `HAVE_POSIX_FALLOCATE`/batch-atomic
/// write, `pread`, `pwrite`, `fallocate` and `ioctl` are 0 (a reference testfixture reports
/// `test_syscall list` without them).
const TABLE: [(&str, bool); 29] = [
    ("open", true),
    ("close", true),
    ("access", true),
    ("getcwd", true),
    ("stat", true),
    ("fstat", true),
    ("ftruncate", true),
    ("fcntl", true),
    ("read", true),
    ("pread", false),
    ("pread64", true),
    ("write", true),
    ("pwrite", false),
    ("pwrite64", true),
    ("fchmod", true),
    ("fallocate", false),
    ("unlink", true),
    ("openDirectory", true),
    ("mkdir", true),
    ("rmdir", true),
    ("fchown", true),
    ("geteuid", true),
    ("mmap", true),
    ("munmap", true),
    ("mremap", true),
    ("getpagesize", true),
    ("readlink", true),
    ("lstat", true),
    ("ioctl", false),
];

struct State {
    /// `pCurrent` when it differs from the default: the installed override.
    hook: [Option<SyscallHook>; 29],
    /// `pDefault==0` was recorded by `unixSetSystemCall` (an entry that did not exist before
    /// the first override).
    present: [bool; 29],
}

static STATE: Mutex<State> = Mutex::new(State {
    hook: [const { None }; 29],
    present: [false; 29],
});

/// Set while any override is installed: the hot path of the call sites is one relaxed load.
static ANY: AtomicBool = AtomicBool::new(false);

fn lock() -> std::sync::MutexGuard<'static, State> {
    STATE.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn refresh(st: &State) {
    ANY.store(st.hook.iter().any(Option::is_some), Ordering::Relaxed);
}

/// `unixSetSystemCall(pVfs, zName, pNewFunc)`: `name == None` restores every call;
/// otherwise the named call gets `hook` (`None` restores it). False is `SQLITE_NOTFOUND`.
pub fn set_system_call(name: Option<&str>, hook: Option<SyscallHook>) -> bool {
    let mut st = lock();
    match name {
        None => {
            for h in st.hook.iter_mut() {
                *h = None;
            }
            refresh(&st);
            true
        }
        Some(name) => {
            let Some(i) = TABLE.iter().position(|(n, _)| *n == name) else {
                return false;
            };
            st.hook[i] = hook;
            // pDefault of an entry that is 0 here stays 0, so a later reset makes it 0 again
            st.present[i] = st.present[i] || TABLE[i].1;
            refresh(&st);
            true
        }
    }
}

/// `unixGetSystemCall(pVfs, zName)`: whether the entry has a current value (is not 0).
pub fn system_call_exists(name: &str) -> bool {
    let st = lock();
    TABLE
        .iter()
        .position(|(n, _)| *n == name)
        .is_some_and(|i| TABLE[i].1 || st.hook[i].is_some())
}

/// `unixNextSystemCall(pVfs, zName)`: the name of the first entry after `name` with a current
/// value (`None` for the first); `None` at the end or for an unknown name.
pub fn next_system_call(name: Option<&str>) -> Option<&'static str> {
    let st = lock();
    let mut i: isize = -1;
    if let Some(name) = name {
        i = 0;
        while (i as usize) < TABLE.len() - 1 && TABLE[i as usize].0 != name {
            i += 1;
        }
    }
    i += 1;
    while (i as usize) < TABLE.len() {
        if TABLE[i as usize].1 || st.hook[i as usize].is_some() {
            return Some(TABLE[i as usize].0);
        }
        i += 1;
    }
    None
}

/// The errno an installed override makes `call` fail with, `None` when the real call is made
/// (no override, or the override lets this call through). A call site invokes this exactly
/// where `osXxx(...)` is invoked in `os_unix.c`.
#[inline]
pub(crate) fn fails(call: Sys) -> Option<i32> {
    if !ANY.load(Ordering::Relaxed) {
        return None;
    }
    let hook = lock().hook[call as usize].clone()?;
    hook()
}
