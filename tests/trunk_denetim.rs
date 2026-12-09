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
