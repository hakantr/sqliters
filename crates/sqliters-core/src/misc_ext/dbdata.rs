//! The `sqlite_dbdata` and `sqlite_dbptr` eponymous virtual tables (ext/recover/dbdata.c).
//!
//! `sqlite_dbdata` extracts the cells of the b-tree pages of a database (and the overflow
//! pages of their records) without going through the b-tree layer; `sqlite_dbptr` lists the
//! pointers between interior and child pages. Both read the pages through the
//! `sqlite_dbpage` virtual table (or, when the schema argument ends in `()`, through the SQL
//! function of that name), and neither reports corruption: they extract what they can.
//!
//! Names follow dbdata.c; the C function each item ports is named in its comment.

use sqliters_types::{
    ErrorCode, Result, SqliteError, VTabConfigOption, VTabConstraintOp, VTabHostContext,
    VTabIndexInfo, VTabRiskFlags, Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

/// `DBDATA_PADDING_BYTES`
const DBDATA_PADDING_BYTES: usize = 100;

const DBDATA_COLUMN_PGNO: usize = 0;
const DBDATA_COLUMN_CELL: usize = 1;
const DBDATA_COLUMN_FIELD: usize = 2;
const DBDATA_COLUMN_VALUE: usize = 3;
const DBDATA_COLUMN_SCHEMA: i32 = 4;
/// `DBDATA_SCHEMA`
const DBDATA_SCHEMA: &str = "CREATE TABLE x(  pgno INTEGER,  cell INTEGER,  field INTEGER,  value ANY,  schema TEXT HIDDEN)";

const DBPTR_COLUMN_PGNO: usize = 0;
const DBPTR_COLUMN_CHILD: usize = 1;
const DBPTR_COLUMN_SCHEMA: i32 = 2;
/// `DBPTR_SCHEMA`
const DBPTR_SCHEMA: &str = "CREATE TABLE x(  pgno INTEGER,  child INTEGER,  schema TEXT HIDDEN)";

/// `DBDATA_MX_CELL(pgsz)`: the maximum number of cells that may be present on a page.
fn dbdata_mx_cell(pgsz: i32) -> i32 {
    (pgsz - 8) / 6
}

/// `DBDATA_MX_FIELD`: the "hard-limit" on the number of fields in a record.
const DBDATA_MX_FIELD: i32 = 32676;

/// The `sqlite_dbdata` (`b_ptr` false) or `sqlite_dbptr` (`b_ptr` true) module
/// (`sqlite3DbdataRegister`: `sqlite3_create_module(db, "sqlite_dbdata", &dbdata_module, 0)`
/// and `(.., "sqlite_dbptr", &dbdata_module, (void*)1)`). `xCreate` is 0, so both are
/// eponymous-only.
#[derive(Debug, Clone)]
pub struct DbdataModule {
    b_ptr: bool,
    /// `DbdataTable.pStmt`: the statement a cursor gave back when it was reset, handed to the
    /// next cursor whatever schema that one reads (C keeps one `sqlite3_stmt`; here its SQL
    /// text). One for each module of a connection, as the eponymous table of C is one for each.
    stmt: StmtCache,
}

/// `DbdataTable.pStmt`
type StmtCache = std::sync::Arc<std::sync::Mutex<Option<String>>>;

impl DbdataModule {
    /// The `sqlite_dbdata` module.
    #[must_use]
    pub fn dbdata() -> Self {
        Self { b_ptr: false, stmt: StmtCache::default() }
    }

    /// The `sqlite_dbptr` module.
    #[must_use]
    pub fn dbptr() -> Self {
        Self { b_ptr: true, stmt: StmtCache::default() }
    }
}

/// `sqlite3_dbdata_init(db, 0, 0)`: registers `sqlite_dbdata` and `sqlite_dbptr` with `db`.
pub fn sqlite3_dbdata_init(db: &crate::Connection) -> Result<()> {
    db.register_module(std::sync::Arc::new(DbdataModule::dbdata()))?;
    db.register_module(std::sync::Arc::new(DbdataModule::dbptr()))
}

impl VirtualTableModule for DbdataModule {
    fn name(&self) -> &str {
        if self.b_ptr { "sqlite_dbptr" } else { "sqlite_dbdata" }
    }

    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::DirectOnly
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn is_eponymous_only(&self) -> bool {
        true
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(&self, _ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        Err(SqliteError::new(ErrorCode::Error, format!("no such module: {}", self.name())))
    }

    /// `dbdataConnect()`
    fn connect(&self, ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        let rc = ctx.declare_vtab(if self.b_ptr { DBPTR_SCHEMA } else { DBDATA_SCHEMA });
        let _ = ctx.set_vtab_config(VTabConfigOption::UsesAllSchemas);
        // These tables expose the raw content of the database pages of any attached database,
        // in the same way as sqlite_dbpage. And, like sqlite_dbpage, they may only be used from
        // top-level SQL, not from within triggers or views. Otherwise a view or trigger in the
        // schema of one database could be used to read the content of another.
        let _ = ctx.set_vtab_config(VTabConfigOption::DirectOnly);
        rc?;
        Ok(Box::new(DbdataTable { b_ptr: self.b_ptr, stmt: std::sync::Arc::clone(&self.stmt) }))
    }
}

/// `DbdataTable`
#[derive(Debug)]
struct DbdataTable {
    /// True for sqlite3_dbptr table
    b_ptr: bool,
    /// `pStmt`: for fetching database pages
    stmt: StmtCache,
}

impl VirtualTable for DbdataTable {
    /// `dbdataBestIndex()`: this function interprets two types of constraints,
    /// `schema=?` and `pgno=?`. If neither are present, idxNum is set to 0. If schema=? is
    /// present, the 0x01 bit in idxNum is set. If pgno=? is present, the 0x02 bit in idxNum is
    /// set. If both parameters are present, schema is in position 0 and pgno in position 1.
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let mut i_schema: i32 = -1;
        let mut i_pgno: i32 = -1;
        let col_schema = if self.b_ptr { DBPTR_COLUMN_SCHEMA } else { DBDATA_COLUMN_SCHEMA };

        for i in 0..info.constraints.len() {
            let p = &info.constraints[i];
            if p.op == VTabConstraintOp::Eq {
                if p.i_column == col_schema {
                    if !p.usable {
                        return Err(SqliteError::new(ErrorCode::Constraint, ErrorCode::Constraint.as_str()));
                    }
                    i_schema = i as i32;
                }
                if p.i_column == DBDATA_COLUMN_PGNO as i32 && p.usable {
                    i_pgno = i as i32;
                }
            }
        }

        if i_schema >= 0 {
            info.constraint_usage[i_schema as usize].argv_index = 1;
            info.constraint_usage[i_schema as usize].omit = true;
        }
        if i_pgno >= 0 {
            info.constraint_usage[i_pgno as usize].argv_index = 1 + usize::from(i_schema >= 0);
            info.constraint_usage[i_pgno as usize].omit = true;
            info.estimated_cost = 100.0;
            info.estimated_rows = 50;

            if !self.b_ptr && !info.order_by.is_empty() && !info.order_by[0].desc {
                let i_col = info.order_by[0].i_column;
                if info.order_by.len() == 1 {
                    info.order_by_consumed = i_col == 0 || i_col == 1;
                } else if info.order_by.len() == 2 && !info.order_by[1].desc && i_col == 0 {
                    info.order_by_consumed = info.order_by[1].i_column == 1;
                }
            }
        } else {
            info.estimated_cost = 100_000_000.0;
            info.estimated_rows = 1_000_000_000;
        }
        info.idx_num = i32::from(i_schema >= 0) | (if i_pgno >= 0 { 0x02 } else { 0x00 });
        Ok(())
    }

    /// `dbdataOpen()`
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(DbdataCursor::new(self.b_ptr, std::sync::Arc::clone(&self.stmt))))
    }
}

/// `get_uint16()`
fn get_uint16(a: &[u8]) -> u32 {
    (u32::from(a[0]) << 8) | u32::from(a[1])
}

/// `get_uint32()`
fn get_uint32(a: &[u8]) -> u32 {
    (u32::from(a[0]) << 24) | (u32::from(a[1]) << 16) | (u32::from(a[2]) << 8) | u32::from(a[3])
}

/// `dbdataGetVarint()`: read a varint. Put the value in `*p_val` and return the number of
/// bytes.
fn dbdata_get_varint(z: &[u8], p_val: &mut i64) -> i32 {
    let mut u: u64 = 0;
    for i in 0..8 {
        u = (u << 7).wrapping_add(u64::from(z[i] & 0x7f));
        if z[i] & 0x80 == 0 {
            *p_val = u as i64;
            return i as i32 + 1;
        }
    }
    u = (u << 8).wrapping_add(u64::from(z[8]));
    *p_val = u as i64;
    9
}

/// `dbdataGetVarintU32()`: like dbdataGetVarint(), but set the output to 0 if it is less than
/// 0 or greater than 0xFFFFFFFF. This can be used for all varints in an SQLite database
/// except for key values in intkey tables.
fn dbdata_get_varint_u32(z: &[u8], p_val: &mut i64) -> i32 {
    let mut val: i64 = 0;
    let n_ret = dbdata_get_varint(z, &mut val);
    if !(0..=0xFFFF_FFFF).contains(&val) {
        val = 0;
    }
    *p_val = val;
    n_ret
}

/// `dbdataValueBytes()`: the number of bytes of space used by an SQLite value of type eType.
fn dbdata_value_bytes(e_type: i32) -> i32 {
    match e_type {
        0 | 8 | 9 | 10 | 11 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 6,
        6 | 7 => 8,
        _ => {
            if e_type > 0 {
                return (e_type - 12) / 2;
            }
            0
        }
    }
}

/// A column value: the value and, for TEXT that is not valid UTF-8, the bytes
/// `sqlite3_result_text()` was given.
struct DbdataValue {
    value: Value,
    raw_text: Option<Vec<u8>>,
}

impl DbdataValue {
    fn plain(value: Value) -> Self {
        Self { value, raw_text: None }
    }

    fn null() -> Self {
        Self::plain(Value::Null)
    }

    /// `sqlite3_result_text(pCtx, z, n, SQLITE_TRANSIENT)` of bytes in the database encoding
    /// of the connection (UTF-8): the bytes are not checked.
    fn text8(bytes: &[u8]) -> Self {
        match std::str::from_utf8(bytes) {
            Ok(s) => Self::plain(Value::Text(s.to_owned())),
            Err(_) => Self {
                value: Value::Text(String::from_utf8_lossy(bytes).into_owned()),
                raw_text: Some(bytes.to_vec()),
            },
        }
    }
}

/// `dbdataValue()`: load a value of type eType from buffer pData and use it to set the result
/// of context object pCtx.
fn dbdata_value(enc: u32, e_type: i32, p_data: &[u8], n_data: i64) -> DbdataValue {
    if e_type >= 0 {
        if i64::from(dbdata_value_bytes(e_type)) <= n_data {
            match e_type {
                0 | 10 | 11 => DbdataValue::null(),
                8 => DbdataValue::plain(Value::Integer(0)),
                9 => DbdataValue::plain(Value::Integer(1)),
                1..=7 => {
                    let mut o = 0usize;
                    let mut v: u64 = (p_data[0] as i8) as i64 as u64;
                    o += 1;
                    // (switch fall-through: 7/6 read two bytes, then 5 two, then 4, 3, 2 one)
                    if e_type == 7 || e_type == 6 {
                        v = (v << 16).wrapping_add((u64::from(p_data[o]) << 8) + u64::from(p_data[o + 1]));
                        o += 2;
                    }
                    if e_type >= 5 {
                        v = (v << 16).wrapping_add((u64::from(p_data[o]) << 8) + u64::from(p_data[o + 1]));
                        o += 2;
                    }
                    if e_type >= 4 {
                        v = (v << 8).wrapping_add(u64::from(p_data[o]));
                        o += 1;
                    }
                    if e_type >= 3 {
                        v = (v << 8).wrapping_add(u64::from(p_data[o]));
                        o += 1;
                    }
                    if e_type >= 2 {
                        v = (v << 8).wrapping_add(u64::from(p_data[o]));
                    }
                    if e_type == 7 {
                        DbdataValue::plain(Value::real(f64::from_bits(v)))
                    } else {
                        DbdataValue::plain(Value::Integer(v as i64))
                    }
                }
                _ => {
                    let n = ((e_type - 12) / 2) as usize;
                    if e_type % 2 != 0 {
                        match enc {
                            2 | 3 => {
                                // SQLITE_UTF16LE (2) / SQLITE_UTF16BE (3). C prepends a BOM in
                                // the database byte order when the stored text begins with
                                // U+FEFF or U+FFFE, because sqlite3_result_text16be/le() remove a
                                // leading BOM: only the added BOM is removed, so the whole
                                // stored text is decoded in the database encoding
                                // (sqlite3VdbeMemTranslate to the UTF-8 of the connection).
                                let utf8 = sqliters_vdbe::utf::translate_bytes(&p_data[..n], enc as u8, 1);
                                DbdataValue::text8(&utf8)
                            }
                            _ => DbdataValue::text8(&p_data[..n]),
                        }
                    } else {
                        DbdataValue::plain(Value::Blob(p_data[..n].to_vec()))
                    }
                }
            }
        } else if e_type == 7 {
            DbdataValue::plain(Value::Real(0.0))
        } else if e_type < 7 {
            DbdataValue::plain(Value::Integer(0))
        } else if e_type % 2 != 0 {
            DbdataValue::plain(Value::Text(String::new()))
        } else {
            DbdataValue::plain(Value::Blob(Vec::new()))
        }
    } else {
        // (no result is set: NULL)
        DbdataValue::null()
    }
}

/// The page buffer of a cursor: the bytes of the page followed by `DBDATA_PADDING_BYTES` zero
/// bytes (`dbdataLoadPage` allocates `nCopy + DBDATA_PADDING_BYTES`).
type PageBuf = Vec<u8>;

/// `DbdataCursor`
#[derive(Debug)]
struct DbdataCursor {
    /// `pTab->bPtr`
    b_ptr: bool,
    /// `pTab->pStmt`
    tab_stmt: StmtCache,
    /// `pStmt`: the SQL of the statement for fetching database pages (`None`: none yet)
    stmt_sql: Option<String>,
    /// The schema the cursor reads (`sqlite3_bind_text(pStmt, 1, zSchema)`).
    z_schema: String,
    /// Current page number
    i_pgno: i32,
    /// Buffer containing page (`None`: `aPage==0`)
    a_page: Option<PageBuf>,
    /// Size of aPage[] in bytes
    n_page: i32,
    /// Number of cells on aPage[]
    n_cell: i32,
    /// Current cell number
    i_cell: i32,
    /// True to stop after one page
    b_one_page: bool,
    sz_db: i32,
    i_rowid: i64,
    /// `rec.aBuf`, followed by `DBDATA_PADDING_BYTES` zeros
    rec: Vec<u8>,
    /// Size of pRec[] in bytes
    n_rec: i64,
    /// Size of header in bytes
    n_hdr: i64,
    /// Current field number
    i_field: i32,
    /// `pHdrPtr`: an offset into `rec`
    p_hdr_ptr: usize,
    /// `pPtr`: an offset into `rec`
    p_ptr: usize,
    /// Text encoding
    enc: u32,
    /// Integer key value
    i_intkey: i64,
    /// The host reads rows one by one ([`VirtualCursor::set_lazy`]).
    lazy: bool,
    /// Without `lazy`: the rows `filter` read.
    rows: std::collections::VecDeque<Row>,
    /// The row of `rows` the cursor is on.
    cur: Option<Row>,
}

/// One row of a scan that was read ahead.
#[derive(Debug, Clone)]
struct Row {
    c0: Value,
    c1: Value,
    c2: Value,
    c3: Value,
    raw_text: Option<Vec<u8>>,
    rowid: i64,
}

impl DbdataCursor {
    fn new(b_ptr: bool, tab_stmt: StmtCache) -> Self {
        let mut c = Self {
            b_ptr,
            tab_stmt,
            stmt_sql: None,
            z_schema: String::new(),
            i_pgno: 0,
            a_page: None,
            n_page: 0,
            n_cell: 0,
            i_cell: 0,
            b_one_page: false,
            sz_db: 0,
            i_rowid: 0,
            rec: Vec::new(),
            n_rec: 0,
            n_hdr: 0,
            i_field: 0,
            p_hdr_ptr: 0,
            p_ptr: 0,
            enc: 0,
            i_intkey: 0,
            lazy: false,
            rows: std::collections::VecDeque::new(),
            cur: None,
        };
        c.reset_cursor();
        c
    }

    /// `dbdataResetCursor()`: restore a cursor object to the state it was in when first
    /// allocated by dbdataOpen().
    fn reset_cursor(&mut self) {
        // if( pTab->pStmt==0 ){ pTab->pStmt = pCsr->pStmt; }else{ sqlite3_finalize(pCsr->pStmt); }
        if let Some(sql) = self.stmt_sql.take() {
            let mut cached = self.tab_stmt.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            if cached.is_none() {
                *cached = Some(sql);
            }
        }
        self.i_pgno = 1;
        self.i_cell = 0;
        self.i_field = 0;
        self.b_one_page = false;
        self.a_page = None;
        self.rec = Vec::new();
        self.n_rec = 0;
    }

    /// `dbdataIsFunction()`
    fn is_function(z_schema: &str) -> usize {
        let n = z_schema.len();
        if n > 2 && z_schema.ends_with("()") {
            return n - 2;
        }
        0
    }

    /// `dbdataLoadPage()`: load page pgno from the database via the sqlite_dbpage virtual
    /// table. If successful, return the page data (`None` when there is no such page) and its
    /// size in bytes. The statement of C is `SELECT func(?2)` for a schema "func()" and
    /// `SELECT data FROM sqlite_dbpage(?) WHERE pgno=?` otherwise; ?1 is the schema and ?2
    /// the page number.
    fn load_page(&self, ctx: &mut dyn VTabHostContext, pgno: u32) -> Result<(Option<PageBuf>, i32)> {
        if pgno > 0 {
            let z_sql = self.stmt_sql.as_deref().unwrap_or("SELECT data FROM sqlite_dbpage(?) WHERE pgno=?");
            let rows = ctx.query_sql(z_sql, &[Value::Text(self.z_schema.clone()), Value::Integer(i64::from(pgno))])?;
            if let Some(row) = rows.first() {
                let copy: Vec<u8> = match row.first() {
                    None | Some(Value::Null) => Vec::new(),
                    Some(Value::Blob(b)) => b.clone(),
                    Some(v) => v.to_text_lossy().into_bytes(),
                };
                let n_copy = copy.len() as i32;
                if n_copy > 0 {
                    let mut page = copy;
                    page.resize(n_copy as usize + DBDATA_PADDING_BYTES, 0);
                    return Ok((Some(page), n_copy));
                }
            }
        }
        Ok((None, 0))
    }

    /// `dbdataNext()`: move an sqlite_dbdata or sqlite_dbptr cursor to the next entry.
    fn next_row(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.i_rowid += 1;
        loop {
            let mut i_off: i32 = if self.i_pgno == 1 { 100 } else { 0 };
            let mut b_next_page = false;

            if self.a_page.is_none() {
                loop {
                    if !self.b_one_page && self.i_pgno > self.sz_db {
                        return Ok(());
                    }
                    let (page, n_page) = self.load_page(ctx, self.i_pgno as u32)?;
                    self.a_page = page;
                    self.n_page = n_page;
                    // dbdata.c:605 (trunk 8a1d77e): skip oversized pages (> 65536).
                    if self.a_page.is_some() && self.n_page >= 256 && self.n_page <= 65536 {
                        break;
                    }
                    self.a_page = None;
                    if self.b_one_page {
                        return Ok(());
                    }
                    self.i_pgno += 1;
                }

                debug_assert!(i_off + 3 + 2 <= self.n_page);
                self.i_cell = if self.b_ptr { -2 } else { 0 };
                let a_page = self.a_page.as_ref().unwrap();
                self.n_cell = get_uint16(&a_page[i_off as usize + 3..]) as i32;
                if self.n_cell > dbdata_mx_cell(self.n_page) {
                    self.n_cell = dbdata_mx_cell(self.n_page);
                }
            }

            if self.b_ptr {
                let a_page = self.a_page.as_ref().unwrap();
                if a_page[i_off as usize] != 0x02 && a_page[i_off as usize] != 0x05 {
                    self.i_cell = self.n_cell;
                }
                self.i_cell += 1;
                if self.i_cell >= self.n_cell {
                    self.a_page = None;
                    if self.b_one_page {
                        return Ok(());
                    }
                    self.i_pgno += 1;
                } else {
                    return Ok(());
                }
            } else {
                // If there is no record loaded, load it now.
                if self.n_rec == 0 {
                    let mut b_has_rowid = false;
                    let mut n_pointer: i32 = 0;
                    let mut n_payload: i64 = 0;
                    let mut n_hdr: i64 = 0;

                    match self.a_page.as_ref().unwrap()[i_off as usize] {
                        0x02 => n_pointer = 4,
                        0x0a => {}
                        0x0d => b_has_rowid = true,
                        _ => {
                            // This is not a b-tree page with records on it. Continue.
                            self.i_cell = self.n_cell;
                        }
                    }

                    if self.i_cell >= self.n_cell {
                        b_next_page = true;
                    } else {
                        let a_page = self.a_page.as_ref().unwrap();
                        let i_cell_ptr: i32 = i_off + 8 + n_pointer + self.i_cell * 2;

                        if i_cell_ptr > self.n_page {
                            b_next_page = true;
                        } else {
                            i_off = get_uint16(&a_page[i_cell_ptr as usize..]) as i32;
                        }

                        // For an interior node cell, skip past the child-page number
                        i_off += n_pointer;

                        // Load the "byte of payload including overflow" field
                        if b_next_page || i_off > self.n_page || i_off <= i_cell_ptr {
                            b_next_page = true;
                        } else {
                            i_off += dbdata_get_varint_u32(&a_page[i_off as usize..], &mut n_payload);
                            if n_payload > 0x7fff_ff00 {
                                n_payload &= 0x3fff;
                            }
                            if n_payload == 0 {
                                n_payload = 1;
                            }
                        }

                        // If this is a leaf intkey cell, load the rowid
                        if b_has_rowid && !b_next_page && i_off < self.n_page {
                            i_off += dbdata_get_varint(&a_page[i_off as usize..], &mut self.i_intkey);
                        }

                        // Figure out how much data to read from the local page
                        let u: i32 = self.n_page;
                        let x: i32 = if b_has_rowid { u - 35 } else { ((u - 12) * 64 / 255) - 23 };
                        let n_local: i32;
                        if n_payload <= i64::from(x) {
                            n_local = n_payload as i32;
                        } else {
                            let m: i32 = ((u - 12) * 32 / 255) - 23;
                            let k: i32 = (i64::from(m) + ((n_payload - i64::from(m)) % i64::from(u - 4))) as i32;
                            n_local = if k <= x { k } else { m };
                        }

                        if b_next_page || n_local + i_off > self.n_page {
                            b_next_page = true;
                        } else {
                            // Allocate space for payload. And a bit more to catch small buffer
                            // overruns caused by attempting to read a varint or similar from near
                            // the end of a corrupt record.
                            let mut rec = vec![0u8; n_payload as usize + DBDATA_PADDING_BYTES];
                            debug_assert!(n_payload != 0);

                            // Load the nLocal bytes of payload
                            rec[..n_local as usize]
                                .copy_from_slice(&a_page[i_off as usize..i_off as usize + n_local as usize]);
                            i_off += n_local;

                            // Load content from overflow pages
                            if n_payload > i64::from(n_local) {
                                let mut n_rem: i64 = n_payload - i64::from(n_local);
                                let mut pgno_ovfl: u32 = get_uint32(&a_page[i_off as usize..]);
                                while n_rem > 0 {
                                    let (a_ovfl, n_ovfl) = self.load_page(ctx, pgno_ovfl)?;
                                    // dbdata.c:734 (trunk 8a1d77e): treat an overflow page shorter
                                    // than the b-tree page as missing.
                                    let Some(a_ovfl) = a_ovfl else { break };
                                    if n_ovfl < u {
                                        break;
                                    }

                                    let mut n_copy: i32 = u - 4;
                                    if i64::from(n_copy) > n_rem {
                                        n_copy = n_rem as i32;
                                    }
                                    let dst = (n_payload - n_rem) as usize;
                                    rec[dst..dst + n_copy as usize].copy_from_slice(&a_ovfl[4..4 + n_copy as usize]);
                                    n_rem -= i64::from(n_copy);

                                    pgno_ovfl = get_uint32(&a_ovfl);
                                }
                                n_payload -= n_rem;
                            }
                            for b in &mut rec[n_payload as usize..n_payload as usize + DBDATA_PADDING_BYTES] {
                                *b = 0;
                            }
                            self.n_rec = n_payload;

                            let i_hdr = dbdata_get_varint_u32(&rec, &mut n_hdr);
                            if n_hdr > n_payload {
                                n_hdr = 0;
                            }
                            self.n_hdr = n_hdr;
                            self.p_hdr_ptr = i_hdr as usize;
                            self.p_ptr = self.n_hdr as usize;
                            self.i_field = if b_has_rowid { -1 } else { 0 };
                            self.rec = rec;
                        }
                    }
                } else {
                    self.i_field += 1;
                    if self.i_field > 0 {
                        let mut i_type: i64 = 0;
                        if self.p_hdr_ptr >= self.n_rec as usize || self.i_field >= DBDATA_MX_FIELD {
                            b_next_page = true;
                        } else {
                            self.p_hdr_ptr += dbdata_get_varint_u32(&self.rec[self.p_hdr_ptr..], &mut i_type) as usize;
                            let sz_field = dbdata_value_bytes(i_type as i32);
                            if (self.n_rec - self.p_ptr as i64) < i64::from(sz_field) {
                                self.p_ptr = self.n_rec as usize;
                            } else {
                                self.p_ptr += sz_field as usize;
                            }
                        }
                    }
                }

                if b_next_page {
                    self.a_page = None;
                    self.n_rec = 0;
                    if self.b_one_page {
                        return Ok(());
                    }
                    self.i_pgno += 1;
                } else {
                    if self.i_field < 0 || (self.p_hdr_ptr as i64) < self.n_hdr {
                        return Ok(());
                    }

                    // Advance to the next cell. The next iteration of the loop will load the
                    // record and so on.
                    self.n_rec = 0;
                    self.i_cell += 1;
                }
            }
        }
    }

    /// `dbdataColumn()` for the current row of the scan.
    fn column_of_row(&self, i: usize) -> DbdataValue {
        if self.b_ptr {
            match i {
                DBPTR_COLUMN_PGNO => DbdataValue::plain(Value::Integer(i64::from(self.i_pgno))),
                DBPTR_COLUMN_CHILD => {
                    let a_page = self.a_page.as_ref().unwrap();
                    let mut i_off: i32 = if self.i_pgno == 1 { 100 } else { 0 };
                    if self.i_cell < 0 {
                        i_off += 8;
                    } else {
                        i_off += 12 + self.i_cell * 2;
                        if i_off > self.n_page {
                            return DbdataValue::null();
                        }
                        i_off = get_uint16(&a_page[i_off as usize..]) as i32;
                    }
                    if i_off <= self.n_page {
                        return DbdataValue::plain(Value::Integer(i64::from(get_uint32(&a_page[i_off as usize..]))));
                    }
                    DbdataValue::null()
                }
                _ => DbdataValue::null(),
            }
        } else {
            match i {
                DBDATA_COLUMN_PGNO => DbdataValue::plain(Value::Integer(i64::from(self.i_pgno))),
                DBDATA_COLUMN_CELL => DbdataValue::plain(Value::Integer(i64::from(self.i_cell))),
                DBDATA_COLUMN_FIELD => DbdataValue::plain(Value::Integer(i64::from(self.i_field))),
                DBDATA_COLUMN_VALUE => {
                    if self.i_field < 0 {
                        DbdataValue::plain(Value::Integer(self.i_intkey))
                    } else if self.n_rec as usize >= self.p_ptr {
                        let mut i_type: i64 = 0;
                        dbdata_get_varint_u32(&self.rec[self.p_hdr_ptr..], &mut i_type);
                        dbdata_value(
                            self.enc,
                            i_type as i32,
                            &self.rec[self.p_ptr..],
                            self.n_rec - self.p_ptr as i64,
                        )
                    } else {
                        DbdataValue::null()
                    }
                }
                _ => DbdataValue::null(),
            }
        }
    }

    /// Reads the row the cursor is on (all columns) into a [`Row`].
    fn snapshot(&self) -> Row {
        let col = |i: usize| self.column_of_row(i);
        if self.b_ptr {
            Row {
                c0: col(0).value,
                c1: col(1).value,
                c2: Value::Null,
                c3: Value::Null,
                raw_text: None,
                rowid: self.i_rowid,
            }
        } else {
            let v = col(DBDATA_COLUMN_VALUE);
            Row {
                c0: col(0).value,
                c1: col(DBDATA_COLUMN_CELL).value,
                c2: col(DBDATA_COLUMN_FIELD).value,
                c3: v.value,
                raw_text: v.raw_text,
                rowid: self.i_rowid,
            }
        }
    }

    /// `dbdataDbsize()`: determine the size in pages of database zSchema (where zSchema is
    /// "main", "temp" or the name of an attached database) and set `sz_db` accordingly.
    fn dbsize(&mut self, ctx: &mut dyn VTabHostContext, z_schema: &str) -> Result<()> {
        let n_func = Self::is_function(z_schema);
        let z_sql = if n_func > 0 {
            format!("SELECT {}(0)", &z_schema[..n_func])
        } else {
            let q = z_schema.replace('\'', "''");
            format!("PRAGMA '{q}'.page_count")
        };
        let rows = ctx.query_sql(&z_sql, &[])?;
        if let Some(v) = rows.first().and_then(|r| r.first()) {
            self.sz_db = v.to_integer_lossy() as i32;
        }
        Ok(())
    }

    /// `dbdataGetEncoding()`: attempt to figure out the encoding of the database by retrieving
    /// page 1 and inspecting the header field.
    fn get_encoding(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let (pg1, n_pg1) = self.load_page(ctx, 1)?;
        if let Some(pg1) = pg1
            && n_pg1 >= 56 + 4
        {
            self.enc = get_uint32(&pg1[56..]);
        }
        Ok(())
    }

    /// The host reads the rest of a scan that was lazy before `set_lazy(false)` took it back.
    fn read_ahead(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.rows.clear();
        while self.a_page.is_some() {
            self.rows.push_back(self.snapshot());
            self.next_row(ctx)?;
        }
        Ok(())
    }
}

impl VirtualCursor for DbdataCursor {
    /// `dbdataFilter()`
    fn filter(&mut self, ctx: &mut dyn VTabHostContext, idx_num: i32, _idx_str: Option<&str>, args: &[Value]) -> Result<()> {
        let mut z_schema = "main".to_owned();

        self.reset_cursor();
        self.rows.clear();
        self.cur = None;
        debug_assert!(self.i_pgno == 1);
        if idx_num & 0x01 != 0 {
            z_schema = match args.first() {
                None | Some(Value::Null) => String::new(),
                Some(v) => v.to_text_lossy(),
            };
        }
        let mut rc: Result<()> = Ok(());
        if idx_num & 0x02 != 0 {
            self.i_pgno = args.get((idx_num & 0x01) as usize).map_or(0, |v| v.to_integer_lossy() as i32);
            self.b_one_page = true;
        } else {
            rc = self.dbsize(ctx, &z_schema);
        }

        if rc.is_ok() {
            // (the statement of dbdataLoadPage: the one the table kept, else a new one, bound to
            // the schema)
            let cached = self.tab_stmt.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
            let n_func = Self::is_function(&z_schema);
            self.stmt_sql = Some(if let Some(sql) = cached {
                sql
            } else if n_func > 0 {
                format!("SELECT {}(?2)", &z_schema[..n_func])
            } else {
                "SELECT data FROM sqlite_dbpage(?) WHERE pgno=?".to_owned()
            });
            self.z_schema = z_schema;
        }

        // Try to determine the encoding of the db by inspecting the header field on page 1.
        if rc.is_ok() {
            rc = self.get_encoding(ctx);
        }

        rc?;
        self.next_row(ctx)?;
        if !self.lazy {
            self.read_ahead(ctx)?;
            self.cur = self.rows.pop_front();
        }
        Ok(())
    }

    fn set_lazy(&mut self, lazy: bool) -> bool {
        self.lazy = lazy;
        true
    }

    fn unlazy(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        if self.lazy {
            self.lazy = false;
            self.read_ahead(ctx)?;
            self.cur = self.rows.pop_front();
        }
        Ok(())
    }

    fn next(&mut self) -> Result<()> {
        if !self.lazy {
            self.cur = self.rows.pop_front();
        }
        Ok(())
    }

    fn next_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        if self.lazy {
            self.next_row(ctx)
        } else {
            self.next()
        }
    }

    /// `dbdataEof()`
    fn eof(&self) -> bool {
        if self.lazy { self.a_page.is_none() } else { self.cur.is_none() }
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        if self.lazy {
            return Ok(self.column_of_row(col_idx).value);
        }
        Ok(match (&self.cur, col_idx) {
            (Some(r), 0) => r.c0.clone(),
            (Some(r), 1) => r.c1.clone(),
            (Some(r), 2) => r.c2.clone(),
            (Some(r), 3) => r.c3.clone(),
            _ => Value::Null,
        })
    }

    fn column_raw_text(&self, col_idx: usize) -> Option<Vec<u8>> {
        if self.b_ptr {
            return None;
        }
        if self.lazy {
            return if col_idx == DBDATA_COLUMN_VALUE { self.column_of_row(col_idx).raw_text } else { None };
        }
        if col_idx == DBDATA_COLUMN_VALUE { self.cur.as_ref().and_then(|r| r.raw_text.clone()) } else { None }
    }

    /// `dbdataRowid()`
    fn rowid(&self) -> Result<i64> {
        if self.lazy {
            return Ok(self.i_rowid);
        }
        Ok(self.cur.as_ref().map_or(self.i_rowid, |r| r.rowid))
    }
}

impl Drop for DbdataCursor {
    /// `dbdataClose()`: `dbdataResetCursor()` gives the statement back to the table.
    fn drop(&mut self) {
        self.reset_cursor();
    }
}
