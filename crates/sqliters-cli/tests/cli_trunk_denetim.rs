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
