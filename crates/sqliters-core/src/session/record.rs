//! Recording changes (`sqlite3session_create/attach/changeset/...`): the session object, the
//! per-table hash of changed rows and changeset generation, ported from
//! `ext/session/sqlite3session.c` lines 28-3470. Line numbers in the comments are those of that
//! file. The values a change is read from (`SessionHook`, lines 32-38) are [`RowSource`]; the
//! database handle `sqlite3 *db` is passed to the functions as [`SessionSql`] (inside the
//! pre-update hook the connection is lent as a `ScopedScalarSql`, see
//! `docs/tasarim/y13-yeniden-giris.md`).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use sqliters_types::membudget::MemGuard;
use sqliters_types::{PreUpdate, SqliteError, Value};

use super::*;

thread_local! {
    /// Sessions whose `xOutput` callback this thread is running (see `Session::s`).
    static IN_OUTPUT: std::cell::RefCell<Vec<usize>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// `xTableFilter` + `pFilterCtx` of `sqlite3session_table_filter()` (line 2431)
pub type TableFilter = Arc<dyn Fn(&str) -> bool + Send + Sync>;
use crate::{Connection, ScopedScalarSql, StepResult};

pub const SQLITE_ERROR: i32 = 1;
pub const SQLITE_SCHEMA: i32 = 17;

/// `SQLITE_SESSION_OBJCONFIG_SIZE`, `SQLITE_SESSION_OBJCONFIG_ROWID`
/// `SESSION_MAX_BUFFER_SZ` (line 1434)
pub const SESSION_MAX_BUFFER_SZ: i64 = 0x7FFF_FF00 - 1;

pub const SQLITE_SESSION_OBJCONFIG_SIZE: i32 = 1;
pub const SQLITE_SESSION_OBJCONFIG_ROWID: i32 = 2;

/// `SESSIONS_ROWID` (line 28)
const SESSIONS_ROWID: &str = "_rowid_";

/// The primary result code of an error (what `sqlite3_prepare_v2()` etc. return).
pub fn rc_of(e: &SqliteError) -> i32 {
    e.extended_code & 0xff
}

/// `sqlite3_value_type()` of a value
fn vtype(v: &Value) -> u8 {
    match v {
        Value::Null => SQLITE_NULL,
        Value::Integer(_) => SQLITE_INTEGER,
        Value::Real(_) => SQLITE_FLOAT,
        Value::Text(_) | Value::RawText(_) => SQLITE_TEXT,
        Value::Blob(_) => SQLITE_BLOB,
    }
}

/// `sqlite3_value_bytes()` / `sqlite3_value_blob()` of a TEXT or BLOB value
fn vbytes(v: &Value) -> &[u8] {
    match v {
        Value::Text(s) => s.as_bytes(),
        Value::RawText(b) | Value::Blob(b) => b,
        _ => &[],
    }
}

fn vint(v: &Value) -> i64 {
    match v {
        Value::Integer(i) => *i,
        Value::Real(r) => *r as i64,
        _ => 0,
    }
}

fn vreal(v: &Value) -> f64 {
    match v {
        Value::Integer(i) => *i as f64,
        Value::Real(r) => *r,
        _ => 0.0,
    }
}

/// `sqlite3_mprintf("%w")`
fn w(s: &str) -> String {
    s.replace('"', "\"\"")
}

/// `sqlite3_mprintf("%q")`
fn q(s: &str) -> String {
    s.replace('\'', "''")
}

/// `sqlite3_mprintf("%Q")`
fn big_q(s: &str) -> String {
    format!("'{}'", q(s))
}

pub(super) fn varint_len(n: usize) -> usize {
    let mut v = Vec::new();
    session_varint_put(&mut v, n as i32);
    v.len()
}

// ---------------------------------------------------------------------------------------------
// The database handle and the row values (SessionHook)
// ---------------------------------------------------------------------------------------------

/// The part of `sqlite3 *db` the recording code uses to read the schema.
pub trait SessionSql {
    /// `sqlite3_prepare_v2()` + `sqlite3_step()` to the end: all rows, or the result code.
    fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, i32>;
    /// `sqlite3_table_column_metadata(db, zDb, zTab, 0, ...)`: the result code.
    fn column_metadata_rc(&mut self, db: &str, table: &str) -> i32;
}

/// `SessionSql` over a connection that is not inside a callback.
pub struct ConnSql<'a>(pub &'a Connection);

impl SessionSql for ConnSql<'_> {
    fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, i32> {
        match self.0.query(sql, &[]) {
            Ok(r) => Ok(r.rows.into_iter().map(|r| r.into_values()).collect()),
            Err(e) => Err(rc_of(&e)),
        }
    }
    fn column_metadata_rc(&mut self, db: &str, table: &str) -> i32 {
        match self.0.table_column_metadata(Some(db), table, None) {
            Ok(_) => SQLITE_OK,
            Err(e) => rc_of(&e),
        }
    }
}

/// `SessionSql` over the connection lent to a hook.
pub struct ScopedSql<'a>(pub &'a mut dyn ScopedScalarSql);

impl SessionSql for ScopedSql<'_> {
    fn rows(&mut self, sql: &str) -> Result<Vec<Vec<Value>>, i32> {
        if sql.is_empty() {
            // sqlite3_prepare_v2("") gives a NULL statement; sqlite3_step(NULL) is not ROW
            return Ok(Vec::new());
        }
        match self.0.run_one(sql) {
            Ok(q) => match q.step_error {
                Some(e) => Err(rc_of(&e)),
                None => Ok(q.rows.into_iter().map(|r| r.into_values()).collect()),
            },
            Err(e) => Err(rc_of(&e)),
        }
    }
    fn column_metadata_rc(&mut self, db: &str, table: &str) -> i32 {
        match self.0.table_column_metadata(Some(db), table, None) {
            Ok(_) => SQLITE_OK,
            Err(e) => rc_of(&e),
        }
    }
}

/// `SessionHook` (line 32): the old.* and new.* values of the change being recorded.
pub trait RowSource {
    /// `xOld`
    fn old(&mut self, i: i32) -> Result<Option<Value>, i32>;
    /// `xNew`
    fn new_value(&mut self, i: i32) -> Result<Option<Value>, i32>;
    /// `xCount`
    fn count(&mut self) -> i32;
    /// `xDepth`
    fn depth(&mut self) -> i32;
    /// `sqlite3_preupdate_blobwrite(db)`
    fn blobwrite(&mut self) -> i32 {
        -1
    }
}

/// `sessionPreupdateHooks()` (line 2022): the values of the pre-update hook.
pub struct PreUpdateSource<'a>(pub &'a PreUpdate);

impl RowSource for PreUpdateSource<'_> {
    fn old(&mut self, i: i32) -> Result<Option<Value>, i32> {
        self.0.old(i).map(Some).map_err(|e| rc_of(&e))
    }
    fn new_value(&mut self, i: i32) -> Result<Option<Value>, i32> {
        self.0.new_value(i).map(Some).map_err(|e| rc_of(&e))
    }
    fn count(&mut self) -> i32 {
        self.0.count()
    }
    fn depth(&mut self) -> i32 {
        self.0.depth()
    }
    fn blobwrite(&mut self) -> i32 {
        self.0.blobwrite()
    }
}

/// `SessionDiffCtx` and `sessionDiffOld/New/Count/Depth()` (line 2061): the current row of a
/// diff SELECT.
struct DiffSource {
    row: Vec<Value>,
    b_rowid: i32,
    n_old_off: i32,
}

impl RowSource for DiffSource {
    fn old(&mut self, i: i32) -> Result<Option<Value>, i32> {
        Ok(self.row.get((i + self.n_old_off + self.b_rowid) as usize).cloned())
    }
    fn new_value(&mut self, i: i32) -> Result<Option<Value>, i32> {
        Ok(self.row.get((i + self.b_rowid) as usize).cloned())
    }
    fn count(&mut self) -> i32 {
        (if self.n_old_off != 0 { self.n_old_off } else { self.row.len() as i32 }) - self.b_rowid
    }
    fn depth(&mut self) -> i32 {
        0
    }
}

/// `SessionStat1Ctx` and `sessionStat1Old/New/Count/Depth()` (line 1520): a zero-length blob
/// replaces each NULL read from the "idx" column of sqlite_stat1.
struct Stat1Source<'a> {
    inner: &'a mut dyn RowSource,
}

impl RowSource for Stat1Source<'_> {
    fn old(&mut self, i: i32) -> Result<Option<Value>, i32> {
        let v = self.inner.old(i)?;
        Ok(match v {
            Some(Value::Null) if i == 1 => Some(Value::Blob(Vec::new())),
            v => v,
        })
    }
    fn new_value(&mut self, i: i32) -> Result<Option<Value>, i32> {
        let v = self.inner.new_value(i)?;
        Ok(match v {
            Some(Value::Null) if i == 1 => Some(Value::Blob(Vec::new())),
            v => v,
        })
    }
    fn count(&mut self) -> i32 {
        self.inner.count()
    }
    fn depth(&mut self) -> i32 {
        self.inner.depth()
    }
    fn blobwrite(&mut self) -> i32 {
        self.inner.blobwrite()
    }
}

// ---------------------------------------------------------------------------------------------
// Structures (lines 40-330)
// ---------------------------------------------------------------------------------------------

/// `struct SessionChange` (line 311). `nRecord` is `record.len()`.
pub struct SessionChange {
    pub op: u8,
    pub b_indirect: bool,
    pub n_record_field: usize,
    pub n_max_size: i64,
    pub record: Vec<u8>,
    /// The budget share of a change a changegroup built (`sqlite3_malloc64(sizeof(SessionChange)
    /// + nRec)`, 6245/6279/6346); changes of a session are counted in `SessionState::guards`.
    pub guard: Option<MemGuard>,
}

impl SessionChange {
    fn heap_size(&self) -> i64 {
        (40 + self.record.len()) as i64
    }
}

/// `struct SessionTable` (line 125). A bucket of `ap_change` lists its changes from the tail
/// of the C chain to the head: the head, where C pushes new changes, is the LAST element.
#[derive(Default)]
pub struct SessionTable {
    pub name: String,
    pub n_col: usize,
    pub n_total_col: i32,
    pub b_stat1: bool,
    pub b_rowid: bool,
    pub az_col: Vec<String>,
    pub az_dflt: Vec<Option<String>>,
    pub ai_idx: Vec<i32>,
    pub ab_pk: Option<Vec<u8>>,
    /// `pDfltStmt` after its first `sqlite3_step()`: the default values of the columns
    pub dflt_row: Option<Vec<Value>>,
    /// Size of the block sessionTableInfo() allocated for `az_col` (line 1146), and for a
    /// changegroup table the budget share of it
    pub alloc_bytes: usize,
    pub info_guard: Option<MemGuard>,
    /// The `SessionTable` object of a changegroup (`sqlite3_malloc64`, 6556)
    pub obj_guard: Option<MemGuard>,
    pub n_entry: i32,
    pub ap_change: Vec<Vec<SessionChange>>,
    /// The budget share of the `apChange` array of a changegroup table (1006)
    pub hash_guard: Option<MemGuard>,
}

impl SessionTable {
    /// `nChange`
    pub fn n_change(&self) -> usize {
        self.ap_change.len()
    }
}

/// The output of `sessionTableInfo()` (line 1063).
pub struct TableInfo {
    pub n_col: usize,
    pub n_total_col: i32,
    pub az_col: Vec<String>,
    pub az_dflt: Vec<Option<String>>,
    pub ai_idx: Vec<i32>,
    pub ab_pk: Vec<u8>,
    pub b_rowid: bool,
    /// The `pAlloc` block of sessionTableInfo() (line 1146) that holds the names: its size and
    /// the budget share, kept by whoever keeps the table description.
    pub alloc_bytes: usize,
    pub guard: MemGuard,
}

/// `sqlite3_session` (line 42) without `db`/`pNext`/`hook`.
pub struct SessionState {
    pub z_db: String,
    pub b_enable_size: bool,
    pub b_enable: bool,
    pub b_indirect: bool,
    pub b_auto_attach: i32,
    pub b_implicit_pk: bool,
    pub rc: i32,
    pub x_table_filter: Option<TableFilter>,
    pub n_malloc: i64,
    /// The budget share of every `sessionMalloc64()` allocation that is alive (the guard
    /// gives it back when dropped; `sessionFree()` drops the one of that size).
    guards: Vec<(usize, MemGuard)>,
    /// `pZeroBlob` (line 1800): the `sqlite3ValueNew()` kept by the first sqlite_stat1 change
    zero_blob: Option<MemGuard>,
    pub n_max_changeset_size: i64,
    pub tables: Vec<SessionTable>,
}

fn text_of(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::Text(s) => Some(s.clone()),
        other => Some(String::from_utf8_lossy(vbytes(other)).into_owned()),
    }
}

/// `sessionTableInfo()` (line 1063)
pub fn session_table_info(
    sql: &mut dyn SessionSql,
    z_db: &str,
    z_this: &str,
    want_rowid: bool,
) -> Result<TableInfo, i32> {
    let z_pragma: String;
    if z_this.len() == 12 && z_this.eq_ignore_ascii_case("sqlite_stat1") {
        let rc = sql.column_metadata_rc(z_db, z_this);
        if rc == SQLITE_OK {
            // For sqlite_stat1, pretend that (tbl,idx) is the PRIMARY KEY.
            z_pragma = "SELECT 0, 'tbl',  '', 0, '', 1, 0     UNION ALL \
                        SELECT 1, 'idx',  '', 0, '', 2, 0     UNION ALL \
                        SELECT 2, 'stat', '', 0, '', 0, 0"
                .to_owned();
        } else if rc == SQLITE_ERROR {
            z_pragma = String::new();
        } else {
            return Err(rc);
        }
    } else {
        z_pragma = format!("PRAGMA '{}'.table_xinfo('{}')", q(z_db), q(z_this));
    }
    let rows = sql.rows(&z_pragma)?;

    let mut b_rowid = want_rowid;
    let mut n_db_col = 0usize;
    for r in &rows {
        if r.get(6).map(vint).unwrap_or(0) == 0 {
            n_db_col += 1;
        }
        if r.get(5).map(vint).unwrap_or(0) != 0 {
            b_rowid = false;
        }
    }
    if n_db_col == 0 {
        b_rowid = false;
    }
    n_db_col += b_rowid as usize;

    let mut az_col = Vec::new();
    let mut az_dflt = Vec::new();
    let mut ab_pk = Vec::new();
    let mut ai_idx = Vec::new();
    let mut n_total_col = 0;
    if b_rowid {
        az_col.push(SESSIONS_ROWID.to_owned());
        az_dflt.push(None);
        ab_pk.push(1u8);
        ai_idx.push(-1);
    }
    for r in &rows {
        if r.get(6).map(vint).unwrap_or(0) == 0 {
            let Some(name) = r.get(1).and_then(text_of) else { break };
            az_col.push(name);
            az_dflt.push(r.get(4).and_then(text_of));
            ab_pk.push(r.get(5).map(vint).unwrap_or(0) as u8);
            ai_idx.push(r.first().map(vint).unwrap_or(0) as i32);
        }
        n_total_col += 1;
    }
    // pAlloc = sessionMalloc64(pSession, nByte) (line 1146): SQLITE_NOMEM if it fails
    let alloc_bytes = az_col.iter().map(|s| s.len() + 1).sum::<usize>() + n_db_col * 22;
    let guard = malloc64(alloc_bytes)?;
    Ok(TableInfo { n_col: n_db_col, n_total_col, az_col, az_dflt, ai_idx, ab_pk, b_rowid, alloc_bytes, guard })
}

// ---------------------------------------------------------------------------------------------
// Hashing (lines 540-1000)
// ---------------------------------------------------------------------------------------------

/// `HASH_APPEND`
fn hash_append(h: u32, add: u32) -> u32 {
    (h << 3) ^ h ^ add
}

fn hash_append_i64(h: u32, i: i64) -> u32 {
    let h = hash_append(h, (i & 0xFFFF_FFFF) as u32);
    hash_append(h, ((i >> 32) & 0xFFFF_FFFF) as u32)
}

fn hash_append_blob(mut h: u32, z: &[u8]) -> u32 {
    for &b in z {
        h = hash_append(h, b as u32);
    }
    h
}

/// `sessionSerialLen()` (line 744)
pub fn session_serial_len(a: &[u8]) -> usize {
    let e = a[0];
    if e == SQLITE_INTEGER || e == SQLITE_FLOAT {
        return 9;
    }
    if e == SQLITE_TEXT || e == SQLITE_BLOB {
        let (v, n) = session_varint_get(&a[1..]);
        return v as usize + 1 + n;
    }
    1
}

/// `sessionPreupdateHash()` (line 567): the hash of the PK of the old.* or new.* row, and
/// whether the PK has a NULL.
fn session_preupdate_hash(
    i_rowid: i64,
    tab: &SessionTable,
    b_new: bool,
    src: &mut dyn RowSource,
) -> Result<(usize, bool), i32> {
    let mut h = 0u32;
    let mut b_null = false;
    if tab.b_rowid {
        h = hash_append_i64(h, i_rowid);
    } else {
        let ab_pk = tab.ab_pk.as_ref().expect("a table with a PRIMARY KEY");
        for i in 0..tab.n_col {
            if ab_pk[i] != 0 {
                let i_idx = tab.ai_idx[i];
                let p_val = if b_new { src.new_value(i_idx)? } else { src.old(i_idx)? };
                let p_val = p_val.unwrap_or(Value::Null);
                let e_type = vtype(&p_val);
                h = hash_append(h, e_type as u32);
                if e_type == SQLITE_INTEGER || e_type == SQLITE_FLOAT {
                    let i_val = if e_type == SQLITE_INTEGER { vint(&p_val) } else { vreal(&p_val).to_bits() as i64 };
                    h = hash_append_i64(h, i_val);
                } else if e_type == SQLITE_TEXT || e_type == SQLITE_BLOB {
                    h = hash_append_blob(h, vbytes(&p_val));
                } else {
                    b_null = true;
                }
            }
        }
    }
    Ok(((h % tab.n_change() as u32) as usize, b_null))
}

/// `sessionChangeHash()` (line 660)
pub fn session_change_hash(tab: &SessionTable, b_pk_only: bool, record: &[u8], n_bucket: usize) -> usize {
    let mut h = 0u32;
    let mut a = 0usize;
    let ab_pk = tab.ab_pk.as_ref().expect("a table with a PRIMARY KEY");
    for i in 0..tab.n_col {
        let is_pk = ab_pk[i] != 0;
        if b_pk_only && !is_pk {
            continue;
        }
        if is_pk {
            let e_type = record[a];
            a += 1;
            h = hash_append(h, e_type as u32);
            if e_type == SQLITE_INTEGER || e_type == SQLITE_FLOAT {
                h = hash_append_i64(h, session_get_i64(&record[a..]));
                a += 8;
            } else if e_type == SQLITE_TEXT || e_type == SQLITE_BLOB {
                let (n, l) = session_varint_get(&record[a..]);
                a += l;
                h = hash_append_blob(h, &record[a..a + n as usize]);
                a += n as usize;
            }
        } else {
            a += session_serial_len(&record[a..]);
        }
    }
    (h as u64 % n_bucket as u64) as usize
}

/// `sessionChangeEqual()` (line 709)
pub fn session_change_equal(
    tab: &SessionTable,
    b_left_pk_only: bool,
    a_left: &[u8],
    b_right_pk_only: bool,
    a_right: &[u8],
) -> bool {
    let (mut a1, mut a2) = (0usize, 0usize);
    let ab_pk = tab.ab_pk.as_ref().expect("a table with a PRIMARY KEY");
    for i_col in 0..tab.n_col {
        if ab_pk[i_col] != 0 {
            let n1 = session_serial_len(&a_left[a1..]);
            let n2 = session_serial_len(&a_right[a2..]);
            if n1 != n2 || a_left[a1..a1 + n1] != a_right[a2..a2 + n2] {
                return false;
            }
            a1 += n1;
            a2 += n2;
        } else {
            if !b_left_pk_only {
                a1 += session_serial_len(&a_left[a1..]);
            }
            if !b_right_pk_only {
                a2 += session_serial_len(&a_right[a2..]);
            }
        }
    }
    true
}

/// `sessionPreupdateEqual()` (line 936)
fn session_preupdate_equal(
    i_rowid: i64,
    tab: &SessionTable,
    change: &SessionChange,
    op: u8,
    src: &mut dyn RowSource,
) -> bool {
    let rec = &change.record;
    if tab.b_rowid {
        if rec[0] != SQLITE_INTEGER {
            return false;
        }
        return session_get_i64(&rec[1..]) == i_rowid;
    }
    let ab_pk = tab.ab_pk.as_ref().expect("a table with a PRIMARY KEY");
    let mut a = 0usize;
    for i_col in 0..tab.n_col {
        if ab_pk[i_col] == 0 {
            a += session_serial_len(&rec[a..]);
        } else {
            let e_type = rec[a];
            a += 1;
            let i_idx = tab.ai_idx[i_col];
            let p_val = if op == SQLITE_INSERT { src.new_value(i_idx) } else { src.old(i_idx) };
            let p_val = p_val.ok().flatten().unwrap_or(Value::Null);
            if vtype(&p_val) != e_type {
                return false;
            }
            if e_type == SQLITE_INTEGER || e_type == SQLITE_FLOAT {
                let i_val = session_get_i64(&rec[a..]);
                a += 8;
                if e_type == SQLITE_INTEGER {
                    if vint(&p_val) != i_val {
                        return false;
                    }
                } else if vreal(&p_val) != f64::from_bits(i_val as u64) {
                    return false;
                }
            } else {
                let (n, l) = session_varint_get(&rec[a..]);
                a += l;
                let z = vbytes(&p_val);
                if z.len() != n as usize {
                    return false;
                }
                if n > 0 && rec[a..a + n as usize] != *z {
                    return false;
                }
                a += n as usize;
            }
        }
    }
    true
}

/// `sessionSerializeValue()` (line 423) with no output buffer: the size of the value.
fn serialized_size(v: Option<&Value>) -> i64 {
    match v {
        None | Some(Value::Null) => 1,
        Some(Value::Integer(_)) | Some(Value::Real(_)) => 9,
        Some(v) => {
            let n = vbytes(v).len();
            (1 + varint_len(n) + n) as i64
        }
    }
}

/// The fields of `SessionTable` that `sessionUpdateMaxSize()` reads.
struct SessionTableView<'a> {
    b_rowid: bool,
    n_col: usize,
    ai_idx: &'a [i32],
    ab_pk: &'a Option<Vec<u8>>,
}

/// `sessionUpdateMaxSize()` (line 1636)
fn session_update_max_size(
    op: u8,
    tab: &SessionTableView<'_>,
    c: &mut SessionChange,
    src: &mut dyn RowSource,
    max_changeset_size: &mut i64,
) -> i32 {
    let ab_pk = tab.ab_pk.as_ref().expect("a table with a PRIMARY KEY");
    let mut n_new: i64 = 2;
    if c.op == SQLITE_INSERT {
        if tab.b_rowid {
            n_new += 9;
        }
        if op != SQLITE_DELETE {
            for ii in 0..tab.n_col {
                let p = src.new_value(tab.ai_idx[ii]).ok().flatten();
                n_new += serialized_size(p.as_ref());
            }
        }
    } else if op == SQLITE_DELETE {
        n_new += c.record.len() as i64;
        if src.blobwrite() >= 0 {
            n_new += c.record.len() as i64;
        }
    } else {
        let mut csr = 0usize;
        if tab.b_rowid {
            n_new += 9 + 1;
            csr += 9;
        }
        for ii in tab.b_rowid as usize..tab.n_col {
            let mut b_changed = true;
            let mut n_old = 0usize;
            let i_idx = tab.ai_idx[ii];
            let Some(p) = src.new_value(i_idx).ok().flatten() else {
                return SQLITE_NOMEM;
            };
            let e_type = c.record[csr];
            csr += 1;
            match e_type {
                SQLITE_NULL => b_changed = vtype(&p) != SQLITE_NULL,
                SQLITE_FLOAT | SQLITE_INTEGER => {
                    if e_type == vtype(&p) {
                        let i_val = session_get_i64(&c.record[csr..]);
                        b_changed = if e_type == SQLITE_INTEGER {
                            i_val != vint(&p)
                        } else {
                            f64::from_bits(i_val as u64) != vreal(&p)
                        };
                    }
                    n_old = 8;
                    csr += 8;
                }
                _ => {
                    let (n_byte, l) = session_varint_get(&c.record[csr..]);
                    csr += l;
                    n_old = l + n_byte as usize;
                    if e_type == vtype(&p) && n_byte as usize == vbytes(&p).len() && c.record[csr..csr + n_byte as usize] == *vbytes(&p) {
                        b_changed = false;
                    }
                    csr += n_byte as usize;
                }
            }
            if b_changed && ab_pk[ii] != 0 {
                n_new = c.record.len() as i64 + 2;
                break;
            }
            if b_changed {
                n_new += 1 + n_old as i64;
                n_new += serialized_size(Some(&p));
            } else if ab_pk[ii] != 0 {
                n_new += 2 + n_old as i64;
            } else {
                n_new += 2;
            }
        }
    }
    if n_new > c.n_max_size {
        let n_incr = n_new - c.n_max_size;
        c.n_max_size = n_new;
        *max_changeset_size += n_incr;
    }
    SQLITE_OK
}

/// The number of buckets `sessionGrowHash()` (line 1001) allocates, 0 if the table is not grown.
pub fn session_grow_hash_size(tab: &SessionTable) -> usize {
    let (n_change, n_entry) = (tab.n_change(), tab.n_entry as usize);
    if n_change == 0 || n_entry >= n_change / 2 { 2 * if n_change != 0 { n_change } else { 128 } } else { 0 }
}

/// `sessionGrowHash()` (line 996) without the memory accounting: if required, grow the hash
/// table of `tab`; returns the old and the new number of buckets when it grew.
pub fn session_grow_hash(tab: &mut SessionTable, b_patchset: bool) -> Option<(usize, usize)> {
    let (n_change, n_entry) = (tab.n_change(), tab.n_entry as usize);
    if n_change == 0 || n_entry >= n_change / 2 {
        let n_new = 2 * if n_change != 0 { n_change } else { 128 };
        let old = std::mem::take(&mut tab.ap_change);
        let mut ap_new: Vec<Vec<SessionChange>> = (0..n_new).map(|_| Vec::new()).collect();
        for bucket in old.into_iter() {
            // from the head of the C chain to its tail
            for p in bucket.into_iter().rev() {
                let b_pk_only = p.op == SQLITE_DELETE && b_patchset;
                let i_hash = session_change_hash(tab, b_pk_only, &p.record, n_new);
                ap_new[i_hash].push(p);
            }
        }
        tab.ap_change = ap_new;
        return Some((n_change, n_new));
    }
    None
}

// ---------------------------------------------------------------------------------------------
// The session object (lines 1000-2470)
// ---------------------------------------------------------------------------------------------

impl SessionState {
    /// The new session object of `sqlite3session_create()` (line 2330)
    pub fn new(z_db: &str) -> SessionState {
        SessionState {
            z_db: z_db.to_owned(),
            b_enable_size: false,
            b_enable: true,
            b_indirect: false,
            b_auto_attach: 0,
            b_implicit_pk: false,
            rc: 0,
            x_table_filter: None,
            n_malloc: 0,
            guards: Vec::new(),
            zero_blob: None,
            n_max_changeset_size: 0,
            tables: Vec::new(),
        }
    }

    /// `sessionMalloc64()` (line 481): the allocation counter
    /// Returns `SQLITE_NOMEM` when `sqlite3_malloc64()` fails (a failed budgeted allocation,
    /// `sessionMalloc64()` returns 0 and `nMalloc` is not changed).
    fn malloc(&mut self, n: usize) -> i32 {
        match malloc64(n) {
            Ok(g) => {
                self.guards.push((n, g));
                self.n_malloc += ((n + 7) & !7) as i64;
                SQLITE_OK
            }
            Err(rc) => rc,
        }
    }

    /// A block allocated by `sessionMalloc64()` inside `sessionTableInfo()`.
    fn adopt(&mut self, n: usize, g: MemGuard) {
        self.guards.push((n, g));
        self.n_malloc += ((n + 7) & !7) as i64;
    }

    /// `sessionFree()` (line 492)
    fn free(&mut self, n: usize) {
        if let Some(i) = self.guards.iter().rposition(|(sz, _)| *sz == n) {
            self.guards.swap_remove(i);
        }
        self.n_malloc -= ((n + 7) & !7) as i64;
    }

    /// `sessionGrowHash()` (line 996)
    fn grow_hash(&mut self, b_patchset: bool, ti: usize) -> i32 {
        let tab = &self.tables[ti];
        let n_new = session_grow_hash_size(tab);
        if n_new == 0 {
            return SQLITE_OK;
        }
        let n_old = tab.n_change();
        // apNew = sessionMalloc64(...): "It is possible that a non-fatal OOM error occurs in
        // this function. In that case the hash-table does not grow, but SQLITE_OK is returned
        // anyway."
        if self.malloc(8 * n_new) != SQLITE_OK {
            return if n_old == 0 { SQLITE_ERROR } else { SQLITE_OK };
        }
        let _ = session_grow_hash(&mut self.tables[ti], b_patchset);
        if n_old > 0 {
            self.free(8 * n_old);
        }
        SQLITE_OK
    }

    /// `sessionInitTable()` (line 1230): returns true when changes to the table are to be
    /// ignored (an error, or no PRIMARY KEY).
    fn init_table(&mut self, ti: usize, sql: &mut dyn SessionSql) -> bool {
        let mut rc = SQLITE_OK;
        if self.tables[ti].n_col == 0 {
            self.tables[ti].ab_pk = None;
            let name = self.tables[ti].name.clone();
            match session_table_info(sql, &self.z_db, &name, self.b_implicit_pk) {
                Ok(info) => {
                    // the block of line 1146 was allocated by session_table_info()
                    self.adopt(info.alloc_bytes, info.guard);
                    let tab = &mut self.tables[ti];
                    tab.alloc_bytes = info.alloc_bytes;
                    tab.n_col = info.n_col;
                    tab.n_total_col = info.n_total_col;
                    tab.az_col = info.az_col;
                    tab.az_dflt = info.az_dflt;
                    tab.ai_idx = info.ai_idx;
                    tab.b_rowid = info.b_rowid;
                    if info.ab_pk.iter().any(|&b| b != 0) {
                        tab.ab_pk = Some(info.ab_pk);
                    }
                    if tab.name.eq_ignore_ascii_case("sqlite_stat1") {
                        tab.b_stat1 = true;
                    }
                    if self.b_enable_size {
                        let tab = &self.tables[ti];
                        self.n_max_changeset_size +=
                            (1 + varint_len(tab.n_col) + tab.n_col + tab.name.len() + 1) as i64;
                    }
                }
                Err(r) => rc = r,
            }
        }
        self.rc = rc;
        rc != 0 || self.tables[ti].ab_pk.is_none()
    }

    /// `sessionReinitTable()` (line 1285)
    fn reinit_table(&mut self, ti: usize, sql: &mut dyn SessionSql) -> i32 {
        let name = self.tables[ti].name.clone();
        match session_table_info(sql, &self.z_db, &name, self.b_implicit_pk) {
            Err(r) => self.rc = r,
            Ok(info) => {
                self.rc = SQLITE_OK;
                let tab = &self.tables[ti];
                if tab.n_col > info.n_col || tab.b_rowid != info.b_rowid {
                    self.rc = SQLITE_SCHEMA;
                } else {
                    let old_pk = tab.ab_pk.clone().unwrap_or_default();
                    for ii in 0..info.n_col {
                        if ii < tab.n_col {
                            if old_pk[ii] != info.ab_pk[ii] {
                                self.rc = SQLITE_SCHEMA;
                            }
                        } else if info.ab_pk[ii] != 0 {
                            self.rc = SQLITE_SCHEMA;
                        }
                    }
                    let n_old_col = tab.n_col;
                    let n_col = info.n_col;
                    // The new block replaces the old one (1311-1318); sqlite3_free() of the old
                    // one (1332) does not touch nMalloc, the new one was counted when allocated.
                    let old_alloc = tab.alloc_bytes;
                    self.n_malloc += ((info.alloc_bytes + 7) & !7) as i64;
                    if self.rc == SQLITE_OK {
                        if let Some(i) = self.guards.iter().rposition(|(sz, _)| *sz == old_alloc) {
                            self.guards.swap_remove(i);
                        }
                        self.guards.push((info.alloc_bytes, info.guard));
                        let tab = &mut self.tables[ti];
                        tab.alloc_bytes = info.alloc_bytes;
                        tab.az_col = info.az_col;
                        tab.n_col = info.n_col;
                        tab.n_total_col = info.n_total_col;
                        tab.az_dflt = info.az_dflt;
                        tab.ab_pk = Some(info.ab_pk);
                        tab.ai_idx = info.ai_idx;
                    }
                    if self.b_enable_size {
                        self.n_max_changeset_size += n_col as i64 - n_old_col as i64;
                        self.n_max_changeset_size += varint_len(n_col) as i64;
                        self.n_max_changeset_size -= varint_len(n_old_col) as i64;
                    }
                }
            }
        }
        self.rc
    }

    /// `sessionUpdateOneChange()` (line 1335): the old.* record of the change in bucket
    /// `b`, position `pos` gets the default values of the fields it is missing.
    fn update_one_change(&mut self, ti: usize, b: usize, pos: usize, n_col: usize, dflt: &[Value]) -> i32 {
        loop {
            let old_size;
            let n_incr;
            {
                let c = &mut self.tables[ti].ap_change[b][pos];
                if c.n_record_field >= n_col {
                    return SQLITE_OK;
                }
                old_size = c.heap_size();
                let field = c.n_record_field;
                let v = dflt.get(field).cloned().unwrap_or(Value::Null);
                // nByte = nIncr + (sizeof(SessionChange) + pOld->nRecord); pNew =
                // sessionMalloc64(pSession, nByte) (line 1368)
                let mut tmp = Vec::new();
                session_append_value(&mut tmp, Some(&v));
                let n_byte = old_size as usize + tmp.len();
                let r = self.malloc(n_byte);
                if r != SQLITE_OK {
                    return r;
                }
                let c = &mut self.tables[ti].ap_change[b][pos];
                c.record.extend_from_slice(&tmp);
                n_incr = tmp.len() as i64;
                c.n_record_field += 1;
                c.n_max_size += n_incr;
            }
            let new_size = self.tables[ti].ap_change[b][pos].heap_size();
            // sessionFree(pSession, pOld)
            self.free(old_size as usize);
            let _ = new_size;
            self.n_max_changeset_size += n_incr;
        }
    }

    /// `sessionAppendDflt()` (`sqlite3session.c:1540-1575`, trunk `d02fea4`):
    /// appends a column default value as an SQL expression. Unquoted or quoted identifiers
    /// (other than NULL/TRUE/FALSE/CURRENT_*) are dequoted and emitted as single-quoted strings
    /// so `SELECT <dflt>` does not interpret them as column names.
    pub(super) fn append_dflt_expr(out: &mut String, z_dflt: &str) {
        const AZ_WORD: [&str; 6] = [
            "null",
            "true",
            "false",
            "current_date",
            "current_time",
            "current_timestamp",
        ];
        let bytes = z_dflt.as_bytes();
        let b_id = if matches!(bytes.first(), Some(b'"' | b'[' | b'`')) {
            true
        } else {
            let all_id = !bytes.is_empty()
                && bytes.iter().all(|&c| {
                    c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || (c & 0x80) != 0
                });
            all_id
                && !bytes[0].is_ascii_digit()
                && !AZ_WORD.iter().any(|w| z_dflt.eq_ignore_ascii_case(w))
        };
        if b_id {
            let dequoted = {
                // sqlite3Dequote(): strip matching SQL identifier quotes ("", ``, [])
                let b = z_dflt.as_bytes();
                let q = b.first().copied().unwrap_or(0);
                if matches!(q, b'"' | b'`' | b'\'') && b.len() >= 2 && b[b.len() - 1] == q {
                    let inner = &z_dflt[1..z_dflt.len() - 1];
                    let qch = q as char;
                    let mut s = String::with_capacity(inner.len());
                    let mut chars = inner.chars().peekable();
                    while let Some(ch) = chars.next() {
                        if ch == qch && chars.peek() == Some(&qch) {
                            chars.next();
                        }
                        s.push(ch);
                    }
                    s
                } else if q == b'[' && b.len() >= 2 && b[b.len() - 1] == b']' {
                    z_dflt[1..z_dflt.len() - 1].to_owned()
                } else {
                    z_dflt.to_owned()
                }
            };
            out.push('\'');
            for ch in dequoted.chars() {
                if ch == '\'' {
                    out.push_str("''");
                } else {
                    out.push(ch);
                }
            }
            out.push('\'');
        } else {
            out.push_str(z_dflt);
        }
    }

    /// `sessionUpdateChanges()` (line 1457)
    fn update_changes(&mut self, ti: usize, sql: &mut dyn SessionSql) -> i32 {
        let tab = &self.tables[ti];
        // sessionPrepareDfltStmt() (`sqlite3session.c:1599`, trunk `d02fea4`)
        let mut z = String::from("SELECT");
        let mut sep = " ";
        for ii in 0..tab.n_col {
            let z_dflt = tab.az_dflt[ii].as_deref().unwrap_or("NULL");
            z.push_str(sep);
            Self::append_dflt_expr(&mut z, z_dflt);
            // Newline is required in case zDflt ends with a "--" comment.
            sep = "\n, ";
        }
        let mut rc = SQLITE_OK;
        match sql.rows(&z) {
            Err(r) => rc = r,
            Ok(rows) => {
                if let Some(row) = rows.first() {
                    let n_col = self.tables[ti].n_col;
                    for b in 0..self.tables[ti].n_change() {
                        // from the head of the chain: the last element first
                        for pos in (0..self.tables[ti].ap_change[b].len()).rev() {
                            if self.tables[ti].ap_change[b][pos].n_record_field != n_col {
                                let r = self.update_one_change(ti, b, pos, n_col, row);
                                if r != SQLITE_OK {
                                    rc = r;
                                }
                            }
                        }
                    }
                }
            }
        }
        self.rc = rc;
        self.rc
    }

    /// `sessionPreupdateOneChange()` (line 1744)
    pub fn preupdate_one_change(
        &mut self,
        op: u8,
        i_rowid: i64,
        ti: usize,
        src: &mut dyn RowSource,
        sql: &mut dyn SessionSql,
    ) {
        if self.rc != 0 {
            return;
        }
        // Load table details if required
        if self.init_table(ti, sql) {
            return;
        }
        // Check the number of columns in this xPreUpdate call matches the number of columns
        // in the table.
        let n_expect = src.count();
        if self.tables[ti].n_total_col < n_expect {
            if self.reinit_table(ti, sql) != 0 {
                return;
            }
            if self.update_changes(ti, sql) != 0 {
                return;
            }
        }
        if self.tables[ti].n_total_col != n_expect {
            self.rc = SQLITE_SCHEMA;
            return;
        }
        // Grow the hash table if required
        if self.grow_hash(false, ti) != 0 {
            self.rc = SQLITE_NOMEM;
            return;
        }
        if self.tables[ti].b_stat1 && self.zero_blob.is_none() {
            // sqlite3ValueNew(0) (line 1800)
            match malloc64(std::mem::size_of::<Value>()) {
                Ok(g) => self.zero_blob = Some(g),
                Err(rc) => {
                    self.rc = rc;
                    return;
                }
            }
        }
        let mut stat1;
        let src: &mut dyn RowSource = if self.tables[ti].b_stat1 {
            stat1 = Stat1Source { inner: src };
            &mut stat1
        } else {
            src
        };
        let rc = self.preupdate_one_change_body(op, i_rowid, ti, src);
        if rc != SQLITE_OK {
            self.rc = rc;
        }
    }

    /// The part of `sessionPreupdateOneChange()` after the hook is replaced for sqlite_stat1.
    fn preupdate_one_change_body(&mut self, op: u8, i_rowid: i64, ti: usize, src: &mut dyn RowSource) -> i32 {
        // Calculate the hash-key for this change. If the primary key of the row includes a
        // NULL value, exit early. Such changes are ignored by the session module.
        let (i_hash, b_null) = match session_preupdate_hash(i_rowid, &self.tables[ti], op == SQLITE_INSERT, src) {
            Ok(r) => r,
            Err(rc) => return rc,
        };
        if b_null {
            return SQLITE_OK;
        }
        // Search the hash table for an existing record for this row.
        let tab = &self.tables[ti];
        let mut found = None;
        for pos in (0..tab.ap_change[i_hash].len()).rev() {
            if session_preupdate_equal(i_rowid, tab, &tab.ap_change[i_hash][pos], op, src) {
                found = Some(pos);
                break;
            }
        }
        let pos = match found {
            None => {
                // Create a new change object containing all the old values (if this is an
                // SQLITE_UPDATE or SQLITE_DELETE), or just the PK values (if this is an INSERT).
                self.tables[ti].n_entry += 1;
                let tab = &self.tables[ti];
                let ab_pk = tab.ab_pk.as_ref().expect("a table with a PRIMARY KEY");
                let mut record = Vec::new();
                if tab.b_rowid {
                    record.push(SQLITE_INTEGER);
                    record.extend_from_slice(&i_rowid.to_be_bytes());
                }
                for i in tab.b_rowid as usize..tab.n_col {
                    let i_idx = tab.ai_idx[i];
                    let p: Option<Value> = if op != SQLITE_INSERT {
                        // This may fail if the column has a non-NULL default and was added
                        // using ALTER TABLE ADD COLUMN after this record was created.
                        match src.old(i_idx) {
                            Ok(v) => v,
                            Err(rc) => return rc,
                        }
                    } else if ab_pk[i] != 0 {
                        src.new_value(i_idx).ok().flatten()
                    } else {
                        None
                    };
                    session_append_value(&mut record, p.as_ref());
                }
                let b_indirect = self.b_indirect || src.depth() != 0;
                let n_col = tab.n_col;
                let change = SessionChange { op, b_indirect, n_record_field: n_col, n_max_size: 0, record, guard: None };
                let n = change.heap_size() as usize;
                // pC = sessionMalloc64(pSession, nByte) (line 1861); nEntry was counted at 1833
                // and stays counted when the allocation fails
                let r = self.malloc(n);
                if r != SQLITE_OK {
                    return r;
                }
                let bucket = &mut self.tables[ti].ap_change[i_hash];
                bucket.push(change);
                bucket.len() - 1
            }
            Some(pos) => {
                let c = &mut self.tables[ti].ap_change[i_hash][pos];
                if c.b_indirect {
                    // If the existing change is considered "indirect", but this current change
                    // is "direct", mark the change object as direct.
                    if src.depth() == 0 && !self.b_indirect {
                        c.b_indirect = false;
                    }
                }
                pos
            }
        };
        if self.b_enable_size {
            let SessionTable { b_rowid, n_col, ai_idx, ab_pk, ap_change, .. } = &mut self.tables[ti];
            let view = SessionTableView { b_rowid: *b_rowid, n_col: *n_col, ai_idx, ab_pk };
            let c = &mut ap_change[i_hash][pos];
            return session_update_max_size(op, &view, c, src, &mut self.n_max_changeset_size);
        }
        SQLITE_OK
    }

    /// `sqlite3session_attach()` (line 2455)
    pub fn attach(&mut self, z_name: Option<&str>) -> i32 {
        match z_name {
            None => self.b_auto_attach = 1,
            Some(name) => {
                if !self.tables.iter().any(|t| t.name.eq_ignore_ascii_case(name)) {
                    // The new object is linked onto the end of the list, so that tables
                    // appear in the correct order when a changeset is generated.
                    // pTab = sessionMalloc64(pSession, sizeof(SessionTable) + nName + 1) (line 2513)
                    let r = self.malloc(128 + name.len() + 1);
                    if r != SQLITE_OK {
                        return r;
                    }
                    self.tables.push(SessionTable { name: name.to_owned(), ..SessionTable::default() });
                }
            }
        }
        SQLITE_OK
    }

    /// The lookup half of `sessionFindTable()` (line 1927, loop at 1934-1937).
    fn lookup_table(&self, z_name: &str) -> Option<usize> {
        self.tables.iter().position(|t| t.name.eq_ignore_ascii_case(z_name))
    }

    /// The auto-attach tail of `sessionFindTable()` (lines 1939-1957) once `xTableFilter` has
    /// said yes: `sqlite3session_attach()` and the new last table.
    fn attach_found(&mut self, z_name: &str) -> (i32, Option<usize>) {
        let rc = self.attach(Some(z_name));
        if rc == SQLITE_OK { (rc, Some(self.tables.len() - 1)) } else { (rc, None) }
    }
}

/// `sessionFindTable()` (line 1927). The table filter (a Tcl script in test_session.c, line
/// 183) is called with no lock held on the session: in C a session has no lock of its own,
/// only `db->mutex`, so the callback may use the same session (`enable`, `attach`, ...).
pub(crate) fn find_table(session: &Mutex<SessionState>, z_name: &str) -> (i32, Option<usize>) {
    let filter = {
        let s = lock(session);
        if let Some(i) = s.lookup_table(z_name) {
            return (SQLITE_OK, Some(i));
        }
        if s.b_auto_attach == 0 {
            return (SQLITE_OK, None);
        }
        s.x_table_filter.clone()
    };
    // If there is a table-filter configured, invoke it. If it returns 0, do not
    // automatically add the new table.
    let pass = match filter {
        None => true,
        Some(f) => f(z_name),
    };
    if !pass {
        return (SQLITE_OK, None);
    }
    let mut s = lock(session);
    // (a callback that attached the table itself: `sqlite3session_attach()` ignores a table
    // that exists and C then takes the last table of the list, which is that table unless the
    // callback attached more tables after it, where C's assert at 1953 fails; here the table is
    // looked up by name)
    match s.lookup_table(z_name) {
        Some(i) => (SQLITE_OK, Some(i)),
        None => s.attach_found(z_name),
    }
}

// ---------------------------------------------------------------------------------------------
// Changeset generation (lines 2640-3330)
// ---------------------------------------------------------------------------------------------

/// `sessionAppendUpdate()` (line 2700)
fn session_append_update(
    buf: &mut SessionBuffer,
    b_patchset: bool,
    row: &[Value],
    p: &SessionChange,
    ab_pk: &[u8],
) -> i32 {
    let mut rc = SQLITE_OK;
    let mut buf2 = SessionBuffer::new();
    let mut b_noop = true;
    let n_rewind = buf.len();
    let mut csr = 0usize;
    append_byte(buf, SQLITE_UPDATE, &mut rc);
    append_byte(buf, p.b_indirect as u8, &mut rc);
    for (i, col) in row.iter().enumerate() {
        let mut b_changed = false;
        let n_advance;
        let e_type = p.record[csr];
        match e_type {
            SQLITE_NULL => {
                n_advance = 1;
                if vtype(col) != SQLITE_NULL {
                    b_changed = true;
                }
            }
            SQLITE_FLOAT | SQLITE_INTEGER => {
                n_advance = 9;
                b_changed = true;
                if e_type == vtype(col) {
                    let i_val = session_get_i64(&p.record[csr + 1..]);
                    if e_type == SQLITE_INTEGER {
                        if i_val == vint(col) {
                            b_changed = false;
                        }
                    } else if f64::from_bits(i_val as u64) == vreal(col) {
                        b_changed = false;
                    }
                }
            }
            _ => {
                let (n, l) = session_varint_get(&p.record[csr + 1..]);
                let n_hdr = 1 + l;
                n_advance = n_hdr + n as usize;
                b_changed = !(e_type == vtype(col)
                    && n as usize == vbytes(col).len()
                    && (n == 0 || p.record[csr + n_hdr..csr + n_hdr + n as usize] == *vbytes(col)));
            }
        }
        // If at least one field has been modified, this is not a no-op.
        if b_changed {
            b_noop = false;
        }
        // Add a field to the old.* record. This is omitted if this module is currently
        // generating a patchset.
        if !b_patchset {
            if b_changed || ab_pk[i] != 0 {
                append_blob(buf, &p.record[csr..csr + n_advance], &mut rc);
            } else {
                append_byte(buf, 0, &mut rc);
            }
        }
        // Add a field to the new.* record. Or the only record if currently generating a patchset.
        if b_changed || (b_patchset && ab_pk[i] != 0) {
            append_value(&mut buf2, Some(col), &mut rc);
        } else {
            append_byte(&mut buf2, 0, &mut rc);
        }
        csr += n_advance;
    }
    if b_noop {
        buf.truncate(n_rewind);
    } else {
        append_blob(buf, &buf2, &mut rc);
    }
    rc
}

/// `sessionAppendDelete()` (line 2799)
fn session_append_delete(buf: &mut SessionBuffer, b_patchset: bool, p: &SessionChange, n_col: usize, ab_pk: &[u8]) -> i32 {
    let mut rc = SQLITE_OK;
    append_byte(buf, SQLITE_DELETE, &mut rc);
    append_byte(buf, p.b_indirect as u8, &mut rc);
    if !b_patchset {
        append_blob(buf, &p.record, &mut rc);
    } else {
        let mut a = 0usize;
        for i in 0..n_col {
            let start = a;
            let e_type = p.record[a];
            a += 1;
            match e_type {
                0 | SQLITE_NULL => {}
                SQLITE_FLOAT | SQLITE_INTEGER => a += 8,
                _ => {
                    let (n, l) = session_varint_get(&p.record[a..]);
                    a += l + n as usize;
                }
            }
            if ab_pk[i] != 0 {
                append_blob(buf, &p.record[start..a], &mut rc);
            }
        }
    }
    rc
}

/// `sessionSelectStmt()` (line 2905): the SQL text. `err_msg_wanted` is `pzErrmsg!=0`.
#[allow(clippy::too_many_arguments)]
pub fn session_select_sql(
    b_ignore_noop: bool,
    z_db: &str,
    z_tab: &str,
    n_col: usize,
    az_col: &[String],
    ab_pk: &[u8],
    err_msg_wanted: bool,
) -> Result<String, i32> {
    let mut rc = SQLITE_OK;
    let mut cols = SessionBuffer::new();
    let mut nooptest = SessionBuffer::new();
    let mut pkfield = SessionBuffer::new();
    let mut pkvar = SessionBuffer::new();
    let mut exact = SessionBuffer::new();
    let mut z_sep = "";
    append_str(&mut nooptest, ", 1", &mut rc);
    if z_tab.eq_ignore_ascii_case("sqlite_stat1") {
        append_str(&mut nooptest, " AND (?6 OR ?3 IS stat)", &mut rc);
        append_str(&mut pkfield, "tbl, idx", &mut rc);
        append_str(&mut pkvar, "?1, (CASE WHEN ?2=X'' THEN NULL ELSE ?2 END)", &mut rc);
        append_str(&mut cols, "tbl, ?2, stat", &mut rc);
    } else {
        for i in 0..n_col {
            if !cols.is_empty() {
                append_str(&mut cols, ", ", &mut rc);
            }
            append_ident(&mut cols, &az_col[i], &mut rc);
            if ab_pk[i] != 0 {
                append_str(&mut pkfield, z_sep, &mut rc);
                append_str(&mut pkvar, z_sep, &mut rc);
                z_sep = ", ";
                append_ident(&mut pkfield, &az_col[i], &mut rc);
                append_printf(&mut pkvar, &mut rc, &format!("?{}", i + 1));
                append_printf(
                    &mut exact,
                    &mut rc,
                    &format!(
                        " AND typeof(\"{}\")=typeof(?{}) AND \"{}\"=?{} COLLATE BINARY",
                        w(&az_col[i]),
                        i + 1,
                        w(&az_col[i]),
                        i + 1
                    ),
                );
            } else {
                append_printf(
                    &mut nooptest,
                    &mut rc,
                    &format!(" AND (?{} OR ?{} IS \"{}\".\"{}\")", i + 1 + n_col, i + 1, w(z_tab), w(&az_col[i])),
                );
            }
        }
    }
    if rc != SQLITE_OK {
        return Err(rc);
    }
    let text = |b: &SessionBuffer| String::from_utf8_lossy(b).into_owned();
    // zSql = sqlite3_mprintf("SELECT %s%s FROM %Q.%Q WHERE (%s) IS (%s)%s", ...) (line 2999)
    let z_sql = format!(
        "SELECT {}{} FROM {}.{} WHERE ({}) IS ({}){}",
        text(&cols),
        if b_ignore_noop { text(&nooptest) } else { String::new() },
        big_q(z_db),
        big_q(z_tab),
        text(&pkfield),
        text(&pkvar),
        if !err_msg_wanted && !exact.is_empty() { text(&exact) } else { String::new() }
    );
    let (z_sql, _g) = mprintf(z_sql)?;
    Ok(z_sql)
}

/// `sessionSelectBind()` (line 3059): the values to bind for the PK fields of the change.
pub fn session_select_bind_values(n_col: usize, ab_pk: &[u8], change: &SessionChange) -> Vec<(usize, Value)> {
    let mut out = Vec::new();
    let mut a = 0usize;
    for i in 0..n_col {
        let e_type = change.record[a];
        a += 1;
        match e_type {
            0 | SQLITE_NULL => {}
            SQLITE_INTEGER => {
                if ab_pk[i] != 0 {
                    out.push((i + 1, Value::Integer(session_get_i64(&change.record[a..]))));
                }
                a += 8;
            }
            SQLITE_FLOAT => {
                if ab_pk[i] != 0 {
                    out.push((i + 1, Value::Real(f64::from_bits(session_get_i64(&change.record[a..]) as u64))));
                }
                a += 8;
            }
            SQLITE_TEXT => {
                let (n, l) = session_varint_get(&change.record[a..]);
                a += l;
                if ab_pk[i] != 0 {
                    let bytes = change.record[a..a + n as usize].to_vec();
                    out.push((
                        i + 1,
                        match String::from_utf8(bytes) {
                            Ok(s) => Value::Text(s),
                            Err(e) => Value::RawText(e.into_bytes()),
                        },
                    ));
                }
                a += n as usize;
            }
            _ => {
                let (n, l) = session_varint_get(&change.record[a..]);
                a += l;
                if ab_pk[i] != 0 {
                    out.push((i + 1, Value::Blob(change.record[a..a + n as usize].to_vec())));
                }
                a += n as usize;
            }
        }
    }
    out
}

impl SessionState {
    /// `sessionGenerateChangeset()` (line 3111). With `x_output` the changeset goes to the
    /// callback in chunks and the returned buffer is empty.
    pub fn generate_changeset(
        &mut self,
        conn: &Connection,
        b_patchset: bool,
        mut x_output: Option<XOutput<'_>>,
    ) -> (i32, Vec<u8>) {
        if self.rc != 0 {
            return (self.rc, Vec::new());
        }
        if let Err(e) = conn.execute("SAVEPOINT changeset") {
            return (rc_of(&e), Vec::new());
        }
        let mut buf = SessionBuffer::new();
        let mut rc = SQLITE_OK;
        let mut ti = 0;
        while rc == SQLITE_OK && ti < self.tables.len() {
            if self.tables[ti].n_entry != 0 {
                let n_rewind = buf.len();
                let n_old_col = self.tables[ti].n_col;
                // Check the table schema is still Ok.
                rc = self.reinit_table(ti, &mut ConnSql(conn));
                if rc == SQLITE_OK && self.tables[ti].n_col != n_old_col {
                    rc = self.update_changes(ti, &mut ConnSql(conn));
                }
                let tab = &self.tables[ti];
                // Write a table header
                append_table_hdr(&mut buf, b_patchset, tab.n_col, tab.ab_pk.as_ref().expect("PK"), &tab.name, &mut rc);
                // Build and compile a statement to execute:
                let mut p_sel = None;
                if rc == SQLITE_OK {
                    match session_select_sql(
                        false,
                        &self.z_db,
                        &tab.name,
                        tab.n_col,
                        &tab.az_col,
                        tab.ab_pk.as_ref().expect("PK"),
                        false,
                    ) {
                        Err(e) => rc = e,
                        Ok(z) => match conn.prepare(&z) {
                            Ok(s) => p_sel = Some(s),
                            Err(e) => rc = rc_of(&e),
                        },
                    }
                }
                let mut n_noop = buf.len() as i64;
                let n_change = tab.n_change();
                let ab_pk = tab.ab_pk.clone().unwrap_or_default();
                let n_col = tab.n_col;
                let mut i = 0;
                while i < n_change && rc == SQLITE_OK {
                    let tab = &self.tables[ti];
                    // from the head of the chain
                    for p in tab.ap_change[i].iter().rev() {
                        if rc != SQLITE_OK {
                            break;
                        }
                        let sel = p_sel.as_mut().expect("statement");
                        let mut bind_err = None;
                        for (idx, v) in session_select_bind_values(n_col, &ab_pk, p) {
                            if let Err(e) = sel.bind(idx, v) {
                                bind_err = Some(rc_of(&e));
                                break;
                            }
                        }
                        if let Some(r) = bind_err {
                            rc = r;
                            continue;
                        }
                        let step = sel.step();
                        let mut step_rc = SQLITE_OK;
                        match step {
                            Ok(StepResult::Row(row)) => {
                                if p.op == SQLITE_INSERT {
                                    append_byte(&mut buf, SQLITE_INSERT, &mut rc);
                                    append_byte(&mut buf, p.b_indirect as u8, &mut rc);
                                    for iv in 0..n_col {
                                        append_value(&mut buf, row.get(iv), &mut rc);
                                    }
                                } else {
                                    let r = session_append_update(&mut buf, b_patchset, row.values(), p, &ab_pk);
                                    if rc == SQLITE_OK {
                                        rc = r;
                                    }
                                }
                            }
                            other => {
                                if let Err(e) = other {
                                    step_rc = rc_of(&e);
                                }
                                if p.op != SQLITE_INSERT {
                                    let r = session_append_delete(&mut buf, b_patchset, p, n_col, &ab_pk);
                                    if rc == SQLITE_OK {
                                        rc = r;
                                    }
                                }
                            }
                        }
                        if rc == SQLITE_OK {
                            rc = match sel.reset() {
                                Ok(()) => step_rc,
                                Err(e) => rc_of(&e),
                            };
                        }
                        // If the buffer is now larger than sessions_strm_chunk_size, pass its
                        // contents to the xOutput() callback.
                        if let Some(out) = x_output.as_mut()
                            && rc == SQLITE_OK
                            && buf.len() as i64 > n_noop
                            && buf.len() > strm_chunk_size()
                        {
                            rc = out(&buf);
                            n_noop = -1;
                            buf.clear();
                        }
                    }
                    i += 1;
                }
                if let Some(s) = p_sel {
                    let _ = s.finalize();
                }
                if buf.len() as i64 == n_noop {
                    buf.truncate(n_rewind);
                }
            }
            ti += 1;
        }
        let mut ret = Vec::new();
        if rc == SQLITE_OK {
            match x_output.as_mut() {
                None => ret = buf.into_vec(),
                Some(out) => {
                    if !buf.is_empty() {
                        rc = out(&buf);
                    }
                }
            }
        }
        let _ = conn.execute("RELEASE changeset");
        (rc, ret)
    }

    /// `sqlite3session_diff()` (line 2250)
    /// `located` is the result of `sessionFindTable()` for the target table (`Session::diff`
    /// runs it first, outside the lock, with `bAutoAttach` raised).
    fn diff(&mut self, conn: &Connection, z_from: &str, z_tbl: &str, located: (i32, Option<usize>)) -> (i32, Option<String>) {
        let z_db = self.z_db.clone();
        let mut err_msg = None;
        let (mut rc, p_to) = located;
        let Some(ti) = p_to else { return (rc, None) };
        if self.init_table(ti, &mut ConnSql(conn)) {
            return (self.rc, None);
        }
        // Check the table schemas match
        if rc == SQLITE_OK {
            let mut b_has_pk = false;
            let mut b_mismatch = false;
            let mut n_col: i64 = 0;
            let mut ab_pk: Vec<u8> = Vec::new();
            let mut az_col: Vec<String> = Vec::new();
            // Check that database zFrom is attached.
            match conn.prepare(&format!("SELECT * FROM {}.sqlite_schema", big_q(z_from))) {
                Ok(s) => {
                    let _ = s.finalize();
                }
                Err(e) => {
                    if rc_of(&e) == SQLITE_ERROR {
                        n_col = -1;
                    } else {
                        rc = rc_of(&e);
                    }
                }
            }
            if rc == SQLITE_OK && n_col == 0 {
                match session_table_info(&mut ConnSql(conn), z_from, z_tbl, self.b_implicit_pk) {
                    Ok(info) => {
                        n_col = info.n_col as i64;
                        ab_pk = info.ab_pk;
                        az_col = info.az_col;
                    }
                    Err(r) => rc = r,
                }
            }
            if rc == SQLITE_OK {
                let to = &self.tables[ti];
                if to.n_col as i64 != n_col {
                    if n_col <= 0 {
                        rc = SQLITE_SCHEMA;
                        err_msg = Some(format!("no such table: {}.{}", z_from, z_tbl));
                    } else {
                        b_mismatch = true;
                    }
                } else {
                    let to_pk = to.ab_pk.as_ref().expect("PK");
                    for i in 0..n_col as usize {
                        if to_pk[i] != ab_pk[i] {
                            b_mismatch = true;
                        }
                        if !az_col[i].eq_ignore_ascii_case(&to.az_col[i]) {
                            b_mismatch = true;
                        }
                        if ab_pk[i] != 0 {
                            b_has_pk = true;
                        }
                    }
                }
            }
            if b_mismatch {
                err_msg = Some("table schemas do not match".to_owned());
                rc = SQLITE_SCHEMA;
            }
            if !b_has_pk {
                // Ignore tables with no primary keys
                return (rc, err_msg);
            }
        }
        let mut z_expr = String::new();
        if rc == SQLITE_OK {
            // sessionExprComparePK() (sqlite3session.c:2092, trunk 81b8a88):
            // Rows match only if their PRIMARY KEY values are identical (same type and
            // same bytes), while retaining plain "=" so the PK index may be used.
            let to = &self.tables[ti];
            let ab_pk = to.ab_pk.as_ref().expect("PK");
            let mut sep = "";
            for i in 0..to.n_col {
                if ab_pk[i] != 0 {
                    let db1 = w(&z_db);
                    let db2 = w(z_from);
                    let tab = w(&to.name);
                    let col = w(&to.az_col[i]);
                    z_expr.push_str(&format!(
                        "{sep}\"{db1}\".\"{tab}\".\"{col}\"=\"{db2}\".\"{tab}\".\"{col}\" \
                         AND typeof(\"{db1}\".\"{tab}\".\"{col}\")=typeof(\"{db2}\".\"{tab}\".\"{col}\") \
                         AND \"{db1}\".\"{tab}\".\"{col}\"=\"{db2}\".\"{tab}\".\"{col}\" COLLATE BINARY"
                    ));
                    sep = " AND ";
                }
            }
        }
        // Find new rows
        if rc == SQLITE_OK {
            rc = self.diff_find_new(SQLITE_INSERT, conn, ti, &z_db, z_from, &z_expr);
        }
        // Find old rows
        if rc == SQLITE_OK {
            rc = self.diff_find_new(SQLITE_DELETE, conn, ti, z_from, &z_db, &z_expr);
        }
        // Find modified rows
        if rc == SQLITE_OK {
            rc = self.diff_find_modified(conn, ti, z_from, &z_expr);
        }
        (rc, err_msg)
    }

    /// `sessionDiffFindNew()` (line 2172)
    fn diff_find_new(&mut self, op: u8, conn: &Connection, ti: usize, z_db1: &str, z_db2: &str, z_expr: &str) -> i32 {
        let tab = &self.tables[ti];
        let b_rowid = tab.b_rowid;
        let z_sel = if b_rowid { format!("{}, *", SESSIONS_ROWID) } else { "*".to_owned() };
        let z_stmt = format!(
            "SELECT {} FROM \"{}\".\"{}\" WHERE NOT EXISTS (  SELECT 1 FROM \"{}\".\"{}\" WHERE {})",
            z_sel,
            w(z_db1),
            w(&tab.name),
            w(z_db2),
            w(&tab.name),
            z_expr
        );
        self.diff_run(op, conn, ti, &z_stmt, 0)
    }

    /// `sessionDiffFindModified()` (line 2206)
    fn diff_find_modified(&mut self, conn: &Connection, ti: usize, z_from: &str, z_expr: &str) -> i32 {
        let tab = &self.tables[ti];
        let ab_pk = tab.ab_pk.as_ref().expect("PK");
        // sessionExprCompareOther() (sqlite3session.c:2125, trunk 81b8a88):
        // A column differs unless the values are identical, ignoring column collation.
        let mut z_expr2 = String::new();
        let mut sep = "";
        let mut b_have = false;
        for i in 0..tab.n_col {
            if ab_pk[i] == 0 {
                b_have = true;
                let db1 = w(&self.z_db);
                let db2 = w(z_from);
                let tname = w(&tab.name);
                let col = w(&tab.az_col[i]);
                z_expr2.push_str(&format!(
                    "{sep}\"{db1}\".\"{tname}\".\"{col}\" IS NOT \"{db2}\".\"{tname}\".\"{col}\" COLLATE BINARY \
                     OR typeof(\"{db1}\".\"{tname}\".\"{col}\")<>typeof(\"{db2}\".\"{tname}\".\"{col}\")"
                ));
                sep = " OR ";
            }
        }
        if !b_have {
            z_expr2 = "0".to_owned();
        }
        // sessionAllCols() (line 2192)
        let all_cols = |db: &str| -> String {
            (0..tab.n_col)
                .map(|ii| format!("\"{}\".\"{}\".\"{}\"", w(db), w(&tab.name), w(&tab.az_col[ii])))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let z1 = all_cols(&self.z_db);
        let z2 = all_cols(z_from);
        let z_stmt = format!(
            "SELECT {},{} FROM \"{}\".\"{}\", \"{}\".\"{}\" WHERE {} AND ({})",
            z1,
            z2,
            w(&self.z_db),
            w(&tab.name),
            w(z_from),
            w(&tab.name),
            z_expr,
            z_expr2
        );
        let n_old_off = tab.n_col as i32;
        self.diff_run(SQLITE_UPDATE, conn, ti, &z_stmt, n_old_off)
    }

    fn diff_run(&mut self, op: u8, conn: &Connection, ti: usize, z_stmt: &str, n_old_off: i32) -> i32 {
        let mut stmt = match conn.prepare(z_stmt) {
            Ok(s) => s,
            Err(e) => return rc_of(&e),
        };
        let b_rowid = self.tables[ti].b_rowid;
        let mut rc = SQLITE_OK;
        loop {
            match stmt.step() {
                Ok(StepResult::Row(row)) => {
                    let values = row.into_values();
                    let i_rowid = if b_rowid { values.first().map(vint).unwrap_or(0) } else { 0 };
                    let mut src = DiffSource { row: values, b_rowid: b_rowid as i32, n_old_off };
                    self.preupdate_one_change(op, i_rowid, ti, &mut src, &mut ConnSql(conn));
                }
                Ok(StepResult::Done) => break,
                Err(e) => {
                    rc = rc_of(&e);
                    break;
                }
            }
        }
        let _ = stmt.finalize();
        rc
    }
}

// ---------------------------------------------------------------------------------------------
// The list of sessions of a connection and the pre-update hook (lines 1970-2060, 2330-2450)
// ---------------------------------------------------------------------------------------------

/// The sessions attached to one connection, newest first: `sqlite3_session.pNext`, reached
/// through the context of `sqlite3_preupdate_hook()`.
pub type SessionChain = Mutex<Vec<Arc<Mutex<SessionState>>>>;

fn chains() -> &'static Mutex<HashMap<u64, Arc<SessionChain>>> {
    static CHAINS: OnceLock<Mutex<HashMap<u64, Arc<SessionChain>>>> = OnceLock::new();
    CHAINS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `xPreUpdate()` (line 1967): the pre-update hook the sessions of a connection share.
fn x_pre_update(
    chain: &SessionChain,
    sql: &mut dyn ScopedScalarSql,
    pu: &PreUpdate,
    op: i32,
    z_db: &str,
    z_name: &str,
    i_key1: i64,
    i_key2: i64,
) {
    let sessions: Vec<Arc<Mutex<SessionState>>> = lock(chain).clone();
    for session in sessions {
        let s = lock(&session);
        // If this session is attached to a different database ("main", "temp" etc.), or if
        // it is not currently enabled, there is nothing to do.
        if !s.b_enable {
            continue;
        }
        if s.rc != 0 {
            continue;
        }
        if !z_db.eq_ignore_ascii_case(&s.z_db) {
            continue;
        }
        drop(s);
        let (rc, p_tab) = find_table(&session, z_name);
        let mut s = lock(&session);
        s.rc = rc;
        if let Some(ti) = p_tab {
            let mut src = PreUpdateSource(pu);
            s.preupdate_one_change(op as u8, i_key1, ti, &mut src, &mut ScopedSql(&mut *sql));
            if op == SQLITE_UPDATE as i32 {
                let mut src = PreUpdateSource(pu);
                s.preupdate_one_change(SQLITE_INSERT, i_key2, ti, &mut src, &mut ScopedSql(&mut *sql));
            }
        }
    }
}

fn install_hook(conn: &Connection, chain: &Arc<SessionChain>) {
    let chain = Arc::clone(chain);
    let _ = conn.preupdate_hook_scoped(Some(Arc::new(move |sql, pu, op, z_db, z_name, k1, k2| {
        x_pre_update(&chain, sql, pu, op, z_db, z_name, k1, k2)
    })));
}

/// `sqlite3_session*`: a session object. Operations that run SQL take the connection (C keeps
/// `sqlite3 *db` in the object).
pub struct Session {
    state: Arc<Mutex<SessionState>>,
}

impl Session {
    /// `sqlite3session_create()` (line 2330): adds the session to the list of the connection
    /// and installs the shared pre-update hook (`sqlite3_preupdate_hook()` returns the
    /// previous list, which becomes `pNext`).
    pub fn create(conn: &Connection, z_db: &str) -> Result<Session, i32> {
        let mut st = SessionState::new(z_db);
        // pNew = sqlite3_malloc64(sizeof(sqlite3_session) + nDb + 1) (line 2392)
        st.guards.push((0, malloc64(std::mem::size_of::<SessionState>() + z_db.len() + 1)?));
        let state = Arc::new(Mutex::new(st));
        let chain = {
            let mut map = lock(chains());
            Arc::clone(map.entry(conn.conn_id()).or_insert_with(|| Arc::new(Mutex::new(Vec::new()))))
        };
        lock(&chain).insert(0, Arc::clone(&state));
        install_hook(conn, &chain);
        Ok(Session { state })
    }

    fn key(&self) -> usize {
        Arc::as_ptr(&self.state) as usize
    }

    /// The state of the session, or `None` while this thread is inside the `xOutput` callback
    /// of the session's own `sqlite3session_changeset_strm()`, which keeps the state locked.
    /// C has no lock of its own, so a callback may call the session: `enable()`, `attach()` and
    /// the like are defined there only because `sessionGenerateChangeset()` (line 3111) reads
    /// the state again after the callback; a call that would change the tables being written
    /// is undefined in C. Here such a call is `SQLITE_MISUSE` (the calls that return no
    /// result code return 0 / false), not a deadlock. No test of C relies on it: the stream
    /// callbacks of test_session.c (`testStreamOutput`, line 119) run no script.
    fn s(&self) -> Option<MutexGuard<'_, SessionState>> {
        let key = self.key();
        if IN_OUTPUT.with(|v| v.borrow().contains(&key)) { None } else { Some(lock(&self.state)) }
    }

    fn output_scope<R>(&self, f: impl FnOnce(&mut SessionState) -> R) -> R {
        let key = self.key();
        let mut st = lock(&self.state);
        IN_OUTPUT.with(|v| v.borrow_mut().push(key));
        struct Pop;
        impl Drop for Pop {
            fn drop(&mut self) {
                IN_OUTPUT.with(|v| {
                    v.borrow_mut().pop();
                });
            }
        }
        let _pop = Pop;
        f(&mut st)
    }

    /// `sqlite3session_delete()` (line 2397): unlinks the session from the list of the
    /// connection ("sqlite3_preupdate_hook(db, 0, 0)" and, if sessions remain, the hook again).
    pub fn delete(self, conn: &Connection) {
        let chain = lock(chains()).get(&conn.conn_id()).cloned();
        if let Some(chain) = chain {
            let _ = conn.preupdate_hook(None);
            let remaining = {
                let mut c = lock(&chain);
                c.retain(|s| !Arc::ptr_eq(s, &self.state));
                !c.is_empty()
            };
            if remaining {
                install_hook(conn, &chain);
            } else {
                lock(chains()).remove(&conn.conn_id());
            }
        }
    }

    /// `sqlite3session_table_filter()` (line 2431)
    pub fn table_filter(&self, filter: Option<TableFilter>) {
        let Some(mut s) = self.s() else { return };
        s.b_auto_attach = 1;
        s.x_table_filter = filter;
    }

    /// `sqlite3session_attach()`
    pub fn attach(&self, z_name: Option<&str>) -> i32 {
        self.s().map_or(SQLITE_MISUSE, |mut s| s.attach(z_name))
    }

    /// `sqlite3session_enable()` (line 3330)
    pub fn enable(&self, b_enable: i32) -> i32 {
        let Some(mut s) = self.s() else { return 0 };
        if b_enable >= 0 {
            s.b_enable = b_enable != 0;
        }
        s.b_enable as i32
    }

    /// `sqlite3session_indirect()` (line 3345)
    pub fn indirect(&self, b_indirect: i32) -> i32 {
        let Some(mut s) = self.s() else { return 0 };
        if b_indirect >= 0 {
            s.b_indirect = b_indirect != 0;
        }
        s.b_indirect as i32
    }

    /// `sqlite3session_isempty()` (line 3359)
    pub fn isempty(&self) -> bool {
        self.s().is_some_and(|s| !s.tables.iter().any(|t| t.n_entry > 0))
    }

    /// `sqlite3session_memory_used()` (line 3376)
    pub fn memory_used(&self) -> i64 {
        self.s().map_or(0, |s| s.n_malloc)
    }

    /// `sqlite3session_changeset_size()` (line 3434)
    pub fn changeset_size(&self) -> i64 {
        self.s().map_or(0, |s| s.n_max_changeset_size)
    }

    /// `sqlite3session_object_config()` (line 3384): the result code; `arg` is `*pArg`.
    pub fn object_config(&self, op: i32, arg: &mut i32) -> i32 {
        let Some(mut s) = self.s() else { return SQLITE_MISUSE };
        let mut rc = SQLITE_OK;
        match op {
            SQLITE_SESSION_OBJCONFIG_SIZE => {
                if *arg >= 0 {
                    if !s.tables.is_empty() {
                        rc = SQLITE_MISUSE;
                    } else {
                        s.b_enable_size = *arg != 0;
                    }
                }
                *arg = s.b_enable_size as i32;
            }
            SQLITE_SESSION_OBJCONFIG_ROWID => {
                if *arg >= 0 {
                    if !s.tables.is_empty() {
                        rc = SQLITE_MISUSE;
                    } else {
                        s.b_implicit_pk = *arg != 0;
                    }
                }
                *arg = s.b_implicit_pk as i32;
            }
            _ => rc = SQLITE_MISUSE,
        }
        rc
    }

    /// `sqlite3session_changeset()` (line 3241)
    pub fn changeset(&self, conn: &Connection) -> Result<Vec<u8>, i32> {
        match self.s().map_or((SQLITE_MISUSE, Vec::new()), |mut s| s.generate_changeset(conn, false, None)) {
            (SQLITE_OK, buf) => Ok(buf),
            (rc, _) => Err(rc),
        }
    }

    /// `sqlite3session_patchset()` (line 3283)
    pub fn patchset(&self, conn: &Connection) -> Result<Vec<u8>, i32> {
        match self.s().map_or((SQLITE_MISUSE, Vec::new()), |mut s| s.generate_changeset(conn, true, None)) {
            (SQLITE_OK, buf) => Ok(buf),
            (rc, _) => Err(rc),
        }
    }

    /// `sqlite3session_changeset_strm()` (line 3255)
    pub fn changeset_strm(&self, conn: &Connection, x_output: XOutput<'_>) -> i32 {
        self.output_scope(|s| s.generate_changeset(conn, false, Some(x_output)).0)
    }

    /// `sqlite3session_patchset_strm()` (line 3269)
    pub fn patchset_strm(&self, conn: &Connection, x_output: XOutput<'_>) -> i32 {
        self.output_scope(|s| s.generate_changeset(conn, true, Some(x_output)).0)
    }

    /// `sqlite3session_diff()`: the result code and the error message
    pub fn diff(&self, conn: &Connection, z_from: &str, z_tbl: &str) -> (i32, Option<String>) {
        // Locate and if necessary initialize the target table object
        {
            let Some(mut s) = self.s() else { return (SQLITE_MISUSE, None) };
            if s.rc != SQLITE_OK {
                return (s.rc, None);
            }
            s.b_auto_attach += 1;
        }
        let located = find_table(&self.state, z_tbl);
        let Some(mut s) = self.s() else { return (SQLITE_MISUSE, None) };
        s.b_auto_attach -= 1;
        s.diff(conn, z_from, z_tbl, located)
    }
}
