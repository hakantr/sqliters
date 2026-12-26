//! F1.14 public `Connection`/`Statement`/`Row` C-API alignment and C-47 lossless `RawText`
//! boundary verification tests.

use std::process::Command;

use sqliters::{Connection, StepResult, StorageClass, Value};

#[test]
fn test_c47_invalid_utf8_flows_losslessly_across_sql_functions_tables_and_statement_api() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute("CREATE TABLE raw_t(id INTEGER PRIMARY KEY, t TEXT)").unwrap();

    // 1. CAST(x'ff61' AS TEXT) through Statement / Row / Value APIs (no U+FFFD corruption)
    let mut stmt = conn.prepare_v2("SELECT CAST(x'ff61' AS TEXT) AS raw_col").unwrap();
    assert_eq!(stmt.column_count(), 1);
    assert_eq!(stmt.column_name(0), Some("raw_col"));
    assert_eq!(stmt.data_count(), 0);

    let StepResult::Row(row) = stmt.step().unwrap() else {
        panic!("expected a result row");
    };
    assert_eq!(stmt.data_count(), 1);
    assert_eq!(stmt.column_type(0), StorageClass::Text);
    assert_eq!(row.column_type(0), StorageClass::Text);
    assert_eq!(stmt.column_text_bytes(0).as_deref(), Some(&[0xFF, 0x61][..]));
    assert_eq!(row.get_text_bytes(0), Some(&[0xFF, 0x61][..]));
    assert_eq!(row.column_text_bytes(0).as_deref(), Some(&[0xFF, 0x61][..]));
    assert_eq!(stmt.column_bytes(0), 2);
    assert_eq!(row.column_bytes(0), 2);
    assert_eq!(
        stmt.column_value(0).and_then(Value::as_text_bytes),
        Some(&[0xFF, 0x61][..])
    );
    assert!(matches!(stmt.column_value(0), Some(Value::RawText(b)) if b == &[0xFF, 0x61]));
    assert_eq!(stmt.step().unwrap(), StepResult::Done);
    assert_eq!(stmt.data_count(), 0);

    // 2. Round-trip via bind_raw_text -> table record -> SELECT
    let mut ins = conn.prepare_v2("INSERT INTO raw_t(id, t) VALUES (?1, ?2)").unwrap();
    ins.bind_int(1, 1).unwrap().bind_raw_text(2, vec![0xFF, 0x61, 0x80]).unwrap();
    assert_eq!(ins.step().unwrap(), StepResult::Done);
    ins.reset().unwrap();
    ins.bind_int(1, 2).unwrap().bind_raw_text(2, vec![0xFE, 0x62]).unwrap();
    assert_eq!(ins.step().unwrap(), StepResult::Done);

    let res = conn.query("SELECT t, hex(t), octet_length(t) FROM raw_t ORDER BY id", &[]).unwrap();
    assert_eq!(res.rows[0].get_text_bytes(0), Some(&[0xFF, 0x61, 0x80][..]));
    assert_eq!(res.rows[0].get_str(1), Some("FF6180"));
    assert_eq!(res.rows[0].get_i64(2), Some(3));
    assert_eq!(res.rows[1].get_text_bytes(0), Some(&[0xFE, 0x62][..]));

    // 3. Built-in SQL functions must preserve invalid UTF-8 bytes without turning them into U+FFFD
    let fn_row = conn
        .query_row(
            "SELECT
                CAST(x'ff61' AS TEXT) || CAST(x'fe62' AS TEXT),
                printf(CAST(x'ff2573' AS TEXT), CAST(x'fe62' AS TEXT)),
                quote(CAST(x'ff61' AS TEXT)),
                upper(CAST(x'ff61' AS TEXT)),
                lower(CAST(x'ff41' AS TEXT)),
                trim(CAST(x'20ff6120' AS TEXT)),
                replace(CAST(x'ff61ff' AS TEXT), 'a', CAST(x'fe' AS TEXT)),
                (SELECT group_concat(t, ':') FROM raw_t),
                (SELECT group_concat(t, CAST(x'fe' AS TEXT)) FROM raw_t)",
            &[],
        )
        .unwrap()
        .unwrap();

    assert_eq!(fn_row.get_text_bytes(0), Some(&[0xFF, 0x61, 0xFE, 0x62][..]));
    assert_eq!(fn_row.get_text_bytes(1), Some(&[0xFF, 0xFE, 0x62][..]));
    assert_eq!(fn_row.get_text_bytes(2), Some(&[b'\'', 0xFF, b'a', b'\''][..]));
    assert_eq!(fn_row.get_text_bytes(3), Some(&[0xFF, b'A'][..]));
    assert_eq!(fn_row.get_text_bytes(4), Some(&[0xFF, b'a'][..]));
    assert_eq!(fn_row.get_text_bytes(5), Some(&[0xFF, b'a'][..]));
    assert_eq!(fn_row.get_text_bytes(6), Some(&[0xFF, 0xFE, 0xFF][..]));
    assert_eq!(
        fn_row.get_text_bytes(7),
        Some(&[0xFF, 0x61, 0x80, b':', 0xFE, 0x62][..])
    );
    assert_eq!(
        fn_row.get_text_bytes(8),
        Some(&[0xFF, 0x61, 0x80, 0xFE, 0xFE, 0x62][..])
    );
}

#[test]
fn test_c47_json_lone_surrogate_preserves_raw_utf8_bytes() {
    let conn = Connection::open_in_memory().unwrap();
    let expected_surrogate = &[0xED, 0xA0, 0xBD][..];

    let row = conn
        .query_row(
            r#"SELECT json_extract('"\ud83d"', '$'), hex(json_extract('"\ud83d"', '$'))"#,
            &[],
        )
        .unwrap()
        .unwrap();
    assert_eq!(row.column_type(0), StorageClass::Text);
    assert_eq!(row.get_text_bytes(0), Some(expected_surrogate));
    assert_eq!(row.get_str(1), Some("EDA0BD"));

    // json_each key on a lone surrogate object key preserves [0xED, 0xA0, 0xBD]; fullkey keeps the JSON escape.
    let each_row = conn
        .query_row(
            r#"SELECT key, fullkey FROM json_each('{"\ud83d": 42}')"#,
            &[],
        )
        .unwrap()
        .unwrap();
    assert_eq!(each_row.get_text_bytes(0), Some(expected_surrogate));
    assert_eq!(each_row.get_str(1), Some(r#"$."\ud83d""#));

    // json_each fullkey/key/json on raw invalid UTF-8 JSON text must preserve 0xFF without U+FFFD
    let raw_each = conn
        .query_row(
            "SELECT key, fullkey, json FROM json_each(CAST(x'7b22ff61223a34327d' AS TEXT))",
            &[],
        )
        .unwrap()
        .unwrap();
    assert_eq!(raw_each.get_text_bytes(0), Some(&[0xFF, b'a'][..]));
    let fullkey = raw_each.get_text_bytes(1).expect("raw fullkey");
    assert!(
        fullkey.windows(2).any(|w| w == [0xFF, b'a']),
        "fullkey must preserve raw 0xFF 0x61 bytes, got {fullkey:02x?}"
    );
    assert!(
        !fullkey.windows(3).any(|w| w == [0xEF, 0xBF, 0xBD]),
        "fullkey must not contain U+FFFD"
    );
    assert_eq!(
        raw_each.get_text_bytes(2),
        Some(&b"{\"\xffa\":42}"[..])
    );
}

#[test]
fn test_c47_cli_outputs_raw_text_without_utf8_replacement() {
    // Only run when the CLI binary is already built next to the test target.
    let bin = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target/debug/sqliters");
    if !bin.exists() {
        return;
    }
    let out = Command::new(&bin)
        .args([":memory:", "SELECT CAST(x'ff61' AS TEXT);"])
        .output()
        .expect("run sqliters cli");
    assert!(out.status.success(), "stderr: {:?}", out.stderr);
    assert_eq!(out.stdout, b"\xffa\n");

    let out2 = Command::new(&bin)
        .args([":memory:", r#"SELECT json_extract('"\ud83d"', '$');"#])
        .output()
        .expect("run sqliters cli json lone surrogate");
    assert!(out2.status.success(), "stderr: {:?}", out2.stderr);
    assert_eq!(out2.stdout, b"\xed\xa0\xbd\n");
}

#[test]
fn test_f1_14_public_c_api_alignment() {
    let conn = Connection::open_in_memory().unwrap();
    assert!(conn.get_autocommit());
    conn.execute("CREATE TABLE items(id INTEGER PRIMARY KEY, n INTEGER, f REAL, s TEXT, b BLOB)")
        .unwrap();

    let mut ins = conn
        .prepare_v3("INSERT INTO items VALUES (?1, ?2, ?3, ?4, ?5)", 0)
        .unwrap();
    ins.bind_int64(1, 10)
        .unwrap()
        .bind_int(2, -42)
        .unwrap()
        .bind_double(3, 3.25)
        .unwrap()
        .bind_text(4, "hello")
        .unwrap()
        .bind_blob(5, vec![1u8, 2, 3])
        .unwrap();
    assert_eq!(ins.step().unwrap(), StepResult::Done);
    assert_eq!(conn.last_insert_rowid(), 10);
    assert_eq!(conn.changes(), 1);
    assert_eq!(conn.changes64(), 1);
    assert_eq!(conn.total_changes(), 1);
    assert_eq!(conn.total_changes64(), 1);

    ins.reset().unwrap();
    ins.clear_bindings().unwrap();
    ins.bind_int64(1, 11).unwrap().bind_null(2).unwrap();
    assert_eq!(ins.step().unwrap(), StepResult::Done);
    assert_eq!(conn.total_changes64(), 2);

    let mut sel = conn
        .prepare_v2("SELECT id, n, f, s, b FROM items ORDER BY id")
        .unwrap();
    assert_eq!(sel.column_count(), 5);
    assert_eq!(sel.column_name(0), Some("id"));
    assert_eq!(sel.column_name(4), Some("b"));
    assert_eq!(sel.column_name(5), None);

    assert!(matches!(sel.step().unwrap(), StepResult::Row(_)));
    assert_eq!(sel.data_count(), 5);
    assert_eq!(sel.column_type(0), StorageClass::Integer);
    assert_eq!(sel.column_int64(0), 10);
    assert_eq!(sel.column_int(1), -42);
    assert_eq!(sel.column_double(2), 3.25);
    assert_eq!(sel.column_text(3).as_deref(), Some("hello"));
    assert_eq!(sel.column_text_bytes(3).as_deref(), Some(&b"hello"[..]));
    assert_eq!(sel.column_bytes(3), 5);
    assert_eq!(sel.column_blob(4).as_deref(), Some(&[1u8, 2, 3][..]));
    assert_eq!(sel.column_bytes(4), 3);
    assert_eq!(sel.column_value(0), Some(&Value::Integer(10)));

    assert!(matches!(sel.step().unwrap(), StepResult::Row(_)));
    assert_eq!(sel.column_type(1), StorageClass::Null);
    assert_eq!(sel.column_text(1), None);
    assert_eq!(sel.column_text_bytes(1), None);
    assert_eq!(sel.column_blob(1), None);
    assert_eq!(sel.column_bytes(1), 0);

    assert_eq!(sel.step().unwrap(), StepResult::Done);
    assert!(sel.stmt_status(4, false) >= 1); // SQLITE_STMTSTATUS_VM_STEP
    let (cur, hi) = conn.db_status(1, false).unwrap(); // SQLITE_DBSTATUS_CACHE_USED
    assert!(cur >= 0 && hi >= 0);
}
