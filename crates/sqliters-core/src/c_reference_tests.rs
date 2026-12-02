//! Test-only access to the C reference (`target/sqlite-ref/sqlite3_ext`, built as described in
//! `docs/REFERANS_C.md`). File-parity tests run the same statements through the C shell and
//! compare the database files byte for byte, so the expectation always follows the reference
//! check-in instead of a hash recorded from an older C release.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
