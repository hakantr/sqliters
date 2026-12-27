//! Integration tests for Phase 8 Wave 6B (all 5 second-wave packages / 8 opt-in `x-*` features):
//! 1. `x-rich-alter-table` (`U-C07` / `U-D02`)
//! 2. `x-resource-governor` (`K10-2`), `x-reader-timeout` (`U-C04a`), `x-cdc` (`K10-3`)
//! 3. `x-deferred-unique` (`U-B08`)
//! 4. `x-default-strict` (`U-C06a`), `x-uuid` (`U-D04a`)
//! 5. `x-sql-qualify` (`U-D08` + persistent `VIEW`/`TRIGGER` C schema guard)
//! Plus bidirectional `.db` interoperability with live C `target/sqlite-ref/sqlite3`.
#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

#[allow(unused_imports)]
use sqliters::{Connection, ConnectionOpenOptions, ErrorCode, OpenFlags, Value};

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
            "sqliters-phase8-w6b-{tag}-{}-{id}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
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

#[allow(dead_code)]
fn run_c_sqlite3_expect_err(db_path: &Path, sql: &str) -> String {
    let bin = c_sqlite3_bin().expect("reference C sqlite3 binary not found");
    let out = Command::new(&bin)
        .arg(db_path)
        .arg(sql)
        .output()
        .expect("invoke C sqlite3");
    assert!(
        !out.status.success(),
        "expected C sqlite3 failure for `{sql}`, but succeeded: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    String::from_utf8_lossy(&out.stderr).trim().to_owned()
}

#[allow(dead_code)]
fn query_i64(conn: &Connection, sql: &str) -> i64 {
    let res = conn.query(sql, &[]).expect("query i64");
    assert_eq!(res.rows.len(), 1, "expected 1 row for `{sql}`");
    res.rows[0].get_i64(0).expect("expected integer cell")
}

#[allow(dead_code)]
fn query_str(conn: &Connection, sql: &str) -> String {
    let res = conn.query(sql, &[]).expect("query str");
    assert_eq!(res.rows.len(), 1, "expected 1 row for `{sql}`");
    res.rows[0].get_str(0).expect("expected text cell").to_owned()
}

#[allow(dead_code)]
fn open_plain_disk(path: &Path) -> Connection {
    let opts = ConnectionOpenOptions::default().enable_page_checksum(false);
    Connection::open_with_options(path, OpenFlags::READWRITE | OpenFlags::CREATE, opts)
        .expect("open disk db")
}

// ---------------------------------------------------------------------------------------------
// Always-on sanity check
// ---------------------------------------------------------------------------------------------

#[test]
fn wave6b_compile_options_never_leak_x_features() {
    let conn = Connection::open_in_memory().expect("open in-memory");
    let res = conn
        .query("PRAGMA compile_options", &[])
        .expect("compile_options");
    for row in &res.rows {
        let opt = row.get_str(0).unwrap_or_default();
        assert!(
            !opt.starts_with("X_") && !opt.starts_with("X-") && !opt.contains("x-"),
            "unexpected x-* compile_option leak: {opt}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Paket 1: x-rich-alter-table
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-rich-alter-table")]
#[test]
fn x_rich_alter_table_all_ops_atomic_rollback_and_c_interop() {
    let tmp = TempDbDir::new("rich-alter");
    let db_path = tmp.path("mig.db");
    let conn = open_plain_disk(&db_path);

    // Explicitly disable x_strict_tables when x-default-strict is also enabled so we test both
    // flexible and STRICT tables cleanly.
    #[cfg(feature = "x-default-strict")]
    conn.execute("PRAGMA x_strict_tables = OFF;").expect("off");

    assert_eq!(query_i64(&conn, "PRAGMA x_rich_alter_table"), 1);

    conn.execute(
        "PRAGMA foreign_keys = ON;
         CREATE TABLE depts(id INTEGER PRIMARY KEY, title TEXT NOT NULL);
         INSERT INTO depts VALUES (1, 'Eng'), (2, 'Ops');
         CREATE TABLE emp(
             id INTEGER PRIMARY KEY,
             name TEXT,
             email TEXT,
             dept_id INTEGER,
             salary INTEGER
         );
         CREATE INDEX idx_emp_name ON emp(name);
         CREATE TABLE audit(msg TEXT);
         CREATE TRIGGER tr_emp_ins AFTER INSERT ON emp BEGIN
             INSERT INTO audit VALUES ('ins:' || NEW.name);
         END;
         INSERT INTO emp VALUES (1, 'Ada', 'ada@ex.com', 1, 100);
         INSERT INTO emp VALUES (2, 'Grace', NULL, 2, 120);",
    )
    .expect("seed");

    // 1) SET NOT NULL fails atomically when existing data has NULL -> table, index, trigger intact!
    let err = conn
        .execute("ALTER TABLE emp ALTER COLUMN email SET NOT NULL;")
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);
    assert_eq!(query_i64(&conn, "SELECT COUNT(*) FROM emp"), 2);
    assert_eq!(
        query_i64(
            &conn,
            "SELECT COUNT(*) FROM sqlite_schema WHERE type='index' AND name='idx_emp_name'"
        ),
        1
    );

    // Fix NULL email, then SET NOT NULL succeeds and preserves index + trigger.
    conn.execute("UPDATE emp SET email = 'grace@ex.com' WHERE id = 2;")
        .expect("fix email");
    conn.execute("ALTER TABLE emp ALTER COLUMN email SET NOT NULL;")
        .expect("set not null");
    assert!(
        conn.execute("INSERT INTO emp VALUES (3, 'Linus', NULL, 1, 90);")
            .is_err()
    );

    // Trigger still fires after table rebuild!
    conn.execute("INSERT INTO emp VALUES (3, 'Linus', 'linus@ex.com', 1, 90);")
        .expect("insert after rebuild");
    assert_eq!(
        query_i64(&conn, "SELECT COUNT(*) FROM audit WHERE msg = 'ins:Linus'"),
        1
    );

    // 2) DROP NOT NULL restores nullability.
    conn.execute("ALTER TABLE emp ALTER email DROP NOT NULL;")
        .expect("drop not null");
    conn.execute("INSERT INTO emp VALUES (4, 'Ken', NULL, 1, 80);")
        .expect("null allowed after drop not null");

    // 3) SET DEFAULT / DROP DEFAULT.
    conn.execute("ALTER TABLE emp ALTER COLUMN salary SET DEFAULT 50;")
        .expect("set default");
    conn.execute("INSERT INTO emp(id, name, dept_id) VALUES (5, 'Dennis', 2);")
        .expect("insert with default");
    assert_eq!(query_i64(&conn, "SELECT salary FROM emp WHERE id = 5"), 50);

    conn.execute("ALTER TABLE emp ALTER COLUMN salary DROP DEFAULT;")
        .expect("drop default");
    conn.execute("INSERT INTO emp(id, name, dept_id) VALUES (6, 'Brian', 2);")
        .expect("insert without default");
    assert_eq!(
        query_i64(&conn, "SELECT salary IS NULL FROM emp WHERE id = 6"),
        1
    );
    conn.execute("UPDATE emp SET salary = 60 WHERE id = 6;")
        .expect("fill salary");

    // 4) ADD CONSTRAINT CHECK / UNIQUE / FOREIGN KEY + atomic rollback on violation.
    assert!(
        conn.execute("ALTER TABLE emp ADD CONSTRAINT ck_sal CHECK (salary > 1000);")
            .is_err(),
        "CHECK violated by existing rows must roll back"
    );
    conn.execute("ALTER TABLE emp ADD CONSTRAINT ck_sal CHECK (salary > 0);")
        .expect("add check");
    assert!(
        conn.execute("INSERT INTO emp VALUES (7, 'Bad', NULL, 1, -5);")
            .is_err()
    );

    conn.execute("ALTER TABLE emp ADD CONSTRAINT uq_email UNIQUE (email);")
        .expect("add unique");
    assert!(
        conn.execute("INSERT INTO emp VALUES (7, 'Dup', 'ada@ex.com', 1, 50);")
            .is_err()
    );

    conn.execute(
        "ALTER TABLE emp ADD CONSTRAINT fk_dept FOREIGN KEY (dept_id) REFERENCES depts(id);",
    )
    .expect("add fk");
    assert!(
        conn.execute("INSERT INTO emp VALUES (7, 'BadDept', 'x@ex.com', 999, 50);")
            .is_err()
    );

    // 5) DROP CONSTRAINT removes named constraint (and errors on unknown constraint).
    assert!(
        conn.execute("ALTER TABLE emp DROP CONSTRAINT no_such_ck;")
            .is_err()
    );
    conn.execute("ALTER TABLE emp DROP CONSTRAINT ck_sal;")
        .expect("drop ck_sal");
    conn.execute("INSERT INTO emp VALUES (7, 'NegAllowed', 'neg@ex.com', 1, -5);")
        .expect("negative salary allowed after drop constraint");

    // 6) SET DATA TYPE on STRICT table (with atomic rollback on incompatible data).
    conn.execute(
        "CREATE TABLE metrics(id INTEGER PRIMARY KEY, val TEXT) STRICT;
         INSERT INTO metrics VALUES (1, '42'), (2, 'not_an_int');",
    )
    .expect("seed metrics");
    assert!(
        conn.execute("ALTER TABLE metrics ALTER COLUMN val SET DATA TYPE INTEGER;")
            .is_err(),
        "STRICT type change with non-integer text must roll back"
    );
    assert_eq!(query_i64(&conn, "SELECT COUNT(*) FROM metrics"), 2);
    conn.execute("UPDATE metrics SET val = '99' WHERE id = 2;")
        .expect("make numeric");
    conn.execute("ALTER TABLE metrics ALTER COLUMN val TYPE INTEGER;")
        .expect("change type to INTEGER");
    assert!(
        conn.execute("INSERT INTO metrics VALUES (3, 'abc');")
            .is_err()
    );
    assert_eq!(query_i64(&conn, "SELECT SUM(val) FROM metrics"), 141);

    // 7) PRAGMA x_rich_alter_table = OFF restores standard C SQLite 3.56.0 behavior.
    conn.execute("PRAGMA x_rich_alter_table = OFF;").expect("off");
    assert_eq!(query_i64(&conn, "PRAGMA x_rich_alter_table"), 0);
    assert!(
        conn.execute("ALTER TABLE emp ALTER COLUMN name SET DATA TYPE TEXT;")
            .is_err()
    );
    assert!(
        conn.execute("ALTER TABLE emp ALTER COLUMN name SET DEFAULT 'anon';")
            .is_err()
    );

    // 8) Live C sqlite3 opens migrated DB, checks integrity, reads & writes cleanly!
    drop(conn);
    if c_sqlite3_bin().is_some() {
        assert_eq!(run_c_sqlite3(&db_path, "PRAGMA integrity_check;"), "ok");
        assert_eq!(run_c_sqlite3(&db_path, "SELECT COUNT(*) FROM emp;"), "7");
        run_c_sqlite3(
            &db_path,
            "PRAGMA foreign_keys = ON; INSERT INTO emp VALUES (8, 'FromC', 'c@ex.com', 2, 75);",
        );
        let conn2 = open_plain_disk(&db_path);
        assert_eq!(query_i64(&conn2, "SELECT COUNT(*) FROM emp"), 8);
    }
}

// ---------------------------------------------------------------------------------------------
// Paket 2a: x-resource-governor (K10-2)
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-resource-governor")]
#[test]
fn x_resource_governor_steps_rows_timeout_memory_and_recovery() {
    use std::time::Duration;
    use sqliters::QueryLimits;

    let conn = Connection::open_in_memory().expect("open");

    // 1) max_vm_steps via Rust API + PRAGMA readback
    conn.set_query_limits(Some(QueryLimits {
        max_vm_steps: Some(250),
        ..QueryLimits::default()
    }));
    assert_eq!(query_i64(&conn, "PRAGMA x_max_vm_steps"), 250);
    let err = conn
        .query(
            "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 10000) SELECT SUM(x) FROM cnt",
            &[],
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Interrupt);
    assert!(err.message.contains("max_vm_steps"), "got: {}", err.message);

    // 2) max_result_rows via PRAGMA
    conn.execute("PRAGMA x_max_vm_steps = 0; PRAGMA x_max_result_rows = 5;")
        .expect("set rows pragma");
    assert_eq!(conn.query_limits().unwrap().max_result_rows, Some(5));
    let err = conn
        .query(
            "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 50) SELECT x FROM cnt",
            &[],
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Interrupt);
    assert!(
        err.message.contains("max_result_rows"),
        "got: {}",
        err.message
    );

    // 3) max_elapsed via PRAGMA x_query_timeout_ms
    conn.execute("PRAGMA x_max_result_rows = 0; PRAGMA x_query_timeout_ms = 20;")
        .expect("set timeout pragma");
    assert_eq!(query_i64(&conn, "PRAGMA x_query_timeout_ms"), 20);
    let err = conn
        .query(
            "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 5000000) SELECT COUNT(*) FROM cnt",
            &[],
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Interrupt);
    assert!(err.message.contains("timed out"), "got: {}", err.message);

    // 4) max_memory_bytes returns ErrorCode::NoMem
    conn.set_query_limits(Some(QueryLimits {
        max_memory_bytes: Some(16 * 1024),
        ..QueryLimits::default()
    }));
    let err = conn
        .query(
            "WITH RECURSIVE s(x) AS (SELECT 'aaaaaaaa' UNION ALL SELECT x || x FROM s WHERE length(x) < 200000) SELECT length(x) FROM s",
            &[],
        )
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::NoMem);

    // 5) Clear limits -> connection is completely healthy!
    conn.set_query_limits(None);
    assert!(conn.query_limits().is_none());
    assert_eq!(
        query_i64(
            &conn,
            "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 100) SELECT SUM(x) FROM cnt"
        ),
        5050
    );
    let _ = Duration::from_millis(1);
}

// ---------------------------------------------------------------------------------------------
// Paket 2b: x-reader-timeout (U-C04a)
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-reader-timeout")]
#[test]
fn x_reader_timeout_releases_wal_snapshot_for_truncate_checkpoint() {
    use std::time::Duration;

    let tmp = TempDbDir::new("reader-timeout");
    let db_path = tmp.path("wal.db");

    let writer = open_plain_disk(&db_path);
    assert_eq!(query_str(&writer, "PRAGMA journal_mode = WAL"), "wal");
    writer
        .execute("CREATE TABLE logs(id INTEGER PRIMARY KEY, msg TEXT); INSERT INTO logs VALUES (1, 'init');")
        .expect("seed");
    let _ = writer.query("PRAGMA wal_checkpoint(TRUNCATE)", &[]).expect("init ckpt");

    let reader = open_plain_disk(&db_path);
    reader
        .execute("PRAGMA x_reader_timeout_ms = 35;")
        .expect("set reader timeout");
    assert_eq!(reader.reader_timeout(), Some(Duration::from_millis(35)));
    assert_eq!(query_i64(&reader, "PRAGMA x_reader_timeout_ms"), 35);

    // Reader opens an explicit read snapshot in WAL mode.
    reader.execute("BEGIN DEFERRED;").expect("begin deferred");
    assert_eq!(query_i64(&reader, "SELECT COUNT(*) FROM logs"), 1);

    // Writer commits new frames while reader holds old WAL snapshot.
    writer
        .execute("INSERT INTO logs VALUES (2, 'w1'), (3, 'w2');")
        .expect("writer insert");

    // Before timeout expires, TRUNCATE checkpoint cannot reset WAL past reader's read mark.
    let ckpt_blocked = writer
        .query("PRAGMA wal_checkpoint(TRUNCATE)", &[])
        .expect("ckpt blocked");
    let busy_before = ckpt_blocked.rows[0].get_i64(0).unwrap();
    assert_eq!(busy_before, 1, "expected WAL TRUNCATE checkpoint to be blocked by active reader");

    // Sleep past reader_timeout; reader's next query times out and releases its WAL read lock!
    std::thread::sleep(Duration::from_millis(55));
    let err = reader.query("SELECT COUNT(*) FROM logs", &[]).unwrap_err();
    assert_eq!(err.code, ErrorCode::Interrupt);
    assert!(
        err.message.contains("reader transaction timed out"),
        "got: {}",
        err.message
    );

    // Now writer's TRUNCATE checkpoint succeeds completely!
    let ckpt_ok = writer
        .query("PRAGMA wal_checkpoint(TRUNCATE)", &[])
        .expect("ckpt ok");
    assert_eq!(ckpt_ok.rows[0].get_i64(0), Some(0), "busy must be 0 after reader timeout");
    assert_eq!(ckpt_ok.rows[0].get_i64(1), Some(0), "log frames must be truncated to 0");

    // Reader connection remains usable for fresh queries!
    assert_eq!(query_i64(&reader, "SELECT COUNT(*) FROM logs"), 3);
}

// ---------------------------------------------------------------------------------------------
// Paket 2c: x-cdc (K10-3)
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-cdc")]
#[test]
fn x_cdc_transactional_commit_rollback_savepoint_filter_and_backpressure() {
    use std::time::Duration;
    use sqliters::{CdcFilter, CdcOperation};

    let conn = Connection::open_in_memory().expect("open");
    conn.execute(
        "CREATE TABLE orders(id INTEGER PRIMARY KEY, item TEXT, qty INTEGER);
         CREATE TABLE audit(id INTEGER PRIMARY KEY, note TEXT);",
    )
    .expect("create tables");

    let orders_sub = conn.subscribe_cdc(CdcFilter::tables(["orders"]));
    let tiny_sub = conn.subscribe_cdc(CdcFilter::all().with_max_buffer(2));

    // 1) Rolled-back transaction must NEVER emit events!
    conn.execute(
        "BEGIN;
         INSERT INTO orders VALUES (1, 'book', 2);
         UPDATE orders SET qty = 5 WHERE id = 1;
         DELETE FROM orders WHERE id = 1;",
    )
    .expect("uncommitted dml");
    assert!(orders_sub.try_recv().is_none(), "uncommitted events must not be visible");
    conn.execute("ROLLBACK;").expect("rollback");
    assert!(orders_sub.try_recv().is_none(), "rolled-back events must never leak");

    // 2) SAVEPOINT + ROLLBACK TO sp must discard only savepoint mutations!
    conn.execute(
        "BEGIN;
         INSERT INTO orders VALUES (10, 'pen', 3);
         SAVEPOINT sp1;
         INSERT INTO orders VALUES (11, 'rolled_back', 9);
         UPDATE orders SET qty = 99 WHERE id = 10;
         ROLLBACK TO sp1;
         RELEASE sp1;
         INSERT INTO audit VALUES (1, 'logged');
         COMMIT;",
    )
    .expect("savepoint commit");

    // `orders_sub` must see ONLY the committed insert of row 10 (NOT row 11, NOT update, NOT audit).
    let ev = orders_sub
        .recv_timeout(Duration::from_millis(50))
        .expect("committed insert event");
    assert_eq!(ev.db_name, "main");
    assert_eq!(ev.table_name, "orders");
    assert_eq!(ev.op, CdcOperation::Insert);
    assert_eq!(ev.rowid, 10);
    assert!(ev.old_values.is_none());
    assert_eq!(
        ev.new_values,
        Some(vec![
            Value::Integer(10),
            Value::Text("pen".to_owned()),
            Value::Integer(3),
        ])
    );
    assert_eq!(ev.commit_seq, 1);
    assert!(orders_sub.try_recv().is_none());

    // 3) UPDATE & DELETE deliver exact old_values and new_values on COMMIT.
    conn.execute(
        "BEGIN;
         UPDATE orders SET qty = 7 WHERE id = 10;
         DELETE FROM orders WHERE id = 10;
         COMMIT;",
    )
    .expect("upd + del");
    let batch = orders_sub.drain();
    assert_eq!(batch.len(), 2);
    assert_eq!(batch[0].op, CdcOperation::Update);
    assert_eq!(batch[0].commit_seq, 2);
    assert_eq!(
        batch[0].old_values,
        Some(vec![
            Value::Integer(10),
            Value::Text("pen".to_owned()),
            Value::Integer(3),
        ])
    );
    assert_eq!(
        batch[0].new_values,
        Some(vec![
            Value::Integer(10),
            Value::Text("pen".to_owned()),
            Value::Integer(7),
        ])
    );
    assert_eq!(batch[1].op, CdcOperation::Delete);
    assert_eq!(batch[1].old_values, batch[0].new_values);
    assert!(batch[1].new_values.is_none());

    // 4) Backpressure on `tiny_sub` (capacity 2): 4 total committed events across both commits ->
    // 2 kept + 2 dropped.
    assert_eq!(tiny_sub.dropped_count(), 2);
    assert_eq!(tiny_sub.drain().len(), 2);

    // 5) Unsubscribe stops future deliveries.
    orders_sub.unsubscribe();
    conn.execute("INSERT INTO orders VALUES (20, 'after_unsub', 1);")
        .expect("insert after unsub");
    assert!(orders_sub.try_recv().is_none());
}

// ---------------------------------------------------------------------------------------------
// Paket 3: x-deferred-unique (U-B08)
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-deferred-unique")]
#[test]
fn x_deferred_unique_allows_swaps_and_rolls_back_real_duplicates() {
    let conn = Connection::open_in_memory().expect("open");
    assert_eq!(query_i64(&conn, "PRAGMA x_deferred_unique"), 1);

    conn.execute(
        "CREATE TABLE items(id INTEGER PRIMARY KEY, pos INTEGER NOT NULL UNIQUE);
         INSERT INTO items VALUES (1, 1), (2, 2), (3, 3);",
    )
    .expect("seed");

    // 1) Shift all unique positions +1 without intermediate UNIQUE collision!
    conn.execute("UPDATE items SET pos = pos + 1;")
        .expect("pos = pos + 1 succeeds under x-deferred-unique");
    assert_eq!(query_str(&conn, "PRAGMA integrity_check"), "ok");
    let res = conn
        .query("SELECT id, pos FROM items ORDER BY id", &[])
        .expect("select");
    let got: Vec<(i64, i64)> = res
        .rows
        .iter()
        .map(|r| (r.get_i64(0).unwrap(), r.get_i64(1).unwrap()))
        .collect();
    assert_eq!(got, vec![(1, 2), (2, 3), (3, 4)]);

    // 2) Swap two rows' UNIQUE keys in one UPDATE statement!
    conn.execute(
        "UPDATE items SET pos = CASE WHEN id = 1 THEN 3 ELSE 2 END WHERE id IN (1, 2);",
    )
    .expect("swap succeeds");
    assert_eq!(query_str(&conn, "PRAGMA integrity_check"), "ok");
    assert_eq!(query_i64(&conn, "SELECT pos FROM items WHERE id = 1"), 3);
    assert_eq!(query_i64(&conn, "SELECT pos FROM items WHERE id = 2"), 2);

    // 3) Real duplicate at statement end fails with UNIQUE constraint error & atomic rollback!
    let err = conn.execute("UPDATE items SET pos = 99;").unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);
    assert!(
        err.message.contains("UNIQUE constraint failed: items.pos"),
        "got: {}",
        err.message
    );
    assert_eq!(query_str(&conn, "PRAGMA integrity_check"), "ok");
    assert_eq!(query_i64(&conn, "SELECT pos FROM items WHERE id = 1"), 3);
    assert_eq!(query_i64(&conn, "SELECT pos FROM items WHERE id = 2"), 2);
    assert_eq!(query_i64(&conn, "SELECT pos FROM items WHERE id = 3"), 4);

    // 4) PRAGMA x_deferred_unique = OFF restores exact C row-by-row collision error!
    conn.execute("PRAGMA x_deferred_unique = OFF;").expect("off");
    assert_eq!(query_i64(&conn, "PRAGMA x_deferred_unique"), 0);
    let err = conn.execute("UPDATE items SET pos = pos + 1;").unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);
    assert!(err.message.contains("UNIQUE constraint failed"));
}

// ---------------------------------------------------------------------------------------------
// Paket 4a: x-default-strict (U-C06a)
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-default-strict")]
#[test]
fn x_default_strict_enforces_types_writes_strict_ddl_and_c_interop() {
    let tmp = TempDbDir::new("default-strict");
    let db_path = tmp.path("strict.db");
    let conn = open_plain_disk(&db_path);

    assert_eq!(query_i64(&conn, "PRAGMA x_strict_tables"), 1);

    // Ordinary CREATE TABLE without explicit STRICT becomes STRICT automatically!
    conn.execute("CREATE TABLE products(id INTEGER PRIMARY KEY, price INT, title TEXT);")
        .expect("create auto-strict");
    let ddl = query_str(
        &conn,
        "SELECT sql FROM sqlite_schema WHERE name = 'products'",
    );
    assert!(
        ddl.ends_with(" STRICT"),
        "expected STRICT suffix in sqlite_schema.sql, got: {ddl}"
    );

    // STRICT type enforcement works immediately.
    conn.execute("INSERT INTO products VALUES (1, 100, 'widget');")
        .expect("valid insert");
    let err = conn
        .execute("INSERT INTO products VALUES (2, 'not_an_int', 'bad');")
        .unwrap_err();
    assert_eq!(err.code, ErrorCode::Constraint);

    // Custom type rejected while x_strict_tables = ON.
    assert!(
        conn.execute("CREATE TABLE custom_t(a VARCHAR(20));")
            .is_err()
    );

    // WITHOUT ROWID table gets `, STRICT` cleanly.
    conn.execute("CREATE TABLE kv(k TEXT PRIMARY KEY, v BLOB) WITHOUT ROWID;")
        .expect("without rowid auto-strict");
    let kv_ddl = query_str(&conn, "SELECT sql FROM sqlite_schema WHERE name = 'kv'");
    assert!(
        kv_ddl.ends_with(", STRICT"),
        "expected ', STRICT' suffix, got: {kv_ddl}"
    );

    // Opt-out via PRAGMA x_strict_tables = OFF restores classic flexible tables.
    conn.execute("PRAGMA x_strict_tables = OFF;").expect("off");
    assert_eq!(query_i64(&conn, "PRAGMA x_strict_tables"), 0);
    conn.execute("CREATE TABLE flex(a VARCHAR(20)); INSERT INTO flex VALUES (123);")
        .expect("flexible table allowed when OFF");

    // Live C sqlite3 sees standard `STRICT` DDL and enforces the exact same type rule!
    drop(conn);
    if c_sqlite3_bin().is_some() {
        assert_eq!(run_c_sqlite3(&db_path, "PRAGMA integrity_check;"), "ok");
        let stderr = run_c_sqlite3_expect_err(
            &db_path,
            "INSERT INTO products VALUES (3, 'c_rejected', 'x');",
        );
        assert!(
            stderr.contains("cannot store TEXT value in INT column"),
            "expected C STRICT rejection, got: {stderr}"
        );
    }
}

// ---------------------------------------------------------------------------------------------
// Paket 4b: x-uuid (U-D04a)
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-uuid")]
#[test]
fn x_uuid_rfc9562_v4_v7_monotonic_and_conversions() {
    let conn = Connection::open_in_memory().expect("open");

    // UUIDv4 text & blob
    let u4 = query_str(&conn, "SELECT uuid4()");
    assert_eq!(u4.len(), 36);
    assert_eq!(u4.as_bytes()[14], b'4');
    assert!(matches!(u4.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
    assert_eq!(query_i64(&conn, &format!("SELECT uuid_version('{u4}')")), 4);

    let b4 = conn
        .query("SELECT uuid4_blob()", &[])
        .expect("uuid4_blob")
        .rows[0]
        .get_blob(0)
        .unwrap()
        .to_vec();
    assert_eq!(b4.len(), 16);
    assert_eq!((b4[6] >> 4) & 0x0f, 4);
    assert_eq!(b4[8] & 0xc0, 0x80);
    assert_eq!(
        conn.query("SELECT uuid_version(?1)", &[Value::Blob(b4.clone())])
            .expect("v")
            .rows[0]
            .get_i64(0),
        Some(4)
    );

    // UUIDv7 strict monotonicity within rapid burst (both TEXT and BLOB)
    let mut prev_str = String::new();
    let mut prev_blob: Vec<u8> = Vec::new();
    for _ in 0..64 {
        let s = query_str(&conn, "SELECT uuid7()");
        assert_eq!(s.len(), 36);
        assert_eq!(s.as_bytes()[14], b'7');
        assert!(matches!(s.as_bytes()[19], b'8' | b'9' | b'a' | b'b'));
        if !prev_str.is_empty() {
            assert!(s > prev_str, "uuid7() must be strictly monotonic: {prev_str} -> {s}");
        }
        prev_str = s;

        let b = conn
            .query("SELECT uuid7_blob()", &[])
            .expect("uuid7_blob")
            .rows[0]
            .get_blob(0)
            .unwrap()
            .to_vec();
        assert_eq!(b.len(), 16);
        assert_eq!((b[6] >> 4) & 0x0f, 7);
        assert_eq!(b[8] & 0xc0, 0x80);
        if !prev_blob.is_empty() {
            assert!(b > prev_blob, "uuid7_blob() must be strictly monotonic");
        }
        prev_blob = b;
    }

    // uuid_str / uuid_blob conversions + invalid -> NULL
    let bare_upper = prev_str.replace('-', "").to_ascii_uppercase();
    assert_eq!(
        query_str(&conn, &format!("SELECT uuid_str('{bare_upper}')")),
        prev_str
    );
    let round_blob = conn
        .query("SELECT uuid_blob(?1)", &[Value::Text(bare_upper)])
        .expect("uuid_blob")
        .rows[0]
        .get_blob(0)
        .unwrap()
        .to_vec();
    assert_eq!(round_blob.len(), 16);
    assert_eq!(
        conn.query("SELECT uuid_str(?1)", &[Value::Blob(round_blob)])
            .expect("uuid_str")
            .rows[0]
            .get_str(0),
        Some(prev_str.as_str())
    );
    assert_eq!(query_i64(&conn, "SELECT uuid_version('not-a-uuid') IS NULL"), 1);
    assert_eq!(query_i64(&conn, "SELECT uuid_str(X'0102') IS NULL"), 1);
    assert_eq!(query_i64(&conn, "SELECT uuid_blob('xyz') IS NULL"), 1);
}

// ---------------------------------------------------------------------------------------------
// Paket 5: x-sql-qualify (U-D08 + K-8.3 / K-8.4 C Schema Guard)
// ---------------------------------------------------------------------------------------------

#[cfg(feature = "x-sql-qualify")]
#[test]
fn x_sql_qualify_aliases_direct_window_temp_view_and_schema_guard() {
    let conn = Connection::open_in_memory().expect("open");
    assert_eq!(query_i64(&conn, "PRAGMA x_sql_qualify"), 1);

    conn.execute(
        "CREATE TABLE emp(id INTEGER PRIMARY KEY, dept TEXT, name TEXT, sal INTEGER);
         INSERT INTO emp VALUES
             (1, 'eng', 'Ada', 200),
             (2, 'eng', 'Grace', 180),
             (3, 'eng', 'Linus', 150),
             (4, 'ops', 'Ken', 170),
             (5, 'ops', 'Brian', 140),
             (6, 'ops', 'Dennis', 120);",
    )
    .expect("seed");

    // 1) Window alias in SELECT list + QUALIFY + ORDER BY + LIMIT
    let r1 = conn
        .query(
            "SELECT dept, name, ROW_NUMBER() OVER (PARTITION BY dept ORDER BY sal DESC) AS rn
             FROM emp
             QUALIFY rn <= 2
             ORDER BY dept, rn",
            &[],
        )
        .expect("qualify alias");
    assert_eq!(r1.column_names, vec!["dept", "name", "rn"]);
    let rows1: Vec<_> = r1
        .rows
        .iter()
        .map(|r| (r.get_str(0).unwrap(), r.get_str(1).unwrap(), r.get_i64(2).unwrap()))
        .collect();
    assert_eq!(
        rows1,
        vec![
            ("eng", "Ada", 1),
            ("eng", "Grace", 2),
            ("ops", "Ken", 1),
            ("ops", "Brian", 2),
        ]
    );

    // 2) Direct window expression inside QUALIFY (output columns must NOT include hidden pred!)
    let r2 = conn
        .query(
            "SELECT dept, name FROM emp
             QUALIFY RANK() OVER (PARTITION BY dept ORDER BY sal DESC) = 1
             ORDER BY dept",
            &[],
        )
        .expect("qualify direct window");
    assert_eq!(r2.column_names, vec!["dept", "name"]);
    let rows2: Vec<_> = r2
        .rows
        .iter()
        .map(|r| (r.get_str(0).unwrap(), r.get_str(1).unwrap()))
        .collect();
    assert_eq!(rows2, vec![("eng", "Ada"), ("ops", "Ken")]);

    // 3) Combined with WHERE, GROUP BY / HAVING, CTE, and CREATE TEMP VIEW!
    conn.execute(
        "CREATE TEMP VIEW top_earners AS
         WITH active AS (
             SELECT dept, name, sal FROM emp WHERE sal >= 140
         )
         SELECT dept, name FROM active
         QUALIFY ROW_NUMBER() OVER (PARTITION BY dept ORDER BY sal DESC) = 1;",
    )
    .expect("temp view with qualify");
    let r3 = conn
        .query("SELECT dept, name FROM top_earners ORDER BY dept", &[])
        .expect("select temp view");
    assert_eq!(r3.rows.len(), 2);

    // 4) Identifier literally named `qualify` still works cleanly!
    conn.execute("CREATE TABLE qualify(qualify INTEGER); INSERT INTO qualify VALUES (42);")
        .expect("table named qualify");
    assert_eq!(
        query_i64(&conn, "SELECT qualify FROM qualify WHERE qualify = 42"),
        42
    );

    // 5) Mandatory C schema guard: persistent VIEW and persistent TRIGGER MUST be rejected!
    let err_view = conn
        .execute(
            "CREATE VIEW bad_v AS
             SELECT dept, name FROM emp QUALIFY ROW_NUMBER() OVER (ORDER BY sal DESC) = 1;",
        )
        .unwrap_err();
    assert_eq!(err_view.code, ErrorCode::Error);
    assert!(
        err_view.message.contains("QUALIFY"),
        "expected persistent VIEW guard error, got: {}",
        err_view.message
    );

    let err_trig = conn
        .execute(
            "CREATE TRIGGER bad_tr AFTER INSERT ON emp BEGIN
                 SELECT dept FROM emp QUALIFY ROW_NUMBER() OVER (ORDER BY sal DESC) = 1;
             END;",
        )
        .unwrap_err();
    assert_eq!(err_trig.code, ErrorCode::Error);
    assert!(
        err_trig.message.contains("QUALIFY"),
        "expected persistent TRIGGER guard error, got: {}",
        err_trig.message
    );

    // 6) PRAGMA x_sql_qualify = OFF restores C syntax error!
    conn.execute("PRAGMA x_sql_qualify = OFF;").expect("off");
    assert_eq!(query_i64(&conn, "PRAGMA x_sql_qualify"), 0);
    assert!(
        conn.query(
            "SELECT dept, name FROM emp QUALIFY ROW_NUMBER() OVER (ORDER BY sal DESC) = 1",
            &[]
        )
        .is_err()
    );
}

// ---------------------------------------------------------------------------------------------
// All 18 Phase 8 x-* features combined: bidirectional live C sqlite3 interop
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
    feature = "x-strict-generated-no-subtype",
    feature = "x-rich-alter-table",
    feature = "x-resource-governor",
    feature = "x-reader-timeout",
    feature = "x-cdc",
    feature = "x-deferred-unique",
    feature = "x-default-strict",
    feature = "x-uuid",
    feature = "x-sql-qualify"
))]
#[test]
fn wave6b_all_18_x_features_bidirectional_c_sqlite3_interop() {
    use sqliters::{CdcFilter, QueryLimits};

    let tmp = TempDbDir::new("all18-c-interop");
    let db_path = tmp.path("all18.db");

    {
        let conn = open_plain_disk(&db_path);
        conn.set_query_limits(Some(QueryLimits {
            max_vm_steps: Some(100_000),
            max_result_rows: Some(1000),
            ..QueryLimits::default()
        }));
        let sub = conn.subscribe_cdc(CdcFilter::tables(["tasks"]));

        // Auto-STRICT table + rich ALTER TABLE + UUIDv7 + deferred UNIQUE swap + QUALIFY!
        conn.execute(
            "CREATE TABLE tasks(id TEXT PRIMARY KEY, pos INTEGER NOT NULL UNIQUE, title TEXT);
             ALTER TABLE tasks ALTER COLUMN title SET DEFAULT 'untitled';
             INSERT INTO tasks VALUES (uuid7(), 1, 'Alpha'), (uuid7(), 2, 'Beta');
             UPDATE tasks SET pos = pos + 1;",
        )
        .expect("wave6b combined ddl+dml");

        // Verify CDC captured committed mutations and QUALIFY selects top task.
        let events = sub.drain();
        assert!(events.len() >= 2);
        assert_eq!(
            query_str(
                &conn,
                "SELECT title FROM tasks QUALIFY ROW_NUMBER() OVER (ORDER BY pos DESC) = 1"
            ),
            "Beta"
        );
        assert_eq!(query_str(&conn, "PRAGMA x_full_integrity_check"), "ok");
    }

    // Verify 100-byte DB header has zero custom bytes.
    let raw = std::fs::read(&db_path).expect("read db");
    assert_eq!(&raw[0..16], b"SQLite format 3\0");
    assert_eq!(raw[20], 0);
    assert!(raw[72..92].iter().all(|&b| b == 0));

    // Bidirectional live C sqlite3 check!
    if c_sqlite3_bin().is_some() {
        assert_eq!(run_c_sqlite3(&db_path, "PRAGMA integrity_check;"), "ok");
        assert_eq!(run_c_sqlite3(&db_path, "SELECT COUNT(*) FROM tasks;"), "2");
        run_c_sqlite3(
            &db_path,
            "INSERT INTO tasks(id, pos) VALUES ('00000000-0000-7000-8000-000000000001', 10);",
        );
        let conn2 = open_plain_disk(&db_path);
        assert_eq!(query_i64(&conn2, "SELECT COUNT(*) FROM tasks"), 3);
        assert_eq!(
            query_str(&conn2, "SELECT title FROM tasks WHERE pos = 10"),
            "untitled"
        );
    }
}
