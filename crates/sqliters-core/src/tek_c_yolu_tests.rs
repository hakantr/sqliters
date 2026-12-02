//! Regression tests of the single C path (branch `tek-c-yolu`). Each expected value is what the
//! C reference (`docs/REFERANS_C.md`) gives for the same statements.

use crate::Connection;
use sqliters_types::Value;

fn count(conn: &Connection) -> i64 {
    match conn.query("SELECT count(*) FROM t1", &[]).unwrap().rows[0].values()[0] {
        Value::Integer(n) => n,
        ref other => panic!("count(*) gave {other:?}"),
    }
}

/// A write program without a statement journal (C: `usesStmtJournal` 0) opens no statement
/// transaction. A statement subsavepoint opened for it anyway was never closed, and the next
/// `ROLLBACK TO` of an empty savepoint went back to it, undoing the INSERT in between.
/// C keeps the row in every case.
#[test]
fn write_without_statement_journal_leaves_no_savepoint_behind() {
    for first in [
        "PRAGMA incremental_vacuum",
        "PRAGMA user_version = 5",
        "PRAGMA schema_version = 9",
        "PRAGMA default_cache_size = 100",
        "CREATE TABLE t2(y)",
        "DELETE FROM t1",
    ] {
        let conn = Connection::open_in_memory().unwrap();
        for sql in [
            "PRAGMA auto_vacuum = incremental",
            "CREATE TABLE t1(x)",
            "BEGIN",
            first,
            "INSERT INTO t1 VALUES(1)",
            "SAVEPOINT b",
            "ROLLBACK TO b",
        ] {
            conn.execute(sql).unwrap();
        }
        assert_eq!(count(&conn), 1, "after {first}");
        conn.execute("COMMIT").unwrap();
        assert_eq!(count(&conn), 1, "after {first}, committed");
    }
}
