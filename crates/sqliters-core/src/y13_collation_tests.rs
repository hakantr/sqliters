//! Y-13: an application collation whose `xCmp` runs SQL on the connection, in every place a
//! b-tree index search or restore runs it. Every expected value is what a non-debug C build
//! (`configure --all --memsys5`, no `--debug`; C's testfixture is a `SQLITE_DEBUG` build, whose
//! `vdbeRecordCompareDebug` calls `xCmp` a second time) gives for the same statements, comparison
//! counts included: the search is C's `sqlite3BtreeIndexMoveto`, stopped at each comparison.
use crate::{Connection, ScopedScalarSql, execution_context::ScopedCollationCallback};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

fn counted_collation(db: &Connection) -> (Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let compares = Arc::new(AtomicUsize::new(0));
    let inner_rows = Arc::new(AtomicUsize::new(0));
    let (c, n) = (Arc::clone(&compares), Arc::clone(&inner_rows));
    let cb: ScopedCollationCallback = Arc::new(move |sql: Option<&mut dyn ScopedScalarSql>, a: &str, b: &str| {
        c.fetch_add(1, AtomicOrdering::SeqCst);
        // xCmp runs SQL on the connection that is comparing
        let sql = sql.expect("the connection is lent to the comparison");
        let q = sql.query_one("SELECT count(*) FROM t2")?;
        n.fetch_add(q.rows.len(), AtomicOrdering::SeqCst);
        Ok(a.cmp(b))
    });
    db.register_scoped_collation_v2("cc", cb, None).unwrap();
    (compares, inner_rows)
}

fn setup() -> (Connection, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE t1(a TEXT, b INTEGER PRIMARY KEY, c); CREATE TABLE t2(x); INSERT INTO t2 VALUES(1),(2);",
    )
    .unwrap();
    let (compares, inner) = counted_collation(&db);
    db.execute_batch("CREATE UNIQUE INDEX i1 ON t1(a COLLATE cc); CREATE INDEX i2 ON t1(c COLLATE cc, a)").unwrap();
    for i in 0..40 {
        db.execute_batch(&format!("INSERT INTO t1 VALUES(printf('k%03d',({i}*7)%40),{i},printf('c%02d',{i}%5))"))
            .unwrap();
    }
    (db, compares, inner)
}

/// Statement by statement the comparison counts of C (the insert's own `btreeMoveto`, the
/// unique-index `NoConflict` probe, the update seeks, the scans, the join's probes). (A DELETE makes 85
/// comparisons here and in a default-options C build, 55 in C's `--all` testfixture build: the count
/// depends on compile options, so it is not asserted.)
#[test]
fn application_collation_runs_sql_in_every_index_search() {
    let (db, compares, inner) = setup();
    let steps: &[(&str, usize)] = &[
        ("INSERT INTO t1 VALUES('k003', 100, 'c1')", 6), // UNIQUE constraint failed
        ("INSERT OR REPLACE INTO t1 VALUES('k003', 101, 'c1')", 23),
        ("INSERT OR IGNORE INTO t1 VALUES('k003', 102, 'c1')", 6),
        ("INSERT INTO t1 VALUES('zzz', 103, 'c9')", 12),
        ("UPDATE t1 SET a='k0031' WHERE b=5", 25),
        ("UPDATE t1 SET c='c2' WHERE a>'k030' COLLATE cc", 91),
        ("SELECT count(*) FROM t1 WHERE c='c2' COLLATE cc", 13),
        ("SELECT count(*) FROM t1 x JOIN t1 y ON x.a=y.a COLLATE cc", 224),
    ];
    for (sql, expected) in steps {
        compares.store(0, AtomicOrdering::SeqCst);
        inner.store(0, AtomicOrdering::SeqCst);
        let _ = db.execute_batch(sql);
        assert_eq!(compares.load(AtomicOrdering::SeqCst), *expected, "comparisons of: {sql}");
        // every comparison ran the nested SELECT (one row each)
        assert_eq!(inner.load(AtomicOrdering::SeqCst), *expected, "nested statements of: {sql}");
    }
    let check = db.query("PRAGMA integrity_check", &[]).unwrap();
    assert_eq!(check.rows.len(), 1);
}

/// A cursor saved by a write between two steps is sought again with its saved key
/// (`btreeRestoreCursorPosition` -> `sqlite3BtreeIndexMoveto`): `xCmp` runs SQL there too.
#[test]
fn application_collation_runs_sql_when_a_saved_cursor_is_restored() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch("CREATE TABLE t1(a TEXT, b); CREATE TABLE t2(x); INSERT INTO t2 VALUES(1),(2);").unwrap();
    let (compares, inner) = counted_collation(&db);
    db.execute_batch("CREATE INDEX i1 ON t1(a COLLATE cc)").unwrap();
    for i in 0..12 {
        db.execute_batch(&format!("INSERT INTO t1 VALUES(printf('x%03d',{i}*2),{i})")).unwrap();
    }
    compares.store(0, AtomicOrdering::SeqCst);
    inner.store(0, AtomicOrdering::SeqCst);
    let mut stmt = db.prepare("SELECT a FROM t1 INDEXED BY i1 WHERE a > 'x000' COLLATE cc").unwrap();
    let mut seen = Vec::new();
    while let crate::StepResult::Row(row) = stmt.step().unwrap() {
        let a = format!("{:?}", row.get(0));
        if a.contains("x006") {
            db.execute_batch("INSERT INTO t1 VALUES('x007',99)").unwrap();
        }
        seen.push(a);
    }
    assert_eq!(seen.len(), 12);
    assert!(seen.iter().any(|s| s.contains("x007")));
    // C (non-debug): 12 comparisons for the scan's seek and the restore after the insert
    assert_eq!(compares.load(AtomicOrdering::SeqCst), 12);
    assert_eq!(inner.load(AtomicOrdering::SeqCst), compares.load(AtomicOrdering::SeqCst));
}
