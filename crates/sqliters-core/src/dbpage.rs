//! The `sqlite_dbpage` virtual table (`sqlite/src/dbpage.c`, 3.54.1): one row per page of a
//! database file, `pgno` and `data`, with the HIDDEN `schema` column naming the database.
//! Writing a row overwrites the page; `INSERT INTO sqlite_dbpage(pgno, data) VALUES(N, NULL)`
//! truncates the database to N-1 pages when the transaction commits.
#![forbid(unsafe_code)]

use sqliters_types::{
    ErrorCode, Result, SqliteError, Value, VTabConfigOption, VTabConstraintOp, VTabHostContext,
    VTabIndexInfo, VTabRiskFlags, VTabUpdateOperation, VirtualCursor, VirtualTable,
    VirtualTableModule, SQLITE_INDEX_SCAN_UNIQUE,
};

const DBPAGE_COLUMN_SCHEMA: i32 = 2;

/// `SQLITE_ENABLE_DBPAGE_VTAB`: a compile-time option of C (the `dbpage-vtab` feature), kept in
/// sqliters-types with the other options. The Tcl runner turns it on at run time, as
/// testfixture has it.
pub fn set_dbpage_vtab_enabled(on: bool) {
    sqliters_types::set_dbpage_option(on);
}

pub(crate) fn dbpage_vtab_enabled() -> bool {
    sqliters_types::dbpage_enabled()
}

/// The `sqlite_dbpage` module (`dbpage_module`): eponymous, with `xCreate` == `xConnect`.
#[derive(Debug, Default, Clone, Copy)]
pub struct DbpageModule;

impl VirtualTableModule for DbpageModule {
    fn name(&self) -> &str {
        "sqlite_dbpage"
    }

    fn risk_flags(&self) -> VTabRiskFlags {
        VTabRiskFlags::DirectOnly
    }

    fn is_eponymous(&self) -> bool {
        true
    }

    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.connect(ctx, args)
    }

    /// `dbpageConnect()`
    fn connect(&self, ctx: &mut dyn VTabHostContext, _args: &[String]) -> Result<Box<dyn VirtualTable>> {
        let _ = ctx.set_vtab_config(VTabConfigOption::DirectOnly);
        let _ = ctx.set_vtab_config(VTabConfigOption::UsesAllSchemas);
        ctx.declare_vtab("CREATE TABLE x(pgno INTEGER PRIMARY KEY, data BLOB, schema HIDDEN)")?;
        Ok(Box::new(DbpageTable::default()))
    }
}

/// `DbpageTable`
#[derive(Debug, Default)]
struct DbpageTable {
    /// Database to truncate
    i_db_trunc: usize,
    /// Size to truncate to
    pgno_trunc: u32,
}

impl DbpageTable {
    fn best_index_impl(&self, info: &mut VTabIndexInfo, mut calls: Option<&mut dyn sqliters_types::VTabIndexInfoCalls>) -> Result<()> {
        let mut i_plan = 0i32;
        // "If there is a schema= constraint, it must be honored. Report a ridiculously large
        // estimated cost if the schema= constraint is unavailable"
        for i in 0..info.constraints.len() {
            let p = &info.constraints[i];
            if p.i_column != DBPAGE_COLUMN_SCHEMA {
                continue;
            }
            if p.op != VTabConstraintOp::Eq {
                continue;
            }
            // 11f44a0: schema names are matched without regard to case, so the constraint can
            // only be used if its collation is BINARY or NOCASE; otherwise it is left for
            // SQLite to evaluate.
            let z_coll = calls.as_mut().map_or_else(|| "BINARY".to_owned(), |c| c.collation(i));
            if !z_coll.eq_ignore_ascii_case("BINARY") && !z_coll.eq_ignore_ascii_case("NOCASE") {
                continue;
            }
            if !p.usable {
                // No solution.
                return Err(SqliteError::new(ErrorCode::Constraint, ErrorCode::Constraint.as_str()));
            }
            i_plan = 2;
            info.constraint_usage[i].argv_index = 1;
            info.constraint_usage[i].omit = true;
            break;
        }
        info.estimated_cost = 1.0e6;
        // "Check for constraints against pgno"
        for i in 0..info.constraints.len() {
            let p = &info.constraints[i];
            if p.usable && p.i_column <= 0 && p.op == VTabConstraintOp::Eq {
                info.estimated_rows = 1;
                info.idx_flags = SQLITE_INDEX_SCAN_UNIQUE;
                info.estimated_cost = 1.0;
                info.constraint_usage[i].argv_index = if i_plan != 0 { 2 } else { 1 };
                info.constraint_usage[i].omit = true;
                i_plan |= 1;
                break;
            }
        }
        info.idx_num = i_plan;
        if let Some(ob) = info.order_by.first()
            && ob.i_column <= 0
            && !ob.desc
        {
            info.order_by_consumed = true;
        }
        Ok(())
    }


    fn fail(&mut self, z_err: &str) -> SqliteError {
        // update_fail: "pTab->pgnoTrunc = 0; ... return SQLITE_ERROR"
        self.pgno_trunc = 0;
        SqliteError::new(ErrorCode::Error, z_err)
    }
}

/// `sqlite3_value_type(v)==SQLITE_NULL`
fn is_null(v: Option<&Value>) -> bool {
    v.is_none_or(Value::is_null)
}

/// `sqlite3_value_int64(v)`
fn int64(v: Option<&Value>) -> i64 {
    v.map_or(0, Value::to_integer_lossy)
}

/// `dbpageFilter` pgno conversion (`dbpage.c:270-292`, trunk `0b96c84`):
/// accepts an INTEGER, a REAL that has an exact integer value (e.g. `2.0`), or text
/// whose numeric affinity yields either of those; anything else is page 0.
fn numeric_integer(v: Option<&Value>) -> i64 {
    fn real_if_exact_int(r: f64) -> i64 {
        let i = sqliters_vdbe::vdbemem::sqlite3_real_to_i64(r);
        if sqliters_vdbe::vdbemem::sqlite3_real_same_as_int(r, i) { i } else { 0 }
    }
    match v {
        Some(Value::Integer(i)) => *i,
        Some(Value::Real(r)) => real_if_exact_int(*r),
        Some(Value::Text(s)) => match sqliters_types::parse_numeric_text(s) {
            Some(Value::Integer(i)) => i,
            Some(Value::Real(r)) => real_if_exact_int(r),
            _ => 0,
        },
        Some(Value::RawText(b)) => match sqliters_types::parse_numeric_text(&String::from_utf8_lossy(b)) {
            Some(Value::Integer(i)) => i,
            Some(Value::Real(r)) => real_if_exact_int(r),
            _ => 0,
        },
        _ => 0,
    }
}

impl VirtualTable for DbpageTable {
    /// `dbpageBestIndex()`
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        self.best_index_impl(info, None)
    }

    fn best_index_calls(&self, info: &mut VTabIndexInfo, calls: &mut dyn sqliters_types::VTabIndexInfoCalls) -> Result<()> {
        self.best_index_impl(info, Some(calls))
    }

    /// `dbpageOpen()`
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(DbpageCursor::default()))
    }

    /// `dbpageUpdate()`: argv[0] the old rowid, argv[1] the new one, argv[2..] the columns
    /// `pgno`, `data`, `schema`.
    fn update(&mut self, ctx: &mut dyn VTabHostContext, op: VTabUpdateOperation) -> Result<Option<i64>> {
        if ctx.defensive() {
            return Err(self.fail("read-only"));
        }
        let (argv0, argv1, values) = match op {
            VTabUpdateOperation::Delete { .. } => return Err(self.fail("cannot delete")),
            VTabUpdateOperation::Insert { new_rowid, values } => {
                (Value::Null, new_rowid.unwrap_or(Value::Null), values)
            }
            VTabUpdateOperation::Update { old_rowid, new_rowid, values } => (old_rowid, new_rowid, values),
        };
        let pgno64: i64;
        let is_insert: bool;
        if argv0.is_null() {
            pgno64 = int64(values.first());
            is_insert = true;
        } else {
            // "pgno64 = (Pgno)sqlite3_value_int64(argv[0]);"
            pgno64 = i64::from(argv0.to_integer_lossy() as u32);
            if argv1.to_integer_lossy() != pgno64 {
                return Err(self.fail("cannot insert"));
            }
            is_insert = false;
        }
        let i_db = if is_null(values.get(2)) {
            0
        } else {
            let z_schema = values[2].to_text_lossy();
            match ctx.find_db_name(&z_schema) {
                Some(i) => i,
                None => return Err(self.fail("no such schema")),
            }
        };
        let geometry = ctx.db_page_geometry(i_db)?;
        let Some((sz_page, _, _)) =
            geometry.filter(|_| (1..=i64::from(sqliters_types::SQLITE_MAX_PGNO)).contains(&pgno64))
        else {
            return Err(self.fail("bad page number"));
        };
        let mut pgno = pgno64 as u32;
        let data = values.get(1);
        let blob = match data {
            Some(Value::Blob(b)) if b.len() == sz_page as usize => Some(b.as_slice()),
            _ => None,
        };
        if blob.is_none() {
            if is_null(data) && is_insert && pgno > 1 {
                // "INSERT INTO dbpage($PGNO,NULL)" causes page number $PGNO and all
                // subsequent pages to be deleted.
                self.i_db_trunc = i_db;
                self.pgno_trunc = pgno - 1;
                pgno = 1;
            } else {
                return Err(self.fail("bad page value"));
            }
        }
        if ctx.db_begin_write_all().is_err() {
            return Err(self.fail("failed to open transaction"));
        }
        let rc = ctx.db_write_page(i_db, pgno, blob);
        if rc.is_ok() && blob.is_some() {
            self.pgno_trunc = 0;
        }
        if rc.is_err() {
            self.pgno_trunc = 0;
        }
        rc.map(|()| None)
    }

    /// `dbpageBegin()`
    fn begin(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.pgno_trunc = 0;
        Ok(())
    }

    /// `dbpageSync()`: invoke sqlite3PagerTruncate() as necessary, just prior to COMMIT.
    fn sync(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        if self.pgno_trunc > 0 {
            ctx.db_truncate_image(self.i_db_trunc, self.pgno_trunc)?;
        }
        self.pgno_trunc = 0;
        Ok(())
    }

    /// `dbpageRollbackTo()`
    fn rollback_to(&mut self, _ctx: &mut dyn VTabHostContext, _idx: usize) -> Result<()> {
        self.pgno_trunc = 0;
        Ok(())
    }
}

/// `DbpageCursor`
#[derive(Debug, Default)]
struct DbpageCursor {
    /// Current page number
    pgno: u32,
    /// Last page to visit on this scan
    mx_pgno: u32,
    /// Index of database to analyze
    i_db: usize,
    /// Size of each page in bytes
    sz_page: u32,
    /// `(PENDING_BYTE/pCsr->szPage)+1`
    pending_pgno: u32,
    /// `zDbSName` of `i_db`
    schema: String,
    /// The host reads `data` row by row ([`VirtualCursor::column_ctx`]).
    lazy: bool,
    /// Without `lazy`: the pages of the scan, read by `filter`.
    pages: std::collections::VecDeque<Result<Vec<u8>>>,
}

impl DbpageCursor {
    /// The `data` column of page `pgno` (`dbpageColumn` case 1).
    fn read(&self, ctx: &mut dyn VTabHostContext, pgno: u32) -> Result<Vec<u8>> {
        if pgno == self.pending_pgno {
            // The pending byte page. Assume it is zeroed out. Attempting to request this page
            // from the page is an SQLITE_CORRUPT error.
            return Ok(vec![0u8; self.sz_page as usize]);
        }
        ctx.db_read_page(self.i_db, pgno)
    }

    fn read_rest(&mut self, ctx: &mut dyn VTabHostContext) {
        self.pages = (self.pgno..=self.mx_pgno).map(|pg| self.read(ctx, pg)).collect();
        if self.mx_pgno < self.pgno {
            self.pages.clear();
        }
    }
}

impl VirtualCursor for DbpageCursor {
    /// `dbpageFilter()`
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        // Default setting is no rows of result
        self.pgno = 1;
        self.mx_pgno = 0;
        self.pages.clear();
        if idx_num & 2 != 0 {
            let z_schema = args.first().map(Value::to_text_lossy);
            match z_schema.and_then(|z| ctx.find_db_name(&z)) {
                Some(i) => self.i_db = i,
                None => return Ok(()),
            }
        } else {
            self.i_db = 0;
        }
        let Some((sz_page, last_page, pending_pgno)) = ctx.db_page_geometry(self.i_db)? else {
            return Ok(());
        };
        self.pending_pgno = pending_pgno;
        self.schema = ctx.db_schema_name(self.i_db).unwrap_or_default();
        self.sz_page = sz_page;
        self.mx_pgno = last_page;
        if idx_num & 1 != 0 {
            // dbpage.c:262-267 (trunk 8f524bd): only an INTEGER, or text that converts to one
            // without loss, names a page; anything else is page 0.
            let i_pg = numeric_integer(args.get((idx_num >> 1) as usize));
            if i_pg < 1 || i_pg > i64::from(self.mx_pgno) {
                self.pgno = 1;
                self.mx_pgno = 0;
            } else {
                self.pgno = i_pg as u32;
                self.mx_pgno = self.pgno;
            }
        }
        // "rc = sqlite3PagerGet(pCsr->pPager, 1, &pCsr->pPage1, 0);"
        ctx.db_read_page(self.i_db, 1)?;
        if !self.lazy {
            self.read_rest(ctx);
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
            self.read_rest(ctx);
        }
        Ok(())
    }

    /// `dbpageNext()`
    fn next(&mut self) -> Result<()> {
        self.pgno += 1;
        if !self.lazy && !self.pages.is_empty() {
            self.pages.pop_front();
        }
        Ok(())
    }

    fn next_ctx(&mut self, _ctx: &mut dyn VTabHostContext) -> Result<()> {
        self.next()
    }

    /// `dbpageEof()`
    fn eof(&self) -> bool {
        self.pgno > self.mx_pgno
    }

    /// `dbpageColumn()`
    fn column_ctx(&mut self, ctx: &mut dyn VTabHostContext, col_idx: usize) -> Result<Value> {
        if col_idx == 1 && self.lazy {
            return self.read(ctx, self.pgno).map(Value::Blob);
        }
        self.column(col_idx)
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        match col_idx {
            0 => Ok(Value::Integer(i64::from(self.pgno))),
            1 => match self.pages.front() {
                Some(Ok(page)) => Ok(Value::Blob(page.clone())),
                Some(Err(e)) => Err(e.clone()),
                None => Ok(Value::Null),
            },
            _ => Ok(Value::Text(self.schema.clone())),
        }
    }

    /// `dbpageRowid()`
    fn rowid(&self) -> Result<i64> {
        Ok(i64::from(self.pgno))
    }
}
