//! Regression tests for trunk check-ins that the first trunk move (3.54.1 -> 5af112c8) missed
//! (docs/devir/trunk-denetim.md). The expected values are what the C reference binary prints.
use sqliters::{Connection, Value};

fn render(v: &Value) -> String {
    match v {
        Value::Null => "NULL".to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format!("{r:?}"),
        Value::Text(t) => format!("'{t}'"),
        Value::Blob(b) => format!("x'{}'", b.iter().map(|c| format!("{c:02X}")).collect::<String>()),
        other => format!("{other:?}"),
    }
}

fn rows(conn: &Connection, sql: &str) -> Vec<String> {
    conn.query(sql, &[])
        .unwrap_or_else(|err| panic!("{sql}: {err}"))
        .rows
        .iter()
        .map(|row| row.values().iter().map(render).collect::<Vec<_>>().join("|"))
        .collect()
}

/// 18347d8, func.c:2615-2655 logFunc(): log(B,X) checks the type of X; only b==0.0 stops.
#[test]
fn log_two_arguments() {
    let conn = Connection::open_in_memory().unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT log(0.5,2), log(2,'abc'), log(2,'256'), log(2,NULL), log(2,x'31'), log(1,5), log('8',2)"
        ),
        vec!["-1.0|NULL|8.0|NULL|NULL|NULL|0.33333333333333337"]
    );
}

/// e23390d (expr.c:5227) and b5ee55d (expr.c:5278): constants are not read from an index
/// expression; the value of a partial-index constant under a LEFT JOIN is not factored out.
#[test]
fn indexed_expression_constants() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE t28a(c0 INT); CREATE TABLE t28b(c0 INTEGER PRIMARY KEY);
         INSERT INTO t28a VALUES(0),(0),(5); INSERT INTO t28b VALUES(1),(2),(3);
         CREATE INDEX t28ax ON t28a(abs(c0), c0);",
    )
    .unwrap();
    assert_eq!(
        rows(&conn, "SELECT count(*) FROM t28b CROSS JOIN t28a WHERE abs(t28a.c0)=(SELECT 0) AND t28a.c0=0"),
        vec!["6"]
    );
    conn.execute_batch(
        "CREATE TABLE o(x); INSERT INTO o VALUES(1),(2),(3);
         CREATE TABLE t(i INT, b); INSERT INTO t VALUES(1,1),(1,3);
         CREATE INDEX p1 ON t(b) WHERE i=abs(-1);",
    )
    .unwrap();
    assert_eq!(
        rows(&conn, "SELECT o.x, t.b, t.i FROM o LEFT JOIN t ON t.i=abs(-1) AND t.b=o.x"),
        vec!["1|1|1", "2|NULL|NULL", "3|3|1"]
    );
}

/// 7ee00cd, series.c:868-886 seriesBestIndex(): ORDER BY rowid/value is consumed.
#[test]
fn generate_series_order_by_rowid_limit() {
    let conn = Connection::open_in_memory().unwrap();
    conn.register_module(std::sync::Arc::new(sqliters::ext::GenerateSeriesModule)).unwrap();
    assert_eq!(
        rows(&conn, "SELECT value FROM generate_series(0,32,5) ORDER BY rowid DESC LIMIT 3"),
        vec!["30", "25", "20"]
    );
    assert_eq!(
        rows(&conn, "SELECT value FROM generate_series(0,32,5) ORDER BY step, value DESC LIMIT 3"),
        vec!["30", "25", "20"]
    );
}

/// ef3e33c, vdbemem.c:1932: a DEFAULT of CAST(blob AS TEXT) uses the database encoding.
#[test]
fn default_blob_cast_uses_database_encoding() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "PRAGMA encoding=UTF16le; CREATE TABLE t(a); INSERT INTO t VALUES(1);
         ALTER TABLE t ADD COLUMN c DEFAULT (CAST(x'6300' AS TEXT));",
    )
    .unwrap();
    assert_eq!(rows(&conn, "SELECT c, hex(c), length(c) FROM t"), vec!["'c'|'6300'|1"]);
}

/// 03c38c9, window.c:757-778, 959-969, 1008-1012: an aggregate inside a scalar sub-select that
/// aggregates over the outer SELECT is processed by the window rewrite only when op2 equals the
/// walker depth; the ORDER BY check only reports an aggregate of this SELECT.
#[test]
fn window_rewrite_aggregate_depth() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t1(x INTEGER PRIMARY KEY); INSERT INTO t1 VALUES (123);").unwrap();
    assert_eq!(
        rows(&conn, "SELECT ntile((SELECT sum(x))) OVER(ORDER BY x), min(x) OVER(ORDER BY x) FROM t1"),
        vec!["1|123"]
    );
    conn.execute_batch("CREATE TABLE t2(y);").unwrap();
    let err = conn
        .query("SELECT sum(x) OVER (ORDER BY x) FROM t1 ORDER BY (SELECT sum(x) FROM t2)", &[])
        .unwrap_err();
    assert!(err.to_string().contains("misuse of aggregate: sum()"), "{err}");
}

/// 449144b, func.c:369-377: substr() of a zero-length blob is a zero-length blob, not NULL.
#[test]
fn substr_zero_length_blob() {
    let conn = Connection::open_in_memory().unwrap();
    assert_eq!(
        rows(&conn, "SELECT substr(x'',1,1), substr(x'',-1,1), substr(x'0102',3), substr(x'',1)"),
        vec!["x''|x''|x''|x''"]
    );
}

/// 60a897a, func.c:512-520: one-argument round() truncates and steps away from zero when the
/// fraction is at least one half, so values just below one half round down and a negative
/// value that rounds to zero is +0.0 (func.test 4.41-4.43).
#[test]
fn round_one_argument_fast_path() {
    let conn = Connection::open_in_memory().unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT round(0.49999999999999994), round(-0.49999999999999994), round(2.5), round(-2.5), \
             CAST(round(4503599627370495.5) AS INTEGER), CAST(round(-4503599627370495.5) AS INTEGER)"
        ),
        vec!["0.0|0.0|3.0|-3.0|4503599627370496|-4503599627370496"]
    );
    assert_eq!(
        rows(&conn, "SELECT printf('%.1f', round(-0.25)), printf('%.1f', round(-0.0)), printf('%.1f', round(-0.5))"),
        vec!["'0.0'|'0.0'|'-1.0'"]
    );
}

/// cde531c, ext/misc/regexp.c re_end_quantifier(): "?" after a quantifier is non-greedy and
/// another quantifier applies to the whole quantified term (regexp2.test).
#[test]
fn regexp_quantifier_after_quantifier() {
    let conn = Connection::open_in_memory().unwrap();
    sqliters::core::misc_ext::regexp::register_regexp(&conn).unwrap();
    let cases = [
        ("a*?b", "aab", 1), ("a+?b", "aab", 1), ("a??b", "b", 1), ("a{2,3}?b", "aaab", 1),
        ("a{2,}?b", "ab", 0), ("(ab)+*c", "ababc", 1), ("^(ab)+*c$", "c", 1), ("^a+?*$", "aaa", 1),
        ("^a{1,2}+$", "aaaa", 1),
    ];
    for (re, text, want) in cases {
        let got = rows(&conn, &format!("SELECT '{text}' REGEXP '{re}'"));
        assert_eq!(got, vec![want.to_string()], "{re} on {text}");
    }
}

/// ca41026, e82aba8, 4739a1f (vdbeapi.c:1745-1765, 1883-1902, vdbeaux.c sqlite3VdbeReprepareOnBind):
/// the reprepare-on-bind flags live per parameter (Mem.uTemp), so parameters above 31 behave like
/// the others, a binding is compared with the value the statement was prepared with and a
/// small-integer parameter expires the statement only on a change to or from 0/1 (reprepare.test 1.5-1.7).
#[test]
fn reprepare_on_bind_per_parameter_flags() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t1(id INTEGER PRIMARY KEY, nm); INSERT INTO t1 VALUES(1,'a'),(2,'b'),(5,'c');")
        .unwrap();
    // Run one step sequence, returning the reprepare counter after each binding sequence.
    fn run(conn: &Connection, sql: &str, seq: &[&[(usize, Option<i64>)]]) -> Vec<u32> {
        let mut stmt = conn.prepare(sql).unwrap();
        let mut out = Vec::new();
        for binds in seq {
            let before = stmt.c_reprepare_status().0;
            for (i, v) in *binds {
                match v {
                    Some(v) => stmt.bind(*i, *v).unwrap(),
                    None => stmt.bind(*i, Value::Null).unwrap(),
                };
            }
            while let sqliters::StepResult::Row(_) = stmt.step().unwrap() {}
            stmt.reset().unwrap();
            out.push(stmt.c_reprepare_status().0 - before);
        }
        out
    }
    // Equality on a rowid-like column: small-integer (0/1) transitions only.
    let sql = "SELECT a.nm, b.nm FROM t1 a, t1 b WHERE a.id=?40 AND b.id=a.id";
    assert_eq!(
        run(&conn, sql, &[&[(40, Some(5))], &[(40, Some(5))], &[(40, Some(6))], &[(40, Some(1))], &[(40, Some(0))]]),
        vec![0, 0, 0, 1, 0]
    );
    // LIMIT ?33 reprepares on any change, and does not disturb parameter 34.
    let sql = "SELECT a.nm FROM t1 a, t1 b WHERE a.id=?34 AND b.id=a.id LIMIT ?33";
    assert_eq!(
        run(&conn, sql, &[&[(33, Some(10))], &[(34, Some(5))], &[(34, Some(6))], &[(33, Some(10))], &[(33, Some(11))], &[(34, Some(7))]]),
        vec![1, 0, 0, 0, 1, 0]
    );
    // sqlite3_clear_bindings() followed by the same value does not reprepare more than once.
    let sql = "SELECT a.nm, b.nm FROM t1 a, t1 b WHERE a.id=?1 AND b.id=a.id";
    let mut stmt = conn.prepare(sql).unwrap();
    stmt.bind(1, 1i64).unwrap();
    while let sqliters::StepResult::Row(_) = stmt.step().unwrap() {}
    stmt.reset().unwrap();
    let after_first = stmt.c_reprepare_status().0;
    stmt.clear_bindings().unwrap();
    stmt.bind(1, 1i64).unwrap();
    while let sqliters::StepResult::Row(_) = stmt.step().unwrap() {}
    stmt.reset().unwrap();
    assert_eq!(stmt.c_reprepare_status().0, after_first);
}

/// 8f524bd / df9dc74, dbpage.c: the dbpage virtual table names a page by an INTEGER (or exact
/// integer-valued float such as `2.0` / `'3e0'`, or text that converts to an integer without
/// loss); `'2abc'`, `2.5`, `x'33'`, `'0x3'` select page 0 (no rows).
#[test]
fn dbpage_pgno_must_be_an_integer() {
    sqliters::core::set_dbpage_vtab_enabled(true);
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1),(2); CREATE TABLE t2(b); INSERT INTO t2 VALUES(randomblob(5000));")
        .unwrap();
    let cases = [
        ("2", "1|2|2"), ("'2'", "1|2|2"), ("'2abc'", "0||NULL"), ("2.0", "1|2|2"), ("2.5", "0||NULL"),
        ("' 3 '", "1|3|3"), ("x'33'", "0||NULL"), ("NULL", "0||NULL"), ("'0x3'", "0||NULL"), ("'3e0'", "1|3|3"),
    ];
    for (arg, want) in cases {
        let got = rows(&conn, &format!("SELECT count(*), min(pgno), max(pgno) FROM sqlite_dbpage WHERE pgno={arg}"));
        let want = want.replace("||NULL", "|NULL|NULL");
        assert_eq!(got, vec![want], "pgno={arg}");
    }
}

/// 774768a, window.c:2482 windowExprGtZero(): sqlite3_value_int64(), so a frame start of
/// 4294967296 FOLLOWING counts as greater than zero (rows are deleted as they are returned), so
/// its program is the one of `1 FOLLOWING` (the int32 truncation gave one with two instructions fewer).
#[test]
fn window_frame_offset_beyond_32_bits() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(x);").unwrap();
    let n = |off: &str| {
        conn.query(&format!("EXPLAIN SELECT x, sum(x) OVER (ORDER BY x ROWS BETWEEN {off} FOLLOWING AND UNBOUNDED FOLLOWING) FROM t"), &[])
            .unwrap()
            .rows
            .len()
    };
    assert_eq!(n("4294967296"), n("1"));
}

/// 775f787, expr.c:3027: sqlite3ExprIsConstantOrGroupBy() gives up when the Parse already has an
/// error; the statement fails with the first error, as in C.
#[test]
fn constant_or_group_by_after_error() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a,b);").unwrap();
    let err = conn.query("SELECT a, nosuchcol FROM t GROUP BY a", &[]).unwrap_err();
    assert_eq!(err.message, "no such column: nosuchcol");
}

/// recovercorrupt2-4.1, btree.c:3371-3375: a deserialized (memdb) database whose header has read
/// version 2 reaches sqlite3PagerOpenWal(), which fails with SQLITE_CANTOPEN (pager.c:7754)
/// because the memdb VFS has no shared memory. The port reported SQLITE_CORRUPT.
#[test]
fn memdb_with_wal_header_cannot_open() {
    let mut page = vec![0u8; 4096];
    page[..16].copy_from_slice(b"SQLite format 3\0");
    page[16..32].copy_from_slice(&[0x00, 0x01, 0x01, 0x02, 0x00, 0x40, 0x20, 0x20, 0x01, 0x00, 0xff, 0x00, 0x42, 0x01, 0x10, 0x01]);
    let conn = Connection::open_in_memory().unwrap();
    conn.deserialize(&page, false).unwrap();
    let err = conn.query("SELECT count(*) FROM sqlite_master", &[]).unwrap_err();
    assert_eq!(err.to_string(), "unable to open database file");
}

/// fts3misc-7.1, fts4unicode-12.1, fts3_write.c:5397: the integrity-check tokenizes the text of a
/// row up to the first NUL (xOpen(..., -1)), as indexing does; the port compared a checksum of the
/// whole value and reported SQLITE_CORRUPT_VTAB.
#[test]
fn fts3_integrity_check_stops_at_nul() {
    let script = r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
set testprefix td_fts3nul
do_execsql_test 1.0 {
  CREATE VIRTUAL TABLE vt0 USING fts3(c0);
  INSERT INTO vt0 VALUES (x'00');
  INSERT INTO vt0(vt0) VALUES('integrity-check');
} {}
do_execsql_test 2.0 {
  CREATE VIRTUAL TABLE t12 USING fts4;
  INSERT INTO t12 VALUES('abc' || char(0) || 'def');
  INSERT INTO t12(t12) VALUES('integrity-check');
  CREATE VIRTUAL TABLE t12aux USING fts4aux(t12);
  SELECT * FROM t12aux;
} {abc * 1 1 abc 0 1 1}
finish_test
"#;
    let report = sqliters_tcltest::evaluate_test_script("td_fts3nul", script);
    assert!(report.is_ok(), "{report:?}");
    assert_eq!(report.passed, 2);
}

/// fts3ao-2.5, 2.9, fts3.c:3969 fts3DbExec(): xRename returns the bare result code, so a rename
/// that collides with an existing shadow table reports "SQL logic error", not the inner message.
#[test]
fn fts3_rename_failure_reports_bare_result_code() {
    let script = r#"
set testdir [file dirname $argv0]
source $testdir/tester.tcl
set testprefix td_fts3ren
do_execsql_test 1.0 {
  CREATE VIRTUAL TABLE fts_t1 USING fts3(a, b);
}
do_catchsql_test 1.1 {
  CREATE TABLE t1_segdir(a, b, c);
  ALTER TABLE fts_t1 RENAME to t1;
} {1 {SQL logic error}}
finish_test
"#;
    let report = sqliters_tcltest::evaluate_test_script("td_fts3ren", script);
    assert!(report.is_ok(), "{report:?}");
}

/// corruptH-1.3, 2.3, 3.3 (btree.c clearDatabasePage, clearCellOverflow, moveToRoot; 0a4a0aa
/// belongs to the same family): a page that another cursor holds is not cleared or freed
/// (reference count), and a held root page that is reused by another b-tree is detected
/// (`intKey` of the shared `MemPage`). The cases are the ones of the C test file.
#[test]
fn shared_page_reuse_is_detected_like_c() {
    let script = std::fs::read_to_string("sqlite/test/corruptH.test").expect("sqlite/test/corruptH.test");
    let report = sqliters_tcltest::evaluate_test_script("corruptH", &script);
    assert!(report.is_ok(), "{report:?}");
    assert_eq!(report.passed, 9);
}

/// readonly-1.3 (os_unix.c:6730 findReusableFd on the read-only retry): reopening a read-only
/// database through a read-write request must reuse the parked descriptor, not leak one per open.
#[test]
fn readonly_fallback_reuses_parked_descriptor() {
    let script = std::fs::read_to_string("sqlite/test/readonly.test").expect("readonly.test");
    let report = sqliters_tcltest::evaluate_test_script("readonly", &script);
    assert!(report.is_ok(), "{report:?}");
}

/// btree.c:10447/10385: `sqlite3BtreeDropTable` -> `sqlite3BtreeClearTable` runs `saveAllCursors`,
/// which gives back the pages the statement's open cursors hold, so `clearDatabasePage`'s
/// reference-count check (btree.c:10320) sees only its own reference. DROP TABLE after a DELETE
/// with a deferred foreign key (the foreign-key drop program keeps a cursor on the table) is `ok`.
#[test]
fn drop_table_with_open_cursor_passes_clear_database_page_check() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "PRAGMA foreign_keys=ON;
         CREATE TABLE parent(id INTEGER PRIMARY KEY);
         CREATE TABLE first_child(id INTEGER PRIMARY KEY, pid REFERENCES parent(id));
         CREATE TABLE second_child(id INTEGER PRIMARY KEY, pid REFERENCES parent(id));
         INSERT INTO parent VALUES(1);
         INSERT INTO first_child VALUES(11,1);
         INSERT INTO second_child VALUES(21,1);
         BEGIN;
         PRAGMA defer_foreign_keys=ON;
         DELETE FROM parent;
         SAVEPOINT before_drop;
         DROP TABLE first_child;",
    )
    .unwrap();
    assert_eq!(rows(&conn, "SELECT 'ok'"), vec!["'ok'"]);
}

/// corruptC-2.2 (btree.c:9693, findCell): replacing a row through a cell pointer that points
/// past the page (`maskPage & get2byte(..)` wraps it into the page) is not an error of the UPDATE;
/// only the following integrity_check reports "Offset .. out of range" (check-in 0b86fbca66).
#[test]
fn replace_through_wrapped_cell_pointer_like_c() {
    let script = std::fs::read_to_string("sqlite/test/corruptC.test").expect("sqlite/test/corruptC.test");
    let end = script.find("# test that a corrupt free cell size is handled (seed 13329)").expect("corruptC-2.3");
    let script = format!("{}\nfinish_test\n", &script[..end]);
    let report = sqliters_tcltest::evaluate_test_script("corruptC", &script);
    assert!(report.is_ok(), "{report:?}");
    assert_eq!(report.passed, 4);
}

/// 13c5b82, func.c sumStep/sumInverse/sumFinalize: the integer inputs are kept in a signed
/// 128-bit total, so sum() never raises "integer overflow"; a total outside i64 is the nearest
/// double, and a window frame that overflows transiently returns to the exact integer.
#[test]
fn sum_keeps_a_128_bit_integer_total() {
    let conn = Connection::open_in_memory().unwrap();
    assert_eq!(
        rows(
            &conn,
            "SELECT sum(x) FROM (SELECT 9223372036854775807 x UNION ALL SELECT 9223372036854775807 \
             UNION ALL SELECT -9223372036854775807)"
        ),
        vec!["9223372036854775807"]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT total(x), avg(x), sum(x) FROM (SELECT 9223372036854775807 x UNION ALL SELECT 9223372036854775807)"
        ),
        vec!["1.8446744073709552e19|9.223372036854776e18|1.8446744073709552e19"]
    );
    assert_eq!(
        rows(
            &conn,
            "SELECT sum(x) OVER (ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM (SELECT 9223372036854775807 x \
             UNION ALL SELECT 9223372036854775807 UNION ALL SELECT -5 UNION ALL SELECT 7)"
        ),
        vec!["9223372036854775807", "1.8446744073709552e19", "9223372036854775802", "2"]
    );
}

/// bb8de29, where.c whereReverseScanOrder(): PRAGMA reverse_unordered_selects does not reverse
/// the scan of a subquery marked SF_OrderByReqd (the sorted input of a window function) nor a
/// MATERIALIZED CTE.
#[test]
fn reverse_unordered_selects_spares_order_by_required_subqueries() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("CREATE TABLE t(a,b); INSERT INTO t VALUES(1,10),(2,20),(3,30),(4,40); PRAGMA reverse_unordered_selects=1;")
        .unwrap();
    assert_eq!(
        rows(&conn, "SELECT a, sum(b) OVER (ORDER BY a ROWS BETWEEN 1 PRECEDING AND CURRENT ROW) FROM t"),
        vec!["1|10", "2|30", "3|50", "4|70"]
    );
    assert_eq!(
        rows(&conn, "WITH c AS MATERIALIZED (SELECT a FROM t) SELECT * FROM c"),
        vec!["1", "2", "3", "4"]
    );
}

/// a080e2a, vdbemem.c sqlite3VdbeMemCast(): CAST() clears MEM_FromBind even when its operand is
/// a bound parameter (misc007.sql 1800-1820).
#[test]
fn cast_clears_from_bind_for_scalar_udf() {
    let conn = Connection::open_in_memory().unwrap();
    conn.register_scalar_function("is_frombind", 1, sqliters::FunctionFlags::NONE, |args| {
        Ok(sqliters::RuntimeValue::plain(Value::Integer(i64::from(args[0].is_from_bind()))))
    })
    .unwrap();

    let q = conn
        .query(
            "SELECT is_frombind(?1), is_frombind(?1 || ''), is_frombind(CAST(?1 AS TEXT)), is_frombind(CAST(?1 AS BLOB))",
            &[Value::Text("simple".into())],
        )
        .unwrap();
    assert_eq!(
        q.rows[0].values(),
        &[Value::Integer(1), Value::Integer(0), Value::Integer(0), Value::Integer(0)]
    );

    let q = conn
        .query(
            "SELECT is_frombind(?1), is_frombind(CAST(?1 AS BLOB))",
            &[Value::Blob(b"simple".to_vec())],
        )
        .unwrap();
    assert_eq!(q.rows[0].values(), &[Value::Integer(1), Value::Integer(0)]);
}

/// a080e2a, vdbemem.c sqlite3VdbeMemCast(): CAST() clears MEM_FromBind for fts3_tokenizer().
#[cfg(feature = "fts3")]
#[test]
fn cast_clears_from_bind_for_fts3_tokenizer() {
    let conn = Connection::open_in_memory().unwrap();
    let q = conn
        .query(
            "SELECT typeof(fts3_tokenizer(?1)), typeof(fts3_tokenizer(?1 || ''))",
            &[Value::Text("simple".into())],
        )
        .unwrap();
    assert_eq!(q.rows[0].values(), &[Value::Text("blob".into()), Value::Text("null".into())]);

    let q = conn
        .query(
            "SELECT typeof(fts3_tokenizer(CAST(?1 AS TEXT)))",
            &[Value::Text("simple".into())],
        )
        .unwrap();
    assert_eq!(q.rows[0].values(), &[Value::Text("null".into())]);

    let q = conn
        .query(
            "SELECT typeof(fts3_tokenizer(CAST(?1 AS BLOB)))",
            &[Value::Blob(b"simple".to_vec())],
        )
        .unwrap();
    assert_eq!(q.rows[0].values(), &[Value::Text("null".into())]);
}
