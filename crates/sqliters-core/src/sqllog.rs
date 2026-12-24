//! Port of `sqlite/src/test_sqllog.c:1-556` (`SQLITE_ENABLE_SQLLOG` / `SQLITE_CONFIG_SQLLOG`).
//!
//! Captures initial database snapshots (`sqllog_<pid>_<db>.db`), an index file
//! (`sqllog_<pid>.idx`), and per-connection expanded SQL logs (`sqllog_<pid>_<conn>.sql`).
#![forbid(unsafe_code)]

use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};

use sqliters_types::Value;

use crate::{Backup, Connection, ConnectionShared};

const ENV_SQLLOG_DIR: &str = "SQLITE_SQLLOG_DIR";
const ENV_SQLLOG_REUSE: &str = "SQLITE_SQLLOG_REUSE_FILES";
const ENV_SQLLOG_CONDITIONAL: &str = "SQLITE_SQLLOG_CONDITIONAL";

struct SlConn {
    conn_key: usize,
    fd: Option<File>,
}

struct SlGlobal {
    enabled: bool,
    dir: Option<String>,
    b_conditional: bool,
    b_reuse: bool,
    z_prefix: String,
    z_idx: String,
    i_next_log: i32,
    i_next_db: i32,
    b_rec: bool,
    i_clock: i32,
    conns: Vec<SlConn>,
}

impl SlGlobal {
    const fn new() -> Self {
        Self {
            enabled: false,
            dir: None,
            b_conditional: false,
            b_reuse: true,
            z_prefix: String::new(),
            z_idx: String::new(),
            i_next_log: 0,
            i_next_db: 0,
            b_rec: false,
            i_clock: 0,
            conns: Vec::new(),
        }
    }

    fn reset(&mut self) {
        self.enabled = false;
        self.dir = None;
        self.b_conditional = false;
        self.b_reuse = true;
        self.z_prefix.clear();
        self.z_idx.clear();
        self.i_next_log = 0;
        self.i_next_db = 0;
        self.b_rec = false;
        self.i_clock = 0;
        self.conns.clear();
    }
}

static SQLLOG: Mutex<SlGlobal> = Mutex::new(SlGlobal::new());

/// `sqlite3_init_sqllog()` (`test_sqllog.c:544-556`) reading `SQLITE_SQLLOG_*` from process env.
pub fn init_from_env() {
    let dir = std::env::var(ENV_SQLLOG_DIR).ok().filter(|s| !s.is_empty());
    let reuse = std::env::var(ENV_SQLLOG_REUSE)
        .ok()
        .and_then(|s| s.trim().parse::<i32>().ok())
        .map_or(true, |v| v != 0);
    let conditional = std::env::var(ENV_SQLLOG_CONDITIONAL).is_ok();
    init_from_config(dir, reuse, conditional);
}

/// Configure `sqllog` explicitly (used both by `init_from_env` and by `sqliters-tcltest`'s
/// Tcl `::env(...)` array without mutating process environment variables).
pub fn init_from_config(dir: Option<String>, reuse: bool, conditional: bool) {
    let mut g = SQLLOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    g.reset();
    if let Some(d) = dir.filter(|s| !s.is_empty()) {
        g.enabled = true;
        g.dir = Some(d);
        g.b_reuse = reuse;
        g.b_conditional = conditional;
    }
}

/// `sqlite3_config(SQLITE_CONFIG_SQLLOG, 0, 0)` / `sqlite3_shutdown()`.
pub fn disable() {
    let mut g = SQLLOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    g.reset();
}

/// Ensure `SQLLOG` has initialized from process environment if not yet explicitly configured.
fn ensure_env_initialized(g: &mut SlGlobal) {
    if !g.enabled && g.dir.is_none() && std::env::var_os(ENV_SQLLOG_DIR).is_some() {
        let dir = std::env::var(ENV_SQLLOG_DIR).ok().filter(|s| !s.is_empty());
        let reuse = std::env::var(ENV_SQLLOG_REUSE)
            .ok()
            .and_then(|s| s.trim().parse::<i32>().ok())
            .map_or(true, |v| v != 0);
        let conditional = std::env::var(ENV_SQLLOG_CONDITIONAL).is_ok();
        if let Some(d) = dir {
            g.enabled = true;
            g.dir = Some(d);
            g.b_reuse = reuse;
            g.b_conditional = conditional;
        }
    }
}

fn sqllog_first_token(sql: &str) -> &str {
    let trimmed = sql.trim_start();
    let end = trimmed
        .bytes()
        .position(|b| !b.is_ascii_alphabetic())
        .unwrap_or(trimmed.len());
    &trimmed[..end]
}

fn sqllog_find_file(z_idx: &str, z_prefix: &str, target_file: &str) -> Option<String> {
    let file = File::open(z_idx).ok()?;
    let reader = BufReader::new(file);
    for line in reader.lines().map_while(std::result::Result::ok) {
        let mut parts = line.splitn(2, ' ');
        let num = parts.next()?.trim();
        let rest = parts.next()?.trim_end();
        if rest == target_file {
            return Some(format!("{z_prefix}_{num}.db"));
        }
    }
    None
}

fn sqllog_find_attached(conn: &Connection, search: Option<&str>) -> Option<(String, String)> {
    let qr = conn.query("PRAGMA database_list", &[]).ok()?;
    let mut last: Option<(String, String)> = None;
    for row in &qr.rows {
        let name = row.values().get(1).map(Value::to_text_lossy).unwrap_or_default();
        let file = row.values().get(2).map(Value::to_text_lossy).unwrap_or_default();
        if let Some(want) = search
            && name.eq_ignore_ascii_case(want)
        {
            return Some((name, file));
        }
        last = Some((name, file));
    }
    last
}

fn escape_sql_quote(s: &str) -> String {
    s.replace('\'', "''")
}

/// Copy attached database `search` (or last attached when `None`) and return the log line.
fn sqllog_copy_db(
    conn: &Connection,
    search: Option<&str>,
    b_log: bool,
    z_prefix: &str,
    z_idx: &str,
    b_reuse: bool,
    i_next_db: &mut i32,
    i_clock: &mut i32,
) -> Option<String> {
    let (z_name, z_file) = sqllog_find_attached(conn, search)?;
    let z_init = if z_file.is_empty() {
        String::new()
    } else if b_reuse && let Some(existing) = sqllog_find_file(z_idx, z_prefix, &z_file) {
        existing
    } else {
        let i_db = *i_next_db;
        *i_next_db += 1;
        let path = format!("{z_prefix}_{i_db}.db");
        if let Ok(copy) = Connection::open(&path) {
            let _ = copy.execute("PRAGMA synchronous = 0");
            if let Ok(mut bak) = Backup::init(conn, &z_name, &copy, "main") {
                let _ = bak.step(-1);
                let _ = bak.finish();
            }
            drop(copy);
            if let Ok(mut idx_f) = OpenOptions::new().create(true).append(true).open(z_idx) {
                let _ = writeln!(idx_f, "{i_db} {z_file}");
            }
        }
        path
    };

    if b_log {
        let clk = *i_clock;
        *i_clock += 1;
        Some(format!(
            "ATTACH '{}' AS '{}'; -- clock={clk}\n",
            escape_sql_quote(&z_init),
            escape_sql_quote(&z_name)
        ))
    } else {
        Some(format!(
            "-- Main database is '{}'\n",
            escape_sql_quote(&z_init)
        ))
    }
}

/// `eType = 0` (`testSqllog` open, `test_sqllog.c:481-501`).
pub(crate) fn on_open(conn: &Connection) {
    let (dir, b_conditional, b_reuse) = {
        let mut g = SQLLOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        ensure_env_initialized(&mut g);
        if !g.enabled || g.b_rec {
            return;
        }
        g.b_rec = true;
        (g.dir.clone(), g.b_conditional, g.b_reuse)
    };

    let should_trace = if b_conditional {
        sqllog_find_attached(conn, Some("main")).is_some_and(|(_, file)| {
            !file.is_empty() && Path::new(&format!("{file}-sqllog")).exists()
        })
    } else {
        true
    };

    if !should_trace {
        let mut g = SQLLOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        g.b_rec = false;
        return;
    }

    let (z_prefix, z_idx, i_log, mut i_next_db, mut i_clock) = {
        let mut g = SQLLOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if g.z_prefix.is_empty() {
            let Some(ref d) = dir else {
                g.b_rec = false;
                return;
            };
            let pid = std::process::id();
            g.z_prefix = format!("{d}/sqllog_{pid:05}");
            g.z_idx = format!("{}.idx", g.z_prefix);
            let _ = File::create(&g.z_idx);
        }
        let i_log = g.i_next_log;
        g.i_next_log += 1;
        (
            g.z_prefix.clone(),
            g.z_idx.clone(),
            i_log,
            g.i_next_db,
            g.i_clock,
        )
    };

    let log_path = format!("{z_prefix}_{i_log:05}.sql");
    let mut fd = File::create(&log_path).ok();
    if fd.is_some()
        && let Some(line) = sqllog_copy_db(
            conn,
            Some("main"),
            false,
            &z_prefix,
            &z_idx,
            b_reuse,
            &mut i_next_db,
            &mut i_clock,
        )
        && let Some(ref mut f) = fd
    {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }

    let conn_key = Arc::as_ptr(&conn.shared) as usize;
    let mut g = SQLLOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    g.i_next_db = i_next_db;
    g.i_clock = i_clock;
    g.b_rec = false;
    g.conns.push(SlConn { conn_key, fd });
}

/// `eType = 1` (`testSqllog` statement completion, `test_sqllog.c:526-532`).
pub(crate) fn on_stmt(shared: &Arc<ConnectionShared>, expanded_sql: &str) {
    let conn_key = Arc::as_ptr(shared) as usize;
    let first_tok = sqllog_first_token(expanded_sql);
    let is_attach = first_tok.eq_ignore_ascii_case("ATTACH");

    if !is_attach {
        let mut g = SQLLOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !g.enabled || g.b_rec {
            return;
        }
        let g_ref = &mut *g;
        if let Some(slot) = g_ref.conns.iter_mut().find(|c| c.conn_key == conn_key)
            && let Some(ref mut f) = slot.fd
        {
            let clk = g_ref.i_clock;
            g_ref.i_clock += 1;
            let _ = writeln!(f, "{expanded_sql}; -- clock={clk}");
            let _ = f.flush();
        }
        return;
    }

    // ATTACH statement: release global lock while backing up the newly attached DB
    let (z_prefix, z_idx, b_reuse, mut i_next_db, mut i_clock) = {
        let mut g = SQLLOG
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !g.enabled || g.b_rec || !g.conns.iter().any(|c| c.conn_key == conn_key) {
            return;
        }
        g.b_rec = true;
        (
            g.z_prefix.clone(),
            g.z_idx.clone(),
            g.b_reuse,
            g.i_next_db,
            g.i_clock,
        )
    };

    let tmp_conn = Connection {
        shared: Arc::clone(shared),
    };
    let line = sqllog_copy_db(
        &tmp_conn,
        None,
        true,
        &z_prefix,
        &z_idx,
        b_reuse,
        &mut i_next_db,
        &mut i_clock,
    );
    drop(tmp_conn);

    let mut g = SQLLOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    g.i_next_db = i_next_db;
    g.i_clock = i_clock;
    g.b_rec = false;
    if let Some(line) = line
        && let Some(slot) = g.conns.iter_mut().find(|c| c.conn_key == conn_key)
        && let Some(ref mut f) = slot.fd
    {
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

/// `eType = 2` (`testSqllog` close, `test_sqllog.c:509-525`).
pub(crate) fn on_close(conn_key: usize) {
    let mut g = SQLLOG
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(idx) = g.conns.iter().position(|c| c.conn_key == conn_key) {
        let mut slot = g.conns.remove(idx);
        if let Some(ref mut f) = slot.fd {
            let _ = f.flush();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_and_sqllog_basic_capture() {
        let dir = std::env::temp_dir().join(format!("sqliters_sqllog_ut_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("test.db");
        {
            let c = Connection::open(&db_path).unwrap();
            c.execute("CREATE TABLE seed(x)").unwrap();
        }
        init_from_config(Some(dir.to_string_lossy().into_owned()), true, false);
        {
            let c = Connection::open(&db_path).unwrap();
            c.execute("INSERT INTO seed VALUES(42);").unwrap();
            let _ = c.query("SELECT x FROM seed;", &[]).unwrap();
        }
        disable();
        let sql_file = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(std::result::Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("sql"))
            .expect("sqllog .sql file created");
        let txt = std::fs::read_to_string(sql_file).unwrap();
        assert!(txt.contains("-- Main database is '"), "got: {txt}");
        assert!(
            txt.contains("INSERT INTO seed VALUES(42);; -- clock=0"),
            "got: {txt}"
        );
        assert!(
            txt.contains("SELECT x FROM seed;; -- clock=1"),
            "got: {txt}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "api-armor")]
    #[test]
    fn api_armor_guards_open_and_deserialize_ef1ce9f() {
        use crate::OpenFlags;
        use sqliters_types::ErrorCode;

        // main.c:3402: READONLY | READWRITE or READONLY | CREATE => SQLITE_MISUSE
        let err = Connection::open_with_flags(":memory:", OpenFlags::READONLY | OpenFlags::CREATE)
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Misuse);
        let err =
            Connection::open_with_flags(":memory:", OpenFlags::READONLY | OpenFlags::READWRITE)
                .unwrap_err();
        assert_eq!(err.code, ErrorCode::Misuse);

        // memdb.c:864-866 (trunk ef1ce9f): szBuf < szDb or szBuf < 0 => SQLITE_MISUSE
        let c = Connection::open_in_memory().unwrap();
        c.execute("CREATE TABLE t(a)").unwrap();
        let bytes = c.serialize("main").unwrap().unwrap();
        let dst = Connection::open_in_memory().unwrap();
        let err = dst
            .deserialize_schema("main", &bytes, false, Some((bytes.len() - 1) as i64))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Misuse);
        let err = dst
            .deserialize_schema("main", &bytes, false, Some(-1))
            .unwrap_err();
        assert_eq!(err.code, ErrorCode::Misuse);
        // Invalid db_status64 op => SQLITE_MISUSE under api-armor
        let err = c.db_status64(9999, false).unwrap_err();
        assert_eq!(err.code, ErrorCode::Misuse);
    }

    #[cfg(feature = "iotrace")]
    #[test]
    fn iotrace_captures_pgin_and_pgout() {
        let dir = std::env::temp_dir().join(format!("sqliters_iotrace_ut_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("t.db");
        let log_path = dir.join("io.log");
        sqliters_types::iotrace::set_file(log_path.to_str().unwrap()).unwrap();
        {
            let c = Connection::open(&db_path).unwrap();
            c.execute("CREATE TABLE t(x); INSERT INTO t VALUES(1);").unwrap();
        }
        {
            let c = Connection::open(&db_path).unwrap();
            let _ = c.query("SELECT x FROM t", &[]).unwrap();
        }
        sqliters_types::iotrace::clear();
        let txt = std::fs::read_to_string(&log_path).unwrap();
        assert!(txt.contains("PGOUT"), "expected PGOUT in iotrace: {txt}");
        assert!(txt.contains("PGIN"), "expected PGIN in iotrace: {txt}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
