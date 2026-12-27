//! Phase G (`FG.3`) memory (`SQLITE_NOMEM`) and disk-full (`SQLITE_FULL` / `ENOSPC`)
//! resilience tests: verifies clean error reporting, transaction rollback, committed
//! data preservation, and `PRAGMA integrity_check = ok` without panics or aborts.

#![forbid(unsafe_code)]

use sqliters::{Connection, ErrorCode};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

/// Serialize in-process tests that adjust the process-wide `PRAGMA hard_heap_limit`.
static HEAP_LIMIT_LOCK: Mutex<()> = Mutex::new(());

struct HeapLimitGuard;

impl HeapLimitGuard {
    fn set(limit_bytes: i64) -> Self {
        sqliters::types::membudget::hard_heap_limit64(limit_bytes);
        Self
    }
}

impl Drop for HeapLimitGuard {
    fn drop(&mut self) {
        sqliters::types::membudget::hard_heap_limit64(0);
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "sqliters-fazg-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

fn assert_integrity_ok(conn: &Connection) {
    let mut stmt = conn.prepare_v2("PRAGMA integrity_check;").unwrap();
    stmt.step().expect("integrity_check step");
    assert_eq!(stmt.column_text(0).as_deref(), Some("ok"));
    stmt.finalize().unwrap();
}

fn query_i64(conn: &Connection, sql: &str) -> i64 {
    let mut stmt = conn.prepare_v2(sql).unwrap();
    stmt.step().unwrap();
    let v = stmt.column_int64(0);
    stmt.finalize().unwrap();
    v
}

#[test]
fn hard_heap_limit_recovers_cleanly_across_insert_sort_window_json_fts5_and_vacuum() {
    let _serial = HEAP_LIMIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let dir = temp_dir("oom");
    let db_path = dir.join("oom.db");

    let conn = Connection::open(&db_path).expect("open db");
    conn.execute_batch(
        "CREATE TABLE baseline(id INTEGER PRIMARY KEY, grp INTEGER, payload TEXT);
         CREATE INDEX idx_grp ON baseline(grp);
         CREATE INDEX idx_pay ON baseline(payload);
         WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 200)
         INSERT INTO baseline SELECT x, x % 17, printf('seed-row-%05d-%s', x, hex(zeroblob(40))) FROM cnt;",
    )
    .expect("seed db");
    #[cfg(feature = "fts5")]
    {
        conn.execute_batch(
            "CREATE VIRTUAL TABLE docs USING fts5(body);
             INSERT INTO docs VALUES('initial committed document alpha beta gamma');",
        )
        .expect("seed fts5");
        assert_eq!(query_i64(&conn, "SELECT count(*) FROM docs;"), 1);
    }
    assert_eq!(query_i64(&conn, "SELECT count(*) FROM baseline;"), 200);

    // 1. Large INSERT + multi-index write under tight hard_heap_limit -> SQLITE_NOMEM
    {
        let _guard = HeapLimitGuard::set(48 * 1024);
        let err = conn
            .execute_batch(
                "BEGIN;
                 WITH RECURSIVE cnt(x) AS (SELECT 1000 UNION ALL SELECT x + 1 FROM cnt WHERE x < 2000)
                 INSERT INTO baseline SELECT x, x % 17, hex(zeroblob(16384)) FROM cnt;
                 COMMIT;",
            )
            .expect_err("large multi-index insert must fail with NOMEM under 48 KiB limit");
        assert_eq!(err.code, ErrorCode::NoMem, "expected NoMem, got {err:?}");
        let _ = conn.execute_batch("ROLLBACK;");
    }
    assert_integrity_ok(&conn);
    assert_eq!(query_i64(&conn, "SELECT count(*) FROM baseline;"), 200);

    // 2. Large ORDER BY sort under tight hard_heap_limit -> SQLITE_NOMEM
    {
        let _guard = HeapLimitGuard::set(64 * 1024);
        let err = conn
            .execute_batch(
                "SELECT id, payload || hex(zeroblob(4096)) AS big FROM baseline ORDER BY big DESC;",
            )
            .expect_err("large sort must fail with NOMEM under 64 KiB limit");
        assert_eq!(err.code, ErrorCode::NoMem, "expected NoMem, got {err:?}");
    }
    assert_integrity_ok(&conn);

    // 3. Window function under tight hard_heap_limit -> SQLITE_NOMEM
    {
        let _guard = HeapLimitGuard::set(64 * 1024);
        let err = conn
            .execute_batch(
                "SELECT id, group_concat(payload || hex(zeroblob(2048))) OVER (ORDER BY id) FROM baseline;",
            )
            .expect_err("large window aggregate must fail with NOMEM under 64 KiB limit");
        assert_eq!(err.code, ErrorCode::NoMem, "expected NoMem, got {err:?}");
    }
    assert_integrity_ok(&conn);

    // 4. JSON aggregation (`JsonString::grow`) under tight hard_heap_limit -> SQLITE_NOMEM
    {
        let _guard = HeapLimitGuard::set(64 * 1024);
        let err = conn
            .execute_batch(
                "SELECT json_group_array(payload || hex(zeroblob(1024))) FROM baseline;",
            )
            .expect_err("large json_group_array must fail with NOMEM under 64 KiB limit");
        assert_eq!(err.code, ErrorCode::NoMem, "expected NoMem, got {err:?}");
    }
    assert_integrity_ok(&conn);

    // 5. FTS5 indexing (`Fts5Hash::sync_budget`) under tight hard_heap_limit -> SQLITE_NOMEM
    #[cfg(feature = "fts5")]
    {
        {
            let _guard = HeapLimitGuard::set(96 * 1024);
            let err = conn
                .execute_batch(
                    "BEGIN;
                     WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 400)
                     INSERT INTO docs
                     SELECT printf('tok%d alpha%d beta%d gamma%d delta%d epsilon%d zeta%d eta%d', x, x*3, x*5, x*7, x*11, x*13, x*17, x*19)
                     FROM cnt;
                     COMMIT;",
                )
                .expect_err("large FTS5 insert must fail with NOMEM under 96 KiB limit");
            assert_eq!(err.code, ErrorCode::NoMem, "expected NoMem, got {err:?}");
            let _ = conn.execute_batch("ROLLBACK;");
        }
        assert_integrity_ok(&conn);
        assert_eq!(query_i64(&conn, "SELECT count(*) FROM docs;"), 1);
    }

    // 6. VACUUM under tight hard_heap_limit -> SQLITE_NOMEM and original DB intact
    {
        let _guard = HeapLimitGuard::set(32 * 1024);
        let err = conn
            .execute_batch("VACUUM;")
            .expect_err("VACUUM must fail with NOMEM under 32 KiB limit");
        assert_eq!(err.code, ErrorCode::NoMem, "expected NoMem, got {err:?}");
    }
    assert_integrity_ok(&conn);
    assert_eq!(query_i64(&conn, "SELECT count(*) FROM baseline;"), 200);
    #[cfg(feature = "fts5")]
    assert_eq!(query_i64(&conn, "SELECT count(*) FROM docs;"), 1);

    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn max_page_count_full_recovers_in_delete_and_wal_modes() {
    let _serial = HEAP_LIMIT_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for mode in ["DELETE", "WAL"] {
        let dir = temp_dir(&format!("full-{mode}"));
        let db_path = dir.join("full.db");
        let conn = Connection::open(&db_path).expect("open db");

        conn.execute_batch(&format!(
            "PRAGMA page_size = 4096;
             PRAGMA journal_mode = {mode};
             CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
             CREATE INDEX idx_v ON t(v);
             WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM cnt WHERE x < 30)
             INSERT INTO t SELECT x, printf('committed-%04d-%s', x, hex(zeroblob(200))) FROM cnt;
             PRAGMA max_page_count = 32;"
        ))
        .expect("seed db");
        assert_eq!(query_i64(&conn, "SELECT count(*) FROM t;"), 30);

        // Multi-page INSERT hitting SQLITE_FULL
        let err = conn
            .execute_batch(
                "BEGIN;
                 WITH RECURSIVE cnt(x) AS (SELECT 31 UNION ALL SELECT x + 1 FROM cnt WHERE x < 400)
                 INSERT INTO t SELECT x, hex(zeroblob(1500)) FROM cnt;
                 COMMIT;",
            )
            .expect_err("insert past max_page_count must fail with Full");
        assert_eq!(err.code, ErrorCode::Full, "mode={mode}: expected Full, got {err:?}");
        let _ = conn.execute_batch("ROLLBACK;");

        assert_integrity_ok(&conn);
        assert_eq!(query_i64(&conn, "SELECT count(*) FROM t;"), 30);

        // Multi-page UPDATE growing records past max_page_count
        let err = conn
            .execute_batch(
                "BEGIN;
                 UPDATE t SET v = hex(zeroblob(3500));
                 COMMIT;",
            )
            .expect_err("growing update past max_page_count must fail with Full");
        assert_eq!(err.code, ErrorCode::Full, "mode={mode}: expected Full, got {err:?}");
        let _ = conn.execute_batch("ROLLBACK;");

        assert_integrity_ok(&conn);
        assert_eq!(query_i64(&conn, "SELECT count(*) FROM t;"), 30);

        // Ensure subsequent normal writes still work after freeing space
        conn.execute_batch("PRAGMA max_page_count = 1000; INSERT INTO t VALUES(999, 'after-recovery');")
            .expect("write after recovery");
        assert_integrity_ok(&conn);
        assert_eq!(query_i64(&conn, "SELECT count(*) FROM t;"), 31);

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
