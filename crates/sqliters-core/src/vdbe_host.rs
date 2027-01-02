//! The connection as the port of C's virtual machine sees it (`sqliters_vdbe::vdbe`).
//!
//! Every statement runs on C's path: the program of `sqliters-codegen` runs on the port of
//! C's virtual machine. A statement the generator cannot handle yet fails with
//! "not ported: <kind>".
//! - `SQLITERS_VDBE_TRACE` prints `vm: <what> :: <sql>` on stderr for every prepared statement.

use std::sync::{Arc, atomic::AtomicI32};

use sqliters_btree::Btree;
use sqliters_codegen::PrepareResult;
use sqliters_pager::{LockingMode, PagerOpenOptions, TransactionState};
use sqliters_types::DatabaseKind;
use crate::stmt_class::StmtHead;
use sqliters_types::{
    AggregateStepId, Collation, DatabaseId, ErrorCode, ExecutionServices, Result, RuntimeValue, SqliteError, TextEncoding, Value,
};
use sqliters_vdbe::vdbe::{
    COLTYPE_ANY, COLTYPE_BLOB, COLTYPE_CUSTOM, COLTYPE_INT, COLTYPE_INTEGER, COLTYPE_REAL, COLTYPE_TEXT, TableColRt, TableRt, Vdbe,
    VdbeHost, unsupported_reason,
};
use sqliters_vdbe::vdbeaux::{COLNAME_NAME, FuncDef, KEYINFO_ORDER_DESC, Program, VdbeOp};
use sqliters_vdbe::vdbemem::{CollRt, Mem};
use sqliters_vdbe::vdbeaux::{P4, P4Vtab};

mod vacuum;
pub(crate) use vacuum::VacuumFail;

use crate::ConnectionInner;
use crate::exec_ctx::ExecContext;
use crate::db_set::DatabaseSet;
use crate::execution_context::{CollationRegistry, ExecutionContext, FunctionRegistry, ProgressTracker};
use crate::schema::TableSchema;

fn trace_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("SQLITERS_VDBE_TRACE").is_some())
}

fn trace(what: &str, sql: &str) {
    if trace_on() {
        let first: String = sql.chars().take(200).map(|c| if c == '\n' { ' ' } else { c }).collect();
        eprintln!("vm: {what} :: {first}");
    }
}

/// The program the machine runs for a read statement; `Err`: C's compile error.
pub(crate) fn machine_program_with_prepare(
    inner: &mut ConnectionInner,
    stmt: Option<&StmtHead>,
    raw_sql: &str,
    n_param: usize,
    bound_values: Option<&[Value]>,
    prepared: Option<PrepareResult>,
) -> Result<Option<Arc<Program>>> {
    if matches!(stmt, Some(StmtHead::Pragma { schema: Some(schema), name, value: Some(_) })
        if schema.eq_ignore_ascii_case("main") && name.eq_ignore_ascii_case("quick_check"))
    {
        // (the statement was prepared once, first: that result is the program)
        let Some(result) = prepared else { return Ok(None); };
        let _ = raw_sql;
        return match result {
            PrepareResult::Program(program)
                if program.read_only && program.btree_mask == 1 && program.n_var as usize == n_param
                    && unsupported_reason(&program).is_none() =>
            {
                Ok(Some(Arc::new(*program)))
            }
            // (pragma.c: sqlite3LocateTable() of the argument failed - "no such table:
            // main.<name>", the database's own name - the error of the prepare)
            PrepareResult::Error { code, message, offset } => Err(SqliteError::with_extended(code, message)
                .with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET })),
            _ => Ok(None),
        };
    }
    read_machine_program(inner, stmt, raw_sql, n_param, bound_values, prepared)
}

fn has_declared_unique_sort_key(db_set: &DatabaseSet, root: u32, keys: &[VdbeOp]) -> bool {
    let schema = &db_set.main_slot().schema;
    if !schema.loaded || db_set.writable_schema_effective() {
        return false;
    }
    let Some(table) = schema.tables.iter().find(|table| table.root_pgno == root) else {
        return false;
    };
    // Generated columns can change the mapping from OP_Column to the declaration.
    if table.without_rowid || table.columns.iter().any(|column| column.generated.is_some()) {
        return false;
    }
    schema.indexes.iter().any(|index| {
        index.unique && index.root_pgno > 1 && !index.has_where
            && index.table_name.eq_ignore_ascii_case(&table.name)
            && !index.columns.is_empty()
            && index.columns.iter().all(|part| {
                !part.is_expr && part.sort_order.collation == Collation::Binary
                    && part.sort_order.custom_collation.is_none()
                    && part.col_idx.is_some_and(|column| {
                        table.columns.get(column).is_some_and(|column| column.not_null.is_some())
                            && keys.iter().any(|key| usize::try_from(key.p2).ok() == Some(column))
                    })
            })
    })
}

fn has_worker_sort_table_key(db_set: &DatabaseSet, encoding: TextEncoding, read: &VdbeOp, keys: &[VdbeOp]) -> bool {
    let Ok(root) = u32::try_from(read.p2) else { return false };
    if matches!(read.p4, P4::Int32(_)) {
        return has_declared_unique_sort_key(db_set, root, keys);
    }
    binary_without_rowid_sort_table(db_set, encoding, read).is_some_and(|table| {
        let count = table.without_rowid_pk_cols.len();
        count == keys.len() && (0..count).all(|slot| {
            keys.iter().any(|key| usize::try_from(key.p2).ok() == Some(slot))
        })
    })
}

fn binary_without_rowid_sort_table<'a>(
    db_set: &'a DatabaseSet,
    encoding: TextEncoding,
    read: &VdbeOp,
) -> Option<&'a TableSchema> {
    let root = u32::try_from(read.p2).ok()?;
    let P4::KeyInfo(primary) = &read.p4 else { return None };
    let schema = &db_set.main_slot().schema;
    if !schema.loaded || db_set.writable_schema_effective() {
        return None;
    }
    let table = schema.tables.iter().find(|table| table.root_pgno == root && table.without_rowid)?;
    let fields = &table.without_rowid_pk_cols;
    let n_cols = table.columns.len();
    if usize::from(primary.n_key_field) != fields.len()
        || usize::from(primary.n_all_field) != n_cols || primary.enc != encoding as u8
        || primary.a_sort_flags.len() != n_cols || primary.a_coll.len() != n_cols
        || fields.len() > n_cols
        || primary.a_coll.iter().flatten().any(|coll| {
            !coll.name.eq_ignore_ascii_case("BINARY") || coll.enc != primary.enc
        })
        || table.columns.iter().any(|column| column.generated.is_some())
        || primary.a_sort_flags[fields.len()..].iter().any(|&flag| flag != 0)
    {
        return None;
    }
    let binary_primary_key = fields.iter().enumerate().all(|(slot, part)| {
        let flags = if part.sort_order.desc { KEYINFO_ORDER_DESC } else { 0 };
        !part.is_expr && part.sort_order.collation == Collation::Binary
            && part.sort_order.custom_collation.is_none() && primary.a_sort_flags[slot] == flags
            && part.col_idx.is_some_and(|column| {
                table.columns.get(column).is_some_and(|column| column.not_null.is_some())
                    && table.physical_record_slot(column) == slot
            })
    });
    binary_primary_key.then_some(table)
}

fn has_stock_sorter_collation(collations: &CollationRegistry, name: &str) -> bool {
    collations.has_registration_comparator(name) && collations.get_custom(name).is_none()
}

fn read_machine_program(
    inner: &mut ConnectionInner, stmt: Option<&StmtHead>, raw_sql: &str, _n_param: usize, bound_values: Option<&[Value]>,
    precompiled: Option<PrepareResult>,
) -> Result<Option<Arc<Program>>> {
    // (a SELECT, or a pragma whose program only reads: integrity_check, page_count,
    // freelist_count, the header values, table_info, ...)
    match stmt {
        Some(StmtHead::Select) => {}
        Some(stmt @ StmtHead::Pragma { .. })
            if crate::stmt_class::classify_stmt_category(stmt) == crate::stmt_class::StmtCategory::Read => {}
        _ => return Ok(None),
    }
    // (sqlite3_prepare: the program of C's code generator is the statement's, or its error is
    // the prepare's - sqlite3Reprepare() of a statement with bound values gives the planner
    // those values, sqlite3VdbeGetBoundValue())
    let prepared = precompiled.unwrap_or_else(|| match bound_values {
        Some(values) => crate::cgen::c_prepare_bound(inner, raw_sql, values).0,
        None => crate::cgen::c_prepare(inner, raw_sql).0,
    });
    match prepared {
        PrepareResult::Program(p) => {
            if p.explain != 0 {
                return Ok(None);
            }
            trace("machine", raw_sql);
            Ok(Some(Arc::new(*p)))
        }
        PrepareResult::Error { code, message, offset } => {
            trace(&format!("machine: C compile error: {message}"), raw_sql);
            let e = SqliteError::with_extended(code, message);
            Err(e.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }))
        }
        PrepareResult::Unsupported(why) => {
            trace(&format!("not ported: generator: {why}"), raw_sql);
            Ok(None)
        }
    }
}

/// What C's compile result decides for a statement that writes, with the switch on.
pub(crate) enum WriteRoute {
    /// No program: the statement fails with "not ported" (a statement kind or a
    /// connection state the generator / the machine does not support yet).
    NoProgram,
    /// C's program: the machine runs it inside the core's write statement.
    Program(Arc<Program>),
    /// C's compile error (`sqlite3_prepare` fails): message and byte offset (-1: none).
    Error { code: i32, message: String, offset: i32 },
}

/// `PRAGMA optimize`: pragma.c codes an OP_SqlExec of "ANALYZE ..." for each table that needs
/// it (after sqlite3BeginWriteOperation), so it runs as a write program
pub(crate) fn is_optimize_pragma(stmt: Option<&StmtHead>) -> bool {
    matches!(stmt, Some(StmtHead::Pragma { name, .. }) if name.eq_ignore_ascii_case("optimize"))
}

pub(crate) fn machine_write_program(
    inner: &mut ConnectionInner,
    stmt: Option<&StmtHead>,
    raw_sql: &str,
    bound_values: Option<&[Value]>,
    prepared: Option<(PrepareResult, bool)>,
) -> (WriteRoute, bool) {
    if !stmt.is_some_and(StmtHead::is_write_program_kind) && !is_optimize_pragma(stmt) {
        return (WriteRoute::NoProgram, false);
    }
    // (sqlite3Reprepare() sets pParse->pReprepare: the values bound so far are what
    // sqlite3VdbeGetBoundValue() returns while the statement is coded again)
    let (r, loaded) = match prepared {
        Some(done) => done,
        None => {
            let (r, _, loaded) = match bound_values {
                Some(values) => crate::cgen::c_prepare_bound(inner, raw_sql, values),
                None => crate::cgen::c_prepare(inner, raw_sql),
            };
            (r, loaded)
        }
    };
    let route = match r {
        PrepareResult::Program(p) => {
            if p.explain != 0 {
                return (WriteRoute::NoProgram, loaded);
            }
            if let Some(why) = sqliters_vdbe::vdbe::unsupported_reason_write(&p) {
                trace(&format!("fallback: {why}"), raw_sql);
                return (WriteRoute::NoProgram, loaded);
            }
            // (a virtual table the program scans gets C's idxNum / idxStr / argv through
            // VirtualCursor::filter_c: every module of the core takes C's plan there, D35)
            // (with SQLITE_ENABLE_PREUPDATE_HOOK the table copy is `OP_RowData` + `OP_Insert`
            // with OPFLAG_APPEND instead of `OP_RowCell`: insert.c:3416)
            let xfer_coded = p.a_op.iter().any(|op| op.opcode == sqliters_vdbe::opcodes::OP_RowCell)
                || (sqliters_types::preupdate_hook_enabled()
                    && p.a_op.windows(3).any(|w| {
                        w[0].opcode == sqliters_vdbe::opcodes::OP_RowData
                            && w[0].p3 == 1
                            && w[1..].iter().any(|n| {
                                n.opcode == sqliters_vdbe::opcodes::OP_Insert && n.p2 == w[0].p2 && n.p5 & (0x08 | 0x40) != 0
                            })
                    }));
            if xfer_coded {
                // insert.c xferOptimization: "#ifdef SQLITE_TEST sqlite3_xferopt_count++" (the
                // transfer is coded)
                inner.db_set.record_xferopt();
            }
            trace("machine", raw_sql);
            WriteRoute::Program(Arc::new(*p))
        }
        PrepareResult::Error { code, message, offset } => {
            // A function the core's library has and the generator's function table does not
            // (testfixture functions of `enable_test_functions`): the core runs the statement.
            if let Some(name) = message.strip_prefix("no such function: ")
                && (inner.functions.has_scalar_name(name)
                    || inner.functions.has_aggregate_name(name)
                    || sqliters_vdbe::builtin_scalar_flags(name, inner.runtime.enable_test_functions).is_some())
            {
                trace(&format!("fallback: generator error: {message}"), raw_sql);
                return (WriteRoute::NoProgram, loaded);
            }
            trace(&format!("machine: C compile error: {message}"), raw_sql);
            WriteRoute::Error { code, message, offset }
        }
        PrepareResult::Unsupported(why) => {
            trace(&format!("fallback: generator: {why}"), raw_sql);
            WriteRoute::NoProgram
        }
    };
    (route, loaded)
}

/// The names of the result columns of `prog` (`sqlite3_column_name`), when it has them all.
pub(crate) fn column_names(prog: &Program) -> Option<Vec<String>> {
    let n = usize::from(prog.n_res_column);
    let alloc = usize::from(prog.n_res_alloc);
    let mut out = Vec::with_capacity(n);
    for i in 0..n {
        out.push(prog.a_col_name.get(i + COLNAME_NAME * alloc)?.clone()?);
    }
    Some(out)
}

/// The declared types of the result columns (`COLNAME_DECLTYPE`, sqlite3_column_decltype).
pub(crate) fn column_decltypes(prog: &Program) -> Vec<Option<String>> {
    let n = usize::from(prog.n_res_column);
    let alloc = usize::from(prog.n_res_alloc);
    (0..n)
        .map(|i| {
            prog.a_col_name
                .get(i + sqliters_vdbe::vdbeaux::COLNAME_DECLTYPE * alloc)
                .cloned()
                .flatten()
        })
        .collect()
}

/// Column metadata string from `a_col_name[col_idx + slot * n_res_alloc]`
/// (`vdbeapi.c:1675-1717`: `COLNAME_DATABASE`, `COLNAME_TABLE`, `COLNAME_COLUMN`).
#[cfg(feature = "column-metadata")]
pub(crate) fn column_meta_slot(prog: &Program, col_idx: usize, slot: usize) -> Option<String> {
    let n = usize::from(prog.n_res_column);
    if col_idx >= n {
        return None;
    }
    let alloc = usize::from(prog.n_res_alloc);
    prog.a_col_name.get(col_idx + slot * alloc).cloned().flatten()
}

/// The connection as the machine sees it for one `sqlite3_step`.
/// The tables whose row estimate C's live table objects raised while an alter.c function
/// parsed a CREATE INDEX (`sqlite3DefaultRowEst()`): see `DbSlot::c_rowest_tables`.
fn note_rowest_tables(db_set: &mut DatabaseSet, rowest: Vec<(usize, String)>) {
    for (i_db, table) in rowest {
        if let Some(slot) = db_set.slot_mut(DatabaseId(i_db)) {
            slot.c_rowest_tables.insert(table);
        }
    }
}

pub(crate) struct MachineHost<'a> {
    inner: &'a mut ConnectionInner,
    prepared_functions: Option<&'a FunctionRegistry>,
    scoped_connection: Option<&'a Arc<crate::ConnectionShared>>,
    sort_worker_conn_id: Option<u64>,
    pub encoding: TextEncoding,
}

impl<'a> MachineHost<'a> {
    /// (rtreecheck() needs the connection's statement context: Program::needs_connection
    /// runs such a program on WriteHost)
    fn call_rtreecheck(&mut self, _args: &[RuntimeValue], marker: SqliteError) -> Result<RuntimeValue> {
        Err(marker)
    }

    pub(crate) fn new(inner: &'a mut ConnectionInner) -> MachineHost<'a> {
        let encoding = inner.effective_encoding();
        MachineHost {
            inner,
            prepared_functions: None,
            scoped_connection: None,
            sort_worker_conn_id: None,
            encoding,
        }
    }

    fn dbs(&mut self) -> &mut DatabaseSet {
        &mut self.inner.db_set
    }

    /// The connection a callback of the running statement is lent (None: it can not be).
    fn lent_connection(&self) -> Option<Arc<crate::ConnectionShared>> {
        self.scoped_connection.map(Arc::clone)
    }

    fn host_inner(&mut self) -> &mut ConnectionInner {
        self.inner
    }

    fn colls(&self) -> &CollationRegistry {
        &self.inner.collations
    }

    fn prog(&mut self) -> &mut ProgressTracker {
        &mut self.inner.progress
    }

    fn prog_ref(&self) -> &ProgressTracker {
        &self.inner.progress
    }

    fn intr(&self) -> &std::sync::atomic::AtomicBool {
        &self.inner.active_interrupt_flag
    }

    /// `db->mallocFailed = 1` (`sqlite3OomFault`, malloc.c:834-839) and, as a statement is
    /// running (`db->nVdbeExec>0`), `db->u1.isInterrupted = 1`.
    fn set_malloc_failed(&self) {
        if let Some(shared) = self.scoped_connection
            && shared.in_vfs_callback.load(std::sync::atomic::Ordering::SeqCst)
        {
            shared.malloc_failed.store(true, std::sync::atomic::Ordering::SeqCst);
            self.intr().store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn fts5_aux(&mut self, name: &str, _args: &[RuntimeValue]) -> Result<RuntimeValue> {
        // (a program with virtual tables runs on WriteHost)
        Err(SqliteError::new(ErrorCode::Error, format!("unable to use function {name} in the requested context")))
    }

    #[inline]
    fn ensure_stmt_timestamp(&mut self) {
        if self.inner.runtime.stmt_timestamp_ms.is_none() {
            self.inner.runtime.stmt_timestamp_ms = Some(self.inner.db_set.current_unix_millis());
        }
    }

    fn svc(&mut self) -> ExecutionContext<'_> {
        ExecutionContext {
            interrupt_flag: &self.inner.active_interrupt_flag,
            runtime: &self.inner.runtime,
            encoding: self.encoding,
            functions: self.prepared_functions.unwrap_or(&self.inner.functions),
            collations: &self.inner.collations,
            progress: &mut self.inner.progress,
            strict_subtype: self.inner.strict_subtype,
        }
    }

    fn call_scoped_function(
        &mut self, func: &FuncDef, args: &[RuntimeValue],
    ) -> Option<Result<RuntimeValue>> {
        let shared = self.scoped_connection?;
        if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0 {
            return None;
        }
        let invocation = self.prepared_functions.unwrap_or(&self.inner.functions)
            .scoped_scalar(&func.name, args.len())?;
        crate::call_scoped_scalar_in_session(shared, self.inner, invocation, args)
    }

    fn agg_step_scoped(&mut self, id: usize, args: &[RuntimeValue]) -> Result<()> {
        let Some(mut slot) = self
            .inner
            .progress
            .open_accumulators
            .get_mut(id)
            .and_then(Option::take)
        else {
            return Err(SqliteError::misuse("aggregate step on unopened accumulator"));
        };
        let res = if let Some(shared) = self.scoped_connection {
            let mut session = crate::ScopedScalarSession {
                shared,
                inner: &mut *self.inner,
            };
            slot.step_scoped(args, Some(&mut session))
        } else {
            slot.step_scoped(args, None)
        };
        if let Some(cell) = self.inner.progress.open_accumulators.get_mut(id) {
            *cell = Some(slot);
        }
        res
    }

    fn agg_finalize_scoped(&mut self, id: usize) -> Result<RuntimeValue> {
        let Some(slot) = self
            .inner
            .progress
            .open_accumulators
            .get_mut(id)
            .and_then(Option::take)
        else {
            return Err(SqliteError::misuse("aggregate finalize on unopened accumulator"));
        };
        let strict = self.inner.strict_subtype;
        if let Some(shared) = self.scoped_connection {
            let mut session = crate::ScopedScalarSession {
                shared,
                inner: &mut *self.inner,
            };
            slot.finalize_scoped(strict, Some(&mut session))
        } else {
            slot.finalize_scoped(strict, None)
        }
    }

    fn call_load_extension(&mut self, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        if !self.inner.load_ext_sql_enabled {
            return Err(SqliteError::new(ErrorCode::Error, "not authorized"));
        }
        let file = args[0].value.to_text_lossy();
        let proc_name = args.get(1).and_then(|v| match &v.value {
            Value::Null => None,
            other => Some(other.to_text_lossy()),
        });
        crate::load_extension_in_inner(self.inner, &file, proc_name.as_deref())?;
        Ok(RuntimeValue::plain(Value::Null))
    }

    fn custom_collation_impl(&mut self, coll: &CollRt, a: &[u8], b: &[u8]) -> Result<i32> {
        if let Some(shared) = self.scoped_connection
            && let Some(callback) = self.inner.collations.get_scoped(&coll.name)
        {
            return crate::call_scoped_collation_in_session(shared, self.inner, &callback, a, b);
        }
        Ok((coll.cmp)(a, b))
    }
}

fn pure_datetime_location(context: u16) -> &'static str {
    use sqliters_codegen::consts::{NC_GenCol, NC_IsCheck};

    let context = i32::from(context);
    if context & NC_IsCheck != 0 {
        "a CHECK constraint"
    } else if context & NC_GenCol != 0 {
        "a generated column"
    } else {
        "an index"
    }
}

/// The methods of [`VdbeHost`] that are the same for a statement that reads
/// ([`MachineHost`]) and one that writes ([`WriteHost`]).
macro_rules! host_common {
    () => {
        fn get_meta(&mut self, i_db: usize, i_cookie: i32) -> Result<u32> {
            let Some(bt) = self.btree(i_db) else {
                return Ok(0);
            };
            let h = bt.pager().header();
            // "*pMeta = get4byte(&pBt->pPage1->aData[36 + idx*4])", BTREE_DATA_VERSION apart
            Ok(match i_cookie {
                0 => h.total_freelist_pages,
                1 => h.schema_cookie,
                2 => h.schema_format,
                3 => h.default_cache_size as u32,
                4 => h.largest_root_btree_page,
                5 => if h.text_encoding_unset {
                    0
                } else if h.text_encoding_stored != 0 {
                    h.text_encoding_stored
                } else {
                    h.text_encoding
                },
                6 => h.user_version as u32,
                7 => h.incremental_vacuum_mode,
                8 => h.application_id as u32,
                15 => bt.data_version(),
                _ => return Err(SqliteError::new(ErrorCode::Internal, "vdbe: OP_ReadCookie of this cookie is not ported")),
            })
        }

        fn btree_last_page(&mut self, i_db: usize) -> Result<u32> {
            // btreePagecount(p->pBt)
            Ok(self.btree(i_db).map_or(0, |bt| bt.pager().page_count()))
        }

        fn btree_max_page_count(&mut self, i_db: usize, mx_page: u32) -> Result<u32> {
            // sqlite3BtreeMaxPageCount(): the limit is the pager's (pager.c:3929)
            let Some(bt) = self.dbs().slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) else {
                return Ok(crate::db_set::SQLITE_MAX_PAGE_COUNT);
            };
            Ok(bt.pager_mut().max_page_count(mx_page))
        }

        fn find_collation(&mut self, name: &str) -> Option<CollRt> {
            let mut collation = self.colls().get_custom(name).map(CollRt::from_custom)?;
            collation.scoped = self.colls().get_scoped(name).is_some();
            Some(collation)
        }

        fn index_search_enter(&mut self, i_db: usize, root: u32) {
            self.dbs().index_searches.push((i_db, root));
        }

        fn index_search_leave(&mut self) {
            self.dbs().index_searches.pop();
        }

        fn enter_vdbe_exec(&mut self) {
            self.dbs().recursion.enter_vdbe_exec();
        }

        fn leave_vdbe_exec(&mut self) {
            self.dbs().recursion.leave_vdbe_exec();
        }

        fn check_recursion_init(&mut self) -> Result<()> {
            self.dbs().recursion.check_exec_init()
        }

        fn index_search_rollback_conflict(&mut self) -> Result<()> {
            if self.dbs().index_searches.is_empty() {
                return Ok(());
            }
            Err(SqliteError::new(
                ErrorCode::Misuse,
                "cannot roll back while a collating function is running in an index search",
            ))
        }

        fn index_search_conflict(&mut self, i_db: usize, root: u32) -> Result<()> {
            let searches = &self.dbs().index_searches;
            if searches.is_empty() || !searches.contains(&(i_db, root)) {
                return Ok(());
            }
            Err(SqliteError::new(
                ErrorCode::Misuse,
                "cannot write a b-tree while a collating function is running in a search of it",
            ))
        }

        fn call_function(&mut self, func: &FuncDef, args: &[RuntimeValue]) -> Result<RuntimeValue> {
            // SQLITE_FUNC_EPHEM: the FuncDef xFindFunction of a virtual table returned
            // (sqlite3VtabOverloadFunction); FTS5's auxiliary functions run on the cursor
            // their first argument names (fts5ApiCallback)
            if func.func_flags & 0x0010 != 0
                && self.dbs().vtab_registry().fts5_aux_registry().has_auxiliary(&func.name)
            {
                return self.fts5_aux(&func.name, args);
            }
            if let Some(result) = self.call_scoped_function(func, args) {
                return result;
            }
            if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0
                && func.name.eq_ignore_ascii_case("load_extension")
                && (args.len() == 1 || args.len() == 2)
            {
                return self.call_load_extension(args);
            }
            #[cfg(feature = "filestat")]
            if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0
                && func.name.eq_ignore_ascii_case("sqlite_filestat")
                && args.len() == 1
            {
                let schema = args[0].value.to_text_lossy();
                let json = self
                    .dbs()
                    .find_db_id(&schema)
                    .and_then(|id| self.dbs().slot(id))
                    .and_then(|s| s.btree.as_ref())
                    .map_or_else(|| "{}".to_owned(), |bt| bt.pager().filestat_json());
                return Ok(RuntimeValue::plain(Value::Text(json)));
            }
            #[cfg(feature = "walstat")]
            if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0
                && func.name.eq_ignore_ascii_case("sqlite_walstat")
                && args.len() == 1
            {
                let schema = args[0].value.to_text_lossy();
                let json = self
                    .dbs()
                    .find_db_id(&schema)
                    .and_then(|id| self.dbs().slot(id))
                    .and_then(|s| s.btree.as_ref())
                    .map_or_else(|| "{}".to_owned(), |bt| bt.pager().wal_stat_json());
                return Ok(RuntimeValue::plain(Value::Text(json)));
            }
            if func.name.eq_ignore_ascii_case("like") {
                let svc = self.svc();
                if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0 {
                    let values: Vec<Value> = args.iter().map(RuntimeValue::value_with_raw_text).collect();
                    return sqliters_vdbe::eval_registered_like(&values, svc.runtime, false).map(RuntimeValue::plain);
                }
                return svc.functions.call_scalar_bound(
                    &func.name, (func.n_arg >= 0).then_some(func.n_arg as usize),
                    args, svc.runtime, svc.strict_subtype,
                );
            }
            if is_datetime_builtin(&func.name) {
                self.ensure_stmt_timestamp();
            }
            match self.svc().call_scalar(&func.name, args) {
                // rtreecheck(): rtreeCheckTable runs SQL of its own on the connection
                Err(e) if e.code == ErrorCode::Internal && e.message == "__sqliters_builtin_rtreecheck__" => {
                    self.call_rtreecheck(args, e)
                }
                r => r,
            }
        }

        fn call_pure_function(
            &mut self,
            func: &FuncDef,
            args: &[RuntimeValue],
            context: u16,
        ) -> Result<RuntimeValue> {
            if is_datetime_builtin(&func.name) {
                self.ensure_stmt_timestamp();
            }
            let svc = self.svc();
            if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0
                && svc.functions.find_scalar(&func.name, args.len()).is_none()
                && let Some(result) = sqliters_vdbe::functions::eval_pure_datetime(
                    &func.name, args, svc.runtime, pure_datetime_location(context),
                )
            {
                return result;
            }
            self.call_function(func, args)
        }

        fn call_function_with_auxiliary_data(
            &mut self,
            func: &FuncDef,
            args: &[RuntimeValue],
            pure_context: Option<u16>,
            auxiliary_data: &mut sqliters_vdbe::function_aux::FunctionAuxData<'_>,
        ) -> Result<RuntimeValue> {
            // json.c: jsonCacheInsert()/jsonCacheSearch() keep the parse cache in the
            // statement's auxdata under JSON_CACHE_ID.
            #[cfg(feature = "x-json-strict-keys")]
            let _json_strict_scope = if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0
                && sqliters_types::json::is_json_function_name(&func.name)
            {
                let strict = (self.host_inner().x_flags
                    & sqliters_types::xflags::XFLAG_JSON_STRICT_KEYS)
                    != 0;
                Some(sqliters_types::json::JsonStrictKeysScope::enter(strict))
            } else {
                None
            };
            let json_cache = if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0
                && sqliters_types::json::is_json_function_name(&func.name)
            {
                let (handle, stored) = match auxiliary_data.get_keyed::<sqliters_types::json::JsonCacheHandle>(
                    sqliters_types::json::JSON_CACHE_ID,
                ) {
                    Some(h) => (std::sync::Arc::clone(h), true),
                    None => (sqliters_types::json::JsonCacheHandle::default(), false),
                };
                Some((handle.clone(), stored, sqliters_types::json::JsonCacheScope::enter(handle)))
            } else {
                None
            };
            let svc = self.svc();
            if let Some(result) = svc.functions.call_scalar_with_auxiliary_data(
                &func.name, args, svc.strict_subtype, auxiliary_data,
            ) {
                return match result {
                    // rtreecheck(): rtreeCheckTable runs SQL of its own on the connection
                    Err(e) if e.code == ErrorCode::Internal && e.message == "__sqliters_builtin_rtreecheck__" => {
                        self.call_rtreecheck(args, e)
                    }
                    r => r,
                };
            }
            let r = match pure_context {
                Some(context) => self.call_pure_function(func, args, context),
                None => self.call_function(func, args),
            };
            if let Some((handle, stored, scope)) = json_cache {
                drop(scope);
                let used = !handle.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_empty();
                if !stored && used {
                    auxiliary_data.set_keyed(sqliters_types::json::JSON_CACHE_ID, handle);
                }
            }
            r
        }

        fn agg_open(&mut self, func: &FuncDef, n_arg: usize) -> Result<usize> {
            Ok(self.svc().agg_open(&func.name, n_arg)?.0)
        }

        fn agg_step(&mut self, id: usize, args: &[RuntimeValue]) -> Result<()> {
            if self
                .host_inner()
                .progress
                .open_accumulators
                .get(id)
                .and_then(Option::as_ref)
                .is_some_and(crate::execution_context::OpenAccumulatorSlot::needs_scoped_sql)
            {
                return self.agg_step_scoped(id, args);
            }
            self.svc().agg_step(AggregateStepId(id), args)
        }

        fn agg_inverse(&mut self, id: usize, args: &[RuntimeValue]) -> Result<()> {
            self.svc().agg_inverse(AggregateStepId(id), args)
        }

        fn agg_value(&mut self, id: usize) -> Result<RuntimeValue> {
            self.svc().agg_value(AggregateStepId(id))
        }

        fn agg_finalize(&mut self, id: usize) -> Result<RuntimeValue> {
            if self
                .host_inner()
                .progress
                .open_accumulators
                .get(id)
                .and_then(Option::as_ref)
                .is_some_and(crate::execution_context::OpenAccumulatorSlot::needs_scoped_sql)
            {
                return self.agg_finalize_scoped(id);
            }
            self.svc().agg_finalize(AggregateStepId(id))
        }

        fn open_ephemeral(&mut self) -> Result<Btree> {
            // vdbe.c OP_OpenEphemeral: sqlite3BtreeOpen(db->pVfs, 0, db, ..., BTREE_OMIT_JOURNAL
            // | BTREE_SINGLE, ... | SQLITE_OPEN_DELETEONCLOSE | SQLITE_OPEN_TRANSIENT_DB): a
            // temporary database, in memory when sqlite3TempInMemory(db), otherwise a private
            // file the pager opens through the VFS when its cache spills.
            if self.dbs().temp_store().is_memory() {
                let opts = PagerOpenOptions {
                    lock_geometry: Some(self.dbs().lock_geometry()),
                    // sqlite3BtreeOpen: a new transient database takes SQLITE_DEFAULT_PAGE_SIZE
                    // (btree.c:2640-2660), the same default an attached database gets.
                    default_page_size: self.dbs().attach_page_size(),
                    db_kind: Some(DatabaseKind::PrivateTemporary),
                    temp_in_memory: true,
                    ..PagerOpenOptions::default()
                };
                let mut bt = Btree::open_private_temporary(Arc::clone(self.dbs().disk_vfs()), opts)?;
                let _ = bt.pager_mut().set_locking_mode(LockingMode::Exclusive);
                bt.mark_single();
                bt.begin_write()?;
                return Ok(bt);
            }
            let opts = PagerOpenOptions {
                lock_geometry: Some(self.dbs().lock_geometry()),
                // sqlite3BtreeOpen: a new transient database takes SQLITE_DEFAULT_PAGE_SIZE
                // (btree.c:2640-2660), the same default an attached database gets.
                default_page_size: self.dbs().attach_page_size(),
                ..PagerOpenOptions::default()
            };
            let mut index = Btree::open_transient_index(Arc::clone(self.dbs().disk_vfs()), opts)?;
            index.mark_single();
            index.begin_write()?;
            Ok(index)
        }

        fn check_interrupt(&mut self) -> Result<()> {
            if self.intr().load(std::sync::atomic::Ordering::SeqCst) {
                return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
            }
            Ok(())
        }

        fn interrupt_connection(&mut self) {
            self.intr().store(true, std::sync::atomic::Ordering::SeqCst);
        }

        fn oom_fault(&mut self) {
            self.set_malloc_failed();
        }

        fn progress_ops(&self) -> u64 {
            self.prog_ref().interval()
        }

        fn progress_invoke(&mut self) -> Result<bool> {
            let shared = self.lent_connection();
            self.host_inner().call_progress_handler(shared.as_ref())
        }

        fn table_info(&mut self, name: &str) -> Option<Arc<TableRt>> {
            // (the operand carries the name only: the table is looked up as sqlite3FindTable
            // does — TEMP before MAIN, then the attached databases; OP_TypeCheck is coded for
            // STRICT tables only)
            let n = self.dbs().slot_count();
            let order = [1usize, 0].into_iter().chain(2..n);
            for i in order {
                let Some(slot) = self.dbs().slot(DatabaseId(i)) else {
                    continue;
                };
                if slot.btree.is_none() {
                    continue;
                }
                if let Some(t) = slot.schema.tables.iter().find(|t| t.strict && t.name.eq_ignore_ascii_case(name)) {
                    let cols = t
                        .columns
                        .iter()
                        .map(|c| TableColRt {
                            name: c.name.clone(),
                            affinity: match c.affinity {
                                sqliters_types::TypeAffinity::Blob => 0x41,
                                sqliters_types::TypeAffinity::Text => 0x42,
                                sqliters_types::TypeAffinity::Numeric => 0x43,
                                sqliters_types::TypeAffinity::Integer => 0x44,
                                sqliters_types::TypeAffinity::Real => 0x45,
                            },
                            // sqlite3StdType[]: the standard type names of a STRICT table
                            e_ctype: match c.type_name.to_ascii_uppercase().as_str() {
                                "ANY" => COLTYPE_ANY,
                                "BLOB" => COLTYPE_BLOB,
                                "INT" => COLTYPE_INT,
                                "INTEGER" => COLTYPE_INTEGER,
                                "REAL" => COLTYPE_REAL,
                                "TEXT" => COLTYPE_TEXT,
                                _ => COLTYPE_CUSTOM,
                            },
                            generated: c.generated.is_some(),
                            is_virtual: c.generated == Some(false),
                        })
                        .collect();
                    return Some(Arc::new(TableRt { name: t.name.clone(), cols }));
                }
            }
            None
        }

        fn index_expr_mask(&mut self, i_db: usize, name: &str) -> u64 {
            // sqlite3VdbeFindIndexKey: "for(ii=0; ii<MIN(pIdx->nColumn, BMS); ii++){ iCol =
            // pIdx->aiColumn[ii]; if( iCol==XN_EXPR || (iCol>=0 && (pIdx->pTable->aCol[iCol]
            // .colFlags & COLFLAG_VIRTUAL)) ) mask |= MASKBIT(ii); }" (the trailing rowid / PRIMARY
            // KEY columns of an index are never expressions or generated columns)
            let Some(slot) = self.dbs().slot(DatabaseId(i_db)) else {
                return 0;
            };
            let Some(ix) = slot.schema.indexes.iter().find(|ix| ix.name.eq_ignore_ascii_case(name)) else {
                return 0;
            };
            let tab = slot.schema.tables.iter().find(|t| t.name.eq_ignore_ascii_case(&ix.table_name));
            let mut mask = 0u64;
            for (ii, ic) in ix.columns.iter().enumerate().take(64) {
                let is_virtual = match ic.col_idx {
                    None => true,
                    Some(ci) => tab
                        .and_then(|t| t.columns.get(ci))
                        .is_some_and(|c| c.generated == Some(false)),
                };
                if is_virtual {
                    mask |= 1u64 << ii;
                }
            }
            mask
        }

        fn sorter_vfs(&mut self) -> Option<Arc<dyn sqliters_vfs::Vfs>> {
            Some(Arc::clone(self.dbs().disk_vfs()))
        }

        fn sorter_spill_sink(&mut self) -> Option<Arc<std::sync::atomic::AtomicU64>> {
            Some(Arc::clone(&self.dbs().sorter_spill))
        }

        fn sorter_worker_threads(&mut self) -> i32 {
            self.dbs().worker_threads_limit
        }

        fn sorter_has_stock_collation(&self, name: &str) -> bool {
            has_stock_sorter_collation(self.colls(), name)
        }

        fn sorter_mmap_limit(&mut self) -> i32 {
            self.dbs().sorter_mmap_limit()
        }

        #[cfg(feature = "test-diagnostics")]
        fn take_window_sort_reserve_fault(&mut self) -> bool {
            self.dbs().take_window_sort_reserve_fault()
        }

        fn share_sorter_mmap_limit(&mut self) -> Option<Arc<AtomicI32>> {
            Some(self.dbs().share_sorter_mmap_limit())
        }

        fn sorter_config(&mut self) -> (i64, i64, bool) {
            let bt = self.dbs().main_btree();
            if bt.holds_mutex() {
                (i64::from(bt.pager().page_size()), i64::from(bt.cache_size()), self.dbs().temp_store().is_memory())
            } else {
                let first_held = self.dbs().slots().iter().find_map(|s| s.btree.as_ref().filter(|b| b.holds_mutex()));
                match first_held {
                    Some(b) => (i64::from(b.pager().page_size()), i64::from(b.cache_size()), self.dbs().temp_store().is_memory()),
                    None => (i64::from(self.dbs().attach_page_size()), -2000, self.dbs().temp_store().is_memory()),
                }
            }
        }

        fn journal_mode_name(&mut self, i_db: usize) -> &'static str {
            self.btree(i_db).map_or("delete", |bt| bt.pager().journal_mode().as_str())
        }

        fn enter_no_vtab_exec(&mut self) {
            self.dbs().n_no_vtab_exec += 1;
        }

        fn leave_no_vtab_exec(&mut self) {
            self.dbs().n_no_vtab_exec = self.dbs().n_no_vtab_exec.saturating_sub(1);
        }
    };
}

impl VdbeHost for MachineHost<'_> {
    fn call_custom_collation(&mut self, coll: &CollRt, a: &[u8], b: &[u8]) -> Result<i32> {
        self.custom_collation_impl(coll, a, b)
    }

    /// alter.c's SQL functions on the connection's schema
    fn alter_function(&mut self, name: &str, args: &[sqliters_vdbe::vdbemem::Mem]) -> Result<sqliters_vdbe::vdbemem::Mem> {
        // (sqlite3_prepare() inside the function runs sqlite3ReadSchema(): a schema the running
        // statement cleared is read here, prepare.c:392-404)
        self.inner.c_read_pending_schema_rows()?;
        let inner = &*self.inner;
        let fk = &inner.deferred_fk_suspects;
        let misses = std::cell::RefCell::new(Vec::new());
        let (r, rowest) = crate::cgen::run_alter_function(
            &crate::cgen::DbState::of_inner(inner),
            &inner.functions,
            &inner.collations,
            fk.n_deferred_cons > 0 || fk.n_deferred_imm_cons > 0,
            name,
            args,
            &misses,
        );
        note_rowest_tables(&mut self.inner.db_set, rowest);
        r
    }

    fn c_expire_stamp(&self, btree_mask: u32) -> Option<u64> {
        Some(self.inner.db_set.c_expire_stamp(btree_mask))
    }

    fn c_writer_expire_stamp(&self) -> Option<u64> {
        Some(self.inner.db_set.c_writer_expire_seq())
    }

    fn vtab_in_sync(&self) -> bool {
        self.inner.db_set.vtab_in_sync()
    }

    /// `sqlite3ExpirePreparedStatements(db, iCode)` (OP_Expire with P1 0)
    fn expire_prepared_statements(&mut self, advisory: bool) {
        if advisory {
            self.inner.advisory_expire_generation += 1;
        } else {
            self.inner.db_set.c_expire_all();
        }
    }

    fn query_only(&self) -> bool {
        self.inner.db_set.c_query_only()
    }
    fn no_vtab_exec(&self) -> bool {
        self.inner.db_set.n_no_vtab_exec > 0
    }
    fn binary_sorter_worker_threads(&mut self) -> i32 {
        self.dbs().worker_threads_limit
    }

    fn find_worker_sort_collation(&mut self, name: &str) -> Option<CollRt> {
        let conn_id = self.sort_worker_conn_id?;
        let mut collation = self.inner.collations.get_custom(name)?;
        let compare = Arc::clone(&collation.comparator);
        collation.comparator = Arc::new(move |left, right| {
            // Keep the connection gate's callback rules on a PMA thread too.
            let _active = (!crate::is_conn_active_on_current_thread(conn_id))
                .then(|| crate::ActiveConnStackGuard::push(conn_id));
            compare(left, right)
        });
        let scoped = self.inner.collations.get_scoped(name).is_some();
        let mut rt = CollRt::from_custom(collation);
        rt.scoped = scoped;
        Some(rt)
    }

    fn like_pattern_limit(&self) -> usize {
        self.inner
            .runtime
            .like_pattern_limit
            .map_or(sqliters_types::SQLITE_MAX_LIKE_PATTERN_LENGTH, |l| l.max(0) as usize)
    }

    fn x_flags(&self) -> u32 {
        self.inner.x_flags
    }

    #[cfg(feature = "x-resource-governor")]
    fn query_limits(&self) -> (Option<u64>, Option<std::time::Duration>, Option<u64>, Option<usize>) {
        self.inner.query_limits_tuple()
    }

    #[cfg(feature = "x-reader-timeout")]
    fn is_reader_timed_out(&self) -> bool {
        self.inner.is_reader_timed_out()
    }

    #[cfg(feature = "x-reader-timeout")]
    fn release_timed_out_readers(&mut self) {
        self.inner.release_timed_out_readers();
    }

    fn limit_length(&self) -> i32 {
        self.inner.runtime.effective_length_limit()
    }

    fn sorter_has_worker_table_key(&self, read: &VdbeOp, keys: &[VdbeOp]) -> bool {
        self.inner.db_set.main_slot().btree.as_ref()
            .is_some_and(|btree| btree.transaction_state() != TransactionState::Open)
            && has_worker_sort_table_key(&self.inner.db_set, self.encoding, read, keys)
    }

    fn sorter_has_declared_unique_key(&self, root: u32, keys: &[VdbeOp]) -> bool {
        self.inner.db_set.main_slot().btree.as_ref()
            .is_some_and(|btree| btree.transaction_state() != TransactionState::Open)
            && has_declared_unique_sort_key(&self.inner.db_set, root, keys)
    }


    fn text_encoding(&self) -> TextEncoding { self.encoding }
    fn btree(&mut self, i_db: usize) -> Option<&mut Btree> {
        self.inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut())
    }

    fn read_uncommitted(&self) -> bool {
        self.inner.db_set.c_flags_toggled() & sqliters_codegen::consts::SQLITE_ReadUncommit != 0
    }
    fn stat4_opt_enabled(&self) -> bool {
        (self.inner.c_test_optimization_disable_mask & sqliters_codegen::consts::SQLITE_Stat4) == 0
    }
    #[cfg(feature = "stmt-scanstatus")]
    fn stmt_scanstatus_enabled(&self) -> bool {
        sqliters_types::stmt_scanstatus_enabled()
            && (self.inner.db_set.c_flags_toggled()
                & sqliters_codegen::consts::SQLITE_StmtScanStatus)
                != 0
    }
    fn vdbe_trace_enabled(&self) -> bool {
        sqliters_types::debug_enabled()
            && (self.inner.db_set.c_flags_toggled() & sqliters_codegen::consts::SQLITE_VdbeTrace)
                != 0
    }
    fn table_lock(&mut self, i_db: usize, table: i32, write: bool) -> Result<()> {
        match self.inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) {
            Some(bt) => bt.lock_table(table as u32, write),
            None => Ok(()),
        }
    }
    fn begin_read_trans(&mut self, i_db: usize) -> Result<(u32, i32)> {
        let Some(slot) = self.inner.db_set.slot(DatabaseId(i_db)) else {
            return Err(SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")));
        };
        // OP_Transaction: "rc = sqlite3BtreeBeginTrans(pBt, pOp->p2, &iMeta)". The step usually
        // began the read transactions before the program ran (then this is a no-op, as in C
        // when the b-tree is already in a transaction); one it did not begin is begun here,
        // and iMeta is then read from the file, so a schema another connection changed fails
        // the program's cookie check (SQLITE_SCHEMA).
        // (the database belongs to the statement's lock mask whatever state its transaction was in:
        // `p->btreeMask`, sqlite3VdbeUsesBtree; a COMMIT in the middle of the scan must keep it)
        if slot.btree.is_some() {
            let inst = slot.schema_instance_id;
            if !self.inner.machine_lazy_reads.contains(&inst) {
                self.inner.machine_lazy_reads.push(inst);
            }
        }
        if slot.btree.as_ref().is_some_and(|bt| bt.transaction_state() == TransactionState::Open) {
            let inner = &mut *self.inner;
            let bt = inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()).expect("checked");
            inner.busy_policy.retry_btree(bt, |b| b.begin_read())?;
            #[cfg(feature = "x-reader-timeout")]
            inner.note_read_tx_started();
            let slot = inner.db_set.slot(DatabaseId(i_db)).expect("checked");
            // iMeta is read from the file ("sqlite3BtreeGetMeta(BTREE_SCHEMA_VERSION)"), the
            // in-memory cookie of a schema C has ahead of the file is not part of it
            let file_cookie = slot.btree.as_ref()
                .filter(|_| slot.schema.loaded)
                .map(|bt| bt.pager().header().schema_cookie);
            return Ok((file_cookie.unwrap_or(slot.schema.schema_cookie), slot.c_generation));
        }
        Ok((slot.schema.schema_cookie, slot.c_generation))
    }

    /// `db->pParse`
    fn parse_active(&self) -> bool {
        self.inner.db_set.c_parse_active()
    }

    fn schema_mismatch(&mut self, i_db: usize, i_meta: u32) {
        self.inner.db_set.c_op_transaction_schema_mismatch(i_db, i_meta);
    }

    fn sync_running_stmt_status(&mut self, a_counter: &[u32; 9], mem_used: usize) {
        if let Some(hid) = self.inner.running_stmt_hid {
            self.inner.update_live_stmt_counters(hid, a_counter, mem_used, None, true);
        }
    }

    host_common!();
}

/// The connection as the machine sees it for a statement that writes: the core's write
/// statement context (`ExecContext`), whose transaction, statement-journal and commit logic
/// the machine uses as the core's own executor does.
pub(crate) struct WriteHost<'a, 'c> {
    pub ctx: &'a mut ExecContext<'c>,
    pub encoding: TextEncoding,
    /// A transaction-control statement (`BEGIN`, `COMMIT`, `SAVEPOINT`, …): `OP_Transaction`
    /// skips a database whose b-tree is not open (`if( pBt )`: the TEMP database before its
    /// first use; C's DML opens it while it prepares, the core at `ensure_write_db`).
    pub control: bool,
    /// The place in `ExecContext::savepoints` of the savepoint the running `OP_Savepoint`
    /// operates on (set by `savepoint_close`, read by `vtab_savepoint`).
    pub sp_pos: usize,
}

impl WriteHost<'_, '_> {
    fn lent_connection(&self) -> Option<Arc<crate::ConnectionShared>> {
        Some(self.ctx.shared.arc())
    }

    fn host_inner(&mut self) -> &mut ConnectionInner {
        &mut *self.ctx.inner
    }

    /// `sqlite3_exec()` of a SELECT on the connection by the running statement: its rows, traced
    /// as a nested statement. `None` when the machine cannot run C's program of it.
    fn nested_select(&mut self, sql: &str) -> Result<Option<Vec<Vec<Value>>>> {
        self.ctx.inner.c_read_pending_schema_rows()?;
        let (res, _) = {
            let ctx = &*self.ctx;
            crate::cgen::prepare_nested(
                &crate::cgen::DbState::of_ctx(ctx),
                crate::exec_ctx::ctx_functions!(ctx),
                &ctx.inner.collations,
                sql,
                false,
                None,
            )
        };
        let prog = match res {
            PrepareResult::Program(p) => p,
            PrepareResult::Error { code, message, .. } => return Err(SqliteError::with_extended(code, message)),
            PrepareResult::Unsupported(_) => return Ok(None),
        };
        if sqliters_vdbe::vdbe::unsupported_reason(&prog).is_some() {
            return Ok(None);
        }
        let mut vm = Vdbe::new(Arc::new(*prog));
        vm.rewind();
        let trace = nested_trace_start(self.ctx, sql)?;
        let mut rows = Vec::new();
        let r = (|| -> Result<()> {
            while vm.exec(self)? {
                rows.push(vm.result_row().iter().map(module_row_value).collect());
                nested_trace_row(self.ctx, &trace, sql)?;
            }
            Ok(())
        })();
        if vm.not_halted {
            vm.halt(self);
        }
        self.ctx.inner.progress.add_ops(vm.n_vm_step);
        nested_trace_end(self.ctx, trace, sql)?;
        r?;
        Ok(Some(rows))
    }

    /// `OP_ParseSchema` with P4 NULL (ALTER TABLE, alter.c `renameReloadSchema()`):
    /// "sqlite3ExpireStmtsUsingSchema(db, iDb, p); sqlite3SchemaClear(db->aDb[iDb].pSchema);
    /// rc = sqlite3InitOne(db, iDb, &p->zErrMsg, pOp->p5); db->mDbFlags |=
    /// DBFLAG_SchemaChange; p->expired = 0;". The rows of the schema table are read and checked
    /// as C's load parses them (`p5`, INITFLAG_Alter*, words the error); then the
    /// connection's catalogue is loaded again.
    /// The `zSql` of `sqlite3InitOne()` (prepare.c:392) and `OP_ParseSchema` (vdbe.c:7468): `sqlite3MPrintf()` under
    /// `aLimit[SQLITE_LIMIT_LENGTH]`; TOOBIG is NULL, which both callers turn into `SQLITE_NOMEM`.
    fn schema_select_sql(&self, db_name: &str, z_where: Option<&[u8]>) -> Result<Vec<u8>> {
        use sqliters_vdbe::printf::sqlite3_vmprintf;
        let name = Value::RawText(db_name.as_bytes().to_vec());
        let lim = usize::try_from(self.limit_length()).unwrap_or(0);
        let z = match z_where {
            None => sqlite3_vmprintf(b"SELECT*FROM\"%w\".sqlite_master ORDER BY rowid", &[name], lim),
            Some(w) => sqlite3_vmprintf(
                b"SELECT*FROM\"%w\".sqlite_master WHERE %s ORDER BY rowid",
                &[name, Value::RawText(w.to_vec())],
                lim,
            ),
        };
        match z {
            Ok(b) => Ok(b),
            Err(_) => Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str())),
        }
    }

    fn parse_schema_reload(&mut self, i_db: usize, p5: u16) -> Result<()> {
        // vdbe.c:7476 (trunk ddce6cc): "if( db->nSchemaLock ) goto abort_due_to_schema_busy;"
        if self.ctx.inner.db_set.vtab_registry().is_constructing() {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "cannot change the schema while another statement is being prepared",
            ));
        }
        let (db_name, mx_page) = {
            let slot = self
                .ctx
                .inner.db_set
                .slot(DatabaseId(i_db))
                .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")))?;
            let mx = slot.btree.as_ref().map_or(0, |bt| bt.pager().page_count());
            (slot.name.clone(), mx)
        };
        // "sqlite3ExpireStmtsUsingSchema(db, iDb, p)" (vdbe.c:7452): the statements that use
        // this schema are expired; this one is not (OP_ParseSchema clears its own flag)
        self.ctx.inner.db_set.c_expire_stmts_using_schema(i_db);
        // "if( pDb->pBt==0 ){ assert( iDb==1 ); DbSetProperty(db, 1, DB_SchemaLoaded); rc =
        // SQLITE_OK; goto error_out; }": the temp database before it is opened
        let has_bt = self.ctx.inner.db_set.slot(DatabaseId(i_db)).is_some_and(|s| s.btree.is_some());
        if !has_bt {
            self.ctx.inner.db_set.c_reparse_one_schema(i_db);
            self.ctx.inner.schema_generation += 1;
            self.ctx.inner.v1_expire_generation += 1;
            self.ctx.inner.schema_changed_in_tx = true;
            return Ok(());
        }
        // prepare.c:327-345 (sqlite3InitOne): once DBFLAG_EncodingFixed is set (by the callback of
        // an earlier load) the main database, like every attached one, must have ENC(db).
        if i_db != 1 && self.ctx.inner.db_set.c_encoding_fixed() || i_db > 1 {
            let mismatch = self.ctx.inner.db_set.slot(DatabaseId(i_db)).and_then(|s| s.btree.as_ref()).is_some_and(|bt| {
                let hdr = bt.pager().header();
                let raw = if hdr.text_encoding_stored != 0 { hdr.text_encoding_stored & 3 } else { hdr.text_encoding };
                bt.pager().page_count() > 0 && !hdr.text_encoding_unset && raw != self.encoding as u32
            });
            if mismatch {
                self.ctx.inner.db_set.c_reset_all_schemas();
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "attached databases must use the same text encoding as main database",
                ));
            }
        }
        // prepare.c:392 sqlite3MPrintf(db, "SELECT*FROM\"%w\".%s ORDER BY rowid", zDbSName, zSchema); a TOOBIG
        // result is NULL: "if( zSql==0 ){ rc = SQLITE_NOMEM_BKPT; }"
        let z_sql = self.schema_select_sql(&db_name, None)?;
        let z_sql_str = String::from_utf8_lossy(&z_sql);
        let rows = match self.read_schema_table(&z_sql_str) {
            Ok(rows) => rows,
            Err(e) => {
                self.ctx.inner.db_set.c_reset_all_schemas();
                return Err(e);
            }
        };
        if !rows.is_empty() {
            // sqlite3InitCallback: "db->mDbFlags |= DBFLAG_EncodingFixed" (prepare.c:104)
            self.ctx.inner.db_set.c_set_encoding_fixed();
        }
        self.ctx.stmt_tx.c_reloaded_rows.extend(rows.iter().map(|r| (i_db, r.name.clone(), r.sql.clone())));
        // (the catalog of the old loader is brought up to date first: the load below reads the
        // statistics from it)
        let reload_res = if i_db == 1 {
            self.ctx.inner.db_set.reload_temp_schema_preserving_bindings()
        } else if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
            slot.reload_schema()
        } else {
            Ok(())
        };
        if reload_res.is_ok() {
            self.ctx.inner.db_set.c_reparse_one_schema(i_db);
        }
        // vdbe.c:7457-7459: "sqlite3SchemaClear(db->aDb[iDb].pSchema)", then sqlite3InitOne(): the
        // objects of the load that follows are C's schema of the database
        if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
            slot.note_c_schema_reset();
        }
        let check = {
            let ctx = &*self.ctx;
            crate::cgen::run_init_check(
                &crate::cgen::DbState::of_ctx(ctx),
                crate::exec_ctx::ctx_functions!(ctx),
                &ctx.inner.collations,
                i_db,
                rows,
                p5,
                mx_page,
            )
        };
        if let Some((rc, msg)) = check {
            // "if( rc ){ sqlite3ResetAllSchemasOfConnection(db); sqlite3ExpirePreparedStatements(db,
            // 0); ... goto abort_due_to_error; }"
            self.ctx.inner.db_set.c_reset_all_schemas();
            let msg = msg.unwrap_or_else(|| ErrorCode::from_raw_primary(rc).as_str().to_owned());
            return Err(SqliteError::with_extended(rc, msg));
        }
        if let Err(e) = reload_res {
            eprintln!("ZZRELOAD {e:?}");
            self.ctx.inner.db_set.c_reset_all_schemas();
            return Err(e);
        }
        self.ctx.inner.db_set.rebind_all_collations(&self.ctx.inner.collations);
        self.ctx.inner.schema_generation += 1;
        self.ctx.inner.v1_expire_generation += 1;
        self.ctx.inner.schema_changed_in_tx = true;
        Ok(())
    }

    /// The rows (type, name, tbl_name, rootpage, sql) the schema query `z_sql` returns, read
    /// with a program of C's generator (as `sqlite3_exec()` runs the query of
    /// `sqlite3InitOne()` / `OP_ParseSchema`).
    fn read_schema_table(&mut self, z_sql: &str) -> Result<Vec<sqliters_codegen::build_tab::SchemaRow>> {
        let no_host = sqliters_codegen::NoHost::default();
        let mut db = sqliters_codegen::Db::new(&no_host);
        db.enc = match self.encoding {
            TextEncoding::Utf8 => 1,
            TextEncoding::Utf16Le => 2,
            TextEncoding::Utf16Be => 3,
        };
        db.flags ^= self.ctx.inner.db_set.c_flags_toggled();
        db.a_db = crate::cgen::database_infos(&self.ctx.inner.db_set);
        let prog = match sqliters_codegen::prepare_parse_schema_select(db, z_sql) {
            PrepareResult::Program(p) => p,
            PrepareResult::Error { code, message, .. } => return Err(SqliteError::with_extended(code, message)),
            PrepareResult::Unsupported(why) => {
                return Err(SqliteError::new(ErrorCode::Internal, format!("OP_ParseSchema: {why}")));
            }
        };
        let mut inner_vm = Vdbe::new(Arc::new(*prog));
        inner_vm.rewind();
        let mut rows = Vec::new();
        let step_res = (|| -> Result<()> {
            while inner_vm.exec(self)? {
                let row = inner_vm.result_row();
                // (sqlite3_exec hands the columns over as C strings: azVal[] ends at the first NUL)
                let text = |i: usize| {
                    let mut t = match row.get(i).map(Mem::to_value) {
                        Some(Value::Null) | None => return None,
                        Some(Value::Text(t)) => t,
                        Some(v) => v.to_text_lossy(),
                    };
                    if let Some(n) = t.find('\0') {
                        t.truncate(n);
                    }
                    Some(t)
                };
                let sql_raw = row.get(4).and_then(|m| {
                    let vt = m.value_type();
                    if ((vt == 3 && m.enc <= 1) || vt == 4) && std::str::from_utf8(&m.z).is_err() {
                        let end = m.z.iter().position(|&c| c == 0).unwrap_or(m.z.len());
                        Some(m.z[..end].to_vec())
                    } else {
                        None
                    }
                });
                rows.push(sqliters_codegen::build_tab::SchemaRow {
                    ty: text(0).unwrap_or_default(),
                    name: text(1).unwrap_or_default(),
                    tbl_name: text(2).unwrap_or_default(),
                    rootpage: row.get(3).map(Mem::int_value).unwrap_or(0).clamp(0, i64::from(u32::MAX)) as u32,
                    sql: text(4),
                    sql_raw,
                    name_null: row.get(1).is_none_or(|m| m.to_value() == Value::Null),
                    root_null: row.get(3).is_none_or(|m| m.to_value() == Value::Null),
                    root_invalid: false,
                });
            }
            Ok(())
        })();
        self.ctx.inner.progress.add_ops(inner_vm.n_vm_step);
        step_res.map(|()| rows)
    }

    /// rtreecheck(): `rtreeCheckTable` on the connection (rtree.c).
    fn call_rtreecheck(&mut self, args: &[RuntimeValue], _marker: SqliteError) -> Result<RuntimeValue> {
        crate::vtab_calls::eval_rtreecheck(self.ctx, args)
    }

    /// The bookkeeping of C's in-memory schema history that the core's DDL keeps
    /// (`DatabaseSet::c_note_tbl_hash_change`, `c_note_created`), for a schema change made by
    /// OP_ParseSchema (`created`: the new tables of database `i_db` came from a CREATE
    /// statement) or OP_DropTable / OP_DropIndex / OP_DropTrigger. `before` is
    /// `c_tbl_names()` before the in-memory schema changed.
    fn note_c_schema_change(&mut self, i_db: usize, before: &[Vec<String>], created: bool) {
        if created {
            let after = self.ctx.inner.db_set.c_tbl_names();
            if let (Some(b), Some(a)) = (before.get(i_db), after.get(i_db)) {
                let old: std::collections::HashSet<String> = b.iter().map(|n| n.to_ascii_lowercase()).collect();
                let new: Vec<String> = a
                    .iter()
                    .filter(|n| !old.contains(&n.to_ascii_lowercase()))
                    .cloned()
                    .collect();
                for name in new {
                    self.ctx.inner.db_set.c_note_created(i_db, &name);
                }
            }
        }
        self.ctx.inner.db_set.c_note_tbl_hash_change(before);
    }

    fn dbs(&mut self) -> &mut DatabaseSet {
        &mut self.ctx.inner.db_set
    }

    fn colls(&self) -> &CollationRegistry {
        &self.ctx.inner.collations
    }

    fn prog_ref(&self) -> &ProgressTracker {
        &self.ctx.inner.progress
    }

    fn intr(&self) -> &std::sync::atomic::AtomicBool {
        &self.ctx.inner.active_interrupt_flag
    }

    /// `db->mallocFailed = 1` and `db->u1.isInterrupted = 1` (`sqlite3OomFault`, malloc.c:834-839).
    fn set_malloc_failed(&self) {
        if self.ctx.shared.in_vfs_callback.load(std::sync::atomic::Ordering::SeqCst) {
            self.ctx.shared.malloc_failed.store(true, std::sync::atomic::Ordering::SeqCst);
            self.intr().store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn call_scoped_function(
        &mut self, func: &FuncDef, args: &[RuntimeValue],
    ) -> Option<Result<RuntimeValue>> {
        if func.func_flags & sqliters_codegen::consts::SQLITE_FUNC_BUILTIN != 0 {
            return None;
        }
        let invocation = crate::exec_ctx::ctx_functions!(self.ctx).scoped_scalar(&func.name, args.len())?;
        self.ctx.publish();
        let strict = self.ctx.strict_subtype;
        // (the one nested-SQL mechanism: the statements the function runs are ordinary
        // prepare/step calls on the connection the running statement itself uses, as C's
        // sqlite3_prepare()/sqlite3_step() under the recursive db->mutex)
        let shared = self.ctx.shared.arc();
        Some(invocation.call(args, strict, &mut crate::ScopedScalarSession {
            shared: &shared,
            inner: &mut *self.ctx.inner,
        }))
    }

    fn agg_step_scoped(&mut self, id: usize, args: &[RuntimeValue]) -> Result<()> {
        let Some(mut slot) = self
            .ctx
            .inner
            .progress
            .open_accumulators
            .get_mut(id)
            .and_then(Option::take)
        else {
            return Err(SqliteError::misuse("aggregate step on unopened accumulator"));
        };
        self.ctx.publish();
        let shared = self.ctx.shared.arc();
        let mut session = crate::ScopedScalarSession {
            shared: &shared,
            inner: &mut *self.ctx.inner,
        };
        let res = slot.step_scoped(args, Some(&mut session));
        if let Some(cell) = self.ctx.inner.progress.open_accumulators.get_mut(id) {
            *cell = Some(slot);
        }
        res
    }

    fn agg_finalize_scoped(&mut self, id: usize) -> Result<RuntimeValue> {
        let Some(slot) = self
            .ctx
            .inner
            .progress
            .open_accumulators
            .get_mut(id)
            .and_then(Option::take)
        else {
            return Err(SqliteError::misuse("aggregate finalize on unopened accumulator"));
        };
        self.ctx.publish();
        let strict = self.ctx.strict_subtype;
        let shared = self.ctx.shared.arc();
        let mut session = crate::ScopedScalarSession {
            shared: &shared,
            inner: &mut *self.ctx.inner,
        };
        slot.finalize_scoped(strict, Some(&mut session))
    }

    fn call_load_extension(&mut self, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        if !self.ctx.inner.load_ext_sql_enabled {
            return Err(SqliteError::new(ErrorCode::Error, "not authorized"));
        }
        let file = args[0].value.to_text_lossy();
        let proc_name = args.get(1).and_then(|v| match &v.value {
            Value::Null => None,
            other => Some(other.to_text_lossy()),
        });
        crate::load_extension_in_inner(&mut *self.ctx.inner, &file, proc_name.as_deref())?;
        Ok(RuntimeValue::plain(Value::Null))
    }

    fn custom_collation_impl(&mut self, coll: &CollRt, a: &[u8], b: &[u8]) -> Result<i32> {
        let Some(callback) = self.ctx.inner.collations.get_scoped(&coll.name) else {
            return Ok((coll.cmp)(a, b));
        };
        self.ctx.publish();
        let shared = self.ctx.shared.arc();
        crate::call_scoped_collation_in_session(&shared, &mut *self.ctx.inner, &callback, a, b)
    }

    #[inline]
    fn ensure_stmt_timestamp(&mut self) {
        if self.ctx.inner.runtime.stmt_timestamp_ms.is_none() {
            self.ctx.inner.runtime.stmt_timestamp_ms = Some(self.ctx.inner.db_set.current_unix_millis());
        }
    }

    fn svc(&mut self) -> ExecutionContext<'_> {
        ExecutionContext {
            interrupt_flag: &self.ctx.inner.active_interrupt_flag,
            runtime: &self.ctx.inner.runtime,
            encoding: self.encoding,
            functions: crate::exec_ctx::ctx_functions!(self.ctx),
            collations: &self.ctx.inner.collations,
            progress: &mut self.ctx.inner.progress,
            strict_subtype: self.ctx.strict_subtype,
        }
    }

    fn fts5_aux(&mut self, name: &str, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        crate::vtab_calls::call_fts5_aux(self.ctx, name, args).map(RuntimeValue::plain)
    }

    /// The database of the connected virtual table a `P4_VTAB` operand names.
    fn vtab_db(&self, vt: &P4Vtab) -> Result<String> {
        match self.ctx.inner.db_set.vtab_registry().get_connected_by_id(&vt.name, vt.id) {
            Some(e) => Ok(e.db_name.clone()),
            // (C: "if( pVtab==0 ) rc = SQLITE_LOCKED")
            None => Err(SqliteError::new(ErrorCode::Locked, "database table is locked")),
        }
    }

    /// `(iMeta, pSchema->iGeneration)` of database `i_db` once its transaction has begun.
    fn meta_and_generation(&mut self, i_db: usize) -> Result<(u32, i32)> {
        let Some(slot) = self.ctx.inner.db_set.slot(DatabaseId(i_db)) else {
            return Err(SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")));
        };
        let meta = slot.schema.schema_cookie;
        // iMeta is read from the file once the b-tree is in a transaction: a schema another
        // connection changed since this one loaded it fails the program's cookie check
        // (SQLITE_SCHEMA, and the statement is prepared again)
        let file_cookie = slot.btree.as_ref()
            .filter(|bt| slot.schema.loaded && bt.transaction_state() != TransactionState::Open)
            .map(|bt| bt.pager().header().schema_cookie);
        Ok((file_cookie.unwrap_or(meta), slot.c_generation))
    }
}

impl WriteHost<'_, '_> {
    /// The statements of an OP_SqlExec (`sqlite3_exec()`): each one is prepared and run to
    /// its end by a VM of its own on this host; its rows are discarded.
    fn sql_exec_statements(&mut self, flags: i32, limit: i32, sql: &str) -> Result<()> {
        let mut rest = sql.to_owned();
        loop {
            if rest.trim().is_empty() {
                return Ok(());
            }
            self.ctx.inner.c_read_pending_schema_rows()?;
            let (res, tail) = {
                let ctx = &*self.ctx;
                crate::cgen::prepare_nested(
                    &crate::cgen::DbState::of_ctx(ctx),
                    crate::exec_ctx::ctx_functions!(ctx),
                    &ctx.inner.collations,
                    &rest,
                    flags & 0x0001 != 0,
                    (flags & 0x0002 != 0).then_some(limit),
                )
            };
            let prog = match res {
                PrepareResult::Program(p) => p,
                PrepareResult::Error { code, message, .. } => return Err(SqliteError::with_extended(code, message)),
                PrepareResult::Unsupported(why) => {
                    return Err(SqliteError::new(ErrorCode::Internal, format!("OP_SqlExec: {why}")));
                }
            };
            let mut vm = Vdbe::new(Arc::new(*prog));
            vm.rewind();
            // (P1&1: "db->mTrace = 0" while the statements run)
            let stmt_sql = if tail == 0 || tail >= rest.len() { rest.clone() } else { rest[..tail].to_owned() };
            let trace = if flags & 0x0001 == 0 { Some(nested_trace_start(self.ctx, &stmt_sql)?) } else { None };
            let r = (|| -> Result<()> {
                while vm.exec(self)? {
                    if let Some(t) = &trace {
                        nested_trace_row(self.ctx, t, &stmt_sql)?;
                    }
                }
                Ok(())
            })();
            self.ctx.inner.progress.add_ops(vm.n_vm_step);
            if let Some(t) = trace {
                nested_trace_end(self.ctx, t, &stmt_sql)?;
            }
            r?;
            if tail == 0 || tail >= rest.len() {
                return Ok(());
            }
            rest = rest[tail..].to_owned();
        }
    }

    /// alter.c `checkTypeFunc()` (3313), `sqlite_check_type(DB, TAB, COL, TYPE)`: 1 when
    /// the first row of DB.TAB holds a value of column COL whose typeof() is not TYPE, else
    /// NULL. The SELECT is prepared and stepped on the connection with the authorizer off
    /// (`db->xAuth = 0`); a prepare or finalize error is the function's error
    /// (`sqlite3_result_error(ctx, sqlite3_errmsg(db), -1); sqlite3_result_error_code(ctx, rc)`).
    fn check_type(&mut self, argv: &[sqliters_vdbe::vdbemem::Mem]) -> Result<sqliters_vdbe::vdbemem::Mem> {
        use sqliters_vdbe::attach_c::value_text;
        use sqliters_vdbe::vdbemem::Mem;
        let arg = |i: usize| argv.get(i).and_then(value_text);
        // "if( zDb==0 || zTab==0 || zCol==0 || zType==0 ) return;"
        let (Some(z_db), Some(z_tab), Some(z_col), Some(z_type)) = (arg(0), arg(1), arg(2), arg(3)) else {
            return Ok(Mem::null());
        };
        // alter.c:3338 zSql = sqlite3MPrintf(db, "SELECT typeof(\"%w\") FROM \"%w\".\"%w\" LIMIT 1", zCol, zDb, zTab);
        // "if( zSql==0 ){ sqlite3_result_error_nomem(ctx); return; }" (TOOBIG is NULL)
        let sql = match sqliters_vdbe::printf::sqlite3_vmprintf(
            b"SELECT typeof(\"%w\") FROM \"%w\".\"%w\" LIMIT 1",
            &sqliters_vdbe::pf![z_col, z_db, z_tab],
            usize::try_from(self.limit_length()).unwrap_or(0),
        ) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(_) => return Err(SqliteError::new(ErrorCode::NoMem, ErrorCode::NoMem.as_str())),
        };
        self.ctx.inner.c_read_pending_schema_rows()?;
        let (res, _) = {
            let ctx = &*self.ctx;
            crate::cgen::prepare_nested(
                &crate::cgen::DbState::of_ctx(ctx),
                crate::exec_ctx::ctx_functions!(ctx),
                &ctx.inner.collations,
                &sql,
                true,
                None,
            )
        };
        let prog = match res {
            PrepareResult::Program(p) => p,
            PrepareResult::Error { code, message, .. } => return Err(SqliteError::with_extended(code, message)),
            PrepareResult::Unsupported(why) => {
                return Err(SqliteError::new(ErrorCode::Internal, format!("sqlite_check_type: {why}")));
            }
        };
        let mut vm = Vdbe::new(Arc::new(*prog));
        vm.rewind();
        let mut out = Mem::null();
        let trace = nested_trace_start(self.ctx, &sql)?;
        // "if( sqlite3_step(pStmt)==SQLITE_ROW ){ ... if( sqlite3_stricmp(zVal, zType)!=0 )
        // sqlite3_result_int(ctx, 1); }"
        let step = vm.exec(self);
        if let Ok(true) = step {
            nested_trace_row(self.ctx, &trace, &sql)?;
            let z_val = vm.result_row().first().and_then(value_text).unwrap_or_default();
            if !z_val.eq_ignore_ascii_case(&z_type) {
                out = Mem::from_value(&Value::Integer(1));
            }
        }
        // sqlite3_finalize(pStmt)
        if vm.not_halted {
            vm.halt(self);
        }
        self.ctx.inner.progress.add_ops(vm.n_vm_step);
        nested_trace_end(self.ctx, trace, &sql)?;
        step?;
        Ok(out)
    }
}

impl VdbeHost for WriteHost<'_, '_> {
    fn call_custom_collation(&mut self, coll: &CollRt, a: &[u8], b: &[u8]) -> Result<i32> {
        self.custom_collation_impl(coll, a, b)
    }

    /// `pSchema->file_format`: the schema format number of the file (offset 44), as
    /// sqlite3InitOne() read it and OP_SetCookie changed it
    fn schema_file_format(&self, i_db: usize) -> u8 {
        self.ctx
            .inner.db_set
            .slot(DatabaseId(i_db))
            .and_then(|s| s.btree.as_ref())
            .map_or(0, |bt| bt.pager().header().schema_format as u8)
    }

    /// `OP_SqlExec`: `sqlite3_exec()` on the connection - each statement of `sql` is prepared
    /// and run to its end by a VM of its own on this host; its rows are discarded.
    fn sql_exec(&mut self, flags: i32, limit: i32, sql: &str) -> Result<()> {
        // "db->nSqlExec++; ... rc = sqlite3_exec(db, pOp->p4.z, 0, 0, &zErr); db->nSqlExec--;"
        self.ctx.stmt_tx.n_sql_exec += 1;
        let r = self.sql_exec_statements(flags, limit, sql);
        self.ctx.stmt_tx.n_sql_exec -= 1;
        r
    }

    /// `db->nVdbeRead>1`
    fn other_statement_reading(&self) -> bool {
        self.ctx.activity.other_readers > 0
    }

    /// `db->pParse`
    fn parse_active(&self) -> bool {
        self.ctx.inner.db_set.c_parse_active()
    }

    /// `sqlite3VdbeOtherWriter(db, p, iRoot, iDb)`
    fn other_writer(&self, i_root: u32, i_db: usize) -> bool {
        self.ctx.stmt_tx.other_write_roots.contains(&(i_db, i_root))
    }

    /// alter.c's SQL functions on the connection's schema
    fn alter_function(&mut self, name: &str, args: &[sqliters_vdbe::vdbemem::Mem]) -> Result<sqliters_vdbe::vdbemem::Mem> {
        if name.eq_ignore_ascii_case("sqlite_check_type") {
            return self.check_type(args);
        }
        // (a virtual table the function needs that is not connected - OP_ParseSchema cleared
        // the schema - is connected as C's sqlite3VtabCallConnect() does, and the function
        // runs again)
        let mut connected: Vec<(usize, String)> = Vec::new();
        loop {
            // (sqlite3ReadSchema() of the function's prepare: prepare.c:392-404, see above)
            self.ctx.inner.c_read_pending_schema_rows()?;
            let ctx = &*self.ctx;
            let fk = &ctx.inner.deferred_fk_suspects;
            let pending = fk.n_deferred_cons > 0 || fk.n_deferred_imm_cons > 0;
            let misses = std::cell::RefCell::new(Vec::new());
            let (r, rowest) = crate::cgen::run_alter_function(
                &crate::cgen::DbState::of_ctx(ctx),
                crate::exec_ctx::ctx_functions!(ctx),
                &ctx.inner.collations,
                pending,
                name,
                args,
                &misses,
            );
            let misses: Vec<(usize, String)> =
                misses.into_inner().into_iter().filter(|m| !connected.contains(m)).collect();
            if misses.is_empty() || !matches!(&r, Err(e) if e.code == ErrorCode::Internal) {
                note_rowest_tables(&mut self.ctx.inner.db_set, rowest);
                return r;
            }
            for (i_db, table) in misses {
                // (the generator asked for this virtual table, so an eponymous module of that
                // name is connected too, as resolving the name does in C:
                // sqlite3LocateTable() -> sqlite3VtabEponymousTableInit())
                crate::vtab::ensure_vtab_connected(self.ctx, DatabaseId(i_db), &table, true)?;
                connected.push((i_db, table));
            }
        }
    }

    fn like_pattern_limit(&self) -> usize {
        self.ctx
            .inner
            .runtime
            .like_pattern_limit
            .map_or(sqliters_types::SQLITE_MAX_LIKE_PATTERN_LENGTH, |l| l.max(0) as usize)
    }

    fn x_flags(&self) -> u32 {
        self.ctx.inner.x_flags
    }

    #[cfg(feature = "x-resource-governor")]
    fn query_limits(&self) -> (Option<u64>, Option<std::time::Duration>, Option<u64>, Option<usize>) {
        self.ctx.inner.query_limits_tuple()
    }

    #[cfg(feature = "x-reader-timeout")]
    fn is_reader_timed_out(&self) -> bool {
        self.ctx.inner.is_reader_timed_out()
    }

    #[cfg(feature = "x-reader-timeout")]
    fn release_timed_out_readers(&mut self) {
        self.ctx.inner.release_timed_out_readers();
    }

    fn limit_length(&self) -> i32 {
        self.ctx.inner.runtime.effective_length_limit()
    }

    fn trace_subprogram(&mut self, text: Option<&str>) -> Result<()> {
        crate::txn::trace_subprogram(self.ctx, text)
    }

    fn text_encoding(&self) -> TextEncoding { self.encoding }
    fn btree(&mut self, i_db: usize) -> Option<&mut Btree> {
        self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut())
    }

    fn begin_read_trans(&mut self, i_db: usize) -> Result<(u32, i32)> {
        // sqlite3BtreeBeginTrans(pBt, 0, &iMeta)
        self.ctx.ensure_read_db(DatabaseId(i_db), false)?;
        self.meta_and_generation(i_db)
    }

    fn open_vtab_stmt_savepoint(&mut self, i_db: usize, run_vtab_sp: bool) -> Result<()> {
        // vdbe.c:4367-4369: flush virtual tables (xSavepoint) strictly BEFORE opening the
        // statement b-tree savepoint (`sqlite3BtreeBeginStmt`) so flushed pending rows survive
        // a statement rollback.
        if run_vtab_sp
            && let Some(sp_slot) = self.ctx.stmt_tx.stmt_sp_slot
            && self.ctx.inner.db_set.vtab_registry().has_any_in_tx()
        {
            crate::vtab_calls::vtab_savepoint_before_stmt(self.ctx, sp_slot)?;
            // vdbe.c:4369 (trunk af745ea): if an xSavepoint method rolled back the
            // transaction, fail with SQLITE_ABORT_ROLLBACK rather than starting a statement
            // transaction on a database that is no longer in a write transaction.
            let still_write = self.ctx.inner.db_set
                .slot(DatabaseId(i_db))
                .and_then(|s| s.btree.as_ref())
                .is_some_and(|bt| bt.transaction_state() == TransactionState::Write);
            if !still_write {
                return Err(SqliteError::with_extended(
                    sqliters_types::extended::SQLITE_ABORT_ROLLBACK,
                    "abort due to ROLLBACK",
                ));
            }
        }
        if self.ctx.stmt_tx.stmt_sp_slot.is_some() {
            self.ctx.ensure_write_db(DatabaseId(i_db), false)?;
        }
        Ok(())
    }

    fn schema_mismatch(&mut self, i_db: usize, i_meta: u32) {
        self.ctx.inner.db_set.c_op_transaction_schema_mismatch(i_db, i_meta);
    }

    fn read_uncommitted(&self) -> bool {
        self.ctx.inner.db_set.c_flags_toggled() & sqliters_codegen::consts::SQLITE_ReadUncommit != 0
    }
    fn stat4_opt_enabled(&self) -> bool {
        (self.ctx.inner.c_test_optimization_disable_mask & sqliters_codegen::consts::SQLITE_Stat4) == 0
    }
    #[cfg(feature = "stmt-scanstatus")]
    fn stmt_scanstatus_enabled(&self) -> bool {
        sqliters_types::stmt_scanstatus_enabled()
            && (self.ctx.inner.db_set.c_flags_toggled()
                & sqliters_codegen::consts::SQLITE_StmtScanStatus)
                != 0
    }
    fn vdbe_trace_enabled(&self) -> bool {
        sqliters_types::debug_enabled()
            && (self.ctx.inner.db_set.c_flags_toggled()
                & sqliters_codegen::consts::SQLITE_VdbeTrace)
                != 0
    }
    fn table_lock(&mut self, i_db: usize, table: i32, write: bool) -> Result<()> {
        match self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) {
            Some(bt) => bt.lock_table(table as u32, write),
            None => Ok(()),
        }
    }

    fn begin_write_trans(&mut self, i_db: usize, p2: i32) -> Result<(u32, i32)> {
        // sqlite3BtreeBeginTrans(pBt, p2, &iMeta); the statement transaction
        // (sqlite3BtreeBeginStmt) is opened with it when the statement has a statement
        // journal (`ExecContext::ensure_write_db`: `stmt_tx.stmt_sp_slot`, set by
        // `run_write` from `Program.uses_stmt_journal`).
        if self.control {
            // "pBt = pDb->pBt; if( pBt ){ ... }"
            let Some(bt) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) else {
                return Ok((0, 0));
            };
            if p2 >= 2 && bt.transaction_state() != TransactionState::Write {
                // sqlite3BtreeBeginTrans(pBt, 2, ..): an EXCLUSIVE lock at once
                self.ctx.inner.busy_policy.retry_btree(bt, |b| b.begin_exclusive())?;
            }
        }
        // Start the write transaction WITHOUT opening the statement savepoint yet;
        // `open_vtab_stmt_savepoint` opens `sqlite3BtreeBeginStmt` after `sqlite3VtabSavepoint`
        // (vdbe.c:4367-4369).
        let saved_sp = self.ctx.stmt_tx.stmt_sp_slot.take();
        let res = self.ctx.ensure_write_db(DatabaseId(i_db), false);
        self.ctx.stmt_tx.stmt_sp_slot = saved_sp;
        res?;
        self.meta_and_generation(i_db)
    }

    fn set_last_rowid(&mut self, rowid: i64) {
        self.ctx.inner.runtime.last_insert_rowid = rowid;
    }

    fn set_changes(&mut self, n: i64) {
        let n = n.max(0) as u64;
        self.ctx.inner.runtime.last_changes = n;
        self.ctx.inner.runtime.total_changes += n;
        // (sqlite3_changes() from a function the program calls next reads db->nChange)
        self.ctx.publish();
    }

    fn last_rowid(&self) -> i64 {
        self.ctx.inner.runtime.last_insert_rowid
    }

    fn db_changes(&self) -> i64 {
        self.ctx.inner.runtime.last_changes as i64
    }

    fn set_db_changes(&mut self, n: i64) {
        self.ctx.inner.runtime.last_changes = n.max(0) as u64;
        self.ctx.publish();
    }

    fn trigger_depth_limit(&self) -> usize {
        self.ctx.inner.db_set.trigger_depth_limit()
    }

    fn defer_fks(&self) -> bool {
        self.ctx.inner.db_set.c_defer_foreign_keys()
    }

    fn deferred_cons(&self) -> (i64, i64) {
        (self.ctx.inner.deferred_fk_suspects.n_deferred_cons, self.ctx.inner.deferred_fk_suspects.n_deferred_imm_cons)
    }

    fn add_deferred_cons(&mut self, imm: bool, n: i64) {
        self.ctx.inner.deferred_fk_suspects.add_machine_count(imm, n, None, self.ctx.inner.schema_generation);
    }

    fn add_deferred_cons_for_table(&mut self, imm: bool, n: i64, table: Option<(i32, u32)>) {
        let origin = table.and_then(|(db, root)| {
            let db_id = DatabaseId(usize::try_from(db).ok()?);
            let slot = self.ctx.inner.db_set.slot(db_id)?;
            (root > 1).then_some((slot.schema_instance_id, root))
        });
        self.ctx.inner.deferred_fk_suspects.add_machine_count(imm, n, origin, self.ctx.inner.schema_generation);
    }

    #[cfg(feature = "x-detailed-fk-errors")]
    fn note_deferred_fk_detail(&mut self, detail: Option<&str>) {
        if let Some(d) = detail {
            self.ctx.inner.deferred_fk_suspects.last_detail = Some(d.to_owned());
        }
    }

    #[cfg(feature = "x-detailed-fk-errors")]
    fn last_deferred_fk_detail(&self) -> Option<String> {
        if (self.ctx.inner.x_flags & sqliters_types::xflags::XFLAG_DETAILED_ERRORS) != 0 {
            self.ctx.inner.deferred_fk_suspects.last_detail.clone()
        } else {
            None
        }
    }

    fn randomness(&mut self) -> i64 {
        // sqlite3_randomness(sizeof(v), &v)
        sqliters_vfs::prng::random_i64()
    }

    fn writable_schema(&self) -> bool {
        self.ctx.inner.writable_schema
    }

    fn vtab_begin(&mut self, vt: &P4Vtab) -> Result<()> {
        let db = self.vtab_db(vt)?;
        crate::vtab::vtab_begin_if_needed(self.ctx, &db, &vt.name)
    }

    /// vdbe.c `OP_VRename` (8970): "isLegacy = (db->flags & SQLITE_LegacyAlter); db->flags |=
    /// SQLITE_LegacyAlter; rc = pVtab->pModule->xRename(pVtab, pName->z); if( isLegacy==0 )
    /// db->flags &= ~(u64)SQLITE_LegacyAlter;". The program has rewritten the catalogue by
    /// now (the nested UPDATEs of sqlite3AlterRenameTable), and the ALTER TABLE statements
    /// xRename runs read it again: the connected instance takes the new name first, so that
    /// they find the table under one name, and gets the old one back when xRename fails.
    fn vtab_rename(&mut self, vt: &P4Vtab, new_name: &str) -> Result<()> {
        let db = self.vtab_db(vt)?;
        let ctx = &mut *self.ctx;
        // vdbe.c:9029 (trunk ddce6cc): keep the instance checked out (nRef++) under its current
        // name while xRename runs so a recursive DROP TABLE of the same table fails with LOCKED.
        let mut table = ctx.inner.db_set.vtab_registry_mut().checkout_vtab_instance(&db, &vt.name)?;
        let was_legacy = ctx.inner.legacy_alter_table;
        ctx.inner.legacy_alter_table = true;
        let r = {
            let mut host_ctx = crate::vtab::CoreVTabHostContext::new(ctx, &db, &vt.name);
            crate::vtab::catch_callback_panic("virtual table rename", || {
                table.rename(&mut host_ctx, new_name)
            })
        };
        if !was_legacy {
            ctx.inner.legacy_alter_table = false;
        }
        ctx.inner.db_set.vtab_registry_mut().restore_vtab(&db, &vt.name, table);
        if r.is_ok() {
            ctx.inner.db_set.vtab_registry_mut().rename_connected(&db, &vt.name, new_name);
        }
        r
    }

    fn vtab_update(&mut self, vt: &P4Vtab, args: &[Value], nochange: &[bool], on_conflict: u8) -> Result<i64> {
        use sqliters_types::{VTabConflictMode, VTabUpdateOperation};
        let db = self.vtab_db(vt)?;
        // vdbe.c:9121 (trunk d8d4d15): if a nested statement rolled back the transaction
        // after OP_VBegin ran, do not write to the virtual table outside of a transaction.
        if !self.ctx.inner.db_set.vtab_registry().is_in_tx(&db, &vt.name, vt.id) {
            return Err(SqliteError::with_extended(
                sqliters_types::extended::SQLITE_ABORT_ROLLBACK,
                "abort due to ROLLBACK",
            ));
        }
        // xUpdate's argv: one argument = DELETE argv[0]; argv[0] NULL = INSERT; else UPDATE
        let op = if args.len() == 1 {
            VTabUpdateOperation::Delete { old_rowid: args[0].clone() }
        } else if matches!(args[0], Value::Null) {
            VTabUpdateOperation::Insert {
                new_rowid: if matches!(args[1], Value::Null) { None } else { Some(args[1].clone()) },
                values: args[2..].to_vec(),
            }
        } else {
            VTabUpdateOperation::Update {
                old_rowid: args[0].clone(),
                new_rowid: args[1].clone(),
                values: args[2..].to_vec(),
            }
        };
        let mode = match on_conflict {
            1 => VTabConflictMode::Rollback,
            3 => VTabConflictMode::Fail,
            4 => VTabConflictMode::Ignore,
            5 => VTabConflictMode::Replace,
            _ => VTabConflictMode::Abort,
        };
        let nochange_cols = if args.len() > 2 { nochange[2..].to_vec() } else { Vec::new() };
        // (the statement that runs OP_VUpdate is a writer, db->nVdbeWrite, for the SQL the module
        // runs from xUpdate: its SAVEPOINT is refused, its commit is deferred)
        self.ctx.activity.other_writers += 1;
        let r = crate::vtab::vtab_perform_update_with_nochange(self.ctx, &db, &vt.name, op, mode, &nochange_cols);
        self.ctx.activity.other_writers -= 1;
        let r = r?;
        Ok(r.unwrap_or(0))
    }

    fn vtab_constraint_support(&self, vt: &P4Vtab) -> bool {
        self.ctx
            .inner.db_set
            .vtab_registry()
            .get_connected_by_id(&vt.name, vt.id)
            .is_some_and(|e| e.declared.constraint_support)
    }

    fn vtab_open(&mut self, vt: &P4Vtab) -> Result<Box<dyn sqliters_types::VirtualCursor>> {
        let db = self.vtab_db(vt)?;
        let reg = self.ctx.inner.db_set.vtab_registry_mut();
        // (the program holds the instance its `P4_VTAB` operand names)
        reg.note_stmt_ref_p4(vt.id);
        let table = reg.checkout_vtab_by_p4(&db, &vt.name, vt.id)?;
        let r = {
            let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
            crate::vtab::catch_callback_panic("vtab xOpen", || table.open_ctx(&mut host_ctx))
        };
        self.ctx.inner.db_set.vtab_registry_mut().restore_vtab(&db, &vt.name, table);
        let mut cur = r?;
        // (the machine asks for any column, row by row, as OP_VColumn / OP_VNext do)
        cur.set_fetch_mask(u64::MAX);
        let _ = cur.set_lazy(true);
        Ok(cur)
    }

    fn vtab_filter(
        &mut self,
        vt: &P4Vtab,
        cur: &mut dyn sqliters_types::VirtualCursor,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
    ) -> Result<()> {
        let db = self.vtab_db(vt)?;
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        crate::vtab::catch_callback_panic("vtab xFilter", || cur.filter(&mut host_ctx, idx_num, idx_str, args))
    }

    fn sync_running_stmt_status(&mut self, a_counter: &[u32; 9], mem_used: usize) {
        if let Some(hid) = self.ctx.inner.running_stmt_hid {
            self.ctx.inner.update_live_stmt_counters(hid, a_counter, mem_used, None, true);
        }
    }

    fn vtab_filter_in(
        &mut self,
        vt: &P4Vtab,
        cur: &mut dyn sqliters_types::VirtualCursor,
        idx_num: i32,
        idx_str: Option<&str>,
        args: &[Value],
        in_lists: &[Option<Vec<Value>>],
    ) -> Result<()> {
        // OP_VFilter: "rc = pModule->xFilter(pVCur, iQuery, pOp->p4.z, nArg, apArg);" with the
        // plan of C's xBestIndex (VirtualCursor::filter_c)
        let db = self.vtab_db(vt)?;
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        crate::vtab::catch_callback_panic("vtab xFilter", || cur.filter_c(&mut host_ctx, idx_num, idx_str, args, in_lists))
    }

    fn vtab_rowid(&mut self, vt: &P4Vtab, cur: &mut dyn sqliters_types::VirtualCursor) -> Result<i64> {
        let db = self.vtab_db(vt)?;
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        crate::vtab::catch_callback_panic("vtab xRowid", || cur.rowid_ctx(&mut host_ctx))
    }

    fn vtab_integrity(&mut self, vt: &P4Vtab, schema: &str, is_quick: bool) -> Result<Option<String>> {
        // xIntegrity(pVtab, db->aDb[pOp->p1].zDbSName, pTab->zName, isQuick, &zErr)
        let db = match schema.parse::<usize>().ok().and_then(|i| self.ctx.inner.db_set.slot(DatabaseId(i))) {
            Some(slot) => slot.name.clone(),
            None => return Ok(None),
        };
        if self.ctx.inner.db_set.vtab_registry().get_connected(&db, &vt.name).is_none() {
            // "if( pTab->u.vtab.p==0 ) break;"
            return Ok(None);
        }
        let mut table = self.ctx.inner.db_set.vtab_registry_mut().checkout_vtab_by_p4(&db, &vt.name, vt.id)?;
        let r = {
            let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
            crate::vtab::catch_callback_panic("vtab xIntegrity", || table.integrity(&mut host_ctx, &db, &vt.name, is_quick))
        };
        self.ctx.inner.db_set.vtab_registry_mut().restore_vtab(&db, &vt.name, table);
        r
    }

    fn vtab_column(&mut self, vt: &P4Vtab, cur: &mut dyn sqliters_types::VirtualCursor, i_col: usize) -> Result<Value> {
        let db = self.vtab_db(vt)?;
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        crate::vtab::catch_callback_panic("vtab xColumn", || cur.column_ctx(&mut host_ctx, i_col))
    }

    fn vtab_next(&mut self, vt: &P4Vtab, cur: &mut dyn sqliters_types::VirtualCursor) -> Result<()> {
        let db = self.vtab_db(vt)?;
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        crate::vtab::catch_callback_panic("vtab xNext", || cur.next_ctx(&mut host_ctx))
    }

    fn vtab_eof(&mut self, vt: &P4Vtab, cur: &mut dyn sqliters_types::VirtualCursor) -> bool {
        let Ok(db) = self.vtab_db(vt) else {
            return cur.eof();
        };
        let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
        cur.eof_ctx(&mut host_ctx)
    }

    fn vtab_close(&mut self, vt: &P4Vtab, cur: &mut dyn sqliters_types::VirtualCursor) {
        if let Ok(db) = self.vtab_db(vt) {
            let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &vt.name);
            let _ = crate::vtab::catch_callback_panic("vtab xClose", || cur.close_ctx(&mut host_ctx));
        }
    }

    fn vtab_scalar_call(&mut self, callback: &sqliters_types::VTabScalarFunction, args: &[RuntimeValue]) -> Result<RuntimeValue> {
        match callback.host_target() {
            Some((db, table)) => {
                let (db, table) = (db.to_owned(), table.to_owned());
                let mut host_ctx = crate::vtab::CoreVTabHostContext::new(self.ctx, &db, &table);
                callback.call_with_host(&mut host_ctx, args)
            }
            None => callback.call(args),
        }
    }

    fn vtab_column_skips_nochange(&self, vt: &P4Vtab, i_col: usize) -> bool {
        // fts5ColumnMethod: "if( !sqlite3_vtab_nochange(pCtx) && pConfig->eContent!=
        // FTS5_CONTENT_NONE )" for a column below nCol (the hidden table and rank columns are
        // always read); geopolyColumn: "if( i==0 && sqlite3_vtab_nochange(ctx) ) return".
        let Some(e) = self.ctx.inner.db_set.vtab_registry().get_connected_by_id(&vt.name, vt.id) else {
            return false;
        };
        match e.module_name.to_ascii_lowercase().as_str() {
            "fts5" => !e.declared.hidden_cols.get(i_col).copied().unwrap_or(true),
            "geopoly" => i_col == 0,
            // rtreeColumn (rtree.c:1812, C f1196b5): "if( sqlite3_vtab_nochange(ctx) ) return"
            "rtree" | "rtree_i32" => i_col == 0,
            // zipfileColumn (zipfile.c:1104-1110): sz (3) and rawdata (4) skip on nochange
            "zipfile" => i_col == 3 || i_col == 4,
            _ => false,
        }
    }

    fn c_expire_stamp(&self, btree_mask: u32) -> Option<u64> {
        Some(self.ctx.inner.db_set.c_expire_stamp(btree_mask))
    }

    fn c_writer_expire_stamp(&self) -> Option<u64> {
        Some(self.ctx.inner.db_set.c_writer_expire_seq())
    }

    fn vtab_in_sync(&self) -> bool {
        self.ctx.inner.db_set.vtab_in_sync()
    }

    fn has_update_hook(&self) -> bool {
        self.ctx.inner.mutation_pipeline.has_update_hook()
    }

    fn has_preupdate_hook(&self) -> bool {
        self.ctx.inner.has_preupdate_or_cdc()
    }

    fn preupdate_hook(&mut self, i_db: usize, table: &str, pu: &sqliters_types::PreUpdate) -> Result<()> {
        let Some(slot) = self.ctx.inner.db_set.slot(DatabaseId(i_db)) else {
            return Ok(());
        };
        let db_name = slot.name.clone();
        #[cfg(feature = "x-cdc")]
        self.ctx.inner.cdc.record_preupdate(&db_name, table, pu);
        self.ctx.inner.call_preupdate_hook(self.ctx.shared, &db_name, table, pu)
    }

    fn max_page_count(&self, i_db: usize) -> Option<u32> {
        self.ctx.inner.db_set.slot(DatabaseId(i_db)).and_then(|s| s.btree.as_ref()).map(|bt| bt.pager().mx_pgno())
    }

    fn update_hook(&mut self, op: i32, i_db: usize, table: &str, rowid: i64) -> Result<()> {
        let Some(slot) = self.ctx.inner.db_set.slot(DatabaseId(i_db)) else {
            return Ok(());
        };
        if op == 9
            && slot.schema.tables.iter().any(|t| t.name.eq_ignore_ascii_case(table) && t.without_rowid)
        {
            // (HasRowid(pTab) is false)
            return Ok(());
        }
        let db_name = slot.name.clone();
        let op = match op {
            18 => sqliters_types::RowMutationOp::Insert,
            23 => sqliters_types::RowMutationOp::Update,
            _ => sqliters_types::RowMutationOp::Delete,
        };
        self.ctx.inner.call_update_hook(self.ctx.shared, op, &db_name, table, rowid)
    }

    fn query_only(&self) -> bool {
        self.ctx.inner.db_set.c_query_only()
    }
    fn no_vtab_exec(&self) -> bool {
        self.ctx.inner.db_set.n_no_vtab_exec > 0
    }
    fn corrupt_rdonly(&self) -> bool {
        self.ctx.inner.db_set.corrupt_rdonly()
    }

    fn auto_commit(&self) -> bool {
        !self.ctx.inner.explicit_tx && !self.ctx.inner.implicit_savepoint_tx
    }

    fn set_auto_commit(&mut self, v: bool) {
        // db->autoCommit: the core keeps it as two flags, `explicit_tx` (BEGIN) and
        // `implicit_savepoint_tx` (the transaction a SAVEPOINT opened in autocommit mode).
        if v {
            self.ctx.inner.explicit_tx = false;
            self.ctx.inner.implicit_savepoint_tx = false;
        } else {
            if self.ctx.inner.savepoints.first().is_some_and(|sp| sp.is_transaction_savepoint) {
                self.ctx.inner.implicit_savepoint_tx = true;
            } else {
                self.ctx.inner.explicit_tx = true;
            }
            if self.ctx.inner.db_set.slots().iter().any(|s| s.btree.as_ref().is_some_and(|bt| bt.transaction_state() != TransactionState::Open)) {
                self.ctx.inner.in_user_btree_tx = true;
            }
        }
        self.ctx.publish();
    }

    fn n_vdbe_write(&self) -> i32 {
        self.ctx.activity.other_writers as i32
    }

    fn fk_deferred_pending(&mut self) -> Result<bool> {
        // sqlite3VdbeCheckFkDeferred: "if( (db->nDeferredCons+db->nDeferredImmCons)==0 ) return
        // SQLITE_OK;" — and the rows a statement of the core's own executor left suspect
        match crate::txn::check_deferred_fks(self.ctx) {
            Ok(()) => Ok(false),
            Err(e) if e.code == ErrorCode::Constraint => Ok(true),
            Err(e) => Err(e),
        }
    }

    fn rollback_all(&mut self) -> Result<()> {
        crate::txn::rollback_before_autocommit(self.ctx)
    }

    fn halt_transaction(&mut self, read_only: bool) -> Result<Option<SqliteError>> {
        halt_transaction(self.ctx, read_only)
    }

    fn close_savepoints(&mut self) {
        // sqlite3CloseSavepoints: "db->nSavepoint = 0; db->nStatement = 0;
        // db->isTransactionSavepoint = 0;" (db->autoCommit is left as it is)
        self.ctx.inner.savepoints.clear();
        if self.ctx.inner.implicit_savepoint_tx {
            self.ctx.inner.implicit_savepoint_tx = false;
            self.ctx.inner.explicit_tx = true;
        }
        self.ctx.publish();
    }

    fn savepoint_find(&self, name: &str) -> Option<usize> {
        let n = self.ctx.inner.savepoints.len();
        self.ctx.inner.savepoints.iter().rposition(|sp| sp.name.eq_ignore_ascii_case(name)).map(|pos| n - 1 - pos)
    }

    fn savepoint_is_transaction(&self, k: usize) -> bool {
        // "pSavepoint->pNext==0 && db->isTransactionSavepoint"
        k + 1 == self.ctx.inner.savepoints.len() && self.ctx.inner.savepoints[0].is_transaction_savepoint && self.ctx.inner.implicit_savepoint_tx
    }

    fn set_transaction_savepoint(&mut self, v: bool) {
        if let Some(sp) = self.ctx.inner.savepoints.first_mut() {
            sp.is_transaction_savepoint = v;
        }
    }

    fn vtab_savepoint(&mut self, op: i32, _k: usize) -> Result<()> {
        // sqlite3VtabSavepoint(db, op, iSavepoint): the core's virtual-table layer numbers the
        // levels by `ExecContext::savepoints` (it subtracts the transaction savepoint itself).
        match op {
            sqliters_vdbe::vdbe::SAVEPOINT_BEGIN => {
                let idx = self.ctx.inner.savepoints.len();
                crate::vtab::vtab_savepoint_all(self.ctx, idx)
            }
            sqliters_vdbe::vdbe::SAVEPOINT_RELEASE => {
                let idx = self.sp_pos;
                crate::vtab::vtab_release_all(self.ctx, idx)
            }
            _ => {
                let idx = self.sp_pos;
                crate::vtab::vtab_rollback_to_all(self.ctx, idx)
            }
        }
    }

    fn savepoint_open(&mut self, name: &str, transaction: bool) -> Result<()> {
        let slot_idx = self.ctx.inner.savepoints.len();
        for db_slot in self.ctx.inner.db_set.slots_mut() {
            if let Some(ref mut bt) = db_slot.btree {
                if slot_idx == 0 {
                    bt.pager_mut().set_transaction_savepoint(transaction);
                }
                if bt.transaction_state() == TransactionState::Write {
                    bt.pager_mut().ensure_subsavepoints(slot_idx + 1)?;
                }
            }
        }
        let schemas_at_open =
            self.ctx.inner.db_set.slots().iter().filter(|s| s.btree.is_some()).map(|s| (s.schema_instance_id, s.schema.clone())).collect();
        self.ctx.inner.savepoints.push(crate::exec_ctx::SqlSavepoint {
            name: name.to_owned(),
            subsavepoint_depth: slot_idx,
            is_transaction_savepoint: transaction,
            schemas_at_open,
            schema_gen_at_open: self.ctx.inner.schema_generation,
            // pNew->nDeferredCons = db->nDeferredCons; pNew->nDeferredImmCons = db->nDeferredImmCons;
            deferred_fk_suspects: self.ctx.inner.deferred_fk_suspects.clone(),
            mutation_len_at_open: self.ctx.inner.mutation_pipeline.len(),
            #[cfg(feature = "x-cdc")]
            cdc_len_at_open: self.ctx.inner.cdc.staged_len(),
        });
        if transaction {
            // db->autoCommit = 0; db->isTransactionSavepoint = 1;
            self.ctx.inner.implicit_savepoint_tx = true;
            self.ctx.publish();
        }
        Ok(())
    }

    fn savepoint_schema_change(&self, _k: usize) -> bool {
        // "isSchemaChange = (db->mDbFlags & DBFLAG_SchemaChange)!=0" (set by DDL of the
        // transaction; the core's schema generation also moves for other reasons)
        self.ctx.inner.schema_changed_in_tx
    }

    fn n_db(&self) -> usize {
        self.ctx.inner.db_set.slot_count()
    }

    fn trip_all_cursors(&mut self, i_db: usize, write_only: bool) -> Result<()> {
        match self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) {
            Some(bt) => bt.trip_cursors(sqliters_types::extended::SQLITE_ABORT_ROLLBACK, write_only),
            None => Ok(()),
        }
    }

    fn btree_savepoint(&mut self, i_db: usize, op: i32, k: usize) -> Result<()> {
        // sqlite3BtreeSavepoint: "if( p && p->inTrans==TRANS_WRITE ){ ... }"
        let depth = self.ctx.inner.savepoints[self.ctx.inner.savepoints.len() - 1 - k].subsavepoint_depth;
        let Some(bt) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) else {
            return Ok(());
        };
        if bt.transaction_state() != TransactionState::Write {
            return Ok(());
        }
        if op == sqliters_vdbe::vdbe::SAVEPOINT_ROLLBACK {
            bt.rollback_to_subsavepoint(depth)
        } else {
            bt.pager_mut().release_subsavepoint(depth)
        }
    }

    fn savepoint_schema_reset(&mut self, k: usize) -> Result<()> {
        // sqlite3ExpirePreparedStatements(db, 0); sqlite3ResetAllSchemasOfConnection(db);
        // db->mDbFlags |= DBFLAG_SchemaChange; (the core gives every database the schema it
        // had when the savepoint was opened)
        let pos = self.ctx.inner.savepoints.len() - 1 - k;
        let schema_changed_since_sp = self.ctx.inner.schema_generation != self.ctx.inner.savepoints[pos].schema_gen_at_open;
        if self.ctx.inner.schema_changed_in_tx {
            self.ctx.inner.db_set.c_reset_all_schemas();
        }
        self.ctx.inner.db_set.invalidate_all_blobs();
        if schema_changed_since_sp {
            let saved = self.ctx.inner.savepoints[pos].schemas_at_open.clone();
            for db_slot in self.ctx.inner.db_set.slots_mut() {
                if let Some((_, saved_schema)) = saved.iter().find(|(inst, _)| *inst == db_slot.schema_instance_id) {
                    db_slot.replace_schema(saved_schema.clone());
                    db_slot.schema.rebind_collations(&self.ctx.inner.collations);
                } else if db_slot.btree.is_some() {
                    // (sqlite3ResetAllSchemasOfConnection: the next prepare reads it)
                    db_slot.replace_schema(crate::schema::Schema::default());
                }
            }
            self.ctx.inner.db_set.sync_temp_trigger_bindings_from_schema();
        }
        self.ctx.inner.schema_generation += 1;
        self.ctx.inner.v1_expire_generation += 1;
        self.ctx.inner.schema_changed_in_tx = true;
        Ok(())
    }

    fn savepoint_close(&mut self, k: usize, release: bool) {
        let pos = self.ctx.inner.savepoints.len() - 1 - k;
        self.sp_pos = pos;
        if release {
            self.ctx.inner.savepoints.truncate(pos);
        } else {
            // db->nDeferredCons = pSavepoint->nDeferredCons; (and the core's suspects, its
            // row-mutation log, the incremental blob handles that write)
            let sp = &self.ctx.inner.savepoints[pos];
            self.ctx.inner.deferred_fk_suspects = sp.deferred_fk_suspects.clone();
            if self.ctx.inner.schema_changed_in_tx {
                self.ctx.inner.deferred_fk_suspects.restore_machine_schema_generation(
                    sp.schema_gen_at_open, self.ctx.inner.schema_generation,
                );
            }
            let mlen = sp.mutation_len_at_open;
            #[cfg(feature = "x-cdc")]
            let cdc_len = sp.cdc_len_at_open;
            self.ctx.inner.mutation_pipeline.truncate(mlen);
            #[cfg(feature = "x-cdc")]
            self.ctx.inner.cdc.truncate_staged(cdc_len);
            self.ctx.inner.savepoints.truncate(pos + 1);
            self.ctx.inner.db_set.expire_writable_blobs();
            self.ctx.inner.rollback_count += 1;
        }
        self.ctx.publish();
    }

    fn create_btree(&mut self, i_db: usize, flags: i32) -> Result<sqliters_types::Pgno> {
        let bt = self.btree(i_db).ok_or_else(|| SqliteError::misuse("database has no b-tree"))?;
        if flags == 1 {
            bt.create_table()
        } else {
            bt.create_index()
        }
    }

    fn set_cookie(&mut self, i_db: usize, i_cookie: i32, val: i32, p5: u16) -> Result<()> {
        let slot = self
            .ctx
            .inner.db_set
            .slot_mut(DatabaseId(i_db))
            .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")))?;
        let bt = slot.btree.as_mut().ok_or_else(|| SqliteError::misuse("database has no b-tree"))?;
        {
            let hdr = bt.pager_mut().header_mut()?;
            match i_cookie {
                1 => hdr.schema_cookie = val as u32,
                2 => hdr.schema_format = val as u32,
                3 => hdr.default_cache_size = val,
                4 => hdr.largest_root_btree_page = val as u32,
                // BTREE_TEXT_ENCODING: sqlite3BtreeUpdateMeta() stores the value as given
                // (sqlite3StartTable() stamps ENC(db) with the first table)
                5 => {
                    hdr.text_encoding_unset = false;
                    hdr.text_encoding_stored = if val as u32 == hdr.text_encoding { 0 } else { val as u32 };
                }
                6 => hdr.user_version = val,
                7 => hdr.incremental_vacuum_mode = val as u32,
                8 => hdr.application_id = val,
                _ => {
                    return Err(SqliteError::new(
                        ErrorCode::Internal,
                        "vdbe: OP_SetCookie of this cookie is not ported",
                    ));
                }
            }
        }
        if i_cookie == 7 && bt.auto_vacuum_mode() != sqliters_pager::AutoVacuumMode::None {
            // sqlite3BtreeUpdateMeta(): "if( idx==BTREE_INCR_VACUUM ){ pBt->incrVacuum =
            // (u8)iMeta; }"
            let _ = bt.set_configured_auto_vacuum(if val != 0 {
                sqliters_pager::AutoVacuumMode::Incremental
            } else {
                sqliters_pager::AutoVacuumMode::Full
            });
        }
        if i_cookie == 1 {
            slot.schema.schema_cookie = (val as u32).wrapping_sub(u32::from(p5));
            slot.publish_cookie_to_shared_schema();
            self.ctx.inner.schema_changed_in_tx = true;
        }
        if i_db == 1 {
            self.ctx.inner.db_set.c_expire_all();
            self.ctx.stmt_tx.temp_ddl_expired = self.ctx.stmt_tx.exec_depth <= 1;
        }
        Ok(())
    }

    fn has_incrblob(&self) -> bool {
        !self.ctx.inner.db_set.open_blobs().is_empty()
    }

    fn invalidate_incrblob(&mut self, i_db: usize, root: u32, row: i64, clear: bool) {
        let Some(slot) = self.ctx.inner.db_set.slot(DatabaseId(i_db)) else { return };
        let instance = slot.schema_instance_id;
        let Some(table) = slot.schema.tables.iter().find(|t| t.root_pgno == root).map(|t| t.name.clone()) else {
            return;
        };
        if clear {
            self.ctx.inner.db_set.expire_blobs_for_table_clear(instance, &table);
        } else {
            self.ctx.inner.db_set.expire_blobs_for_row(instance, &table, row);
        }
    }

    fn attach(&mut self, z_file: &str, z_name: &str) -> Result<()> {
        // attach.c:213-220: the slot is bound, then "rc = sqlite3Init(db, &zErrDyn)" (attach.c:271)
        crate::attach::attach_func(self.ctx, z_file, z_name)?;
        if let Err(mut e) = self.init_attached_schema(z_name) {
            // attach.c:276-290: "sqlite3BtreeClose(db->aDb[iDb].pBt); ... sqlite3ResetAllSchemasOfConnection(db);
            // db->nDb = iDb;" the entry is removed again
            if let Some(id) = self.ctx.inner.db_set.find_db_id(z_name) {
                let _ = self.ctx.inner.db_set.detach_slot(id);
            }
            self.ctx.inner.db_set.c_reset_all_schemas();
            // attach.c:285-291: when sqlite3Init fails with no custom zErrDyn (e.g. SQLITE_LOCKED_SHAREDCACHE),
            // keep rc (SQLITE_LOCKED_SHAREDCACHE) and report "unable to open database: %s".
            if e.extended_code == sqliters_btree::SQLITE_LOCKED_SHAREDCACHE {
                e.message = format!("unable to open database: {z_file}");
            }
            return Err(e);
        }
        crate::attach::attach_loaded(self.ctx);
        Ok(())
    }

    fn detach(&mut self, z_name: &str) -> Result<()> {
        crate::attach::detach_func(self.ctx, z_name)
    }

    fn set_journal_mode(&mut self, i_db: usize, e_new: i32) -> Result<&'static str> {
        use sqliters_pager::JournalMode;
        // PAGER_JOURNALMODE_DELETE 0, PERSIST 1, OFF 2, TRUNCATE 3, MEMORY 4, WAL 5
        let target = match e_new {
            0 => JournalMode::Delete,
            1 => JournalMode::Persist,
            2 => JournalMode::Off,
            3 => JournalMode::Truncate,
            4 => JournalMode::Memory,
            _ => JournalMode::Wal,
        };
        let single_target = self.ctx.stmt_tx.journal_mode_single_target;
        crate::journal::apply_journal_mode_on_slot(self.ctx, DatabaseId(i_db), Some(target), single_target)
            .map(|mode| mode.as_str())
    }

    fn vacuum(&mut self, i_db: usize, into: Option<Value>) -> Result<()> {
        // vdbe.c:8509 (trunk ddce6cc): "if( db->pParse ) goto abort_due_to_schema_busy;"
        if self.ctx.inner.db_set.c_parse_active() {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "cannot change the schema while another statement is being prepared",
            ));
        }
        match self.run_vacuum(i_db, into) {
            Ok(()) => Ok(()),
            Err(VacuumFail::Clean(e)) => Err(e),
            Err(VacuumFail::LockRecoveryPending(e)) => {
                self.ctx.stmt_tx.vacuum_fail = Some(1);
                Err(e)
            }
        }
    }

    fn incr_vacuum(&mut self, i_db: usize) -> Result<bool> {
        let bt = self
            .btree(i_db)
            .ok_or_else(|| SqliteError::new(ErrorCode::Internal, "vdbe: OP_IncrVacuum without its btree"))?;
        bt.incremental_vacuum_step()
    }

    fn checkpoint(&mut self, i_db: usize, mode: i32) -> Result<(i64, i64, i64)> {
        use sqliters_pager::WalCheckpointMode;
        let mode = match mode {
            -1 => WalCheckpointMode::Noop,
            1 => WalCheckpointMode::Full,
            2 => WalCheckpointMode::Restart,
            3 => WalCheckpointMode::Truncate,
            _ => WalCheckpointMode::Passive,
        };
        // (iDb SQLITE_MAX_DB: every database)
        let i_db = (i_db < 12).then_some(DatabaseId(i_db));
        let res = crate::journal::sqlite3_checkpoint(self.ctx, i_db, mode)?;
        Ok((i64::from(res.busy), i64::from(res.n_log), i64::from(res.n_ckpt)))
    }

    fn destroy_btree(&mut self, i_db: usize, i_table: u32) -> Result<u32> {
        // "if( db->nVdbeRead > db->nVDestroy+1 ){ rc = SQLITE_LOCKED; p->errorAction = OE_Abort;"
        if self.ctx.activity.other_readers > 0 {
            let mut e = SqliteError::new(ErrorCode::Locked, "database table is locked");
            e.conflict_effect = sqliters_types::ConflictResolutionEffect::Abort;
            return Err(e);
        }
        // (a statement inside an application collation: U6, after C's own LOCKED check, which
        // an active outer statement always trips)
        self.index_search_conflict(i_db, i_table)?;
        let slot = self
            .ctx
            .inner.db_set
            .slot_mut(DatabaseId(i_db))
            .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")))?;
        let bt = slot.btree.as_mut().ok_or_else(|| SqliteError::misuse("database has no b-tree"))?;
        // sqlite3BtreeDropTable(db->aDb[iDb].pBt, pOp->p1, &iMoved)
        let Some(mv) = bt.drop_tree_relocating(i_table)? else {
            return Ok(0);
        };
        // sqlite3RootPageMoved(db, iDb, iMoved, pOp->p1): the tables and indexes of the
        // in-memory schema rooted at the moved page now root at the freed one (the codegen
        // updates the sqlite_schema rows itself, destroyRootPage()).
        for t in slot.schema.tables.iter_mut().filter(|t| t.root_pgno == mv.from) {
            t.root_pgno = mv.to;
        }
        for idx in slot.schema.indexes.iter_mut().filter(|i| i.root_pgno == mv.from) {
            idx.root_pgno = mv.to;
        }
        let inst = slot.schema_instance_id;
        crate::cgen::c_apply_schema_event(self.ctx, i_db, sqliters_codegen::sqliteint::SchemaEvent::RootMoved { from: mv.from, to: mv.to });
        self.ctx.inner.db_set.update_blob_root_page(inst, mv.from, mv.to);
        Ok(mv.from)
    }

    fn unlink_schema_object(&mut self, opcode: u8, i_db: usize, name: &str) -> Result<()> {
        // sqlite3UnlinkAndDeleteTable / Index / Trigger: the object leaves the in-memory schema
        // and DBFLAG_SchemaChange is set; the rest of the schema stays as it is.
        if opcode == sqliters_vdbe::opcodes::OP_DropTable
            && let Some(inst) = self.ctx.inner.db_set.slot(DatabaseId(i_db)).map(|s| s.schema_instance_id)
        {
            self.ctx.inner.db_set.invalidate_blobs_for_table(inst, name);
        }
        let tbl_before = self.ctx.inner.db_set.c_tbl_names();
        let reload_res = if i_db == 1 {
            // (the TEMP schema keeps the bindings of its triggers to other databases)
            self.ctx.inner.db_set.reload_temp_schema_preserving_bindings()
        } else if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
            let sc = &mut slot.schema;
            let is = |n: &str| n.eq_ignore_ascii_case(name);
            if opcode == sqliters_vdbe::opcodes::OP_DropTable {
                // sqlite3UnlinkAndDeleteTable(): the table leaves tblHash; deleteTable() frees
                // its indexes (idxHash) and with them their statistics.
                sc.tables.retain(|t| !is(&t.name));
                sc.views.retain(|v| !is(&v.name));
                sc.virtual_tables.retain(|v| !is(&v.name));
                sc.indexes.retain(|i| !is(&i.table_name));
                sc.stat1_rows.retain(|r| !is(&r.0));
            } else if opcode == sqliters_vdbe::opcodes::OP_DropIndex {
                // sqlite3UnlinkAndDeleteIndex()
                sc.indexes.retain(|i| !is(&i.name));
                sc.stat1_rows.retain(|r| r.1.as_deref().is_none_or(|i| !is(i)));
            } else {
                // sqlite3UnlinkAndDeleteTrigger()
                sc.triggers.retain(|t| !is(&t.name));
            }
            Ok(())
        } else {
            Ok(())
        };
        if let Err(e) = reload_res {
            self.ctx.inner.db_set.c_reset_all_schemas();
            return Err(e);
        }
        self.note_c_schema_change(i_db, &tbl_before, false);
        crate::cgen::c_apply_schema_event(self.ctx, i_db, sqliters_codegen::sqliteint::SchemaEvent::Unlink { opcode, name: name.to_owned() });
        self.ctx.inner.db_set.rebind_all_collations(&self.ctx.inner.collations);
        if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
            slot.publish_shared_schema_unlink(opcode, name);
        }
        self.ctx.inner.schema_generation += 1;
        self.ctx.inner.v1_expire_generation += 1;
        self.ctx.inner.schema_changed_in_tx = true;
        Ok(())
    }

    fn vtab_create(&mut self, i_db: usize, name: &str) -> Result<()> {
        let tbl_before = self.ctx.inner.db_set.c_tbl_names();
        crate::vtab_calls::vtab_call_create(self.ctx, DatabaseId(i_db), name)?;
        self.note_c_schema_change(i_db, &tbl_before, false);
        if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
            slot.publish_shared_schema_from_btree();
        }
        Ok(())
    }

    fn vtab_destroy(&mut self, i_db: usize, name: &str) -> Result<()> {
        let tbl_before = self.ctx.inner.db_set.c_tbl_names();
        crate::vtab_calls::vtab_call_destroy(self.ctx, DatabaseId(i_db), name)?;
        self.note_c_schema_change(i_db, &tbl_before, false);
        if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
            slot.publish_shared_schema_from_btree();
        }
        Ok(())
    }

    fn load_analysis(&mut self, i_db: usize) -> Result<()> {
        // sqlite3AnalysisLoad(): the statistics of sqlite_stat1 replace those of the schema
        // objects, and the record of C's statistics state follows (c_note_stats)
        self.ctx.inner.db_set.c_note_analyzed(i_db);
        // "Clear any prior statistics", then "if( (pStat1 = sqlite3FindTable(db,
        // "sqlite_stat1", sInfo.zDatabase)) && IsOrdinaryTable(pStat1) ){ zSql =
        // sqlite3MPrintf(db, "SELECT tbl,idx,stat FROM %Q.sqlite_stat1", sInfo.zDatabase); rc =
        // sqlite3_exec(db, zSql, analysisLoader, &sInfo, 0); }"
        // (the rows sqlite3AnalysisLoad() read, in the order its scan returned them)
        let mut loaded_rows: Option<crate::db_set::StatRows> = None;
        let read = match self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
            Some(slot) if slot.btree.is_some() => {
                slot.schema.clear_stat1_for_load().then(|| slot.name.replace('\'', "''"))
            }
            _ => None,
        };
        if let Some(z_db) = read {
            let sql = format!("SELECT tbl,idx,stat FROM '{z_db}'.sqlite_stat1");
            match self.nested_select(&sql)? {
                Some(mut rows) => {
                    loaded_rows = Some(rows.iter().filter_map(|r| {
                        let text = |v: Option<&Value>| match v {
                            None | Some(Value::Null) => None,
                            Some(Value::Blob(b)) | Some(Value::RawText(b)) => Some(String::from_utf8_lossy(b).into_owned()),
                            Some(Value::Text(t)) => Some(t.clone()),
                            Some(other) => Some(other.to_text_lossy()),
                        };
                        Some((text(r.first())?, text(r.get(1)), text(r.get(2))?))
                    }).collect());
                    // (under PRAGMA reverse_unordered_selects the scan returned the rows last
                    // first; the old catalog keeps them in table order)
                    if self.ctx.inner.db_set.c_flags_toggled() & 0x1000 != 0 {
                        rows.reverse();
                    }
                    let rows: Vec<[Value; 3]> = rows
                        .into_iter()
                        .map(|r| {
                            let mut it = r.into_iter();
                            [it.next().unwrap_or(Value::Null), it.next().unwrap_or(Value::Null), it.next().unwrap_or(Value::Null)]
                        })
                        .collect();
                    if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
                        slot.schema.apply_stat1_rows(rows);
                    }
                }
                // (a statement the machine cannot run yet: the schema reads the table)
                None => {
                    if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db))
                        && let Some(ref mut bt) = slot.btree
                    {
                        slot.schema.reload_stat1(bt)?;
                        let mut rows = slot.schema.stat1_rows.clone();
                        if slot.c_stat_reverse {
                            rows.reverse();
                        }
                        loaded_rows = Some(rows);
                    }
                }
            }
        }
        #[cfg(feature = "stat4")]
        let mut loaded_stat4: Vec<sqliters_codegen::sqliteint::Stat4Row> = Vec::new();
        #[cfg(feature = "stat4")]
        {
            let stat4_enabled = (self.ctx.inner.c_test_optimization_disable_mask
                & sqliters_codegen::consts::SQLITE_Stat4)
                == 0;
            let z_db_stat4 = if stat4_enabled {
                self.ctx.inner.db_set.slot(DatabaseId(i_db)).and_then(|slot| {
                    let is_ordinary = slot.btree.is_some()
                        && slot
                            .schema
                            .tables
                            .iter()
                            .any(|t| t.name.eq_ignore_ascii_case("sqlite_stat4") && t.root_pgno > 1);
                    is_ordinary.then(|| slot.name.replace('\'', "''"))
                })
            } else {
                None
            };
            if let Some(z_db) = z_db_stat4 {
                // analyze.c:1898-1903: run both queries of loadStatTbl so schema errors propagate
                let sql1 = format!("SELECT idx,count(*) FROM '{z_db}'.sqlite_stat4 GROUP BY idx COLLATE nocase");
                let _ = self.nested_select(&sql1)?;
                let sql2 = format!("SELECT idx,neq,nlt,ndlt,sample FROM '{z_db}'.sqlite_stat4");
                if let Some(rows) = self.nested_select(&sql2)? {
                    let text = |v: Option<&Value>| match v {
                        None | Some(Value::Null) => None,
                        Some(Value::Blob(b)) | Some(Value::RawText(b)) => Some(String::from_utf8_lossy(b).into_owned()),
                        Some(Value::Text(t)) => Some(t.clone()),
                        Some(other) => Some(other.to_text_lossy()),
                    };
                    let blob = |v: Option<&Value>| match v {
                        None | Some(Value::Null) => Vec::new(),
                        Some(Value::Blob(b)) | Some(Value::RawText(b)) => b.clone(),
                        Some(Value::Text(t)) => t.as_bytes().to_vec(),
                        Some(other) => other.to_text_lossy().into_bytes(),
                    };
                    loaded_stat4 = rows
                        .into_iter()
                        .filter_map(|r| {
                            let idx_name = text(r.first())?;
                            Some((
                                idx_name,
                                text(r.get(1)).unwrap_or_default(),
                                text(r.get(2)).unwrap_or_default(),
                                text(r.get(3)).unwrap_or_default(),
                                blob(r.get(4)),
                            ))
                        })
                        .collect();
                }
            }
        }
        self.ctx.inner.db_set.c_note_stats(true);
        // (the rows sqlite3AnalysisLoad() read, in the order it read them)
        #[cfg(feature = "stat4")]
        crate::cgen::c_apply_schema_event(
            self.ctx,
            i_db,
            sqliters_codegen::sqliteint::SchemaEvent::LoadAnalysis(
                loaded_rows.unwrap_or_default(),
                loaded_stat4,
            ),
        );
        #[cfg(not(feature = "stat4"))]
        crate::cgen::c_apply_schema_event(
            self.ctx, i_db, sqliters_codegen::sqliteint::SchemaEvent::LoadAnalysis(loaded_rows.unwrap_or_default()),
        );
        if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
            slot.publish_shared_schema_from_btree();
        }
        self.ctx.inner.schema_generation = self.ctx.inner.schema_generation.wrapping_add(1);
        self.ctx.inner.v1_expire_generation = self.ctx.inner.v1_expire_generation.wrapping_add(1);
        Ok(())
    }

    fn reset_one_schema(&mut self, i_db: usize) {
        // sqlite3ResetOneSchema(): the schema of iDb and of TEMP is cleared
        for i in [i_db, 1] {
            if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i)) {
                slot.c_clear_schema();
                slot.reset_on_fault = true;
            }
        }
    }

    fn expire_prepared_statements(&mut self, advisory: bool) {
        if advisory {
            self.ctx.stmt_tx.advisory_expired_all = true;
        } else {
            self.ctx.inner.db_set.c_expire_all();
        }
    }

    fn parse_schema(&mut self, i_db: usize, z_where: Option<&[u8]>, p5: u16) -> Result<()> {
        if !self.ctx.stmt_tx.c_parsed_schema_dbs.contains(&i_db) {
            self.ctx.stmt_tx.c_parsed_schema_dbs.push(i_db);
        }
        let Some(where_bytes) = z_where else {
            return self.parse_schema_reload(i_db, p5);
        };
        if p5 != 0 {
            return Err(SqliteError::new(
                ErrorCode::Internal,
                "vdbe: OP_ParseSchema with P4 and p5!=0",
            ));
        }
        let (db_name, mx_page) = {
            let slot = self
                .ctx
                .inner.db_set
                .slot(DatabaseId(i_db))
                .ok_or_else(|| SqliteError::new(ErrorCode::Error, format!("unknown database index {i_db}")))?;
            let mx = slot.btree.as_ref().map_or(0, |bt| bt.pager().page_count());
            (slot.name.clone(), mx)
        };
        // vdbe.c:7468 sqlite3MPrintf(db, "SELECT*FROM\"%w\".%s WHERE %s ORDER BY rowid", zDbSName, zSchema, p4.z)
        let z_sql = self.schema_select_sql(&db_name, Some(where_bytes))?;
        let no_host = sqliters_codegen::NoHost::default();
        let mut db = sqliters_codegen::Db::new(&no_host);
        db.enc = match self.encoding {
            TextEncoding::Utf8 => 1,
            TextEncoding::Utf16Le => 2,
            TextEncoding::Utf16Be => 3,
        };
        db.flags ^= self.ctx.inner.db_set.c_flags_toggled();
        db.a_db = crate::cgen::database_infos(&self.ctx.inner.db_set);
        let prog = match sqliters_codegen::prepare_parse_schema_select_bytes(db, &z_sql) {
            PrepareResult::Program(p) => p,
            PrepareResult::Error { code, message, .. } => {
                self.ctx.inner.db_set.c_reset_all_schemas();
                return Err(SqliteError::with_extended(code, message));
            }
            PrepareResult::Unsupported(why) => {
                self.ctx.inner.db_set.c_reset_all_schemas();
                return Err(SqliteError::new(ErrorCode::Internal, format!("OP_ParseSchema: {why}")));
            }
        };
        let mut inner_vm = Vdbe::new(Arc::new(*prog));
        inner_vm.rewind();
        let mut n_init_row = 0usize;
        // (the rows sqlite3InitCallback() parses into C's loaded schema)
        let mut init_rows: Vec<sqliters_codegen::build_tab::SchemaRow> = Vec::new();
        let step_res = (|| -> Result<()> {
            while inner_vm.exec(self)? {
                n_init_row += 1;
                let row = inner_vm.result_row();
                let text = |k: usize| row.get(k).and_then(sqliters_vdbe::attach_c::value_text);
                let sql_raw = row.get(4).and_then(|m| {
                    let vt = m.value_type();
                    if ((vt == 3 && m.enc <= 1) || vt == 4) && std::str::from_utf8(&m.z).is_err() {
                        let end = m.z.iter().position(|&c| c == 0).unwrap_or(m.z.len());
                        Some(m.z[..end].to_vec())
                    } else {
                        None
                    }
                });
                init_rows.push(sqliters_codegen::build_tab::SchemaRow {
                    ty: text(0).unwrap_or_default(),
                    name: text(1).unwrap_or_default(),
                    tbl_name: text(2).unwrap_or_default(),
                    rootpage: row.get(3).map_or(0, |m| m.int_value() as u32),
                    sql: text(4),
                    sql_raw,
                    name_null: row.get(1).is_none_or(|m| m.to_value() == Value::Null),
                    root_null: row.get(3).is_none_or(|m| m.to_value() == Value::Null),
                    root_invalid: false,
                });
                let root = row.get(3).map(Mem::int_value).unwrap_or(0);
                // sqlite3InitCallback(): "if( sqlite3GetUInt32(argv[3], &db->init.newTnum)==0
                // || (db->init.newTnum>pData->mxPage && pData->mxPage>0) )" - a view or a
                // trigger has rootpage 0
                if (root < 0 || root > i64::from(u32::MAX) || (mx_page > 0 && root as u32 > mx_page))
                    && crate::schema::extra_schema_checks()
                {
                    return Err(SqliteError::corrupt(
                        "malformed database schema (?) - invalid rootpage",
                    ));
                }
            }
            if n_init_row == 0 {
                return Err(SqliteError::corrupt("database disk image is malformed"));
            }
            Ok(())
        })();
        self.ctx.inner.progress.add_ops(inner_vm.n_vm_step);
        if let Err(e) = step_res {
            self.ctx.inner.db_set.c_reset_all_schemas();
            return Err(e);
        }
        let tbl_before = self.ctx.inner.db_set.c_tbl_names();
        // sqlite3InitCallback() runs for the rows the WHERE clause selects only. The rows of a
        // CREATE TABLE ("tbl_name='%q' AND type!='trigger'", sqlite3EndTable()) are read into
        // the catalog incrementally; other rows make the whole schema be read again.
        let created_table = std::str::from_utf8(where_bytes)
            .ok()
            .and_then(|w| w.strip_prefix("tbl_name='"))
            .and_then(|rest| rest.strip_suffix("' AND type!='trigger'"))
            .filter(|q| !q.replace("''", "").contains('\''))
            .map(|q| q.replace("''", "'"));
        let reload_res = if i_db == 1 {
            self.ctx.inner.db_set.reload_temp_schema_preserving_bindings()
        } else if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
            let incremental = match (&created_table, slot.btree.as_mut()) {
                (Some(tbl), Some(bt)) => slot.schema.parse_created_table(bt, tbl),
                _ => Ok(false),
            };
            match incremental {
                Ok(true) => Ok(()),
                Ok(false) => slot.reload_schema_for_parse(),
                Err(e) => Err(e),
            }
        } else {
            Ok(())
        };
        if let Err(e) = reload_res {
            self.ctx.inner.db_set.c_reset_all_schemas();
            return Err(e);
        }
        // sqlite3InitCallback(): "if( pX->tblHash.count + pX->idxHash.count +
        // pX->trigHash.count > db->aLimit[SQLITE_LIMIT_SCHEMA] )" stops the schema query with
        // "too many schema objects"; OP_ParseSchema then resets every schema
        let limit = self.ctx.inner.db_set.c_limits[13];
        if let Some(e) = self
            .ctx
            .inner.db_set
            .slot(DatabaseId(i_db))
            .and_then(|slot| crate::schema::c_schema_limit_error(slot.schema.c_object_count(), limit))
        {
            self.ctx.inner.db_set.c_schema_load_failed = true;
            self.ctx.inner.db_set.c_clear_all_schemas();
            return Err(e);
        }
        // hash.c:266 (trunk 195a22d): enforce SQLITE_TESTCTRL_MXHASH on tblHash/idxHash/trigHash.
        let mx_hash = sqliters_types::mx_hash() as usize;
        if mx_hash != u32::MAX as usize
            && let Some(slot) = self.ctx.inner.db_set.slot(DatabaseId(i_db))
        {
            let n_tbl = 1
                + slot.schema.tables.len()
                + slot.schema.views.len()
                + slot.schema.virtual_tables.len();
            let n_idx = slot.schema.indexes.len();
            let n_trig = slot.schema.triggers.len();
            let exceeded = init_rows.iter().any(|r| match r.ty.as_str() {
                "table" | "view" => n_tbl > mx_hash,
                "index" => n_idx > mx_hash,
                "trigger" => n_trig > mx_hash,
                _ => false,
            });
            if exceeded {
                self.ctx.inner.db_set.c_reset_all_schemas();
                return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
            }
        }
        self.note_c_schema_change(i_db, &tbl_before, true);
        crate::cgen::c_apply_schema_event(self.ctx, i_db, sqliters_codegen::sqliteint::SchemaEvent::Parse(init_rows));
        self.ctx.inner.db_set.rebind_all_collations(&self.ctx.inner.collations);
        if let Some(slot) = self.ctx.inner.db_set.slot_mut(DatabaseId(i_db)) {
            slot.publish_shared_schema_from_btree();
        }
        self.ctx.inner.schema_generation += 1;
        self.ctx.inner.v1_expire_generation += 1;
        self.ctx.inner.schema_changed_in_tx = true;
        Ok(())
    }

    host_common!();
}

/// The part of `sqlite3VdbeHalt(p)` that ends the transaction, for a statement that ran
/// without error and changes no row itself (`OP_AutoCommit`, `OP_Savepoint` RELEASE of the
/// transaction savepoint). See [`VdbeHost::halt_transaction`].
pub(crate) fn halt_transaction(ctx: &mut ExecContext<'_>, read_only: bool) -> Result<Option<SqliteError>> {
    use crate::txn::CommitFailureDisposition;
    let auto_commit = !ctx.inner.explicit_tx && !ctx.inner.implicit_savepoint_tx;
    // "if( !sqlite3VtabInSync(db) && db->autoCommit && db->nVdbeWrite==(p->readOnly==0) )"
    // (this statement is the writer when it is not read-only; no statement of the connection
    // runs inside xSync when a transaction statement runs)
    let n_vdbe_write = ctx.activity.other_writers as i32 + i32::from(!read_only);
    if !(auto_commit && n_vdbe_write == i32::from(!read_only)) {
        // eStatementOp = SAVEPOINT_RELEASE: the statement has no statement transaction
        return Ok(None);
    }
    // "if( p->rc==SQLITE_OK || (p->errorAction==OE_Fail && !isSpecialError) )"
    let rc: Result<()> = match crate::txn::check_deferred_fks(ctx) {
        // ("if( NEVER(p->readOnly) ) return SQLITE_ERROR": OP_AutoCommit / OP_Savepoint checked)
        Err(e) if e.code == ErrorCode::Constraint => Err(sqliters_vdbe::vdbe::fk_error()),
        Err(e) => Err(e),
        Ok(()) if ctx.inner.db_set.corrupt_rdonly() => {
            // "rc = SQLITE_CORRUPT; db->flags &= ~SQLITE_CorruptRdOnly;"
            ctx.inner.db_set.set_corrupt_rdonly(false);
            Err(SqliteError::new(ErrorCode::Corrupt, "database disk image is malformed"))
        }
        Ok(()) => {
            // rc = vdbeCommit(db, p)
            let saved = ctx.inner.savepoints.clone();
            match crate::txn::commit_all_databases(ctx) {
                Ok(()) => Ok(()),
                Err((e, CommitFailureDisposition::LeaveOpen)) if e.code == ErrorCode::Busy && read_only => {
                    // "if( rc==SQLITE_BUSY && p->readOnly ){ sqlite3VdbeLeave(p); return SQLITE_BUSY; }"
                    return Err(e);
                }
                Err((e, CommitFailureDisposition::LeaveOpen)) if e.code == ErrorCode::Busy => Err(e),
                Err((e, CommitFailureDisposition::LeaveOpen)) if e.code == ErrorCode::Constraint => Err(e),
                Err((e, CommitFailureDisposition::LeaveOpen)) => {
                    // An I/O error of the commit (two-phase commit): C rolls the transaction back
                    // ("sqlite3RollbackAll(db, SQLITE_OK)", autocommit 1; the pager is in its error
                    // state and the journal stays hot until the next access). The core's pager has
                    // no error state: its transaction stays open as in the core's own COMMIT
                    // (difference E28, `m3c/fault/fault.c`).
                    return Err(e);
                }
                Err((e, CommitFailureDisposition::RolledBack)) => {
                    // (the core's coordinator rolled back already and cleared the transaction
                    // state; C keeps the savepoints and db->autoCommit as they are)
                    ctx.inner.savepoints = saved;
                    ctx.publish();
                    return Ok(Some(e));
                }
            }
        }
    };
    match rc {
        Err(e) => {
            // "sqlite3SystemError(db, rc); p->rc = rc; sqlite3RollbackAll(db, SQLITE_OK);
            //  p->nChange = 0;"
            let had_write_tx = ctx.inner.db_set.any_in_write_transaction();
            let _ = crate::txn::rollback_all_databases_trip(ctx, true, 0);
            ctx.inner.rollback_count += 1;
            ctx.inner.in_user_btree_tx = false;
            ctx.inner.schema_changed_in_tx = false;
            ctx.inner.deferred_fk_suspects.clear();
            ctx.inner.mutation_pipeline.clear();
            ctx.publish();
            if had_write_tx {
                ctx.inner.call_rollback_hook(Some(ctx.shared))?;
            }
            Ok(Some(e))
        }
        Ok(()) => {
            // "db->nDeferredCons = 0; db->nDeferredImmCons = 0; db->flags &= ~SQLITE_DeferFKs;
            //  sqlite3CommitInternalChanges(db);"
            ctx.inner.deferred_fk_suspects.clear();
            ctx.inner.schema_changed_in_tx = false;
            ctx.inner.in_user_btree_tx = false;
            ctx.inner.mutation_pipeline.clear();
            ctx.publish();
            Ok(None)
        }
    }
}

/// The bound parameters: values, text encodings, and zero-blob lengths (`sqlite3_bind_zeroblob`).
pub(crate) type BoundParams<'a> =
    (&'a [Value], &'a [Option<TextEncoding>], &'a [i32], &'a [Option<sqliters_types::RuntimePointer>]);

/// Load text registers in the encoding from `bind`, including after a reprepare.
/// Returns `SQLITE_NOMEM` if a budgeted `Mem` copy fails (`sqlite3_bind_text`/`bindText`).
fn bind_machine_parameters(
    vm: &mut Vdbe,
    (values, text_encodings, zero, pointers): BoundParams<'_>,
    current_encoding: TextEncoding,
) -> Result<()> {
    debug_assert_eq!(values.len(), text_encodings.len());
    let _ = sqliters_types::membudget::take_malloc_failed();
    for (i, (value, encoding)) in values.iter().zip(text_encodings).enumerate() {
        let encoding = encoding.unwrap_or(current_encoding) as u8;
        match zero.get(i) {
            Some(&n) if n > 0 => vm.bind_zeroblob(i + 1, n),
            _ => match pointers.get(i) {
                Some(Some(pointer)) => vm.bind_pointer(i + 1, pointer),
                _ => vm.bind(i + 1, value),
            },
        }
        if sqliters_types::membudget::take_malloc_failed() {
            return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
        }
        vm.a_var[i].change_encoding(encoding);
        vm.a_var[i].enc = encoding;
        if sqliters_types::membudget::take_malloc_failed() {
            return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
        }
    }
    Ok(())
}

/// Steps executed between the eager VM's successive RETURNING boundaries.
#[derive(Debug, Default)]
pub(crate) struct ReturningVmSteps {
    pub(crate) rows: std::collections::VecDeque<u32>,
    pub(crate) terminal: u32,
    /// The terminal result was an interruption from the VM itself.
    pub(crate) interrupted: bool,
}

impl ReturningVmSteps {
    pub(crate) fn next_row(&mut self) -> u32 {
        self.rows.pop_front().expect("one VM step delta per RETURNING row")
    }
}

/// A statement that writes, run by the machine to its end inside the core's write
/// statement (`lib.rs`: the implicit transaction, the statement savepoint, the commit or
/// the abort of the statement are the core's, as for its own executor). `prog` is the
/// program C generates for the statement.
///
/// What `sqlite3VdbeHalt` does with the counters: a statement that ends normally sets
/// `changes()` to its `nChange` and adds it to `total_changes()`.
pub(crate) fn run_write(
    ctx: &mut ExecContext<'_>,
    prog: &Arc<Program>,
    params: BoundParams<'_>,
    sql: &str,
    mut returning_steps: Option<&mut ReturningVmSteps>,
) -> Result<crate::exec_ctx::QueryOutput> {
    let mut vm = begin_write_vm_reuse(ctx, prog, None, params, sql)?;
    let mut rows: Vec<Vec<Value>> = Vec::new();
    let res = with_write_host(ctx, |host| {
        let mut previous_steps = 0;
        let r = loop {
            let result = vm.exec(host);
            if let Some(steps) = returning_steps.as_deref_mut() {
                let current = vm.a_counter[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                let delta = current.wrapping_sub(previous_steps);
                previous_steps = current;
                if matches!(result, Ok(true)) {
                    steps.rows.push_back(delta);
                } else {
                    steps.terminal = delta;
                    steps.interrupted = result.as_ref().is_err_and(|error| error.code == ErrorCode::Interrupt);
                }
            }
            match result {
                Ok(true) => rows.push(vm.result_row().iter().map(module_row_value).collect()),
                Ok(false) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        host.ctx.inner.progress.add_ops(vm.n_vm_step);
        finish_write_vm(host, &mut vm, r, !rows.is_empty(), sql)
    });
    crate::txn::c_statement_halt(ctx);
    crate::txn::note_corrupt_in_transaction(ctx, &res);
    res.map(|()| crate::exec_ctx::QueryOutput { column_names: Vec::new(), rows })
}

pub(crate) fn begin_write_vm_reuse(
    ctx: &mut ExecContext<'_>,
    prog: &Arc<Program>,
    reusable: Option<Box<Vdbe>>,
    params: BoundParams<'_>,
    sql: &str,
) -> Result<Box<Vdbe>> {
    // vdbe.c OP_Transaction (xSavepoint of a module) fails inside sqlite3VdbeExec, so its
    // SQLITE_CORRUPT reaches "abort_due_to_error: if( rc==SQLITE_CORRUPT && db->autoCommit==0 )
    // db->flags |= SQLITE_CorruptRdOnly" like any other error of the statement.
    let res = begin_write_vm_inner(ctx, prog, reusable, params, sql);
    crate::txn::note_corrupt_in_transaction(ctx, &res);
    res
}

fn begin_write_vm_inner(
    ctx: &mut ExecContext<'_>,
    prog: &Arc<Program>,
    reusable: Option<Box<Vdbe>>,
    params: BoundParams<'_>,
    sql: &str,
) -> Result<Box<Vdbe>> {
    // `Vdbe.usesStmtJournal` (C: `isMultiWrite && mayAbort`): without it C opens no
    // statement transaction.
    sqliters_types::dtrace!("TR|stmt|usj|v={}", u8::from(prog.uses_stmt_journal));
    if let Some(_sp_slot) = ctx.stmt_tx.stmt_sp_slot {
        if prog.uses_stmt_journal {
            sqliters_types::dtrace!("TR|stmt|journal|open");
            // OP_Transaction (vdbe.c:4427) invokes open_vtab_stmt_savepoint() after checking the
            // schema cookie so a recursive DDL in xSavepoint does not cause a false SQLITE_SCHEMA.
        } else {
            ctx.stmt_tx.stmt_sp_slot = None;
            ctx.stmt_tx.no_stmt_journal = true;
        }
    }
    let mut vm = match reusable {
        Some(vm) if Arc::ptr_eq(&vm.prog, prog) => {
            let mut vm = vm;
            vm.rewind();
            vm
        }
        Some(mut vm) => {
            vm.rebind(Arc::clone(prog));
            vm
        }
        None => match ctx.inner.recycled_vdbe.take() {
            Some(mut vm) => {
                vm.rebind(Arc::clone(prog));
                vm
            }
            None => Box::new(Vdbe::new(Arc::clone(prog))),
        },
    };
    bind_machine_parameters(&mut vm, params, ctx.encoding())?;
    vm.trace_sql(sql);
    ctx.stmt_tx.exec_depth += 1;
    Ok(vm)
}

fn with_write_host<R>(
    ctx: &mut ExecContext<'_>,
    run: impl FnOnce(&mut WriteHost<'_, '_>) -> R,
) -> R {
    let encoding = ctx.encoding();
    run(&mut WriteHost { ctx, encoding, control: false, sp_pos: 0 })
}

/// Runs C's program of a PRAGMA on the no-lock lease (PRAGMA journal_mode: OP_JournalMode for
/// each database it names, then OP_ResultRow) and returns its rows.
pub(crate) fn run_nolock_pragma_program(
    ctx: &mut ExecContext<'_>,
    prog: &Arc<Program>,
    params: BoundParams<'_>,
    sql: &str,
) -> Result<crate::exec_ctx::QueryOutput> {
    use sqliters_vdbe::opcodes::OP_JournalMode;
    // The core's journal-mode change stages a change of several databases together
    // (`crate::journal::apply_journal_mode_on_slot`): how many the program changes decides it.
    let targets: Vec<i32> = prog.a_op.iter().filter(|op| op.opcode == OP_JournalMode).map(|op| op.p3).collect();
    ctx.stmt_tx.journal_mode_single_target = targets.len() == 1;
    if targets.len() > 1
        && let Some(&mode) = targets.first()
        && mode >= 0
    {
        let target = match mode {
            0 => sqliters_pager::JournalMode::Delete,
            1 => sqliters_pager::JournalMode::Persist,
            2 => sqliters_pager::JournalMode::Off,
            3 => sqliters_pager::JournalMode::Truncate,
            4 => sqliters_pager::JournalMode::Memory,
            _ => sqliters_pager::JournalMode::Wal,
        };
        ctx.stmt_tx.coordinated_journal_mode = crate::journal::can_coordinate_journal_mode(ctx, target);
    }
    let encoding = ctx.encoding();
    let mut vm = Vdbe::new(Arc::clone(prog));
    vm.rewind();
    bind_machine_parameters(&mut vm, params, encoding)?;
    vm.trace_sql(sql);
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0 };
    let mut rows = Vec::new();
    let r = loop {
        match vm.exec(&mut host) {
            Ok(true) => rows.push(vm.result_row().iter().map(module_row_value).collect()),
            Ok(false) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    if vm.not_halted {
        vm.halt(&mut host);
    }
    host.ctx.inner.progress.add_ops(vm.n_vm_step);
    if vm.expired_on_reset || vm.expired {
        *host.ctx.expire_self_only = true;
    }
    r.map(|()| crate::exec_ctx::QueryOutput { column_names: column_names(prog).unwrap_or_default(), rows })
}

/// Runs C's VACUUM program (sqlite3Vacuum: the INTO expression, then OP_Vacuum). The failure
/// keeps the kind `run_vacuum` gave it.
pub(crate) fn run_vacuum_program(
    ctx: &mut ExecContext<'_>,
    prog: &Arc<Program>,
    params: BoundParams<'_>,
    sql: &str,
) -> std::result::Result<crate::exec_ctx::QueryOutput, VacuumFail> {
    let encoding = ctx.encoding();
    let mut vm = Vdbe::new(Arc::clone(prog));
    vm.rewind();
    if let Err(err) = bind_machine_parameters(&mut vm, params, encoding) {
        return Err(VacuumFail::Clean(err));
    }
    vm.trace_sql(sql);
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0 };
    let r = loop {
        match vm.exec(&mut host) {
            Ok(true) => {}
            Ok(false) => break Ok(()),
            Err(e) => break Err(e),
        }
    };
    if vm.not_halted {
        vm.halt(&mut host);
    }
    host.ctx.inner.progress.add_ops(vm.n_vm_step);
    match r {
        Ok(()) => Ok(crate::exec_ctx::QueryOutput::default()),
        Err(e) => Err(match host.ctx.stmt_tx.vacuum_fail.take() {
            Some(1) => VacuumFail::LockRecoveryPending(e),
            _ => VacuumFail::Clean(e),
        }),
    }
}

/// Runs the machine of a module's blob handle (vdbeblob.c's program) up to its next result row
/// (`Ok(true)`) or its halt (`Ok(false)`); the steps it ran are added to the progress count.
pub(crate) fn exec_module_blob_vm(ctx: &mut ExecContext<'_>, vm: &mut Vdbe) -> Result<bool> {
    let encoding = ctx.encoding();
    let before = vm.n_vm_step;
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0 };
    let r = vm.exec(&mut host);
    host.ctx.inner.progress.add_ops(vm.n_vm_step.wrapping_sub(before));
    r
}

/// `sqlite3_finalize()` of a blob handle's statement: `sqlite3VdbeHalt()` closes its cursor.
pub(crate) fn halt_module_blob_vm(ctx: &mut ExecContext<'_>, vm: &mut Vdbe) {
    let encoding = ctx.encoding();
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0 };
    if !vm.halted {
        vm.halt(&mut host);
    }
}

/// A virtual-table module runs one statement of its own on the connection (C: the module's
/// sqlite3_prepare_v3() + sqlite3_step(), e.g. the shadow table statements of fts5 and rtree):
/// C's generator prepares it and the machine runs it to its end. Returns its result rows and
/// the rows it changed (`p->nChange`); `None` when the statement is not one statement or the
/// generator or the machine cannot run it (the caller runs it another way).
pub(crate) fn run_module_statement(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
) -> Option<Result<(Vec<Vec<Value>>, u64)>> {
    // prepare.c:695 (`sqlite3LockAndPrepare`): hold all b-tree mutexes while preparing and
    // executing a nested virtual-table statement (`shared9-1.5..1.7`).
    let entered = !ctx.inner.db_set.all_btrees_held();
    if entered {
        ctx.inner.db_set.enter_btrees();
    }
    let out = (|| {
        // sqlite3_step(): "while( (rc = sqlite3Step(v))==SQLITE_SCHEMA && cnt++ <
        // SQLITE_MAX_SCHEMA_RETRY ){ ... rc2 = rc = sqlite3Reprepare(v); ... }"
        for _ in 0..crate::SQLITE_MAX_SCHEMA_RETRY {
            match run_module_statement_once(ctx, sql, params)? {
                Err(e) if e.code == ErrorCode::Schema => {
                    // (OP_Transaction found the schema cookie changed: sqlite3ResetOneSchema(db,
                    // iDb); sqlite3Reprepare() prepares the statement on the reloaded schema)
                    if let Err(e) = reload_changed_schemas(ctx) {
                        return Some(Err(e));
                    }
                }
                r => return Some(r),
            }
        }
        Some(Err(SqliteError::new(ErrorCode::Schema, "database schema has changed")))
    })();
    if entered {
        ctx.inner.db_set.leave_btrees();
    }
    out
}

/// The schemas whose cookie another connection changed are read again (sqlite3ResetOneSchema
/// and the load of sqlite3Reprepare's prepare).
pub(crate) fn reload_changed_schemas(ctx: &mut ExecContext<'_>) -> Result<()> {
    let mut changed = false;
    for i in 0..ctx.inner.db_set.slot_count() {
        let Some(slot) = ctx.inner.db_set.slots_mut().get_mut(i) else { continue };
        let name = slot.name.clone();
        let Some(bt) = slot.btree.as_mut() else { continue };
        let cookie = bt.pager().header().schema_cookie;
        if slot.schema.loaded && slot.schema.schema_cookie != cookie {
            slot.schema.ensure_fresh_in_tx_for_schema(bt, &name)?;
            ctx.inner.db_set.c_vtab_schema_clear(i);
            changed = true;
        }
    }
    if changed {
        ctx.inner.db_set.rebind_all_collations(&ctx.inner.collations);
        ctx.inner.db_set.reconcile_temp_triggers()?;
        ctx.inner.schema_generation += 1;
    }
    Ok(())
}

/// One attempt of [`run_module_statement`].
/// `sqlite3_column_count()` of a statement a module prepares (rtreecheck()'s
/// "SELECT * FROM db.tab" of a view): the result columns of C's program, `None` when the
/// prepare fails.
pub(crate) fn module_statement_column_count(ctx: &ExecContext<'_>, sql: &str) -> Option<i64> {
    let (res, _) = crate::cgen::prepare_nested(
        &crate::cgen::DbState::of_ctx(ctx),
        &ctx.inner.functions,
        &ctx.inner.collations,
        sql,
        true,
        None,
    );
    match res {
        PrepareResult::Program(p) => Some(i64::from(p.n_res_column)),
        _ => None,
    }
}

/// A module's `sqlite3_prepare_v3()` without running the statement (flags of
/// `ModulePrepFlagsScope`): C's error when the generator refuses it.
pub(crate) fn module_statement_prepare_check(ctx: &mut ExecContext<'_>, sql: &str) -> Result<()> {
    ctx.inner.c_read_pending_schema_rows()?;
    let flags = crate::cgen::module_prep_flags();
    let _prep_flags = (flags != 0).then(|| crate::cgen::PrepFlagsScope::enter(flags));
    match crate::cgen::c_prepare_module_check(ctx.inner, sql) {
        PrepareResult::Error { code, message, .. } => Err(SqliteError::with_extended(code, message)),
        _ => Ok(()),
    }
}

fn run_module_statement_once(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
) -> Option<Result<(Vec<Vec<Value>>, u64)>> {
    let mut mode = ModuleExecMode::Rows(Vec::new());
    let n_change = match run_module_statement_once_mode(ctx, sql, params, &mut mode)? {
        Ok(n) => n,
        Err(e) => return Some(Err(e)),
    };
    let ModuleExecMode::Rows(rows) = mode else {
        unreachable!();
    };
    Some(Ok((rows, n_change)))
}

pub(crate) enum ModuleExecMode<'a> {
    /// Discard result rows (for `execute_sql*`).
    Discard,
    /// Collect all result rows (or only the first when `MODULE_FIRST_ROW_ONLY` is set).
    Rows(Vec<Vec<Value>>),
    /// Stop after the first result row and decode column 0 as an integer.
    FirstInt(Option<i64>),
    /// Stop after the first result row and copy column 0 bytes into the provided buffer.
    FirstBlob(&'a mut Vec<u8>, bool),
    /// Stop after the first result row and take column 0's typed [`sqliters_types::RuntimePointer`].
    FirstPointer(Option<sqliters_types::RuntimePointer>),
}

fn run_module_statement_once_mode(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
    mode: &mut ModuleExecMode<'_>,
) -> Option<Result<u64>> {
    // sqlite3LockAndPrepare -> sqlite3Prepare -> sqlite3RunParser -> sqlite3ReadSchema
    // (build.c:430-434, prepare.c:459-478): the module's statement reads a schema the statement running it left
    // unloaded (sqlite3RollbackAll -> sqlite3ResetAllSchemasOfConnection)
    if ctx.inner.db_set.slots().iter().any(|s| s.btree.is_some() && !s.schema.loaded)
        && let Err(e) = ctx.inner.ensure_schemas_loaded_for_prepare(false)
    {
        return Some(Err(e));
    }
    let key = {
        let ctx = &*ctx;
        crate::cgen::nested_prepare_key(
            &crate::cgen::DbState::of_ctx(ctx), &ctx.inner.functions, &ctx.inner.collations, ctx.inner.schema_generation,
        )
    };
    let (vm, touches_temp, uses_stmt_journal, write_dbs) =
        match ctx.inner.db_set.vtab_registry_mut().take_kept_module_stmt(sql, key) {
            Some(kept) => kept,
            None => {
                if let Err(e) = ctx.inner.c_read_pending_schema_rows() {
                    return Some(Err(e));
                }
                // (C connects a virtual table the generator meets as it codes the statement,
                // vtabCallConstructor(): one not connected yet is connected and the statement
                // prepared again - PRAGMA table_list of a renamed fts5 table)
                let mut tried: Vec<(usize, String)> = Vec::new();
                let (res, tail) = loop {
                    let outer = crate::cgen::begin_vtab_miss_log();
                    let (res, tail) = {
                        let ctx = &*ctx;
                        // (sqlite3_prepare_v3() of the module's statement: its flags)
                        let module_flags = crate::cgen::module_prep_flags();
                        let _prep_flags = (module_flags != 0).then(|| crate::cgen::PrepFlagsScope::enter(module_flags));
                        crate::cgen::prepare_nested(
                            &crate::cgen::DbState::of_ctx(ctx),
                            &ctx.inner.functions,
                            &ctx.inner.collations,
                            sql,
                            // (the module's statements are not shown to the authorizer: C shows
                            // them once, when the module prepares the statement it keeps - F1.10)
                            true,
                            None,
                        )
                    };
                    let misses = crate::cgen::end_vtab_miss_log(outer);
                    let mut connected = false;
                    for (i_db, table) in misses {
                        if tried.iter().any(|(d, t)| *d == i_db && t.eq_ignore_ascii_case(&table)) {
                            continue;
                        }
                        if let Err(e) = crate::vtab::ensure_vtab_connected(ctx, DatabaseId(i_db), &table, true) {
                            return Some(Err(e));
                        }
                        tried.push((i_db, table));
                        connected = true;
                    }
                    if !connected {
                        break (res, tail);
                    }
                };
                let prog = match res {
                    PrepareResult::Program(p) => p,
                    // (sqlite3_prepare of the statement failed: the module gets C's error)
                    PrepareResult::Error { code, message, .. } => {
                        return Some(Err(SqliteError::with_extended(code, message)));
                    }
                    PrepareResult::Unsupported(_) => return None,
                };
                if tail < sql.len()
                    && !sql[tail..].trim_start_matches(|c: char| c.is_ascii_whitespace() || c == ';').is_empty()
                {
                    return None;
                }
                // (a module that steps an `EXPLAIN <sql>` statement it prepared - ext/misc/explain.c:
                // sqlite3_step() on it is sqlite3VdbeList(), one row per instruction)
                if prog.explain != 0 {
                    let trig_eqp = ctx.inner.db_set.c_flags_toggled()
                        & sqliters_codegen::consts::SQLITE_TriggerEQP
                        != 0;
                    if let ModuleExecMode::Rows(rows) = mode {
                        *rows = crate::c_list_rows(&prog, ctx.encoding(), trig_eqp);
                    }
                    return Some(Ok(0));
                }
                // (SAVEPOINT / RELEASE / ROLLBACK TO code no sqlite3BeginWriteOperation, but their
                // opcodes change the connection's transaction state: the write machine runs them)
                let transaction_control = prog.a_op.iter()
                    .any(|op| matches!(op.opcode, sqliters_vdbe::opcodes::OP_Savepoint));
                let unsupported = if prog.read_only && !transaction_control {
                    sqliters_vdbe::vdbe::unsupported_reason(&prog)
                } else {
                    sqliters_vdbe::vdbe::unsupported_reason_write(&prog)
                };
                if unsupported.is_some() {
                    return None;
                }
                let prog = Arc::new(*prog);
                let (touches_temp, uses_stmt_journal, write_dbs) = ctx
                    .inner
                    .db_set
                    .vtab_registry_mut()
                    .keep_module_program(sql, key, Arc::clone(&prog));
                (Vdbe::new(prog), touches_temp, uses_stmt_journal, write_dbs)
            }
        };
    run_module_program_mode(ctx, vm, touches_temp, uses_stmt_journal, &write_dbs, sql, params, mode)
}

thread_local! {
    /// While set, a module statement is stepped once and then reset (a module that reads one
    /// row: `if( SQLITE_ROW==sqlite3_step(p) ){..} sqlite3_reset(p)`).
    static MODULE_FIRST_ROW_ONLY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While alive, the module statements run on this thread stop after their first result row.
pub(crate) struct ModuleFirstRowScope(bool);

impl ModuleFirstRowScope {
    pub(crate) fn enter() -> Self {
        ModuleFirstRowScope(MODULE_FIRST_ROW_ONLY.with(|c| c.replace(true)))
    }
}

impl Drop for ModuleFirstRowScope {
    fn drop(&mut self) {
        MODULE_FIRST_ROW_ONLY.with(|c| c.set(self.0));
    }
}

/// The module statement `sql` as the module kept it: its program is run again when nothing
/// that would expire C's statement changed (no parse, no prepare). `None`: nothing is kept
/// for the current state, the caller prepares it.
pub(crate) fn run_kept_module_statement(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
) -> Option<Result<(Vec<Vec<Value>>, u64)>> {
    let mut mode = ModuleExecMode::Rows(Vec::new());
    let n_change = match run_kept_module_statement_mode(ctx, sql, params, &mut mode)? {
        Ok(n) => n,
        Err(e) => return Some(Err(e)),
    };
    let ModuleExecMode::Rows(rows) = mode else {
        unreachable!();
    };
    Some(Ok((rows, n_change)))
}

/// Runs a kept module statement with a custom [`ModuleExecMode`] (discard rows, first int,
/// or first blob), returning `None` if not currently kept for the active connection key.
pub(crate) fn run_kept_module_statement_mode(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
    mode: &mut ModuleExecMode<'_>,
) -> Option<Result<u64>> {
    let entered = !ctx.inner.db_set.all_btrees_held();
    if entered {
        ctx.inner.db_set.enter_btrees();
    }
    let out = (|| {
        let key = {
            let ctx = &*ctx;
            crate::cgen::nested_prepare_key(
                &crate::cgen::DbState::of_ctx(ctx), &ctx.inner.functions, &ctx.inner.collations, ctx.inner.schema_generation,
            )
        };
        let (vm, touches_temp, uses_stmt_journal, write_dbs) =
            ctx.inner.db_set.vtab_registry_mut().take_kept_module_stmt(sql, key)?;
        match run_module_program_mode(ctx, vm, touches_temp, uses_stmt_journal, &write_dbs, sql, params, mode) {
            Some(Err(e)) if e.code == ErrorCode::Schema => None,
            r => r,
        }
    })();
    if entered {
        ctx.inner.db_set.leave_btrees();
    }
    out
}

/// Executes a module statement with a custom [`ModuleExecMode`] (preparing and caching it if
/// not already kept, and retrying on `SQLITE_SCHEMA` like [`run_module_statement`]).
pub(crate) fn run_module_statement_mode(
    ctx: &mut ExecContext<'_>,
    sql: &str,
    params: &[Value],
    mode: &mut ModuleExecMode<'_>,
) -> Option<Result<u64>> {
    let entered = !ctx.inner.db_set.all_btrees_held();
    if entered {
        ctx.inner.db_set.enter_btrees();
    }
    let out = (|| {
        for _ in 0..crate::SQLITE_MAX_SCHEMA_RETRY {
            match run_module_statement_once_mode(ctx, sql, params, mode)? {
                Err(e) if e.code == ErrorCode::Schema => {
                    if let Err(e) = reload_changed_schemas(ctx) {
                        return Some(Err(e));
                    }
                }
                r => return Some(r),
            }
        }
        Some(Err(SqliteError::new(ErrorCode::Schema, "database schema has changed")))
    })();
    if entered {
        ctx.inner.db_set.leave_btrees();
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn run_module_program_mode(
    ctx: &mut ExecContext<'_>,
    mut vm: Vdbe,
    touches_temp: bool,
    uses_stmt_journal: bool,
    write_dbs: &[DatabaseId],
    sql: &str,
    params: &[Value],
    mode: &mut ModuleExecMode<'_>,
) -> Option<Result<u64>> {
    let encoding = ctx.encoding();
    // sqlite3CodeVerifySchema(pParse, 1): a statement that verifies the TEMP schema (its
    // OP_Transaction on database 1) opens the TEMP database while it is prepared
    // (sqlite3OpenTempDatabase)
    if touches_temp && !ctx.inner.db_set.is_temp_open() {
        let writable_schema = ctx.inner.writable_schema;
        if let Err(e) = ctx.inner.db_set.ensure_temp_open(encoding, writable_schema) {
            return Some(Err(e));
        }
    }
    // OP_Transaction (vdbe.c:4356-4375): "if( p->usesStmtJournal && pOp->p2 &&
    // (db->autoCommit==0 || db->nVdbeRead>1) ){ ... sqlite3VtabSavepoint(db, SAVEPOINT_BEGIN,
    // p->iStatement-1); ... sqlite3BtreeBeginStmt(pBt, p->iStatement) }": a module statement that
    // may abort opens its own nested statement transaction (even if the calling statement holds
    // one), calling `vtab_savepoint_all` before `ensure_subsavepoints`.
    let mut stmt_journals: Vec<(DatabaseId, usize)> = Vec::new();
    let mut vtab_sp_slot: Option<usize> = None;
    if uses_stmt_journal && !write_dbs.is_empty() {
        for &db_id in write_dbs {
            if let Err(e) = ctx.ensure_write_db(db_id, false) {
                close_module_stmt_journals(ctx, &stmt_journals, false);
                return Some(Err(e));
            }
        }
        if ctx.inner.db_set.vtab_registry().has_any_in_tx() {
            let sp_idx = ctx.inner.savepoints.len()
                + usize::from(ctx.stmt_tx.stmt_sp_slot.is_some());
            if let Err(e) = crate::vtab::vtab_savepoint_all(ctx, sp_idx) {
                // vdbe.c:4362-4370 + vdbeaux.c:3588-3598: p->iStatement was incremented before
                // sqlite3VtabSavepoint(SAVEPOINT_BEGIN), so sqlite3VdbeHalt closes it with
                // SAVEPOINT_ROLLBACK; if xRollbackTo also fails (e.g. reentrant vec1), the entire
                // transaction is rolled back and autoCommit becomes 1.
                if crate::vtab::vtab_rollback_to_all(ctx, sp_idx).is_err() {
                    let had_write_tx = ctx.inner.db_set.any_in_write_transaction();
                    let _ = crate::txn::rollback_all_databases(ctx, true);
                    ctx.inner.explicit_tx = false;
                    ctx.inner.implicit_savepoint_tx = false;
                    ctx.inner.in_user_btree_tx = false;
                    ctx.inner.savepoints.clear();
                    ctx.inner.deferred_fk_suspects.clear();
                    ctx.inner.rollback_count += 1;
                    ctx.publish();
                    if had_write_tx {
                        let _ = ctx.inner.call_rollback_hook(Some(ctx.shared));
                    }
                }
                return Some(Err(e));
            }
            vtab_sp_slot = Some(sp_idx);
        }
        for &db_id in write_dbs {
            let Some(bt) = ctx.inner.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut()) else { continue };
            let depth = bt.pager().subsavepoint_depth();
            if let Err(e) = bt.pager_mut().ensure_subsavepoints(depth + 1) {
                close_module_stmt_journals(ctx, &stmt_journals, false);
                return Some(Err(e));
            }
            if bt.pager().subsavepoint_depth() == depth + 1 {
                stmt_journals.push((db_id, depth));
            }
        }
    }
    vm.rewind();
    // sqlite3_bind_text/blob (vdbeapi.c bindText): a copy that cannot be allocated is
    // SQLITE_NOMEM from the bind call (`sqlite3ApiExit`), not a statement that runs on
    let _ = sqliters_types::membudget::take_malloc_failed();
    for (index, value) in params.iter().enumerate() {
        vm.bind(index + 1, value);
    }
    if sqliters_types::membudget::take_malloc_failed() {
        return Some(Err(SqliteError::new(ErrorCode::NoMem, "out of memory")));
    }
    let started_before = ctx.stmt_tx.started_read_mask;
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0 };
    let result: Result<()> = match mode {
        ModuleExecMode::Discard => (|| {
            while vm.exec(&mut host)? {}
            Ok(())
        })(),
        ModuleExecMode::Rows(rows) => (|| {
            let first_only = MODULE_FIRST_ROW_ONLY.with(std::cell::Cell::get);
            while vm.exec(&mut host)? {
                rows.push(vm.result_row().iter().map(module_row_value).collect());
                // "if( SQLITE_ROW==sqlite3_step(p) ){ ... } rc = sqlite3_reset(p)": one step
                if first_only {
                    break;
                }
            }
            Ok(())
        })(),
        ModuleExecMode::FirstInt(slot) => (|| {
            *slot = None;
            if vm.exec(&mut host)? {
                let v = match vm.result_row().first() {
                    Some(m) if (m.flags & sqliters_vdbe::vdbemem::MEM_INT) != 0 => m.i,
                    Some(m) if (m.flags & sqliters_vdbe::vdbemem::MEM_REAL) != 0 => m.r as i64,
                    Some(m) => match m.to_module_value() {
                        Value::Integer(v) => v,
                        Value::Real(f) => f as i64,
                        _ => 0,
                    },
                    None => 0,
                };
                *slot = Some(v);
            }
            Ok(())
        })(),
        ModuleExecMode::FirstBlob(buf, found) => (|| {
            buf.clear();
            *found = false;
            if vm.exec(&mut host)? {
                *found = true;
                if let Some(m) = vm.result_row().first() {
                    if (m.flags & (sqliters_vdbe::vdbemem::MEM_BLOB | sqliters_vdbe::vdbemem::MEM_STR)) != 0 {
                        buf.extend_from_slice(&m.z);
                    } else if (m.flags & sqliters_vdbe::vdbemem::MEM_ZERO) != 0 {
                        buf.resize(m.n_zero.max(0) as usize, 0);
                    }
                }
            }
            Ok(())
        })(),
        ModuleExecMode::FirstPointer(slot) => (|| {
            *slot = None;
            if vm.exec(&mut host)? {
                *slot = vm
                    .result_row()
                    .first()
                    .and_then(|m| m.typed_pointer().cloned());
            }
            Ok(())
        })(),
    };
    if vm.not_halted {
        vm.halt(&mut host);
    }
    host.ctx.inner.progress.add_ops(vm.n_vm_step);
    // sqlite3VdbeHalt (vdbeaux.c:3425-3500): the module's statement is a statement of its own;
    // when it halts in autocommit mode the read transactions its OP_Transaction began end
    // (sqlite3BtreeCommitPhaseTwo -> btreeEndTransaction, "nVdbeRead>1" keeps those another
    // running statement holds), so the next statement of the module begins its own
    // (vdbe.c:4332 sqlite3BtreeBeginTrans)
    let started_here = host.ctx.stmt_tx.started_read_mask & !started_before;
    if started_here != 0 {
        let activity = host.ctx.activity;
        host.ctx.inner.end_autocommit_started_reads(started_here, activity);
        host.ctx.stmt_tx.started_read_mask &= !started_here;
    }
    // sqlite3VdbeHalt (vdbeaux.c): "else{ /* A(nother) error other than OE_Fail/OE_Abort: OE_Rollback
    // (or a special error) */ sqlite3RollbackAll(db, SQLITE_ABORT_ROLLBACK);
    // sqlite3CloseSavepoints(db); db->autoCommit = 1; p->nChange = 0; }": the module's own
    // statement (spellfix's INSERT OR ROLLBACK) ends the whole transaction of the caller.
    let rolled_back_all = matches!(&result, Err(e) if e.conflict_effect == sqliters_types::ConflictResolutionEffect::Rollback);
    if rolled_back_all {
        let had_write_tx = host.ctx.inner.db_set.any_in_write_transaction();
        let _ = crate::txn::rollback_all_databases(host.ctx, true);
        host.ctx.inner.explicit_tx = false;
        host.ctx.inner.implicit_savepoint_tx = false;
        host.ctx.inner.in_user_btree_tx = false;
        host.ctx.inner.savepoints.clear();
        host.ctx.inner.deferred_fk_suspects.clear();
        host.ctx.inner.rollback_count += 1;
        host.ctx.publish();
        if had_write_tx {
            let _ = host.ctx.inner.call_rollback_hook(Some(host.ctx.shared));
        }
        vm.n_change = 0;
    } else {
        // (sqlite3VdbeCloseStatement: SAVEPOINT_RELEASE, or SAVEPOINT_ROLLBACK then RELEASE)
        close_module_stmt_journals(host.ctx, &stmt_journals, result.is_ok());
        if let Some(sp_idx) = vtab_sp_slot
            && host.ctx.inner.db_set.vtab_registry().has_any_in_tx()
        {
            let vtab_close_res = if result.is_ok() {
                crate::vtab::vtab_release_all(host.ctx, sp_idx)
            } else {
                crate::vtab::vtab_rollback_to_all(host.ctx, sp_idx)
                    .and_then(|()| crate::vtab::vtab_release_all(host.ctx, sp_idx))
            };
            if vtab_close_res.is_err() {
                // vdbeaux.c:3588-3598: rollback entire transaction if closing the statement
                // savepoint on virtual tables fails.
                let had_write_tx = host.ctx.inner.db_set.any_in_write_transaction();
                let _ = crate::txn::rollback_all_databases(host.ctx, true);
                host.ctx.inner.explicit_tx = false;
                host.ctx.inner.implicit_savepoint_tx = false;
                host.ctx.inner.in_user_btree_tx = false;
                host.ctx.inner.savepoints.clear();
                host.ctx.inner.deferred_fk_suspects.clear();
                host.ctx.inner.rollback_count += 1;
                host.ctx.publish();
                if had_write_tx {
                    let _ = host.ctx.inner.call_rollback_hook(Some(host.ctx.shared));
                }
                vm.n_change = 0;
            }
        }
    }
    if let Err(e) = &result
        && e.code == ErrorCode::Schema
    {
        host.ctx.inner.db_set.vtab_registry_mut().forget_module_program(sql);
    }
    let n_change = vm.n_change as u64;
    if result.is_ok() {
        host.ctx.inner.db_set.vtab_registry_mut().put_module_vm(sql, vm);
    }
    Some(result.map(|()| n_change))
}

/// Ends the statement transactions [`run_module_statement`] opened.
fn close_module_stmt_journals(ctx: &mut ExecContext<'_>, journals: &[(DatabaseId, usize)], ok: bool) {
    for &(db_id, depth) in journals.iter().rev() {
        if let Some(bt) = ctx.inner.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut()) {
            if !ok {
                let _ = bt.rollback_to_subsavepoint(depth);
            }
            let _ = bt.pager_mut().release_subsavepoint(depth);
        }
    }
}

pub(crate) fn run_shadow_query(
    ctx: &mut ExecContext<'_>,
    prog: Arc<Program>,
    params: &[Value],
    first_row_only: bool,
) -> Result<Vec<Vec<Value>>> {
    let encoding = ctx.encoding();
    let mut vm = Vdbe::new(prog);
    vm.rewind();
    let _ = sqliters_types::membudget::take_malloc_failed();
    for (index, value) in params.iter().enumerate() {
        vm.bind(index + 1, value);
    }
    if sqliters_types::membudget::take_malloc_failed() {
        return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
    }
    let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0 };
    let result = (|| {
        let mut rows = Vec::new();
        while vm.exec(&mut host)? {
            rows.push(vm.result_row().iter().map(module_row_value).collect());
            if first_row_only {
                break;
            }
        }
        Ok(rows)
    })();
    if vm.not_halted {
        vm.halt(&mut host);
    }
    host.ctx.inner.progress.add_ops(vm.n_vm_step);
    result
}

fn finish_write_vm(
    host: &mut WriteHost<'_, '_>,
    vm: &mut Vdbe,
    r: Result<()>,
    has_returned: bool,
    sql: &str,
) -> Result<()> {
    if r.is_err() && vm.not_halted {
        // (the core's write statement does not repeat a busy OP_Transaction: it ends here)
        vm.halt(host);
    }
    if vm.expired_on_reset || vm.expired {
        // OP_Expire: "p->expired = pOp->p2+1" (or every statement, this one included); the
        // next sqlite3_step() of the statement prepares it again
        *host.ctx.expire_self_only = true;
    }
    // vdbeaux.c:3451-3459 (trunk a82bb00): isSpecialError for sqlite3VdbeHalt.
    let is_special_error = |e: &SqliteError| {
        matches!(
            e.code,
            ErrorCode::NoMem
                | ErrorCode::IoErr
                | ErrorCode::Interrupt
                | ErrorCode::Full
                | ErrorCode::TooBig
        ) || (e.code == ErrorCode::Corrupt
            && !vm.prog.read_only
            && e.extended_code != sqliters_types::extended::SQLITE_CORRUPT_VTAB)
    };
    // sqlite3VdbeHalt: "if( p->rc==SQLITE_OK || (p->errorAction==OE_Fail && !isSpecialError) )
    //   (void)sqlite3VdbeCheckFkImmediate(p);" (rc = SQLITE_CONSTRAINT_FOREIGNKEY, OE_Abort)
    let r = match r {
        Ok(()) if vm.n_fk_constraint != 0 => Err(sqliters_vdbe::vdbe::fk_error()),
        Err(e)
            if vm.n_fk_constraint != 0
                && e.conflict_effect == sqliters_types::ConflictResolutionEffect::Fail
                && !is_special_error(&e) =>
        {
            Err(sqliters_vdbe::vdbe::fk_error())
        }
        r => r,
    };
    if r.is_ok() {
        // sqlite3VdbeHalt: "if( p->changeCntOn ) sqlite3VdbeSetChanges(db, p->nChange)" —
        // when the statement halts: after its last row, which the caller returns later
        if vm.prog.change_cnt_on {
            let n = vm.n_change;
            if !has_returned {
                host.set_changes(n);
            } else {
                host.ctx.stmt_tx.pending_changes = Some(n);
            }
        }
    } else {
        if r.as_ref().is_err_and(|error| error.extended_code == sqliters_types::extended::SQLITE_CONSTRAINT_FOREIGNKEY)
            && vm.failed_opcode() == Some(sqliters_vdbe::opcodes::OP_FkCheck)
        {
            host.ctx.stmt_tx.fk_check_before_result = true;
        }
        if let Some(path) = std::env::var_os("SQLITERS_VDBE_ERRLOG") {
            use std::io::Write;
            if let (Err(e), Ok(mut f)) = (&r, std::fs::OpenOptions::new().create(true).append(true).open(path)) {
                let _ = writeln!(f, "pc={} op={} err={} :: {}", vm.pc, vm.failed_op(), e.message, sql);
            }
        }
        // sqlite3VdbeHalt: a statement stopped by OE_Fail keeps what it did
        // ("eStatementOp = SAVEPOINT_RELEASE", `sqlite3VdbeSetChanges(db, p->nChange)`);
        // one that is rolled back — the statement or the transaction — counts nothing
        // (the abort of the core's write statement sets `changes()` to 0).
        if vm.prog.change_cnt_on
            && let Err(e) = &r
            && e.conflict_effect == sqliters_types::ConflictResolutionEffect::Fail
            && !is_special_error(e)
        {
            let n = vm.n_change;
            host.set_changes(n);
        }
    }
    r
}

/// The write VM can suspend in C's private temporary RETURNING loop.
pub(crate) fn has_parkable_returning_tail(program: &Program) -> bool {
    use sqliters_vdbe::opcodes::{
        OP_Column, OP_FkCheck, OP_Halt, OP_Next, OP_OpenEphemeral, OP_ResultRow, OP_Rewind,
    };

    if program.read_only {
        return false;
    }
    let n_col = program.n_res_column as usize;
    let mut results = program.a_op.iter().enumerate().filter(|(_, op)| op.opcode == OP_ResultRow);
    let Some((row, result)) = results.next() else { return false; };
    let Some(rewind_at) = row.checked_sub(n_col + 1) else { return false; };
    let Some(fk_at) = rewind_at.checked_sub(1) else { return false; };
    let Some(after) = program.a_op.get(row + 1..=row + 2) else { return false; };
    let rewind = &program.a_op[rewind_at];
    let next = &after[0];
    let halt = &after[1];
    n_col > 0
        && results.next().is_none()
        && program.a_op.iter().any(|op| op.opcode == OP_OpenEphemeral
            && op.p1 == rewind.p1 && op.p2 as usize == n_col)
        && program.a_op[fk_at].opcode == OP_FkCheck
        && rewind.opcode == OP_Rewind && rewind.p2 as usize == row + 2
        && result.p2 as usize == n_col
        && program.a_op[rewind_at + 1..row].iter().enumerate().all(|(i, op)| {
            op.opcode == OP_Column && op.p1 == rewind.p1
                && op.p2 as usize == i && op.p3 == result.p1 + i as i32
        })
        && next.opcode == OP_Next && next.p1 == rewind.p1 && next.p2 as usize == rewind_at + 1
        && halt.opcode == OP_Halt && halt.p1 == 0
}

pub(crate) fn step_parked_write(
    ctx: &mut ExecContext<'_>,
    vm: &mut Vdbe,
    had_row: bool,
    sql: &str,
) -> Result<Option<Vec<Value>>> {
    let res = with_write_host(ctx, |host| {
        let previous = vm.n_vm_step;
        let r = vm.exec_defer_done_progress(host);
        host.ctx.inner.progress.add_ops(vm.n_vm_step.wrapping_sub(previous));
        match r {
            Ok(true) => Ok(Some(vm.result_row().iter().map(module_row_value).collect())),
            terminal => finish_write_vm(host, vm, terminal.map(|_| ()), had_row, sql).map(|()| None),
        }
    });
    if !matches!(&res, Ok(Some(_))) {
        crate::txn::c_statement_halt(ctx);
        crate::txn::note_corrupt_in_transaction(ctx, &res);
    }
    res
}

pub(crate) fn halt_parked_write(ctx: &mut ExecContext<'_>, vm: &mut Vdbe) {
    let encoding = ctx.encoding();
    vm.halt(&mut WriteHost { ctx, encoding, control: false, sp_pos: 0 });
    crate::txn::c_statement_halt(ctx);
}

pub(crate) fn complete_parked_write_progress(inner: &mut ConnectionInner, vm: &mut Vdbe) -> Result<()> {
    vm.complete_done_progress(&mut MachineHost::new(inner))
}

/// A transaction-control statement (`BEGIN`, `COMMIT`, `END`, `ROLLBACK`, `SAVEPOINT`,
/// `RELEASE`, `ROLLBACK TO`) run by the machine: C's program (`OP_Transaction`,
/// `OP_AutoCommit`, `OP_Savepoint`) decides, the core's transaction state is what it acts
/// on. `start`: the first step (`sqlite3VdbeRewind`); otherwise `vm` repeats the instruction
/// that returned `SQLITE_BUSY`. After an error, `vm.not_halted` tells that the statement is
/// still running (C's `goto vdbe_return`).
pub(crate) fn run_control(ctx: &mut ExecContext<'_>, vm: &mut Vdbe, start: bool, sql: &str) -> Result<()> {
    if start {
        vm.rewind();
        vm.trace_sql(sql);
    }
    let encoding = ctx.encoding();
    let mut host = WriteHost { ctx, encoding, control: true, sp_pos: 0 };
    let steps_before = vm.n_vm_step;
    let r = vm.exec(&mut host);
    host.ctx.inner.progress.add_ops(vm.n_vm_step - steps_before);
    if let Err(e) = &r
        && let Some(path) = std::env::var_os("SQLITERS_VDBE_ERRLOG")
    {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(f, "pc={} op={} err={} :: {}", vm.pc, vm.failed_op(), e.message, sql);
        }
    }
    r.map(|_| ())
}

/// `sqlite3_reset` / `sqlite3_finalize` of a transaction-control statement that stopped at
/// `SQLITE_BUSY` or at a deferred foreign key violation without halting: `sqlite3VdbeHalt`
/// with `p->rc` set. A statement that is not read-only (`BEGIN IMMEDIATE` / `EXCLUSIVE`
/// whose `OP_Transaction` was busy) is then the writer of an autocommit connection: "else{
/// sqlite3RollbackAll(db, SQLITE_OK); }".
pub(crate) fn halt_control(ctx: &mut ExecContext<'_>, vm: &mut Vdbe) {
    let encoding = ctx.encoding();
    let read_only = vm.prog.read_only;
    {
        let mut host = WriteHost { ctx, encoding, control: true, sp_pos: 0 };
        vm.halt(&mut host);
    }
    rollback_failed_control(ctx, read_only);
}

/// `sqlite3VdbeHalt` (vdbeaux.c:3409-3436) of a failed transaction-control statement that is the
/// writer of an autocommit connection (`BEGIN IMMEDIATE`/`EXCLUSIVE`, `p->readOnly==0`): "else{
/// sqlite3RollbackAll(db, SQLITE_OK); }". It also ends the transactions an earlier
/// `OP_Transaction` of the same program began (tkt2854-1.20: the EXCLUSIVE flag of the
/// shared-cache main database must not stay set when the attached database is locked).
pub(crate) fn rollback_failed_control(ctx: &mut ExecContext<'_>, read_only: bool) {
    let auto_commit = !ctx.inner.explicit_tx && !ctx.inner.implicit_savepoint_tx;
    if !read_only && auto_commit && ctx.activity.other_writers == 0 && ctx.inner.db_set.any_in_write_transaction() {
        let had_write_tx = ctx.inner.db_set.any_in_write_transaction();
        let _ = crate::txn::rollback_all_databases_trip(ctx, true, 0);
        ctx.inner.rollback_count += 1;
        ctx.inner.in_user_btree_tx = false;
        ctx.inner.deferred_fk_suspects.clear();
        ctx.publish();
        if had_write_tx {
            let _ = ctx.inner.call_rollback_hook(Some(ctx.shared));
        }
    }
}

/// `sqlite3_step` of a statement the machine runs: the next row, or `None` at the end
/// (`SQLITE_DONE`; the statement has halted). `start`: the first step of an execution
/// (`sqlite3VdbeRewind`, the parameters are bound).
pub(crate) fn step(
    inner: &mut ConnectionInner,
    shared: &Arc<crate::ConnectionShared>,
    hid: crate::HandleId,
    vm: &mut Vdbe,
    params: BoundParams<'_>,
    start: bool,
    sql: &str,
    function_generation: u64,
) -> (Result<Option<Vec<Value>>>, Option<usize>) {
    if start {
        vm.rewind();
        if let Err(err) = bind_machine_parameters(vm, params, inner.effective_encoding()) {
            return (Err(err), None);
        }
        vm.trace_sql(sql);
        vm.expire_seq = inner.db_set.c_expire_seq();
    } else if vm.expire_seq != inner.db_set.c_expire_seq() {
        // sqlite3ExpirePreparedStatements(db, 0) ran since the execution started
        vm.expired = true;
    }
    // sqlite3_value_text() of a BLOB argument (date.c isDate/strftimeFunc) reads it in the
    // database encoding, as `with_exec_ctx` sets for the statements that run on WriteHost
    inner.runtime.text_encoding = inner.effective_encoding();
    // 'now' is the same within one step (`p->iCurrentTime = 0` at every sqlite3VdbeExec);
    // populated lazily on the first datetime function call to avoid a clock syscall per step.
    let prev_ts = inner.runtime.stmt_timestamp_ms;
    let prev_running_hid = inner.running_stmt_hid.replace(hid);
    let mut pragma_schema_error_offset = None;
    let res = if vm.prog.needs_connection() {
        // Virtual tables: their methods run SQL of their own and reach the connection through
        // the core's statement context (`ExecContext`), as in a statement that writes.
        let summary = inner.activity.summary_excluding(hid, &inner.db_set);
        let encoding = inner.effective_encoding();
        let mut stmt_tx = crate::exec_ctx::StmtTxTracker {
            prepared_function_generation: Some(function_generation), ..Default::default()
        };
        let mut expire_self_only = false;
        let result = inner.with_exec_ctx(shared, summary, &mut stmt_tx, &mut expire_self_only, |ctx| {
            let steps_before = vm.n_vm_step;
            let mut host = WriteHost { ctx, encoding, control: false, sp_pos: 0 };
            let r = vm.exec(&mut host);
            host.ctx.inner.progress.add_ops(vm.n_vm_step - steps_before);
            r
        });
        // attachFunc -> sqlite3Init: the column CollSeq entries of every catalog survive a later
        // DETACH
        for name in std::mem::take(&mut stmt_tx.c_collation_entries) {
            inner.collations.note_entry(&name);
        }
        pragma_schema_error_offset = stmt_tx.pragma_schema_error_offset;
        result
    } else {
        let steps_before = vm.n_vm_step;
        let prepared_functions = inner.functions.function_registry_at(function_generation);
        let mut host = MachineHost::new(inner);
        host.sort_worker_conn_id = Some(shared.conn_id);
        host.prepared_functions = prepared_functions.as_ref();
        {
            // A function of this statement may run SQL on the connection (sqlite3_exec from
            // an xFunc): the machine's cursors and transaction stay its own, and the host
            // lends the whole connection while the function runs.
            host.scoped_connection = Some(shared);
        }
        let r = vm.exec(&mut host);
        // Advance the internal progress tracker tick count.
        host.prog().add_ops(vm.n_vm_step - steps_before);
        // the read transactions OP_Transaction began belong to this statement
        if !inner.machine_lazy_reads.is_empty() {
            let lazy = std::mem::take(&mut inner.machine_lazy_reads);
            inner.activity.update_instances(hid, &lazy, &[]);
        }
        r
    };
    inner.running_stmt_hid = prev_running_hid;
    inner.runtime.stmt_timestamp_ms = prev_ts;
    // abort_due_to_error: "if( rc==SQLITE_CORRUPT && db->autoCommit==0 ){ db->flags |=
    // SQLITE_CorruptRdOnly; }"
    if let Err(e) = &res
        && e.code == ErrorCode::Corrupt
        && e.extended_code == ErrorCode::Corrupt as i32
        && !vm.has_sort_callback_error()
        && !inner.is_autocommit()
    {
        inner.db_set.set_corrupt_rdonly(true);
    }
    let row = match res {
        Ok(true) => match vm.result_row().iter().map(Mem::try_to_module_value).collect::<Result<Vec<_>>>() {
            Ok(vals) => Ok(Some(vals)),
            Err(e) => {
                if vm.not_halted {
                    let mut host = MachineHost::new(inner);
                    vm.halt(&mut host);
                }
                Err(e)
            }
        },
        Ok(false) => Ok(None),
        Err(e) => {
            if let Some(path) = std::env::var_os("SQLITERS_VDBE_ERRLOG") {
                // Port aid: where a statement run by the machine failed.
                use std::io::Write;
                if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                    let _ = writeln!(f, "pc={} op={} err={} :: {}", vm.pc, vm.failed_op(), e.message, sql);
                }
            }
            Err(e)
        }
    };
    (row, pragma_schema_error_offset)
}

/// The keys (`crate::vtab_calls::vtab_cursor_key`) of positioned cursors that need the host's write guard.
pub(crate) fn positioned_vtab_keys(inner: &ConnectionInner, vm: &Vdbe) -> Vec<u64> {
    let reg = inner.db_set.vtab_registry();
    vm.positioned_vtabs_needing_write_guard()
        .filter_map(|vt| reg.get_connected_by_id(&vt.name, vt.id).map(|e| crate::vtab_calls::vtab_cursor_key(&e.db_name, &vt.name)))
        .collect()
}

/// `sqlite3VdbeHalt` of a statement that is reset or finalized before its end: its cursors
/// are closed.
pub(crate) fn halt(inner: &mut ConnectionInner, vm: &mut Vdbe) {
    // (closing a virtual-table cursor needs no statement context: the cursor is dropped)
    let mut host = MachineHost::new(inner);
    vm.halt(&mut host);
}



/// A statement that a running statement prepares and steps on the connection
/// (`sqlite3_prepare` + `sqlite3_step`: the statements of OP_SqlExec, of alter.c's
/// checkTypeFunc, of a pragma table): its `sqlite3_stmt` number in trace_v2 events and the
/// start time of its SQLITE_TRACE_PROFILE / xProfile event.
pub(crate) struct NestedTrace {
    id: u64,
    start: Option<std::time::Instant>,
}

/// vdbe.c `OP_Init` of a nested statement ("db->nVdbeExec>1") and sqlite3Step's startTime:
/// the legacy callback gets `sqlite3VdbeExpandSql()` with each line commented out ("-- "),
/// the trace_v2 callback SQLITE_TRACE_STMT with "-- %s".
pub(crate) fn nested_trace_start(ctx: &mut ExecContext<'_>, sql: &str) -> Result<NestedTrace> {
    use crate::execution_context::TraceStmtText;
    let id = ctx.inner.next_handle_id;
    ctx.inner.next_handle_id += 1;
    if ctx.trace_legacy {
        if ctx.inner.trace_hook.is_some() {
            let lim = usize::try_from(ctx.inner.runtime.effective_length_limit()).unwrap_or(0);
            let z = crate::expand_sql_z(sql, &[], &[], &std::collections::HashMap::new(), true, lim).unwrap_or_default();
            ctx.inner.call_trace_hook(&z)?;
        }
    } else if ctx.inner.trace_hook.is_some() || (ctx.inner.trace_v2_mask() & crate::TRACE_STMT) != 0 {
        // vdbe.c:9405-9408: only format `"-- %s"` when a trace callback is registered.
        let z = sqliters_vdbe::printf::sqlite3_vmprintf(
            b"-- %s",
            &[Value::RawText(sql.as_bytes().to_vec())],
            usize::try_from(ctx.inner.runtime.effective_length_limit()).unwrap_or(0),
        )
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
        ctx.inner.call_trace_hook(&z)?;
        if ctx.inner.trace_v2_mask() & crate::TRACE_STMT != 0 {
            #[cfg(feature = "normalize")]
            let norm = sqliters_codegen::tokenize::sqlite3_normalize(sql, &[]);
            let event = crate::TraceV2Event::Stmt {
                stmt: id,
                sql: &z,
                text: TraceStmtText {
                    sql,
                    expanded: sql,
                    #[cfg(feature = "normalize")]
                    normalized: &norm,
                },
            };
            ctx.inner.call_trace_v2(event)?;
        }
    }
    let profiled = ctx.trace_xprofile
        || ctx.inner.trace_v2.as_ref().is_some_and(|(mask, _)| mask & crate::TRACE_PROFILE != 0);
    Ok(NestedTrace { id, start: profiled.then(std::time::Instant::now) })
}

/// OP_ResultRow of a nested statement: "if( db->mTrace & SQLITE_TRACE_ROW )
/// db->trace.xV2(SQLITE_TRACE_ROW, db->pTraceArg, p, 0);"
pub(crate) fn nested_trace_row(ctx: &mut ExecContext<'_>, t: &NestedTrace, sql: &str) -> Result<()> {
    use crate::execution_context::TraceStmtText;
    if ctx.inner.trace_v2_mask() & crate::TRACE_ROW != 0 {
        #[cfg(feature = "normalize")]
        let norm = sqliters_codegen::tokenize::sqlite3_normalize(sql, &[]);
        let event = crate::TraceV2Event::Row {
            stmt: t.id,
            text: TraceStmtText {
                sql,
                expanded: sql,
                #[cfg(feature = "normalize")]
                normalized: &norm,
            },
        };
        ctx.inner.call_trace_v2(event)?;
    }
    Ok(())
}

/// The finalize of a nested statement (sqlite3VdbeReset -> invokeProfileCallback):
/// db->xProfile, then SQLITE_TRACE_PROFILE.
pub(crate) fn nested_trace_end(ctx: &mut ExecContext<'_>, t: NestedTrace, sql: &str) -> Result<()> {
    use crate::execution_context::TraceStmtText;
    let Some(start) = t.start else { return Ok(()) };
    let nanos = i64::try_from(start.elapsed().as_nanos()).unwrap_or(i64::MAX);
    ctx.inner.call_profile_hook(sql, nanos)?;
    if ctx.inner.trace_v2_mask() & crate::TRACE_PROFILE != 0 {
        #[cfg(feature = "normalize")]
        let norm = sqliters_codegen::tokenize::sqlite3_normalize(sql, &[]);
        let event = crate::TraceV2Event::Profile {
            stmt: t.id,
            nanos,
            text: TraceStmtText {
                sql,
                expanded: sql,
                #[cfg(feature = "normalize")]
                normalized: &norm,
            },
        };
        ctx.inner.call_trace_v2(event)?;
    }
    Ok(())
}

/// True for built-in SQL functions that consult the statement's `'now'` timestamp.
#[inline]
fn is_datetime_builtin(name: &str) -> bool {
    name.eq_ignore_ascii_case("date")
        || name.eq_ignore_ascii_case("time")
        || name.eq_ignore_ascii_case("datetime")
        || name.eq_ignore_ascii_case("julianday")
        || name.eq_ignore_ascii_case("unixepoch")
        || name.eq_ignore_ascii_case("strftime")
        || name.eq_ignore_ascii_case("timediff")
}

/// A column of a module's own statement as the module reads it (`sqlite3_column_value`).
fn module_row_value(m: &Mem) -> Value {
    m.to_module_value()
}

impl WriteHost<'_, '_> {
    /// `sqlite3InitOne()` of the database ATTACH bound (prepare.c:300-420): a read transaction
    /// (prepare.c:360-368), the check of the text encoding (prepare.c:327-345), the schema table
    /// read by a program of its own (prepare.c:392, its steps count for `sqlite_interrupt_count`,
    /// vdbe.c:1025) and the commit of the read transaction (prepare.c:410-417).
    fn init_attached_schema(&mut self, z_name: &str) -> Result<()> {
        let Some(id) = self.ctx.inner.db_set.find_db_id(z_name) else { return Ok(()) };
        // prepare.c:390-405 (`sqlite3Init`): in shared-cache mode, if another connection sharing
        // this `BtShared` already loaded the shared schema (`DB_SchemaLoaded`), sync from it
        // without opening a read transaction on the locked table (notify3.test:1.4, 2.2..2.7).
        if let Some(slot) = self.ctx.inner.db_set.slot_mut(id) {
            slot.sync_from_shared_schema();
            if slot.c_loaded {
                slot.schema.rebind_collations(&self.ctx.inner.collations);
                return Ok(());
            }
        }
        let opened = self.ctx.inner.db_set.slot(id).and_then(|s| s.btree.as_ref())
            .is_some_and(|b| b.transaction_state() == TransactionState::Open);
        let res = self.init_attached_schema_in_tx(id, z_name);
        if opened
            && let Some(bt) = self.ctx.inner.db_set.slot_mut(id).and_then(|s| s.btree.as_mut())
        {
            let _ = bt.end_read_if_unused();
        }
        res
    }

    fn init_attached_schema_in_tx(&mut self, id: DatabaseId, z_name: &str) -> Result<()> {
        let expected_enc = self.ctx.inner.connection_encoding;
        {
            let inner = &mut *self.ctx.inner;
            let self_policy = &mut inner.busy_policy;
            let bt = inner.db_set.slot_mut(id).and_then(|s| s.btree.as_mut())
                .ok_or_else(|| SqliteError::new(ErrorCode::Internal, "attached database has no b-tree"))?;
            if bt.transaction_state() == TransactionState::Open {
                self_policy.retry_btree(bt, |b| b.begin_read())?;
            }
            if bt.pager().page_count() > 0 {
                if bt.encoding() != expected_enc {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "attached databases must use the same text encoding as main database",
                    ));
                }
            } else {
                bt.pager_mut().set_encoding(expected_enc)?;
            }
        }
        // (prepare.c:392: the program of the schema table; its rows are the callback's, here
        // the catalogue the core keeps is built from the b-tree's rows of the same transaction)
        let z_sql = self.schema_select_sql(z_name, None)?;
        let z_sql_str = String::from_utf8_lossy(&z_sql);
        self.read_schema_table(&z_sql_str)?;
        let bt = self.ctx.inner.db_set.slot_mut(id).and_then(|s| s.btree.as_mut())
            .ok_or_else(|| SqliteError::new(ErrorCode::Internal, "attached database has no b-tree"))?;
        let (rows, raw) = crate::db_set::DbSlot::read_schema_rows(bt)?;
        let (stat, stat_raw) = crate::db_set::DbSlot::read_stat1_rows(bt, &rows);
        #[cfg(feature = "stat4")]
        let stat4 = crate::db_set::DbSlot::read_stat4_rows(bt, &rows);
        let load = crate::db_set::LoadRows {
            rows,
            stat,
            #[cfg(feature = "stat4")]
            stat4,
            raw,
            stat_raw,
        };
        let mut schema = crate::schema::Schema::load_with_rows(bt, Some(z_name), &load)?;
        schema.rebind_collations(&self.ctx.inner.collations);
        if let Some(slot) = self.ctx.inner.db_set.slot_mut(id) {
            slot.schema = schema;
            slot.c_store_schema_rows(load);
            slot.c_loaded = true;
            slot.publish_to_shared_schema(None);
        }
        Ok(())
    }

}
