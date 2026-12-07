//! Round 7 of the btree-esit track: each case is a C decision that the port got wrong, with the
//! output of the C CLI / testfixture as the expectation.
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use sqliters::{Connection, Value};

static NEXT: AtomicU64 = AtomicU64::new(1);

fn temp_path(tag: &str) -> PathBuf {
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!("sqliters_r7_{tag}_{}_{id}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    path
}

fn rows(conn: &Connection, sql: &str) -> Vec<String> {
    conn.query(sql, &[])
        .unwrap_or_else(|e| panic!("query failed `{sql}`: {e}"))
        .rows
        .into_iter()
        .map(|r| {
            r.values()
                .iter()
                .map(|v| match v {
                    Value::Integer(i) => i.to_string(),
                    Value::Null => String::new(),
                    Value::Text(t) => t.clone(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

/// corruptN-4.2 (btree.c:9569-9573): two indexes share a root page, REPLACE deletes through
/// both; the second IdxDelete finds its entry gone and sqlite3BtreeDelete returns SQLITE_OK.
#[test]
fn shared_index_root_replace_deletes_without_corrupt() {
    let path = temp_path("n42");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE x1(a INTEGER PRIMARY KEY, b UNIQUE, c UNIQUE);
             INSERT INTO x1 VALUES(1, 1, 2);
             INSERT INTO x1 VALUES(2, 2, 3);
             INSERT INTO x1 VALUES(3, 3, 4);
             INSERT INTO x1 VALUES(4, 5, 6);
             PRAGMA writable_schema = 1;
             UPDATE sqlite_schema SET rootpage = (
               SELECT rootpage FROM sqlite_schema WHERE name = 'sqlite_autoindex_x1_2'
             ) WHERE name = 'sqlite_autoindex_x1_1';",
        )
        .unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    conn.set_defensive(false).unwrap();
    conn.execute_batch("PRAGMA writable_schema = 1; REPLACE INTO x1 VALUES(5, 2, 3);").unwrap();
    assert_eq!(rows(&conn, "SELECT * FROM x1 ORDER BY a"), ["3|3|4", "4|5|6", "5|2|3"]);
    drop(conn);
    let _ = std::fs::remove_file(&path);
}

/// corruptN-7.1: writable_schema=RESET clears DBFLAG_SchemaChange (build.c:687); the schema
/// loaded afterwards survives ROLLBACK (main.c:1534), although the file no longer has p1.
#[test]
fn writable_schema_reset_schema_survives_rollback() {
    let path = temp_path("n71");
    let conn = Connection::open(&path).unwrap();
    conn.execute_batch(
        "BEGIN;
         CREATE TABLE p1(x PRIMARY KEY);
         CREATE TABLE c1(y);
         PRAGMA schema_version = 0;
         PRAGMA writable_schema = RESET;
         INSERT INTO c1 VALUES(1000);
         ROLLBACK;",
    )
    .unwrap();
    assert_eq!(rows(&conn, "PRAGMA table_info = p1"), ["0|x||0||1"]);
    drop(conn);
    let _ = std::fs::remove_file(&path);
}
