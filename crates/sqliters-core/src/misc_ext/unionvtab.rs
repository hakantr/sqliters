//! Port of `ext/misc/unionvtab.c`: the `unionvtab` and `swarmvtab` virtual tables, read-only
//! access to several rowid tables, possibly in other databases, as one table. testfixture loads
//! them with `load_static_extension db unionvtab`.
//!
//! Names follow unionvtab.c; the C function each item ports is named in its comment. Like the C
//! cursor, a cursor keeps a prepared statement it steps one row at a time (the host runs the
//! cursor lazily, `next_ctx`). A `unionvtab` statement belongs to the main connection and is
//! stepped through the connection the host lends; a `swarmvtab` source is a connection of its
//! own (`sqlite3_open_v2()`), held open in the closable list up to `maxopen`.

use std::any::Any;
use std::sync::{Arc, Mutex, MutexGuard};

use sqliters_types::{
    ErrorCode, LentSql, Result, SqliteError, VTabConstraintOp, VTabHostContext,
    VTabIndexInfo, Value, VirtualCursor, VirtualTable, VirtualTableModule,
    SQLITE_INDEX_SCAN_UNIQUE,
};

use sqliters_vfs::OpenFlags;

use crate::{Connection, Statement, StepResult};

/// `SWARMVTAB_MAX_OPEN`
const SWARMVTAB_MAX_OPEN: i32 = 9;

/// `UnionSrc`: a source table (a row of the initialization query).
#[derive(Default)]
struct UnionSrc {
    /// `zDb`: database containing the source table (`None`: search them all).
    db: Option<String>,
    /// `zTab`
    tab: String,
    /// `iMin`, `iMax`
    min: i64,
    max: i64,
    /// `zFile`: database file containing table `tab` (swarmvtab only)
    file: Option<String>,
    /// `zContext`
    context: Option<String>,
    /// `nUser`: current number of users
    n_user: i32,
    /// `db`: the database handle of a swarmvtab source
    conn: Option<Connection>,
}

/// `UnionTab` without the module-visible part: everything the table and its cursors share.
struct UnionTab {
    /// `bSwarm`
    swarm: bool,
    /// `nSrc`, `aSrc`: source tables, sorted by rowid
    src: Vec<UnionSrc>,
    /// `bHasContext`
    has_context: bool,
    /// `zSourceStr`: expected `unionSourceToStr()` value
    source_str: Option<String>,
    /// `pNotFound`: UDF to invoke if the file is not found on open (a statement of the main
    /// connection, `SELECT "udf"(?[,?])`)
    not_found: Option<Box<dyn Any + Send>>,
    /// `pOpenClose`: UDF to invoke on open and close
    open_close: Option<Box<dyn Any + Send>>,
    /// `pClosable`: the closable sources, the first of the list first
    closable: Vec<usize>,
    /// `nOpen`, `nMaxOpen`
    n_open: i32,
    n_max_open: i32,
    /// The closes whose `openclose` UDF call (`unionInvokeOpenClose(.., 1, 0)`) waits for a host
    /// to run it on: file and context. A close the cursor makes in `xClose` has no host.
    pending_close: Vec<(Option<String>, Option<String>)>,
}

type Shared = Arc<Mutex<UnionTab>>;

fn lock(t: &Shared) -> MutexGuard<'_, UnionTab> {
    t.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// The `unionvtab` and `swarmvtab` modules (`createUnionVtab`: `sqlite3_create_module(db,
/// "unionvtab", &unionModule, 0)` and `"swarmvtab"` with `pAux` set).
#[derive(Debug, Clone, Copy, Default)]
pub struct UnionvtabModule {
    swarm: bool,
}

/// `sqlite3_unionvtab_init()`: registers `unionvtab` and `swarmvtab` with `db`.
pub fn register_unionvtab(db: &crate::Connection) -> Result<()> {
    db.register_module(Arc::new(UnionvtabModule { swarm: false }))?;
    db.register_module(Arc::new(UnionvtabModule { swarm: true }))
}

/// `sqlite3_mprintf("%q")`: the text with every `'` doubled.
fn fmt_q(s: &str) -> String {
    s.replace('\'', "''")
}

/// `sqlite3_mprintf("%w")`: the text with every `"` doubled.
fn fmt_w(s: &str) -> String {
    s.replace('"', "\"\"")
}

/// `sqlite3_mprintf("%Q")`: a quoted SQL literal (`NULL` for no text).
fn fmt_big_q(s: Option<&str>) -> String {
    match s {
        Some(s) => format!("'{}'", fmt_q(s)),
        None => "NULL".to_owned(),
    }
}

/// `unionDequote(z)`: dequote the argument when it starts with one of the four SQL quote
/// characters.
fn union_dequote(z: &str) -> String {
    let b = z.as_bytes();
    let Some(&first) = b.first() else {
        return z.to_owned();
    };
    if !matches!(first, b'[' | b'\'' | b'"' | b'`') {
        return z.to_owned();
    }
    let q = if first == b'[' { b']' } else { first };
    let mut out = Vec::new();
    let mut i = 1;
    while i < b.len() {
        if b[i] == q {
            if b.get(i + 1) != Some(&q) {
                break;
            }
            i += 2;
            out.push(q);
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `union_isspace()`
fn union_isspace(c: u8) -> bool {
    matches!(c, b' ' | b'\n' | b'\r' | b'\t')
}

/// `union_isidchar()`: (sic) `'Z'` and `'_'` are not id characters.
#[allow(clippy::almost_complete_range)]
fn union_isidchar(c: u8) -> bool {
    c.is_ascii_lowercase() || (b'A'..b'Z').contains(&c) || c.is_ascii_digit()
}

/// `atoi()`
fn c_atoi(z: &str) -> i32 {
    let b = z.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']).as_bytes();
    let (neg, rest) = match b.first() {
        Some(b'-') => (true, &b[1..]),
        Some(b'+') => (false, &b[1..]),
        _ => (false, b),
    };
    let mut n: i64 = 0;
    for &c in rest {
        if !c.is_ascii_digit() {
            break;
        }
        n = (n * 10 + i64::from(c - b'0')).min(i64::from(i32::MAX) + 1);
    }
    (if neg { -n } else { n }).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// `unionPrepare()`'s message for a statement that failed. After an allocation failure the
/// connection is in `db->mallocFailed` state (the outer statement still runs, so
/// `sqlite3OomClear()` does not clear it), and `sqlite3_errmsg()` then reports only
/// "out of memory" whatever message the module stored.
fn sql_error(e: SqliteError) -> SqliteError {
    if e.code == ErrorCode::NoMem {
        return e;
    }
    SqliteError::with_extended(e.extended_code, format!("sql error: {}", e.message))
}

fn text_of(v: &Value) -> Option<String> {
    (!v.is_null()).then(|| v.to_text_lossy())
}

/// `sqlite3_stricmp()` on strings that may be NULL (NULL sorts before every string).
fn stricmp_eq(a: &Option<String>, b: &Option<String>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    }
}

/// Runs `f` on the connection the host lends (`db` of the C module).
fn lent<R>(ctx: &mut dyn VTabHostContext, f: impl FnOnce(&mut dyn LentSql) -> R) -> Result<R> {
    let mut f = Some(f);
    let mut out = None;
    let ok = ctx.with_lent_sql(&mut |l| {
        if let Some(f) = f.take() {
            out = Some(f(l));
        }
    });
    match out {
        Some(r) if ok => Ok(r),
        _ => Err(SqliteError::misuse("no SQL access here")),
    }
}

/// `unionPrepare()` on the main connection.
fn prepare_main(ctx: &mut dyn VTabHostContext, sql: &str) -> Result<Box<dyn Any + Send>> {
    lent(ctx, |l| l.prepare_stmt(sql, true, 0))?.map_err(sql_error)
}

fn as_statement(stmt: &mut dyn Any) -> &mut Statement {
    stmt.downcast_mut::<Statement>().expect("a statement")
}

/// `sqlite3_open_v2(zFile, &db, SQLITE_OPEN_READONLY | SQLITE_OPEN_URI, 0)`.
fn open_source(ctx: &dyn VTabHostContext, file: &str) -> Result<Connection> {
    let flags = OpenFlags::READONLY | OpenFlags::URI;
    let path = if file.starts_with("file:") {
        std::path::PathBuf::from(file)
    } else {
        ctx.resolve_path(std::path::Path::new(file))
    };
    match sqliters_vfs::vfs_find(None) {
        Some(vfs) => Connection::open_with_vfs(vfs, Some(&path), flags),
        None => Connection::open_with_flags(&path, flags),
    }
}

/// `unionIsIntkeyTable()` for a table of a connection of its own.
fn is_intkey_table_conn(conn: &Connection, src: &UnionSrc) -> Result<()> {
    let bad = match conn.table_column_metadata(src.db.as_deref(), &src.tab, Some("_rowid_")) {
        Err(e) if e.code == ErrorCode::Error => true,
        Err(e) => return Err(e),
        Ok(m) => !m.primary_key || !m.data_type.as_deref().unwrap_or("").eq_ignore_ascii_case("integer"),
    };
    if bad {
        return Err(no_such_rowid_table(src));
    }
    Ok(())
}

fn no_such_rowid_table(src: &UnionSrc) -> SqliteError {
    SqliteError::new(
        ErrorCode::Error,
        format!(
            "no such rowid table: {}{}{}",
            src.db.as_deref().unwrap_or(""),
            if src.db.is_some() { "." } else { "" },
            src.tab
        ),
    )
}

/// `unionSourceToStr()` for a table of a connection of its own.
fn source_to_str_conn(conn: &Connection, src: &UnionSrc) -> Result<Option<String>> {
    is_intkey_table_conn(conn, src)?;
    let mut stmt = conn
        .prepare(
            "SELECT group_concat(quote(name) || '.' || quote(type)) FROM pragma_table_info(?, ?)",
        )
        .map_err(sql_error)?;
    stmt.bind(1, Value::Text(src.tab.clone()))?;
    stmt.bind(2, src.db.clone().map_or(Value::Null, Value::Text))?;
    let z = match stmt.step()? {
        StepResult::Row(row) => row.get(0).and_then(text_of),
        StepResult::Done => None,
    };
    stmt.finalize()?;
    Ok(z)
}

impl UnionTab {
    /// `unionCloseSources()`: closes sources until at most `n_max` are open. The `openclose`
    /// calls wait in `pending_close`.
    fn close_sources(&mut self, n_max: i32) {
        while !self.closable.is_empty() && self.n_open > n_max {
            let i = self.closable.pop().expect("closable source");
            let p = &mut self.src[i];
            if let Some(conn) = p.conn.take() {
                drop(conn);
            }
            self.n_open -= 1;
            self.pending_close.push((p.file.clone(), p.context.clone()));
        }
    }

    /// `unionInvokeOpenClose()` for the closes that wait.
    fn flush_pending(&mut self, ctx: &mut dyn VTabHostContext) {
        let pending = std::mem::take(&mut self.pending_close);
        for (file, context) in pending {
            let _ = self.invoke_open_close(ctx, file.as_deref(), context.as_deref(), true);
        }
    }

    /// `unionInvokeOpenClose()`: the `openclose` UDF, if there is one, gets the file (and the
    /// context) and whether it was closed.
    fn invoke_open_close(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        file: Option<&str>,
        context: Option<&str>,
        b_close: bool,
    ) -> Result<()> {
        let has_context = self.has_context;
        let Some(stmt) = self.open_close.as_mut() else {
            return Ok(());
        };
        let text = |s: Option<&str>| s.map_or(Value::Null, |s| Value::Text(s.to_owned()));
        let mut vals = vec![text(file)];
        if has_context {
            vals.push(text(context));
        }
        vals.push(Value::Integer(i64::from(b_close)));
        run_udf(ctx, stmt, &vals)
    }

    /// `unionOpenDatabaseInner()`: tries to open the swarmvtab database; if unable, invokes
    /// the not-found UDF and tries again.
    fn open_database_inner(&mut self, ctx: &mut dyn VTabHostContext, i: usize) -> Result<()> {
        let file = self.src[i].file.clone();
        let context = self.src[i].context.clone();
        self.invoke_open_close(ctx, file.as_deref(), context.as_deref(), false)?;
        let zfile = file.clone().unwrap_or_default();
        let first = open_source(ctx, &zfile);
        let err = match first {
            Ok(conn) => {
                self.src[i].conn = Some(conn);
                return Ok(());
            }
            Err(e) => e,
        };
        let mut err = err;
        if let Some(stmt) = self.not_found.as_mut() {
            let mut vals = vec![file.map_or(Value::Null, Value::Text)];
            if self.has_context {
                vals.push(context.map_or(Value::Null, Value::Text));
            }
            run_udf(ctx, stmt, &vals)?;
            match open_source(ctx, &zfile) {
                Ok(conn) => {
                    self.src[i].conn = Some(conn);
                    return Ok(());
                }
                Err(e) => err = e,
            }
        }
        Err(err)
    }

    /// `unionOpenDatabase()`: ensures that source `i` is open (swarmvtab only).
    fn open_database(&mut self, ctx: &mut dyn VTabHostContext, i: usize) -> Result<()> {
        if self.src[i].conn.is_some() {
            return Ok(());
        }
        self.close_sources(self.n_max_open - 1);
        self.flush_pending(ctx);
        let mut rc = self.open_database_inner(ctx, i);
        if rc.is_ok() {
            let z = {
                let src = &self.src[i];
                source_to_str_conn(src.conn.as_ref().expect("open source"), src)
            };
            match z {
                Ok(z) => {
                    if self.source_str.is_none() {
                        self.source_str = z;
                    } else if !stricmp_eq(&z, &self.source_str) {
                        rc = Err(SqliteError::new(ErrorCode::Error, "source table schema mismatch"));
                    }
                }
                Err(e) => rc = Err(e),
            }
        }
        if rc.is_ok() {
            self.closable.insert(0, i);
            self.n_open += 1;
        } else {
            if let Some(conn) = self.src[i].conn.take() {
                drop(conn);
            }
            let (file, context) = (self.src[i].file.clone(), self.src[i].context.clone());
            let _ = self.invoke_open_close(ctx, file.as_deref(), context.as_deref(), true);
        }
        rc
    }

    /// `unionIncrRefcount()`
    fn incr_refcount(&mut self, i: usize) {
        if self.swarm {
            if self.src[i].n_user == 0 {
                self.closable.retain(|&j| j != i);
            }
            self.src[i].n_user += 1;
        }
    }

    /// `unionDisconnect()` of a table that has a host: closes every source and runs the
    /// `openclose` calls.
    fn disconnect_with(&mut self, ctx: &mut dyn VTabHostContext) {
        for i in 0..self.src.len() {
            if let Some(conn) = self.src[i].conn.take() {
                drop(conn);
                let (file, context) = (self.src[i].file.clone(), self.src[i].context.clone());
                let _ = self.invoke_open_close(ctx, file.as_deref(), context.as_deref(), true);
            }
        }
        self.closable.clear();
        self.n_open = 0;
        self.flush_pending(ctx);
        if let Some(stmt) = self.not_found.take() {
            let _ = lent(ctx, |l| l.finalize_stmt(stmt));
        }
        if let Some(stmt) = self.open_close.take() {
            let _ = lent(ctx, |l| l.finalize_stmt(stmt));
        }
    }

    /// `unionSourceToStr()` for a table of the main connection.
    fn source_to_str(ctx: &mut dyn VTabHostContext, src: &UnionSrc) -> Result<Option<String>> {
        let bad = match ctx.table_column_metadata(src.db.as_deref(), &src.tab, "_rowid_") {
            Err(e) if e.code == ErrorCode::Error => true,
            Err(e) => return Err(e),
            Ok((ty, pk)) => !pk || !ty.as_deref().unwrap_or("").eq_ignore_ascii_case("integer"),
        };
        if bad {
            return Err(no_such_rowid_table(src));
        }
        // unionvtab.c:565-583: unionPrepare() (message "sql error: %s"), sqlite3_step() whose
        // error only surfaces through unionFinalize() (unionvtab.c:414-422: the plain
        // sqlite3_errmsg())
        let mut stmt = prepare_main(
            ctx,
            "SELECT group_concat(quote(name) || '.' || quote(type)) FROM pragma_table_info(?, ?)",
        )?;
        let (tab, db) = (src.tab.clone(), src.db.clone().map_or(Value::Null, Value::Text));
        let stepped = lent(ctx, |l| {
            {
                let _bind = crate::LentBindGuard::enter();
                let st = as_statement(&mut *stmt);
                st.bind(1, Value::Text(tab))?;
                st.bind(2, db)?;
            }
            l.step_stmt(&mut *stmt)
        })?;
        let fin = lent(ctx, |l| l.finalize_stmt(stmt))?;
        let row = stepped?;
        fin?;
        Ok(row.and_then(|r| r.into_iter().next()).as_ref().and_then(text_of))
    }

    /// `unionSourceCheck()`: all source tables exist and have the same column names and
    /// datatypes.
    fn source_check(&self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        let z0 = Self::source_to_str(ctx, &self.src[0])?;
        for s in &self.src[1..] {
            let z = Self::source_to_str(ctx, s)?;
            if !stricmp_eq(&z, &z0) {
                return Err(SqliteError::new(ErrorCode::Error, "source table schema mismatch"));
            }
        }
        Ok(())
    }
}

/// `sqlite3_bind_*()`, `sqlite3_step()` and `sqlite3_reset()` of a UDF statement of the main
/// connection; the result is that of the reset.
fn run_udf(ctx: &mut dyn VTabHostContext, stmt: &mut Box<dyn Any + Send>, vals: &[Value]) -> Result<()> {
    lent(ctx, |l| {
        {
            let _bind = crate::LentBindGuard::enter();
            let st = as_statement(&mut **stmt);
            for (i, v) in vals.iter().enumerate() {
                st.bind(i + 1, v.clone())?;
            }
        }
        let stepped = l.step_stmt(&mut **stmt);
        let reset = l.reset_stmt(&mut **stmt);
        stepped.map(|_| ()).and(reset)
    })?
}

impl UnionvtabModule {
    /// `unionConfigureVtab()`: the arguments after the SQL statement.
    fn configure(
        ctx: &mut dyn VTabHostContext,
        tab: &mut UnionTab,
        stmt: &mut Box<dyn Any + Send>,
        args: &[String],
    ) -> Result<()> {
        tab.has_context = as_statement(&mut **stmt).column_count() > 4;
        let has_context = tab.has_context;
        let err = |m: String| SqliteError::new(ErrorCode::Error, m);
        for (i, arg) in args.iter().enumerate() {
            let z_arg = union_dequote(arg);
            let b = z_arg.as_bytes();
            let mut p = 0;
            while p < b.len() && union_isspace(b[p]) {
                p += 1;
            }
            let opt_start = p;
            let mut v = p;
            if b.get(v) == Some(&b':') {
                v += 1;
            }
            while v < b.len() && union_isidchar(b[v]) {
                v += 1;
            }
            let opt = &z_arg[opt_start..v];
            let n_opt = opt.len();
            while v < b.len() && union_isspace(b[v]) {
                v += 1;
            }
            if b.get(v) == Some(&b'=') {
                v += 1;
                while v < b.len() && union_isspace(b[v]) {
                    v += 1;
                }
                let val = union_dequote(&z_arg[v..]);
                if opt.starts_with(':') {
                    // A value to bind to the SQL statement
                    let st = as_statement(&mut **stmt);
                    let Some(&idx) = st.named_parameters().get(opt) else {
                        return Err(err(format!("swarmvtab: no such SQL parameter: {opt}")));
                    };
                    let _bind = crate::LentBindGuard::enter();
                    st.bind_text(idx, &val)?;
                } else if n_opt == 7 && opt.eq_ignore_ascii_case("maxopen") {
                    tab.n_max_open = c_atoi(&val);
                    if tab.n_max_open <= 0 {
                        return Err(err("swarmvtab: illegal maxopen value".to_owned()));
                    }
                } else if n_opt == 7 && opt.eq_ignore_ascii_case("missing") {
                    if tab.not_found.is_some() {
                        return Err(err("swarmvtab: duplicate \"missing\" option".to_owned()));
                    }
                    let sql = format!("SELECT \"{}\"(?{})", fmt_w(&val), if has_context { ",?" } else { "" });
                    tab.not_found = Some(prepare_main(ctx, &sql)?);
                } else if n_opt == 9 && opt.eq_ignore_ascii_case("openclose") {
                    if tab.open_close.is_some() {
                        return Err(err("swarmvtab: duplicate \"openclose\" option".to_owned()));
                    }
                    let sql = format!("SELECT \"{}\"(?,?{})", fmt_w(&val), if has_context { ",?" } else { "" });
                    tab.open_close = Some(prepare_main(ctx, &sql)?);
                } else {
                    return Err(err(format!("swarmvtab: unrecognized option: {opt}")));
                }
            } else if i == 0 && args.len() == 1 {
                let sql = format!("SELECT \"{}\"(?)", fmt_w(&z_arg));
                tab.not_found = Some(prepare_main(ctx, &sql)?);
            } else {
                return Err(err(format!("swarmvtab: parse error: {arg}")));
            }
        }
        Ok(())
    }

    /// `unionConnect()`
    fn connect_impl(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        let err = |m: String| SqliteError::new(ErrorCode::Error, m);
        let b_swarm = self.swarm;
        let z_vtab = if b_swarm { "swarmvtab" } else { "unionvtab" };
        if !ctx.db_name().eq_ignore_ascii_case("temp") {
            // unionvtab tables may only be created in the temp schema
            return Err(err(format!("{z_vtab} tables must be created in TEMP schema")));
        }
        if args.is_empty() || (args.len() > 1 && !b_swarm) {
            return Err(err(format!("wrong number of arguments for {z_vtab}")));
        }
        let mut tab = UnionTab {
            swarm: b_swarm,
            src: Vec::new(),
            has_context: false,
            source_str: None,
            not_found: None,
            open_close: None,
            closable: Vec::new(),
            n_open: 0,
            n_max_open: SWARMVTAB_MAX_OPEN,
            pending_close: Vec::new(),
        };
        let r = Self::connect_inner(ctx, &mut tab, args);
        match r {
            Ok(i_pk) => Ok(Box::new(UnionTable { i_pk, tab: Arc::new(Mutex::new(tab)) })),
            Err(e) => {
                tab.disconnect_with(ctx);
                Err(e)
            }
        }
    }

    fn connect_inner(ctx: &mut dyn VTabHostContext, tab: &mut UnionTab, args: &[String]) -> Result<i32> {
        let err = |m: String| SqliteError::new(ErrorCode::Error, m);
        // Prepare the SQL statement. Instead of executing it directly, sort the results by the
        // "minimum rowid" field: it makes it easier to check that there are no rowid range
        // overlaps between source tables and that the aSrc[] array is always sorted by rowid.
        let sql = format!("SELECT * FROM ({}) ORDER BY 3", union_dequote(&args[0]));
        let mut stmt = prepare_main(ctx, &sql)?;
        // Parse other CVT arguments, if any
        let mut rc = Ok(());
        if tab.swarm {
            rc = Self::configure(ctx, tab, &mut stmt, &args[1..]);
        }
        // Iterate through the rows returned by the SQL statement
        while rc.is_ok() {
            let row = match lent(ctx, |l| l.step_stmt(&mut *stmt)) {
                Ok(Ok(Some(row))) => row,
                Ok(Ok(None)) => break,
                Ok(Err(e)) | Err(e) => {
                    rc = Err(e);
                    break;
                }
            };
            let z_db = row.first().and_then(text_of);
            let z_tab = row.get(1).and_then(text_of);
            let min = row.get(2).map_or(0, Value::to_integer_lossy);
            let max = row.get(3).map_or(0, Value::to_integer_lossy);
            // Check for problems with the specified range of rowids
            if max < min || tab.src.last().is_some_and(|l| min <= l.max) {
                rc = Err(err("rowid range mismatch error".to_owned()));
                break;
            }
            let mut s = UnionSrc { tab: z_tab.unwrap_or_default(), min, max, ..UnionSrc::default() };
            if tab.swarm {
                s.file = z_db;
            } else {
                s.db = z_db;
            }
            if tab.has_context {
                s.context = row.get(4).and_then(text_of);
            }
            tab.src.push(s);
        }
        let _ = lent(ctx, |l| l.finalize_stmt(stmt));
        rc?;
        // It is an error if the SELECT statement returned zero rows. If only because there is no
        // way to determine the schema of the virtual table in this case.
        if tab.src.is_empty() {
            return Err(err("no source tables configured".to_owned()));
        }
        // For unionvtab, verify that all source tables exist and have compatible schemas. For
        // swarmvtab, attach the first database and check that the first table is a rowid table
        // only.
        if tab.swarm {
            tab.open_database(ctx, 0)?;
        } else {
            tab.source_check(ctx)?;
        }
        // Compose a CREATE TABLE statement and pass it to declare_vtab()
        let decl_sql = format!(
            "SELECT 'CREATE TABLE xyz('|| group_concat(quote(name) || ' ' || type, ', ')|| ')',\
             max((cid+1) * (type='INTEGER' COLLATE nocase AND pk=1))-1 \
             FROM pragma_table_info({}, ?)",
            fmt_big_q(Some(&tab.src[0].tab))
        );
        // unionvtab.c:1001-1018: prepare with unionPreparePrintf ("sql error: %s"), step ONCE
        // (not to SQLITE_DONE), declare_vtab on SQLITE_ROW, then unionFinalize (plain errmsg).
        // (the second argument of pragma_table_info is never bound: NULL)
        let mut i_pk = 0i64;
        if tab.swarm {
            let conn = tab.src[0].conn.as_ref().expect("open source");
            let mut st = conn.prepare(&decl_sql).map_err(sql_error)?;
            let step_res = st.step();
            let mut decl_res = Ok(());
            match step_res {
                Ok(StepResult::Row(row)) => {
                    let vals = row.into_values();
                    decl_res = match vals.first().and_then(text_of) {
                        Some(decl) => ctx.declare_vtab(&decl),
                        None => ctx.declare_vtab(""),
                    };
                    i_pk = vals.get(1).map_or(0, Value::to_integer_lossy);
                }
                Ok(StepResult::Done) => {}
                Err(e) => {
                    let _ = st.finalize();
                    return Err(e);
                }
            }
            let fin_res = st.finalize();
            decl_res?;
            fin_res?;
        } else {
            let mut st = prepare_main(ctx, &decl_sql)?;
            let stepped = lent(ctx, |l| l.step_stmt(&mut *st))?;
            let mut decl_res = Ok(());
            if let Ok(Some(row)) = &stepped {
                decl_res = match row.first().and_then(text_of) {
                    Some(decl) => ctx.declare_vtab(&decl),
                    None => ctx.declare_vtab(""),
                };
                i_pk = row.get(1).map_or(0, Value::to_integer_lossy);
            }
            let fin = lent(ctx, |l| l.finalize_stmt(st))?;
            stepped?;
            decl_res?;
            fin?;
        }
        Ok(i_pk as i32)
    }
}

impl VirtualTableModule for UnionvtabModule {
    fn name(&self) -> &str {
        if self.swarm { "swarmvtab" } else { "unionvtab" }
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn create(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.connect_impl(ctx, args)
    }

    fn connect(&self, ctx: &mut dyn VTabHostContext, args: &[String]) -> Result<Box<dyn VirtualTable>> {
        self.connect_impl(ctx, args)
    }
}

/// `UnionTab` as the host sees it
struct UnionTable {
    /// `iPK`: INTEGER PRIMARY KEY column, or -1
    i_pk: i32,
    tab: Shared,
}

impl VirtualTable for UnionTable {
    /// `unionBestIndex()`
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        let (mut i_eq, mut i_lt, mut i_gt) = (None, None, None);
        for (i, p) in info.constraints.iter().enumerate() {
            if p.usable && (p.i_column < 0 || p.i_column == self.i_pk) {
                match p.op {
                    VTabConstraintOp::Eq => i_eq = Some(i),
                    VTabConstraintOp::Le | VTabConstraintOp::Lt => i_lt = Some(i),
                    VTabConstraintOp::Ge | VTabConstraintOp::Gt => i_gt = Some(i),
                    _ => {}
                }
            }
        }
        if let Some(i) = i_eq {
            info.estimated_rows = 1;
            info.idx_flags = SQLITE_INDEX_SCAN_UNIQUE;
            info.estimated_cost = 3.0;
            info.idx_num = i32::from(VTabConstraintOp::Eq.c_code());
            info.constraint_usage[i].argv_index = 1;
            info.constraint_usage[i].omit = true;
        } else {
            let mut i_cons = 1;
            let mut idx_num = 0i32;
            let mut n_row: i64 = 1_000_000;
            if let Some(i) = i_lt {
                n_row /= 2;
                info.constraint_usage[i].argv_index = i_cons;
                i_cons += 1;
                info.constraint_usage[i].omit = true;
                idx_num |= i32::from(info.constraints[i].op.c_code());
            }
            if let Some(i) = i_gt {
                n_row /= 2;
                info.constraint_usage[i].argv_index = i_cons;
                info.constraint_usage[i].omit = true;
                idx_num |= i32::from(info.constraints[i].op.c_code());
            }
            info.estimated_rows = n_row;
            info.estimated_cost = 3.0 * n_row as f64;
            info.idx_num = idx_num;
        }
        Ok(())
    }

    /// `unionOpen()`
    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(UnionCursor {
            tab: Arc::clone(&self.tab),
            stmt: None,
            row: Vec::new(),
            i_max_rowid: 0,
            i_tab: 0,
            lazy: false,
            buffered: None,
        }))
    }

    /// `unionDisconnect()` of a table dropped with `DROP TABLE` (`xDestroy`).
    fn destroy(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        lock(&self.tab).disconnect_with(ctx);
        Ok(())
    }
}

/// The statement of a cursor (`UnionCsr.pStmt`).
enum CsrStmt {
    /// a statement of the main connection (unionvtab), stepped through the lent connection
    Main(Mutex<Box<dyn Any + Send>>),
    /// a statement of a source connection (swarmvtab)
    Source(Mutex<Statement>),
}

/// `UnionCsr`
struct UnionCursor {
    tab: Shared,
    /// `pStmt`
    stmt: Option<CsrStmt>,
    /// The row `pStmt` is on (`rowid, *`).
    row: Vec<Value>,
    /// `iMaxRowid`: last rowid to visit (swarmvtab)
    i_max_rowid: i64,
    /// `iTab`: index of the table `pStmt` reads
    i_tab: usize,
    lazy: bool,
    /// The rest of the scan, read at once when the host does not step the cursor itself.
    buffered: Option<(Vec<Vec<Value>>, usize)>,
}

impl UnionCursor {
    /// `unionFinalizeCsrStmt()`
    fn finalize_csr_stmt(&mut self, tab: &mut UnionTab, ctx: Option<&mut dyn VTabHostContext>) {
        if let Some(stmt) = self.stmt.take() {
            match (stmt, ctx) {
                (CsrStmt::Main(b), Some(ctx)) => {
                    let b = b.into_inner().unwrap_or_else(std::sync::PoisonError::into_inner);
                    let _ = lent(ctx, |l| l.finalize_stmt(b));
                }
                _ => {}
            }
            if tab.swarm {
                let src = &mut tab.src[self.i_tab];
                src.n_user -= 1;
                if src.n_user == 0 {
                    tab.closable.insert(0, self.i_tab);
                }
                let n_max = tab.n_max_open;
                tab.close_sources(n_max);
            }
        }
    }

    /// Steps `pStmt`: its next row, or `None` when it is done.
    fn step(&mut self, ctx: &mut dyn VTabHostContext) -> Result<Option<Vec<Value>>> {
        match self.stmt.as_mut().expect("statement") {
            CsrStmt::Main(b) => {
                let b = b.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner);
                lent(ctx, |l| l.step_stmt(&mut **b))?
            }
            CsrStmt::Source(m) => {
                let st = m.get_mut().unwrap_or_else(std::sync::PoisonError::into_inner);
                match st.step()? {
                    StepResult::Row(r) => Ok(Some(r.into_values())),
                    StepResult::Done => Ok(None),
                }
            }
        }
    }

    /// `unionPrepare()` of `sql` on the database of source `i` (the main connection for
    /// unionvtab), `pStmt` of the cursor.
    fn prepare(&mut self, ctx: &mut dyn VTabHostContext, tab: &UnionTab, i: usize, sql: &str) -> Result<()> {
        let stmt = if tab.swarm {
            let conn = tab.src[i].conn.as_ref().expect("open source");
            CsrStmt::Source(Mutex::new(conn.prepare(sql).map_err(sql_error)?))
        } else {
            CsrStmt::Main(Mutex::new(prepare_main(ctx, sql)?))
        };
        self.stmt = Some(stmt);
        Ok(())
    }

    /// `doUnionNext()`: whether it must be called again.
    fn do_union_next(&mut self, ctx: &mut dyn VTabHostContext, tab: &mut UnionTab) -> Result<bool> {
        match self.step(ctx) {
            Ok(Some(row)) => {
                self.row = row;
                return Ok(false);
            }
            Ok(None) => {
                self.finalize_csr_stmt(tab, Some(&mut *ctx));
                tab.flush_pending(ctx);
            }
            Err(e) => {
                // (sqlite3_finalize() returns the error of the step)
                self.finalize_csr_stmt(tab, Some(&mut *ctx));
                tab.flush_pending(ctx);
                return Err(e);
            }
        }
        if tab.swarm {
            self.i_tab += 1;
            if self.i_tab < tab.src.len() && self.i_max_rowid >= tab.src[self.i_tab].min {
                // It is necessary to scan the next table.
                let i = self.i_tab;
                tab.open_database(ctx, i)?;
                let src = &tab.src[i];
                let sql = format!(
                    "SELECT rowid, * FROM {} {} {}",
                    fmt_big_q(Some(&src.tab)),
                    if src.max > self.i_max_rowid { "WHERE _rowid_ <=" } else { "-- " },
                    self.i_max_rowid
                );
                self.prepare(ctx, tab, i, &sql)?;
                tab.incr_refcount(i);
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// `unionNext()`
    fn union_next(&mut self, ctx: &mut dyn VTabHostContext, tab: &mut UnionTab) -> Result<()> {
        while self.do_union_next(ctx, tab)? {}
        Ok(())
    }

    /// Reads the rest of the scan.
    fn drain(&mut self, ctx: &mut dyn VTabHostContext, tab: &mut UnionTab) -> Result<()> {
        let mut rows = Vec::new();
        while self.stmt.is_some() {
            rows.push(std::mem::take(&mut self.row));
            self.union_next(ctx, tab)?;
        }
        self.buffered = Some((rows, 0));
        Ok(())
    }

    fn current(&self) -> Option<&Vec<Value>> {
        match &self.buffered {
            Some((rows, pos)) => rows.get(*pos),
            None => self.stmt.as_ref().map(|_| &self.row),
        }
    }
}

impl Drop for UnionCursor {
    /// `unionClose()`
    fn drop(&mut self) {
        let tab = Arc::clone(&self.tab);
        let mut t = lock(&tab);
        self.finalize_csr_stmt(&mut t, None);
    }
}

impl VirtualCursor for UnionCursor {
    /// `unionFilter()`
    fn filter(
        &mut self,
        ctx: &mut dyn VTabHostContext,
        idx_num: i32,
        _idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        let (eq, le, lt, ge, gt) = (
            i32::from(VTabConstraintOp::Eq.c_code()),
            i32::from(VTabConstraintOp::Le.c_code()),
            i32::from(VTabConstraintOp::Lt.c_code()),
            i32::from(VTabConstraintOp::Ge.c_code()),
            i32::from(VTabConstraintOp::Gt.c_code()),
        );
        let mut i_min = i64::MIN;
        let mut i_max = i64::MAX;
        let mut b_zero = false;
        if idx_num == eq {
            i_min = args.first().map_or(0, Value::to_integer_lossy);
            i_max = i_min;
        } else {
            if idx_num & (le | lt) != 0 {
                i_max = args.first().map_or(0, Value::to_integer_lossy);
                if idx_num & lt != 0 {
                    if i_max == i64::MIN {
                        b_zero = true;
                    } else {
                        i_max -= 1;
                    }
                }
            }
            if idx_num & (ge | gt) != 0 {
                i_min = args.last().map_or(0, Value::to_integer_lossy);
                if idx_num & gt != 0 {
                    if i_min == i64::MAX {
                        b_zero = true;
                    } else {
                        i_min += 1;
                    }
                }
            }
        }
        let tab = Arc::clone(&self.tab);
        let mut t = lock(&tab);
        let t = &mut *t;
        self.buffered = None;
        self.finalize_csr_stmt(t, Some(&mut *ctx));
        t.flush_pending(ctx);
        if b_zero {
            return Ok(());
        }
        let mut sql = String::new();
        let mut rc: Result<()> = Ok(());
        for (i, s) in t.src.iter().enumerate() {
            if i_min > s.max || i_max < s.min {
                continue;
            }
            if !sql.is_empty() {
                sql.push_str(" UNION ALL ");
            }
            sql.push_str("SELECT rowid, * FROM ");
            if let Some(db) = &s.db {
                sql.push_str(&format!("'{}'.", fmt_q(db)));
            }
            sql.push_str(&fmt_big_q(Some(&s.tab)));
            if i_min == i_max {
                sql.push_str(&format!(" WHERE rowid={i_min}"));
            } else {
                let mut where_ = "WHERE";
                if i_min != i64::MIN && i_min > s.min {
                    sql.push_str(&format!(" WHERE rowid>={i_min}"));
                    where_ = "AND";
                }
                if i_max != i64::MAX && i_max < s.max {
                    sql.push_str(&format!(" {where_} rowid<={i_max}"));
                }
            }
            if t.swarm {
                self.i_tab = i;
                self.i_max_rowid = i_max;
                rc = t.open_database(ctx, i);
                break;
            }
        }
        if sql.is_empty() {
            return rc;
        }
        if rc.is_ok() {
            let i = self.i_tab;
            rc = self.prepare(ctx, t, i, &sql);
            if rc.is_ok() {
                t.incr_refcount(i);
            }
        }
        rc?;
        self.union_next(ctx, t)?;
        if !self.lazy {
            self.drain(ctx, t)?;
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
            let tab = Arc::clone(&self.tab);
            let mut t = lock(&tab);
            self.drain(ctx, &mut t)?;
        }
        Ok(())
    }

    /// `unionNext()` of a cursor the host does not run lazily: the rows were read by `filter`.
    fn next(&mut self) -> Result<()> {
        if let Some((rows, pos)) = &mut self.buffered {
            if *pos < rows.len() {
                *pos += 1;
            }
            return Ok(());
        }
        Err(SqliteError::misuse("unionNext() without a host"))
    }

    /// `unionNext()`
    fn next_ctx(&mut self, ctx: &mut dyn VTabHostContext) -> Result<()> {
        if self.buffered.is_some() {
            return self.next();
        }
        let tab = Arc::clone(&self.tab);
        let mut t = lock(&tab);
        let t = &mut *t;
        let r = self.union_next(ctx, t);
        t.flush_pending(ctx);
        r
    }

    /// `unionEof()`
    fn eof(&self) -> bool {
        self.current().is_none()
    }

    /// `unionColumn()`
    fn column(&self, col_idx: usize) -> Result<Value> {
        Ok(self.current().and_then(|r| r.get(col_idx + 1)).cloned().unwrap_or(Value::Null))
    }

    /// `unionRowid()`
    fn rowid(&self) -> Result<i64> {
        Ok(self.current().and_then(|r| r.first()).map_or(0, Value::to_integer_lossy))
    }
}
