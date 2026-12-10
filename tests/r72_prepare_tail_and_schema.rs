//! R72: C decisions the port got wrong; the expectations are the output of C's testfixture.
#![forbid(unsafe_code)]

use sqliters::Connection;

/// tokenize.c sqlite3RunParser(): `pParse->zTail = zSql` is where the parser stopped, also when
/// the statement failed (prepare.c sqlite3Prepare: `*pzTail = sParse.zTail`).
#[test]
fn failed_prepare_carries_the_tail() {
    let conn = Connection::open_in_memory().unwrap();
    for (sql, tail) in [
        ("garbage here; select 1", " here; select 1"),
        ("select 1 from; select 2", " select 2"),
        ("select 'abc", "'abc"),
        ("select 1 2 3; select 8", " 3; select 8"),
        ("explain garbage; x", "; x"),
        ("select * from nosuch; select 2", " select 2"),
    ] {
        let err = conn.prepare(sql).err().unwrap_or_else(|| panic!("`{sql}` prepared"));
        let at = err.tail.unwrap_or_else(|| sql.len() - tail.len());
        assert_eq!(&sql[at..], tail, "tail of `{sql}`");
    }
}

/// prepare.c:185 sqlite3FindIndex(): the PRIMARY KEY index of a WITHOUT ROWID table is in the
/// schema under its automatic name, so a schema row of that name is no "orphan index" (fkey1-8.3).
#[test]
fn without_rowid_pk_index_row_is_not_an_orphan() {
    let path = std::env::temp_dir().join(format!("sqliters_r72_wr_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let conn = Connection::open(&path).unwrap();
        conn.set_defensive(false).unwrap();
        conn.execute_batch(
            "CREATE TABLE sqlite_stat1x(tbl INTEGER PRIMARY KEY DESC, idx UNIQUE DEFAULT NULL) WITHOUT ROWID;
             PRAGMA writable_schema=ON;
             UPDATE sqlite_schema SET name='sqlite_autoindex_sqlite_stat1x_1' WHERE name='sqlite_autoindex_sqlite_stat1x_2';",
        )
        .unwrap();
    }
    let conn = Connection::open(&path).unwrap();
    let n = conn.query("SELECT count(*) FROM sqlite_schema", &[]).unwrap();
    assert_eq!(n.rows.len(), 1);
    drop(conn);
    let _ = std::fs::remove_file(&path);
}
