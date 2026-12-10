//! `.eqp full` (shell.c.in:4252-4290): the statement is switched with sqlite3_stmt_explain();
//! mode 1 after mode 2 lists the program that holds the OP_Explain opcodes. The expectation is
//! the output of the C shell (data/eqp_full.out).
#![forbid(unsafe_code)]

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn eqp_full_lists_the_explain_opcodes_of_the_plan_program() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_sqliters"))
        .arg(":memory:")
        .env_clear()
        .env("TERM", "dumb")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(include_bytes!("data/eqp_full.sql")).unwrap();
    let res = child.wait_with_output().unwrap();
    let mut got = res.stdout;
    got.extend_from_slice(&res.stderr);
    assert_eq!(String::from_utf8_lossy(&got), include_str!("data/eqp_full.out"));
}
