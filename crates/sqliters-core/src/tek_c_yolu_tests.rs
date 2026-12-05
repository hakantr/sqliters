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

fn text_of(conn: &Connection, sql: &str) -> String {
    match &conn.query(sql, &[]).unwrap().rows[0].values()[0] {
        Value::Text(s) => s.to_string(),
        other => panic!("{sql} gave {other:?}"),
    }
}

/// Trunk 5b4d5ed (resolve.c lookupName): an `excluded.*` value of an UPSERT has the affinity
/// and collation of its column, as the same value read from the table does (misc03.sql
/// 600-660). The values below are what C gives.
#[test]
fn upsert_excluded_columns_have_their_column_affinity_and_collation() {
    let conn = Connection::open_in_memory().unwrap();
    for sql in [
        "CREATE TABLE t7(a TEXT, n TEXT COLLATE NOCASE, u INT UNIQUE)",
        "INSERT INTO t7 VALUES('2','ABC',1)",
        "INSERT INTO t7 VALUES(2,'ABC',1) ON CONFLICT(u) DO UPDATE \
         SET a = (excluded.a=2) || (excluded.n='abc') || (excluded.n IN ('abc')) \
         || (excluded.a BETWEEN 2 AND 2)",
        "CREATE TABLE t8(n TEXT COLLATE NOCASE, u INT UNIQUE)",
        "INSERT INTO t8 VALUES('ABC',1)",
        "INSERT INTO t8 VALUES('ABC',1) ON CONFLICT(u) DO UPDATE SET n='updated' WHERE excluded.n='abc'",
        "CREATE TABLE t9(x INT, u INT UNIQUE)",
        "INSERT INTO t9 VALUES(5,1)",
        "INSERT INTO t9 VALUES('5',1) ON CONFLICT(u) DO UPDATE \
         SET x = typeof(excluded.x) || (excluded.x=5) || (excluded.x='5')",
    ] {
        conn.execute(sql).unwrap();
    }
    assert_eq!(text_of(&conn, "SELECT a FROM t7"), "1111");
    assert_eq!(text_of(&conn, "SELECT n FROM t8"), "updated");
    assert_eq!(text_of(&conn, "SELECT x FROM t9"), "integer11");
}

fn rows_of(conn: &Connection, sql: &str) -> String {
    let r = conn.query(sql, &[]).unwrap();
    r.rows
        .iter()
        .map(|row| {
            row.values()
                .iter()
                .map(|v| match v {
                    Value::Text(s) => s.to_string(),
                    other => format!("{other:?}"),
                })
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Trunk d85e405 (select.c sqlite3ConvertedOrderByColl): when a COLLATE term in the ORDER BY of
/// a compound turns it into a subquery, the other ORDER BY terms keep the collation of their
/// result column (misc002.sql 2800-2805). The values below are what C gives.
#[test]
fn converted_compound_order_by_keeps_column_collations() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute("CREATE TABLE t1(c0 TEXT COLLATE NOCASE, c1 TEXT)").unwrap();
    conn.execute("INSERT INTO t1 VALUES('a','1'),('B','2'),('c','3')").unwrap();
    for (sql, want) in [
        ("SELECT 'D','x' UNION SELECT c0,c1 FROM t1 ORDER BY 1 DESC, 2 COLLATE BINARY", "D|x c|3 B|2 a|1"),
        (
            "SELECT 'D','x' UNION SELECT 'e','y' UNION SELECT c0,c1 FROM t1 ORDER BY 1 DESC, 2 COLLATE BINARY",
            "e|y D|x c|3 B|2 a|1",
        ),
        (
            "SELECT 'D','x' UNION SELECT c0,c1 FROM t1 EXCEPT SELECT 'q','q' ORDER BY 1, 2 COLLATE BINARY",
            "a|1 B|2 c|3 D|x",
        ),
        ("SELECT 'D','x' UNION SELECT c0,c1 FROM t1 ORDER BY 1 COLLATE BINARY DESC", "c|3 a|1 D|x B|2"),
    ] {
        assert_eq!(rows_of(&conn, sql), want, "{sql}");
    }
}

/// Trunk c1bf336 (build.c sqlite3ShadowTableName / sqlite3CheckObjectName): in DEFENSIVE mode
/// the shadow table names of a virtual table stay reserved when a TEMP table has the same name
/// as the virtual table (shadowname.test). The values below are what C gives.
#[test]
fn temp_table_does_not_hide_a_virtual_table_from_the_shadow_name_check() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute("CREATE VIRTUAL TABLE v USING fts5(x)").unwrap();
    conn.execute("DROP TABLE v_idx").unwrap();
    conn.set_defensive(true).unwrap();
    conn.execute("CREATE TEMP TABLE v(x)").unwrap();
    let e = conn.execute("CREATE TABLE main.v_idx(a)").unwrap_err();
    assert_eq!(e.message, "object name reserved for internal use: v_idx");
}

/// sqlite3ResetOneSchema() (vdbe.c OP_Transaction, prepare.c schemaIsValid): when another
/// connection changed the schema, C loads it again, so the next statements see the table hash
/// as a fresh load of the file. `PRAGMA integrity_check` (pragma.c, aRoot from `pSchema->tblHash`)
/// kept the hash order of the old load and missed the new table's root page ("Page 5: never
/// used"; C gives "ok").
#[test]
fn schema_changed_by_another_connection_is_seen_by_table_hash_users() {
    let path = std::env::temp_dir().join(format!("sqliters-stale-schema-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let db = Connection::open(&path).unwrap();
        for sql in [
            "CREATE TABLE t1(x)",
            "CREATE TABLE t2(x PRIMARY KEY)",
            "INSERT INTO t2 VALUES(1)",
        ] {
            db.execute(sql).unwrap();
        }
        let db2 = Connection::open(&path).unwrap();
        db2.execute("CREATE TABLE t3(x, y)").unwrap();
        assert_eq!(rows_of(&db, "PRAGMA integrity_check"), "ok");
        assert_eq!(rows_of(&db, "SELECT count(*) FROM pragma_table_list WHERE name='t3'"), "Integer(1)");
        db2.execute("CREATE TABLE t4(x, y)").unwrap();
        assert_eq!(rows_of(&db, "PRAGMA integrity_check"), "ok");
    }
    let _ = std::fs::remove_file(&path);
}

/// btree.c:7753 (trunk 3.55.0, rebuildPage): with `secure_delete` on, the unallocated gap
/// between the cell-pointer array and the cell content of a rebuilt page is zeroed, so the
/// stale pointer left behind by a balance does not survive in it. The file below is the one
/// the C shell writes for these statements (FNV-1a 64 of all 18944 bytes).
#[test]
fn secure_delete_zeroes_the_gap_of_a_rebuilt_page_as_c_does() {
    fn fnv1a(bytes: &[u8]) -> u64 {
        bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, &b| (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3))
    }
    let path = std::env::temp_dir().join(format!("sqliters-secure-gap-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    {
        let db = Connection::open(&path).unwrap();
        for sql in [
            "PRAGMA page_size=512",
            "PRAGMA secure_delete=1",
            "CREATE TABLE seg(id INTEGER PRIMARY KEY, b BLOB)",
            "REPLACE INTO seg VALUES(271,zeroblob(100))",
            "REPLACE INTO seg VALUES(272,zeroblob(1100))",
            "REPLACE INTO seg VALUES(273,zeroblob(100))",
            "REPLACE INTO seg VALUES(274,zeroblob(12000))",
            "REPLACE INTO seg VALUES(285,zeroblob(2500))",
            "REPLACE INTO seg VALUES(294,zeroblob(1100))",
            "DELETE FROM seg WHERE id BETWEEN 265 AND 280",
        ] {
            db.execute(sql).unwrap();
        }
    }
    let bytes = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    assert_eq!(bytes.len(), 18944);
    assert_eq!(fnv1a(&bytes), 0xccf1_c7a3_ea61_b1a0);
}

/// `sqlite3_test_control(SQLITE_TESTCTRL_FP_DIGITS)` (main.c:4905) changes `db->nFpDigit`, the
/// digits `vdbeMemRenderNum()` (vdbemem.c:131) keeps for REAL -> TEXT; out of range changes
/// nothing. C (fpconv1.test 1.0-1.3): 17 digits give -1.1099999999999999, 15 give -1.11.
#[test]
fn fp_digits_test_control_sets_the_real_to_text_digits() {
    let conn = Connection::open_in_memory().unwrap();
    let text = |sql: &str| match conn.query(sql, &[]).unwrap().rows[0].values()[0].clone() {
        Value::Text(s) => s,
        other => panic!("{sql}: {other:?}"),
    };
    assert_eq!(text("SELECT CAST(1.23-2.34 AS TEXT)"), "-1.1099999999999999");
    assert_eq!(conn.test_control_fp_digits(15), 15);
    assert_eq!(text("SELECT CAST(1.23-2.34 AS TEXT)"), "-1.11");
    assert_eq!(text("SELECT CAST(1.23*2.34 AS TEXT)"), "2.8782");
    assert_eq!(conn.test_control_fp_digits(3), 15);
    assert_eq!(conn.test_control_fp_digits(24), 15);
    assert_eq!(conn.test_control_fp_digits(5), 5);
    assert_eq!(text("SELECT CAST(100000.0/3 AS TEXT)"), "33333.0");
    assert_eq!(text("SELECT CAST(1e20/3 AS TEXT)"), "3.3333e+19");
    assert_eq!(conn.test_control_fp_digits(17), 17);
}

/// parse.y:1563 `expr in_op nm dbnm paren_exprlist`: the right side of IN may be a
/// table-valued function (tabfunc01.test 600 with generate_series; here the one-column
/// pragma_user_version). The C CLI gives the same rows,
/// also from a view.
#[test]
fn in_operator_takes_a_table_valued_function_on_the_right() {
    let conn = Connection::open_in_memory().unwrap();
    for sql in [
        "PRAGMA user_version = 2",
        "CREATE TABLE u(x)",
        "INSERT INTO u VALUES(0),(1),(2),(3)",
        "CREATE VIEW v AS SELECT x FROM u WHERE x IN pragma_user_version",
    ] {
        conn.execute_batch(sql).unwrap();
    }
    let ints = |sql: &str| -> Vec<i64> {
        conn.query(sql, &[])
            .unwrap()
            .rows
            .iter()
            .map(|r| match r.values()[0] {
                Value::Integer(n) => n,
                ref o => panic!("{o:?}"),
            })
            .collect()
    };
    assert_eq!(ints("SELECT x FROM u WHERE x IN pragma_user_version"), [2]);
    assert_eq!(ints("SELECT x FROM u WHERE x IN pragma_user_version"), [2]);
    assert_eq!(ints("SELECT x FROM u WHERE x NOT IN main.pragma_user_version"), [0, 1, 3]);
    assert_eq!(ints("SELECT x FROM v"), [2]);
}
