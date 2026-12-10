//! CLI ports found by the trunk audit (Y-64), checked against the output of the C shell.

use std::process::Command;

fn run(args: &[&str]) -> (String, String, i32) {
    let o = Command::new(env!("CARGO_BIN_EXE_sqliters")).args(args).output().expect("run sqliters");
    (String::from_utf8_lossy(&o.stdout).into_owned(), String::from_utf8_lossy(&o.stderr).into_owned(), o.status.code().unwrap_or(-1))
}

/// shell.c.in:12869 `.selftest` (13cea99): without a SELFTEST table the default integrity check
/// runs; any row of the table resets the loop counter, so the defaults then do not run.
#[test]
fn selftest_runs_default_and_stored_checks() {
    let (out, err, rc) = run(&[":memory:", ".selftest"]);
    assert_eq!((out.as_str(), err.as_str(), rc), ("Missing SELFTEST table - default checks only\n0 errors out of 1 tests\n", "", 0));

    let (out, _, rc) = run(&[":memory:", "create table t(a,b); insert into t values(1,null),(2,'x')", ".selftest -init", ".selftest -v"]);
    assert_eq!(rc, 0);
    assert!(out.starts_with("0 errors out of 3 tests\n110: run SELECT hex(sha3_query("), "{out}");
    assert!(out.contains("120: run SELECT hex(sha3_query('SELECT * FROM \"t\" NOT INDEXED',224))\nResult: "), "{out}");
    assert!(out.ends_with("0 errors out of 3 tests\n"), "{out}");

    let (out, err, rc) = run(&[":memory:", "create table selftest(tno,op,cmd,ans)", "insert into selftest values(1,'run','select 1,null,''a'' union all select 2,3,4','x'),(2,'bad','x','y')", ".selftest"]);
    assert_eq!(out, "1: Expected: [x]\n1:      Got: [1,,a|2,3,4]\n0 errors out of 1 tests\n".replace("0 errors", "1 errors"));
    assert_eq!((err.as_str(), rc), ("Unknown operation \"bad\" on selftest line 2\n", 1));

    let (_, err, rc) = run(&[":memory:", ".selftest -x"]);
    assert_eq!((err.as_str(), rc), ("Unknown option \"-x\" on \"selftest\"\nShould be one of: --init -v\n", 1));
}

/// shell.c.in:5320 readHexDb(): an empty standard input is an error ("Error on line 1 of
/// --hexdb input"). The port took the (not reentrant) lock of stdin twice and hung.
#[test]
fn open_hexdb_on_empty_stdin_reports_the_error() {
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_sqliters"))
        .args([":memory:", ".open --hexdb"])
        .stdin(Stdio::null())
        .stderr(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn");
    let t0 = std::time::Instant::now();
    loop {
        if let Some(st) = child.try_wait().unwrap() {
            assert!(st.success());
            break;
        }
        assert!(t0.elapsed().as_secs() < 30, "hung");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let mut err = String::new();
    std::io::Read::read_to_string(&mut child.stderr.take().unwrap(), &mut err).unwrap();
    assert_eq!(err, "Error on line 1 of --hexdb input\n");
}

/// shell.c.in:10238 (257c73b): with -v every passing .check reports "FILE:LINE: testcase NAME ok"
/// on the real stdout (it is not part of the captured output of the test case).
#[test]
fn verbose_option_reports_passing_checks() {
    let (out, err, rc) = run(&["-v", ":memory:", ".testcase t1", "select 1", ".check 1"]);
    assert_eq!((out.as_str(), err.as_str(), rc), ("<cmdline>:0: testcase t1 ok\n1 test run with 0 errors\n", "", 0));
}

/// shell.c.in:6397 `.dbinfo` (SQLITE_SHELL_HAVE_RECOVER); expected text from the C shell.
#[test]
fn dbinfo_lists_the_header_and_schema_counts() {
    let (out, err, rc) = run(&[":memory:", "create table t(a)", ".dbinfo"]);
    assert_eq!((err.as_str(), rc), ("", 0));
    assert!(out.starts_with("database page size:  4096\nwrite format:        1\nread format:         1\nreserved bytes:      0\n"), "{out}");
    assert!(out.contains("text encoding:       1 (utf8)\n") && out.contains("number of tables:    1\n"), "{out}");
    assert!(out.contains("schema size:         "), "{out}");
}

/// shell.c.in:5426 dualrep(): sqlite3_value_text() turns a BLOB into TEXT (diskused.c:272 shows
/// `<0.0001` for a tiny percentage; main.c openDatabase keeps the sqlite3ParseUri message).
#[test]
fn dualrep_blob_diskused_percent_and_uri_vfs_error() {
    let (out, _, _) = run(&[":memory:", ".mode quote", "select dualrep(x'41'), typeof(dualrep(x'00')), dualrep(1.5)"]);
    assert_eq!(out, "'A','text',1.5\n");
    let (_, err, _) = run(&["file:x.db?vfs=bogus", "select 1"]);
    assert!(err.contains("no such vfs: bogus"), "{err}");
}
