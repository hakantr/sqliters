//! Regression test for `backupOnePage()` (`sqlite/src/backup.c:285`):
//! `VACUUM` and online `Backup` must clear cached `MemPage.nFree` and `isInit`
//! when overwriting resident pages in the destination pager cache. Without this,
//! a small DB whose pages remain cached across `VACUUM` can retain stale
//! pre-`VACUUM` `nFree` estimates and fail with `SQLITE_CORRUPT` in
//! `balance_nonroot` / `rebuildPage` when subsequent `UPDATE`s grow cells and
//! split leaf pages.

#![forbid(unsafe_code)]

use sqliters::{Backup, BackupStepResult, Connection};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

fn temp_db(tag: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "sqliters-vac-nfree-{tag}-{}-{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    dir.join("test.db")
}

#[test]
fn vacuum_clears_cached_nfree_before_alter_and_updates() {
    let db_path = temp_db("vacuum");
    let dir = db_path.parent().unwrap().to_path_buf();

    let conn = Connection::open(&db_path).expect("open db");

    // Populate a small database (<200 pages) so all pages stay resident in
    // the default 2000-page cache across VACUUM.
    conn.execute_batch(
        "BEGIN;
         CREATE TABLE z2(a INTEGER UNIQUE, b INTEGER, c TEXT);
         CREATE UNIQUE INDEX t2b ON z2(b);
         CREATE INDEX t2c ON z2(c DESC);
         COMMIT;",
    )
    .expect("create schema");

    conn.execute_batch("BEGIN;").expect("begin insert");
    {
        let mut stmt = conn
            .prepare_v2("INSERT INTO z2 VALUES(?1, ?2, ?3);")
            .expect("prepare insert");
        for i in 1..=2500i64 {
            let b = ((i * 1997) % 2500) + 1;
            let text = format!("row-payload-number-{b:05}-padding-text-{i:04}");
            stmt.bind_int64(1, i).unwrap();
            stmt.bind_int64(2, b).unwrap();
            stmt.bind_text(3, &text).unwrap();
            stmt.step().expect("insert step");
            stmt.reset().unwrap();
        }
        stmt.finalize().unwrap();
    }
    conn.execute_batch("COMMIT;").expect("commit insert");

    // Create slack on leaf pages before VACUUM so pre-VACUUM cached `nFree`
    // values are strictly larger than post-VACUUM tightly-packed leaf `nFree`.
    conn.execute_batch(
        "DELETE FROM z2 WHERE a % 3 = 0;
         VACUUM;
         ALTER TABLE z2 ADD COLUMN d INT DEFAULT 123;",
    )
    .expect("delete + vacuum + alter");

    // Grow records in pseudo-random order inside a single transaction to force
    // multi-sibling `balance_nonroot` / `rebuildPage` on tightly-packed pages.
    conn.execute_batch("BEGIN;").expect("begin update");
    {
        let mut stmt = conn
            .prepare_v2("UPDATE z2 SET d = b * 2, c = c || '-updated-longer-suffix' WHERE b BETWEEN ?1 AND ?2;")
            .expect("prepare update");
        let mut x: u64 = 0x1234_5678_9abc_def0;
        for _ in 0..400 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
            let lo = ((x >> 32) % 2500) as i64 + 1;
            let hi = lo + ((x >> 16) % 12) as i64;
            stmt.bind_int64(1, lo).unwrap();
            stmt.bind_int64(2, hi).unwrap();
            stmt.step().expect("update step must not hit SQLITE_CORRUPT");
            stmt.reset().unwrap();
        }
        stmt.finalize().unwrap();
    }
    conn.execute_batch("COMMIT;").expect("commit update");

    let mut check = conn.prepare_v2("PRAGMA integrity_check;").unwrap();
    check.step().expect("integrity_check step");
    assert_eq!(check.column_text(0).as_deref(), Some("ok"));
    check.finalize().unwrap();
    drop(conn);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn online_backup_clears_cached_nfree_on_destination() {
    let src_path = temp_db("backup-src");
    let dst_path = temp_db("backup-dst");
    let src_dir = src_path.parent().unwrap().to_path_buf();
    let dst_dir = dst_path.parent().unwrap().to_path_buf();

    let src = Connection::open(&src_path).unwrap();
    let dst = Connection::open(&dst_path).unwrap();

    // Populate destination with sparse pages (high cached nFree).
    dst.execute_batch(
        "CREATE TABLE t(a INTEGER PRIMARY KEY, c TEXT);
         WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x<1200)
         INSERT INTO t SELECT x, printf('dst-sparse-%06d-xxxxxxxxxxxxxxxxxxxx', x) FROM cnt;
         DELETE FROM t WHERE a % 2 = 0;",
    )
    .unwrap();

    // Populate source tightly packed (low actual nFree) and VACUUM it.
    src.execute_batch(
        "CREATE TABLE t(a INTEGER PRIMARY KEY, c TEXT);
         WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x<1200)
         INSERT INTO t SELECT x, printf('src-dense-%06d-yyyyyyyyyyyyyyyyyyyyyyyy', x) FROM cnt;
         VACUUM;",
    )
    .unwrap();

    // Backup source over resident destination cache.
    let mut backup = Backup::init(&dst, "main", &src, "main").expect("backup init");
    assert_eq!(backup.step(-1).expect("backup step"), BackupStepResult::Done);
    backup.finish().expect("backup finish");

    // Grow rows on destination immediately on the same connection.
    dst.execute_batch(
        "BEGIN;
         UPDATE t SET c = c || '-grown-payload-for-balance-split' WHERE a % 5 = 1;
         UPDATE t SET c = c || '-grown-payload-for-balance-split' WHERE a % 5 = 3;
         COMMIT;",
    )
    .expect("post-backup updates must not hit SQLITE_CORRUPT");

    let mut check = dst.prepare_v2("PRAGMA integrity_check;").unwrap();
    check.step().unwrap();
    assert_eq!(check.column_text(0).as_deref(), Some("ok"));
    check.finalize().unwrap();

    drop(src);
    drop(dst);
    let _ = std::fs::remove_dir_all(&src_dir);
    let _ = std::fs::remove_dir_all(&dst_dir);
}
