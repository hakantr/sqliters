//! The recovery extension (ext/recover/sqlite3recover.c, `sqlite3recover.h`): recovers as much
//! data as possible from a corrupt database, either into a new database or as a stream of SQL
//! statements.
//!
//! The functions follow the C source one for one (`recoverXxx()` is `Recover::recover_xxx()` or
//! a free function of the same name); a comment names the C function a Rust function ports.
//! `sqlite3_recover` is [`Recover`]; its SQL callback (`xSql`) is not stored but passed to
//! [`Recover::step`] / [`Recover::run`], because a closure that borrows the caller's state cannot
//! outlive the call.
//!
//! The one thing C does that Rust cannot do to a connection is to swap the `pMethods` of the
//! file handle of the input database for a wrapper that makes a damaged page 1 look sane
//! (`recoverInstallWrapper`); [`RecoverFile`] is that wrapper, a [`VfsFile`] that forwards
//! everything to the file it wraps ([`Connection::file_control_wrap_file`]).

use std::sync::{Arc, Mutex, MutexGuard};

use sqliters_types::{ErrorCode, FunctionFlags, Result, RuntimeValue, SqliteError, Value};
use sqliters_vfs::{
    FetchPage, FetchRange, LockLevel, ShmOpenOptions, SyncFlags, VfsFile, WalShm,
};

use crate::{Connection, Statement, StepResult};

const SQLITE_OK: i32 = 0;
const SQLITE_ERROR: i32 = 1;
const SQLITE_NOMEM: i32 = 7;
const SQLITE_MISUSE: i32 = 21;
const SQLITE_NOTFOUND: i32 = 12;
const SQLITE_NOTADB: i32 = 26;
const SQLITE_CONSTRAINT: i32 = 19;
const SQLITE_DONE: i32 = 101;

/// `SQLITE_UTF8`, `SQLITE_UTF16LE`, `SQLITE_UTF16BE`
const SQLITE_UTF8: u32 = 1;
const SQLITE_UTF16LE: u32 = 2;
const SQLITE_UTF16BE: u32 = 3;

/// `SQLITE_RECOVER_*` (`sqlite3recover.h`): the `op` of `sqlite3_recover_config()`.
pub const SQLITE_RECOVER_LOST_AND_FOUND: i32 = 1;
pub const SQLITE_RECOVER_FREELIST_CORRUPT: i32 = 2;
pub const SQLITE_RECOVER_ROWIDS: i32 = 3;
pub const SQLITE_RECOVER_SLOWINDEXES: i32 = 4;

/// The argument of `sqlite3_recover_config()` (`void *pArg`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecoverConfig {
    /// Op 789: the name of the auxiliary database ATTACH-ed to the output database (debug only).
    StateDb(String),
    /// `SQLITE_RECOVER_LOST_AND_FOUND`: the name of the lost-and-found table (`None`: none).
    LostAndFound(Option<String>),
    /// `SQLITE_RECOVER_FREELIST_CORRUPT`
    FreelistCorrupt(bool),
    /// `SQLITE_RECOVER_ROWIDS`
    Rowids(bool),
    /// `SQLITE_RECOVER_SLOWINDEXES`
    SlowIndexes(bool),
    /// An operation `sqlite3_recover_config()` does not know (the test code uses 12345).
    Unknown(i32),
}

const RECOVER_EHIDDEN_VIRTUAL: i32 = 2;
const RECOVER_EHIDDEN_STORED: i32 = 3;

/// `RecoverColumn`
#[derive(Debug, Clone, Default)]
struct RecoverColumn {
    /// The index of the associated field within database records. Or -1 if there is no
    /// associated field (e.g. for virtual generated columns).
    i_field: i32,
    /// The bind index of the INSERT statement to bind this columns values to. Or 0 if there is
    /// no such index (iff (iField<0)).
    i_bind: i32,
    /// True if this is the INTEGER PRIMARY KEY column.
    b_ipk: bool,
    /// Name of column.
    z_col: String,
    e_hidden: i32,
}

/// `RecoverTable`
#[derive(Debug, Clone, Default)]
struct RecoverTable {
    /// Root page in original database
    i_root: u32,
    /// Name of table
    z_tab: String,
    /// Number of columns in table
    n_col: i32,
    /// Number of fields in each record
    n_field: i32,
    a_col: Vec<RecoverColumn>,
    /// True for intkey, false for without rowid
    b_intkey: bool,
    /// If >0, bind rowid to INSERT here
    i_rowid_bind: i32,
    /// Name to use for rowid in INSERT
    z_rowid: Option<&'static str>,
}

/// `RecoverBitmap`: tracks pages in the input database.
#[derive(Debug, Clone)]
struct RecoverBitmap {
    /// Largest page number that may be stored in the bitmap
    n_pg: i64,
    a_elem: Vec<u32>,
}

impl RecoverBitmap {
    /// `recoverBitmapAlloc()`
    fn alloc(n_pg: i64) -> Self {
        let n_elem = ((n_pg + 1 + 31) / 32) as usize;
        Self { n_pg, a_elem: vec![0; n_elem] }
    }

    /// `recoverBitmapSet()`
    fn set(&mut self, i_pg: i64) {
        if i_pg <= self.n_pg && i_pg > 0 {
            let i_elem = (i_pg / 32) as usize;
            let i_bit = i_pg % 32;
            self.a_elem[i_elem] |= 1u32 << i_bit;
        }
    }

    /// `recoverBitmapQuery()`
    fn query(&self, i_pg: i64) -> i32 {
        let mut ret = 1;
        if i_pg <= self.n_pg && i_pg > 0 {
            let i_elem = (i_pg / 32) as usize;
            let i_bit = i_pg % 32;
            ret = i32::from(self.a_elem[i_elem] & (1u32 << i_bit) != 0);
        }
        ret
    }
}

/// `RecoverStateW1`: state used while recovering data for tables identified in the recovered
/// schema (state RECOVER_STATE_WRITING).
#[derive(Default)]
struct RecoverStateW1 {
    p_tbls: Option<Statement>,
    p_sel: Option<Statement>,
    p_insert: Option<Statement>,
    n_insert: i32,
    /// Table currently being written (an index of `tbl_list`)
    p_tab: Option<usize>,
    /// Max field count in any schema table
    n_max: i32,
    /// Array of nMax values
    ap_val: Vec<Option<Value>>,
    /// Number of valid entries in apVal[]
    n_val: i32,
    b_have_rowid: bool,
    i_rowid: i64,
    i_prev_page: i64,
    i_prev_cell: i32,
}

/// `RecoverStateLAF`: state used while recovering data destined for the lost and found table
/// (states RECOVER_STATE_LOSTANDFOUND[123]).
#[derive(Default)]
struct RecoverStateLaf {
    /// Size of db in pages
    n_pg: i64,
    p_all_and_parent: Option<Statement>,
    p_map_insert: Option<Statement>,
    p_max_field: Option<Statement>,
    p_used_pages: Option<Statement>,
    p_find_root: Option<Statement>,
    /// INSERT INTO lost_and_found ...
    p_insert: Option<Statement>,
    p_all_page: Option<Statement>,
    p_page_data: Option<Statement>,
    ap_val: Vec<Option<Value>>,
    n_max_field: i32,
}

const RECOVER_STATE_INIT: i32 = 0;
const RECOVER_STATE_WRITING: i32 = 1;
const RECOVER_STATE_LOSTANDFOUND1: i32 = 2;
const RECOVER_STATE_LOSTANDFOUND2: i32 = 3;
const RECOVER_STATE_LOSTANDFOUND3: i32 = 4;
const RECOVER_STATE_SCHEMA2: i32 = 5;
const RECOVER_STATE_DONE: i32 = 6;

/// `RECOVER_ROWID_DEFAULT`
const RECOVER_ROWID_DEFAULT: bool = true;

/// `errCode` and `zErrMsg` of `sqlite3_recover`: shared with the user functions the output
/// database calls, which can set them.
#[derive(Debug, Default)]
struct ErrState {
    err_code: i32,
    z_err_msg: Option<String>,
}

/// The fields of `sqlite3_recover` the wrapper of the input database file reads and writes
/// (`recoverVfsRead`) and `getpage()` reads.
#[derive(Debug, Default)]
struct Page1State {
    pgsz: i32,
    detected_pgsz: i32,
    n_reserve: i32,
    /// `pPage1Disk`: page 1 as it is on disk (`None`: not read yet)
    p_page1_disk: Option<Vec<u8>>,
    /// `pPage1Cache`: page 1 as the wrapper made it
    p_page1_cache: Option<Vec<u8>>,
}

type Shared<T> = Arc<Mutex<T>>;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// `sqlite3_recover`: the main recover handle.
pub struct Recover {
    // Copies of sqlite3_recover_init[_sql]() parameters
    /// Input database
    db_in: Connection,
    /// Name of input db ("main" etc.)
    z_db: String,
    /// URI for output database
    z_uri: String,
    /// `xSql!=0`: the handle was created by sqlite3_recover_init_sql()
    b_sql: bool,

    // Values configured by sqlite3_recover_config()
    /// State database to use (or NULL)
    z_state_db: Option<String>,
    /// Name of lost-and-found table (or NULL)
    z_lost_and_found: Option<String>,
    /// SQLITE_RECOVER_FREELIST_CORRUPT setting
    b_freelist_corrupt: bool,
    /// SQLITE_RECOVER_ROWIDS setting
    b_recover_rowid: bool,
    /// SQLITE_RECOVER_SLOWINDEXES setting
    b_slow_indexes: bool,

    page1: Shared<Page1State>,

    /// Error code and error message
    err: Shared<ErrState>,

    e_state: i32,
    b_close_transaction: bool,
    /// True while the xSql callback is running
    b_in_sql: bool,

    /// Variables used with eState==RECOVER_STATE_WRITING
    w1: RecoverStateW1,

    /// Variables used with states RECOVER_STATE_LOSTANDFOUND[123]
    laf: RecoverStateLaf,
    /// `laf.pUsed`: the bitmap `page_is_used()` reads
    laf_used: Shared<Option<RecoverBitmap>>,

    // Fields used within sqlite3_recover_run()
    /// Output database
    db_out: Option<Connection>,
    /// SELECT against input db sqlite_dbpage (`pGetPage`), used by `getpage()`
    p_get_page: Shared<Option<Statement>>,
    /// Tables recovered from schema (`pTblList`: the newest is searched first)
    tbl_list: Vec<RecoverTable>,
}

/// `sqlite3_mprintf("%Q", z)`: a quoted SQL string literal (`NULL` for no string).
fn qlit(z: Option<&str>) -> String {
    match z {
        None => "NULL".to_owned(),
        Some(z) => format!("'{}'", z.replace('\'', "''")),
    }
}

/// `sqlite3_column_int64()` of column `i` of a row
fn col_i64(row: &[Value], i: usize) -> i64 {
    row.get(i).map_or(0, Value::to_integer_lossy)
}

/// `sqlite3_column_int()`
fn col_int(row: &[Value], i: usize) -> i32 {
    col_i64(row, i) as i32
}

/// `sqlite3_column_text()` (NULL: `None`)
fn col_text(row: &[Value], i: usize) -> Option<String> {
    match row.get(i) {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.to_text_lossy()),
    }
}

/// `sqlite3_value_blob()` / `sqlite3_value_bytes()`
fn value_blob(v: &Value) -> Vec<u8> {
    match v {
        Value::Null => Vec::new(),
        Value::Blob(b) => b.clone(),
        other => other.to_text_lossy().into_bytes(),
    }
}

/// `sqlite3_errcode()` of the error that failed a call
fn err_code_of(e: &SqliteError) -> i32 {
    e.code as i32
}

/// `sqlite3_errmsg()` of the error that failed a call
fn err_msg_of(e: &SqliteError) -> String {
    if e.message.is_empty() { e.code.as_str().to_owned() } else { e.message.clone() }
}

/// `recoverStrlen()` is `str::len`.

/// `recoverReadI32()`: implementation of SQL scalar function "read_i32". The first argument to
/// this function must be a blob. The second a non-negative integer. This function reads and
/// returns a 32-bit big-endian integer from byte offset (4*<arg2>) of the blob.
///
/// `SELECT read_i32(<blob>, <idx>)`
fn recover_read_i32(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    debug_assert!(args.len() == 2);
    let blob = value_blob(&args[0].value);
    let n_blob = blob.len() as i64;
    let i_int = (args[1].value.to_integer_lossy() as i32) & 0xFFFF;

    if (i64::from(i_int) + 1) * 4 <= n_blob {
        let a = &blob[i_int as usize * 4..];
        let i_val: i64 = (i64::from(a[0]) << 24) + (i64::from(a[1]) << 16) + (i64::from(a[2]) << 8) + i64::from(a[3]);
        return Ok(RuntimeValue::plain(Value::Integer(i_val)));
    }
    Ok(RuntimeValue::plain(Value::Null))
}

/// `recoverUnusedString()`: find a string that is not found anywhere in z[]. Return that
/// string. Try to use zA and zB first. If both of those are already found in z[] then make up
/// some string.
fn recover_unused_string(z: &str, z_a: &str, z_b: &str) -> String {
    if !z.contains(z_a) {
        return z_a.to_owned();
    }
    if !z.contains(z_b) {
        return z_b.to_owned();
    }
    let mut i: u32 = 0;
    loop {
        let buf = format!("({z_a}{i})");
        i = i.wrapping_add(1);
        // (sqlite3_snprintf(20, ...) keeps at most 19 bytes)
        let buf: String = buf.chars().take(19).collect();
        if !z.contains(buf.as_str()) {
            return buf;
        }
    }
}

/// `recoverEscapeCrlf()`: implementation of scalar SQL function "escape_crlf". The argument
/// passed to this function is the output of built-in function quote(). If the first character
/// of the input is "'", indicating that the value passed to quote() was a text value, then
/// this function searches the input for "\n" and "\r" characters and adds a wrapper similar to
/// the following:
///
/// `replace(replace(<input>, '\n', char(10), '\r', char(13));`
///
/// Or, if the first character of the input is not "'", then a copy of the input is returned.
fn recover_escape_crlf(args: &[RuntimeValue]) -> Result<RuntimeValue> {
    let whole = match &args[0].value {
        Value::Null => None,
        v => Some(v.to_text_lossy()),
    };
    // (the text stops at its first NUL, as the C string does)
    let z_text: Option<&str> = whole.as_deref().map(|s| s.split('\0').next().unwrap_or(""));
    if let Some(z_text) = z_text
        && z_text.as_bytes().first() == Some(&b'\'')
    {
        let bytes = z_text.as_bytes();
        let mut z_nl: Option<String> = None;
        let mut z_cr: Option<String> = None;

        for &c in bytes {
            if z_nl.is_none() && c == b'\n' {
                z_nl = Some(recover_unused_string(z_text, "\\n", "\\012"));
            }
            if z_cr.is_none() && c == b'\r' {
                z_cr = Some(recover_unused_string(z_text, "\\r", "\\015"));
            }
        }

        if z_nl.is_some() || z_cr.is_some() {
            let mut out: Vec<u8> = Vec::new();
            if z_nl.is_some() && z_cr.is_some() {
                out.extend_from_slice(b"replace(replace(");
            } else {
                out.extend_from_slice(b"replace(");
            }
            for &c in bytes {
                if c == b'\n' {
                    out.extend_from_slice(z_nl.as_deref().unwrap_or("").as_bytes());
                } else if c == b'\r' {
                    out.extend_from_slice(z_cr.as_deref().unwrap_or("").as_bytes());
                } else {
                    out.push(c);
                }
            }

            if let Some(z_nl) = &z_nl {
                out.extend_from_slice(b",'");
                out.extend_from_slice(z_nl.as_bytes());
                out.extend_from_slice(b"', char(10))");
            }
            if let Some(z_cr) = &z_cr {
                out.extend_from_slice(b",'");
                out.extend_from_slice(z_cr.as_bytes());
                out.extend_from_slice(b"', char(13))");
            }

            return Ok(RuntimeValue::plain(Value::Text(String::from_utf8_lossy(&out).into_owned())));
        }
    }

    Ok(args[0].clone())
}

/// `recoverGetU16()`: decode and return an unsigned 16-bit big-endian integer value from
/// buffer a[].
fn recover_get_u16(a: &[u8]) -> u32 {
    (u32::from(a[0]) << 8) + u32::from(a[1])
}

/// `recoverGetU32()`: decode and return an unsigned 32-bit big-endian integer value from
/// buffer a[].
fn recover_get_u32(a: &[u8]) -> u32 {
    (u32::from(a[0]) << 24) + (u32::from(a[1]) << 16) + (u32::from(a[2]) << 8) + u32::from(a[3])
}

/// `recoverGetVarint()`: decode an SQLite varint from buffer a[]. Write the decoded value to
/// (*pVal) and return the number of bytes consumed.
fn recover_get_varint(a: &[u8], p_val: &mut i64) -> i32 {
    let mut u: u64 = 0;
    for i in 0..8 {
        u = (u << 7).wrapping_add(u64::from(a[i] & 0x7f));
        if a[i] & 0x80 == 0 {
            *p_val = u as i64;
            return i as i32 + 1;
        }
    }
    u = (u << 8).wrapping_add(u64::from(a[8]));
    *p_val = u as i64;
    9
}

/// `recoverPutU16()`: write value v to buffer a[] as a 16-bit big-endian unsigned integer.
fn recover_put_u16(a: &mut [u8], v: u32) {
    a[0] = ((v >> 8) & 0x00FF) as u8;
    a[1] = (v & 0x00FF) as u8;
}

/// `recoverPutU32()`: write value v to buffer a[] as a 32-bit big-endian unsigned integer.
fn recover_put_u32(a: &mut [u8], v: u32) {
    a[0] = ((v >> 24) & 0x00FF) as u8;
    a[1] = ((v >> 16) & 0x00FF) as u8;
    a[2] = ((v >> 8) & 0x00FF) as u8;
    a[3] = (v & 0x00FF) as u8;
}

/// The size of the two buffers `recoverVfsDetectPagesize()` uses (`nMax`).
const DETECT_NMAX: usize = 65536;

/// `recoverIsValidPage()`: the second argument points to a buffer n bytes in size. If this
/// buffer or a prefix thereof appears to contain a well-formed SQLite b-tree page, return the
/// page-size in bytes. Otherwise, if the buffer does not appear to contain a well-formed
/// b-tree page, return 0.
///
/// `buf` holds the two adjacent 64K buffers C allocates (`aPg` and `aTmp = &aPg[nMax]`); the
/// candidate page starts at `a_off` in the first, the scratch area (`aTmp`) is the second.
fn recover_is_valid_page(buf: &mut [u8], a_off: usize, n: i32) -> bool {
    let a = |buf: &[u8], i: i64| -> u8 { buf[a_off + i as usize] };
    let aused = DETECT_NMAX;
    let n_frag: i32;
    let mut n_actual: i32;
    let mut i_free: i32;
    let n_cell: i32;
    let i_cell_off: i32;
    let mut i_content: i32;

    let e_type = i32::from(buf[a_off]);
    if e_type != 0x02 && e_type != 0x05 && e_type != 0x0A && e_type != 0x0D {
        return false;
    }

    i_free = recover_get_u16(&buf[a_off + 1..]) as i32;
    n_cell = recover_get_u16(&buf[a_off + 3..]) as i32;
    i_content = recover_get_u16(&buf[a_off + 5..]) as i32;
    if i_content == 0 {
        i_content = 65536;
    }
    n_frag = i32::from(a(buf, 7));

    if i_content > n {
        return false;
    }

    buf[aused..aused + n as usize].fill(0);
    buf[aused..aused + i_content as usize].fill(0xFF);

    // Follow the free-list. This is the same format for all b-tree pages.
    if i_free != 0 && i_free <= i_content {
        return false;
    }
    while i_free != 0 {
        if i_free > (n - 4) {
            return false;
        }
        let i_next = recover_get_u16(&buf[a_off + i_free as usize..]) as i32;
        let n_byte = recover_get_u16(&buf[a_off + i_free as usize + 2..]) as i32;
        if i_free + n_byte > n || n_byte < 4 {
            return false;
        }
        if i_next != 0 && i_next < i_free + n_byte {
            return false;
        }
        buf[aused + i_free as usize..aused + (i_free + n_byte) as usize].fill(0xFF);
        i_free = i_next;
    }

    // Run through the cells
    if e_type == 0x02 || e_type == 0x05 {
        i_cell_off = 12;
    } else {
        i_cell_off = 8;
    }
    if (i_cell_off + 2 * n_cell) > i_content {
        return false;
    }
    for ii in 0..n_cell {
        let mut n_payload: i64 = 0;
        let mut n_byte: i32 = 0;
        let i_off = recover_get_u16(&buf[a_off + (i_cell_off + 2 * ii) as usize..]) as i32;
        if i_off < i_content || i_off > n {
            return false;
        }
        if e_type == 0x05 || e_type == 0x02 {
            n_byte += 4;
        }
        n_byte += recover_get_varint(&buf[a_off + (i_off + n_byte) as usize..], &mut n_payload);
        if e_type == 0x0D {
            let mut dummy: i64 = 0;
            n_byte += recover_get_varint(&buf[a_off + (i_off + n_byte) as usize..], &mut dummy);
        }
        if e_type != 0x05 {
            let x: i32 = if e_type == 0x0D { n - 35 } else { ((n - 12) * 64 / 255) - 23 };
            let m: i32 = ((n - 12) * 32 / 255) - 23;
            let k: i32 = (i64::from(m) + ((n_payload - i64::from(m)) % i64::from(n - 4))) as i32;

            if n_payload < i64::from(x) {
                n_byte += n_payload as i32;
            } else if k <= x {
                n_byte += k + 4;
            } else {
                n_byte += m + 4;
            }
        }

        if i_off + n_byte > n {
            return false;
        }
        for i_byte in i_off..(i_off + n_byte) {
            if buf[aused + i_byte as usize] != 0 {
                return false;
            }
            buf[aused + i_byte as usize] = 0xFF;
        }
    }

    n_actual = 0;
    for ii in 0..n {
        if buf[aused + ii as usize] == 0 {
            n_actual += 1;
        }
    }
    n_actual == n_frag
}

/// `recoverVfsDetectPagesize()`: detect the page-size of the database opened by file-handle
/// pFd by searching the first part of the file for a well-formed SQLite b-tree page. If
/// parameter nReserve is non-zero, then as well as searching for a b-tree page with zero
/// reserved bytes, this function searches for one with nReserve reserved bytes at the end of
/// it.
///
/// If successful, set `p1.detected_pgsz` to the detected page-size in bytes and return
/// SQLITE_OK. Or, if no error occurs but no valid page can be found, return SQLITE_OK but
/// leave it set to 0. Or, if an error occurs, an SQLite error code is returned.
fn recover_vfs_detect_pagesize(p1: &mut Page1State, p_fd: &dyn VfsFile, mut n_reserve: u32, n_sz: i64) -> i32 {
    let mut rc = SQLITE_OK;
    const N_MIN: i64 = 512;
    const N_MAX: i64 = 65536;
    const N_MAX_BLK: i64 = 4;
    let mut pgsz: u32 = 0;
    let mut a_pg = vec![0u8; 2 * DETECT_NMAX];

    let mut n_blk = (n_sz + N_MAX - 1) / N_MAX;
    if n_blk > N_MAX_BLK {
        n_blk = N_MAX_BLK;
    }

    loop {
        let mut i_blk: i64 = 0;
        while rc == SQLITE_OK && i_blk < n_blk {
            let n_byte: i64 = if n_sz >= (i_blk + 1) * N_MAX { N_MAX } else { n_sz % N_MAX };
            a_pg[..DETECT_NMAX].fill(0);
            // xRead: a short read is SQLITE_IOERR_SHORT_READ
            match p_fd.read_at(&mut a_pg[..n_byte as usize], (i_blk * N_MAX) as u64) {
                Ok(n) if n as i64 == n_byte => {}
                Ok(_) => rc = 522,
                Err(e) => rc = e.extended_code,
            }
            if rc == SQLITE_OK {
                let mut pgsz2: i64 = if pgsz != 0 { i64::from(pgsz) * 2 } else { N_MIN };
                while pgsz2 <= N_MAX {
                    let mut i_off: i64 = 0;
                    while i_off < N_MAX {
                        if recover_is_valid_page(&mut a_pg, i_off as usize, (pgsz2 - i64::from(n_reserve)) as i32) {
                            pgsz = pgsz2 as u32;
                            break;
                        }
                        i_off += pgsz2;
                    }
                    pgsz2 *= 2;
                }
            }
            i_blk += 1;
        }
        if pgsz > p1.detected_pgsz as u32 {
            p1.detected_pgsz = pgsz as i32;
            p1.n_reserve = n_reserve as i32;
        }
        if n_reserve == 0 {
            break;
        }
        n_reserve = 0;
    }

    p1.detected_pgsz = pgsz as i32;
    rc
}

/// The wrapper of the file handle of the input database (`recover_methods`, the
/// `sqlite3_io_methods` of sqlite3recover.c). Only `xRead()` changes anything: it makes the
/// header of page 1 valid. `xFetch` returns no mapping. Every other method calls the wrapped
/// file (`RECOVER_VFS_WRAPPER`).
struct RecoverFile {
    /// The wrapped file (`recover_g.pMethods`)
    inner: Option<Box<dyn VfsFile>>,
    p: Shared<Page1State>,
    /// The error state of the handle (`p->errCode`)
    err: Shared<ErrState>,
}

impl RecoverFile {
    fn f(&self) -> &dyn VfsFile {
        self.inner.as_deref().expect("wrapped file")
    }
}

impl VfsFile for RecoverFile {
    /// `recoverVfsRead()`: the xRead() method of the wrapper VFS. This is used to intercept
    /// calls to read page 1 of the input database.
    fn read_at(&self, buf: &mut [u8], offset: u64) -> Result<usize> {
        let p_fd = self.f();
        let n_byte = buf.len();
        let i_off = offset as i64;
        let res = p_fd.read_at(buf, offset);
        // (rc==SQLITE_OK: the read was not short)
        let ok = matches!(&res, Ok(n) if *n == n_byte);
        let mut rc: Result<usize> = res;
        if n_byte == 16 {
            sqliters_types::prng::randomness(buf);
        } else if ok && i_off == 0 && n_byte >= 100 {
            // Ensure that the database has a valid header file. The only fields that really
            // matter to recovery are:
            //
            //   + Database page size (16-bits at offset 16)
            //   + Size of db in pages (32-bits at offset 28)
            //   + Database encoding (32-bits at offset 56)
            //
            // Also preserved are:
            //
            //   + first freelist page (32-bits at offset 32)
            //   + size of freelist (32-bits at offset 36)
            //   + the wal-mode flags (16-bits at offset 18)
            //
            // We also try to preserve the auto-vacuum, incr-value, user-version and
            // application-id fields - all 32 bit quantities at offsets 52, 60, 64 and 68. All
            // other fields are set to known good values.
            //
            // Byte offset 105 should also contain the page-size as a 16-bit integer.
            //
            // (C: `nByte>=108`. The pager of this port also reads the 100-byte header on its
            // own, so a read of 100..108 bytes gets the header too; only a read of a whole
            // page sets `pgsz` and the page 1 cache.)
            const A_PRESERVE: [usize; 6] = [32, 36, 52, 60, 64, 68];
            let mut a_hdr: [u8; 108] = [
                0x53, 0x51, 0x4c, 0x69, 0x74, 0x65, 0x20, 0x66, 0x6f, 0x72, 0x6d, 0x61, 0x74, 0x20, 0x33, 0x00,
                0xFF, 0xFF, 0x01, 0x01, 0x00, 0x40, 0x20, 0x20, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x04,
                0x00, 0x00, 0x10, 0x00, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
                0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x2e, 0x5b, 0x30, 0x0D, 0x00, 0x00, 0x00, 0x00, 0xFF, 0xFF, 0x00,
            ];
            let a: &mut [u8] = buf;

            let mut pgsz: u32 = recover_get_u16(&a[16..]);
            let mut n_reserve: u32 = u32::from(a[20]);
            let mut enc: u32 = recover_get_u32(&a[56..]);
            let mut p = lock(&self.p);

            if pgsz == 0x01 {
                pgsz = 65536;
            }
            let (mut db_file_size, mut rc_size) = (0i64, SQLITE_OK);
            match p_fd.file_size() {
                Ok(n) => db_file_size = n as i64,
                Err(e) => rc_size = e.extended_code,
            }
            let mut rc_code = rc_size;

            if rc_code == SQLITE_OK && p.detected_pgsz == 0 {
                rc_code = recover_vfs_detect_pagesize(&mut p, p_fd, n_reserve, db_file_size);
            }
            if p.detected_pgsz != 0 {
                pgsz = p.detected_pgsz as u32;
                n_reserve = p.n_reserve as u32;
            }

            let mut dbsz: u32 = 0;
            if pgsz != 0 {
                dbsz = (db_file_size / i64::from(pgsz)) as u32;
            }
            if enc != SQLITE_UTF8 && enc != SQLITE_UTF16BE && enc != SQLITE_UTF16LE {
                enc = SQLITE_UTF8;
            }

            if n_byte >= 108 {
                p.p_page1_cache = None;
                p.p_page1_disk = None;

                p.pgsz = n_byte as i32;
            }
            let mut disk = vec![0u8; 0];
            if n_byte >= 108 {
                disk = a[..n_byte].to_vec();
            }
            a_hdr[18] = a[18];
            a_hdr[19] = a[19];
            recover_put_u32(&mut a_hdr[28..], dbsz);
            recover_put_u32(&mut a_hdr[56..], enc);
            recover_put_u16(&mut a_hdr[105..], pgsz.wrapping_sub(n_reserve));
            if pgsz == 65536 {
                pgsz = 1;
            }
            recover_put_u16(&mut a_hdr[16..], pgsz);
            a_hdr[20] = n_reserve as u8;
            for &off in &A_PRESERVE {
                a_hdr[off..off + 4].copy_from_slice(&a[off..off + 4]);
            }
            let n_hdr = n_byte.min(108);
            a[..n_hdr].copy_from_slice(&a_hdr[..n_hdr]);
            if n_byte > 108 {
                a[108..].fill(0);
            }
            if n_byte >= 108 {
                p.p_page1_cache = Some(a[..n_byte].to_vec());
                p.p_page1_disk = Some(disk);
            }
            drop(p);
            if rc_code != SQLITE_OK {
                // (`rc` of C: the error of xFileSize / xRead of the pages searched)
                rc = Err(SqliteError::with_extended(rc_code, "disk I/O error"));
            }
        }
        let _ = &self.err;
        rc
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> Result<()> {
        self.f().write_at(buf, offset)
    }

    fn truncate(&self, size: u64) -> Result<()> {
        self.f().truncate(size)
    }

    fn notify_sync(&self, super_journal: Option<&std::path::Path>) -> Result<()> {
        self.f().notify_sync(super_journal)
    }

    fn notify_commit_phase_two(&self) -> Result<()> {
        self.f().notify_commit_phase_two()
    }

    fn persist_wal_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.f().persist_wal_mode(mode)
    }

    fn powersafe_overwrite_mode(&self, mode: &mut i32) -> Option<Result<()>> {
        self.f().powersafe_overwrite_mode(mode)
    }

    fn has_moved(&self) -> Result<bool> {
        self.f().has_moved()
    }

    fn temp_filename(&self) -> Option<String> {
        self.f().temp_filename()
    }

    fn sync(&self, flags: SyncFlags) -> Result<()> {
        self.f().sync(flags)
    }

    fn file_size(&self) -> Result<u64> {
        self.f().file_size()
    }

    fn best_effort_file_size(&self) -> Result<u64> {
        self.f().best_effort_file_size()
    }

    fn lock(&self, level: LockLevel) -> Result<()> {
        self.f().lock(level)
    }

    fn lock_readonly_wal_exclusive(&self, shm: &WalShm) -> Option<Result<()>> {
        self.f().lock_readonly_wal_exclusive(shm)
    }

    fn unlock(&self, level: LockLevel) -> Result<()> {
        self.f().unlock(level)
    }

    fn check_reserved_lock(&self) -> Result<bool> {
        self.f().check_reserved_lock()
    }

    fn lock_level(&self) -> LockLevel {
        self.f().lock_level()
    }

    fn lock_state_for_diagnostics(&self) -> Result<Option<LockLevel>> {
        self.f().lock_state_for_diagnostics()
    }

    fn mmap_size(&self, new_limit: i64) -> Result<Option<i64>> {
        self.f().mmap_size(new_limit)
    }

    fn set_chunk_size(&self, size: u32) -> Result<()> {
        self.f().set_chunk_size(size)
    }

    fn size_hint(&self, size: u64) -> Result<()> {
        self.f().size_hint(size)
    }

    fn pragma_file_control(&self, name: &str, value: Option<&str>) -> Result<Option<String>> {
        self.f().pragma_file_control(name, value)
    }

    /// `recoverInstallWrapper()`: `iVersion = 1 + (pFd->pMethods->iVersion>1 &&
    /// pFd->pMethods->xShmMap!=0)`
    fn io_methods_version(&self) -> i32 {
        1 + i32::from(self.f().io_methods_version() > 1 && self.f().supports_wal_shm())
    }

    /// `recoverVfsFetch()`: `*pp = 0`; no page is mapped.
    fn supports_fetch(&self) -> bool {
        false
    }

    fn fetch(&self, _offset: u64, _amount: usize) -> Result<Option<FetchPage>> {
        Ok(None)
    }

    fn fetch_range(&self, _offset: u64, _amount: usize) -> Result<Option<FetchRange>> {
        Ok(None)
    }

    fn unfetch_all(&self) -> Result<()> {
        Ok(())
    }

    /// `recoverVfsClose()`
    fn close(&mut self) -> Result<()> {
        match self.inner.as_mut() {
            Some(f) => f.close(),
            None => Ok(()),
        }
    }

    fn open_wal_shm(&self) -> Result<WalShm> {
        self.f().open_wal_shm()
    }

    fn open_wal_shm_with_options(&self, options: ShmOpenOptions) -> Result<WalShm> {
        self.f().open_wal_shm_with_options(options)
    }

    fn supports_wal_shm(&self) -> bool {
        self.f().supports_wal_shm()
    }

    fn device_characteristics(&self) -> u32 {
        self.f().device_characteristics()
    }

    fn sector_size(&self) -> u32 {
        self.f().sector_size()
    }

    fn is_readonly(&self) -> bool {
        self.f().is_readonly()
    }

    /// `recoverUninstallWrapper()`: the wrapped file is given back.
    fn take_wrapped(&mut self) -> Option<Box<dyn VfsFile>> {
        self.inner.take()
    }
}

impl Recover {
    /// `recoverInit()`: this is a worker function that does the heavy lifting for both init
    /// functions. All this function does is allocate space for the recover handle and take
    /// copies of the input parameters. All the real work is done within
    /// sqlite3_recover_run().
    fn recover_init(db: &Connection, z_db: Option<&str>, z_uri: Option<&str>, b_sql: bool) -> Self {
        let z_db = z_db.unwrap_or("main");
        Self {
            db_in: db.share_handle(),
            z_db: z_db.to_owned(),
            z_uri: z_uri.unwrap_or("").to_owned(),
            b_sql,
            z_state_db: None,
            z_lost_and_found: None,
            b_freelist_corrupt: false,
            b_recover_rowid: RECOVER_ROWID_DEFAULT,
            b_slow_indexes: false,
            page1: Arc::new(Mutex::new(Page1State::default())),
            err: Arc::new(Mutex::new(ErrState::default())),
            e_state: RECOVER_STATE_INIT,
            b_close_transaction: false,
            b_in_sql: false,
            w1: RecoverStateW1::default(),
            laf: RecoverStateLaf::default(),
            laf_used: Arc::new(Mutex::new(None)),
            db_out: None,
            p_get_page: Arc::new(Mutex::new(None)),
            tbl_list: Vec::new(),
        }
    }

    /// `sqlite3_recover_init()`: initialize a recovery handle that creates a new database
    /// containing the recovered data.
    #[must_use]
    pub fn init(db: &Connection, z_db: Option<&str>, z_uri: &str) -> Self {
        Self::recover_init(db, z_db, Some(z_uri), false)
    }

    /// `sqlite3_recover_init_sql()`: initialize a recovery handle that returns recovered data
    /// in the form of SQL statements via a callback (the callback is an argument of
    /// [`Self::step`] and [`Self::run`]).
    #[must_use]
    pub fn init_sql(db: &Connection, z_db: Option<&str>) -> Self {
        Self::recover_init(db, z_db, None, true)
    }

    /// `p->errCode`
    fn err_code(&self) -> i32 {
        lock(&self.err).err_code
    }

    fn set_err_code(&self, code: i32) {
        lock(&self.err).err_code = code;
    }

    /// `recoverError()`: set the error code and error message for the recover handle.
    fn recover_error(&self, err_code: i32, msg: Option<String>) -> i32 {
        let mut e = lock(&self.err);
        e.z_err_msg = msg;
        e.err_code = err_code;
        err_code
    }

    /// `recoverDbError()`: set the recover handle error to the error code and message of a
    /// failed call on a database handle (`sqlite3_errcode()` and `sqlite3_errmsg()`).
    fn recover_db_error(&self, e: &SqliteError) -> i32 {
        self.recover_error(err_code_of(e), Some(err_msg_of(e)))
    }

    /// `recoverPrepare()`: this function is a no-op if recover handle p already contains an
    /// error (if p->errCode!=SQLITE_OK). Otherwise, it attempts to prepare the SQL statement in
    /// zSql against database handle db. If successful, the statement handle is returned. Or,
    /// if an error occurs, `None` is returned and an error left in the recover handle.
    fn recover_prepare(&self, db: &Connection, z_sql: &str) -> Option<Statement> {
        if self.err_code() == SQLITE_OK {
            match db.prepare(z_sql) {
                Ok(s) => return Some(s),
                Err(e) => {
                    self.recover_db_error(&e);
                }
            }
        }
        None
    }

    /// `recoverReset()`: reset SQLite statement handle pStmt. If the call to sqlite3_reset()
    /// indicates that an error occurred, and there is not already an error in the recover
    /// handle passed as the first argument, set the error code and error message
    /// appropriately.
    fn recover_reset(&self, p_stmt: &mut Statement) {
        if let Err(e) = p_stmt.reset()
            && err_code_of(&e) != SQLITE_CONSTRAINT
            && self.err_code() == SQLITE_OK
        {
            self.recover_db_error(&e);
        }
    }

    /// `recoverFinalize()`: finalize SQLite statement handle pStmt. If the call to
    /// sqlite3_reset() indicates that an error occurred, and there is not already an error in
    /// the recover handle passed as the first argument, set the error code and error message
    /// appropriately.
    fn recover_finalize(&self, p_stmt: Option<Statement>) {
        if let Some(s) = p_stmt
            && let Err(e) = s.finalize()
            && self.err_code() == SQLITE_OK
        {
            self.recover_db_error(&e);
        }
    }

    /// `recoverOneStmt()`: run a single SQL statement in zSql. If zSql contains two or more
    /// SQL statements separated by ';', only the first is run. Return the sqlite3_finalizer()
    /// or sqlite3_prepare() result code from running the zSql statement, and the number of
    /// bytes of zSql the statement took (`*pzTail - zSql`).
    fn recover_one_stmt(db: &Connection, z_sql: Option<&str>) -> (i32, usize, Option<SqliteError>) {
        let Some(z_sql) = z_sql else { return (SQLITE_OK, 0, None) };
        let mut p_stmt = match db.prepare(z_sql) {
            Ok(s) => s,
            Err(e) => return (err_code_of(&e), 0, Some(e)),
        };
        let n_tail = z_sql.len() - p_stmt.tail().len();
        loop {
            match p_stmt.step() {
                Ok(StepResult::Row(_)) => {}
                _ => break,
            }
        }
        match p_stmt.finalize() {
            Ok(()) => (SQLITE_OK, n_tail, None),
            Err(e) => (err_code_of(&e), n_tail, Some(e)),
        }
    }

    /// `recoverExec()`: this function is a no-op if p->errCode is other than SQLITE_OK (a copy
    /// of p->errCode is returned in this case). Otherwise, execute a single SQL statment in
    /// zSql. Even if zSql contains two or more SQL statements separated by ';', only execute
    /// the first one. If successful, return SQLITE_OK. Or, if an error occurs, leave an error
    /// code and message in the recover handle and return a copy of the error code.
    fn recover_exec(&self, db: Option<&Connection>, z_sql: &str) -> i32 {
        if self.err_code() == SQLITE_OK {
            let Some(db) = db else { return self.err_code() };
            let (rc, _, e) = Self::recover_one_stmt(db, Some(z_sql));
            if rc != 0
                && let Some(e) = e
            {
                self.recover_db_error(&e);
            }
        }
        self.err_code()
    }

    /// `recoverBindValue()`: bind the value pVal to parameter iBind of statement pStmt.
    fn recover_bind_value(&self, p_stmt: &mut Statement, i_bind: i32, p_val: &Value) {
        if self.err_code() == SQLITE_OK
            && let Err(e) = p_stmt.bind(i_bind as usize, p_val.clone())
        {
            self.recover_error(err_code_of(&e), None);
        }
    }

    /// `recoverPageCount()`: this function is a no-op if recover handle p already contains an
    /// error. Zero is returned in this case. Otherwise, execute "PRAGMA page_count" against
    /// the input database. If successful, return the integer result. Or, if an error occurs,
    /// leave an error code and error message in the sqlite3_recover handle and return zero.
    fn recover_page_count(&self) -> i64 {
        recover_page_count(&self.err, &self.db_in, &self.z_db)
    }

    /// `recoverSqlCallback()`: if this recover handle is not in SQL callback mode (i.e. was
    /// not created using sqlite3_recover_init_sql()) of if an error has already occurred, this
    /// function is a no-op. Otherwise, issue a callback with SQL statement zSql as the
    /// parameter. If the callback returns non-zero, set the recover handle error code to the
    /// value returned (so that the caller will abandon processing).
    fn recover_sql_callback(&mut self, cb: &mut dyn FnMut(&str) -> i32, z_sql: &str) {
        if self.err_code() == SQLITE_OK && self.b_sql {
            self.b_in_sql = true;
            let res = cb(z_sql);
            self.b_in_sql = false;
            if res != 0 {
                self.recover_error(SQLITE_ERROR, Some(format!("callback returned an error - {res}")));
            }
        }
    }

    /// `recoverCacheSchema()`: attempt to populate temporary table "recovery.schema" with the
    /// parts of the database schema that can be extracted from the input database. It is not
    /// considered an error if part of all of the database schema cannot be recovered due to
    /// corruption.
    fn recover_cache_schema(&self) -> i32 {
        self.recover_exec(
            self.db_out.as_ref(),
            "WITH RECURSIVE pages(p) AS ( SELECT 1 UNION SELECT child FROM sqlite_dbptr('getpage()'), pages WHERE pgno=p ) INSERT INTO recovery.schema SELECT max(CASE WHEN field=0 THEN value ELSE NULL END), max(CASE WHEN field=1 THEN value ELSE NULL END), max(CASE WHEN field=2 THEN value ELSE NULL END), max(CASE WHEN field=3 THEN value ELSE NULL END), max(CASE WHEN field=4 THEN value ELSE NULL END) FROM sqlite_dbdata('getpage()') WHERE pgno IN ( SELECT p FROM pages ) GROUP BY pgno, cell",
        )
    }

    /// `recoverTransferSettings()`: transfer the following settings from the input database
    /// to the output database: page-size, auto-vacuum settings, database encoding,
    /// user-version (PRAGMA user_version), and application-id (PRAGMA application_id).
    fn recover_transfer_settings(&mut self, cb: &mut dyn FnMut(&str) -> i32) {
        const A_PRAGMA: [&str; 5] = ["encoding", "page_size", "auto_vacuum", "user_version", "application_id"];

        // Truncate the output database to 0 pages in size. This is done by opening a new, empty,
        // temp db, then using the backup API to clobber any existing output db with a copy of
        // it.
        if self.err_code() == SQLITE_OK {
            let db2 = match Connection::open_with_options(
                "",
                sqliters_vfs::OpenFlags::READWRITE | sqliters_vfs::OpenFlags::CREATE,
                self.open_options_like_input(),
            ) {
                Ok(db) => db,
                Err(e) => {
                    self.recover_db_error(&e);
                    return;
                }
            };

            for z_prag in A_PRAGMA {
                let p1 = self.recover_prepare(&self.db_in, &format!("PRAGMA {}.{}", qlit(Some(&self.z_db)), z_prag));
                let mut p1 = p1;
                if self.err_code() == SQLITE_OK
                    && let Some(st) = p1.as_mut()
                    && let Ok(StepResult::Row(row)) = st.step()
                {
                    let z_arg = col_text(row.values(), 0);
                    let z2 = format!("PRAGMA {} = {}", z_prag, qlit(z_arg.as_deref()));
                    self.recover_sql_callback(cb, &z2);
                    self.recover_exec(Some(&db2), &z2);
                    if z_arg.is_none() {
                        self.recover_error(SQLITE_NOMEM, None);
                    }
                }
                self.recover_finalize(p1);
            }
            self.recover_exec(Some(&db2), "CREATE TABLE t1(a)");
            self.recover_exec(Some(&db2), "DROP TABLE t1");

            if self.err_code() == SQLITE_OK {
                let db = self.db_out.as_ref().expect("output database");
                match db2.backup_init("main", db, "main") {
                    Ok(mut backup) => {
                        let _ = backup.step(-1);
                        let rc = match backup.finish() {
                            Ok(()) => SQLITE_OK,
                            Err(e) => err_code_of(&e),
                        };
                        self.set_err_code(rc);
                    }
                    Err(e) => {
                        self.recover_db_error(&e);
                    }
                }
            }

            drop(db2);
        }
    }

    /// The handles the recovery opens itself share the process-wide `sqlite3PendingByte` of the
    /// input handle (here the lock-byte geometry travels with the connection), so that the page
    /// the pending byte falls on is skipped in the output exactly as in the input.
    fn open_options_like_input(&self) -> crate::ConnectionOpenOptions {
        crate::ConnectionOpenOptions {
            lock_geometry: self.db_in.open_options().lock_geometry,
            ..crate::ConnectionOpenOptions::default()
        }
    }

    /// `recoverOpenOutput()`: this function is a no-op if recover handle p already contains an
    /// error. Otherwise, an attempt is made to open the output database, attach and create the
    /// schema of the temporary database used to store intermediate data, and to register all
    /// required user functions and virtual table modules with the output handle.
    fn recover_open_output(&mut self) -> i32 {
        debug_assert!(self.db_out.is_none());

        let flags = sqliters_vfs::OpenFlags::URI | sqliters_vfs::OpenFlags::CREATE | sqliters_vfs::OpenFlags::READWRITE;
        let db = match Connection::open_with_options(self.z_uri.as_str(), flags, self.open_options_like_input()) {
            Ok(db) => Some(db),
            Err(e) => {
                self.recover_db_error(&e);
                None
            }
        };

        // Register the sqlite_dbdata and sqlite_dbptr virtual table modules. These two are
        // registered with the output database handle - this module depends on the input handle
        // supporting the sqlite_dbpage virtual table only.
        if self.err_code() == SQLITE_OK
            && let Some(db) = &db
        {
            let rc = match super::dbdata::sqlite3_dbdata_init(db) {
                Ok(()) => SQLITE_OK,
                Err(e) => err_code_of(&e),
            };
            self.set_err_code(rc);
        }

        // Register the custom user-functions with the output handle.
        if self.err_code() == SQLITE_OK
            && let Some(db) = &db
        {
            let rc = self.register_functions(db);
            self.set_err_code(rc);
        }

        self.db_out = db;
        self.err_code()
    }

    /// The user-functions `recoverOpenOutput()` registers: `getpage`, `page_is_used`,
    /// `read_i32` and `escape_crlf`, each with `SQLITE_UTF8`, a function that reads the handle
    /// `p` through the shared parts of it.
    fn register_functions(&self, db: &Connection) -> i32 {
        let reg = |name: &str,
                   n_arg: i32,
                   f: Box<dyn Fn(&[RuntimeValue]) -> Result<RuntimeValue> + Send + Sync>|
         -> i32 {
            match db.register_scalar_function(name, n_arg, FunctionFlags::NONE, f) {
                Ok(()) => SQLITE_OK,
                Err(e) => err_code_of(&e),
            }
        };
        // getpage
        let mut rc = {
            let err = Arc::clone(&self.err);
            let p1 = Arc::clone(&self.page1);
            let p_get_page = Arc::clone(&self.p_get_page);
            let db_in = self.db_in.share_handle();
            let z_db = self.z_db.clone();
            reg(
                "getpage",
                1,
                Box::new(move |args| recover_get_page(&err, &p1, &p_get_page, &db_in, &z_db, args)),
            )
        };
        // page_is_used
        if rc == SQLITE_OK {
            let used = Arc::clone(&self.laf_used);
            rc = reg(
                "page_is_used",
                1,
                Box::new(move |args| {
                    // `recoverPageIsUsed()`: SELECT page_is_used(<pgno>);
                    let pgno = args[0].value.to_integer_lossy();
                    // sqlite3recover.c:711-717 (trunk 502f757): NULL when called from SQL in the
                    // schema being recovered before the lost-and-found bitmap exists.
                    match lock(&used).as_ref() {
                        None => Ok(RuntimeValue::plain(Value::Null)),
                        Some(b) => Ok(RuntimeValue::plain(Value::Integer(i64::from(b.query(pgno))))),
                    }
                }),
            );
        }
        if rc == SQLITE_OK {
            rc = reg("read_i32", 2, Box::new(|args| recover_read_i32(args)));
        }
        if rc == SQLITE_OK {
            rc = reg("escape_crlf", 1, Box::new(|args| recover_escape_crlf(args)));
        }
        rc
    }

    /// `recoverOpenRecovery()`: attach the auxiliary database 'recovery' to the output
    /// database handle. This temporary database is used during the recovery process and then
    /// discarded.
    fn recover_open_recovery(&self) {
        let z_sql = format!("ATTACH {} AS recovery;", qlit(self.z_state_db.as_deref()));
        self.recover_exec(self.db_out.as_ref(), &z_sql);
        self.recover_exec(self.db_out.as_ref(), "PRAGMA writable_schema = 1");
        self.recover_exec(self.db_out.as_ref(), "CREATE TABLE recovery.map(pgno INTEGER PRIMARY KEY, parent INT)");
        self.recover_exec(self.db_out.as_ref(), "CREATE TABLE recovery.schema(type, name, tbl_name, rootpage, sql)");
    }

    /// `recoverAddTable()`: this function is a no-op if recover handle p already contains an
    /// error. Otherwise, argument zName must be the name of a table that has just been created
    /// in the output database. This function queries the output db for the schema of said
    /// table, and creates a RecoverTable object to store the schema in memory. The new
    /// RecoverTable object is linked into the list at `tbl_list`.
    ///
    /// Parameter iRoot must be the root page of table zName in the INPUT database.
    fn recover_add_table(&mut self, z_name: &str, i_root: i64) {
        let out = self.db_out.as_ref().expect("output database");
        let p_stmt = self.recover_prepare(
            out,
            &format!("PRAGMA {}.table_xinfo({})", qlit(Some(&self.z_db)), qlit(Some(z_name))),
        );

        if let Some(mut p_stmt) = p_stmt {
            let mut i_pk: i32 = -1;
            let mut i_bind: i32 = 1;
            let mut n_col: i32 = 0;
            while let Ok(StepResult::Row(_)) = p_stmt.step() {
                n_col += 1;
            }
            self.recover_reset(&mut p_stmt);

            let mut p_new = RecoverTable {
                i_root: i_root as u32,
                z_tab: z_name.to_owned(),
                n_col,
                a_col: vec![RecoverColumn::default(); n_col as usize],
                ..RecoverTable::default()
            };
            let mut i_field: i32 = 0;
            let mut i: i32 = 0;
            while let Ok(StepResult::Row(row)) = p_stmt.step() {
                let row = row.into_values();
                if i >= n_col {
                    break;
                }
                let i_pkf = col_int(&row, 5);
                let z = col_text(&row, 1).unwrap_or_default();
                let z_type = col_text(&row, 2);
                let e_hidden = col_int(&row, 6);

                if i_pk == -1
                    && i_pkf == 1
                    && z_type.as_deref().is_some_and(|t| t.eq_ignore_ascii_case("integer"))
                {
                    i_pk = i;
                }
                if i_pkf > 1 {
                    i_pk = -2;
                }
                let col = &mut p_new.a_col[i as usize];
                col.z_col = z;
                col.e_hidden = e_hidden;
                if e_hidden == RECOVER_EHIDDEN_VIRTUAL {
                    col.i_field = -1;
                } else {
                    col.i_field = i_field;
                    i_field += 1;
                }
                if e_hidden != RECOVER_EHIDDEN_VIRTUAL && e_hidden != RECOVER_EHIDDEN_STORED {
                    col.i_bind = i_bind;
                    i_bind += 1;
                }
                i += 1;
            }

            p_new.n_field = i_field;
            p_new.b_intkey = true;

            self.recover_finalize(Some(p_stmt));

            // If this is a WITHOUT ROWID table, the fields of each record are ordered as
            // reported by PRAGMA index_xinfo on the table. A column may appear more than once
            // if it is listed more than once in the PRIMARY KEY (with different collation
            // sequences). In that case use the first field - the others are redundant copies.
            let out = self.db_out.as_ref().expect("output database");
            let mut p_stmt = self.recover_prepare(
                out,
                &format!("PRAGMA {}.index_xinfo({})", qlit(Some(&self.z_db)), qlit(Some(z_name))),
            );
            while let Some(st) = p_stmt.as_mut()
                && let Ok(StepResult::Row(row)) = st.step()
            {
                let row = row.into_values();
                let i_field = col_int(&row, 0);
                let i_col = col_int(&row, 1);

                debug_assert!(i_col >= 0 && i_col < p_new.n_col);
                if p_new.b_intkey {
                    for ii in 0..p_new.n_col {
                        p_new.a_col[ii as usize].i_field = -1;
                    }
                    p_new.b_intkey = false;
                }
                if i_col >= 0 && i_col < p_new.n_col && p_new.a_col[i_col as usize].i_field < 0 {
                    p_new.a_col[i_col as usize].i_field = i_field;
                }
                p_new.n_field = i_field + 1;
                i_pk = -2;
            }
            self.recover_finalize(p_stmt);

            // A column declared as "INTEGER PRIMARY KEY DESC" is not an alias for the rowid.
            // Such a table has an automatic index with origin 'pk', whereas a table with a true
            // rowid alias does not.
            if i_pk >= 0 {
                let out = self.db_out.as_ref().expect("output database");
                let mut p_stmt = self.recover_prepare(
                    out,
                    &format!(
                        "SELECT 1 FROM pragma_index_list({}, {}) WHERE origin='pk'",
                        qlit(Some(z_name)),
                        qlit(Some(&self.z_db))
                    ),
                );
                if let Some(st) = p_stmt.as_mut()
                    && let Ok(StepResult::Row(_)) = st.step()
                {
                    i_pk = -1;
                }
                self.recover_finalize(p_stmt);
            }

            if self.err_code() == SQLITE_OK {
                if i_pk >= 0 {
                    p_new.a_col[i_pk as usize].b_ipk = true;
                } else if p_new.b_intkey {
                    // Find a name for the rowid that is not also the name of a column
                    const AZ_ROWID: [&str; 3] = ["_rowid_", "rowid", "oid"];
                    for z_rowid in AZ_ROWID {
                        let mut jj = 0;
                        while jj < p_new.n_col {
                            if z_rowid.eq_ignore_ascii_case(&p_new.a_col[jj as usize].z_col) {
                                break;
                            }
                            jj += 1;
                        }
                        if jj == p_new.n_col {
                            p_new.z_rowid = Some(z_rowid);
                            p_new.i_rowid_bind = i_bind;
                            i_bind += 1;
                            break;
                        }
                    }
                }
            }
            let _ = i_bind;
            // (pNew->pNext = p->pTblList; p->pTblList = pNew; done before the checks above in
            // C, which edit the object in place)
            self.tbl_list.push(p_new);
        }
    }

    /// `recoverWriteSchema1()`: this function is called after recoverCacheSchema() has cached
    /// those parts of the input database schema that could be recovered in temporary table
    /// "recovery.schema". This function creates in the output database copies of all parts of
    /// that schema that must be created before the tables can be populated. Specifically, this
    /// means: all tables that are not VIRTUAL, and UNIQUE indexes.
    ///
    /// If the recovery handle uses SQL callbacks, then callbacks containing the associated
    /// "CREATE TABLE" and "CREATE INDEX" statements are made.
    ///
    /// Additionally, records are added to the sqlite_schema table of the output database for
    /// any VIRTUAL tables. The CREATE VIRTUAL TABLE records are written directly to
    /// sqlite_schema, not actually executed. If the handle is in SQL callback mode, then
    /// callbacks are invoked with equivalent SQL statements.
    fn recover_write_schema1(&mut self, cb: &mut dyn FnMut(&str) -> i32) -> i32 {
        let out = self.db_out.as_ref().map(Connection::share_handle);
        let p_select = out.as_ref().and_then(|out| {
            self.recover_prepare(
                out,
                "WITH dbschema(rootpage, name, sql, tbl, isVirtual, isIndex) AS ( SELECT rootpage, name, sql,  type='table',  sql LIKE 'create virtual%', (type='index' AND (sql LIKE '%unique%' OR ?1)) FROM recovery.schema ) SELECT rootpage, tbl, isVirtual, name, sql FROM dbschema  WHERE (tbl OR isIndex) AND sql GLOB 'CREATE *' ORDER BY tbl DESC, name=='sqlite_sequence' DESC",
            )
        });

        let mut p_tblname = out.as_ref().and_then(|out| {
            self.recover_prepare(
                out,
                "SELECT name FROM sqlite_schema WHERE type='table' ORDER BY rowid DESC LIMIT 1",
            )
        });

        if let Some(mut p_select) = p_select {
            let _ = p_select.bind(1, Value::Integer(i64::from(self.b_slow_indexes)));
            while let Ok(StepResult::Row(row)) = p_select.step() {
                let row = row.into_values();
                let i_root = col_i64(&row, 0);
                let b_table = col_int(&row, 1);
                let b_virtual = col_int(&row, 2);
                let z_name = col_text(&row, 3);
                let z_sql = col_text(&row, 4);
                let mut z_sql_use: String = z_sql.clone().unwrap_or_default();

                if b_virtual != 0 {
                    z_sql_use = format!(
                        "INSERT INTO sqlite_schema VALUES('table', {}, {}, 0, {})",
                        qlit(z_name.as_deref()),
                        qlit(z_name.as_deref()),
                        qlit(z_sql.as_deref())
                    );
                }
                let have_sql = b_virtual != 0 || z_sql.is_some();
                let (rc, n_tail, e) = Self::recover_one_stmt(out.as_ref().expect("output"), have_sql.then_some(z_sql_use.as_str()));
                if rc == SQLITE_OK {
                    let mut to_report = z_sql_use.clone();
                    if n_tail < z_sql_use.len() && z_sql_use.len() - n_tail > 0 {
                        // (zTail[0]!=0)
                        let mut n = n_tail;
                        let bytes = z_sql_use.as_bytes();
                        // sqlite3recover.c:1288/1354 (trunk 40ef503): the byte is compared as
                        // unsigned char, so UTF-8 continuation bytes (>=0x80) are never trimmed.
                        // `u8` is unsigned here.
                        while n > 0 && (bytes[n - 1] == b';' || bytes[n - 1] <= b' ') {
                            n -= 1;
                        }
                        to_report = String::from_utf8_lossy(&bytes[..n]).into_owned();
                    }
                    self.recover_sql_callback(cb, &to_report);
                    if b_table != 0 && b_virtual == 0 {
                        if let Some(st) = p_tblname.as_mut() {
                            if let Ok(StepResult::Row(r)) = st.step()
                                && let Some(z_tbl) = col_text(r.values(), 0)
                            {
                                self.recover_add_table(&z_tbl, i_root);
                            }
                            self.recover_reset(st);
                        }
                    }
                } else if rc != SQLITE_ERROR
                    && let Some(e) = e
                {
                    self.recover_db_error(&e);
                }
            }
            self.recover_finalize(Some(p_select));
        }
        self.recover_finalize(p_tblname.take());

        self.err_code()
    }

    /// `recoverWriteSchema2()`: this function is called after the output database has been
    /// populated. It adds all recovered schema elements that were not created in the output
    /// database by recoverWriteSchema1() - everything except for tables and UNIQUE indexes.
    /// Specifically: views, triggers, non-UNIQUE indexes.
    ///
    /// If the recover handle is in SQL callback mode, then equivalent callbacks are issued to
    /// create the schema elements.
    fn recover_write_schema2(&mut self, cb: &mut dyn FnMut(&str) -> i32) -> i32 {
        let out = self.db_out.as_ref().map(Connection::share_handle);
        let p_select = out.as_ref().and_then(|out| {
            self.recover_prepare(
                out,
                if self.b_slow_indexes {
                    "SELECT rootpage, sql FROM recovery.schema  WHERE type!='table' AND type!='index' AND sql GLOB 'CREATE *'"
                } else {
                    "SELECT rootpage, sql FROM recovery.schema  WHERE type!='table' AND (type!='index' OR sql NOT LIKE '%unique%') AND sql GLOB 'CREATE *'"
                },
            )
        });

        if let Some(mut p_select) = p_select {
            while let Ok(StepResult::Row(row)) = p_select.step() {
                let row = row.into_values();
                let z_sql = col_text(&row, 1);
                let (rc, n_tail, e) = Self::recover_one_stmt(out.as_ref().expect("output"), z_sql.as_deref());
                if rc == SQLITE_OK {
                    let mut to_report = z_sql.clone().unwrap_or_default();
                    if let Some(z) = &z_sql
                        && n_tail < z.len()
                    {
                        // Omit any extraneous text that follows the first SQL statement
                        let mut n = n_tail;
                        let bytes = z.as_bytes();
                        // sqlite3recover.c:1288/1354 (trunk 40ef503): the byte is compared as
                        // unsigned char, so UTF-8 continuation bytes (>=0x80) are never trimmed.
                        // `u8` is unsigned here.
                        while n > 0 && (bytes[n - 1] == b';' || bytes[n - 1] <= b' ') {
                            n -= 1;
                        }
                        to_report = String::from_utf8_lossy(&bytes[..n]).into_owned();
                    }
                    self.recover_sql_callback(cb, &to_report);
                } else if rc != SQLITE_ERROR
                    && let Some(e) = e
                {
                    self.recover_db_error(&e);
                }
            }
            self.recover_finalize(Some(p_select));
        }

        self.err_code()
    }

    /// `recoverInsertStmt()`: this function is a no-op if recover handle p already contains an
    /// error. In this case it returns NULL. Otherwise, if the recover handle is configured to
    /// create an output database (was created by sqlite3_recover_init()), then this function
    /// prepares and returns an SQL statement to INSERT a new record into table pTab, assuming
    /// the first nField fields of a record extracted from disk are valid.
    ///
    /// For example, if table pTab is:
    ///
    /// `CREATE TABLE name(a, b GENERATED ALWAYS AS (a+1) STORED, c, d, e);`
    ///
    /// And nField is 4, then the SQL statement prepared and returned is:
    ///
    /// `INSERT INTO (a, c, d) VALUES (?1, ?2, ?3);`
    ///
    /// In this case even though 4 values were extracted from the input db, only 3 are written
    /// to the output, as the generated STORED column cannot be written.
    ///
    /// If the recover handle is in SQL callback mode, then the SQL statement prepared is such
    /// that evaluating it returns a single row containing a single text value - itself an SQL
    /// statement similar to the above, except with SQL literals in place of the variables. For
    /// example:
    ///
    /// `SELECT 'INSERT INTO (a, c, d) VALUES (' || quote(?1) || ', ' || quote(?2) || ', ' ||
    /// quote(?3) || ')';`
    fn recover_insert_stmt(&self, p_tab: &RecoverTable, n_field: i32) -> Option<Statement> {
        let mut z_sep = "";
        let mut z_sql_sep = "";
        let mut z_bind = String::new();
        let b_sql = self.b_sql;

        if n_field <= 0 {
            return None;
        }

        debug_assert!(n_field <= p_tab.n_field);

        let mut z_sql = format!("INSERT OR IGNORE INTO {}(", qlit(Some(&p_tab.z_tab)));

        if p_tab.i_rowid_bind != 0 {
            debug_assert!(p_tab.b_intkey);
            debug_assert!(p_tab.z_rowid.is_some());
            z_sql.push_str(p_tab.z_rowid.unwrap_or(""));
            if b_sql {
                z_bind.push_str(&format!("quote(?{})", p_tab.i_rowid_bind));
            } else {
                z_bind.push_str(&format!("?{}", p_tab.i_rowid_bind));
            }
            z_sql_sep = "||', '||";
            z_sep = ", ";
        }

        // Include each column that has a bind parameter and either has a field in the
        // nField-field record or is the IPK. This must match the set of parameters bound by
        // recoverWriteDataStep(). Note that nField counts record fields, not table columns -
        // VIRTUAL generated columns have no field (iField<0), and the order of fields need not
        // match the order of columns (WITHOUT ROWID tables).
        for ii in 0..p_tab.n_col {
            let p_col = &p_tab.a_col[ii as usize];
            if p_col.i_bind > 0 && (p_col.i_field < n_field || p_col.b_ipk) {
                debug_assert!(p_col.i_field >= 0);
                debug_assert!(p_col.e_hidden != RECOVER_EHIDDEN_VIRTUAL);
                debug_assert!(p_col.e_hidden != RECOVER_EHIDDEN_STORED);
                z_sql.push_str(z_sep);
                z_sql.push_str(&qlit(Some(&p_col.z_col)));

                if b_sql {
                    z_bind.push_str(z_sql_sep);
                    z_bind.push_str(&format!("escape_crlf(quote(?{}))", p_col.i_bind));
                    z_sql_sep = "||', '||";
                } else {
                    z_bind.push_str(z_sep);
                    z_bind.push_str(&format!("?{}", p_col.i_bind));
                }
                z_sep = ", ";
            }
        }

        let z_final = if b_sql {
            format!("SELECT {} || ') VALUES (' || {} || ')'", qlit(Some(&z_sql)), z_bind)
        } else {
            format!("{}) VALUES ({})", z_sql, z_bind)
        };

        let out = self.db_out.as_ref().map(Connection::share_handle)?;
        self.recover_prepare(&out, &z_final)
    }

    /// `recoverFindTable()`: search the list of RecoverTable objects at `tbl_list` for one
    /// that has root page iRoot in the input database. If such an object is found, return its
    /// index. Otherwise, return `None`.
    fn recover_find_table(&self, i_root: u32) -> Option<usize> {
        // (pTblList is linked newest first)
        self.tbl_list.iter().rposition(|t| t.i_root == i_root)
    }

    /// `recoverLostAndFoundCreate()`: this function attempts to create a lost and found table
    /// within the output db. If successful, it returns the name of the new table. If an error
    /// occurs, `None` is returned and an error code and error message left in the recover
    /// handle.
    fn recover_lost_and_found_create(&mut self, cb: &mut dyn FnMut(&str) -> i32, n_field: i32) -> Option<String> {
        let mut z_tbl: Option<String> = None;
        let out = self.db_out.as_ref().map(Connection::share_handle);

        let mut p_probe = out
            .as_ref()
            .and_then(|out| self.recover_prepare(out, "SELECT 1 FROM sqlite_schema WHERE name=?"));
        let mut ii: i32 = -1;
        while z_tbl.is_none() && self.err_code() == SQLITE_OK && ii < 1000 {
            let mut b_fail = false;
            let z = if ii < 0 {
                self.z_lost_and_found.clone().unwrap_or_default()
            } else {
                format!("{}_{}", self.z_lost_and_found.clone().unwrap_or_default(), ii)
            };
            z_tbl = Some(z);

            if self.err_code() == SQLITE_OK
                && let Some(st) = p_probe.as_mut()
            {
                let _ = st.bind_text(1, z_tbl.as_deref().unwrap_or(""));
                if let Ok(StepResult::Row(_)) = st.step() {
                    b_fail = true;
                }
                self.recover_reset(st);
            }

            if b_fail {
                if let Some(st) = p_probe.as_mut() {
                    let _ = st.clear_bindings();
                }
                z_tbl = None;
            }
            ii += 1;
        }
        self.recover_finalize(p_probe);

        if let Some(z_tbl) = &z_tbl {
            let mut z_sep = "rootpgno INTEGER, pgno INTEGER, nfield INTEGER, id INTEGER, ";
            let mut z_field = String::new();
            let mut ii = 0;
            while self.err_code() == SQLITE_OK && ii < n_field {
                z_field.push_str(&format!("{z_sep}c{ii}"));
                z_sep = ", ";
                ii += 1;
            }

            let z_sql = format!("CREATE TABLE {z_tbl}({z_field})");

            self.recover_exec(out.as_ref(), &z_sql);
            self.recover_sql_callback(cb, &z_sql);
        } else if self.err_code() == SQLITE_OK {
            let msg = format!("failed to create {} output table", self.z_lost_and_found.clone().unwrap_or_default());
            self.recover_error(SQLITE_ERROR, Some(msg));
        }

        z_tbl
    }

    /// `recoverLostAndFoundInsert()`: synthesize and prepare an INSERT statement to write to
    /// the lost_and_found table in the output database. The name of the table is zTab, and it
    /// has nField c* fields.
    fn recover_lost_and_found_insert(&self, z_tab: Option<&str>, n_field: i32) -> Option<Statement> {
        let n_total = n_field + 4;
        let mut z_bind = String::new();
        let out = self.db_out.as_ref().map(Connection::share_handle)?;
        let z_tab = z_tab.unwrap_or("");

        if !self.b_sql {
            for ii in 0..n_total {
                if ii > 0 {
                    z_bind.push_str(", ");
                }
                z_bind.push('?');
            }
            self.recover_prepare(&out, &format!("INSERT INTO {z_tab} VALUES({z_bind})"))
        } else {
            let mut z_sep = "";
            for _ in 0..n_total {
                z_bind.push_str(z_sep);
                z_bind.push_str("quote(?)");
                z_sep = "|| ', ' ||";
            }
            self.recover_prepare(&out, &format!("SELECT 'INSERT INTO {z_tab} VALUES(' || {z_bind} || ')'"))
        }
    }

    /// `recoverLostAndFoundFindRoot()`: input database page iPg contains data that will be
    /// written to the lost-and-found table of the output database. This function attempts to
    /// identify the root page of the tree that page iPg belonged to. If successful, it sets
    /// `*pi_root` to the page number of the root page and returns SQLITE_OK. Otherwise, if an
    /// error occurs, an SQLite error code is returned and the final value of `*pi_root`
    /// undefined.
    fn recover_lost_and_found_find_root(&mut self, i_pg: i64, pi_root: &mut i64) -> i32 {
        if self.laf.p_find_root.is_none() {
            let out = self.db_out.as_ref().map(Connection::share_handle);
            self.laf.p_find_root = out.as_ref().and_then(|out| {
                self.recover_prepare(
                    out,
                    "WITH RECURSIVE p(pgno) AS ( SELECT ? UNION SELECT parent FROM recovery.map AS m, p WHERE m.pgno=p.pgno )  SELECT p.pgno FROM p, recovery.map m WHERE m.pgno=p.pgno  AND m.parent IS NULL",
                )
            });
        }
        if self.err_code() == SQLITE_OK
            && let Some(mut st) = self.laf.p_find_root.take()
        {
            let _ = st.bind(1, Value::Integer(i_pg));
            if let Ok(StepResult::Row(row)) = st.step() {
                *pi_root = col_i64(row.values(), 0);
            } else {
                *pi_root = i_pg;
            }
            self.recover_reset(&mut st);
            self.laf.p_find_root = Some(st);
        }
        self.err_code()
    }

    /// `recoverLostAndFoundOnePage()`: recover data from page iPage of the input database and
    /// write it to the lost-and-found table in the output database.
    fn recover_lost_and_found_one_page(&mut self, cb: &mut dyn FnMut(&str) -> i32, i_page: i64) {
        let mut n_val: i32 = -1;
        let mut i_prev_cell: i32 = 0;
        let mut i_root: i64 = 0;
        let mut b_have_rowid = false;
        let mut i_rowid: i64 = 0;

        if self.recover_lost_and_found_find_root(i_page, &mut i_root) != 0 {
            return;
        }
        let Some(mut p_page_data) = self.laf.p_page_data.take() else { return };
        let Some(mut p_insert) = self.laf.p_insert.take() else {
            self.laf.p_page_data = Some(p_page_data);
            return;
        };
        let mut ap_val = std::mem::take(&mut self.laf.ap_val);
        let _ = p_page_data.bind(1, Value::Integer(i_page));
        while self.err_code() == SQLITE_OK
            && let Ok(StepResult::Row(row)) = p_page_data.step()
        {
            let row = row.into_values();
            let i_cell = col_i64(&row, 0) as i32;
            let i_field = col_i64(&row, 1) as i32;

            if i_prev_cell != i_cell && n_val >= 0 {
                // Insert the new row
                let _ = p_insert.bind(1, Value::Integer(i_root)); // rootpgno
                let _ = p_insert.bind(2, Value::Integer(i_page)); // pgno
                let _ = p_insert.bind(3, Value::Integer(i64::from(n_val))); // nfield
                if b_have_rowid {
                    let _ = p_insert.bind(4, Value::Integer(i_rowid)); // id
                }
                for ii in 0..n_val {
                    let v = ap_val[ii as usize].clone().unwrap_or(Value::Null);
                    self.recover_bind_value(&mut p_insert, 5 + ii, &v);
                }
                if let Ok(StepResult::Row(r)) = p_insert.step() {
                    let z = col_text(r.values(), 0).unwrap_or_default();
                    self.recover_sql_callback(cb, &z);
                }
                self.recover_reset(&mut p_insert);

                // Discard the accumulated row data
                for ii in 0..n_val {
                    ap_val[ii as usize] = None;
                }
                let _ = p_insert.clear_bindings();
                b_have_rowid = false;
                n_val = -1;
            }

            if i_cell < 0 {
                break;
            }

            if i_field < 0 {
                debug_assert!(n_val == -1);
                i_rowid = col_i64(&row, 2);
                b_have_rowid = true;
                n_val = 0;
            } else if i_field < self.laf.n_max_field {
                let p_val = row.get(2).cloned().unwrap_or(Value::Null);
                ap_val[i_field as usize] = Some(p_val);
                debug_assert!(i_field == n_val || (n_val == -1 && i_field == 0));
                n_val = i_field + 1;
            }

            i_prev_cell = i_cell;
        }
        self.recover_reset(&mut p_page_data);

        for ii in 0..n_val {
            if let Some(slot) = ap_val.get_mut(ii as usize) {
                *slot = None;
            }
        }
        self.laf.ap_val = ap_val;
        self.laf.p_page_data = Some(p_page_data);
        self.laf.p_insert = Some(p_insert);
    }

    /// `recoverLostAndFound3Step()`: perform one step (sqlite3_recover_step()) of work for the
    /// connection passed as the only argument, which is guaranteed to be in
    /// RECOVER_STATE_LOSTANDFOUND3 state - during which the lost-and-found table of the output
    /// database is populated with recovered data that can not be assigned to any recovered
    /// schema object.
    fn recover_lost_and_found3_step(&mut self, cb: &mut dyn FnMut(&str) -> i32) -> i32 {
        if self.err_code() == SQLITE_OK {
            if self.laf.p_insert.is_none() {
                return SQLITE_DONE;
            }
            if self.err_code() == SQLITE_OK {
                let Some(mut st) = self.laf.p_all_page.take() else { return SQLITE_DONE };
                let res = st.step();
                match res {
                    Ok(StepResult::Row(row)) => {
                        let i_page = col_i64(row.values(), 0);
                        self.laf.p_all_page = Some(st);
                        let used = lock(&self.laf_used).as_ref().map_or(1, |b| b.query(i_page));
                        if used == 0 {
                            self.recover_lost_and_found_one_page(cb, i_page);
                        }
                    }
                    _ => {
                        self.recover_reset(&mut st);
                        self.laf.p_all_page = Some(st);
                        return SQLITE_DONE;
                    }
                }
            }
        }
        SQLITE_OK
    }

    /// `recoverLostAndFound3Init()`: initialize resources required in
    /// RECOVER_STATE_LOSTANDFOUND3 state - during which the lost-and-found table of the output
    /// database is populated with recovered data that can not be assigned to any recovered
    /// schema object.
    fn recover_lost_and_found3_init(&mut self, cb: &mut dyn FnMut(&str) -> i32) {
        if self.laf.n_max_field > 0 {
            let n_max_field = self.laf.n_max_field;
            let z_tab = self.recover_lost_and_found_create(cb, n_max_field);
            self.laf.p_insert = self.recover_lost_and_found_insert(z_tab.as_deref(), n_max_field);

            let out = self.db_out.as_ref().map(Connection::share_handle);
            let n_pg = self.laf.n_pg;
            self.laf.p_all_page = out.as_ref().and_then(|out| {
                self.recover_prepare(
                    out,
                    &format!(
                        "WITH RECURSIVE seq(ii) AS ( SELECT 1 UNION ALL SELECT ii+1 FROM seq WHERE ii<{n_pg} ) SELECT ii FROM seq"
                    ),
                )
            });
            self.laf.p_page_data = out.as_ref().and_then(|out| {
                self.recover_prepare(
                    out,
                    "SELECT cell, field, value  FROM sqlite_dbdata('getpage()') d WHERE d.pgno=?  UNION ALL  SELECT -1, -1, -1",
                )
            });

            self.laf.ap_val = vec![None; self.laf.n_max_field as usize];
        }
    }

    /// `recoverWriteDataInit()`: initialize resources required in RECOVER_STATE_WRITING state
    /// - during which tables recovered from the schema of the input database are populated
    /// with recovered data.
    fn recover_write_data_init(&mut self) -> i32 {
        // Figure out the maximum number of fields for any table in the schema
        debug_assert!(self.w1.n_max == 0);
        let mut n_max = 0;
        for p_tbl in self.tbl_list.iter().rev() {
            if p_tbl.n_field > n_max {
                n_max = p_tbl.n_field;
            }
        }
        self.w1.n_max = n_max;

        // Allocate an array of (sqlite3_value*) in which to accumulate the values that will be
        // written to the output database in a single row.
        self.w1.ap_val = vec![None; (self.w1.n_max + 1) as usize];

        // Prepare the SELECT to loop through schema tables (pTbls) and the SELECT to loop
        // through cells that appear to belong to a single table (pSel).
        let out = self.db_out.as_ref().map(Connection::share_handle);
        self.w1.p_tbls = out.as_ref().and_then(|out| {
            self.recover_prepare(
                out,
                "SELECT rootpage FROM recovery.schema  WHERE type='table' AND (sql NOT LIKE 'create virtual%') ORDER BY (tbl_name='sqlite_sequence') ASC",
            )
        });
        self.w1.p_sel = out.as_ref().and_then(|out| {
            self.recover_prepare(
                out,
                "WITH RECURSIVE pages(page) AS ( SELECT ?1 UNION SELECT child FROM sqlite_dbptr('getpage()'), pages  WHERE pgno=page )  SELECT page, cell, field, value  FROM sqlite_dbdata('getpage()') d, pages p WHERE p.page=d.pgno  UNION ALL  SELECT 0, 0, 0, 0",
            )
        });

        self.err_code()
    }

    /// `recoverWriteDataCleanup()`: clean up resources allocated by recoverWriteDataInit()
    /// (stuff in sqlite3_recover.w1).
    fn recover_write_data_cleanup(&mut self) {
        let p_insert = self.w1.p_insert.take();
        self.recover_finalize(p_insert);
        let p_tbls = self.w1.p_tbls.take();
        self.recover_finalize(p_tbls);
        let p_sel = self.w1.p_sel.take();
        self.recover_finalize(p_sel);
        self.w1 = RecoverStateW1::default();
    }

    /// `recoverWriteDataStep()`: perform one step (sqlite3_recover_step()) of work for the
    /// connection passed as the only argument, which is guaranteed to be in
    /// RECOVER_STATE_WRITING state - during which tables recovered from the schema of the
    /// input database are populated with recovered data.
    fn recover_write_data_step(&mut self, cb: &mut dyn FnMut(&str) -> i32) -> i32 {
        if self.err_code() == SQLITE_OK && self.w1.p_tab.is_none() {
            let step = self.w1.p_tbls.as_mut().map(Statement::step);
            if let Some(Ok(StepResult::Row(row))) = step {
                let i_root = col_i64(row.values(), 0);
                self.w1.p_tab = self.recover_find_table(i_root as u32);

                let p_insert = self.w1.p_insert.take();
                self.recover_finalize(p_insert);

                // If this table is unknown, return early. The caller will invoke this function
                // again and it will move on to the next table.
                let Some(i_tab) = self.w1.p_tab else { return self.err_code() };

                // If this is the sqlite_sequence table, delete any rows added by earlier INSERT
                // statements on tables with AUTOINCREMENT primary keys before recovering its
                // contents. The p1->pTbls SELECT statement is rigged to deliver
                // "sqlite_sequence" last of all, so we don't worry about it being modified
                // after it is recovered.
                if self.tbl_list[i_tab].z_tab.eq_ignore_ascii_case("sqlite_sequence") {
                    self.recover_exec(self.db_out.as_ref(), "DELETE FROM sqlite_sequence");
                    self.recover_sql_callback(cb, "DELETE FROM sqlite_sequence");
                }

                // Bind the root page of this table within the original database to SELECT
                // statement p1->pSel. The SELECT statement will then iterate through cells that
                // look like they belong to table pTab.
                if let Some(sel) = self.w1.p_sel.as_mut() {
                    let _ = sel.bind(1, Value::Integer(i_root));
                }

                self.w1.n_val = 0;
                self.w1.b_have_rowid = false;
                self.w1.i_prev_page = -1;
                self.w1.i_prev_cell = -1;
            } else {
                return SQLITE_DONE;
            }
        }
        debug_assert!(self.err_code() != SQLITE_OK || self.w1.p_tab.is_some());

        let sel_row = if self.err_code() == SQLITE_OK {
            match self.w1.p_sel.as_mut().map(Statement::step) {
                Some(Ok(StepResult::Row(row))) => Some(row.into_values()),
                _ => None,
            }
        } else {
            None
        };
        if let Some(row) = sel_row {
            let i_tab = self.w1.p_tab.expect("table");

            let i_page = col_i64(&row, 0);
            let i_cell = col_int(&row, 1);
            let i_field = col_int(&row, 2);
            let p_val = row.get(3).cloned().unwrap_or(Value::Null);
            let b_new_cell = self.w1.i_prev_page != i_page || self.w1.i_prev_cell != i_cell;

            debug_assert!(!b_new_cell || (i_field == -1 || i_field == 0));
            debug_assert!(b_new_cell || i_field == self.w1.n_val || self.w1.n_val == self.tbl_list[i_tab].n_field);

            if b_new_cell {
                if self.w1.n_val >= 0 {
                    if self.w1.p_insert.is_none() || self.w1.n_val != self.w1.n_insert {
                        let p_insert = self.w1.p_insert.take();
                        self.recover_finalize(p_insert);
                        let n_val = self.w1.n_val;
                        self.w1.p_insert = self.recover_insert_stmt(&self.tbl_list[i_tab], n_val);
                        self.w1.n_insert = n_val;
                    }
                    if self.w1.n_val > 0 {
                        // (pInsert is NULL only when an error is pending, which stops here)
                        if let Some(mut p_insert) = self.w1.p_insert.take() {
                            let p_tab = self.tbl_list[i_tab].clone();
                            for ii in 0..p_tab.n_col {
                                let p_col = &p_tab.a_col[ii as usize];
                                let i_bind = p_col.i_bind;
                                if i_bind > 0 {
                                    if p_col.b_ipk {
                                        let _ = p_insert.bind(i_bind as usize, Value::Integer(self.w1.i_rowid));
                                    } else if p_col.i_field < self.w1.n_val {
                                        let v = self.w1.ap_val[p_col.i_field as usize].clone().unwrap_or(Value::Null);
                                        self.recover_bind_value(&mut p_insert, i_bind, &v);
                                    }
                                }
                            }
                            if self.b_recover_rowid && p_tab.i_rowid_bind > 0 && self.w1.b_have_rowid {
                                let _ = p_insert.bind(p_tab.i_rowid_bind as usize, Value::Integer(self.w1.i_rowid));
                            }
                            if let Ok(StepResult::Row(r)) = p_insert.step() {
                                let z = col_text(r.values(), 0).unwrap_or_default();
                                self.recover_sql_callback(cb, &z);
                            }
                            self.recover_reset(&mut p_insert);
                            let _ = p_insert.clear_bindings();
                            self.w1.p_insert = Some(p_insert);
                        }
                    }
                }

                for ii in 0..self.w1.n_val {
                    self.w1.ap_val[ii as usize] = None;
                }
                self.w1.n_val = -1;
                self.w1.b_have_rowid = false;
            }

            if i_page != 0 {
                let n_field = self.tbl_list[i_tab].n_field;
                if i_field < 0 {
                    self.w1.i_rowid = col_i64(&row, 3);
                    debug_assert!(self.w1.n_val == -1);
                    self.w1.n_val = 0;
                    self.w1.b_have_rowid = true;
                } else if i_field < n_field {
                    debug_assert!(self.w1.ap_val[i_field as usize].is_none());
                    self.w1.ap_val[i_field as usize] = Some(p_val);
                    self.w1.n_val = i_field + 1;
                } else if n_field == 0 {
                    self.w1.n_val = n_field;
                }
                self.w1.i_prev_cell = i_cell;
                self.w1.i_prev_page = i_page;
            }
        } else {
            if let Some(mut sel) = self.w1.p_sel.take() {
                self.recover_reset(&mut sel);
                self.w1.p_sel = Some(sel);
            }
            self.w1.p_tab = None;
        }

        self.err_code()
    }

    /// `recoverLostAndFound1Init()`: initialize resources required by sqlite3_recover_step()
    /// in RECOVER_STATE_LOSTANDFOUND1 state - during which the set of pages not already
    /// allocated to a recovered schema element is determined.
    fn recover_lost_and_found1_init(&mut self) {
        debug_assert!(lock(&self.laf_used).is_none());
        self.laf.n_pg = self.recover_page_count();
        *lock(&self.laf_used) = (self.err_code() == SQLITE_OK).then(|| RecoverBitmap::alloc(self.laf.n_pg));

        // Prepare a statement to iterate through all pages that are part of any tree in the
        // recoverable part of the input database schema to the bitmap. And, if
        // !p->bFreelistCorrupt, add all pages that appear to be part of the freelist.
        let out = self.db_out.as_ref().map(Connection::share_handle);
        let mut p_stmt = out.as_ref().and_then(|out| {
            self.recover_prepare(
                out,
                "WITH trunk(pgno) AS ( SELECT read_i32(getpage(1), 8) AS x WHERE x>0 UNION SELECT read_i32(getpage(trunk.pgno), 0) AS x FROM trunk WHERE x>0 ), trunkdata(pgno, data) AS ( SELECT pgno, getpage(pgno) FROM trunk ), freelist(data, n, freepgno) AS ( SELECT data, min(16384, read_i32(data, 1)-1), pgno FROM trunkdata UNION ALL SELECT data, n-1, read_i32(data, 2+n) FROM freelist WHERE n>=0 ),  roots(r) AS ( SELECT 1 UNION ALL SELECT rootpage FROM recovery.schema WHERE rootpage>0 ), used(page) AS ( SELECT r FROM roots UNION SELECT child FROM sqlite_dbptr('getpage()'), used  WHERE pgno=page )  SELECT page FROM used UNION ALL  SELECT freepgno FROM freelist WHERE NOT ?",
            )
        });
        if let Some(st) = p_stmt.as_mut() {
            let _ = st.bind(1, Value::Integer(i64::from(self.b_freelist_corrupt)));
        }
        self.laf.p_used_pages = p_stmt;
    }

    /// `recoverLostAndFound1Step()`: perform one step (sqlite3_recover_step()) of work for the
    /// connection passed as the only argument, which is guaranteed to be in
    /// RECOVER_STATE_LOSTANDFOUND1 state - during which the set of pages not already allocated
    /// to a recovered schema element is determined.
    fn recover_lost_and_found1_step(&mut self) -> i32 {
        let mut rc = self.err_code();
        if rc == SQLITE_OK {
            let res = match self.laf.p_used_pages.as_mut() {
                Some(st) => st.step(),
                None => Ok(StepResult::Done),
            };
            match res {
                Ok(StepResult::Row(row)) => {
                    let i_pg = col_i64(row.values(), 0);
                    if let Some(b) = lock(&self.laf_used).as_mut() {
                        b.set(i_pg);
                    }
                    rc = SQLITE_OK;
                }
                other => {
                    rc = match other {
                        Err(e) => err_code_of(&e),
                        _ => SQLITE_DONE,
                    };
                    let st = self.laf.p_used_pages.take();
                    self.recover_finalize(st);
                }
            }
        }
        rc
    }

    /// `recoverLostAndFound2Init()`: initialize resources required by
    /// RECOVER_STATE_LOSTANDFOUND2 state - during which the pages identified in
    /// RECOVER_STATE_LOSTANDFOUND1 are sorted into sets that likely belonged to the same
    /// database tree.
    fn recover_lost_and_found2_init(&mut self) {
        debug_assert!(self.laf.p_all_and_parent.is_none());
        debug_assert!(self.laf.p_map_insert.is_none());
        debug_assert!(self.laf.p_max_field.is_none());
        debug_assert!(self.laf.n_max_field == 0);

        let out = self.db_out.as_ref().map(Connection::share_handle);
        self.laf.p_map_insert = out.as_ref().and_then(|out| {
            self.recover_prepare(out, "INSERT OR IGNORE INTO recovery.map(pgno, parent) VALUES(?, ?)")
        });
        let n_pg = self.laf.n_pg;
        self.laf.p_all_and_parent = out.as_ref().and_then(|out| {
            self.recover_prepare(
                out,
                &format!(
                    "WITH RECURSIVE seq(ii) AS ( SELECT 1 UNION ALL SELECT ii+1 FROM seq WHERE ii<{n_pg} ) SELECT pgno, child FROM sqlite_dbptr('getpage()')  UNION ALL  SELECT NULL, ii FROM seq"
                ),
            )
        });
        self.laf.p_max_field = out.as_ref().and_then(|out| {
            self.recover_prepare(out, "SELECT max(field)+1 FROM sqlite_dbdata('getpage') WHERE pgno = ?")
        });
    }

    /// `recoverLostAndFound2Step()`: perform one step (sqlite3_recover_step()) of work for the
    /// connection passed as the only argument, which is guaranteed to be in
    /// RECOVER_STATE_LOSTANDFOUND2 state - during which the pages identified in
    /// RECOVER_STATE_LOSTANDFOUND1 are sorted into sets that likely belonged to the same
    /// database tree.
    fn recover_lost_and_found2_step(&mut self) -> i32 {
        if self.err_code() == SQLITE_OK {
            let res = match self.laf.p_all_and_parent.as_mut() {
                Some(st) => st.step(),
                None => Ok(StepResult::Done),
            };
            if let Ok(StepResult::Row(row)) = res {
                let row = row.into_values();
                let i_child = i64::from(col_int(&row, 1));
                let used = lock(&self.laf_used).as_ref().map_or(1, |b| b.query(i_child));
                if used == 0 {
                    if let Some(mut mi) = self.laf.p_map_insert.take() {
                        let _ = mi.bind(1, Value::Integer(i_child));
                        let _ = mi.bind(2, row.first().cloned().unwrap_or(Value::Null));
                        let _ = mi.step();
                        self.recover_reset(&mut mi);
                        self.laf.p_map_insert = Some(mi);
                    }
                    if let Some(mut mf) = self.laf.p_max_field.take() {
                        let _ = mf.bind(1, Value::Integer(i_child));
                        if let Ok(StepResult::Row(r)) = mf.step() {
                            let n_max = col_int(r.values(), 0);
                            if n_max > self.laf.n_max_field {
                                self.laf.n_max_field = n_max;
                            }
                        }
                        self.recover_reset(&mut mf);
                        self.laf.p_max_field = Some(mf);
                    }
                }
            } else {
                let st = self.laf.p_all_and_parent.take();
                self.recover_finalize(st);
                return SQLITE_DONE;
            }
        }
        self.err_code()
    }

    /// `recoverLostAndFoundCleanup()`: free all resources allocated as part of
    /// sqlite3_recover_step() calls in one of the RECOVER_STATE_LOSTANDFOUND[123] states.
    fn recover_lost_and_found_cleanup(&mut self) {
        *lock(&self.laf_used) = None;
        // (sqlite3_finalize() of each: no error is recorded)
        self.laf.p_used_pages = None;
        self.laf.p_all_and_parent = None;
        self.laf.p_map_insert = None;
        self.laf.p_max_field = None;
        self.laf.p_find_root = None;
        self.laf.p_insert = None;
        self.laf.p_all_page = None;
        self.laf.p_page_data = None;
        self.laf.ap_val = Vec::new();
    }

    /// `recoverFinalCleanup()`: free all resources allocated as part of sqlite3_recover_step()
    /// calls.
    fn recover_final_cleanup(&mut self) {
        self.recover_write_data_cleanup();
        self.recover_lost_and_found_cleanup();

        self.tbl_list.clear();
        *lock(&self.p_get_page) = None;
        let _ = self.db_in.file_control_reset_cache(Some(&self.z_db));

        // sqlite3_close(p->dbOut): the user functions registered on it, which hold handles
        // to the input database, go with it.
        self.db_out = None;
    }

    /// `recoverInstallWrapper()`: install the VFS wrapper around the file-descriptor open on
    /// the input database for recover handle p.
    fn recover_install_wrapper(&self) {
        let p = Arc::clone(&self.page1);
        let err = Arc::clone(&self.err);
        let _ = self.db_in.file_control_wrap_file(Some(&self.z_db), move |inner| {
            Box::new(RecoverFile { inner: Some(inner), p, err })
        });
    }

    /// `recoverUninstallWrapper()`: uninstall the VFS wrapper that was installed around the
    /// file-descriptor open on the input database for recover handle p.
    fn recover_uninstall_wrapper(&self) {
        let _ = self.db_in.file_control_unwrap_file(Some(&self.z_db));
    }

    /// `recoverStep()`: this function does the work of a single sqlite3_recover_step() call.
    /// It is guaranteed that the handle is not in an error state when this function is called.
    fn recover_step(&mut self, cb: &mut dyn FnMut(&str) -> i32) {
        debug_assert!(self.err_code() == SQLITE_OK);
        match self.e_state {
            RECOVER_STATE_INIT => {
                let mut b_use_wrapper: i32 = 1;
                // This is the very first call to sqlite3_recover_step() on this object.
                self.recover_sql_callback(cb, "BEGIN");
                self.recover_sql_callback(cb, "PRAGMA writable_schema = on");
                self.recover_sql_callback(cb, "PRAGMA foreign_keys = off");

                // Open the output database. And register required virtual tables and user
                // functions with the new handle.
                self.recover_open_output();

                // Attempt to open a transaction and read page 1 of the input database. Two
                // attempts may be made - one with a wrapper installed to ensure that the
                // database header is sane, and then if that attempt returns SQLITE_NOTADB, then
                // again with no wrapper. The second attempt is required for encrypted
                // databases.
                if self.err_code() == SQLITE_OK {
                    loop {
                        self.set_err_code(SQLITE_OK);
                        if b_use_wrapper != 0 {
                            self.recover_install_wrapper();
                        }

                        // Open a transaction on the input database.
                        let _ = self.db_in.file_control_reset_cache(Some(&self.z_db));
                        let db_in = self.db_in.share_handle();
                        self.recover_exec(Some(&db_in), "PRAGMA writable_schema = on");
                        self.recover_exec(Some(&db_in), "BEGIN");
                        if self.err_code() == SQLITE_OK {
                            self.b_close_transaction = true;
                        }
                        self.recover_exec(Some(&db_in), "SELECT 1 FROM sqlite_schema");
                        self.recover_transfer_settings(cb);
                        self.recover_open_recovery();
                        self.recover_cache_schema();

                        if b_use_wrapper != 0 {
                            self.recover_uninstall_wrapper();
                        }

                        // while( p->errCode==SQLITE_NOTADB && (bUseWrapper--) && SQLITE_OK==
                        // recoverOneStmt(p->dbIn, "ROLLBACK", 0) )
                        let again = self.err_code() == SQLITE_NOTADB && {
                            let was = b_use_wrapper;
                            b_use_wrapper -= 1;
                            was != 0
                        } && SQLITE_OK == Self::recover_one_stmt(&self.db_in, Some("ROLLBACK")).0;
                        if !again {
                            break;
                        }
                    }
                }

                let out = self.db_out.as_ref().map(Connection::share_handle);
                self.recover_exec(out.as_ref(), "BEGIN");
                self.recover_write_schema1(cb);
                self.e_state = RECOVER_STATE_WRITING;
            }

            RECOVER_STATE_WRITING => {
                if self.w1.p_tbls.is_none() {
                    self.recover_write_data_init();
                }
                if SQLITE_DONE == self.recover_write_data_step(cb) {
                    self.recover_write_data_cleanup();
                    if self.z_lost_and_found.is_some() {
                        self.e_state = RECOVER_STATE_LOSTANDFOUND1;
                    } else {
                        self.e_state = RECOVER_STATE_SCHEMA2;
                    }
                }
            }

            RECOVER_STATE_LOSTANDFOUND1 => {
                if lock(&self.laf_used).is_none() {
                    self.recover_lost_and_found1_init();
                }
                if SQLITE_DONE == self.recover_lost_and_found1_step() {
                    self.e_state = RECOVER_STATE_LOSTANDFOUND2;
                }
            }
            RECOVER_STATE_LOSTANDFOUND2 => {
                if self.laf.p_all_and_parent.is_none() {
                    self.recover_lost_and_found2_init();
                }
                if SQLITE_DONE == self.recover_lost_and_found2_step() {
                    self.e_state = RECOVER_STATE_LOSTANDFOUND3;
                }
            }

            RECOVER_STATE_LOSTANDFOUND3 => {
                if self.laf.p_insert.is_none() {
                    self.recover_lost_and_found3_init(cb);
                }
                if SQLITE_DONE == self.recover_lost_and_found3_step(cb) {
                    self.e_state = RECOVER_STATE_SCHEMA2;
                }
            }

            RECOVER_STATE_SCHEMA2 => {
                self.recover_write_schema2(cb);
                self.e_state = RECOVER_STATE_DONE;

                // If no error has occurred, commit the write transaction on the output
                // database. Regardless of whether or not an error has occurred, make an
                // attempt to end the read transaction on the input database.
                let out = self.db_out.as_ref().map(Connection::share_handle);
                self.recover_exec(out.as_ref(), "COMMIT");
                let rc = Self::recover_one_stmt(&self.db_in, Some("END")).0;
                if self.err_code() == SQLITE_OK {
                    self.set_err_code(rc);
                }

                self.recover_sql_callback(cb, "PRAGMA writable_schema = off");
                self.recover_sql_callback(cb, "COMMIT");
                self.e_state = RECOVER_STATE_DONE;
                self.recover_final_cleanup();
            }

            _ => {
                // RECOVER_STATE_DONE: no-op
            }
        }
    }

    /// `sqlite3_recover_errmsg()`: return the handle error message, if any.
    #[must_use]
    pub fn errmsg(&self) -> Option<String> {
        let e = lock(&self.err);
        if e.err_code != SQLITE_NOMEM { e.z_err_msg.clone() } else { Some("out of memory".to_owned()) }
    }

    /// `sqlite3_recover_errcode()`: return the handle error code.
    #[must_use]
    pub fn errcode(&self) -> i32 {
        self.err_code()
    }

    /// `sqlite3_recover_config()`: configure the handle.
    pub fn config(&mut self, op: &RecoverConfig) -> i32 {
        let mut rc = SQLITE_OK;
        if self.e_state != RECOVER_STATE_INIT {
            rc = SQLITE_MISUSE;
        } else {
            match op {
                RecoverConfig::StateDb(z) => {
                    // This undocumented magic configuration option is used to set the name of
                    // the auxiliary database that is ATTACH-ed to the database connection and
                    // used to hold state information during the recovery process. This option
                    // is for debugging use only and is subject to change or removal at any
                    // time.
                    self.z_state_db = Some(z.clone());
                }
                RecoverConfig::LostAndFound(z) => {
                    self.z_lost_and_found = z.clone();
                }
                RecoverConfig::FreelistCorrupt(b) => self.b_freelist_corrupt = *b,
                RecoverConfig::Rowids(b) => self.b_recover_rowid = *b,
                RecoverConfig::SlowIndexes(b) => self.b_slow_indexes = *b,
                RecoverConfig::Unknown(_) => rc = SQLITE_NOTFOUND,
            }
        }
        rc
    }

    /// `sqlite3_recover_step()`: do a unit of work towards the recovery job. Return SQLITE_OK
    /// if no error has occurred but database recovery is not finished, SQLITE_DONE if database
    /// recovery has been successfully completed, or an SQLite error code if an error has
    /// occurred. `cb` is the SQL callback of a handle created by [`Self::init_sql`].
    pub fn step(&mut self, cb: &mut dyn FnMut(&str) -> i32) -> i32 {
        if self.b_in_sql {
            return SQLITE_MISUSE;
        }
        if self.err_code() == SQLITE_OK {
            self.recover_step(cb);
        }
        if self.e_state == RECOVER_STATE_DONE && self.err_code() == SQLITE_OK {
            return SQLITE_DONE;
        }
        self.err_code()
    }

    /// `sqlite3_recover_run()`: do the configured recovery operation. Return SQLITE_OK if
    /// successful, or else an SQLite error code.
    pub fn run(&mut self, cb: &mut dyn FnMut(&str) -> i32) -> i32 {
        if self.b_in_sql {
            return SQLITE_MISUSE;
        }
        while SQLITE_OK == self.step(cb) {}
        self.errcode()
    }

    /// `sqlite3_recover_finish()`: free all resources associated with the recover handle. A
    /// copy of the value returned by the first call made to sqlite3_recover_run() on this
    /// handle is returned, or SQLITE_OK if sqlite3_recover_run() has not been called on this
    /// handle.
    pub fn finish(mut self) -> i32 {
        if self.b_in_sql {
            return SQLITE_MISUSE;
        }
        self.recover_final_cleanup();
        if self.b_close_transaction && !self.db_in.is_autocommit() {
            let rc = Self::recover_one_stmt(&self.db_in, Some("END")).0;
            if self.err_code() == SQLITE_OK {
                self.set_err_code(rc);
            }
        }
        self.err_code()
    }

    /// True while the callback of a step is running (`p->bInSql`).
    #[must_use]
    pub fn in_sql(&self) -> bool {
        self.b_in_sql
    }
}

/// `recoverPageCount()` on the shared parts of a handle.
fn recover_page_count(err: &Shared<ErrState>, db_in: &Connection, z_db: &str) -> i64 {
    let mut n_pg: i64 = 0;
    if lock(err).err_code == SQLITE_OK {
        let mut p_stmt = match db_in.prepare(&format!("PRAGMA {}.page_count", qlit(Some(z_db)))) {
            Ok(s) => Some(s),
            Err(e) => {
                let mut g = lock(err);
                g.z_err_msg = Some(err_msg_of(&e));
                g.err_code = err_code_of(&e);
                None
            }
        };
        if let Some(st) = p_stmt.as_mut()
            && let Ok(StepResult::Row(row)) = st.step()
        {
            n_pg = col_i64(row.values(), 0);
        }
        if let Some(st) = p_stmt
            && let Err(e) = st.finalize()
        {
            let mut g = lock(err);
            if g.err_code == SQLITE_OK {
                g.z_err_msg = Some(err_msg_of(&e));
                g.err_code = err_code_of(&e);
            }
        }
    }
    n_pg
}

/// `recoverGetPage()`: the implementation of a user-defined SQL function invoked by the
/// sqlite_dbdata and sqlite_dbptr virtual table modules to access pages of the database being
/// recovered.
///
/// This function always takes a single integer argument. If the argument is zero, then the
/// value returned is the number of pages in the db being recovered. If the argument is greater
/// than zero, it is a page number. The value returned in this case is an SQL blob containing
/// the data for the identified page of the db being recovered. e.g.
///
/// `SELECT getpage(0);       -- return number of pages in db`
/// `SELECT getpage(4);       -- return page 4 of db as a blob of data`
fn recover_get_page(
    err: &Shared<ErrState>,
    page1: &Shared<Page1State>,
    p_get_page: &Shared<Option<Statement>>,
    db_in: &Connection,
    z_db: &str,
    args: &[RuntimeValue],
) -> Result<RuntimeValue> {
    let pgno = args[0].value.to_integer_lossy();
    let mut result = Value::Null;

    if pgno == 0 {
        let n_pg = recover_page_count(err, db_in, z_db);
        return Ok(RuntimeValue::plain(Value::Integer(n_pg)));
    }
    {
        let mut g = lock(p_get_page);
        let have = if g.is_none() {
            // pStmt = p->pGetPage = recoverPreparePrintf(p, p->dbIn,
            //     "SELECT data FROM sqlite_dbpage(%Q) WHERE pgno=?", p->zDb);
            if lock(err).err_code == SQLITE_OK {
                match db_in.prepare(&format!("SELECT data FROM sqlite_dbpage({}) WHERE pgno=?", qlit(Some(z_db)))) {
                    Ok(s) => *g = Some(s),
                    Err(e) => {
                        let mut ge = lock(err);
                        ge.z_err_msg = Some(err_msg_of(&e));
                        ge.err_code = err_code_of(&e);
                    }
                }
            }
            g.is_some()
        } else {
            lock(err).err_code == SQLITE_OK
        };

        if have && let Some(st) = g.as_mut() {
            let _ = st.bind(1, Value::Integer(pgno));
            if let Ok(StepResult::Row(row)) = st.step() {
                debug_assert!(lock(err).err_code == SQLITE_OK);
                let mut a_pg = value_blob(row.get(0).unwrap_or(&Value::Null));
                let n_pg = a_pg.len() as i32;
                let p1 = lock(page1);
                if pgno == 1
                    && n_pg == p1.pgsz
                    && p1.p_page1_cache.as_deref() == Some(a_pg.as_slice())
                    && let Some(disk) = &p1.p_page1_disk
                {
                    a_pg = disk.clone();
                }
                let keep = (n_pg - p1.n_reserve).max(0) as usize;
                a_pg.truncate(keep);
                result = Value::Blob(a_pg);
            }
            // recoverReset(p, pStmt)
            if let Err(e) = st.reset()
                && err_code_of(&e) != SQLITE_CONSTRAINT
            {
                let mut ge = lock(err);
                if ge.err_code == SQLITE_OK {
                    ge.z_err_msg = Some(err_msg_of(&e));
                    ge.err_code = err_code_of(&e);
                }
            }
        }
    }

    let ge = lock(err);
    if ge.err_code != 0 {
        // sqlite3_result_error(pCtx, p->zErrMsg, -1) when there is a message, then
        // sqlite3_result_error_code(pCtx, p->errCode)
        let msg = ge.z_err_msg.clone().unwrap_or_else(|| ErrorCode::from_raw_primary(ge.err_code).as_str().to_owned());
        return Err(SqliteError::with_extended(ge.err_code, msg));
    }
    Ok(RuntimeValue::plain(result))
}
