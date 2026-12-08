//! Test-only access to the C reference (`target/sqlite-ref/sqlite3_ext`, built as described in
//! `docs/REFERANS_C.md`). File-parity tests run the same statements through the C shell and
//! compare the database files byte for byte, so the expectation always follows the reference
//! check-in instead of a hash recorded from an older C release.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

/// The compile options (`set_session_options`) are process-wide, as in C where they are fixed
/// by the build. C with `SQLITE_ENABLE_PREUPDATE_HOOK` writes other file bytes than C
/// without it (verified: the testfixture, built with it, writes the bytes the Rust library writes
/// with the option on; the reference shell, built without it, writes the others). A test that
/// compares files with the reference shell therefore holds this lock shared, a test that
/// switches the options holds it exclusively and restores them (Y-51).
static COMPILE_OPTIONS: RwLock<()> = RwLock::new(());

/// Held by tests that need the default compile options for the length of the test.
pub(crate) fn c_compile_options_shared() -> RwLockReadGuard<'static, ()> {
    COMPILE_OPTIONS.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Switches `ENABLE_PREUPDATE_HOOK` / `ENABLE_SESSION` on until the value is dropped.
pub(crate) struct SessionOptionsOn {
    previous: (bool, bool),
    _lock: RwLockWriteGuard<'static, ()>,
}

impl SessionOptionsOn {
    pub(crate) fn new() -> Self {
        let lock = COMPILE_OPTIONS.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = (sqliters_types::preupdate_hook_enabled(), sqliters_types::session_enabled());
        sqliters_types::set_session_options(true, true);
        Self { previous, _lock: lock }
    }
}

impl Drop for SessionOptionsOn {
    fn drop(&mut self) {
        sqliters_types::set_session_options(self.previous.0, self.previous.1);
    }
}

/// The C reference shell built with the options of the Rust library (`sqlite3_ext`: FTS5,
/// R-Tree, DBSTAT, math functions).
/// `SQLITERS_C_REF_CLI` overrides the path (for example to compare with an older reference).
pub(crate) fn c_cli() -> PathBuf {
    std::env::var_os("SQLITERS_C_REF_CLI").map(PathBuf::from).unwrap_or_else(|| {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/sqlite-ref/sqlite3_ext")
    })
}

/// Runs `stmts` as one script in the C shell on the database file `db`. As in the shell that
/// is fed a script on standard input, a failing statement does not stop the ones after it.
/// `--unsafe-testing` gives the connection the library defaults the Rust tests run with: the
/// shell otherwise turns `SQLITE_DBCONFIG_DEFENSIVE` on and `TRUSTED_SCHEMA` off
/// (shell.c.in, `open_db`).
pub(crate) fn c_run_script(db: &Path, stmts: &[String]) {
    let cli = c_cli();
    assert!(
        cli.exists(),
        "C reference shell missing at {} (build it as in docs/REFERANS_C.md)",
        cli.display()
    );
    let mut child = Command::new(&cli)
        .arg("-batch")
        .arg("--unsafe-testing")
        .arg(db)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("start the C reference shell");
    {
        let stdin = child.stdin.as_mut().expect("C shell stdin");
        for sql in stmts {
            stdin.write_all(sql.as_bytes()).unwrap();
            if !sql.trim_end().ends_with(';') {
                stdin.write_all(b";").unwrap();
            }
            stdin.write_all(b"\n").unwrap();
        }
    }
    child.wait().expect("wait for the C reference shell");
}

/// Panics with the differing byte ranges (and their pages) unless `rust` and `c` are identical.
pub(crate) fn assert_same_file(name: &str, what: &str, rust: &[u8], c: &[u8]) {
    if rust == c {
        return;
    }
    let page_size = if c.len() >= 18 {
        match u16::from_be_bytes([c[16], c[17]]) {
            1 => 65536,
            n => usize::from(n).max(1),
        }
    } else {
        1
    };
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for i in (0..rust.len().min(c.len())).filter(|&i| rust[i] != c[i]) {
        match ranges.last_mut() {
            Some((_, end)) if *end + 1 >= i => *end = i,
            _ => ranges.push((i, i)),
        }
    }
    let shown: Vec<String> = ranges
        .iter()
        .take(8)
        .map(|&(a, b)| format!("{a}..={b} (page {})", a / page_size + 1))
        .collect();
    panic!(
        "{name}: {what} differs from the C reference: {} bytes (Rust) vs {} bytes (C); \
         {} differing ranges: {}",
        rust.len(),
        c.len(),
        ranges.len(),
        shown.join(", ")
    );
}
