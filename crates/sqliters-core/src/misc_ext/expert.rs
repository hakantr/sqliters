//! Port of SQLite's `ext/expert/sqlite3expert.c` & `sqlite3expert.h` (index recommendation engine).
//!
//! Preserves C's exact two-database architecture (`dbm` in-memory schema/candidate database with
//! `SQLITE_DBCONFIG_TRIGGER_EQP`, `dbv` in-memory virtual-table proxy database with the `"expert"`
//! module and authorizer), constraint/ORDER BY capture via `xBestIndex`, trigger cascading via
//! `temp.UNIQUE_TABLE_NAME`, candidate index hashing/naming, `sqlite_stat1` sampling and generation
//! via `sqlite_expert_rem()` / `sqlite_expert_sample()`, and `EXPLAIN QUERY PLAN` reporting.

use std::cmp::Ordering;
use std::sync::{Arc, Mutex};

use sqliters_types::{
    ErrorCode, FunctionFlags, Result, RuntimeValue, SQLITE_MAX_LENGTH, SqliteError,
    VTabConstraintOp, VTabHostContext, VTabIndexInfo, VTabIndexInfoCalls, VTabUpdateOperation,
    Value, VirtualCursor, VirtualTable, VirtualTableModule,
};

use crate::driver::{AuthorizerAction, AuthorizerResult};
use crate::execution_context::WindowAggregateInstance;
use crate::{Connection, Statement, StepResult};

/// `EXPERT_CONFIG_SAMPLE` (`sqlite3expert.h:58`).
pub const EXPERT_CONFIG_SAMPLE: i32 = 1;

/// `EXPERT_REPORT_*` (`sqlite3expert.h:155-158`).
pub const EXPERT_REPORT_SQL: i32 = 1;
pub const EXPERT_REPORT_INDEXES: i32 = 2;
pub const EXPERT_REPORT_PLAN: i32 = 3;
pub const EXPERT_REPORT_CANDIDATES: i32 = 4;

/// `UNIQUE_TABLE_NAME` (`sqlite3expert.c:55`).
const UNIQUE_TABLE_NAME: &str = "t592690916721053953805701627921227776";

/// Formats SQLite `vmprintf` string (supports `%Q`, `%w`, `%s`, `%lld`, etc.).
fn mprintf(fmt: &str, args: &[Value]) -> std::result::Result<String, String> {
    match sqliters_vdbe::printf::sqlite3_vmprintf(fmt.as_bytes(), args, SQLITE_MAX_LENGTH) {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(_) => Err("out of memory".to_owned()),
    }
}

/// `IdxConstraint` (`sqlite3expert.c:66-74`).
#[derive(Clone, Debug)]
struct IdxConstraint {
    z_coll: String,
    i_col: usize,
    b_desc: bool,
}

/// `IdxScan` (`sqlite3expert.c:79-87`).
///
/// `eq` and `range` are stored in C's prepended (LIFO) order (`pNext`), while `order` is stored
/// in query `ORDER BY` order (C prepends from `nOrderBy - 1` down to `0`).
#[derive(Clone, Debug)]
struct IdxScan {
    tab_idx: usize,
    order: Vec<IdxConstraint>,
    eq: Vec<IdxConstraint>,
    range: Vec<IdxConstraint>,
}

/// `IdxColumn` (`sqlite3expert.c:93-97`).
#[derive(Clone, Debug)]
struct IdxColumn {
    z_name: String,
    z_coll: String,
    is_pk: bool,
}

/// `IdxTable` (`sqlite3expert.c:98-103`).
#[derive(Clone, Debug)]
struct IdxTable {
    z_name: String,
    cols: Vec<IdxColumn>,
}

/// `IdxWrite` (`sqlite3expert.c:110-114`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct IdxWrite {
    tab_idx: usize,
    op: AuthorizerAction,
}

/// `IdxStatement` (`sqlite3expert.c:120-126`).
#[derive(Clone, Debug)]
struct IdxStatement {
    id: i32,
    z_sql: String,
    z_idx: Option<String>,
    z_eqp: Option<String>,
}

/// `IdxHash` (`sqlite3expert.c:139-151`): preserves exact C `pFirst` (LIFO prepend) iteration
/// order while deduplicating by exact byte key.
#[derive(Default, Debug)]
struct IdxHash {
    entries: Vec<IdxHashEntry>,
}

#[derive(Debug)]
struct IdxHashEntry {
    key: String,
    val: Option<String>,
    val2: Option<String>,
}

impl IdxHash {
    fn clear(&mut self) {
        self.entries.clear();
    }

    /// `idxHashAdd`: returns `true` if `key` already exists, else inserts and returns `false`.
    fn add(&mut self, key: &str, val: Option<&str>) -> bool {
        if self.entries.iter().any(|e| e.key == key) {
            return true;
        }
        self.entries.push(IdxHashEntry {
            key: key.to_owned(),
            val: val.map(str::to_owned),
            val2: None,
        });
        false
    }

    fn find_mut(&mut self, key: &str) -> Option<&mut IdxHashEntry> {
        self.entries.iter_mut().find(|e| e.key == key)
    }

    fn search(&self, key: &str) -> Option<&str> {
        self.entries.iter().find(|e| e.key == key).and_then(|e| e.val.as_deref())
    }

    /// Iterates in C's `pFirst` order (most recently added first).
    fn iter_lifo(&self) -> impl Iterator<Item = &IdxHashEntry> {
        self.entries.iter().rev()
    }
}

/// Shared state accessed by `ExpertModule`, `ExpertVtab`, `ExpertCsr`, and the `dbv` authorizer.
struct ExpertShared {
    db: Connection,
    /// `pTable` (stored in reverse-prepended order; lookup is by name so order does not matter).
    tables: Vec<IdxTable>,
    /// `pScan` (pushed as discovered; C prepends, so `scans.iter().rev()` is C's `pScan` order).
    scans: Vec<IdxScan>,
    /// `pWrite` (pushed as discovered; C prepends, so newly added entries are at the tail).
    writes: Vec<IdxWrite>,
}

/// `sqlite3expert` (`sqlite3expert.c:156-169`).
pub struct SqliteExpert {
    i_sample: i32,
    db: Connection,
    dbm: Connection,
    dbv: Connection,
    shared: Arc<Mutex<ExpertShared>>,
    statements: Vec<IdxStatement>,
    b_run: bool,
    h_idx: IdxHash,
    z_candidates: Option<String>,
}

/// Dummy aggregate/window accumulator for `registerUDFs` (`sqlite3expert.c:1909-1915`).
struct DummyAggregate;

impl WindowAggregateInstance for DummyAggregate {
    fn step(&mut self, _args: &[RuntimeValue]) -> Result<()> {
        Ok(())
    }
    fn value(&self) -> Result<RuntimeValue> {
        Ok(RuntimeValue::null())
    }
    fn inverse(&mut self, _args: &[RuntimeValue]) -> Result<()> {
        Ok(())
    }
    fn finalize(&mut self) -> Result<RuntimeValue> {
        Ok(RuntimeValue::null())
    }
}

/// `expertDequote()` (`sqlite3expert.c:329-350`).
fn expert_dequote(z_in: &str) -> String {
    let bytes = z_in.as_bytes();
    if bytes.len() >= 2 && bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'' {
        let mut out = String::with_capacity(bytes.len() - 2);
        let mut i = 1;
        while i + 1 < bytes.len() {
            if bytes[i] == b'\'' && i + 2 < bytes.len() && bytes[i + 1] == b'\'' {
                out.push('\'');
                i += 2;
            } else {
                out.push(bytes[i] as char);
                i += 1;
            }
        }
        out
    } else {
        z_in.to_owned()
    }
}

/// Virtual table module `"expert"` (`sqlite3expert.c:315-645`).
struct ExpertModule {
    shared: Arc<Mutex<ExpertShared>>,
}

struct ExpertVtab {
    shared: Arc<Mutex<ExpertShared>>,
    tab_idx: usize,
}

struct ExpertCsr {
    shared: Arc<Mutex<ExpertShared>>,
    tab_idx: usize,
    stmt: Option<Statement>,
    row: Option<Vec<Value>>,
}

impl VirtualTableModule for ExpertModule {
    fn name(&self) -> &str {
        "expert"
    }

    fn create(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        self.connect(ctx, args)
    }

    fn connect(
        &self,
        ctx: &mut dyn VTabHostContext,
        args: &[String],
    ) -> Result<Box<dyn VirtualTable>> {
        // sqlite3expert.c:379-396: argc==4 (module, db, table, arg0) -> args.len()==1.
        if args.len() != 1 {
            return Err(SqliteError::new(ErrorCode::Error, "internal error!"));
        }
        let tbl_name = ctx.table_name();
        let tab_idx = {
            let st = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            st.tables.iter().position(|t| t.z_name.eq_ignore_ascii_case(tbl_name))
        };
        let Some(tab_idx) = tab_idx else {
            return Err(SqliteError::new(
                ErrorCode::Error,
                format!("no such module: {}", self.name()),
            ));
        };
        let create_sql = expert_dequote(&args[0]);
        ctx.declare_vtab(&create_sql)?;
        Ok(Box::new(ExpertVtab {
            shared: Arc::clone(&self.shared),
            tab_idx,
        }))
    }
}

impl VirtualTable for ExpertVtab {
    fn best_index(&self, info: &mut VTabIndexInfo) -> Result<()> {
        info.estimated_cost = 1_000_000.0;
        Ok(())
    }

    fn best_index_calls(
        &self,
        info: &mut VTabIndexInfo,
        calls: &mut dyn VTabIndexInfoCalls,
    ) -> Result<()> {
        // sqlite3expert.c:423-491 (`expertBestIndex`)
        let mut st = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let tab = &st.tables[self.tab_idx];
        let mut scan = IdxScan {
            tab_idx: self.tab_idx,
            order: Vec::new(),
            eq: Vec::new(),
            range: Vec::new(),
        };
        let mut n = 0usize;

        for i in 0..info.constraints.len() {
            let cons = &info.constraints[i];
            if cons.usable
                && cons.i_column >= 0
                && (cons.i_column as usize) < tab.cols.len()
                && !tab.cols[cons.i_column as usize].is_pk
                && matches!(
                    cons.op,
                    VTabConstraintOp::Eq
                        | VTabConstraintOp::Gt
                        | VTabConstraintOp::Lt
                        | VTabConstraintOp::Ge
                        | VTabConstraintOp::Le
                )
            {
                let z_coll = calls.collation(i);
                let c = IdxConstraint {
                    z_coll,
                    i_col: cons.i_column as usize,
                    b_desc: false,
                };
                if cons.op == VTabConstraintOp::Eq {
                    scan.eq.insert(0, c);
                } else {
                    scan.range.insert(0, c);
                }
                n += 1;
                info.constraint_usage[i].argv_index = n;
            }
        }

        // sqlite3expert.c:471-484: prepend from nOrderBy-1 down to 0 -> forward order.
        for ob in &info.order_by {
            if ob.i_column >= 0 && (ob.i_column as usize) < tab.cols.len() {
                let i_col = ob.i_column as usize;
                scan.order.push(IdxConstraint {
                    z_coll: tab.cols[i_col].z_coll.clone(),
                    i_col,
                    b_desc: ob.desc,
                });
                n += 1;
            }
        }

        st.scans.push(scan);
        info.estimated_cost = 1_000_000.0 / (n + 1) as f64;
        Ok(())
    }

    fn open(&self) -> Result<Box<dyn VirtualCursor>> {
        Ok(Box::new(ExpertCsr {
            shared: Arc::clone(&self.shared),
            tab_idx: self.tab_idx,
            stmt: None,
            row: None,
        }))
    }

    fn update(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        _op: VTabUpdateOperation,
    ) -> Result<Option<i64>> {
        // sqlite3expert.c:493-504 (`expertUpdate`): no-op so DML compiles against dbv.
        Ok(Some(0))
    }
}

impl VirtualCursor for ExpertCsr {
    fn filter(
        &mut self,
        _ctx: &mut dyn VTabHostContext,
        _idx_num: i32,
        _idx_str: Option<&str>,
        _args: &[Value],
    ) -> Result<()> {
        // sqlite3expert.c:588-611 (`expertFilter`)
        self.stmt = None;
        self.row = None;
        let (db, z_name) = {
            let st = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                Connection { shared: Arc::clone(&st.db.shared) },
                st.tables[self.tab_idx].z_name.clone(),
            )
        };
        let sql = mprintf(
            "SELECT * FROM main.%Q WHERE sqlite_expert_sample()",
            &[Value::Text(z_name)],
        )
        .map_err(|msg| SqliteError::new(ErrorCode::NoMem, msg))?;
        let stmt = db.prepare(&sql)?;
        self.stmt = Some(stmt);
        self.next()
    }

    fn next(&mut self) -> Result<()> {
        // sqlite3expert.c:544-557 (`expertNext`)
        let Some(stmt) = self.stmt.as_mut() else {
            self.row = None;
            return Ok(());
        };
        match stmt.step() {
            Ok(StepResult::Row(r)) => {
                self.row = Some(r.into_values());
                Ok(())
            }
            Ok(StepResult::Done) => {
                self.stmt = None;
                self.row = None;
                Ok(())
            }
            Err(e) => {
                self.stmt = None;
                self.row = None;
                Err(e)
            }
        }
    }

    fn eof(&self) -> bool {
        self.row.is_none()
    }

    fn column(&self, col_idx: usize) -> Result<Value> {
        Ok(self
            .row
            .as_ref()
            .and_then(|r| r.get(col_idx))
            .cloned()
            .unwrap_or(Value::Null))
    }

    fn rowid(&self) -> Result<i64> {
        Ok(0)
    }
}

/// `idxIdentifierRequiresQuotes()` (`sqlite3expert.c:830-848`).
fn idx_identifier_requires_quotes(z_id: &str) -> bool {
    let b = z_id.as_bytes();
    if b.is_empty() {
        return true;
    }
    if b[0].is_ascii_digit() {
        return true;
    }
    if crate::qrf::keyword_check(z_id) {
        return true;
    }
    for &ch in b {
        if !(ch == b'_' || ch.is_ascii_alphanumeric()) {
            return true;
        }
    }
    false
}

/// `idxAppendColDefn()` (`sqlite3expert.c:854-882`).
fn idx_append_col_defn(
    out: &mut String,
    tab: &IdxTable,
    cons: &IdxConstraint,
) -> std::result::Result<(), String> {
    let col = &tab.cols[cons.i_col];
    if !out.is_empty() {
        out.push_str(", ");
    }
    if idx_identifier_requires_quotes(&col.z_name) {
        out.push_str(&mprintf("%Q", &[Value::Text(col.z_name.clone())])?);
    } else {
        out.push_str(&col.z_name);
    }
    if !col.z_coll.eq_ignore_ascii_case(&cons.z_coll) {
        if idx_identifier_requires_quotes(&cons.z_coll) {
            out.push_str(&mprintf(" COLLATE %Q", &[Value::Text(cons.z_coll.clone())])?);
        } else {
            out.push_str(" COLLATE ");
            out.push_str(&cons.z_coll);
        }
    }
    if cons.b_desc {
        out.push_str(" DESC");
    }
    Ok(())
}

/// Executes one or more SQL statements via `Connection::prepare` + `step` (matching C
/// `sqlite3_exec`, which calls `sqlite3_prepare_v2` and therefore triggers
/// `sqlite3_collation_needed` callbacks on `dbm`/`dbv`).
fn exec_sql(db: &Connection, mut sql: &str) -> std::result::Result<(), (ErrorCode, String)> {
    while !sql.is_empty() {
        let mut stmt = db.prepare(sql).map_err(|e| (e.code, e.message))?;
        let consumed = sql.len().saturating_sub(stmt.tail().len());
        if stmt.stmt.is_some() || stmt.c_explain.is_some() {
            loop {
                match stmt.step() {
                    Ok(StepResult::Row(_)) => {}
                    Ok(StepResult::Done) => break,
                    Err(e) => return Err((e.code, e.message)),
                }
            }
        }
        if consumed == 0 {
            break;
        }
        sql = &sql[consumed..];
    }
    Ok(())
}

/// `expertSchemaExec()` (`sqlite3expert.c:1381-1396`): execute only the first statement if `z_sql`
/// begins with `"cr"` (case-insensitive).
fn expert_schema_exec(db: &Connection, z_sql: &str) -> std::result::Result<(), String> {
    let b = z_sql.as_bytes();
    if b.len() >= 2 && b[0].eq_ignore_ascii_case(&b'c') && b[1].eq_ignore_ascii_case(&b'r') {
        let mut stmt = db.prepare(z_sql).map_err(|e| e.message)?;
        if stmt.stmt.is_some() || stmt.c_explain.is_some() {
            loop {
                match stmt.step() {
                    Ok(StepResult::Row(_)) => {}
                    Ok(StepResult::Done) => break,
                    Err(e) => return Err(e.message),
                }
            }
        }
    }
    Ok(())
}

/// `expertSchemaSql()` (`sqlite3expert.c:1505-1522`): ignore `"no such module:"` errors.
fn expert_schema_sql(db: &Connection, z_sql: &str) -> std::result::Result<(), String> {
    match expert_schema_exec(db, z_sql) {
        Ok(()) => Ok(()),
        Err(msg) if msg.starts_with("no such module:") => Ok(()),
        Err(msg) => Err(msg),
    }
}

/// `expertDbContainsObject()` (`sqlite3expert.c:1475-1492`).
fn expert_db_contains_object(db: &Connection, z_tab: &str) -> std::result::Result<bool, String> {
    let mut stmt = db
        .prepare("SELECT 1 FROM sqlite_schema WHERE name = ?")
        .map_err(|e| e.message)?;
    stmt.bind_text(1, z_tab).map_err(|e| e.message)?;
    match stmt.step() {
        Ok(StepResult::Row(_)) => Ok(true),
        Ok(StepResult::Done) => Ok(false),
        Err(e) => Err(e.message),
    }
}

/// `idxGetTableInfo()` (`sqlite3expert.c:668-750`).
fn idx_get_table_info(db: &Connection, z_tab: &str) -> std::result::Result<IdxTable, String> {
    let sql = mprintf("PRAGMA table_xinfo=%Q", &[Value::Text(z_tab.to_owned())])?;
    let mut stmt = db.prepare(&sql).map_err(|e| e.message)?;
    let mut raw_cols: Vec<(String, i64)> = Vec::new();
    let mut n_pk = 0usize;
    loop {
        match stmt.step() {
            Ok(StepResult::Row(r)) => {
                let vals = r.into_values();
                let z_col = match vals.get(1) {
                    Some(Value::Text(s)) => s.clone(),
                    Some(Value::Null) | None => return Err("SQL logic error".to_owned()),
                    Some(other) => other.to_text_lossy(),
                };
                let pk = vals.get(5).map_or(0, Value::to_integer_lossy);
                if pk > 0 {
                    n_pk += 1;
                }
                raw_cols.push((z_col, pk));
            }
            Ok(StepResult::Done) => break,
            Err(e) => return Err(e.message),
        }
    }

    let mut cols = Vec::with_capacity(raw_cols.len());
    for (z_col, pk) in raw_cols {
        let meta = db
            .table_column_metadata(Some("main"), z_tab, Some(&z_col))
            .map_err(|e| e.message)?;
        let z_coll = if meta.collation.is_empty() {
            "binary".to_owned()
        } else {
            meta.collation
        };
        cols.push(IdxColumn {
            z_name: z_col,
            z_coll,
            is_pk: pk == 1 && n_pk == 1,
        });
    }
    Ok(IdxTable {
        z_name: z_tab.to_owned(),
        cols,
    })
}

/// `useDummyCS` (`sqlite3expert.c:1901-1904`): register dummy collation on demand.
fn install_dummy_collation_needed(db: &Connection) {
    let weak = Arc::downgrade(&db.shared);
    db.set_collation_needed(Some(Arc::new(move |name: &str| {
        if let Some(shared) = weak.upgrade() {
            let conn = Connection { shared };
            let _ = conn.register_collation(name, |_, _| Ordering::Equal);
        }
    })));
}

/// `registerUDFs()` (`sqlite3expert.c:1921-1960`).
fn register_udfs(db_src: &Connection, db_dst: &Connection) -> std::result::Result<(), String> {
    let mut stmt = db_src
        .prepare(
            "SELECT name,type,enc,narg,flags \
             FROM pragma_function_list() \
             WHERE builtin==0",
        )
        .map_err(|e| e.message)?;
    loop {
        match stmt.step() {
            Ok(StepResult::Row(r)) => {
                let vals = r.into_values();
                let name = match vals.first() {
                    Some(Value::Text(s)) => s.clone(),
                    _ => continue,
                };
                let ftype = match vals.get(1) {
                    Some(Value::Text(s)) => s.clone(),
                    _ => continue,
                };
                let narg = vals.get(3).map_or(-1, Value::to_integer_lossy) as i32;
                let raw_flags = vals.get(4).map_or(0, Value::to_integer_lossy) as u32;
                let mask = FunctionFlags::DETERMINISTIC.0 | FunctionFlags::DIRECTONLY.0;
                let flags = FunctionFlags(raw_flags & mask);
                let res = match ftype.as_str() {
                    "w" => db_dst.create_window_function(&name, narg, flags, || {
                        Box::new(DummyAggregate)
                    }),
                    "a" => db_dst.create_aggregate_function(&name, narg, flags, || {
                        Box::new(DummyAggregate)
                    }),
                    "s" => db_dst.create_scalar_function(&name, narg, flags, |_| {
                        Ok(RuntimeValue::null())
                    }),
                    _ => Err(SqliteError::new(ErrorCode::Error, "unknown function type")),
                };
                res.map_err(|e| e.message)?;
            }
            Ok(StepResult::Done) => break,
            Err(e) => return Err(e.message),
        }
    }
    Ok(())
}

/// `idxFindCompatible()` (`sqlite3expert.c:892-950`).
fn idx_find_compatible(
    dbm: &Connection,
    z_tbl: &str,
    p_eq: &[IdxConstraint],
    p_tail: &[IdxConstraint],
) -> std::result::Result<bool, String> {
    let n_eq = p_eq.len();
    let sql = mprintf("PRAGMA index_list=%Q", &[Value::Text(z_tbl.to_owned())])?;
    let mut p_idx_list = dbm.prepare(&sql).map_err(|e| e.message)?;
    let mut eq_used = vec![false; n_eq];

    loop {
        let z_idx = match p_idx_list.step() {
            Ok(StepResult::Row(r)) => match r.into_values().get(1) {
                Some(Value::Text(s)) => s.clone(),
                _ => continue,
            },
            Ok(StepResult::Done) => break,
            Err(e) => return Err(e.message),
        };
        eq_used.fill(false);
        let mut b_match = true;
        let mut tail_pos = 0usize;

        let info_sql = mprintf("PRAGMA index_xInfo=%Q", &[Value::Text(z_idx)])?;
        let mut p_info = dbm.prepare(&info_sql).map_err(|e| e.message)?;
        loop {
            match p_info.step() {
                Ok(StepResult::Row(r)) => {
                    let vals = r.into_values();
                    let i_idx = vals.first().map_or(0, Value::to_integer_lossy) as usize;
                    let i_col = vals.get(1).map_or(-1, Value::to_integer_lossy);
                    let z_coll = vals.get(4).map_or_else(String::new, Value::to_text_lossy);
                    if i_idx < n_eq {
                        let mut found = false;
                        for (k, c) in p_eq.iter().enumerate() {
                            if !eq_used[k]
                                && i_col == c.i_col as i64
                                && c.z_coll.eq_ignore_ascii_case(&z_coll)
                            {
                                eq_used[k] = true;
                                found = true;
                                break;
                            }
                        }
                        if !found {
                            b_match = false;
                            break;
                        }
                    } else if let Some(t) = p_tail.get(tail_pos) {
                        if i_col != t.i_col as i64 || !t.z_coll.eq_ignore_ascii_case(&z_coll) {
                            b_match = false;
                            break;
                        }
                        tail_pos += 1;
                    }
                }
                Ok(StepResult::Done) => break,
                Err(e) => return Err(e.message),
            }
        }
        if b_match {
            return Ok(true);
        }
    }
    Ok(false)
}

/// `idxLargestIndex()` (`sqlite3expert.c:1656-1673`).
fn idx_largest_index(dbm: &Connection) -> std::result::Result<usize, String> {
    let mut stmt = dbm
        .prepare(
            "SELECT max(i.seqno) FROM \
               sqlite_schema AS s, \
               pragma_index_list(s.name) AS l, \
               pragma_index_info(l.name) AS i \
             WHERE s.type = 'table'",
        )
        .map_err(|e| e.message)?;
    match stmt.step() {
        Ok(StepResult::Row(r)) => {
            let v = r.into_values();
            let max_seq = v.first().map_or(0, Value::to_integer_lossy);
            // Note: in C `sqlite3_column_int(pMax, 0) + 1` returns 1 even when max is NULL (0+1);
            // wait: sqlite3expert.c:1668 does `*pnMax = sqlite3_column_int(pMax, 0) + 1;`!
            Ok((max_seq + 1).max(0) as usize)
        }
        Ok(StepResult::Done) => Ok(0),
        Err(e) => Err(e.message),
    }
}

/// State for `sqlite_expert_sample()` (`sqlite3expert.c:1582-1609`).
struct SampleCtx {
    i_target: i32,
    target: f64,
    n_row: f64,
    n_ret: f64,
}

impl SqliteExpert {
    /// `sqlite3_expert_new(db, &zErr)` (`sqlite3expert.c:1935-2009`).
    pub fn new(db: &Connection) -> std::result::Result<Self, String> {
        let db_handle = Connection { shared: Arc::clone(&db.shared) };
        let dbv = Connection::open_in_memory().map_err(|e| e.message)?;
        let dbm = Connection::open_in_memory().map_err(|e| e.message)?;
        dbm.db_config_trigger_eqp(Some(true));

        install_dummy_collation_needed(&dbm);
        install_dummy_collation_needed(&dbv);

        register_udfs(&db_handle, &dbm)?;
        register_udfs(&db_handle, &dbv)?;

        // Copy the entire schema of `db` into `dbm` (`sqlite3expert.c:1975-1991`).
        {
            let mut stmt = db_handle
                .prepare(
                    "SELECT sql, name, substr(sql,1,14)=='create virtual' COLLATE nocase \
                     FROM sqlite_schema WHERE substr(name,1,7)!='sqlite_' COLLATE nocase \
                     ORDER BY 3 DESC, rowid",
                )
                .map_err(|e| e.message)?;
            loop {
                match stmt.step() {
                    Ok(StepResult::Row(r)) => {
                        let vals = r.into_values();
                        let z_sql = match vals.first() {
                            Some(Value::Text(s)) => Some(s.clone()),
                            _ => None,
                        };
                        let z_name = match vals.get(1) {
                            Some(Value::Text(s)) => s.clone(),
                            _ => continue,
                        };
                        if let Some(sql) = z_sql
                            && !expert_db_contains_object(&dbm, &z_name)?
                        {
                            expert_schema_sql(&dbm, &sql)?;
                        }
                    }
                    Ok(StepResult::Done) => break,
                    Err(e) => return Err(e.message),
                }
            }
        }

        let shared = Arc::new(Mutex::new(ExpertShared {
            db: Connection { shared: Arc::clone(&db.shared) },
            tables: Vec::new(),
            scans: Vec::new(),
            writes: Vec::new(),
        }));

        // `idxCreateVtabSchema()` (`sqlite3expert.c:1524-1580`).
        dbv.register_module(Arc::new(ExpertModule {
            shared: Arc::clone(&shared),
        }))
        .map_err(|e| e.message)?;

        {
            let mut p_schema = db_handle
                .prepare(
                    "SELECT type, name, sql, 1, \
                            substr(sql,1,14)=='create virtual' COLLATE nocase \
                     FROM sqlite_schema \
                     WHERE type IN ('table','view') AND \
                           substr(name,1,7)!='sqlite_' COLLATE nocase \
                      UNION ALL \
                     SELECT type, name, sql, 2, 0 FROM sqlite_schema \
                     WHERE type = 'trigger' \
                       AND tbl_name IN(SELECT name FROM sqlite_schema WHERE type = 'view') \
                     ORDER BY 4, 5 DESC, 1",
                )
                .map_err(|e| e.message)?;
            loop {
                match p_schema.step() {
                    Ok(StepResult::Row(r)) => {
                        let vals = r.into_values();
                        let z_type = match vals.first() {
                            Some(Value::Text(s)) => s.clone(),
                            _ => continue,
                        };
                        let z_name = match vals.get(1) {
                            Some(Value::Text(s)) => s.clone(),
                            _ => continue,
                        };
                        let z_sql = match vals.get(2) {
                            Some(Value::Text(s)) => Some(s.clone()),
                            _ => None,
                        };
                        let b_virtual = vals.get(4).map_or(0, Value::to_integer_lossy) != 0;
                        if expert_db_contains_object(&dbv, &z_name)? {
                            continue;
                        }
                        let tb = z_type.as_bytes();
                        if tb.first() == Some(&b'v') || tb.get(1) == Some(&b'r') || b_virtual {
                            if let Some(sql) = z_sql {
                                expert_schema_sql(&dbv, &sql)?;
                            }
                        } else {
                            let tab = idx_get_table_info(&db_handle, &z_name)?;
                            let mut z_inner = "CREATE TABLE x(".to_owned();
                            for (i, col) in tab.cols.iter().enumerate() {
                                let sep = if i == 0 { "" } else { ", " };
                                z_inner.push_str(&mprintf(
                                    "%s%Q COLLATE %Q",
                                    &[
                                        Value::Text(sep.to_owned()),
                                        Value::Text(col.z_name.clone()),
                                        Value::Text(col.z_coll.clone()),
                                    ],
                                )?);
                            }
                            z_inner.push(')');
                            let z_outer = mprintf(
                                "CREATE VIRTUAL TABLE %Q USING expert(%Q)",
                                &[Value::Text(z_name), Value::Text(z_inner)],
                            )?;
                            shared
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .tables
                                .push(tab);
                            exec_sql(&dbv, &z_outer).map_err(|(_, m)| m)?;
                        }
                    }
                    Ok(StepResult::Done) => break,
                    Err(e) => return Err(e.message),
                }
            }
        }

        // Register `idxAuthCallback` on `dbv` (`sqlite3expert.c:1330-1365, 2000`).
        {
            let auth_shared = Arc::clone(&shared);
            dbv.set_authorizer(Some(Box::new(move |action, arg1, _arg2, db_name, _trigger| {
                if matches!(
                    action,
                    AuthorizerAction::Insert | AuthorizerAction::Update | AuthorizerAction::Delete
                ) && db_name.is_some_and(|d| d.eq_ignore_ascii_case("main"))
                    && let Some(tbl_name) = arg1
                {
                    let mut st = auth_shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    if let Some(tab_idx) =
                        st.tables.iter().position(|t| t.z_name.eq_ignore_ascii_case(tbl_name))
                    {
                        let entry = IdxWrite { tab_idx, op: action };
                        if !st.writes.contains(&entry) {
                            st.writes.push(entry);
                        }
                    }
                }
                AuthorizerResult::Ok
            })))
            .map_err(|e| e.message)?;
        }

        Ok(Self {
            i_sample: 100,
            db: db_handle,
            dbm,
            dbv,
            shared,
            statements: Vec::new(),
            b_run: false,
            h_idx: IdxHash::default(),
            z_candidates: None,
        })
    }

    /// `sqlite3_expert_config(p, EXPERT_CONFIG_SAMPLE, iVal)` (`sqlite3expert.c:2015-2033`).
    pub fn config_sample(&mut self, i_val: i32) {
        self.i_sample = i_val.clamp(0, 100);
    }

    /// `sqlite3_expert_sql(p, zSql, &zErr)` (`sqlite3expert.c:2038-2085`).
    pub fn add_sql(&mut self, z_sql: &str) -> std::result::Result<(), (ErrorCode, String)> {
        if self.b_run {
            return Err((
                ErrorCode::Misuse,
                ErrorCode::Misuse.as_str().to_owned(),
            ));
        }
        let scan_orig = self
            .shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scans
            .len();
        let stmt_orig = self.statements.len();

        let mut rest = z_sql;
        while !rest.is_empty() {
            // Ensure the provided statement compiles against the user's DB.
            if let Err(e) = self.db.prepare(rest) {
                self.rollback_add(scan_orig, stmt_orig);
                return Err((e.code, e.message));
            }
            match self.dbv.prepare(rest) {
                Ok(stmt) => {
                    let has_stmt = stmt.stmt.is_some() || stmt.c_explain.is_some();
                    if has_stmt {
                        let id = self.statements.len() as i32;
                        self.statements.push(IdxStatement {
                            id,
                            z_sql: stmt.sql().to_owned(),
                            z_idx: None,
                            z_eqp: None,
                        });
                    }
                    let consumed = rest.len().saturating_sub(stmt.tail().len());
                    if consumed == 0 {
                        break;
                    }
                    rest = &rest[consumed..];
                }
                Err(e) => {
                    self.rollback_add(scan_orig, stmt_orig);
                    return Err((e.code, e.message));
                }
            }
        }
        Ok(())
    }

    fn rollback_add(&mut self, scan_orig: usize, stmt_orig: usize) {
        self.shared
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .scans
            .truncate(scan_orig);
        self.statements.truncate(stmt_orig);
    }

    /// `idxProcessOneTrigger()` (`sqlite3expert.c:1398-1457`).
    fn process_one_trigger(&self, write: IdxWrite) -> std::result::Result<(), String> {
        let (z_tab, cols) = {
            let st = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            let t = &st.tables[write.tab_idx];
            (t.z_name.clone(), t.cols.clone())
        };
        let sel_sql = mprintf(
            "SELECT 'CREATE TEMP' || substr(sql, 7) FROM sqlite_schema \
             WHERE tbl_name = %Q AND type IN ('table', 'trigger') \
             ORDER BY type;",
            &[Value::Text(z_tab.clone())],
        )?;
        let mut p_select = self.db.prepare(&sel_sql).map_err(|e| e.message)?;
        loop {
            match p_select.step() {
                Ok(StepResult::Row(r)) => {
                    if let Some(Value::Text(z_create)) = r.into_values().first() {
                        expert_schema_exec(&self.dbv, z_create)?;
                    }
                }
                Ok(StepResult::Done) => break,
                Err(e) => return Err(e.message),
            }
        }

        let rename_sql = mprintf(
            "ALTER TABLE temp.%Q RENAME TO %Q",
            &[
                Value::Text(z_tab),
                Value::Text(UNIQUE_TABLE_NAME.to_owned()),
            ],
        )?;
        exec_sql(&self.dbv, &rename_sql).map_err(|(_, m)| m)?;

        let z_write = match write.op {
            AuthorizerAction::Insert => {
                let mut s = mprintf(
                    "INSERT INTO %Q VALUES(",
                    &[Value::Text(UNIQUE_TABLE_NAME.to_owned())],
                )?;
                for i in 0..cols.len() {
                    if i > 0 {
                        s.push_str(", ");
                    }
                    s.push('?');
                }
                s.push(')');
                s
            }
            AuthorizerAction::Update => {
                let mut s = mprintf(
                    "UPDATE %Q SET ",
                    &[Value::Text(UNIQUE_TABLE_NAME.to_owned())],
                )?;
                for (i, c) in cols.iter().enumerate() {
                    let sep = if i == 0 { "" } else { ", " };
                    s.push_str(&mprintf(
                        "%s%Q=?",
                        &[Value::Text(sep.to_owned()), Value::Text(c.z_name.clone())],
                    )?);
                }
                s
            }
            _ => mprintf(
                "DELETE FROM %Q",
                &[Value::Text(UNIQUE_TABLE_NAME.to_owned())],
            )?,
        };

        self.dbv.prepare(&z_write).map_err(|e| e.message)?;
        exec_sql(&self.dbv, &format!("DROP TABLE {UNIQUE_TABLE_NAME}")).map_err(|(_, m)| m)?;
        Ok(())
    }

    /// `idxProcessTriggers()` (`sqlite3expert.c:1459-1473`).
    fn process_triggers(&self) -> std::result::Result<(), String> {
        let mut done_len = 0usize;
        loop {
            let batch: Vec<IdxWrite> = {
                let st = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if st.writes.len() == done_len {
                    break;
                }
                // C prepends new writes to pWrite and walks pFirst..pEnd (LIFO within each wave).
                let slice: Vec<IdxWrite> = st.writes[done_len..].iter().rev().copied().collect();
                done_len = st.writes.len();
                slice
            };
            for w in batch {
                self.process_one_trigger(w)?;
            }
        }
        Ok(())
    }

    /// `idxCreateFromCons()` (`sqlite3expert.c:962-1041`).
    fn create_from_cons(
        &mut self,
        tab: &IdxTable,
        p_eq: &[IdxConstraint],
        p_tail: &[IdxConstraint],
    ) -> std::result::Result<(), String> {
        if (p_eq.is_empty() && p_tail.is_empty())
            || idx_find_compatible(&self.dbm, &tab.z_name, p_eq, p_tail)?
        {
            return Ok(());
        }

        let mut z_cols = String::new();
        for c in p_eq {
            idx_append_col_defn(&mut z_cols, tab, c)?;
        }
        for c in p_tail {
            idx_append_col_defn(&mut z_cols, tab, c)?;
        }

        let z_table = &tab.z_name;
        let quote_table = idx_identifier_requires_quotes(z_table);
        let mut h: u32 = 0;
        let mut collisions = 0u32;
        let mut z_name = String::new();
        while collisions < 500 {
            if collisions < 10 {
                // sqlite3expert.c:977: C signed char `h += ((h<<3) + zCols[i])`
                for &b in z_cols.as_bytes() {
                    let ch = i32::from(b as i8) as u32;
                    h = h.wrapping_add(h.wrapping_shl(3).wrapping_add(ch));
                }
                z_name = format!("{z_table}_idx_{h:08x}");
            } else {
                let mut rbytes = [0u8; 8];
                sqliters_types::prng::randomness(&mut rbytes);
                let u = u64::from_ne_bytes(rbytes);
                z_name = format!("{z_table}_idx_{u:x}");
            }
            let z_find = mprintf(
                "SELECT count(*) FROM sqlite_schema WHERE name=%Q AND type in ('index','table','view')",
                &[Value::Text(z_name.clone())],
            )?;
            let mut stmt = self.dbm.prepare(&z_find).map_err(|e| e.message)?;
            let cnt = match stmt.step() {
                Ok(StepResult::Row(r)) => r.into_values().first().map_or(0, Value::to_integer_lossy),
                Ok(StepResult::Done) => 0,
                Err(e) => return Err(e.message),
            };
            if cnt == 0 {
                collisions = 0;
                break;
            }
            collisions += 1;
        }
        if collisions != 0 {
            return Err("Cannot find a unique index name to propose.".to_owned());
        }

        let z_idx = if quote_table {
            mprintf(
                "CREATE INDEX \"%w\" ON \"%w\"(%s)",
                &[
                    Value::Text(z_name.clone()),
                    Value::Text(z_table.clone()),
                    Value::Text(z_cols),
                ],
            )?
        } else {
            format!("CREATE INDEX {z_name} ON {z_table}({z_cols})")
        };

        exec_sql(&self.dbm, &z_idx).map_err(|(_, m)| m)?;
        self.h_idx.add(&z_name, Some(&z_idx));
        Ok(())
    }

    /// `idxCreateFromWhere()` (`sqlite3expert.c:1054-1086`).
    fn create_from_where(
        &mut self,
        tab: &IdxTable,
        scan: &IdxScan,
        p_tail: &[IdxConstraint],
    ) -> std::result::Result<(), String> {
        let mut p1: Vec<IdxConstraint> = Vec::new();
        for con in &scan.eq {
            let in_p1 = p1.iter().any(|c| c.i_col == con.i_col);
            let in_tail = p_tail.iter().any(|c| c.i_col == con.i_col);
            if !in_p1 && !in_tail {
                // C prepends to `p1`, reversing `scan.eq` back to original constraint order.
                p1.insert(0, con.clone());
            }
        }
        self.create_from_cons(tab, &p1, p_tail)?;
        if p_tail.is_empty() {
            for con in &scan.range {
                let in_p1 = p1.iter().any(|c| c.i_col == con.i_col);
                if !in_p1 {
                    self.create_from_cons(tab, &p1, std::slice::from_ref(con))?;
                }
            }
        }
        Ok(())
    }

    /// `idxCreateCandidates()` (`sqlite3expert.c:1092-1104`).
    fn create_candidates(&mut self) -> std::result::Result<(), String> {
        let (tables, scans) = {
            let st = self.shared.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            (st.tables.clone(), st.scans.clone())
        };
        // C walks `pScan` in LIFO (prepended) order.
        for scan in scans.iter().rev() {
            let tab = &tables[scan.tab_idx];
            self.create_from_where(tab, scan, &[])?;
            if !scan.order.is_empty() {
                self.create_from_where(tab, scan, &scan.order)?;
            }
        }
        Ok(())
    }

    /// `idxBuildSampleTable()` (`sqlite3expert.c:1750-1763`).
    fn build_sample_table(&self, z_tab: &str) -> std::result::Result<(), (ErrorCode, Option<String>)> {
        exec_sql(&self.dbv, &format!("DROP TABLE IF EXISTS temp.{UNIQUE_TABLE_NAME}"))
            .map_err(|(c, m)| (c, Some(m)))?;
        let z_sql = mprintf(
            &format!("CREATE TABLE temp.{UNIQUE_TABLE_NAME} AS SELECT * FROM %Q"),
            &[Value::Text(z_tab.to_owned())],
        )
        .map_err(|m| (ErrorCode::NoMem, Some(m)))?;
        exec_sql(&self.dbv, &z_sql).map_err(|(c, m)| (c, Some(m)))?;
        Ok(())
    }

    /// `idxPopulateOneStat1()` (`sqlite3expert.c:1675-1748`).
    fn populate_one_stat1(
        &mut self,
        p_index_xinfo: &mut Statement,
        p_write_stat: &mut Statement,
        z_tab: &str,
        z_idx: &str,
    ) -> std::result::Result<(), (ErrorCode, Option<String>)> {
        let mut z_cols = String::new();
        let mut z_order = String::new();
        let mut n_col = 0usize;

        p_index_xinfo.bind_text(1, z_idx).map_err(|e| (e.code, None))?;
        let mut has_expr = false;
        loop {
            match p_index_xinfo.step() {
                Ok(StepResult::Row(r)) => {
                    let vals = r.into_values();
                    let Some(Value::Text(z_name)) = vals.first() else {
                        has_expr = true;
                        break;
                    };
                    let z_coll = vals.get(1).map_or_else(String::new, Value::to_text_lossy);
                    let comma = if z_cols.is_empty() { "" } else { ", " };
                    z_cols.push_str(
                        &mprintf(
                            "%sx.%Q IS sqlite_expert_rem(%d, x.%Q) COLLATE %Q",
                            &[
                                Value::Text(comma.to_owned()),
                                Value::Text(z_name.clone()),
                                Value::Integer(n_col as i64),
                                Value::Text(z_name.clone()),
                                Value::Text(z_coll),
                            ],
                        )
                        .map_err(|m| (ErrorCode::NoMem, Some(m)))?,
                    );
                    n_col += 1;
                    if !z_order.is_empty() {
                        z_order.push_str(", ");
                    }
                    z_order.push_str(&n_col.to_string());
                }
                Ok(StepResult::Done) => break,
                Err(e) => {
                    let _ = p_index_xinfo.reset();
                    return Err((e.code, None));
                }
            }
        }
        p_index_xinfo.reset().map_err(|e| (e.code, None))?;
        if has_expr {
            return Ok(());
        }

        let z_query = if self.i_sample == 100 {
            mprintf(
                "SELECT %s FROM %Q x ORDER BY %s",
                &[
                    Value::Text(z_cols),
                    Value::Text(z_tab.to_owned()),
                    Value::Text(z_order),
                ],
            )
            .map_err(|m| (ErrorCode::NoMem, Some(m)))?
        } else {
            mprintf(
                &format!("SELECT %s FROM temp.{UNIQUE_TABLE_NAME} x ORDER BY %s"),
                &[Value::Text(z_cols), Value::Text(z_order)],
            )
            .map_err(|m| (ErrorCode::NoMem, Some(m)))?
        };

        let db_rem = if self.i_sample == 100 { &self.db } else { &self.dbv };
        // sqlite3expert.c:1715: idxPrepareStmt sets *pzErr on prepare failure.
        let mut p_query = db_rem.prepare(&z_query).map_err(|e| (e.code, Some(e.message)))?;
        // sqlite3expert.c:1722-1746: step/finalize errors leave *pzErr NULL (idxFinalize).
        if let StepResult::Row(_) = p_query.step().map_err(|e| (e.code, None))? {
            let mut a_stat = vec![1i64; n_col + 1];
            loop {
                match p_query.step() {
                    Ok(StepResult::Row(r)) => {
                        let vals = r.into_values();
                        a_stat[0] += 1;
                        let mut i = 0usize;
                        while i < n_col {
                            if vals.get(i).map_or(0, Value::to_integer_lossy) == 0 {
                                break;
                            }
                            i += 1;
                        }
                        while i < n_col {
                            a_stat[i + 1] += 1;
                            i += 1;
                        }
                    }
                    Ok(StepResult::Done) => break,
                    Err(e) => return Err((e.code, None)),
                }
            }

            let s0 = a_stat[0];
            let mut z_stat = format!("{s0}");
            for &cnt in &a_stat[1..=n_col] {
                z_stat.push_str(&format!(" {}", (s0 + cnt / 2) / cnt));
            }

            p_write_stat.bind_text(1, z_tab).map_err(|e| (e.code, None))?;
            p_write_stat.bind_text(2, z_idx).map_err(|e| (e.code, None))?;
            p_write_stat.bind_text(3, &z_stat).map_err(|e| (e.code, None))?;
            let step_res = p_write_stat.step();
            let reset_res = p_write_stat.reset();
            step_res.map_err(|e| (e.code, None))?;
            reset_res.map_err(|e| (e.code, None))?;

            if let Some(entry) = self.h_idx.find_mut(z_idx) {
                entry.val2 = Some(z_stat);
            }
        }
        Ok(())
    }

    /// `idxPopulateStat1()` (`sqlite3expert.c:1772-1885`).
    fn populate_stat1(&mut self) -> std::result::Result<(), (ErrorCode, Option<String>)> {
        if self.i_sample == 0 {
            return Ok(());
        }
        let n_max = idx_largest_index(&self.dbm).map_err(|m| (ErrorCode::Error, Some(m)))?;
        if n_max == 0 {
            return Ok(());
        }

        exec_sql(&self.dbm, "ANALYZE; PRAGMA writable_schema=1")
            .map_err(|(c, m)| (c, Some(m)))?;

        let rem_slots = Arc::new(Mutex::new(vec![Value::Null; n_max + 1]));
        let sample_ctx = Arc::new(Mutex::new(SampleCtx {
            i_target: self.i_sample,
            target: f64::from(self.i_sample) / 100.0,
            n_row: 0.0,
            n_ret: 0.0,
        }));

        {
            let slots = Arc::clone(&rem_slots);
            let db_rem = if self.i_sample == 100 { &self.db } else { &self.dbv };
            db_rem
                .create_scalar_function("sqlite_expert_rem", 2, FunctionFlags::NONE, move |args| {
                    let i_slot = args[0].value.to_integer_lossy();
                    let mut guard = slots.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    if i_slot < 0 || (i_slot as usize) >= guard.len() {
                        return Err(SqliteError::new(ErrorCode::Error, "index out of range."));
                    }
                    let prev = std::mem::replace(&mut guard[i_slot as usize], args[1].value.clone());
                    Ok(RuntimeValue::plain(prev))
                })
                .map_err(|e| (e.code, Some(e.message)))?;
        }
        {
            let sctx = Arc::clone(&sample_ctx);
            self.db
                .create_scalar_function(
                    "sqlite_expert_sample",
                    0,
                    FunctionFlags::NONE,
                    move |_args| {
                        let mut ctx = sctx.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        let b_ret =
                            if ctx.n_row == 0.0 || (ctx.n_ret / ctx.n_row) <= ctx.target {
                                1
                            } else {
                            let mut rnd = [0u8; 2];
                            sqliters_types::prng::randomness(&mut rnd);
                            let v = i32::from(u16::from_ne_bytes(rnd));
                            i32::from((v % 100) <= ctx.i_target)
                        };
                        ctx.n_row += 1.0;
                        ctx.n_ret += f64::from(b_ret);
                        Ok(RuntimeValue::plain(Value::Integer(i64::from(b_ret))))
                    },
                )
                .map_err(|e| (e.code, Some(e.message)))?;
        }

        let res = (|| -> std::result::Result<(), (ErrorCode, Option<String>)> {
            let mut all_indexes: Vec<(i64, String, String)> = Vec::new();
            {
                let mut p_all = self
                    .dbm
                    .prepare(
                        "SELECT s.rowid, s.name, l.name FROM \
                           sqlite_schema AS s, \
                           pragma_index_list(s.name) AS l \
                         WHERE s.type = 'table'",
                    )
                    .map_err(|e| (e.code, Some(e.message)))?;
                loop {
                    match p_all.step() {
                        Ok(StepResult::Row(r)) => {
                            let vals = r.into_values();
                            let rowid = vals.first().map_or(0, Value::to_integer_lossy);
                            let Some(Value::Text(z_tab)) = vals.get(1) else { continue };
                            let Some(Value::Text(z_idx)) = vals.get(2) else { continue };
                            all_indexes.push((rowid, z_tab.clone(), z_idx.clone()));
                        }
                        Ok(StepResult::Done) => break,
                        Err(e) => return Err((e.code, None)),
                    }
                }
            }
            let mut p_xinfo = self
                .dbm
                .prepare("SELECT name, coll FROM pragma_index_xinfo(?) WHERE key")
                .map_err(|e| (e.code, Some(e.message)))?;
            let mut p_write = self
                .dbm
                .prepare("INSERT INTO sqlite_stat1 VALUES(?, ?, ?)")
                .map_err(|e| (e.code, Some(e.message)))?;

            let mut i_prev: i64 = -100_000;
            for (rowid, z_tab, z_idx) in all_indexes {
                if self.i_sample < 100 && i_prev != rowid {
                    {
                        let mut ctx = sample_ctx
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner);
                        ctx.target = f64::from(self.i_sample) / 100.0;
                        ctx.i_target = self.i_sample;
                        ctx.n_row = 0.0;
                        ctx.n_ret = 0.0;
                    }
                    self.build_sample_table(&z_tab)?;
                }
                self.populate_one_stat1(&mut p_xinfo, &mut p_write, &z_tab, &z_idx)?;
                i_prev = rowid;
            }
            if self.i_sample < 100 {
                exec_sql(&self.dbv, &format!("DROP TABLE IF EXISTS temp.{UNIQUE_TABLE_NAME}"))
                    .map_err(|(c, m)| (c, Some(m)))?;
            }
            Ok(())
        })();

        if res.is_ok() {
            exec_sql(&self.dbm, "ANALYZE sqlite_schema").map_err(|(c, m)| (c, Some(m)))?;
        }

        let _ = self.db.unregister_scalar_function("sqlite_expert_rem", 2);
        let _ = self.db.unregister_scalar_function("sqlite_expert_sample", 0);
        let _ = exec_sql(&self.db, &format!("DROP TABLE IF EXISTS temp.{UNIQUE_TABLE_NAME}"));
        res
    }

    /// `idxFindIndexes()` (`sqlite3expert.c:1270-1328`).
    fn find_indexes(&mut self) -> std::result::Result<(), String> {
        let mut h_stmt = IdxHash::default();
        // C iterates `pStatement` in prepended (LIFO) order; order of mutating distinct statements
        // does not matter, each statement keeps its own `id`.
        for stmt_info in &mut self.statements {
            h_stmt.clear();
            let eqp_sql = format!("EXPLAIN QUERY PLAN {}", stmt_info.z_sql);
            let mut p_explain = self.dbm.prepare(&eqp_sql).map_err(|e| e.message)?;
            loop {
                match p_explain.step() {
                    Ok(StepResult::Row(r)) => {
                        let vals = r.into_values();
                        let Some(Value::Text(z_detail)) = vals.get(3) else { continue };
                        let bytes = z_detail.as_bytes();
                        for i in 0..bytes.len() {
                            let z_idx = if i + 13 < bytes.len()
                                && &bytes[i..i + 13] == b" USING INDEX "
                            {
                                Some(&z_detail[i + 13..])
                            } else if i + 22 < bytes.len()
                                && &bytes[i..i + 22] == b" USING COVERING INDEX "
                            {
                                Some(&z_detail[i + 22..])
                            } else {
                                None
                            };
                            if let Some(rest) = z_idx {
                                let rb = rest.as_bytes();
                                let mut n_idx = 0usize;
                                while n_idx < rb.len()
                                    && !(rb[n_idx] == b' ' && rb.get(n_idx + 1) == Some(&b'('))
                                {
                                    n_idx += 1;
                                }
                                let idx_name = &rest[..n_idx];
                                if let Some(create_sql) = self.h_idx.search(idx_name) {
                                    h_stmt.add(create_sql, None);
                                }
                                break;
                            }
                        }
                        if !z_detail.starts_with('-') {
                            let buf = stmt_info.z_eqp.get_or_insert_with(String::new);
                            buf.push_str(z_detail);
                            buf.push('\n');
                        }
                    }
                    Ok(StepResult::Done) => break,
                    Err(e) => return Err(e.message),
                }
            }
            for entry in h_stmt.iter_lifo() {
                let buf = stmt_info.z_idx.get_or_insert_with(String::new);
                buf.push_str(&entry.key);
                buf.push_str(";\n");
            }
        }
        Ok(())
    }

    /// `sqlite3_expert_analyze(p, &zErr)` (`sqlite3expert.c:2087-2126`).
    #[cold]
    pub fn analyze(&mut self) -> std::result::Result<(), (ErrorCode, Option<String>)> {
        self.process_triggers().map_err(|m| (ErrorCode::Error, Some(m)))?;
        self.create_candidates().map_err(|m| (ErrorCode::Error, Some(m)))?;
        self.populate_stat1()?;

        let mut cand = String::new();
        for entry in self.h_idx.iter_lifo() {
            if let Some(val) = &entry.val {
                cand.push_str(val);
                cand.push(';');
                if let Some(val2) = &entry.val2 {
                    cand.push_str(" -- stat1: ");
                    cand.push_str(val2);
                }
                cand.push('\n');
            }
        }
        if !cand.is_empty() {
            self.z_candidates = Some(cand);
        }

        self.find_indexes().map_err(|m| (ErrorCode::Error, Some(m)))?;
        self.b_run = true;
        Ok(())
    }

    /// `sqlite3_expert_count(p)` (`sqlite3expert.c:2132-2136`).
    pub fn count(&self) -> usize {
        self.statements.len()
    }

    /// `sqlite3_expert_report(p, iStmt, eReport)` (`sqlite3expert.c:2141-2161`).
    pub fn report(&self, i_stmt: i32, e_report: i32) -> Option<&str> {
        if !self.b_run {
            return None;
        }
        let stmt = self.statements.iter().find(|s| s.id == i_stmt);
        match e_report {
            EXPERT_REPORT_SQL => stmt.map(|s| s.z_sql.as_str()),
            EXPERT_REPORT_INDEXES => stmt.and_then(|s| s.z_idx.as_deref()),
            EXPERT_REPORT_PLAN => stmt.and_then(|s| s.z_eqp.as_deref()),
            EXPERT_REPORT_CANDIDATES => self.z_candidates.as_deref(),
            _ => None,
        }
    }
}
