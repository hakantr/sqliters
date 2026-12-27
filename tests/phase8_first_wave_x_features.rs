//! Integration tests for Phase 8 Wave 6A:
//! - `K10-1` static/compile-time `ExtensionRegistry` & `ExtensionCapabilities`
//! - `ConnectionOpenOptions::safe_defaults()`
//! - All 10 opt-in default-off `x-*` Cargo features + runtime `PRAGMA x_*` toggles
//! - Zero `.db` format breakage & bidirectional interoperability with live C `sqlite3`
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use sqliters::{
    Connection, ConnectionOpenOptions, ErrorCode, ExtensionCapabilities, ExtensionDescriptor,
    ExtensionRegistry, FunctionFlags, RuntimeValue, Value,
};
#[cfg(feature = "x-page-checksum")]
use sqliters::OpenFlags;

#[allow(dead_code)]
static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

#[allow(dead_code)]
struct TempDbDir {
    dir: PathBuf,
}

#[allow(dead_code)]
impl TempDbDir {
    fn new(tag: &str) -> Self {
        let id = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "sqliters-phase8-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp test dir");
        Self { dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

impl Drop for TempDbDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

#[allow(dead_code)]
fn c_sqlite3_bin() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&p) {
            let cand = dir.join("sqlite3");
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let fallback = PathBuf::from("/home/hakan/github/sqliters/target/sqlite-ref/sqlite3");
    if fallback.is_file() {
        return Some(fallback);
    }
    None
}

#[allow(dead_code)]
fn run_c_sqlite3(db_path: &Path, sql: &str) -> String {
    let bin = c_sqlite3_bin().expect("reference C sqlite3 binary not found");
    let out = Command::new(&bin)
        .arg(db_path)
        .arg(sql)
        .output()
        .expect("invoke C sqlite3");
    assert!(
        out.status.success(),
        "C sqlite3 failed ({:?}): stdout={} stderr={}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr),
    );
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn query_single_i64(conn: &Connection, sql: &str) -> i64 {
    let res = conn.query(sql, &[]).expect("query single i64");
    assert_eq!(res.rows.len(), 1, "expected 1 row for `{sql}`");
    res.rows[0].get_i64(0).expect("expected integer cell")
}

#[allow(dead_code)]
fn query_single_str(conn: &Connection, sql: &str) -> String {
    let res = conn.query(sql, &[]).expect("query single str");
    assert_eq!(res.rows.len(), 1, "expected 1 row for `{sql}`");
    res.rows[0].get_str(0).expect("expected text cell").to_owned()
}

// ---------------------------------------------------------------------------------------------
// Always-on tests (run in both default and x-* profiles)
// ---------------------------------------------------------------------------------------------

#[test]
fn k10_1_extension_registry_lifecycle_and_capabilities() {
    let reg = ExtensionRegistry::new();
    assert!(reg.is_empty());

    // Empty name is rejected with SQLITE_MISUSE.
    let bad_desc = ExtensionDescriptor::new("  ", "1.0", ExtensionCapabilities::SCALAR_FUNCTIONS);
    let err = reg.register(bad_desc, |_| Ok(())).unwrap_err();
    assert_eq!(err.code, ErrorCode::Misuse);

    // Register a scalar-function extension.
    reg.register(
        ExtensionDescriptor::new("math_ext", "1.0.0", ExtensionCapabilities::SCALAR_FUNCTIONS)
            .with_description("Provides triple(x)"),
        |conn| {
            conn.create_scalar_function(
                "triple",
                1,
                FunctionFlags::INNOCUOUS | FunctionFlags::DETERMINISTIC,
                |args| {
                    let n = args[0].value.to_integer_lossy();
                    Ok(RuntimeValue::plain(Value::Integer(n * 3)))
                },
            )
        },
    )
    .expect("register math_ext");

    // Register a collation + vtab extension requiring elevated capability.
    reg.register(
        ExtensionDescriptor::new(
            "rev_coll",
            "0.2",
            ExtensionCapabilities::COLLATIONS | ExtensionCapabilities::VIRTUAL_TABLES,
        ),
        |conn| conn.create_collation("REV", |a, b| b.cmp(a)),
    )
    .expect("register rev_coll");

    assert_eq!(reg.len(), 2);
    assert_eq!(reg.get("MATH_EXT").unwrap().version, "1.0.0");
    assert_eq!(
        reg.list().iter().map(|d| d.name.as_str()).collect::<Vec<_>>(),
        vec!["math_ext", "rev_coll"]
    );

    let conn = Connection::open_in_memory().expect("open in-memory");

    // Unknown extension -> SQLITE_NOTFOUND.
    let err = conn.load_registered_extension(&reg, "does_not_exist").unwrap_err();
    assert_eq!(err.code, ErrorCode::NotFound);

    // Disallowed capability -> SQLITE_AUTH.
    let err = conn
        .load_registered_extension_with_caps(
            &reg,
            "rev_coll",
            ExtensionCapabilities::SCALAR_FUNCTIONS | ExtensionCapabilities::COLLATIONS,
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Auth);

    // Allowed capability loads cleanly.
    conn.load_registered_extension_with_caps(
        &reg,
        "math_ext",
        ExtensionCapabilities::SCALAR_FUNCTIONS,
    )
    .expect("load math_ext");
    assert_eq!(query_single_i64(&conn, "SELECT triple(14)"), 42);

    // Bulk `register_allowed` skips disallowed extensions and loads permitted ones.
    let conn2 = Connection::open_in_memory().expect("open conn2");
    let loaded = reg
        .register_allowed(&conn2, ExtensionCapabilities::SCALAR_FUNCTIONS)
        .expect("register_allowed");
    assert_eq!(loaded, vec!["math_ext"]);
    assert_eq!(query_single_i64(&conn2, "SELECT triple(7)"), 21);

    // Full ALL caps loads `rev_coll` too.
    conn2
        .load_registered_extension(&reg, "rev_coll")
        .expect("load rev_coll");
    let rows = conn2
        .query("WITH t(x) AS (VALUES ('a'),('c'),('b')) SELECT x FROM t ORDER BY x COLLATE REV", &[])
        .expect("rev collation query");
    let vals: Vec<_> = rows.rows.iter().map(|r| r.get_str(0).unwrap()).collect();
    assert_eq!(vals, vec!["c", "b", "a"]);

    // Unregister works case-insensitively.
    assert!(reg.unregister("MATH_EXT").is_some());
    assert_eq!(reg.len(), 1);
}

#[test]
fn safe_defaults_builder_enforces_hardened_pragmas_and_u_b10_triggers() {
    let conn = Connection::open_in_memory_with_options(ConnectionOpenOptions::safe_defaults())
        .expect("open with safe_defaults");

    assert_eq!(query_single_i64(&conn, "PRAGMA foreign_keys"), 1);
    assert_eq!(query_single_i64(&conn, "PRAGMA trusted_schema"), 0);
    assert_eq!(query_single_i64(&conn, "PRAGMA recursive_triggers"), 1);

    // DQS disabled: double-quoted string literal in DML must error (not treated as string).
    conn.execute("CREATE TABLE t(id INTEGER PRIMARY KEY, name TEXT);")
        .expect("create t");
    assert!(
        conn.execute(r#"INSERT INTO t VALUES (1, "not_a_column");"#).is_err(),
        "DQS_DML should reject double-quoted literal"
    );

    // U-B10: recursive_triggers = ON ensures INSERT OR REPLACE fires AFTER DELETE trigger.
    conn.execute(
        "CREATE TABLE log(deleted_id INT);
         CREATE TRIGGER tr_del AFTER DELETE ON t BEGIN
             INSERT INTO log VALUES (OLD.id);
         END;
         INSERT INTO t VALUES (1, 'first');
         INSERT OR REPLACE INTO t VALUES (1, 'replaced');",
    )
    .expect("replace with trigger");
    assert_eq!(query_single_i64(&conn, "SELECT COUNT(*) FROM log WHERE deleted_id = 1"), 1);
}

#[test]
fn compile_options_never_leak_x_features() {
    let conn = Connection::open_in_memory().expect("open in-memory");
    let res = conn.query("PRAGMA compile_options", &[]).expect("compile_options");
    for row in &res.rows {
        let opt = row.get_str(0).unwrap_or_default();
        assert!(
            !opt.starts_with("X_") && !opt.starts_with("X-") && !opt.contains("x-"),
            "unexpected x-* compile_option leak: {opt}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// 1. x-safe-defaults
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-safe-defaults")]
#[test]
fn x_safe_defaults_applies_to_default_open_and_can_be_overridden() {
    let conn = Connection::open_in_memory().expect("open_in_memory");
    assert_eq!(query_single_i64(&conn, "PRAGMA foreign_keys"), 1);
    assert_eq!(query_single_i64(&conn, "PRAGMA trusted_schema"), 0);
    assert_eq!(query_single_i64(&conn, "PRAGMA recursive_triggers"), 1);

    // Explicit ConnectionOpenOptions::default() restores C defaults.
    let c_conn = Connection::open_in_memory_with_options(ConnectionOpenOptions::default())
        .expect("open with explicit C defaults");
    assert_eq!(query_single_i64(&c_conn, "PRAGMA foreign_keys"), 0);
    assert_eq!(query_single_i64(&c_conn, "PRAGMA recursive_triggers"), 0);
}

// ---------------------------------------------------------------------------------------------
// 2. x-default-immediate
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-default-immediate")]
#[test]
fn x_default_immediate_locks_immediately_and_pragma_toggles() {
    let tmp = TempDbDir::new("default-immediate");
    let db_path = tmp.path("tx.db");

    let c1 = Connection::open(&db_path).expect("open c1");
    c1.execute("CREATE TABLE kv(k INT PRIMARY KEY, v TEXT); INSERT INTO kv VALUES (1, 'a');")
        .expect("seed");
    let c2 = Connection::open(&db_path).expect("open c2");

    assert_eq!(query_single_str(&c1, "PRAGMA x_default_tx"), "immediate");

    // Bare BEGIN acquires RESERVED write lock immediately: c2 cannot begin a write.
    c1.execute("BEGIN;").expect("c1 bare BEGIN");
    let busy = c2.execute("BEGIN IMMEDIATE;").unwrap_err();
    assert_eq!(busy.code, ErrorCode::Busy, "expected SQLITE_BUSY under x-default-immediate");
    c1.execute("COMMIT;").expect("c1 COMMIT");

    // Explicit BEGIN DEFERRED stays deferred: c2 can still acquire RESERVED write lock!
    c1.execute("BEGIN DEFERRED;").expect("c1 BEGIN DEFERRED");
    c2.execute("BEGIN IMMEDIATE; INSERT INTO kv VALUES (2, 'b'); COMMIT;")
        .expect("c2 write while c1 is deferred and has not read yet");
    c1.execute("COMMIT;").expect("c1 COMMIT");

    // Runtime toggle back to DEFERRED restores exact C bare BEGIN behavior.
    c1.execute("PRAGMA x_default_tx = DEFERRED;").expect("set deferred");
    assert_eq!(query_single_str(&c1, "PRAGMA x_default_tx"), "deferred");
    c1.execute("BEGIN;").expect("c1 bare BEGIN (deferred)");
    c2.execute("BEGIN IMMEDIATE; INSERT INTO kv VALUES (3, 'c'); COMMIT;")
        .expect("c2 write while c1 bare BEGIN is deferred");
    c1.execute("COMMIT;").expect("c1 COMMIT");

    // Toggle back to IMMEDIATE and verify.
    c1.execute("PRAGMA x_default_tx = IMMEDIATE;").expect("set immediate");
    assert_eq!(query_single_str(&c1, "PRAGMA x_default_tx"), "immediate");
}

// ---------------------------------------------------------------------------------------------
// 3. x-page-checksum
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-page-checksum")]
#[test]
fn x_page_checksum_detects_disk_corruption_and_c_interop() {
    let tmp = TempDbDir::new("page-checksum");
    let db_path = tmp.path("cksum.db");

    {
        let conn = Connection::open(&db_path).expect("open cksum db");
        conn.execute(
            "CREATE TABLE items(id INTEGER PRIMARY KEY, payload TEXT);
             INSERT INTO items VALUES (1, zeroblob(0) || 'hello-checksum');
             INSERT INTO items VALUES (2, 'second-row');",
        )
        .expect("seed cksum db");
    }

    // Standard SQLite header byte 20 (reserved bytes per page) must be 8.
    let raw = std::fs::read(&db_path).expect("read db file");
    assert!(raw.len() >= 8192, "expected at least 2 pages");
    assert_eq!(raw[20], 8, "expected 8 reserved checksum bytes per page");

    // `verify_checksum()` SQL function validates a raw page blob.
    {
        let conn = Connection::open(&db_path).expect("reopen cksum db");
        let page1 = raw[..4096].to_vec();
        let res = conn
            .query("SELECT verify_checksum(?1)", &[Value::Blob(page1)])
            .expect("verify_checksum");
        assert_eq!(res.rows[0].get_i64(0), Some(1));
    }

    // C `sqlite3` reads and passes integrity_check on a DB with reserved=8!
    if c_sqlite3_bin().is_some() {
        assert_eq!(run_c_sqlite3(&db_path, "PRAGMA integrity_check;"), "ok");
        assert_eq!(run_c_sqlite3(&db_path, "SELECT COUNT(*) FROM items;"), "2");
    }

    // Flip a byte inside page 2 on disk and verify Rust detects SQLITE_IOERR_DATA!
    let corrupt_path = tmp.path("corrupt.db");
    let mut bad = raw.clone();
    bad[4096 + 100] ^= 0x55;
    std::fs::write(&corrupt_path, &bad).expect("write corrupt db");

    {
        let conn = Connection::open(&corrupt_path).expect("open corrupt db");
        let err = conn.query("SELECT payload FROM items", &[]).unwrap_err();
        assert_eq!(
            err.code,
            ErrorCode::IoErr,
            "expected SQLITE_IOERR on corrupted page, got {err:?}"
        );
    }

    // Opt-out via `enable_page_checksum(false)` leaves reserve byte 20 == 0.
    let plain_path = tmp.path("plain.db");
    {
        let opts = ConnectionOpenOptions::default().enable_page_checksum(false);
        let conn = Connection::open_with_options(
            &plain_path,
            OpenFlags::READWRITE | OpenFlags::CREATE,
            opts,
        )
        .expect("open plain");
        conn.execute("CREATE TABLE p(x INT); INSERT INTO p VALUES (1);")
            .expect("seed plain");
    }
    let plain_raw = std::fs::read(&plain_path).expect("read plain db");
    assert_eq!(plain_raw[20], 0);
}

// ---------------------------------------------------------------------------------------------
// 4. x-detailed-fk-errors
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-detailed-fk-errors")]
#[test]
fn x_detailed_fk_and_check_errors_with_pragma_toggle() {
    let conn = Connection::open_in_memory().expect("open");
    conn.execute(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE parents(id INTEGER PRIMARY KEY);
         CREATE TABLE children(
             id INTEGER PRIMARY KEY,
             parent_id INTEGER CONSTRAINT fk_child_parent REFERENCES parents(id) ON DELETE RESTRICT,
             age INTEGER CHECK (age >= 0),
             score INTEGER CONSTRAINT ck_score CHECK (score <= 100)
         );
         INSERT INTO parents VALUES (10);
         INSERT INTO children VALUES (1, 10, 20, 90);",
    )
    .expect("setup");

    assert_eq!(query_single_i64(&conn, "PRAGMA x_detailed_errors"), 1);

    // 1) Immediate single-row FK violation includes table, column, parent, and constraint name.
    let err = conn
        .execute("INSERT INTO children VALUES (2, 999, 10, 50);")
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);
    assert!(
        err.message.contains("children.parent_id -> parents(id)")
            && err.message.contains("[fk_child_parent]"),
        "expected detailed FK message, got: {}",
        err.message
    );

    // 2) ON DELETE RESTRICT includes FK detail.
    let err = conn.execute("DELETE FROM parents WHERE id = 10;").unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);
    assert!(
        err.message.contains("children.parent_id -> parents(id)"),
        "expected detailed RESTRICT FK message, got: {}",
        err.message
    );

    // 3) Deferred FK violation at COMMIT includes FK detail.
    conn.execute(
        "CREATE TABLE d_child(
             id INT PRIMARY KEY,
             pid INT REFERENCES parents(id) DEFERRABLE INITIALLY DEFERRED
         );",
    )
    .expect("create d_child");
    conn.execute("BEGIN; INSERT INTO d_child VALUES (1, 777);")
        .expect("deferred insert");
    let err = conn.execute("COMMIT;").unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);
    assert!(
        err.message.contains("d_child.pid -> parents(id)"),
        "expected detailed deferred FK message, got: {}",
        err.message
    );
    conn.execute("ROLLBACK;").expect("rollback");

    // 4) Unnamed CHECK includes table name and expression.
    let err = conn
        .execute("INSERT INTO children VALUES (3, 10, -5, 50);")
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);
    assert!(
        err.message.contains("CHECK constraint failed: children (age >= 0)"),
        "expected detailed unnamed CHECK message, got: {}",
        err.message
    );

    // 5) Named CHECK keeps standard named format.
    let err = conn
        .execute("INSERT INTO children VALUES (4, 10, 10, 200);")
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);
    assert_eq!(err.message, "CHECK constraint failed: ck_score");

    // 6) PRAGMA x_detailed_errors = OFF restores exact C messages.
    conn.execute("PRAGMA x_detailed_errors = OFF;").expect("disable detailed");
    assert_eq!(query_single_i64(&conn, "PRAGMA x_detailed_errors"), 0);
    let err = conn
        .execute("INSERT INTO children VALUES (5, 999, 10, 50);")
        .unwrap_err();
    assert_eq!(err.message, "FOREIGN KEY constraint failed");
    let err = conn
        .execute("INSERT INTO children VALUES (6, 10, -1, 50);")
        .unwrap_err();
    assert_eq!(err.message, "CHECK constraint failed: age >= 0");
}

// ---------------------------------------------------------------------------------------------
// 5. x-pk-not-null
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-pk-not-null")]
#[test]
fn x_pk_not_null_rejects_null_non_ipk_and_preserves_ipk() {
    let conn = Connection::open_in_memory().expect("open");
    #[cfg(feature = "x-default-strict")]
    conn.execute("PRAGMA x_strict_tables = OFF;").expect("off");
    conn.execute(
        "CREATE TABLE t_text(id TEXT PRIMARY KEY, v INT);
         CREATE TABLE t_ipk(id INTEGER PRIMARY KEY, v INT);
         CREATE TABLE t_comp(a INT, b INT, PRIMARY KEY(a, b));",
    )
    .expect("create tables");

    assert_eq!(query_single_i64(&conn, "PRAGMA x_strict_pk"), 1);

    // Non-IPK single-column PRIMARY KEY rejects NULL.
    let err = conn.execute("INSERT INTO t_text VALUES (NULL, 1);").unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);
    assert_eq!(err.message, "NOT NULL constraint failed: t_text.id");

    // Composite PRIMARY KEY rejects NULL in any key column.
    let err = conn.execute("INSERT INTO t_comp VALUES (1, NULL);").unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);
    assert_eq!(err.message, "NOT NULL constraint failed: t_comp.b");

    // INTEGER PRIMARY KEY (rowid alias) STILL auto-generates rowid on NULL!
    conn.execute("INSERT INTO t_ipk VALUES (NULL, 42);").expect("ipk null");
    assert_eq!(query_single_i64(&conn, "SELECT id FROM t_ipk"), 1);

    // sqlite_schema SQL is untouched.
    let ddl = query_single_str(
        &conn,
        "SELECT sql FROM sqlite_schema WHERE name = 't_text'",
    );
    assert_eq!(ddl, "CREATE TABLE t_text(id TEXT PRIMARY KEY, v INT)");

    // Runtime opt-out restores C behavior (NULL allowed in non-IPK rowid PK).
    conn.execute("PRAGMA x_strict_pk = OFF;").expect("off");
    assert_eq!(query_single_i64(&conn, "PRAGMA x_strict_pk"), 0);
    conn.execute("INSERT INTO t_text VALUES (NULL, 2);").expect("null allowed when off");
    assert_eq!(query_single_i64(&conn, "SELECT COUNT(*) FROM t_text WHERE id IS NULL"), 1);
}

// ---------------------------------------------------------------------------------------------
// 6. x-strict-fk-ddl
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-strict-fk-ddl")]
#[test]
fn x_strict_fk_ddl_validates_existing_parent_at_create_table() {
    let conn = Connection::open_in_memory().expect("open");
    conn.execute(
        "CREATE TABLE parent_bad(id INT, code INT);
         CREATE TABLE parent_ok(id INT PRIMARY KEY, code INT UNIQUE);",
    )
    .expect("create parents");

    assert_eq!(query_single_i64(&conn, "PRAGMA x_strict_fk_ddl"), 1);

    // Existing parent without UNIQUE/PK on referenced column fails at CREATE TABLE time!
    let err = conn
        .execute("CREATE TABLE child_bad(id INT, pid INT REFERENCES parent_bad(code));")
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Error);
    assert!(
        err.message.contains("foreign key mismatch"),
        "expected foreign key mismatch at DDL time, got: {}",
        err.message
    );

    // Existing parent WITH UNIQUE index succeeds.
    conn.execute("CREATE TABLE child_ok(id INT, pcode INT REFERENCES parent_ok(code));")
        .expect("valid parent FK succeeds");

    // Forward reference to a parent table that does not exist yet is still allowed.
    conn.execute("CREATE TABLE child_fwd(id INT, fid INT REFERENCES future_parent(id));")
        .expect("forward reference allowed");

    // Runtime opt-out restores C deferred DDL validation.
    conn.execute("PRAGMA x_strict_fk_ddl = OFF;").expect("off");
    assert_eq!(query_single_i64(&conn, "PRAGMA x_strict_fk_ddl"), 0);
    conn.execute("CREATE TABLE child_c_compat(id INT, pid INT REFERENCES parent_bad(code));")
        .expect("allowed when x_strict_fk_ddl = OFF");
}

// ---------------------------------------------------------------------------------------------
// 7. x-integrity-check-fk
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-integrity-check-fk")]
#[test]
fn x_full_integrity_check_combines_physical_and_fk_checks() {
    let conn = Connection::open_in_memory().expect("open");
    conn.execute(
        "PRAGMA foreign_keys = OFF;
         CREATE TABLE p(id INTEGER PRIMARY KEY);
         CREATE TABLE c(id INTEGER PRIMARY KEY, pid INTEGER REFERENCES p(id));
         INSERT INTO p VALUES (1);
         INSERT INTO c VALUES (10, 1);",
    )
    .expect("setup");

    // Clean DB: both integrity_check and x_full_integrity_check return "ok".
    assert_eq!(query_single_str(&conn, "PRAGMA integrity_check"), "ok");
    assert_eq!(query_single_str(&conn, "PRAGMA x_full_integrity_check"), "ok");

    // Insert an orphan child row while foreign_keys = OFF.
    conn.execute("INSERT INTO c VALUES (11, 999);").expect("orphan insert");

    // Standard PRAGMA integrity_check stays C-identical ("ok").
    assert_eq!(query_single_str(&conn, "PRAGMA integrity_check"), "ok");

    // Opt-in PRAGMA x_full_integrity_check reports the FK violation!
    let res = conn
        .query("PRAGMA x_full_integrity_check", &[])
        .expect("x_full_integrity_check");
    assert_eq!(res.rows.len(), 1);
    let msg = res.rows[0].get_str(0).unwrap();
    assert!(
        msg.contains("foreign key violation") && msg.contains("c") && msg.contains("p"),
        "expected FK violation report, got: {msg}"
    );
}

// ---------------------------------------------------------------------------------------------
// 8. x-json-strict-keys
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-json-strict-keys")]
#[test]
fn x_json_strict_keys_rejects_duplicates_and_json_dedup_resolves_them() {
    let conn = Connection::open_in_memory().expect("open");
    assert_eq!(query_single_i64(&conn, "PRAGMA x_json_strict_keys"), 1);

    // Duplicate keys rejected by json_valid, json, jsonb, json_set, json_object.
    assert_eq!(
        query_single_i64(&conn, r#"SELECT json_valid('{"a":1,"a":2}')"#),
        0
    );
    // Escaped duplicate key (`\u0061` == `a`) is also caught!
    assert_eq!(
        query_single_i64(&conn, r#"SELECT json_valid('{"a":1,"\u0061":2}')"#),
        0
    );
    // Nested objects with independent keys remain valid.
    assert_eq!(
        query_single_i64(&conn, r#"SELECT json_valid('{"a":{"x":1},"b":{"x":2}}')"#),
        1
    );
    // Nested duplicate is rejected.
    assert_eq!(
        query_single_i64(&conn, r#"SELECT json_valid('{"a":{"x":1,"x":2}}')"#),
        0
    );

    assert!(conn.query(r#"SELECT json('{"a":1,"a":2}')"#, &[]).is_err());
    assert!(conn.query(r#"SELECT jsonb('{"a":1,"a":2}')"#, &[]).is_err());
    assert!(
        conn.query(r#"SELECT json_set('{"a":1,"a":2}', '$.b', 3)"#, &[])
            .is_err()
    );
    assert!(conn.query(r#"SELECT json_object('k', 1, 'k', 2)"#, &[]).is_err());

    // json_dedup() ALWAYS accepts duplicate keys and returns last-value-wins canonical JSON.
    assert_eq!(
        query_single_str(
            &conn,
            r#"SELECT json_dedup('{"a":1,"b":2,"a":3,"c":{"k":10,"k":20}}')"#
        ),
        r#"{"a":3,"b":2,"c":{"k":20}}"#
    );
    assert_eq!(
        query_single_i64(
            &conn,
            r#"SELECT json_valid(json_dedup('{"a":1,"a":2}'))"#
        ),
        1
    );

    // Runtime opt-out restores C behavior (duplicate keys allowed).
    conn.execute("PRAGMA x_json_strict_keys = OFF;").expect("off");
    assert_eq!(query_single_i64(&conn, "PRAGMA x_json_strict_keys"), 0);
    assert_eq!(
        query_single_i64(&conn, r#"SELECT json_valid('{"a":1,"a":2}')"#),
        1
    );
    assert_eq!(
        query_single_str(&conn, r#"SELECT json('{"a":1,"a":2}')"#),
        r#"{"a":1,"a":2}"#
    );
}

// ---------------------------------------------------------------------------------------------
// 9. x-unicode
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-unicode")]
#[test]
fn x_unicode_collation_functions_and_like_pragma() {
    let conn = Connection::open_in_memory().expect("open");
    assert_eq!(query_single_i64(&conn, "PRAGMA x_unicode_like"), 1);

    // Scalar functions: unicode_upper / unicode_lower / unicode_fold.
    assert_eq!(query_single_str(&conn, "SELECT unicode_upper('üğşöçéω')"), "ÜĞŞÖÇÉΩ");
    assert_eq!(query_single_str(&conn, "SELECT unicode_lower('ÜĞŞÖÇÉΩ')"), "üğşöçéω");
    assert_eq!(query_single_str(&conn, "SELECT unicode_fold('Straße')"), "strasse");
    assert_eq!(query_single_str(&conn, "SELECT unicode_fold('Ως')"), "ωσ");

    // UNICODE_NOCASE collation.
    assert_eq!(
        query_single_i64(&conn, "SELECT 'ÜĞŞÖÇÉΩ' = 'üğşöçéω' COLLATE UNICODE_NOCASE"),
        1
    );
    assert_eq!(
        query_single_i64(&conn, "SELECT 'Straße' = 'STRASSE' COLLATE UNICODE_NOCASE"),
        1
    );

    // Unicode LIKE with PRAGMA x_unicode_like = ON (default).
    assert_eq!(query_single_i64(&conn, "SELECT 'ÜĞŞÖÇ' LIKE 'üğşöç'"), 1);
    assert_eq!(query_single_i64(&conn, "SELECT 'Café Ω' LIKE '%fé ω'"), 1);
    assert_eq!(query_single_i64(&conn, "SELECT 'Straße' LIKE 'STRASSE'"), 1);
    assert_eq!(
        query_single_i64(&conn, "SELECT 'Ü_100%' LIKE 'ü!_100!%' ESCAPE '!'"),
        1
    );

    // Runtime toggle back to ASCII-only LIKE restores C behavior.
    conn.execute("PRAGMA x_unicode_like = OFF;").expect("off");
    assert_eq!(query_single_i64(&conn, "PRAGMA x_unicode_like"), 0);
    assert_eq!(query_single_i64(&conn, "SELECT 'ÜĞŞÖÇ' LIKE 'üğşöç'"), 0);
    assert_eq!(query_single_i64(&conn, "SELECT 'ABC' LIKE 'abc'"), 1);
}

// ---------------------------------------------------------------------------------------------
// 10. x-strict-generated-no-subtype
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-strict-generated-no-subtype")]
#[test]
fn x_strict_generated_no_subtype_aligns_virtual_and_stored() {
    let conn = Connection::open_in_memory().expect("open");
    assert_eq!(
        query_single_i64(&conn, "PRAGMA x_strict_generated_no_subtype"),
        1
    );
    conn.execute(
        "CREATE TABLE t(
             j TEXT,
             v TEXT GENERATED ALWAYS AS (json(j)) VIRTUAL,
             s TEXT GENERATED ALWAYS AS (json(j)) STORED
         ) STRICT;
         INSERT INTO t(j) VALUES ('{\"a\":1}');",
    )
    .expect("setup strict table");

    // With x-strict-generated-no-subtype ON, VIRTUAL and STORED produce identical json_array output
    // (no subtype leak from VIRTUAL generated column).
    let v_arr = query_single_str(&conn, "SELECT json_array(v) FROM t");
    let s_arr = query_single_str(&conn, "SELECT json_array(s) FROM t");
    assert_eq!(v_arr, s_arr);
    assert_eq!(v_arr, r#"["{\"a\":1}"]"#);

    // Runtime opt-out restores C subtype propagation on VIRTUAL generated columns.
    conn.execute("PRAGMA x_strict_generated_no_subtype = OFF;")
        .expect("off");
    let v_arr_c = query_single_str(&conn, "SELECT json_array(v) FROM t");
    assert_eq!(v_arr_c, r#"[{"a":1}]"#);
}

// ---------------------------------------------------------------------------------------------
// Full bidirectional C sqlite3 interop test with all Phase 8 Wave 6A features active
// ---------------------------------------------------------------------------------------------

#[cfg(all(
    feature = "x-detailed-fk-errors",
    feature = "x-safe-defaults",
    feature = "x-default-immediate",
    feature = "x-page-checksum",
    feature = "x-pk-not-null",
    feature = "x-strict-fk-ddl",
    feature = "x-integrity-check-fk",
    feature = "x-json-strict-keys",
    feature = "x-unicode",
    feature = "x-strict-generated-no-subtype"
))]
#[test]
fn wave6a_all_features_bidirectional_c_sqlite3_interop() {
    let tmp = TempDbDir::new("c-interop");
    let db_path = tmp.path("interop.db");

    // Disable page checksum for standard-reserve-0 interop check (checksum interop is tested above).
    let opts = ConnectionOpenOptions::safe_defaults()
        .default_begin_immediate(true)
        .enable_page_checksum(false);
    {
        let conn = Connection::open_with_options(
            &db_path,
            OpenFlags::READWRITE | OpenFlags::CREATE,
            opts.clone(),
        )
        .expect("open rust db");
        conn.execute(
            "CREATE TABLE depts(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
             CREATE TABLE users(
                 code TEXT PRIMARY KEY,
                 dept_id INTEGER REFERENCES depts(id),
                 meta TEXT,
                 v_meta TEXT GENERATED ALWAYS AS (json(meta)) VIRTUAL
             ) STRICT;
             INSERT INTO depts VALUES (1, 'Üretim');
             INSERT INTO users(code, dept_id, meta) VALUES ('u1', 1, json_dedup('{\"k\":1,\"k\":2}'));",
        )
        .expect("seed interop db");
        assert_eq!(query_single_str(&conn, "PRAGMA x_full_integrity_check"), "ok");
    }

    // Header byte 20 must be 0 and no custom bytes written anywhere in the 100-byte DB header.
    let raw = std::fs::read(&db_path).expect("read db");
    assert_eq!(&raw[0..16], b"SQLite format 3\0");
    assert_eq!(raw[20], 0);
    assert!(raw[72..92].iter().all(|&b| b == 0), "header reserved zero bytes must stay 0");

    // Live C sqlite3 reads, checks integrity, and inserts a new row.
    if c_sqlite3_bin().is_some() {
        assert_eq!(run_c_sqlite3(&db_path, "PRAGMA integrity_check;"), "ok");
        assert_eq!(
            run_c_sqlite3(&db_path, "SELECT code, meta FROM users ORDER BY code;"),
            r#"u1|{"k":2}"#
        );
        run_c_sqlite3(
            &db_path,
            r#"PRAGMA foreign_keys = ON; INSERT INTO users(code, dept_id, meta) VALUES ('u2', 1, '{"k":9}');"#,
        );

        // Rust reopens and reads back the C-written row with full integrity + unicode LIKE!
        let conn = Connection::open_with_options(
            &db_path,
            OpenFlags::READWRITE | OpenFlags::CREATE,
            opts,
        )
        .expect("reopen rust db");
        assert_eq!(query_single_str(&conn, "PRAGMA x_full_integrity_check"), "ok");
        assert_eq!(query_single_i64(&conn, "SELECT COUNT(*) FROM users"), 2);
        assert_eq!(
            query_single_str(&conn, "SELECT name FROM depts WHERE name LIKE 'üretim'"),
            "Üretim"
        );
    }
}
