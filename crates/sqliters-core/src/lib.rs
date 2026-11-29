//! `sqliters-core`: High-level SQLite 3.54.1 database engine, schema catalog, compiler,
//! and public `Connection` / `Statement` / `Row` API (`main.c`, `legacy.c`, `vdbeapi.c`).
#![forbid(unsafe_code)]

pub(crate) mod alter_cons;
pub mod backup;
pub mod blob;
pub(crate) mod cgen;
pub mod compiler;
pub mod db_set;
mod dbpage;
pub(crate) mod cscan;
pub(crate) mod dml_c;
pub mod driver;
pub mod engine;
pub mod execution_context;
pub mod misc_ext;
pub mod fast_read;
pub mod schema;
pub mod trigger;
mod truth_is;
pub(crate) mod vdbe_host;
pub mod vtab;
pub mod window;

pub use backup::{Backup, BackupStepResult};
pub use blob::Blob;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering,
};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use sqliters_btree::{Btree, BtreeCursorState, CursorId};
pub use sqliters_btree::AutoVacuumPagesCallback;
use sqliters_codegen::sqliteint::PartialIndexBinding;
pub use sqliters_ext::{
    Fts5AuxRegistry, Fts5Module, Fts5VocabModule, GenerateSeriesModule, JsonEachModule,
    JsonTreeModule, JsonbEachModule, JsonbTreeModule, RTreeCoordMode, RTreeModule,
};
pub use sqliters_ext::rtree::{
    RTreeGeometryCallback, RTreeGeometryState, RTreeQueryCallback, RTreeQueryInfo, RTreeWithin,
    rtree_geometry_argument, rtree_query_argument,
};
#[doc(hidden)]
#[cfg(feature = "test-diagnostics")]
pub use sqliters_ext::{Fts5TestAuxContext, Fts5TestTokenizer, Fts5TestTokenizerFactory,
    Fts5TokenSink, Fts5TokenizeMode};
pub use sqliters_pager::{
    AutoVacuumMode, DatabaseHeader, JournalMode, LockingMode, WalCheckpointMode,
    WalCheckpointResult,
};
use sqliters_pager::{PagerOpenOptions, TransactionState};
use sqliters_syntax::{
    BindParam, Expr, FromClause, InsertSource, PragmaValue, ResultColumn, SelectCore,
    SelectStmt, Stmt, TableOrSubquery, UpsertAction, WindowFrameBound, WindowRef, WindowSpec, parse_one,
    parse_one_for_prepare, parse_one_for_prepare_limited,
};
pub use sqliters_syntax::{ColumnRef, QualifiedName};
pub use sqliters_types::{
    AggregateStepId, CustomCollation, DatabaseId, ExecutionServices, FunctionFlags, MAX_DB_SLOTS,
    RowMutationEvent, RowMutationOp, RuntimeValue, SQLITE_MAX_ATTACHED, VTabConfigOption,
    VTabConflictMode, VTabConstraint, VTabConstraintOp, VTabConstraintUsage, VTabHostContext,
    VTabIndexInfo, VTabOrderBy, VTabRiskFlags, VTabScalarFunction, VTabUpdateOperation, VirtualCursor, VirtualTable,
    VirtualTableModule,
};
use sqliters_types::{
    ConflictResolutionEffect, DatabaseKind, ErrorCode, LockGeometry, Pgno, RawFieldSpan,
    RecordPart, Result, SQLITE_DEFAULT_PAGE_SIZE, SQLITE_MAX_FUNCTION_ARG, SQLITE_MAX_LENGTH,
    SqliteError, TextEncoding, TypeAffinity, Value, encode_record_parts_into,
    encode_value_refs_record_into, extended, locate_roundtrip_stable_fields,
};
pub use sqliters_vdbe::BtreeAccess;
use sqliters_vdbe::{
    InsertValSource, PointDmlIndex, RowidKeySource, RowidPointDeletePlan, RowidPointUpdatePlan,
    SingleRowInsertPlan, TestFunctionsScope, VdbeProgram, VdbeVm, VmRuntimeContext, VmStep,
};
use sqliters_vfs::{MemoryVfs, OpenFlags, OsVfs, Vfs};

use crate::engine::{
    ActivitySummary, BusyPolicy, CommitFailureDisposition, ExecContext, LeaseCursorSpec,
    SqlSavepoint, StmtCategory, StmtTxTracker, classify_stmt_category,
    collect_select_referenced_roots, commit_all_databases, commit_transaction,
    execute_control_stmt, execute_nolock_stmt, execute_read_body, execute_write_body,
    parse_auto_vacuum_pragma, parse_incremental_vacuum_limit, parse_sqlite_uri,
    release_savepoint_op, rollback_all_databases, stmt_loads_schema_on_prepare,
    stmt_requires_schema, validate_and_infer_columns,
};
pub use db_set::{
    DatabaseSet, DbSlot, ResolvedRelation, SQLITE_MAX_PAGE_COUNT, SchemaInstanceId, TempStoreMode,
    TempTriggerBinding,
};
pub use driver::{AuthorizerAction, AuthorizerCallback, AuthorizerResult, AuthorizerSlot};
pub use engine::{QueryOutput, SQLITE_DEFAULT_WAL_AUTOCHECKPOINT};
pub use execution_context::{
    CollationCallback, CollationRegistry, CommitCoordinatorHooks, CommitHookCallback,
    ExecutionContext, FallibleCollationCallback, FunctionRegistry, MutationContext, MutationOrigin,
    MutationPipeline, MutationRow, ProgressCallback, ProgressTracker, RollbackHookCallback,
    ScalarFunctionCallback, ScalarFunctionDef, TraceHookCallback, UpdateHookCallback,
    UpdateHookEvent, WindowAggregateInstance, WindowFunctionDef,
};
pub use schema::{
    ColumnSchema, ForeignKeySchema, IndexSchema, Schema, TableSchema, ViewSchema, VirtualTableDef,
};
pub use trigger::{
    SQLITE_MAX_TRIGGER_DEPTH, SQLITE_MAX_TRIGGER_STEPS, TriggerEventKind, TriggerSchema,
};
pub use dbpage::set_dbpage_vtab_enabled;
pub use schema::set_extra_schema_checks;
pub use vtab::{DbStatModule, DeclaredVTabSchema, PragmaVTabModule, VTabInstanceKey, VTabRegistry};

/// Maximum automatic `PrepareMode::V2` schema-change reprepare retries (`SQLITE_MAX_SCHEMA_RETRY`).
const SQLITE_MAX_SCHEMA_RETRY: usize = 50;

static NEXT_CONN_ID: AtomicU64 = AtomicU64::new(1);

/// Parking place of the threads waiting for a connection's execution gate
/// ([`ConnectionShared::acquire_gate_blocking`]). Only the two-connection backup entry ever waits,
/// and only while another thread is inside one of its two connections, so one process-wide
/// lock/condvar pair is enough: a release that sees `gate_waiters != 0` on its own connection
/// wakes all parked threads and each re-checks its own gate. Keeping the pair out of
/// `ConnectionShared` leaves that struct's layout (and so the placement of the hot
/// `ConnectionInner` fields) exactly as it was.
static GATE_WAIT_LOCK: Mutex<()> = Mutex::new(());
static GATE_WAIT_CV: Condvar = Condvar::new();

thread_local! {
    static ACTIVE_CONN_TOP: Cell<(u64, u32)> = const { Cell::new((0, 0)) };
    static EXTRA_ACTIVE_CONNS: RefCell<Vec<u64>> = const { RefCell::new(Vec::new()) };
}

struct ActiveConnStackGuard {
    conn_id: u64,
    in_top: bool,
}

impl ActiveConnStackGuard {
    #[inline(always)]
    fn push(conn_id: u64) -> Self {
        let mut in_top = false;
        ACTIVE_CONN_TOP.with(|cell| {
            let (top, extra) = cell.get();
            if top == 0 {
                cell.set((conn_id, extra));
                in_top = true;
            } else {
                cell.set((top, extra + 1));
                EXTRA_ACTIVE_CONNS.with(|stack| {
                    if let Ok(mut s) = stack.try_borrow_mut() {
                        s.push(conn_id);
                    }
                });
            }
        });
        Self { conn_id, in_top }
    }
}

impl Drop for ActiveConnStackGuard {
    #[inline(always)]
    fn drop(&mut self) {
        if self.in_top {
            let _ = ACTIVE_CONN_TOP.try_with(|cell| {
                let (_, extra) = cell.get();
                cell.set((0, extra));
            });
        } else {
            let cid = self.conn_id;
            let _ = ACTIVE_CONN_TOP.try_with(|cell| {
                let (top, extra) = cell.get();
                cell.set((top, extra.saturating_sub(1)));
            });
            let _ = EXTRA_ACTIVE_CONNS.try_with(|stack| {
                if let Ok(mut s) = stack.try_borrow_mut()
                    && let Some(pos) = s.iter().rposition(|&id| id == cid)
                {
                    s.remove(pos);
                }
            });
        }
    }
}

fn register_builtin_extension_functions(
    functions: &mut FunctionRegistry,
    fts5_aux: Arc<Fts5AuxRegistry>,
) {
    // Register MATCH, FTS5 and R-Tree functions in openDatabase's order so
    // later application functions enter the same aFunc hash as in C.
    // `sqlite3_overload_function(db, "MATCH", 2)`: the MATCH operator on anything but a
    // virtual table that implements it.
    functions.register_scalar_shared(
        "match",
        Some(2),
        FunctionFlags::NONE,
        Arc::new(|_args: &[RuntimeValue]| {
            Err(SqliteError::new(
                ErrorCode::Error,
                "unable to use function MATCH in the requested context",
            ))
        }),
    );

    // The auxiliary functions of FTS5 (`sqlite3_overload_function`): called with a column
    // of an FTS5 table as first argument they run on that table's cursor (the engine
    // dispatches those calls, `fts5ApiCallback`); anywhere else they are not usable.
    for name in ["snippet", "highlight", "bm25", "fts5_get_locale"] {
        functions.register_scalar(name, None, FunctionFlags::NONE, move |_args| {
            Err(SqliteError::new(
                ErrorCode::Error,
                format!("unable to use function {name} in the requested context"),
            ))
        });
    }

    functions.register_scalar_shared(
        "fts5", Some(1), FunctionFlags::NONE, Arc::clone(fts5_api_scalar()),
    );

    functions.register_scalar(
        "fts5_source_id",
        Some(0),
        FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS,
        |_args| Ok(RuntimeValue::plain(Fts5AuxRegistry::eval_fts5_source_id())),
    );

    // fts5_locale(LOCALE, TEXT) and fts5_insttoken(X) (`fts5LocaleFunc`, `fts5InsttokenFunc`).
    {
        let aux = Arc::clone(&fts5_aux);
        let cb: crate::execution_context::ScalarFunctionCallback = Arc::new(move |args: &[RuntimeValue]| {
            Ok(RuntimeValue::plain(aux.eval_fts5_locale(&args[0].value, &args[1].value)))
        });
        functions.register_scalar_shared(
            "fts5_locale",
            Some(2),
            FunctionFlags::INNOCUOUS | FunctionFlags::RESULT_SUBTYPE | FunctionFlags::SUBTYPE,
            cb,
        );
    }
    functions.register_scalar_shared(
        "fts5_insttoken",
        Some(1),
        FunctionFlags::INNOCUOUS | FunctionFlags::RESULT_SUBTYPE,
        Arc::new(|args: &[RuntimeValue]| {
            Ok(RuntimeValue::with_subtype(
                args[0].value.clone(),
                u32::from(sqliters_ext::FTS5_INSTTOKEN_SUBTYPE),
            ))
        }),
    );

    functions.register_scalar(
        "rtreenode",
        Some(2),
        FunctionFlags::NONE,
        |args| {
            // sqlite3_value_blob() / sqlite3_value_bytes(): a TEXT argument's own bytes
            let raw = args[1].raw_utf8_text().map(|b| Value::Blob(b.to_vec()));
            Ok(RuntimeValue::plain(sqliters_ext::eval_rtreenode(
                &args[0].value,
                raw.as_ref().unwrap_or(&args[1].value),
                // sqlite3_str_appendf(pOut, " %g", (double)cell.aCoord[jj].f)
                &|out, v| {
                    if let Ok(bytes) =
                        sqliters_vdbe::printf::sqlite_printf(b"%g", &[Value::Real(v)])
                    {
                        out.push_str(&String::from_utf8_lossy(&bytes));
                    }
                },
            )?))
        },
    );

    functions.register_scalar(
        "rtreedepth",
        Some(1),
        FunctionFlags::NONE,
        |args| {
            Ok(RuntimeValue::plain(sqliters_ext::eval_rtreedepth(
                &args[0].value,
            )?))
        },
    );

    // rtree.c registers rtreecheck with nArg = -1 and checks the count when it is called.
    functions.register_scalar("rtreecheck", None, FunctionFlags::NONE, |_| {
        Err(SqliteError::new(
            ErrorCode::Internal,
            "__sqliters_builtin_rtreecheck__",
        ))
    });
}

fn fts5_api_scalar() -> &'static ScalarFunctionCallback {
    static CALLBACK: std::sync::OnceLock<ScalarFunctionCallback> = std::sync::OnceLock::new();
    CALLBACK.get_or_init(|| Arc::new(|args: &[RuntimeValue]| {
        Ok(RuntimeValue::plain(Fts5AuxRegistry::eval_fts5_ptr_func(&args[0].value)))
    }))
}

/// `true` when the calling thread is currently inside the execution gate of *any* connection (it is
/// running in a user callback, a hook or a deferred-drop drain of some connection). Such a caller
/// must never block on another connection's gate: it already owns one, so waiting could close a
/// cycle (see [`ConnectionShared::enter_dual`]).
#[inline]
fn is_any_conn_active_on_current_thread() -> bool {
    ACTIVE_CONN_TOP
        .try_with(|cell| {
            let (top, extra) = cell.get();
            top != 0 || extra != 0
        })
        .unwrap_or(true)
}

#[inline(always)]
fn is_conn_active_on_current_thread(conn_id: u64) -> bool {
    ACTIVE_CONN_TOP
        .try_with(|cell| {
            let (top, extra) = cell.get();
            if top == conn_id {
                true
            } else if extra == 0 {
                false
            } else {
                EXTRA_ACTIVE_CONNS
                    .try_with(|stack| stack.try_borrow().is_ok_and(|s| s.contains(&conn_id)))
                    .unwrap_or(false)
            }
        })
        .unwrap_or(false)
}

/// Compile-time `Send` / `Sync` guarantees achieved purely with safe `std` synchronization.
const _: () = {
    const fn assert_send<T: Send>() {}
    const fn assert_sync<T: Sync>() {}
    assert_send::<Connection>();
    assert_sync::<Connection>();
    assert_send::<Statement>();
    assert_send::<Backup>();
    assert_send::<Blob>();
    assert_send::<InterruptHandle>();
    assert_sync::<InterruptHandle>();
    assert_send::<TestBlobHandle>();
};

/// Single result row returned by a query (`sqlite3_column_*`).
#[derive(Debug, Clone, PartialEq)]
pub struct Row {
    values: Vec<Value>,
}

impl Row {
    pub fn new(values: Vec<Value>) -> Self {
        Self { values }
    }

    #[inline]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    #[inline]
    pub fn values(&self) -> &[Value] {
        &self.values
    }

    pub fn into_values(self) -> Vec<Value> {
        self.values
    }

    #[inline]
    pub fn get(&self, idx: usize) -> Option<&Value> {
        self.values.get(idx)
    }

    #[inline]
    pub fn get_i64(&self, idx: usize) -> Option<i64> {
        self.values.get(idx).and_then(Value::as_i64)
    }

    #[inline]
    pub fn get_f64(&self, idx: usize) -> Option<f64> {
        self.values.get(idx).and_then(Value::as_f64)
    }

    #[inline]
    pub fn get_str(&self, idx: usize) -> Option<&str> {
        self.values.get(idx).and_then(Value::as_str)
    }

    #[inline]
    pub fn get_blob(&self, idx: usize) -> Option<&[u8]> {
        match self.values.get(idx)? {
            Value::Blob(b) => Some(b.as_slice()),
            _ => None,
        }
    }
}

impl std::ops::Index<usize> for Row {
    type Output = Value;

    fn index(&self, index: usize) -> &Self::Output {
        &self.values[index]
    }
}

/// Complete result set of a query (`column_names` + `rows`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryResult {
    pub column_names: Vec<String>,
    pub rows: Vec<Row>,
}

/// A callback's temporary access to its already-active SQL session.
#[doc(hidden)]
#[cfg(feature = "test-diagnostics")]
pub trait ScopedScalarSql {
    /// Execute one ordinary statement and report how much SQL was consumed.
    fn execute_one(
        &mut self,
        sql: &str,
        first_row_only: bool,
        binding: &mut dyn FnMut(&str) -> Option<Value>,
    ) -> Result<(usize, QueryResult)>;
}

#[cfg(feature = "test-diagnostics")]
struct ScopedScalarSession<'a> {
    shared: &'a Arc<ConnectionShared>,
    inner: &'a mut ConnectionInner,
}

#[cfg(feature = "test-diagnostics")]
impl ScopedScalarSql for ScopedScalarSession<'_> {
    fn execute_one(
        &mut self,
        sql: &str,
        first_row_only: bool,
        binding: &mut dyn FnMut(&str) -> Option<Value>,
    ) -> Result<(usize, QueryResult)> {
        let (parsed, _) = parse_one_for_prepare(sql)?;
        // DDL, mutable connection settings and raw handle control are outside
        // this loan. Ordinary SQL still uses the real prepare and authorizer.
        match parsed.as_ref() {
            None | Some(Stmt::Select(_) | Stmt::Begin { .. } | Stmt::Commit
                | Stmt::Rollback { savepoint: None }) => {}
            Some(Stmt::Insert(insert)) if insert.returning.is_empty() => {}
            Some(Stmt::Update(update)) if update.returning.is_empty() => {}
            Some(Stmt::Delete(delete)) if delete.returning.is_empty() => {}
            _ => return Err(SqliteError::new(ErrorCode::Locked, "database table is locked")),
        }
        let inner = &mut *self.inner;
        inner.ensure_usable()?;
        let mut stmt = Statement::prepare_in_session(self.shared, inner, sql, PrepareMode::V2)?;
        let consumed = sql.len() - stmt.tail().len();
        let result = (|| {
            let names = stmt.named_parameters().clone();
            for (name, position) in names {
                let value = execution_context::catch_callback_panic("SQL parameter binding", || {
                    Ok(binding(&name))
                })?;
                if let Some(value) = value
                    && let Err(error) = stmt.set_bound_value(position, value, inner.binding_settings())
                {
                    let error = Statement::positional_bind_error(inner, error);
                    if error.code != ErrorCode::TooBig {
                        return Err(error);
                    }
                }
            }
            let mut rows = Vec::new();
            while let StepResult::Row(row) = stmt.step_in_session(self.shared, inner)? {
                rows.push(row);
                if first_row_only {
                    break;
                }
            }
            Ok(QueryResult {
                column_names: stmt.column_names.clone(),
                rows,
            })
        })();
        let finalized = stmt.finalize_in_session(self.shared, inner);
        let result = result?;
        finalized?;
        Ok((consumed, result))
    }
}

#[cfg(feature = "test-diagnostics")]
fn call_scoped_scalar_in_session(
    shared: &Arc<ConnectionShared>,
    inner: &mut ConnectionInner,
    invocation: execution_context::ScopedScalarInvocation,
    args: &[RuntimeValue],
) -> Option<Result<RuntimeValue>> {
    // A Tcl callback can run SQL that calls a Tcl callback again (sqlite3_exec from inside
    // xFunc nests without a limit in C): each level gets its own loan of the session.
    inner.publish(shared);
    let result = invocation.call(args, inner.strict_subtype, &mut ScopedScalarSession {
        shared,
        inner,
    });
    Some(result)
}

/// Outcome of [`Statement::step`] (`SQLITE_ROW` vs `SQLITE_DONE`).
#[derive(Debug, Clone, PartialEq)]
pub enum StepResult {
    Row(Row),
    Done,
}

/// Statement preparation mode (`sqlite3_prepare_v2` vs legacy `sqlite3_prepare`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PrepareMode {
    /// Modern `sqlite3_prepare_v2` mode: automatically reprepares on schema changes.
    #[default]
    V2,
    /// Legacy `sqlite3_prepare` mode: does NOT auto-reprepare on schema changes (`ErrorCode::Schema`).
    V1,
}

/// Connection open options configuring initial page-size candidate, lock-byte geometry, and
/// private-temporary backing policy (`PagerOpenOptions`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConnectionOpenOptions {
    pub default_page_size: u32,
    pub lock_geometry: LockGeometry,
    pub temp_store_memory: bool,
    pub uri: bool,
}

impl Default for ConnectionOpenOptions {
    fn default() -> Self {
        Self {
            default_page_size: SQLITE_DEFAULT_PAGE_SIZE,
            lock_geometry: LockGeometry::default(),
            temp_store_memory: false,
            uri: false,
        }
    }
}

impl ConnectionOpenOptions {
    fn to_pager_options(self, db_kind: DatabaseKind) -> PagerOpenOptions {
        PagerOpenOptions {
            default_page_size: self.default_page_size,
            lock_geometry: Some(self.lock_geometry),
            db_kind: Some(db_kind),
            temp_in_memory: self.temp_store_memory,
            ..PagerOpenOptions::default()
        }
    }
}

/// Error returned by [`Connection::try_close`] when the connection cannot be closed yet
/// (for example, `SQLITE_BUSY` due to unfinalized [`Statement`] handles), returning ownership
/// of the intact [`Connection`] facade alongside the [`SqliteError`].
#[derive(Debug)]
pub struct CloseError<T> {
    pub connection: T,
    pub error: SqliteError,
}

impl<T> fmt::Display for CloseError<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        Display::fmt(&self.error, f)
    }
}

use fmt::Display;

impl<T: fmt::Debug> std::error::Error for CloseError<T> {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.error)
    }
}

/// Lock-free, cloneable handle for signaling `sqlite3_interrupt` from another thread or callback
/// without entering the connection execution gate or locking `ConnectionInner`.
#[derive(Debug, Clone)]
pub struct InterruptHandle {
    flag: Arc<AtomicBool>,
}

impl InterruptHandle {
    /// Signals an asynchronous interrupt (`SQLITE_INTERRUPT`) to any in-progress operation.
    #[inline]
    pub fn interrupt(&self) {
        self.flag.store(true, Ordering::SeqCst);
    }

    /// Clears a previously signaled interrupt flag.
    #[inline]
    pub fn reset(&self) {
        self.flag.store(false, Ordering::SeqCst);
    }

    /// Returns `true` if the interrupt flag is currently set.
    #[inline]
    pub fn is_interrupted(&self) -> bool {
        self.flag.load(Ordering::SeqCst)
    }

    /// Returns a reference to the underlying atomic flag.
    #[inline]
    pub fn flag(&self) -> &Arc<AtomicBool> {
        &self.flag
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub(crate) struct HandleId(pub(crate) u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HandleKind {
    Statement,
    Blob { writable: bool },
    BackupDestination,
    TestBlob { writable: bool },
}

/// Inline small vector for [`SchemaInstanceId`] sets (`<= 2` slots inline with zero heap
/// allocations, spilling to `Vec` only when `>= 3` attached databases participate).
#[derive(Debug, Clone)]
pub(crate) struct SmallInstVec {
    inline: [SchemaInstanceId; 2],
    len: u8,
    spilled: Vec<SchemaInstanceId>,
}

impl Default for SmallInstVec {
    #[inline]
    fn default() -> Self {
        Self::new()
    }
}

impl SmallInstVec {
    #[inline]
    pub(crate) const fn new() -> Self {
        Self {
            inline: [SchemaInstanceId(0), SchemaInstanceId(0)],
            len: 0,
            spilled: Vec::new(),
        }
    }

    #[inline]
    pub(crate) const fn single(id: SchemaInstanceId) -> Self {
        Self {
            inline: [id, SchemaInstanceId(0)],
            len: 1,
            spilled: Vec::new(),
        }
    }

    #[inline]
    pub(crate) fn as_slice(&self) -> &[SchemaInstanceId] {
        if self.spilled.is_empty() {
            &self.inline[..usize::from(self.len)]
        } else {
            &self.spilled
        }
    }

    #[inline]
    pub(crate) fn push_unique(&mut self, id: SchemaInstanceId) {
        if self.as_slice().contains(&id) {
            return;
        }
        if !self.spilled.is_empty() {
            self.spilled.push(id);
        } else if self.len < 2 {
            self.inline[usize::from(self.len)] = id;
            self.len += 1;
        } else {
            self.spilled.reserve(4);
            self.spilled.push(self.inline[0]);
            self.spilled.push(self.inline[1]);
            self.spilled.push(id);
        }
    }

    #[inline]
    pub(crate) fn merge_slice(&mut self, src: &[SchemaInstanceId]) {
        for &id in src {
            self.push_unique(id);
        }
    }
}

impl std::ops::Deref for SmallInstVec {
    type Target = [SchemaInstanceId];

    #[inline]
    fn deref(&self) -> &[SchemaInstanceId] {
        self.as_slice()
    }
}

impl<'a> IntoIterator for &'a SmallInstVec {
    type Item = &'a SchemaInstanceId;
    type IntoIter = std::slice::Iter<'a, SchemaInstanceId>;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

impl IntoIterator for SmallInstVec {
    type Item = SchemaInstanceId;
    type IntoIter = SmallInstIntoIter;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        if self.spilled.is_empty() {
            SmallInstIntoIter::Inline {
                items: self.inline,
                pos: 0,
                len: self.len,
            }
        } else {
            SmallInstIntoIter::Spilled(self.spilled.into_iter())
        }
    }
}

pub(crate) enum SmallInstIntoIter {
    Inline {
        items: [SchemaInstanceId; 2],
        pos: u8,
        len: u8,
    },
    Spilled(std::vec::IntoIter<SchemaInstanceId>),
}

impl Iterator for SmallInstIntoIter {
    type Item = SchemaInstanceId;

    #[inline]
    fn next(&mut self) -> Option<SchemaInstanceId> {
        match self {
            Self::Inline { items, pos, len } => {
                if *pos < *len {
                    let v = items[usize::from(*pos)];
                    *pos += 1;
                    Some(v)
                } else {
                    None
                }
            }
            Self::Spilled(it) => it.next(),
        }
    }
}

impl From<Vec<SchemaInstanceId>> for SmallInstVec {
    #[inline]
    fn from(v: Vec<SchemaInstanceId>) -> Self {
        match v.len() {
            0 => Self::new(),
            1 => Self::single(v[0]),
            2 => Self {
                inline: [v[0], v[1]],
                len: 2,
                spilled: Vec::new(),
            },
            _ => Self {
                inline: [SchemaInstanceId(0), SchemaInstanceId(0)],
                len: 0,
                spilled: v,
            },
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) struct ActiveLease {
    pub(crate) is_reader: bool,
    pub(crate) is_writer: bool,
    pub(crate) read_instances: SmallInstVec,
    pub(crate) write_instances: SmallInstVec,
    /// Keys (`engine::vtab_cursor_key`) of the virtual tables this statement has a cursor
    /// positioned on a row of: it is a SELECT that streams its rows from them and has
    /// returned a row without having finished.
    pub(crate) vtab_cursors: Vec<u64>,
}

#[inline]
fn push_unique_instance(dst: &mut SmallInstVec, id: SchemaInstanceId) {
    dst.push_unique(id);
}

#[inline]
fn merge_instances(dst: &mut SmallInstVec, src: &[SchemaInstanceId]) {
    dst.merge_slice(src);
}

#[inline]
fn mask_to_instances(db_set: &DatabaseSet, mask: u16) -> SmallInstVec {
    let mut out = SmallInstVec::new();
    if mask == 0 {
        return out;
    }
    if mask == 1 {
        return SmallInstVec::single(db_set.slots()[0].schema_instance_id);
    }
    let mut rem = mask;
    while rem != 0 {
        let idx = rem.trailing_zeros() as usize;
        rem &= rem - 1;
        if let Some(slot) = db_set.slots().get(idx) {
            out.push_unique(slot.schema_instance_id);
        }
    }
    out
}

#[derive(Debug, Default)]
pub(crate) struct ActivityTracker {
    pub(crate) leases: Vec<(HandleId, ActiveLease)>,
}

impl ActivityTracker {
    #[inline]
    pub(crate) fn new() -> Self {
        Self {
            leases: Vec::with_capacity(4),
        }
    }

    #[inline]
    pub(crate) fn contains(&self, id: HandleId) -> bool {
        self.leases.iter().any(|&(hid, _)| hid == id)
    }

    #[inline]
    pub(crate) fn start(&mut self, id: HandleId, is_reader: bool, is_writer: bool) {
        let lease = ActiveLease {
            is_reader: is_reader || is_writer,
            is_writer,
            read_instances: SmallInstVec::new(),
            write_instances: SmallInstVec::new(),
            vtab_cursors: Vec::new(),
        };
        if let Some(slot) = self.leases.iter_mut().find(|(hid, _)| *hid == id) {
            slot.1 = lease;
        } else {
            self.leases.push((id, lease));
        }
    }

    #[inline]
    pub(crate) fn start_with_instances(
        &mut self,
        id: HandleId,
        is_reader: bool,
        is_writer: bool,
        read_instances: impl Into<SmallInstVec>,
        write_instances: impl Into<SmallInstVec>,
    ) {
        let read_instances = read_instances.into();
        let write_instances = write_instances.into();
        let has_w = is_writer || !write_instances.is_empty();
        let has_r = is_reader || has_w || !read_instances.is_empty();
        let lease = ActiveLease {
            is_reader: has_r,
            is_writer: has_w,
            read_instances,
            write_instances,
            vtab_cursors: Vec::new(),
        };
        if let Some(slot) = self.leases.iter_mut().find(|(hid, _)| *hid == id) {
            slot.1 = lease;
        } else {
            self.leases.push((id, lease));
        }
    }

    #[inline]
    pub(crate) fn update_instances(
        &mut self,
        id: HandleId,
        read_instances: &[SchemaInstanceId],
        write_instances: &[SchemaInstanceId],
    ) {
        if let Some((_, lease)) = self.leases.iter_mut().find(|(hid, _)| *hid == id) {
            lease.read_instances.merge_slice(read_instances);
            lease.write_instances.merge_slice(write_instances);
            if !write_instances.is_empty() {
                lease.is_writer = true;
                lease.is_reader = true;
            } else if !read_instances.is_empty() {
                lease.is_reader = true;
            }
        }
    }

    /// Records the virtual tables statement `id` now has a positioned cursor on.
    #[inline]
    pub(crate) fn set_vtab_cursors(&mut self, id: HandleId, keys: Vec<u64>) {
        if let Some((_, lease)) = self.leases.iter_mut().find(|(hid, _)| *hid == id) {
            lease.vtab_cursors = keys;
        }
    }

    #[inline]
    pub(crate) fn remove(&mut self, id: HandleId) -> Option<ActiveLease> {
        if let Some(pos) = self.leases.iter().rposition(|&(hid, _)| hid == id) {
            Some(self.leases.swap_remove(pos).1)
        } else {
            None
        }
    }

    #[inline]
    pub(crate) fn summary_excluding(
        &self,
        exclude: HandleId,
        db_set: &DatabaseSet,
    ) -> ActivitySummary {
        if self.leases.is_empty() || (self.leases.len() == 1 && self.leases[0].0 == exclude) {
            return ActivitySummary::default();
        }
        let mut other_active = 0usize;
        let mut other_readers = 0usize;
        let mut other_writers = 0usize;
        let mut other_read_db_mask = 0u16;
        let mut other_write_db_mask = 0u16;
        let mut other_vtab_cursors = [0u64; 4];
        let mut n_vtab_cursors = 0usize;
        for &(hid, ref lease) in &self.leases {
            if hid == exclude {
                continue;
            }
            for &k in &lease.vtab_cursors {
                // (More than four at once: the last slot is overwritten with the catch-all 1.)
                if n_vtab_cursors < other_vtab_cursors.len() {
                    other_vtab_cursors[n_vtab_cursors] = k;
                } else {
                    other_vtab_cursors[3] = 1;
                }
                n_vtab_cursors += 1;
            }
            other_active += 1;
            if lease.is_reader {
                other_readers += 1;
            }
            if lease.is_writer {
                other_writers += 1;
            }
            for &inst in &lease.read_instances {
                if let Some(db_id) = db_set.find_db_id_by_instance(inst) {
                    other_read_db_mask |= 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
                }
            }
            for &inst in &lease.write_instances {
                if let Some(db_id) = db_set.find_db_id_by_instance(inst) {
                    let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
                    other_write_db_mask |= bit;
                    other_read_db_mask |= bit;
                }
            }
        }
        ActivitySummary {
            other_active,
            other_readers,
            other_writers,
            other_read_db_mask,
            other_write_db_mask,
            other_vtab_cursors,
        }
    }

    #[inline]
    pub(crate) fn has_no_active_tx(&self) -> bool {
        !self.leases.iter().any(|(_, l)| l.is_reader || l.is_writer)
    }

    #[inline]
    pub(crate) fn has_active_tx_on_instance(&self, inst: SchemaInstanceId) -> bool {
        self.leases
            .iter()
            .any(|(_, l)| l.read_instances.contains(&inst) || l.write_instances.contains(&inst))
    }

    #[inline]
    pub(crate) fn has_active_writer_on_instance(&self, inst: SchemaInstanceId) -> bool {
        self.leases
            .iter()
            .any(|(_, l)| l.write_instances.contains(&inst))
    }
}

const CONN_STATE_OPEN: u8 = 0;
const CONN_STATE_CLOSED: u8 = 1;
const CONN_STATE_POISONED: u8 = 2;
const ELIDED_STMT_SP: usize = usize::MAX;

#[derive(Debug, Clone)]
pub(crate) enum ConnectionState {
    Open,
    Closing,
    Poisoned(SqliteError),
    Closed,
}

#[derive(Clone)]
pub(crate) struct WriteAbortSnapshot {
    pub(crate) stmt_sp_slot: Option<usize>,
    pub(crate) touched_write_instances: SmallInstVec,
    pub(crate) started_read_instances: SmallInstVec,
    pub(crate) fk_before: engine::FkSuspects,
    pub(crate) rt_before: VmRuntimeContext,
    pub(crate) is_dml: bool,
    pub(crate) mutation_len_before: usize,
    pub(crate) schemas_before: Vec<(SchemaInstanceId, Schema)>,
    pub(crate) schema_gen_before: u64,
    pub(crate) v1_expire_gen_before: u64,
    pub(crate) schema_changed_before: bool,
}

pub(crate) enum RunningExec {
    Vdbe {
        vm: VdbeVm,
        scan_vm: Option<vdbe_host::ReadScanVm>,
        read_instances: SmallInstVec,
        function_generation: u64,
    },
    PointSelectRowYielded {
        read_instances: SmallInstVec,
    },
    MaterializedRead {
        rows: std::vec::IntoIter<Vec<Value>>,
        vm_steps: Option<std::vec::IntoIter<u32>>,
        lease_cursors: Vec<(SchemaInstanceId, CursorId)>,
        read_instances: SmallInstVec,
    },
    EngineRows {
        rows: engine::EngineReadRows,
        lease_cursors: Vec<(SchemaInstanceId, CursorId)>,
        read_instances: SmallInstVec,
        stmt_timestamp_ms: Option<i64>,
    },
    /// Diagnostic switch `SQLITERS_VDBE_EXEC`: the statement is suspended at a result row of
    /// the port of C's virtual machine (`sqlite3_step` returned `SQLITE_ROW`).
    Machine {
        vm: Box<sqliters_vdbe::vdbe::Vdbe>,
        no_lock: bool,
        lease_cursors: Vec<(SchemaInstanceId, CursorId)>,
        read_instances: SmallInstVec,
        function_generation: u64,
    },
    FastSingleTextArena {
        arena: String,
        spans: Vec<(u32, u32)>,
        pos: usize,
        lease_cursors: Vec<(SchemaInstanceId, CursorId)>,
        read_instances: SmallInstVec,
    },
    MaterializedNoLock {
        rows: std::vec::IntoIter<Vec<Value>>,
        /// `sqlite3VdbeList` leaves the VM running at EOF; reset/finalize halt it.
        explain: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    },
    ReturningWrite {
        rows: std::vec::IntoIter<Vec<Value>>,
        vm_steps: Option<vdbe_host::ReturningVmSteps>,
        engine_tracker: Option<vdbe_host::EngineVmTracker>,
        n_cols: usize,
        abort_snapshot: WriteAbortSnapshot,
        /// `p->nChange` while the statement is suspended at a result row.
        pending_changes: Option<i64>,
    },
    ParkedReturningWrite(Box<ParkedReturningWrite>),
    IncrementalVacuum {
        db_instance: SchemaInstanceId,
        remaining: u32,
        abort_snapshot: WriteAbortSnapshot,
    },
    PendingCommit {
        release_savepoint: Option<String>,
        last_busy: SqliteError,
    },
    /// Diagnostic switch `SQLITERS_VDBE_EXEC`: a transaction-control statement the machine
    /// runs stopped without halting (`SQLITE_BUSY` of `OP_Transaction` / `OP_AutoCommit` /
    /// `OP_Savepoint`): the next `sqlite3_step` repeats the instruction.
    MachineControl {
        vm: Box<sqliters_vdbe::vdbe::Vdbe>,
        last_busy: SqliteError,
    },
}

enum EngineReadStart {
    Materialized(QueryOutput),
    Rows(engine::EngineReadRows, Vec<String>),
}

pub(crate) struct ParkedReturningWrite {
    vm: Box<sqliters_vdbe::vdbe::Vdbe>,
    function_generation: Option<u64>,
    statement_savepoint: Option<usize>,
    abort_snapshot: WriteAbortSnapshot,
}

impl ParkedReturningWrite {
    fn returning_tail_tracker(&self) -> StmtTxTracker {
        // The checked result tail cannot start another write or enter a subprogram.
        // Its initial B-tree activity already belongs to the lease and abort snapshot.
        StmtTxTracker {
            prepared_function_generation: self.function_generation,
            stmt_sp_slot: self.statement_savepoint,
            exec_depth: 1,
            ..StmtTxTracker::default()
        }
    }
}

#[allow(clippy::large_enum_variant)]
enum StatementLifecycle {
    Ready,
    Running(RunningExec),
    Halted { last_error: Option<SqliteError> },
}

pub(crate) enum PendingDrop {
    Statement {
        handle_id: HandleId,
        running: Option<Box<RunningExec>>,
    },
    Blob {
        handle_id: HandleId,
        schema_instance_id: SchemaInstanceId,
        writable: bool,
    },
    BackupDestination {
        handle_id: HandleId,
        dst_instance_id: SchemaInstanceId,
        in_write_tx: bool,
        active_lease: bool,
    },
    BackupSource {
        src_instance_id: SchemaInstanceId,
        tracker: Arc<Mutex<sqliters_btree::BackupTracker>>,
    },
    TestBlob {
        handle_id: HandleId,
        lease_cursor: Option<(SchemaInstanceId, CursorId)>,
        writable: bool,
    },
}

pub(crate) enum ActivityFinish {
    NoLock,
    /// EXPLAIN's transaction and change counters were handled by `finish_explain`.
    ExplainHalted,
    ReadDone {
        lease_cursors: Vec<(SchemaInstanceId, CursorId)>,
        read_instances: SmallInstVec,
    },
    ReadAborted {
        lease_cursors: Vec<(SchemaInstanceId, CursorId)>,
        read_instances: SmallInstVec,
    },
    WriteCompleted {
        abort_snapshot: WriteAbortSnapshot,
        pending_changes: Option<i64>,
    },
    PendingCommitAborted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LitArgShape {
    Param,
    JsonbCall,
}

pub(crate) struct CachedLiteralInsert {
    pub(crate) table_name: String,
    pub(crate) shapes: Vec<LitArgShape>,
    pub(crate) schema_generation: u64,
    pub(crate) v1_expire_generation: u64,
    pub(crate) advisory_expire_generation: u64,
    pub(crate) main_instance_id: SchemaInstanceId,
    pub(crate) main_cookie: u32,
    pub(crate) main_had_pages: bool,
    pub(crate) temp_open: bool,
    pub(crate) program: Arc<VdbeProgram>,
}

pub(crate) struct ConnectionInner {
    pub(crate) db_set: DatabaseSet,
    pub(crate) connection_encoding: TextEncoding,
    /// The scalar functions registered for one text encoding (`sqlite3_create_function_v2`
    /// with SQLITE_UTF8 / UTF16LE / UTF16BE / ANY), by upper-case name and arity.
    pub(crate) enc_scalar_slots:
        HashMap<(String, Option<usize>), [Option<execution_context::ScalarFunctionCallback>; 3]>,
    pub(crate) state: ConnectionState,
    pub(crate) next_handle_id: u64,
    pub(crate) open_handles: BTreeMap<HandleId, HandleKind>,
    pub(crate) activity: ActivityTracker,
    pub(crate) savepoints: Vec<SqlSavepoint>,
    pub(crate) runtime: VmRuntimeContext,
    pub(crate) active_interrupt_flag: Arc<AtomicBool>,
    pub(crate) functions: FunctionRegistry,
    pub(crate) collations: CollationRegistry,
    pub(crate) progress: ProgressTracker,
    pub(crate) commit_hooks: CommitCoordinatorHooks,
    pub(crate) mutation_pipeline: MutationPipeline,
    pub(crate) authorizer: AuthorizerSlot,
    pub(crate) trace_hook: Option<TraceHookCallback>,
    pub(crate) strict_subtype: bool,
    pub(crate) explicit_tx: bool,
    pub(crate) implicit_savepoint_tx: bool,
    pub(crate) in_user_btree_tx: bool,
    pub(crate) schema_changed_in_tx: bool,
    pub(crate) foreign_keys: bool,
    pub(crate) recursive_triggers: bool,
    pub(crate) legacy_alter_table: bool,
    pub(crate) count_changes: bool,
    pub(crate) wal_autocheckpoint_threshold: i32,
    pub(crate) c_error_byte_offset: i32,
    #[cfg(feature = "test-diagnostics")]
    c_test_optimization_disable_mask: u32,
    // An ordinary prepare or read error may outlive a later successful API call.
    c_retained_error_message: Option<String>,
    c_connection_diagnostic_code: ErrorCode,
    c_flag_pragma_expire_seq: Option<u64>,
    c_function_expire_seq: Option<u64>,
    c_builtin_collation_expire_seq: Option<u64>,
    pub(crate) default_locking_mode: LockingMode,
    pub(crate) writable_schema: bool,
    pub(crate) working_dir: Option<PathBuf>,
    pub(crate) busy_policy: BusyPolicy,
    pub(crate) rollback_count: u64,
    pub(crate) deferred_fk_suspects: engine::FkSuspects,
    pub(crate) schema_generation: u64,
    pub(crate) v1_expire_generation: u64,
    pub(crate) advisory_expire_generation: u64,
    pub(crate) simulated_cleanup_io_error: Option<SqliteError>,
    pub(crate) panic_on_next_pending_drop: bool,
    pub(crate) cached_lit_insert: Option<CachedLiteralInsert>,
    pub(crate) lit_insert_neg_table: Option<(String, u64)>,
    pub(crate) lit_insert_params: Vec<Value>,
    pub(crate) lit_insert_shapes: Vec<LitArgShape>,
    pub(crate) lit_insert_scratch: sqliters_vdbe::VdbeWriteScratch,
}

#[derive(Clone, Copy)]
struct BindingSettings {
    encoding: TextEncoding,
    length_limit: usize,
}

impl BindingSettings {
    fn packed(self) -> u64 {
        ((self.length_limit as u64) << 32) | self.encoding as u64
    }

    fn from_packed(packed: u64) -> Self {
        Self {
            encoding: TextEncoding::from_header_u32(packed as u32).expect("published connection encoding"),
            length_limit: (packed >> 32) as usize,
        }
    }
}

pub(crate) struct ConnectionShared {
    pub(crate) conn_id: u64,
    pub(crate) db_path: Option<PathBuf>,
    pub(crate) database_kind: DatabaseKind,
    pub(crate) is_readonly: bool,
    pub(crate) open_options: ConnectionOpenOptions,
    pub(crate) interrupt_flag: Arc<AtomicBool>,
    pub(crate) has_external_interrupt: AtomicBool,
    pub(crate) gate_busy: AtomicBool,
    /// Number of threads parked in [`ConnectionShared::acquire_gate_blocking`] waiting for THIS
    /// connection's gate. Only the two-connection backup entry waits for a gate; every gate
    /// release checks this counter (one atomic load) and wakes the waiters when it is non-zero.
    pub(crate) gate_waiters: AtomicU32,
    pub(crate) conn_state: AtomicU8,
    pub(crate) has_pending_drops: AtomicBool,
    /// `PRAGMA count_changes` as of the end of the last executed statement
    /// ([`Connection::count_changes`] reads it without entering the connection).
    pub(crate) mirror_count_changes: AtomicBool,
    pub(crate) mirror_last_insert_rowid: AtomicI64,
    pub(crate) mirror_changes: AtomicU64,
    pub(crate) mirror_total_changes: AtomicU64,
    pub(crate) mirror_autocommit: AtomicBool,
    pub(crate) mirror_rollback_count: AtomicU64,
    pub(crate) mirror_attached_limit: AtomicUsize,
    /// SQLITE_LIMIT_LENGTH, for the error messages the API returns (see
    /// [`ConnectionShared::c_errmsg`]).
    pub(crate) mirror_length_limit: std::sync::atomic::AtomicI32,
    /// `db->errByteOffset`: the byte offset of the most recent prepare error, -1 otherwise.
    pub(crate) mirror_error_offset: std::sync::atomic::AtomicI64,
    /// `sqlite3_collation_needed()`: called with the name of a collation sequence a statement
    /// needs that is not defined; it may define it.
    pub(crate) collation_needed: std::sync::Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    mirror_binding_settings: AtomicU64,
    pub(crate) pending_drops: Mutex<Vec<PendingDrop>>,
    pub(crate) inner: Mutex<ConnectionInner>,
}

impl ConnectionShared {
    /// `sqlite3ErrorWithMsg()` / `sqlite3VdbeTransferError()`: the message is stored with
    /// `sqlite3ValueSetStr()`, under SQLITE_LIMIT_LENGTH; a longer one is not kept and
    /// `sqlite3_errmsg()` returns the text of the error code instead.
    pub(crate) fn c_errmsg(&self, mut e: SqliteError) -> SqliteError {
        let limit = self.mirror_length_limit.load(Ordering::Relaxed);
        if e.message.len() > usize::try_from(limit).unwrap_or(0) {
            e.message = e.code.as_str().to_owned();
        }
        e
    }

    #[inline]
    pub(crate) fn sync_conn_state(&self, state: &ConnectionState) {
        let code = match state {
            ConnectionState::Open => CONN_STATE_OPEN,
            ConnectionState::Closing | ConnectionState::Closed => CONN_STATE_CLOSED,
            ConnectionState::Poisoned(_) => CONN_STATE_POISONED,
        };
        if self.conn_state.load(Ordering::Relaxed) != code {
            self.conn_state.store(code, Ordering::Release);
        }
    }

    // Called with the gate and the inner guard held. Fast bind reads one snapshot.
    fn sync_binding_settings(&self, inner: &ConnectionInner) {
        if matches!(inner.state, ConnectionState::Open) {
            let settings = inner.binding_settings().packed();
            if self.mirror_binding_settings.load(Ordering::Relaxed) != settings {
                self.mirror_binding_settings.store(settings, Ordering::Release);
            }
        }
    }

    fn binding_settings(&self) -> BindingSettings {
        BindingSettings::from_packed(self.mirror_binding_settings.load(Ordering::Acquire))
    }

    pub(crate) fn publish_mirrors(
        &self,
        rt: &VmRuntimeContext,
        explicit_tx: bool,
        implicit_savepoint_tx: bool,
        rollback_count: u64,
    ) {
        self.mirror_last_insert_rowid
            .store(rt.last_insert_rowid, Ordering::Release);
        self.mirror_changes
            .store(rt.last_changes, Ordering::Release);
        self.mirror_total_changes
            .store(rt.total_changes + rt.nested_changes, Ordering::Release);
        self.mirror_autocommit
            .store(!explicit_tx && !implicit_savepoint_tx, Ordering::Release);
        self.mirror_rollback_count
            .store(rollback_count, Ordering::Release);
    }

    pub(crate) fn lock_pending_drops(&self) -> MutexGuard<'_, Vec<PendingDrop>> {
        self.pending_drops
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn lock_inner(&self) -> MutexGuard<'_, ConnectionInner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Releases the execution gate and wakes any thread parked in
    /// [`Self::acquire_gate_blocking`]. The store and the waiter-count load are both `SeqCst`, and
    /// a waiter registers itself (`gate_waiters += 1`) *before* its own attempt on the gate, so
    /// either this release sees the waiter or the waiter sees the released gate: no lost wake-up.
    #[inline(always)]
    fn release_gate(&self) {
        self.gate_busy.store(false, Ordering::SeqCst);
        if self.gate_waiters.load(Ordering::SeqCst) != 0 {
            self.wake_gate_waiters();
        }
    }

    #[cold]
    #[inline(never)]
    fn wake_gate_waiters(&self) {
        // Taking the wait lock orders this notification after a waiter's failed attempt + park
        // (the waiter holds the lock from its attempt until `Condvar::wait` releases it).
        let _g = GATE_WAIT_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        GATE_WAIT_CV.notify_all();
    }

    #[inline]
    fn try_acquire_gate(&self) -> bool {
        self.gate_busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
    }

    /// Acquires the execution gate, parking the calling thread until the current owner (another
    /// thread) releases it. This is the counterpart of C's `sqlite3_mutex_enter(db->mutex)`; it is
    /// used only by [`Self::enter_dual`], which guarantees the caller owns no other gate that a
    /// gate owner could be waiting for.
    #[cold]
    #[inline(never)]
    fn acquire_gate_blocking(&self) {
        self.gate_waiters.fetch_add(1, Ordering::SeqCst);
        let mut g = GATE_WAIT_LOCK
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        while self
            .gate_busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_err()
        {
            g = GATE_WAIT_CV.wait(g).unwrap_or_else(PoisonError::into_inner);
        }
        drop(g);
        self.gate_waiters.fetch_sub(1, Ordering::SeqCst);
    }

    /// Acquires the gate for one half of a two-connection entry: waits for another thread to
    /// leave when `may_wait`, otherwise fails with `SQLITE_BUSY` like [`Self::enter`].
    #[inline]
    fn acquire_gate_for_dual(&self, may_wait: bool) -> Result<()> {
        if self.try_acquire_gate() {
            return Ok(());
        }
        if !may_wait {
            return Err(SqliteError::new(
                ErrorCode::Busy,
                "database connection is busy",
            ));
        }
        self.acquire_gate_blocking();
        Ok(())
    }

    pub(crate) fn enter(&self) -> Result<ConnSession<'_>> {
        if is_conn_active_on_current_thread(self.conn_id) {
            return Err(SqliteError::misuse(
                "reentrant call into active Connection on the same thread",
            ));
        }
        if self
            .gate_busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(SqliteError::new(
                ErrorCode::Busy,
                "database connection is busy",
            ));
        }

        let mut gate_unwind = GateReleaseOnUnwind {
            shared: self,
            armed: true,
        };
        let stack_guard = ActiveConnStackGuard::push(self.conn_id);
        let inner_guard = self.lock_inner();
        // Transfer gate release responsibility to `ConnSession` BEFORE running `process_pending_drops`!
        gate_unwind.armed = false;
        let mut session = ConnSession {
            shared: self,
            guard: Some(inner_guard),
            _stack_guard: stack_guard,
        };
        crate::schema::set_schema_sql_length_limit(session.inner().db_set.c_limits[1]);
        execution_context::set_current_text_encoding(session.inner().effective_encoding());
        sqliters_vdbe::functions::set_current_length_limit(session.inner().runtime.effective_length_limit());
        execution_context::set_current_like_pattern_limit(
            session.inner().runtime.like_pattern_limit.unwrap_or(sqliters_types::SQLITE_MAX_LIKE_PATTERN_LENGTH as i32),
        );
        if self.has_pending_drops.load(Ordering::SeqCst) {
            let initial_drops = {
                let mut pq = self.lock_pending_drops();
                let batch = std::mem::take(&mut *pq);
                self.has_pending_drops.store(false, Ordering::SeqCst);
                batch
            };
            if !initial_drops.is_empty() {
                session
                    .inner_mut()
                    .process_pending_drops(initial_drops, self);
            }
        }
        Ok(session)
    }

    /// Enters two distinct connections at once (the online-backup entry: `sqlite3_backup_init`,
    /// `sqlite3_backup_step` and `sqlite3_backup_finish` take `pSrcDb->mutex` and then
    /// `pDestDb->mutex`, `sqlite/src/backup.c:164-165, 334-337, 606-609`).
    ///
    /// C blocks on both mutexes, in source-then-destination order; two backups running in
    /// opposite directions between the same two handles therefore deadlock in C (ABBA). Here the
    /// two gates are taken in one global order (ascending `conn_id`) and the caller **waits** for
    /// a gate that another thread currently owns, exactly as C waits for the mutex, so a
    /// momentary use of either connection by another thread never surfaces as `SQLITE_BUSY`
    /// (C has no such result for these calls) and no wait cycle can form:
    ///
    /// * [`Self::enter`] and the deferred-drop path never wait for a gate;
    /// * a thread that is already inside some connection's gate (it is running in a callback)
    ///   does not wait here either, it gets `SQLITE_BUSY` at once; so
    /// * the only waits are those of threads that own nothing but (possibly) the lower-numbered
    ///   gate of their own pair, and such waits are ordered by `conn_id`.
    ///
    /// Re-entry from the thread that owns one of the two gates is `SQLITE_MISUSE`, as for
    /// [`Self::enter`].
    pub(crate) fn enter_dual<'a>(src: &'a Self, dst: &'a Self) -> Result<DualConnSession<'a>> {
        if src.conn_id == dst.conn_id {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "source and destination must be distinct",
            ));
        }
        if is_conn_active_on_current_thread(src.conn_id)
            || is_conn_active_on_current_thread(dst.conn_id)
        {
            return Err(SqliteError::misuse(
                "reentrant call into active Connection on the same thread",
            ));
        }

        let (first, second, src_is_first) = if src.conn_id < dst.conn_id {
            (src, dst, true)
        } else {
            (dst, src, false)
        };

        let may_wait = !is_any_conn_active_on_current_thread();

        first.acquire_gate_for_dual(may_wait)?;
        let mut first_unwind = GateReleaseOnUnwind {
            shared: first,
            armed: true,
        };

        #[cfg(test)]
        dual_entry_test_hook::run(first.conn_id, second.conn_id);

        if let Err(err) = second.acquire_gate_for_dual(may_wait) {
            // Partial acquisition: give the first gate back. Work that other threads queued on it
            // while it was ours must be drained now, not left for the next entry.
            first_unwind.armed = false;
            let _stack_guard = ActiveConnStackGuard::push(first.conn_id);
            first.drain_and_release_gate();
            return Err(err);
        }
        let mut second_unwind = GateReleaseOnUnwind {
            shared: second,
            armed: true,
        };

        let first_stack = ActiveConnStackGuard::push(first.conn_id);
        let second_stack = ActiveConnStackGuard::push(second.conn_id);
        let first_guard = first.lock_inner();
        let second_guard = second.lock_inner();
        first_unwind.armed = false;
        second_unwind.armed = false;

        let mut session = DualConnSession {
            first,
            second,
            first_guard: Some(first_guard),
            second_guard: Some(second_guard),
            src_is_first,
            _second_stack: second_stack,
            _first_stack: first_stack,
        };

        if first.has_pending_drops.load(Ordering::SeqCst) {
            let first_drops = {
                let mut pq = first.lock_pending_drops();
                let batch = std::mem::take(&mut *pq);
                first.has_pending_drops.store(false, Ordering::SeqCst);
                batch
            };
            if !first_drops.is_empty() {
                session
                    .first_guard
                    .as_mut()
                    .unwrap()
                    .process_pending_drops(first_drops, first);
            }
        }

        if second.has_pending_drops.load(Ordering::SeqCst) {
            let second_drops = {
                let mut pq = second.lock_pending_drops();
                let batch = std::mem::take(&mut *pq);
                second.has_pending_drops.store(false, Ordering::SeqCst);
                batch
            };
            if !second_drops.is_empty() {
                session
                    .second_guard
                    .as_mut()
                    .unwrap()
                    .process_pending_drops(second_drops, second);
            }
        }

        Ok(session)
    }

    pub(crate) fn enqueue_or_run_drop(&self, item: PendingDrop) {
        let claimed = {
            let mut pq = self.lock_pending_drops();
            pq.push(item);
            self.has_pending_drops.store(true, Ordering::SeqCst);
            self.gate_busy
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
        };
        if claimed {
            let _stack_guard = ActiveConnStackGuard::push(self.conn_id);
            self.drain_and_release_gate();
        }
    }

    fn drain_and_release_gate(&self) {
        if !self.has_pending_drops.load(Ordering::SeqCst) {
            self.release_gate();
            if !self.has_pending_drops.load(Ordering::SeqCst)
                || self
                    .gate_busy
                    .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
                    .is_err()
            {
                return;
            }
        }
        let mut gate_unwind = GateReleaseOnUnwind {
            shared: self,
            armed: true,
        };
        loop {
            let batch = {
                let mut pq = self.lock_pending_drops();
                let batch = std::mem::take(&mut *pq);
                if batch.is_empty() {
                    self.has_pending_drops.store(false, Ordering::SeqCst);
                    self.release_gate();
                    gate_unwind.armed = false;
                    return;
                }
                batch
            };
            let mut inner = self.lock_inner();
            inner.process_pending_drops(batch, self);
            self.sync_conn_state(&inner.state);
            self.sync_binding_settings(&inner);
            drop(inner);
        }
    }
}

/// Test-only pause point between the two gate acquisitions of [`ConnectionShared::enter_dual`],
/// used to force the interleavings the backup locking tests need. A hook is keyed by the
/// `conn_id` pair of the entry, so tests running in parallel in the same process do not see each
/// other's hooks.
#[cfg(test)]
pub(crate) mod dual_entry_test_hook {
    use std::sync::{Arc, Mutex, PoisonError};

    type Hook = Arc<dyn Fn() + Send + Sync>;
    static HOOKS: Mutex<Vec<(u64, u64, Hook)>> = Mutex::new(Vec::new());

    pub(crate) fn set(first_conn_id: u64, second_conn_id: u64, hook: Hook) {
        HOOKS.lock().unwrap_or_else(PoisonError::into_inner).push((
            first_conn_id,
            second_conn_id,
            hook,
        ));
    }

    pub(crate) fn clear(first_conn_id: u64, second_conn_id: u64) {
        HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|(f, s, _)| !(*f == first_conn_id && *s == second_conn_id));
    }

    pub(crate) fn run(first_conn_id: u64, second_conn_id: u64) {
        let hook = HOOKS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|(f, s, _)| *f == first_conn_id && *s == second_conn_id)
            .map(|(_, _, h)| Arc::clone(h));
        if let Some(hook) = hook {
            hook();
        }
    }
}

struct GateReleaseOnUnwind<'a> {
    shared: &'a ConnectionShared,
    armed: bool,
}

impl Drop for GateReleaseOnUnwind<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.shared.release_gate();
        }
    }
}

impl Drop for ConnectionShared {
    fn drop(&mut self) {
        self.conn_state.store(CONN_STATE_CLOSED, Ordering::Release);
        let inner = self.inner.get_mut().unwrap_or_else(PoisonError::into_inner);
        let pending = self
            .pending_drops
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner);
        let batch = std::mem::take(pending);
        self.has_pending_drops.store(false, Ordering::Relaxed);
        for item in batch {
            match item {
                PendingDrop::Statement { handle_id, running } => {
                    if let Some(boxed_run) = running {
                        let lease_cursors = match *boxed_run {
                            RunningExec::Vdbe { mut vm, .. } => {
                                vm.close_cursors(&mut inner.db_set);
                                Vec::new()
                            }
                            RunningExec::Machine { mut vm, lease_cursors, .. } => {
                                vdbe_host::halt(inner, &mut vm);
                                lease_cursors
                            }
                            RunningExec::EngineRows { rows, lease_cursors, .. } => {
                                drop(rows);
                                lease_cursors
                            }
                            RunningExec::MaterializedRead { lease_cursors, .. }
                            | RunningExec::FastSingleTextArena { lease_cursors, .. } => {
                                lease_cursors
                            }
                            _ => Vec::new(),
                        };
                        for (inst, cid) in lease_cursors {
                            if let Some(slot) = inner.db_set.slot_by_instance_mut(inst)
                                && let Some(ref mut bt) = slot.btree
                            {
                                bt.close_cursor(cid);
                            }
                        }
                    }
                    inner.activity.remove(handle_id);
                    inner.open_handles.remove(&handle_id);
                    inner.db_set.vtab_registry_mut().release_stmt(handle_id.0);
                }
                PendingDrop::Blob { handle_id, .. } => {
                    inner.db_set.open_blobs_mut().remove(&handle_id.0);
                    inner.activity.remove(handle_id);
                    inner.open_handles.remove(&handle_id);
                }
                PendingDrop::BackupDestination {
                    handle_id,
                    dst_instance_id,
                    in_write_tx,
                    ..
                } => {
                    if let Some(slot) = inner.db_set.slot_by_instance_mut(dst_instance_id) {
                        slot.active_backups = slot.active_backups.saturating_sub(1);
                        if in_write_tx && let Some(ref mut bt) = slot.btree {
                            bt.pager_mut().backup_reset_raw_staging();
                            if bt.transaction_state() == TransactionState::Write {
                                let _ = bt.rollback_with_trip(
                                    extended::SQLITE_ABORT_ROLLBACK,
                                    false,
                                    false,
                                );
                            }
                        }
                    }
                    inner.activity.remove(handle_id);
                    inner.open_handles.remove(&handle_id);
                }
                PendingDrop::BackupSource {
                    src_instance_id,
                    tracker,
                } => {
                    if let Some(slot) = inner.db_set.slot_by_instance_mut(src_instance_id) {
                        slot.active_backups = slot.active_backups.saturating_sub(1);
                        slot.detach_backup_tracker(&tracker);
                    }
                }
                PendingDrop::TestBlob {
                    handle_id,
                    lease_cursor,
                    ..
                } => {
                    if let Some((inst, cid)) = lease_cursor
                        && let Some(slot) = inner.db_set.slot_by_instance_mut(inst)
                        && let Some(ref mut bt) = slot.btree
                    {
                        bt.close_cursor(cid);
                    }
                    inner.activity.remove(handle_id);
                    inner.open_handles.remove(&handle_id);
                }
            }
        }
        if !matches!(inner.state, ConnectionState::Closed) {
            let mut notify_rollback = !inner.is_autocommit();
            for slot in inner.db_set.slots_mut().iter_mut().rev() {
                if let Some(ref mut bt) = slot.btree {
                    bt.close_all_cursors();
                    let state = bt.transaction_state();
                    if state != TransactionState::Open {
                        notify_rollback |= state == TransactionState::Write;
                        let _ =
                            bt.rollback_with_trip(extended::SQLITE_ABORT_ROLLBACK, false, false);
                    }
                }
            }
            if notify_rollback {
                let _ = inner.commit_hooks.invoke_rollback_hook();
            }
            let _ = inner.db_set.close_all();
            inner.state = ConnectionState::Closed;
        }
    }
}

pub(crate) struct ConnSession<'a> {
    pub(crate) shared: &'a ConnectionShared,
    guard: Option<MutexGuard<'a, ConnectionInner>>,
    _stack_guard: ActiveConnStackGuard,
}

impl ConnSession<'_> {
    #[inline]
    pub(crate) fn inner_mut(&mut self) -> &mut ConnectionInner {
        self.guard
            .as_mut()
            .expect("ConnSession inner guard is live")
    }

    #[inline]
    pub(crate) fn inner(&self) -> &ConnectionInner {
        self.guard
            .as_ref()
            .expect("ConnSession inner guard is live")
    }
}

impl Drop for ConnSession<'_> {
    fn drop(&mut self) {
        if let Some(ref g) = self.guard {
            self.shared.sync_conn_state(&g.state);
            self.shared.sync_binding_settings(g);
        }
        drop(self.guard.take());
        self.shared.drain_and_release_gate();
    }
}

pub(crate) struct DualConnSession<'a> {
    first: &'a ConnectionShared,
    second: &'a ConnectionShared,
    first_guard: Option<MutexGuard<'a, ConnectionInner>>,
    second_guard: Option<MutexGuard<'a, ConnectionInner>>,
    src_is_first: bool,
    _second_stack: ActiveConnStackGuard,
    _first_stack: ActiveConnStackGuard,
}

impl DualConnSession<'_> {
    #[inline]
    pub(crate) fn src_and_dst_mut(&mut self) -> (&mut ConnectionInner, &mut ConnectionInner) {
        let f = self
            .first_guard
            .as_mut()
            .expect("DualConnSession first guard is live");
        let s = self
            .second_guard
            .as_mut()
            .expect("DualConnSession second guard is live");
        if self.src_is_first { (f, s) } else { (s, f) }
    }
}

impl Drop for DualConnSession<'_> {
    fn drop(&mut self) {
        if let Some(ref g) = self.second_guard {
            self.second.sync_conn_state(&g.state);
            self.second.sync_binding_settings(g);
        }
        if let Some(ref g) = self.first_guard {
            self.first.sync_conn_state(&g.state);
            self.first.sync_binding_settings(g);
        }
        drop(self.second_guard.take());
        drop(self.first_guard.take());
        self.second.drain_and_release_gate();
        self.first.drain_and_release_gate();
    }
}

impl ConnectionInner {
    /// Recomputes the effective `writable_schema` state (`sqlite3WritableSchema()`: the
    /// `SQLITE_WriteSchema` bit set and `SQLITE_Defensive` clear) after either flag changed
    /// and pushes it down to the open b-trees.
    pub(crate) fn sync_writable_schema(&mut self) {
        let on = self.db_set.writable_schema_effective();
        self.writable_schema = on;
        for slot in self.db_set.slots_mut() {
            if let Some(ref mut bt) = slot.btree {
                bt.set_writable_schema(on);
            }
        }
    }

    pub(crate) fn ensure_usable(&self) -> Result<()> {
        match &self.state {
            ConnectionState::Open => Ok(()),
            ConnectionState::Closing | ConnectionState::Closed => {
                Err(SqliteError::misuse("cannot use a closed connection"))
            }
            ConnectionState::Poisoned(err) => Err(err.clone()),
        }
    }

    #[inline]
    pub(crate) fn effective_encoding(&self) -> TextEncoding {
        if self.db_set.main_btree().pager().page_count() > 0 {
            self.db_set.main_btree().encoding()
        } else {
            self.connection_encoding
        }
    }

    fn binding_settings(&self) -> BindingSettings {
        BindingSettings {
            encoding: self.effective_encoding(),
            length_limit: self.runtime.effective_length_limit() as usize,
        }
    }

    fn set_prepared_connection_encoding(&mut self, enc: TextEncoding) {
        self.connection_encoding = enc;
        for slot in self.db_set.slots_mut() {
            if let Some(bt) = slot.btree.as_mut() { bt.pager_mut().set_prepared_encoding(enc); }
        }
    }

    fn prepare_function_change(&mut self, replacing: bool) -> Result<()> {
        // sqlite3CreateFunc expires prepared statements when replacing an existing overload.
        if replacing {
            if !self.activity.leases.is_empty() {
                return Err(SqliteError::new(
                    ErrorCode::Busy,
                    "unable to delete/modify user-function due to active statements",
                ));
            }
            self.db_set.c_expire_all();
            self.c_function_expire_seq = Some(self.db_set.c_expire_seq());
        }
        Ok(())
    }

    /// main.c:2940–2952: only replacing/removing an existing xCmp expires VMs.
    fn prepare_collation_change(&mut self, name: &str) -> Result<()> {
        self.prepare_collation_change_for(name, TextEncoding::Utf8)
    }

    /// [`Self::prepare_collation_change`] for the function of one encoding.
    fn prepare_collation_change_for(&mut self, name: &str, enc: TextEncoding) -> Result<()> {
        if self.collations.has_comparator_for_encoding(name, enc) {
            if !self.activity.leases.is_empty() {
                return Err(SqliteError::new(ErrorCode::Busy,
                    "unable to delete/modify collation sequence due to active statements"));
            }
            self.db_set.c_expire_all();
            if ["BINARY", "NOCASE", "RTRIM"].iter().any(|builtin| name.eq_ignore_ascii_case(builtin)) {
                self.c_builtin_collation_expire_seq = Some(self.db_set.c_expire_seq());
            }
        }
        Ok(())
    }

    fn restore_main_schema_encoding(&mut self) {
        let header = self.db_set.main_btree().pager().header();
        if !header.text_encoding_unset {
            let enc = header.encoding();
            self.set_prepared_connection_encoding(enc);
            self.advisory_expire_generation += 1;
        }
    }

    #[inline]
    fn uses_default_interrupt_flag(&self, shared: &ConnectionShared) -> bool {
        Arc::ptr_eq(&self.active_interrupt_flag, &shared.interrupt_flag)
    }

    #[inline]
    fn default_interrupt_pending(&self, shared: &ConnectionShared) -> bool {
        self.uses_default_interrupt_flag(shared) && shared.interrupt_flag.load(Ordering::SeqCst)
    }

    #[inline]
    fn clear_idle_interrupt(&self, shared: &ConnectionShared) {
        if self.activity.leases.is_empty() && self.uses_default_interrupt_flag(shared) {
            shared.interrupt_flag.store(false, Ordering::SeqCst);
        }
    }

    fn legacy_c_step_error(&self) -> SqliteError {
        self.legacy_c_step_error_with_diagnostic(ErrorCode::Error)
    }

    fn legacy_c_step_error_with_diagnostic(&self, fallback: ErrorCode) -> SqliteError {
        self.legacy_c_error_with_diagnostic(ErrorCode::Error, fallback)
    }

    fn legacy_c_error_with_diagnostic(&self, code: ErrorCode, fallback: ErrorCode) -> SqliteError {
        let message = self
            .c_retained_error_message
            .as_deref()
            .unwrap_or(fallback.as_str());
        let offset = usize::try_from(self.c_error_byte_offset).unwrap_or(SqliteError::NO_OFFSET);
        SqliteError::new(code, message).with_offset(offset)
    }

    fn c_flag_pragma_expiry(&self) -> Option<u64> {
        self.c_flag_pragma_expire_seq.filter(|seq| *seq == self.db_set.c_expire_seq())
    }

    fn record_c_prepare_error(&mut self, error: Option<&SqliteError>) {
        self.c_connection_diagnostic_code = error.map_or(ErrorCode::Ok, |error| error.code);
        self.c_error_byte_offset = error
            .and_then(|e| e.offset)
            .and_then(|offset| i32::try_from(offset).ok())
            .unwrap_or(-1);
        self.c_retained_error_message = error
            .filter(|e| matches!(e.code, ErrorCode::Error | ErrorCode::Interrupt))
            .map(|e| e.message.clone());
    }

    fn transfer_c_read_error(&mut self, error: Option<&SqliteError>) {
        self.c_connection_diagnostic_code = error.map_or(ErrorCode::Ok, |error| error.code);
        self.c_error_byte_offset = -1;
        self.c_retained_error_message = error.map(|e| e.message.clone());
    }

    fn note_c_step_status(&mut self, status: ErrorCode, is_read: bool) {
        if self.c_flag_pragma_expiry().is_some()
            || (is_read && self.db_set.c_ddl_rollback_expiry().is_some())
        {
            self.c_connection_diagnostic_code = status;
        }
    }

    fn binds_require_length_check(&self, params: &[Value], text_encodings: &[Option<TextEncoding>]) -> bool {
        self.runtime.length_limit.is_some() && {
            let default_encoding = self.effective_encoding();
            params.iter().enumerate().any(|(i, param)| {
                let encoding = text_encodings.get(i).copied().flatten().unwrap_or(default_encoding);
                self.runtime.bound_value_exceeds_length_limit(param, encoding)
            })
        }
    }

    fn note_c_step_result(&mut self, result: &Result<StepResult>, is_read: bool) {
        match result {
            Ok(StepResult::Row(_)) => self.note_c_step_status(ErrorCode::Row, is_read),
            Ok(StepResult::Done) => self.note_c_step_status(ErrorCode::Done, is_read),
            Err(_) => {}
        }
    }

    #[inline]
    pub(crate) fn check_any_interrupted(&self) -> Result<()> {
        if self.active_interrupt_flag.load(Ordering::SeqCst) {
            return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
        }
        self.db_set.main_btree().check_interrupted()
    }

    pub(crate) fn publish(&self, shared: &ConnectionShared) {
        shared.publish_mirrors(
            &self.runtime,
            self.explicit_tx,
            self.implicit_savepoint_tx,
            self.rollback_count,
        );
    }

    pub(crate) fn is_autocommit(&self) -> bool {
        !self.explicit_tx && !self.implicit_savepoint_tx
    }

    pub(crate) fn register_handle(&mut self, kind: HandleKind) -> HandleId {
        let id = HandleId(self.next_handle_id);
        self.next_handle_id += 1;
        self.open_handles.insert(id, kind);
        id
    }

    pub(crate) fn take_simulated_cleanup_error(&mut self) -> Option<SqliteError> {
        self.simulated_cleanup_io_error.take()
    }

    pub(crate) fn poison_with(&mut self, err: SqliteError) -> SqliteError {
        if !matches!(self.state, ConnectionState::Poisoned(_)) {
            self.state = ConnectionState::Poisoned(err.clone());
        }
        err
    }

    pub(crate) fn snapshot_open_schemas(&self) -> Vec<(SchemaInstanceId, Schema)> {
        self.db_set
            .slots()
            .iter()
            .filter(|s| s.btree.is_some())
            .map(|s| (s.schema_instance_id, s.schema.clone()))
            .collect()
    }

    pub(crate) fn ensure_schemas_loaded_for_blob(
        &mut self,
        force_recheck_open: bool,
    ) -> Result<bool> {
        self.ensure_schemas_loaded_for_prepare(force_recheck_open)
    }

    pub(crate) fn finish_blob_activity(
        &mut self,
        hid: HandleId,
        inst: SchemaInstanceId,
        writable: bool,
        shared: &ConnectionShared,
    ) -> Result<()> {
        self.db_set.open_blobs_mut().remove(&hid.0);
        if !self.activity.contains(hid) {
            return Ok(());
        }
        if writable {
            let snap = WriteAbortSnapshot {
                stmt_sp_slot: None,
                touched_write_instances: SmallInstVec::single(inst),
                started_read_instances: SmallInstVec::new(),
                fk_before: self.deferred_fk_suspects.clone(),
                rt_before: self.runtime,
                is_dml: false,
                mutation_len_before: self.mutation_pipeline.len(),
                schemas_before: self.snapshot_open_schemas(),
                schema_gen_before: self.schema_generation,
                v1_expire_gen_before: self.v1_expire_generation,
                schema_changed_before: self.schema_changed_in_tx,
            };
            self.finish_activity(
                hid,
                ActivityFinish::WriteCompleted {
                    abort_snapshot: snap,
                    pending_changes: None,
                },
                shared,
            )
        } else {
            self.finish_activity(
                hid,
                ActivityFinish::ReadDone {
                    lease_cursors: Vec::new(),
                    read_instances: SmallInstVec::single(inst),
                },
                shared,
            )
        }
    }

    pub(crate) fn close_blob_handle(
        &mut self,
        hid: HandleId,
        inst: SchemaInstanceId,
        writable: bool,
        shared: &ConnectionShared,
    ) -> Result<()> {
        let res = self.finish_blob_activity(hid, inst, writable, shared);
        self.open_handles.remove(&hid);
        res
    }

    fn snapshot_slot_cookies(&self) -> Vec<(SchemaInstanceId, u32, bool)> {
        self.db_set
            .slots()
            .iter()
            .filter(|s| s.btree.is_some())
            .map(|s| {
                (
                    s.schema_instance_id,
                    s.schema.schema_cookie,
                    s.schema.had_pages,
                )
            })
            .collect()
    }

    fn snapshot_late_drop_gens(&self) -> Vec<(SchemaInstanceId, u64)> {
        self.db_set
            .slots()
            .iter()
            .filter(|s| s.btree.is_some())
            .map(|s| (s.schema_instance_id, s.late_drop_tx_gen))
            .collect()
    }

    fn restore_schemas_snapshot(&mut self, prev: &[(SchemaInstanceId, Schema)]) {
        for slot in self.db_set.slots_mut() {
            if let Some((_, saved)) = prev
                .iter()
                .find(|(inst, _)| *inst == slot.schema_instance_id)
            {
                slot.schema = saved.clone();
            } else if let Some(ref mut bt) = slot.btree
                && let Ok(fresh) = Schema::load_for_schema(bt, Some(&slot.name))
            {
                slot.schema = fresh;
            }
        }
        self.db_set.sync_temp_trigger_bindings_from_schema();
        self.db_set.rebind_all_collations(&self.collations);
    }

    // sqlite3Pragma() loads the schema for journal_mode while preparing
    // the statement, before OP_JournalMode can query or change the mode.
    fn journal_mode_needs_schema(&self, stmt: &Stmt) -> bool {
        let stmt = match stmt {
            Stmt::Explain { stmt, .. } => stmt.as_ref(),
            stmt => stmt,
        };
        let Stmt::Pragma { schema, name, .. } = stmt else {
            return false;
        };
        if !name.eq_ignore_ascii_case("journal_mode")
            || schema.as_deref().is_some_and(|name| !name.eq_ignore_ascii_case("main"))
        {
            return false;
        }

        let main = self.db_set.main_slot();
        !main.schema.loaded
            && main.btree.as_ref().is_some_and(|bt| bt.pager().db_kind() == DatabaseKind::NamedDisk)
    }

    /// Ensures `sqlite_schema` catalogs across open database slots are loaded for `prepare`,
    /// releasing any temporary `Read` transaction immediately if no user/statement B-tree
    /// transaction was active (`sqlite3InitOne.openedTransaction`).
    fn ensure_schemas_loaded_for_prepare(&mut self, force_recheck_open: bool) -> Result<bool> {
        let mut any_changed = false;
        let slot_cnt = self.db_set.slot_count();
        let late_ahead_slot = self
            .db_set
            .late_drop_cookie_ahead()
            .map(|ld| (ld.db_idx, ld.inst_id));
        // prepare.c:459–478: main first, attached databases in reverse order,
        // then TEMP. This also determines which schema error is reported first.
        for idx in std::iter::once(0).chain((1..slot_cnt).rev()) {
            let inst_id = self.db_set.slots()[idx].schema_instance_id;
            if late_ahead_slot == Some((idx, inst_id)) {
                continue;
            }
            let already_loaded = self.db_set.slots()[idx].schema.loaded;
            // prepare.c:325–330 -> callback.c:181–188: initializing main's
            // recorded encoding expires pending statements even if the encoding
            // stays UTF-8. Statements already running keep their current program.
            let sets_text_encoding = idx == 0 && !already_loaded && !self.db_set.c_encoding_fixed();
            let Some(tx_state) = self.db_set.slots()[idx]
                .btree
                .as_ref()
                .map(Btree::transaction_state)
            else {
                continue;
            };
            if tx_state == TransactionState::Open && already_loaded && !force_recheck_open {
                continue;
            }
            if tx_state == TransactionState::Open {
                {
                    let slot = &mut self.db_set.slots_mut()[idx];
                    let bt = slot.btree.as_mut().unwrap();
                    self.busy_policy.retry_btree(bt, |b| b.begin_read())?;
                }
                let can_end = !self.in_user_btree_tx
                    && self.activity.has_no_active_tx()
                    && !self.activity.has_active_tx_on_instance(inst_id);
                if sets_text_encoding { self.restore_main_schema_encoding(); }
                // prepare.c sqlite3InitOne(): main sets ENC(db) until it is fixed; any other
                // database (and main once DBFLAG_EncodingFixed is set) must use ENC(db)
                let enc_fixed = idx != 0 || self.db_set.c_encoding_fixed();
                let slot = &mut self.db_set.slots_mut()[idx];
                let slot_name = slot.name.clone();
                let bt = slot.btree.as_mut().unwrap();
                let prev_cookie = slot.schema.schema_cookie;
                let prev_had_pages = slot.schema.had_pages;
                let prev_loaded = slot.schema.loaded;
                let load_res = slot.schema.ensure_fresh_in_tx_for_schema(bt, &slot_name);
                let mut enc_mismatch = false;
                if bt.pager().page_count() > 0 {
                    if !enc_fixed {
                        self.connection_encoding = bt.encoding();
                    } else if idx != 1 && load_res.is_ok() && bt.encoding() != self.connection_encoding {
                        enc_mismatch = true;
                    }
                }
                let end_res = if can_end {
                    bt.end_read_if_unused()
                } else {
                    Ok(())
                };
                let reloaded = !prev_loaded
                    || prev_cookie != slot.schema.schema_cookie
                    || prev_had_pages != slot.schema.had_pages;
                // Another connection changed the schema: OP_Transaction / schemaIsValid find
                // the cookie changed and call sqlite3ResetOneSchema.
                let cookie_changed = prev_loaded && prev_cookie != slot.schema.schema_cookie;
                // prepare.c sqlite3InitOne executes a schema SELECT. Its successful
                // autocommit reader halt clears DeferFKs even during outer prepare.
                let schema_select_finished = load_res.is_ok() || load_res.as_ref().is_err_and(|e|
                    e.code == ErrorCode::Corrupt && e.message.starts_with("malformed database schema ("));
                if schema_select_finished && reloaded && self.is_autocommit()
                    && !self.activity.leases.iter().any(|(_, l)| l.is_writer)
                {
                    self.db_set.set_c_pragma_flags_at_prepare(0, sqliters_codegen::consts::SQLITE_DeferFKs);
                    self.deferred_fk_suspects.clear();
                }
                load_res?;
                end_res?;
                if enc_mismatch {
                    // (initone_error_out: the schema is left unloaded)
                    self.db_set.slots_mut()[idx].schema = Schema::default();
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "attached databases must use the same text encoding as main database",
                    ));
                }
                if cookie_changed {
                    self.db_set.c_vtab_schema_clear(idx);
                }
                if reloaded { any_changed = true; }
            } else {
                if sets_text_encoding { self.restore_main_schema_encoding(); }
                let slot = &mut self.db_set.slots_mut()[idx];
                let slot_name = slot.name.clone();
                let bt = slot.btree.as_mut().unwrap();
                let prev_cookie = slot.schema.schema_cookie;
                let prev_had_pages = slot.schema.had_pages;
                let prev_loaded = slot.schema.loaded;
                slot.schema.ensure_fresh_in_tx_for_schema(bt, &slot_name)?;
                if idx == 0 && bt.pager().page_count() > 0 {
                    self.connection_encoding = bt.encoding();
                }
                let cookie_changed = prev_loaded && prev_cookie != slot.schema.schema_cookie;
                if !prev_loaded
                    || prev_cookie != slot.schema.schema_cookie
                    || prev_had_pages != slot.schema.had_pages
                {
                    any_changed = true;
                }
                if cookie_changed {
                    self.db_set.c_vtab_schema_clear(idx);
                }
            }
            for name in &self.db_set.slots()[idx].schema.c_collation_entries {
                self.collations.note_entry(name);
            }
        }
        if any_changed {
            self.db_set.rebind_all_collations(&self.collations);
            self.db_set.reconcile_temp_triggers()?;
            self.schema_generation += 1;
            self.v1_expire_generation += 1;
        }
        Ok(any_changed)
    }

    /// Returns whether a newly opened TEMP Btree had an old schema cookie in memory.
    fn refresh_open_tx_schemas(&mut self) -> Result<bool> {
        let mut any_changed = false;
        let mut temp_cookie_changed = false;
        // The same sqlite3Init order applies when transactions are already open.
        let slot_cnt = self.db_set.slot_count();
        let late_ahead_slot = self
            .db_set
            .late_drop_cookie_ahead()
            .map(|ld| (ld.db_idx, ld.inst_id));
        for idx in std::iter::once(0).chain((1..slot_cnt).rev()) {
            if late_ahead_slot == Some((idx, self.db_set.slots()[idx].schema_instance_id)) {
                continue;
            }
            // prepare.c sqlite3InitOne(): main sets ENC(db) until it is fixed; any other
            // database (and main once DBFLAG_EncodingFixed is set) must use ENC(db)
            let enc_fixed = idx != 0 || self.db_set.c_encoding_fixed();
            let slot = &mut self.db_set.slots_mut()[idx];
            let Some(ref mut bt) = slot.btree else {
                continue;
            };
            if bt.transaction_state() == TransactionState::Open {
                continue;
            }
            // A write lock on an empty database allocates page 1 before OP_Transaction
            // reads the schema cookie. A new TEMP Btree may have replaced one whose
            // cookie survived sqlite3SchemaClear.
            let cur_cookie = bt.pager().header().schema_cookie;
            if slot.schema.loaded
                && !slot.schema.had_pages
                && bt.pager().has_uncommitted_empty_schema_page()
            {
                if idx == DatabaseId::TEMP.index() && slot.schema.schema_cookie != cur_cookie {
                    slot.c_clear_schema();
                    slot.schema.schema_cookie = cur_cookie;
                    any_changed = true;
                    temp_cookie_changed = true;
                }
                continue;
            }
            let has_pages = bt.pager().page_count() > 0;
            if !slot.schema.loaded
                || slot.schema.had_pages != has_pages
                || slot.schema.schema_cookie != cur_cookie
            {
                let cookie_changed = slot.schema.loaded && slot.schema.schema_cookie != cur_cookie;
                slot.schema.ensure_fresh_in_tx_for_schema(bt, &slot.name)?;
                if has_pages && idx != DatabaseId::TEMP.index() {
                    if !enc_fixed {
                        self.connection_encoding = bt.encoding();
                    } else if bt.encoding() != self.connection_encoding {
                        // (initone_error_out: the schema is left unloaded)
                        slot.schema = Schema::default();
                        return Err(SqliteError::new(
                            ErrorCode::Error,
                            "attached databases must use the same text encoding as main database",
                        ));
                    }
                }
                for name in &slot.schema.c_collation_entries {
                    self.collations.note_entry(name);
                }
                any_changed = true;
                if cookie_changed {
                    // (sqlite3ResetOneSchema, as in refresh_schemas)
                    self.db_set.c_vtab_schema_clear(idx);
                }
            }
        }
        if any_changed {
            self.db_set.rebind_all_collations(&self.collations);
            self.db_set.reconcile_temp_triggers()?;
            self.schema_generation += 1;
            self.v1_expire_generation += 1;
        }
        Ok(temp_cookie_changed)
    }

    fn maybe_run_wal_autocheckpoint(&mut self) {
        if !self.is_autocommit() {
            return;
        }
        self.db_set.process_wal_commits(self.wal_autocheckpoint_threshold, |_, instance| {
            self.activity.has_active_tx_on_instance(instance)
        });
    }

    fn wal_checkpoint_internal(
        &mut self,
        db_name: Option<&str>,
        mode: WalCheckpointMode,
    ) -> Result<WalCheckpointResult> {
        let targets: Vec<DatabaseId> = match db_name {
            None | Some("") => (0..self.db_set.slot_count()).map(DatabaseId).collect(),
            Some(s) => {
                let Some(id) = self.db_set.find_db_id(s) else {
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        format!("unknown database: {s}"),
                    ));
                };
                vec![id]
            }
        };

        let mut final_res = WalCheckpointResult::not_wal();
        let mut busy = engine::CheckpointBusy::new();
        for db_id in targets {
            if db_id == DatabaseId::TEMP {
                continue;
            }
            let Some(inst_id) = self.db_set.slot(db_id).map(|s| s.schema_instance_id) else {
                continue;
            };
            let has_bt = self.db_set.slot(db_id).is_some_and(|s| s.btree.is_some());
            if !has_bt {
                continue;
            }
            let active_on_slot = self.activity.has_active_tx_on_instance(inst_id)
                || (db_id == DatabaseId::MAIN && !self.activity.has_no_active_tx());
            let slot = self.db_set.slot_mut(db_id).unwrap();
            let bt = slot.btree.as_mut().unwrap();
            if bt.transaction_state() != TransactionState::Open || active_on_slot {
                return Err(SqliteError::new(
                    ErrorCode::Locked,
                    "database table is locked",
                ));
            }
            if bt.pager().db_kind() == DatabaseKind::NamedDisk
                && (!bt.pager().is_header_loaded()
                    || (bt.pager().journal_mode() == JournalMode::Wal
                        && bt.pager().wal().is_none()))
            {
                self.busy_policy.retry_btree(bt, |b| b.begin_read())?;
                bt.end_read_if_unused()?;
            }
            if bt.pager().wal().is_none() {
                continue;
            }
            let r = self.busy_policy.checkpoint_btree(bt, mode, &mut busy)?;
            final_res.busy |= r.busy;
            if final_res.n_log < 0 {
                final_res.n_log = r.n_log;
                final_res.n_ckpt = r.n_ckpt;
            }
        }
        Ok(final_res)
    }

    /// `sqlite3VdbeSetChanges(db, p->nChange)` of a statement that halts after it returned
    /// rows (see `RunningExec::ReturningWrite::pending_changes`).
    fn set_halt_changes(&mut self, n: i64) {
        let n = n.max(0) as u64;
        self.runtime.last_changes = n;
        self.runtime.total_changes += n;
    }

    /// vdbeaux.c:3359,3416–3449: an autocommit reader with no other writer
    /// completes the transaction, even if other read-only statements remain.
    fn finish_deferred_fk_reader(&mut self, reader: bool, summary: ActivitySummary) {
        if reader && self.is_autocommit() && summary.other_writers == 0 {
            self.db_set.set_c_pragma_flags_at_prepare(0, sqliters_codegen::consts::SQLITE_DeferFKs);
            self.deferred_fk_suspects.clear();
        }
    }

    /// `sqlite3VdbeReset` -> `sqlite3VdbeHalt` for `sqlite3VdbeList`.
    /// The lease remains active through the transaction callbacks, as in C.
    fn finish_explain(
        &mut self,
        hid: HandleId,
        prog: &sqliters_vdbe::vdbeaux::Program,
        shared: &ConnectionShared,
    ) -> Result<()> {
        let summary = self.activity.summary_excluding(hid, &self.db_set);
        let result = if prog.b_is_reader {
            let result = self.with_default_exec_ctx(shared, summary, |ctx| {
                vdbe_host::halt_transaction(ctx, prog.read_only)
            });
            // No EXPLAIN opcode executes, so its nChange remains zero.
            if prog.change_cnt_on {
                self.set_halt_changes(0);
                self.publish(shared);
            }
            result.and_then(|error| error.map_or(Ok(()), Err))
        } else {
            Ok(())
        };
        let cleanup = self.finish_activity(hid, ActivityFinish::ExplainHalted, shared);
        self.maybe_run_wal_autocheckpoint();
        result.and(cleanup)
    }

    fn finish_point_read(
        &mut self,
        hid: HandleId,
        read_instances: SmallInstVec,
        shared: &ConnectionShared,
    ) -> Result<()> {
        self.runtime.stmt_timestamp_ms = None;
        let interrupted = self.default_interrupt_pending(shared);
        let outcome = if interrupted {
            ActivityFinish::ReadAborted {
                lease_cursors: Vec::new(),
                read_instances,
            }
        } else {
            ActivityFinish::ReadDone {
                lease_cursors: Vec::new(),
                read_instances,
            }
        };
        let cleanup = self.finish_activity(hid, outcome, shared);
        if interrupted {
            Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"))
        } else {
            cleanup
        }
    }

    fn finish_activity(
        &mut self,
        hid: HandleId,
        outcome: ActivityFinish,
        shared: &ConnectionShared,
    ) -> Result<()> {
        let _removed = self.activity.remove(hid);
        let summary = self.activity.summary_excluding(hid, &self.db_set);
        if summary.other_active == 0 {
            // `sqlite3VdbeHalt` → `closeAllCursors`: the cursors of the statement give their
            // pages back before its transaction (if it owns one) ends.
            for slot in self.db_set.slots_mut() {
                if let Some(ref mut bt) = slot.btree {
                    bt.statement_end();
                }
            }
        }

        if let Some(sim_err) = self.take_simulated_cleanup_error() {
            match outcome {
                ActivityFinish::ReadDone { lease_cursors, .. }
                | ActivityFinish::ReadAborted { lease_cursors, .. } => {
                    for (inst, cid) in lease_cursors {
                        if let Some(slot) = self.db_set.slot_by_instance_mut(inst)
                            && let Some(ref mut bt) = slot.btree
                        {
                            bt.close_cursor(cid);
                        }
                    }
                }
                _ => {}
            }
            return Err(self.poison_with(sim_err));
        }

        match outcome {
            ActivityFinish::NoLock => {
                self.finish_deferred_fk_reader(_removed.is_some_and(|l| l.is_reader), summary);
                Ok(())
            }
            ActivityFinish::PendingCommitAborted | ActivityFinish::ExplainHalted => Ok(()),

            ActivityFinish::ReadDone {
                lease_cursors,
                read_instances,
            }
            | ActivityFinish::ReadAborted {
                lease_cursors,
                read_instances,
            } => {
                for (inst, cid) in lease_cursors {
                    if let Some(slot) = self.db_set.slot_by_instance_mut(inst)
                        && let Some(ref mut bt) = slot.btree
                    {
                        bt.close_cursor(cid);
                    }
                }
                if !self.in_user_btree_tx && self.is_autocommit() {
                    let has_explicit_insts = !read_instances.is_empty();
                    let active_mask = summary.other_read_db_mask | summary.other_write_db_mask;
                    for inst in read_instances {
                        if let Some(db_id) = self.db_set.find_db_id_by_instance(inst) {
                            let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
                            if (active_mask & bit) == 0
                                && summary.other_writers == 0
                                && let Some(slot) = self.db_set.slot_mut(db_id)
                                && let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Read
                                && let Err(e) = bt.end_read_if_unused()
                            {
                                return Err(self.poison_with(e));
                            }
                        }
                    }
                    let need_sweep = !has_explicit_insts
                        || self.db_set.slots().len() > 2
                        || self
                            .db_set
                            .slots()
                            .get(1)
                            .is_some_and(|s| s.btree.is_some());
                    if need_sweep && summary.other_readers == 0 && summary.other_writers == 0 {
                        for slot in self.db_set.slots_mut() {
                            if let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Read
                                && let Err(e) = bt.end_read_if_unused()
                            {
                                return Err(self.poison_with(e));
                            }
                        }
                    }
                }
                self.finish_deferred_fk_reader(_removed.is_some_and(|l| l.is_reader), summary);
                Ok(())
            }

            ActivityFinish::WriteCompleted { abort_snapshot, pending_changes } => {
                if !self.is_autocommit() {
                    if let Some(sp_slot) = abort_snapshot.stmt_sp_slot
                        && sp_slot != ELIDED_STMT_SP
                    {
                        for &inst in &abort_snapshot.touched_write_instances {
                            if let Some(slot) = self.db_set.slot_by_instance_mut(inst)
                                && let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Write
                                && let Err(e) = bt.pager_mut().release_subsavepoint(sp_slot)
                            {
                                return Err(self.poison_with(e));
                            }
                        }
                        if self.db_set.vtab_registry().has_any_in_tx()
                            && let Err(e) = self.with_default_exec_ctx(shared, summary, |ctx| {
                                crate::vtab::vtab_release_all(ctx, sp_slot)
                            })
                        {
                            return Err(self.poison_with(e));
                        }
                    }
                    if summary.other_writers == 0 && summary.other_readers == 0 {
                        for slot in self.db_set.slots_mut() {
                            if let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Write
                                && let Err(e) = bt.spill_if_over_cache_size()
                            {
                                return Err(self.poison_with(e));
                            }
                        }
                    }
                    if let Some(n) = pending_changes {
                        self.set_halt_changes(n);
                    }
                    self.publish(shared);
                    return Ok(());
                }

                if summary.other_writers > 0 {
                    if let Some(sp_slot) = abort_snapshot.stmt_sp_slot {
                        for &inst in &abort_snapshot.touched_write_instances {
                            if let Some(slot) = self.db_set.slot_by_instance_mut(inst)
                                && let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Write
                                && let Err(e) = bt.pager_mut().release_subsavepoint(sp_slot)
                            {
                                return Err(self.poison_with(e));
                            }
                        }
                        if self.db_set.vtab_registry().has_any_in_tx()
                            && let Err(e) = self.with_default_exec_ctx(shared, summary, |ctx| {
                                crate::vtab::vtab_release_all(ctx, sp_slot)
                            })
                        {
                            return Err(self.poison_with(e));
                        }
                    }
                    if let Some(n) = pending_changes {
                        self.set_halt_changes(n);
                    }
                    self.publish(shared);
                    return Ok(());
                }

                // Autocommit write completion with no other active writers: run 6-step 2PC coordinator!
                let mut expire_self_unused = false;
                let mut stmt_tx_unused = StmtTxTracker::default();
                let commit_res = {
                    let mut publish_fn = |rt: &VmRuntimeContext, exp: bool, imp: bool, rb: u64| {
                        shared.publish_mirrors(rt, exp, imp, rb);
                    };
                    let mut ctx = ExecContext {
                        db_set: &mut self.db_set,
                        connection_encoding: &mut self.connection_encoding,
                        uri_enabled: shared.open_options.uri,
                        is_connection_readonly: shared.is_readonly,
                        runtime: &mut self.runtime,
                        datetime_schema_location: None,
                        read_bindings: None,
                        interrupt_flag: &self.active_interrupt_flag,
                        functions: &self.functions,
                        current_functions: &self.functions,
                        authorizer: &mut self.authorizer,
                        collations: &self.collations,
                        progress: &mut self.progress,
                        commit_hooks: &mut self.commit_hooks,
                        mutation_pipeline: &mut self.mutation_pipeline,
                        strict_subtype: self.strict_subtype,
                        explicit_tx: &mut self.explicit_tx,
                        implicit_savepoint_tx: &mut self.implicit_savepoint_tx,
                        in_user_btree_tx: &mut self.in_user_btree_tx,
                        savepoints: &mut self.savepoints,
                        schema_generation: &mut self.schema_generation,
                        v1_expire_generation: &mut self.v1_expire_generation,
                        expire_self_only: &mut expire_self_unused,
                        schema_changed_in_tx: &mut self.schema_changed_in_tx,
                        activity: summary,
                        stmt_tx: &mut stmt_tx_unused,
                        staged_scalar_projection: None,
                        foreign_keys: &mut self.foreign_keys,
                        recursive_triggers: &mut self.recursive_triggers,
                        legacy_alter_table: &mut self.legacy_alter_table,
                        count_changes: &mut self.count_changes,
                        wal_autocheckpoint_threshold: &mut self.wal_autocheckpoint_threshold,
                        default_locking_mode: &mut self.default_locking_mode,
                        writable_schema: &mut self.writable_schema,
                        working_dir: &self.working_dir,
                        busy_policy: &mut self.busy_policy,
                        rollback_count: &mut self.rollback_count,
                        deferred_fk_suspects: &mut self.deferred_fk_suspects,
                        trace_hook: &mut self.trace_hook,
                        publish_mirrors: &mut publish_fn,
                    };
                    // vdbeaux.c `sqlite3VdbeHalt`: the statement commits (xSync of the virtual
                    // tables may step nested statements) and only then stores its own row count
                    // with `sqlite3VdbeSetChanges` — a DML statement's `changes()` is its own.
                    let dml_changes = (abort_snapshot.is_dml && pending_changes.is_none())
                        .then_some(ctx.runtime.last_changes);
                    match commit_all_databases(&mut ctx) {
                        Ok(()) => {
                            if let Some(n) = dml_changes {
                                ctx.runtime.last_changes = n;
                            }
                            Ok(())
                        }
                        Err((cm_err, disp)) => {
                            // The statements `xSync` stepped stay counted; what is taken
                            // back below is the failed statement's own row count.
                            if let Some(n) = dml_changes {
                                ctx.runtime.last_changes = n;
                            }
                            let rb_res = if disp == CommitFailureDisposition::LeaveOpen {
                                rollback_all_databases(&mut ctx, false)
                            } else {
                                Ok(())
                            };
                            Err((cm_err, rb_res))
                        }
                    }
                };

                if let Err((cm_err, rb_res)) = commit_res {
                    if let Err(rb_err) = rb_res {
                        let root_err = if cm_err.code == ErrorCode::Busy {
                            rb_err
                        } else {
                            cm_err
                        };
                        self.deferred_fk_suspects.clear();
                        self.schema_changed_in_tx = false;
                        self.publish(shared);
                        return Err(self.poison_with(root_err));
                    }
                    // `sqlite3VdbeHalt`, commit failed: `p->nChange = 0` (the statement's own
                    // changes are never added to `nTotalChange`); `lastRowid` and the changes of
                    // completed trigger steps stay.
                    if abort_snapshot.is_dml {
                        sqliters_types::dtrace!(
                            "TR|stmt|halt|rc={} o=auto-rollback",
                            (cm_err.code as i32) & 0xff
                        );
                        if pending_changes.is_none() {
                            self.runtime.total_changes = self
                                .runtime
                                .total_changes
                                .saturating_sub(self.runtime.last_changes)
                                .max(abort_snapshot.rt_before.total_changes);
                        }
                    } else {
                        self.runtime.total_changes = abort_snapshot.rt_before.total_changes;
                        self.runtime.last_insert_rowid = abort_snapshot.rt_before.last_insert_rowid;
                    }
                    self.runtime.last_changes = if abort_snapshot.is_dml {
                        0
                    } else {
                        abort_snapshot.rt_before.last_changes
                    };
                    self.mutation_pipeline
                        .truncate(abort_snapshot.mutation_len_before);
                    self.deferred_fk_suspects.clear();
                    if self.schema_changed_in_tx
                        || self.schema_generation != abort_snapshot.schema_gen_before
                    {
                        self.restore_schemas_snapshot(&abort_snapshot.schemas_before);
                        self.schema_generation += 1;
                        self.v1_expire_generation += 1;
                        self.schema_changed_in_tx = false;
                    }
                    self.publish(shared);
                    return Err(cm_err);
                }

                self.schema_changed_in_tx = false;
                self.deferred_fk_suspects.clear();
                if let Some(n) = pending_changes {
                    self.set_halt_changes(n);
                }
                self.publish(shared);
                self.maybe_run_wal_autocheckpoint();
                Ok(())
            }
        }
    }

    fn with_default_exec_ctx<T>(
        &mut self,
        shared: &ConnectionShared,
        activity: ActivitySummary,
        f: impl FnOnce(&mut ExecContext<'_>) -> T,
    ) -> T {
        let mut expire_self_unused = false;
        let mut stmt_tx_unused = StmtTxTracker::default();
        self.with_exec_ctx(
            shared,
            activity,
            &mut stmt_tx_unused,
            &mut expire_self_unused,
            f,
        )
    }

    fn abort_read_io_error(
        &mut self,
        hid: HandleId,
        err: &SqliteError,
        shared: &ConnectionShared,
    ) -> SqliteError {
        // vdbeaux.c:3370–3401: SQLITE_IOERR also rolls back a read-only
        // reader's whole transaction. INTERRUPT on a reader is different.
        self.activity.remove(hid);
        let summary = self.activity.summary_excluding(hid, &self.db_set);
        let had_tx = !self.is_autocommit()
            || self.db_set.slots().iter().any(|s| s.btree.as_ref()
                .is_some_and(|bt| bt.transaction_state() == TransactionState::Write));
        let rb = self.with_default_exec_ctx(shared, summary, |ctx| rollback_all_databases(ctx, true));
        if let Err(e) = rb { return self.poison_with(e); }
        self.db_set.set_c_pragma_flags_at_prepare(0, sqliters_codegen::consts::SQLITE_DeferFKs);
        self.deferred_fk_suspects.clear();
        // main.c:1556 calls the hook before VdbeHalt enables autocommit.
        let hook_error = if had_tx { self.commit_hooks.invoke_rollback_hook().err() } else { None };
        self.explicit_tx = false;
        self.implicit_savepoint_tx = false;
        self.in_user_btree_tx = false;
        self.savepoints.clear();
        self.schema_changed_in_tx = false;
        self.mutation_pipeline.clear();
        if had_tx { self.rollback_count += 1; }
        self.publish(shared);
        hook_error.unwrap_or_else(|| err.clone())
    }

    fn abort_write_statement(
        &mut self,
        hid: HandleId,
        err: &SqliteError,
        snap: WriteAbortSnapshot,
        shared: &ConnectionShared,
    ) -> SqliteError {
        self.activity.remove(hid);
        if self.activity.leases.is_empty() {
            shared.interrupt_flag.store(false, Ordering::SeqCst);
        }
        let summary = self.activity.summary_excluding(hid, &self.db_set);
        if summary.other_active == 0 {
            // `sqlite3VdbeHalt` → `closeAllCursors`: a statement that fails gives the pages of
            // its cursors back like one that ends.
            for slot in self.db_set.slots_mut() {
                if let Some(ref mut bt) = slot.btree {
                    bt.statement_end();
                }
            }
        }

        if let Some(sim_err) = self.take_simulated_cleanup_error() {
            return self.poison_with(sim_err);
        }

        // vdbeaux.c `sqlite3VdbeHalt`, "special errors": SQLITE_IOERR and SQLITE_INTERRUPT of a
        // write statement roll the whole transaction back; SQLITE_NOMEM and SQLITE_FULL roll
        // back the statement when it has a statement journal (`p->usesStmtJournal`), else the
        // whole transaction. Every other error keeps its action (ABORT unless a constraint or
        // RAISE said FAIL / ROLLBACK); an ABORT without a statement journal rolls nothing back.
        let has_stmt_journal = snap.stmt_sp_slot.is_some_and(|sp| sp != ELIDED_STMT_SP)
            && (!self.is_autocommit() || summary.other_writers > 0);
        let effective_effect = match err.code {
            ErrorCode::IoErr | ErrorCode::Interrupt => ConflictResolutionEffect::Rollback,
            ErrorCode::NoMem | ErrorCode::Full => {
                if has_stmt_journal {
                    ConflictResolutionEffect::Abort
                } else {
                    ConflictResolutionEffect::Rollback
                }
            }
            _ => err.conflict_effect,
        };

        #[allow(unexpected_cfgs)]
        {
            #[cfg(sqliters_dtrace)]
            if snap.is_dml {
            let auto_only = self.is_autocommit() && summary.other_writers == 0;
            let o = match effective_effect {
                ConflictResolutionEffect::Rollback if self.is_autocommit() => "auto-rollback",
                ConflictResolutionEffect::Rollback => "txn-rollback",
                ConflictResolutionEffect::Fail if auto_only => "auto-commit-fail",
                ConflictResolutionEffect::Fail => "fail-keep",
                _ if auto_only => "auto-rollback",
                _ if snap.stmt_sp_slot == Some(ELIDED_STMT_SP) => "nothing",
                _ if snap.stmt_sp_slot.is_some() => "stmt-rollback",
                _ => "auto-rollback",
            };
            sqliters_types::dtrace!("TR|stmt|halt|rc={} o={}", (err.code as i32) & 0xff, o);
            }
        }
        match effective_effect {
            ConflictResolutionEffect::Rollback => {
                let was_autocommit = self.is_autocommit();
                let schema_changed =
                    self.schema_changed_in_tx || self.schema_generation != snap.schema_gen_before;
                let mut expire_self_unused = false;
                let mut stmt_tx_unused = StmtTxTracker::default();
                let rb_res = {
                    let mut publish_fn = |rt: &VmRuntimeContext, exp: bool, imp: bool, rb: u64| {
                        shared.publish_mirrors(rt, exp, imp, rb);
                    };
                    let mut ctx = ExecContext {
                        db_set: &mut self.db_set,
                        connection_encoding: &mut self.connection_encoding,
                        uri_enabled: shared.open_options.uri,
                        is_connection_readonly: shared.is_readonly,
                        runtime: &mut self.runtime,
                        datetime_schema_location: None,
                        read_bindings: None,
                        interrupt_flag: &self.active_interrupt_flag,
                        functions: &self.functions,
                        current_functions: &self.functions,
                        authorizer: &mut self.authorizer,
                        collations: &self.collations,
                        progress: &mut self.progress,
                        commit_hooks: &mut self.commit_hooks,
                        mutation_pipeline: &mut self.mutation_pipeline,
                        strict_subtype: self.strict_subtype,
                        explicit_tx: &mut self.explicit_tx,
                        implicit_savepoint_tx: &mut self.implicit_savepoint_tx,
                        in_user_btree_tx: &mut self.in_user_btree_tx,
                        savepoints: &mut self.savepoints,
                        schema_generation: &mut self.schema_generation,
                        v1_expire_generation: &mut self.v1_expire_generation,
                        expire_self_only: &mut expire_self_unused,
                        schema_changed_in_tx: &mut self.schema_changed_in_tx,
                        activity: summary,
                        stmt_tx: &mut stmt_tx_unused,
                        staged_scalar_projection: None,
                        foreign_keys: &mut self.foreign_keys,
                        recursive_triggers: &mut self.recursive_triggers,
                        legacy_alter_table: &mut self.legacy_alter_table,
                        count_changes: &mut self.count_changes,
                        wal_autocheckpoint_threshold: &mut self.wal_autocheckpoint_threshold,
                        default_locking_mode: &mut self.default_locking_mode,
                        writable_schema: &mut self.writable_schema,
                        working_dir: &self.working_dir,
                        busy_policy: &mut self.busy_policy,
                        rollback_count: &mut self.rollback_count,
                        deferred_fk_suspects: &mut self.deferred_fk_suspects,
                        trace_hook: &mut self.trace_hook,
                        publish_mirrors: &mut publish_fn,
                    };
                    rollback_all_databases(&mut ctx, false)
                };
                if let Err(rb_err) = rb_res {
                    return self.poison_with(rb_err);
                }
                self.explicit_tx = false;
                self.implicit_savepoint_tx = false;
                self.in_user_btree_tx = false;
                self.savepoints.clear();
                self.deferred_fk_suspects.clear();
                if !was_autocommit || err.conflict_effect == ConflictResolutionEffect::Rollback {
                    self.rollback_count += 1;
                }
                self.runtime.last_changes = if snap.is_dml {
                    0
                } else {
                    snap.rt_before.last_changes
                };
                // vdbeaux.c `sqlite3VdbeHalt`: `db->lastRowid` and the `nTotalChange` added by
                // completed trigger steps are not restored when a DML statement fails.
                if !snap.is_dml {
                    self.runtime.last_insert_rowid = snap.rt_before.last_insert_rowid;
                }
                if was_autocommit {
                    if !snap.is_dml {
                        self.runtime.total_changes = snap.rt_before.total_changes;
                    }
                    self.mutation_pipeline.truncate(snap.mutation_len_before);
                } else {
                    self.mutation_pipeline.clear();
                }
                if schema_changed {
                    self.schema_changed_in_tx = false;
                    self.restore_schemas_snapshot(&snap.schemas_before);
                    for slot in self.db_set.slots_mut() {
                        if let Some(ref mut bt) = slot.btree
                            && let Ok(s) = Schema::load_for_schema(bt, Some(&slot.name))
                        {
                            slot.schema = s;
                        }
                    }
                    self.db_set.rebind_all_collations(&self.collations);
                    let _ = self.db_set.reconcile_temp_triggers();
                    self.schema_generation += 1;
                    self.v1_expire_generation += 1;
                }
                self.publish(shared);
                if let Err(hk_err) = self.commit_hooks.invoke_rollback_hook() {
                    return hk_err;
                }
                err.clone()
            }

            ConflictResolutionEffect::Fail => {
                let mut committed_autocommit = false;
                if !self.is_autocommit() || summary.other_writers > 0 {
                    if let Some(sp_slot) = snap.stmt_sp_slot
                        && sp_slot != ELIDED_STMT_SP
                    {
                        for &inst in &snap.touched_write_instances {
                            if let Some(slot) = self.db_set.slot_by_instance_mut(inst)
                                && let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Write
                                && let Err(sp_err) = bt.pager_mut().release_subsavepoint(sp_slot)
                            {
                                return self.poison_with(sp_err);
                            }
                        }
                        if self.db_set.vtab_registry().has_any_in_tx()
                            && let Err(sp_err) =
                                self.with_default_exec_ctx(shared, summary, |ctx| {
                                    crate::vtab::vtab_release_all(ctx, sp_slot)
                                })
                        {
                            return self.poison_with(sp_err);
                        }
                    }
                    if summary.other_writers == 0 && summary.other_readers == 0 {
                        for slot in self.db_set.slots_mut() {
                            if let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Write
                                && let Err(sp_err) = bt.spill_if_over_cache_size()
                            {
                                return self.poison_with(sp_err);
                            }
                        }
                    }
                } else if self.db_set.any_in_transaction() {
                    let mut expire_self_unused = false;
                    let mut stmt_tx_unused = StmtTxTracker::default();
                    let commit_res = {
                        let mut publish_fn =
                            |rt: &VmRuntimeContext, exp: bool, imp: bool, rb: u64| {
                                shared.publish_mirrors(rt, exp, imp, rb);
                            };
                        let mut ctx = ExecContext {
                            db_set: &mut self.db_set,
                            connection_encoding: &mut self.connection_encoding,
                            uri_enabled: shared.open_options.uri,
                            is_connection_readonly: shared.is_readonly,
                            runtime: &mut self.runtime,
                            datetime_schema_location: None,
                            read_bindings: None,
                            interrupt_flag: &self.active_interrupt_flag,
                            functions: &self.functions,
                            current_functions: &self.functions,
                            authorizer: &mut self.authorizer,
                            collations: &self.collations,
                            progress: &mut self.progress,
                            commit_hooks: &mut self.commit_hooks,
                            mutation_pipeline: &mut self.mutation_pipeline,
                            strict_subtype: self.strict_subtype,
                            explicit_tx: &mut self.explicit_tx,
                            implicit_savepoint_tx: &mut self.implicit_savepoint_tx,
                            in_user_btree_tx: &mut self.in_user_btree_tx,
                            savepoints: &mut self.savepoints,
                            schema_generation: &mut self.schema_generation,
                            v1_expire_generation: &mut self.v1_expire_generation,
                            expire_self_only: &mut expire_self_unused,
                            schema_changed_in_tx: &mut self.schema_changed_in_tx,
                            activity: summary,
                            stmt_tx: &mut stmt_tx_unused,
                            staged_scalar_projection: None,
                            foreign_keys: &mut self.foreign_keys,
                            recursive_triggers: &mut self.recursive_triggers,
                            legacy_alter_table: &mut self.legacy_alter_table,
                            count_changes: &mut self.count_changes,
                            wal_autocheckpoint_threshold: &mut self.wal_autocheckpoint_threshold,
                            default_locking_mode: &mut self.default_locking_mode,
                            writable_schema: &mut self.writable_schema,
                            working_dir: &self.working_dir,
                            busy_policy: &mut self.busy_policy,
                            rollback_count: &mut self.rollback_count,
                            deferred_fk_suspects: &mut self.deferred_fk_suspects,
                            trace_hook: &mut self.trace_hook,
                            publish_mirrors: &mut publish_fn,
                        };
                        let dml_changes = snap.is_dml.then_some(ctx.runtime.last_changes);
                        match commit_all_databases(&mut ctx) {
                            Ok(()) => {
                                if let Some(n) = dml_changes {
                                    ctx.runtime.last_changes = n;
                                }
                                Ok(())
                            }
                            Err((cm_err, disp)) => {
                                if let Some(n) = dml_changes {
                                    ctx.runtime.last_changes = n;
                                }
                                let rb_res = if disp == CommitFailureDisposition::LeaveOpen {
                                    rollback_all_databases(&mut ctx, false)
                                } else {
                                    Ok(())
                                };
                                Err((cm_err, rb_res))
                            }
                        }
                    };
                    if let Err((cm_err, rb_res)) = commit_res {
                        if let Err(rb_err) = rb_res {
                            let root_err = if cm_err.code == ErrorCode::Busy {
                                rb_err
                            } else {
                                cm_err
                            };
                            self.deferred_fk_suspects.clear();
                            self.schema_changed_in_tx = false;
                            self.publish(shared);
                            return self.poison_with(root_err);
                        }
                        if snap.is_dml {
                            self.runtime.total_changes = self
                                .runtime
                                .total_changes
                                .saturating_sub(self.runtime.last_changes)
                                .max(snap.rt_before.total_changes);
                        } else {
                            self.runtime.total_changes = snap.rt_before.total_changes;
                            self.runtime.last_insert_rowid = snap.rt_before.last_insert_rowid;
                        }
                        self.runtime.last_changes = if snap.is_dml {
                            0
                        } else {
                            snap.rt_before.last_changes
                        };
                        self.mutation_pipeline.truncate(snap.mutation_len_before);
                        self.deferred_fk_suspects.clear();
                        if self.schema_changed_in_tx
                            || self.schema_generation != snap.schema_gen_before
                        {
                            self.restore_schemas_snapshot(&snap.schemas_before);
                            self.schema_generation += 1;
                            self.v1_expire_generation += 1;
                            self.schema_changed_in_tx = false;
                        }
                        self.publish(shared);
                        if cm_err.code == ErrorCode::Constraint {
                            // sqlite3VdbeCheckFkDeferred: sqlite3VdbeError(p, "FOREIGN KEY
                            // constraint failed") replaces the message
                            return cm_err;
                        }
                        // sqlite3VdbeHalt: "p->rc = rc;" after vdbeCommit failed — the code is
                        // the commit's, the message (p->zErrMsg) stays the OR FAIL error's
                        let mut e = cm_err;
                        e.message = err.message.clone();
                        return e;
                    }
                    self.schema_changed_in_tx = false;
                    self.deferred_fk_suspects.clear();
                    committed_autocommit = true;
                }
                self.publish(shared);
                if committed_autocommit {
                    self.maybe_run_wal_autocheckpoint();
                }
                err.clone()
            }

            ConflictResolutionEffect::Abort => {
                let stmt_changed_schema = self.schema_generation != snap.schema_gen_before;
                self.runtime.last_changes = if snap.is_dml {
                    0
                } else {
                    snap.rt_before.last_changes
                };
                if !snap.is_dml {
                    self.runtime.total_changes = snap.rt_before.total_changes;
                    self.runtime.last_insert_rowid = snap.rt_before.last_insert_rowid;
                }
                self.mutation_pipeline.truncate(snap.mutation_len_before);
                if snap.stmt_sp_slot != Some(ELIDED_STMT_SP) {
                    // (`vdbeCloseStatement` restores `nDeferredCons` only when it rolls the
                    // statement back.)
                    self.deferred_fk_suspects = snap.fk_before;
                }

                if let Some(sp_slot) = snap.stmt_sp_slot {
                    // Inside `BEGIN` / `SAVEPOINT` (or concurrent writer): roll back ONLY this
                    // statement's subsavepoint on databases written by this statement!
                    for &inst in &snap.touched_write_instances {
                        if let Some(slot) = self.db_set.slot_by_instance_mut(inst)
                            && let Some(ref mut bt) = slot.btree
                        {
                            let _ = bt.trip_cursors(
                                extended::SQLITE_ABORT_ROLLBACK,
                                !stmt_changed_schema,
                            );
                            if sp_slot != ELIDED_STMT_SP
                                && bt.transaction_state() == TransactionState::Write
                            {
                                if let Err(rb_err) =
                                    bt.rollback_to_subsavepoint(sp_slot)
                                {
                                    return self.poison_with(rb_err);
                                }
                                if let Err(rel_err) = bt.pager_mut().release_subsavepoint(sp_slot) {
                                    return self.poison_with(rel_err);
                                }
                            }
                        }
                    }
                    if sp_slot != ELIDED_STMT_SP && self.db_set.vtab_registry().has_any_in_tx() {
                        self.with_default_exec_ctx(shared, summary, |ctx| {
                            let _ = crate::vtab::vtab_rollback_to_all(ctx, sp_slot);
                            let _ = crate::vtab::vtab_release_all(ctx, sp_slot);
                        });
                    }
                    if stmt_changed_schema {
                        self.restore_schemas_snapshot(&snap.schemas_before);
                        self.schema_generation += 1;
                        self.v1_expire_generation = snap.v1_expire_gen_before + 1;
                    }
                    self.schema_changed_in_tx = snap.schema_changed_before;
                } else {
                    // Autocommit statement abort: roll back write DBs and end reads started here!
                    self.with_default_exec_ctx(shared, summary, |ctx| {
                        crate::vtab::vtab_rollback_all(ctx)
                    });
                    let write_only = !stmt_changed_schema && !self.schema_changed_in_tx;
                    for &inst in &snap.touched_write_instances {
                        if let Some(db_id) = self.db_set.find_db_id_by_instance(inst) {
                            let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
                            let retain_read =
                                ((summary.other_read_db_mask & bit) != 0) && write_only;
                            if let Some(slot) = self.db_set.slot_mut(db_id)
                                && let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Write
                                && let Err(rb_err) = bt.rollback_with_trip(
                                    extended::SQLITE_ABORT_ROLLBACK,
                                    write_only,
                                    retain_read,
                                )
                            {
                                return self.poison_with(rb_err);
                            }
                        }
                    }
                    let active_mask = summary.other_read_db_mask | summary.other_write_db_mask;
                    for &inst in &snap.started_read_instances {
                        if let Some(db_id) = self.db_set.find_db_id_by_instance(inst) {
                            let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
                            if (active_mask & bit) == 0
                                && let Some(slot) = self.db_set.slot_mut(db_id)
                                && let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Read
                                && let Err(end_err) = bt.end_read_if_unused()
                            {
                                return self.poison_with(end_err);
                            }
                        }
                    }
                    if stmt_changed_schema || self.schema_changed_in_tx {
                        // sqlite3RollbackAll(): schemaChange -> all schemas are reset
                        self.db_set.c_reset_all_schemas();
                        self.db_set.c_note_explicit_ddl_rollback();
                        self.restore_schemas_snapshot(&snap.schemas_before);
                        self.schema_generation += 1;
                        self.v1_expire_generation += 1;
                        self.schema_changed_in_tx = false;
                    }
                }
                if std::mem::take(&mut self.db_set.c_schema_load_failed) {
                    // (see `DatabaseSet::c_schema_load_failed`): every schema is read again
                    // by the next statement.
                    for slot in self.db_set.slots_mut() {
                        if slot.btree.is_some() {
                            slot.schema = Schema::default();
                        }
                    }
                    self.db_set.sync_temp_trigger_bindings_from_schema();
                    self.schema_generation += 1;
                }
                self.publish(shared);
                err.clone()
            }
        }
    }

    fn machine_activity_finish(
        no_lock: bool,
        aborted: bool,
        lease_cursors: Vec<(SchemaInstanceId, CursorId)>,
        read_instances: SmallInstVec,
    ) -> ActivityFinish {
        if no_lock {
            debug_assert!(lease_cursors.is_empty() && read_instances.is_empty());
            ActivityFinish::NoLock
        } else if aborted {
            ActivityFinish::ReadAborted { lease_cursors, read_instances }
        } else {
            ActivityFinish::ReadDone { lease_cursors, read_instances }
        }
    }

    fn finish_running_exec(
        &mut self,
        hid: HandleId,
        running: RunningExec,
        shared: &ConnectionShared,
    ) -> Result<()> {
        match running {
            RunningExec::Vdbe {
                mut vm,
                read_instances,
                ..
            } => {
                vm.close_cursors(&mut self.db_set);
                self.finish_activity(
                    hid,
                    ActivityFinish::ReadDone {
                        lease_cursors: Vec::new(),
                        read_instances,
                    },
                    shared,
                )
            }
            RunningExec::Machine {
                mut vm,
                no_lock,
                lease_cursors,
                read_instances,
                ..
            } => {
                vdbe_host::halt(self, &mut vm);
                self.finish_activity(
                    hid,
                    Self::machine_activity_finish(no_lock, false, lease_cursors, read_instances),
                    shared,
                )
            }
            RunningExec::PointSelectRowYielded { read_instances } => self.finish_activity(
                hid,
                ActivityFinish::ReadDone {
                    lease_cursors: Vec::new(),
                    read_instances,
                },
                shared,
            ),
            RunningExec::EngineRows { rows, lease_cursors, read_instances, .. } => {
                drop(rows);
                self.finish_activity(
                    hid,
                    ActivityFinish::ReadDone { lease_cursors, read_instances },
                    shared,
                )
            }
            RunningExec::MaterializedRead {
                lease_cursors,
                read_instances,
                ..
            }
            | RunningExec::FastSingleTextArena {
                lease_cursors,
                read_instances,
                ..
            } => self.finish_activity(
                hid,
                ActivityFinish::ReadDone {
                    lease_cursors,
                    read_instances,
                },
                shared,
            ),
            RunningExec::MaterializedNoLock { explain, .. } => match explain {
                Some(prog) => self.finish_explain(hid, &prog, shared),
                None => self.finish_activity(hid, ActivityFinish::NoLock, shared),
            },
            RunningExec::ReturningWrite { abort_snapshot, pending_changes, .. } => self.finish_activity(
                hid,
                ActivityFinish::WriteCompleted { abort_snapshot, pending_changes },
                shared,
            ),
            RunningExec::ParkedReturningWrite(mut state) => {
                let summary = self.activity.summary_excluding(hid, &self.db_set);
                let pending_changes = state.vm.prog.change_cnt_on.then_some(state.vm.n_change);
                let mut stmt_tx = state.returning_tail_tracker();
                let mut expire_self_only = false;
                self.with_exec_ctx(shared, summary, &mut stmt_tx, &mut expire_self_only, |ctx| {
                    vdbe_host::halt_parked_write(ctx, &mut state.vm);
                });
                self.finish_activity(
                    hid,
                    ActivityFinish::WriteCompleted { abort_snapshot: state.abort_snapshot, pending_changes },
                    shared,
                )
            }
            RunningExec::IncrementalVacuum { abort_snapshot, .. } => self.finish_activity(
                hid,
                ActivityFinish::WriteCompleted {
                    abort_snapshot,
                    pending_changes: None,
                },
                shared,
            ),
            RunningExec::PendingCommit { last_busy, .. } => {
                let _ = self.finish_activity(hid, ActivityFinish::PendingCommitAborted, shared);
                Err(last_busy)
            }
            RunningExec::MachineControl { mut vm, last_busy } => {
                let summary = self.activity.summary_excluding(hid, &self.db_set);
                self.with_default_exec_ctx(shared, summary, |ctx| vdbe_host::halt_control(ctx, &mut vm));
                let _ = self.finish_activity(hid, ActivityFinish::PendingCommitAborted, shared);
                Err(last_busy)
            }
        }
    }

    fn process_pending_drops(&mut self, items: Vec<PendingDrop>, shared: &ConnectionShared) {
        for item in items {
            match item {
                PendingDrop::Statement { handle_id, running } => {
                    if let Some(run) = running {
                        let _ = self.finish_running_exec(handle_id, *run, shared);
                    }
                    self.open_handles.remove(&handle_id);
                    self.db_set.vtab_registry_mut().release_stmt(handle_id.0);
                }
                PendingDrop::Blob {
                    handle_id,
                    schema_instance_id,
                    writable,
                } => {
                    let _ = self.close_blob_handle(handle_id, schema_instance_id, writable, shared);
                }
                PendingDrop::BackupDestination {
                    handle_id,
                    dst_instance_id,
                    in_write_tx,
                    active_lease,
                } => {
                    if let Some(slot) = self.db_set.slot_by_instance_mut(dst_instance_id) {
                        slot.active_backups = slot.active_backups.saturating_sub(1);
                        if in_write_tx && let Some(ref mut bt) = slot.btree {
                            bt.pager_mut().backup_reset_raw_staging();
                            if bt.transaction_state() == TransactionState::Write {
                                let _ = bt.rollback_with_trip(
                                    extended::SQLITE_ABORT_ROLLBACK,
                                    false,
                                    false,
                                );
                            }
                        }
                    }
                    if active_lease {
                        self.activity.remove(handle_id);
                    }
                    self.open_handles.remove(&handle_id);
                }
                PendingDrop::BackupSource {
                    src_instance_id,
                    tracker,
                } => {
                    if let Some(slot) = self.db_set.slot_by_instance_mut(src_instance_id) {
                        slot.active_backups = slot.active_backups.saturating_sub(1);
                        slot.detach_backup_tracker(&tracker);
                    }
                }
                PendingDrop::TestBlob {
                    handle_id,
                    lease_cursor,
                    writable,
                } => {
                    let main_inst = self.db_set.main_slot().schema_instance_id;
                    if writable {
                        let dummy_snap = WriteAbortSnapshot {
                            stmt_sp_slot: None,
                            touched_write_instances: SmallInstVec::single(main_inst),
                            started_read_instances: SmallInstVec::new(),
                            fk_before: self.deferred_fk_suspects.clone(),
                            rt_before: self.runtime,
                            is_dml: false,
                            mutation_len_before: self.mutation_pipeline.len(),
                            schemas_before: self.snapshot_open_schemas(),
                            schema_gen_before: self.schema_generation,
                            v1_expire_gen_before: self.v1_expire_generation,
                            schema_changed_before: self.schema_changed_in_tx,
                        };
                        let _ = self.finish_activity(
                            handle_id,
                            ActivityFinish::WriteCompleted {
                                abort_snapshot: dummy_snap,
                                pending_changes: None,
                            },
                            shared,
                        );
                    } else {
                        let read_insts = match lease_cursor {
                            Some((inst, _)) => SmallInstVec::single(inst),
                            None => SmallInstVec::single(main_inst),
                        };
                        let cursors = lease_cursor.into_iter().collect();
                        let _ = self.finish_activity(
                            handle_id,
                            ActivityFinish::ReadDone {
                                lease_cursors: cursors,
                                read_instances: read_insts,
                            },
                            shared,
                        );
                    }
                    self.open_handles.remove(&handle_id);
                }
            }
        }
        if std::mem::replace(&mut self.panic_on_next_pending_drop, false) {
            panic!("simulated panic during process_pending_drops");
        }
    }
}

/// SQLite database connection facade (`sqlite3*` in `sqlite.h.in`).
///
/// Wraps a thread-safe `Arc<ConnectionShared>` (`Connection: Send + Sync`) while [`Statement`]s
/// borrow no `'conn` lifetime and coordinate access through the connection entry gate.
pub struct Connection {
    shared: Arc<ConnectionShared>,
}

impl fmt::Debug for Connection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Connection")
            .field("conn_id", &self.shared.conn_id)
            .field("database_kind", &self.shared.database_kind)
            .field("db_path", &self.shared.db_path)
            .field("is_readonly", &self.shared.is_readonly)
            .finish()
    }
}

impl Connection {
    /// Check which VFS a file URI selects before the Tcl fixture resolves its working directory.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn uri_uses_memdb(uri: &str) -> bool {
        parse_sqlite_uri(uri, true, false, true, None).is_ok_and(|target| target.sqlite_memdb)
    }

    /// Resolve the URI override before a fixture selects a VFS from its registry.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn uri_selected_vfs_name(uri: &str) -> Option<String> {
        engine::uri_selected_vfs_name(uri)
    }

    /// Opens or creates a SQLite Format 3 database (`":memory:"` -> [`DatabaseKind::Memory`],
    /// `""` -> isolated [`DatabaseKind::PrivateTemporary`], named path -> [`DatabaseKind::NamedDisk`]).
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_with_options(
            path,
            OpenFlags::READWRITE | OpenFlags::CREATE,
            ConnectionOpenOptions::default(),
        )
    }

    /// Opens an isolated in-memory database (`":memory:"`, [`DatabaseKind::Memory`]).
    pub fn open_in_memory() -> Result<Self> {
        Self::open_in_memory_with_options(ConnectionOpenOptions::default())
    }

    /// Opens an isolated in-memory database with explicit [`ConnectionOpenOptions`].
    pub fn open_in_memory_with_options(options: ConnectionOpenOptions) -> Result<Self> {
        let pager_opts = options.to_pager_options(DatabaseKind::Memory);
        let mem_vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::with_lock_geometry(options.lock_geometry));
        let disk_vfs: Arc<dyn Vfs> = Arc::new(OsVfs::with_lock_geometry(options.lock_geometry));
        let btree = Btree::open_with_options(
            mem_vfs,
            Some(Path::new(":memory:")),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY,
            pager_opts,
        )?;
        Self::from_btree_with_disk_vfs(btree, disk_vfs, options, false)
    }

    /// Opens an isolated private temporary database (`""`, [`DatabaseKind::PrivateTemporary`]).
    pub fn open_private_temporary() -> Result<Self> {
        Self::open_private_temporary_with_options(ConnectionOpenOptions::default())
    }

    /// Opens an isolated private temporary database (`""`) with explicit [`ConnectionOpenOptions`].
    pub fn open_private_temporary_with_options(options: ConnectionOpenOptions) -> Result<Self> {
        let pager_opts = options.to_pager_options(DatabaseKind::PrivateTemporary);
        let disk_vfs: Arc<dyn Vfs> = Arc::new(OsVfs::with_lock_geometry(options.lock_geometry));
        let btree = Btree::open_private_temporary(Arc::clone(&disk_vfs), pager_opts)?;
        Self::from_btree_with_disk_vfs(btree, disk_vfs, options, false)
    }

    /// Opens a database with explicit [`OpenFlags`] (e.g., `OpenFlags::READONLY`).
    pub fn open_with_flags(path: impl AsRef<Path>, flags: OpenFlags) -> Result<Self> {
        Self::open_with_options(path, flags, ConnectionOpenOptions::default())
    }

    /// Opens an existing disk database without OS file locking or `-shm`
    /// creation. Existing `-wal` frames are read into a private heap-backed index.
    pub fn open_immutable(path: impl AsRef<Path>) -> Result<Self> {
        Self::open_immutable_with_options(path, ConnectionOpenOptions::default())
    }

    /// Opens an existing disk database in read-only `immutable` mode with explicit
    /// [`ConnectionOpenOptions`].
    pub fn open_immutable_with_options(
        path: impl AsRef<Path>,
        options: ConnectionOpenOptions,
    ) -> Result<Self> {
        let p = path.as_ref();
        let disk_vfs: Arc<dyn Vfs> = Arc::new(OsVfs::with_lock_geometry(options.lock_geometry));
        let mut pager_opts = options.to_pager_options(DatabaseKind::NamedDisk);
        pager_opts.immutable = true;
        let btree = Btree::open_with_options(
            Arc::clone(&disk_vfs),
            Some(p),
            OpenFlags::READONLY,
            pager_opts,
        )?;
        Self::from_btree_with_disk_vfs(btree, disk_vfs, options, false)
    }

    /// Opens a database with explicit [`OpenFlags`] and [`ConnectionOpenOptions`].
    pub fn open_with_options(
        path: impl AsRef<Path>,
        flags: OpenFlags,
        options: ConnectionOpenOptions,
    ) -> Result<Self> {
        let p = path.as_ref();
        let uri_enabled = flags.contains(OpenFlags::URI) || options.uri;
        let mut effective_options = options;
        if flags.contains(OpenFlags::URI) {
            effective_options.uri = true;
        }
        let disk_vfs: Arc<dyn Vfs> = Arc::new(OsVfs::with_lock_geometry(options.lock_geometry));

        if uri_enabled
            && let Some(s) = p.to_str()
            && s.starts_with("file:")
        {
            let parsed = parse_sqlite_uri(
                s,
                true,
                flags.contains(OpenFlags::READONLY),
                flags.contains(OpenFlags::CREATE),
                None,
            )?;
            if parsed.is_memory {
                let pager_opts = effective_options.to_pager_options(DatabaseKind::Memory);
                let mem_vfs: Arc<dyn Vfs> =
                    Arc::new(MemoryVfs::with_lock_geometry(options.lock_geometry));
                let btree = Btree::open_with_options(
                    mem_vfs,
                    Some(Path::new(":memory:")),
                    OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY,
                    pager_opts,
                )?;
                return Self::from_btree_with_disk_vfs(
                    btree,
                    disk_vfs,
                    effective_options,
                    parsed.enable_8_3_names,
                );
            }
            if parsed.is_private_temp {
                if parsed.readonly && !parsed.create_if_missing {
                    return Err(SqliteError::new(
                        ErrorCode::CantOpen,
                        format!("unable to open database: {s}"),
                    ));
                }
                let pager_opts = effective_options.to_pager_options(DatabaseKind::PrivateTemporary);
                let btree = Btree::open_private_temporary(Arc::clone(&disk_vfs), pager_opts)?;
                return Self::from_btree_with_disk_vfs(
                    btree,
                    disk_vfs,
                    effective_options,
                    parsed.enable_8_3_names,
                );
            }
            let effective_flags = if parsed.readonly {
                OpenFlags::READONLY
            } else if parsed.create_if_missing {
                OpenFlags::READWRITE | OpenFlags::CREATE
            } else {
                OpenFlags::READWRITE
            };
            let btree = parsed.open_named_btree(
                parsed.named_vfs(&disk_vfs),
                Path::new(&parsed.path),
                effective_flags,
                effective_options.to_pager_options(DatabaseKind::NamedDisk),
            )?;
            return Self::from_btree_with_disk_vfs(
                btree,
                disk_vfs,
                effective_options,
                parsed.enable_8_3_names,
            );
        }

        if p == Path::new(":memory:") || flags.contains(OpenFlags::MEMORY) {
            let mem_vfs: Arc<dyn Vfs> =
                Arc::new(MemoryVfs::with_lock_geometry(options.lock_geometry));
            let pager_opts = effective_options.to_pager_options(DatabaseKind::Memory);
            let btree = Btree::open_with_options(
                mem_vfs,
                Some(p),
                OpenFlags(flags.0 & !OpenFlags::URI.0) | OpenFlags::MEMORY,
                pager_opts,
            )?;
            return Self::from_btree_with_disk_vfs(btree, disk_vfs, effective_options, false);
        }

        Self::open_with_vfs_and_options(disk_vfs, Some(p), flags, effective_options)
    }

    /// Opens a database backed by a custom [`Vfs`].
    pub fn open_with_vfs(vfs: Arc<dyn Vfs>, path: Option<&Path>, flags: OpenFlags) -> Result<Self> {
        let options = ConnectionOpenOptions {
            lock_geometry: vfs.lock_geometry(),
            uri: flags.contains(OpenFlags::URI),
            ..ConnectionOpenOptions::default()
        };
        Self::open_with_vfs_and_options(vfs, path, flags, options)
    }

    /// Opens a database backed by a custom [`Vfs`] and [`ConnectionOpenOptions`].
    pub fn open_with_vfs_and_options(
        vfs: Arc<dyn Vfs>,
        path: Option<&Path>,
        flags: OpenFlags,
        options: ConnectionOpenOptions,
    ) -> Result<Self> {
        let mut effective_options = options;
        if flags.contains(OpenFlags::URI) {
            effective_options.uri = true;
        }
        if effective_options.uri
            && let Some(p) = path
            && let Some(s) = p.to_str()
            && s.starts_with("file:")
        {
            let parsed = parse_sqlite_uri(
                s,
                true,
                flags.contains(OpenFlags::READONLY),
                flags.contains(OpenFlags::CREATE),
                Some(vfs.name()),
            )?;
            if parsed.is_memory {
                let pager_opts = effective_options.to_pager_options(DatabaseKind::Memory);
                let mem_vfs: Arc<dyn Vfs> = Arc::new(MemoryVfs::with_lock_geometry(
                    effective_options.lock_geometry,
                ));
                let btree = Btree::open_with_options(
                    mem_vfs,
                    Some(Path::new(":memory:")),
                    OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY,
                    pager_opts,
                )?;
                return Self::from_btree_with_disk_vfs(
                    btree,
                    vfs,
                    effective_options,
                    parsed.enable_8_3_names,
                );
            }
            if parsed.is_private_temp {
                if parsed.readonly && !parsed.create_if_missing {
                    return Err(SqliteError::new(
                        ErrorCode::CantOpen,
                        format!("unable to open database: {s}"),
                    ));
                }
                let pager_opts = effective_options.to_pager_options(DatabaseKind::PrivateTemporary);
                let btree = Btree::open_private_temporary(Arc::clone(&vfs), pager_opts)?;
                return Self::from_btree_with_disk_vfs(
                    btree,
                    vfs,
                    effective_options,
                    parsed.enable_8_3_names,
                );
            }
            let effective_flags = if parsed.readonly {
                OpenFlags::READONLY
            } else if parsed.create_if_missing {
                OpenFlags::READWRITE | OpenFlags::CREATE
            } else {
                OpenFlags::READWRITE
            };
            let btree = parsed.open_named_btree(
                parsed.named_vfs(&vfs),
                Path::new(&parsed.path),
                effective_flags,
                effective_options.to_pager_options(DatabaseKind::NamedDisk),
            )?;
            return Self::from_btree_with_disk_vfs(
                btree,
                vfs,
                effective_options,
                parsed.enable_8_3_names,
            );
        }

        let inferred_kind = if flags.contains(OpenFlags::MEMORY) {
            DatabaseKind::Memory
        } else {
            match path {
                None => DatabaseKind::PrivateTemporary,
                Some(p) if p.as_os_str().is_empty() => DatabaseKind::PrivateTemporary,
                Some(p) if p == Path::new(":memory:") => DatabaseKind::Memory,
                Some(_) => DatabaseKind::NamedDisk,
            }
        };
        let pager_opts = effective_options.to_pager_options(inferred_kind);
        let (main_vfs, disk_vfs): (Arc<dyn Vfs>, Arc<dyn Vfs>) =
            if inferred_kind == DatabaseKind::Memory {
                let mem_vfs: Arc<dyn Vfs> = if vfs.name() == "memdb" {
                    Arc::clone(&vfs)
                } else {
                    Arc::new(MemoryVfs::with_lock_geometry(
                        effective_options.lock_geometry,
                    ))
                };
                let d_vfs: Arc<dyn Vfs> = if vfs.name() == "memdb" {
                    Arc::new(OsVfs::with_lock_geometry(effective_options.lock_geometry))
                } else {
                    vfs
                };
                (mem_vfs, d_vfs)
            } else {
                (Arc::clone(&vfs), vfs)
            };
        let btree = if inferred_kind == DatabaseKind::PrivateTemporary
            && !flags.contains(OpenFlags::TEMP_DB)
        {
            Btree::open_private_temporary(main_vfs, pager_opts)?
        } else {
            let effective_flags = if inferred_kind == DatabaseKind::Memory {
                OpenFlags((flags.0 & !OpenFlags::URI.0) | OpenFlags::MEMORY.0)
            } else {
                OpenFlags(flags.0 & !OpenFlags::URI.0)
            };
            Btree::open_with_options(main_vfs, path, effective_flags, pager_opts)?
        };
        Self::from_btree_with_disk_vfs(btree, disk_vfs, effective_options, false)
    }

    fn from_btree_with_disk_vfs(
        mut btree: Btree,
        disk_vfs: Arc<dyn Vfs>,
        open_options: ConnectionOpenOptions,
        main_enable_8_3_names: bool,
    ) -> Result<Self> {
        let interrupt_flag = Arc::new(AtomicBool::new(false));
        btree.set_interrupt_flag(Some(Arc::clone(&interrupt_flag)));

        let db_path = btree.pager().db_path().map(Path::to_path_buf);
        let database_kind = btree.pager().db_kind();
        let is_readonly = btree.pager().is_readonly();
        let connection_encoding = btree.encoding();
        let temp_store = if open_options.temp_store_memory {
            TempStoreMode::Memory
        } else {
            TempStoreMode::Default
        };
        let db_set = DatabaseSet::new(
            btree,
            Schema::default(),
            disk_vfs,
            open_options.default_page_size,
            open_options.lock_geometry,
            temp_store,
            main_enable_8_3_names,
            Arc::clone(&interrupt_flag),
        );

        let fts5_aux = db_set.vtab_registry().fts5_aux_registry();
        let mut functions = FunctionRegistry::default();
        register_builtin_extension_functions(&mut functions, fts5_aux);
        functions.mark_builtin_init_complete();

        let inner = ConnectionInner {
            db_set,
            connection_encoding,
            enc_scalar_slots: HashMap::new(),
            state: ConnectionState::Open,
            next_handle_id: 1,
            open_handles: BTreeMap::new(),
            activity: ActivityTracker::new(),
            savepoints: Vec::new(),
            runtime: VmRuntimeContext::default(),
            active_interrupt_flag: Arc::clone(&interrupt_flag),
            functions,
            collations: CollationRegistry::default(),
            progress: ProgressTracker::default(),
            commit_hooks: CommitCoordinatorHooks::default(),
            mutation_pipeline: MutationPipeline::default(),
            authorizer: AuthorizerSlot::default(),
            trace_hook: None,
            strict_subtype: true,
            explicit_tx: false,
            implicit_savepoint_tx: false,
            in_user_btree_tx: false,
            schema_changed_in_tx: false,
            foreign_keys: false,
            recursive_triggers: false,
            legacy_alter_table: false,
            count_changes: false,
            wal_autocheckpoint_threshold: SQLITE_DEFAULT_WAL_AUTOCHECKPOINT,
            c_error_byte_offset: -1,
            #[cfg(feature = "test-diagnostics")]
            c_test_optimization_disable_mask: 0,
            c_retained_error_message: None,
            c_connection_diagnostic_code: ErrorCode::Ok,
            c_flag_pragma_expire_seq: None,
            c_function_expire_seq: None,
            c_builtin_collation_expire_seq: None,
            default_locking_mode: LockingMode::Normal,
            writable_schema: false,
            working_dir: None,
            busy_policy: BusyPolicy::default(),
            rollback_count: 0,
            deferred_fk_suspects: engine::FkSuspects::default(),
            schema_generation: 0,
            v1_expire_generation: 0,
            advisory_expire_generation: 0,
            simulated_cleanup_io_error: None,
            panic_on_next_pending_drop: false,
            cached_lit_insert: None,
            lit_insert_neg_table: None,
            lit_insert_params: Vec::new(),
            lit_insert_shapes: Vec::new(),
            lit_insert_scratch: sqliters_vdbe::VdbeWriteScratch::default(),
        };

        let shared = Arc::new(ConnectionShared {
            conn_id: NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed),
            db_path,
            database_kind,
            is_readonly,
            open_options,
            interrupt_flag,
            has_external_interrupt: AtomicBool::new(false),
            gate_busy: AtomicBool::new(false),
            gate_waiters: AtomicU32::new(0),
            conn_state: AtomicU8::new(CONN_STATE_OPEN),
            has_pending_drops: AtomicBool::new(false),
            mirror_count_changes: AtomicBool::new(false),
            mirror_last_insert_rowid: AtomicI64::new(0),
            mirror_changes: AtomicU64::new(0),
            mirror_total_changes: AtomicU64::new(0),
            mirror_autocommit: AtomicBool::new(true),
            mirror_rollback_count: AtomicU64::new(0),
            mirror_attached_limit: AtomicUsize::new(SQLITE_MAX_ATTACHED),
            mirror_length_limit: std::sync::atomic::AtomicI32::new(SQLITE_MAX_LENGTH as i32),
            mirror_error_offset: std::sync::atomic::AtomicI64::new(-1),
            collation_needed: std::sync::Mutex::new(None),
            mirror_binding_settings: AtomicU64::new(inner.binding_settings().packed()),
            pending_drops: Mutex::new(Vec::new()),
            inner: Mutex::new(inner),
        });

        Ok(Self { shared })
    }

    /// Consumes this [`Connection`] facade and attempts to close the underlying database
    /// (`sqlite3_close`).
    ///
    /// If any prepared [`Statement`] or open handle remains unfinalized (or if the connection gate
    /// is busy / reentered), returns `Err(CloseError { connection: self, error })` with `self`
    /// completely intact and usable.
    pub fn try_close(self) -> std::result::Result<(), CloseError<Self>> {
        let shared = Arc::clone(&self.shared);
        let mut session = match shared.enter() {
            Ok(s) => s,
            Err(error) => {
                return Err(CloseError {
                    connection: self,
                    error,
                });
            }
        };

        let inner = session.inner_mut();
        if matches!(inner.state, ConnectionState::Closed) {
            drop(session);
            return Ok(());
        }

        // `connectionIsBusy()` (`main.c`): an unfinalized statement, or a database of this
        // connection that is the SOURCE of an unfinished backup (`sqlite3BtreeIsInBackup`), makes
        // `sqlite3_close` fail with SQLITE_BUSY. (A backup's destination is in `open_handles`.)
        if !inner.open_handles.is_empty()
            || inner.db_set.slots().iter().any(|s| s.active_backups > 0)
        {
            drop(session);
            return Err(CloseError {
                connection: self,
                error: SqliteError::new(
                    ErrorCode::Busy,
                    "unable to close due to unfinalized statements or unfinished backups",
                ),
            });
        }

        inner.state = ConnectionState::Closing;
        let mut notify_rollback = !inner.is_autocommit();
        let mut any_in_tx = false;
        for slot in inner.db_set.slots_mut().iter_mut().rev() {
            if let Some(ref mut bt) = slot.btree {
                bt.close_all_cursors();
                if bt.transaction_state() != TransactionState::Open {
                    notify_rollback |= bt.transaction_state() == TransactionState::Write;
                    any_in_tx = true;
                    let _ = bt.rollback_with_trip(extended::SQLITE_ABORT_ROLLBACK, false, false);
                }
            }
        }
        if any_in_tx || !inner.db_set.vtab_registry().active_tx_vtabs().is_empty() {
            inner.with_default_exec_ctx(&self.shared, ActivitySummary::default(), |ctx| {
                crate::vtab::vtab_rollback_all(ctx)
            });
            inner.rollback_count += 1;
        }
        if notify_rollback {
            // sqlite3LeaveMutexAndCloseZombie calls sqlite3RollbackAll before
            // resetting the connection's autocommit state.
            let _ = inner.commit_hooks.invoke_rollback_hook();
        }
        inner.explicit_tx = false;
        inner.implicit_savepoint_tx = false;
        inner.in_user_btree_tx = false;
        inner.savepoints.clear();
        inner.deferred_fk_suspects.clear();
        inner.publish(&self.shared);

        // sqlite3Close returns success once it has accepted the close. Pager
        // cleanup errors are handled below the connection API.
        let _ = inner.db_set.close_all();
        inner.state = ConnectionState::Closed;
        drop(session);
        Ok(())
    }

    /// Compiles the first SQL statement in `sql` into a steppable [`Statement`] using
    /// [`PrepareMode::V2`] (`sqlite3_prepare_v2`).
    pub fn prepare(&self, sql: &str) -> Result<Statement> {
        self.prepare_with_mode(sql, PrepareMode::V2)
    }

    /// Test oracle of the port of C's code generator: the program the generator builds for
    /// the statement `sql` in the connection's current state (what `sqlite3_prepare_v2`
    /// would build in C). `Err` carries C's compile error (`"error: ..."`) or the part of the
    /// generator that is not ported (`"unsupported: ..."`). Schema metadata and virtual-table
    /// connections may initialize; the returned program is not executed and top-level
    /// PRAGMA prepare effects are discarded.
    #[doc(hidden)]
    pub fn c_generated_program(&self, sql: &str) -> std::result::Result<sqliters_vdbe::vdbeaux::Program, String> {
        let mut session = self.shared.enter().map_err(|e| e.message)?;
        // Seed the same already-known encoding flag as real prepare, including
        // after a literal INSERT that bypassed prepare (prepare.c:104).
        session.inner_mut().db_set.c_note_encoding_fixed();
        if let Ok((Some(st), _)) = parse_one_for_prepare(sql) {
            let schema_use = select_schema_use_of(session.inner(), &st, sql);
            let needs_schema = schema_use.as_ref().map_or_else(
                || stmt_loads_schema_on_prepare(&st), |usage| usage.reads_schema,
            );
            if needs_schema || crate::engine::c_pragma_reads_schema(&st) {
                let inner = session.inner_mut();
                let unloaded = inner.db_set.c_any_schema_unloaded();
                inner.db_set.set_c_prepare_unloaded(unloaded);
                inner.refresh_open_tx_schemas().map_err(|e| format!("error: {}", e.message))?;
                inner.ensure_schemas_loaded_for_prepare(false).map_err(|e| format!("error: {}", e.message))?;
                inner.db_set.c_mark_schemas_loaded();
                inner.db_set.c_note_encoding_fixed();
                if unloaded { inner.db_set.c_note_stats(false); }
            }
            // C calls xConnect while compiling SELECT and ALTER's nested checks.
            if matches!(st, Stmt::Select(_) | Stmt::AlterTable { .. }) {
                let shared = &self.shared;
                let _ = session.inner_mut().with_default_exec_ctx(
                    shared,
                    ActivitySummary::default(),
                    |ctx| crate::vtab::ensure_stmt_vtabs_connected(ctx, &st),
                );
            }
        }
        let (r, _, _) = cgen::c_prepare(session.inner(), sql);
        // The preview's top-level PRAGMA effects must not leak
        // into a later prepare/reprepare, including one on another connection.
        let _ = cgen::take_c_pragma_effects();
        match r {
            sqliters_codegen::PrepareResult::Program(p) => Ok(*p),
            sqliters_codegen::PrepareResult::Error { message, .. } => Err(format!("error: {message}")),
            sqliters_codegen::PrepareResult::Unsupported(why) => Err(format!("unsupported: {why}")),
        }
    }

    /// Compiles the first SQL statement in `sql` using legacy [`PrepareMode::V1`]
    /// (`sqlite3_prepare` — does not auto-reprepare on schema change).
    pub fn prepare_v1(&self, sql: &str) -> Result<Statement> {
        self.prepare_with_mode(sql, PrepareMode::V1)
    }

    /// Compiles the first SQL statement in `sql` with explicit [`PrepareMode`].
    /// `sqlite3_error_offset()`: the byte offset in the SQL of the most recent prepare error
    /// (-1 when that error has none or a later call succeeded). The caller checks the error
    /// code: C returns -1 while it is SQLITE_OK.
    pub fn error_offset(&self) -> i64 {
        self.shared.mirror_error_offset.load(Ordering::Relaxed)
    }

    /// `ENC(db)`: the text encoding of the main database (the connection's chosen encoding
    /// while the database is empty).
    pub fn text_encoding(&self) -> TextEncoding {
        match self.shared.enter() {
            Ok(session) => session.inner().effective_encoding(),
            Err(_) => TextEncoding::Utf8,
        }
    }

    /// `sqlite3_collation_needed()` / `_16()`: `callback` runs with the name of each collation
    /// sequence a statement being prepared needs and the connection does not define (it may
    /// define it with [`Connection::create_collation`]); `None` removes it.
    pub fn set_collation_needed(&self, callback: Option<Arc<dyn Fn(&str) + Send + Sync>>) {
        if let Ok(mut slot) = self.shared.collation_needed.lock() {
            *slot = callback;
        }
    }

    pub fn prepare_with_mode(&self, sql: &str, mode: PrepareMode) -> Result<Statement> {
        // sqlite3LocateCollSeq() -> callCollNeeded(): the callback runs when the statement
        // needs an undefined collation, and the statement is prepared again with what it
        // defined (once per collation name and prepare)
        let mut tried: Vec<String> = Vec::new();
        let mut res = self.prepare_with_mode_inner(sql, mode);
        loop {
            let Err(ref e) = res else { break };
            let Some(name) = e.message.strip_prefix("no such collation sequence: ") else { break };
            let callback = self.shared.collation_needed.lock().ok().and_then(|g| g.clone());
            let Some(callback) = callback else { break };
            if tried.iter().any(|t| t.eq_ignore_ascii_case(name)) {
                break;
            }
            let name = name.to_string();
            callback(&name);
            tried.push(name);
            res = self.prepare_with_mode_inner(sql, mode);
        }
        // (sqlite3ErrorWithMsg / sqlite3Error: the offset of a parse error, -1 after anything else)
        let offset = match &res {
            Err(e) => e.offset.filter(|&o| o != SqliteError::NO_OFFSET).map_or(-1, |o| o as i64),
            Ok(_) => -1,
        };
        self.shared.mirror_error_offset.store(offset, Ordering::Relaxed);
        res.map_err(|e| {
            if e.code == ErrorCode::Abort && e.message == "too many schema objects" {
                // sqlite3InitOne() read schema rows before the limit stopped it: C's
                // connection has DBFLAG_EncodingFixed from then on
                if let Ok(mut session) = self.shared.enter() {
                    session.inner_mut().db_set.c_set_encoding_fixed();
                }
            }
            self.shared.c_errmsg(e)
        })
    }

    fn prepare_with_mode_inner(&self, sql: &str, mode: PrepareMode) -> Result<Statement> {
        let mut session = self.shared.enter()?;
        session.inner().ensure_usable()?;
        Statement::prepare_in_session(&self.shared, session.inner_mut(), sql, mode)
    }

    /// Executes one or more semicolon-separated SQL statements (`sqlite3_exec`) and returns `self.changes()`.
    pub fn execute(&self, sql: &str) -> Result<u64> {
        self.execute_batch(sql)?;
        Ok(self.changes())
    }

    /// Executes a single parameterized SQL statement and returns `self.changes()`.
    pub fn execute_params(&self, sql: &str, params: &[Value]) -> Result<u64> {
        let mut session = self.shared.enter()?;
        session.inner().ensure_usable()?;
        let mut stmt =
            Statement::prepare_in_session(&self.shared, session.inner_mut(), sql, PrepareMode::V2)?;
        let res = (|| -> Result<()> {
            stmt.bind_all_in_session(session.inner(), params)?;
            while let StepResult::Row(_) =
                stmt.step_in_session(&self.shared, session.inner_mut())?
            {}
            Ok(())
        })();
        let fin_res = stmt.finalize_in_session(&self.shared, session.inner_mut());
        res?;
        fin_res?;
        Ok(self.changes())
    }

    /// Executes an arbitrary multi-statement SQL script (`sqlite3_exec`).
    pub fn execute_batch(&self, mut sql: &str) -> Result<()> {
        let mut session = self.shared.enter()?;
        session.inner().ensure_usable()?;
        while !sql.is_empty() {
            if session.inner().trace_hook.is_none()
                && !session.inner().default_interrupt_pending(&self.shared)
            {
                let trimmed = sql.trim_start_matches([' ', '\t', '\r', '\n']);
                if trimmed.is_empty() {
                    session.inner_mut().record_c_prepare_error(None);
                    break;
                }
                if let Some((res, tail)) = session
                    .inner_mut()
                    .try_fast_exec_literal_insert_step(&self.shared, trimmed)
                {
                    let inner = session.inner_mut();
                    inner.c_retained_error_message = None;
                    inner.c_connection_diagnostic_code =
                        res.as_ref().err().map_or(ErrorCode::Ok, |error| error.code);
                    inner.c_error_byte_offset = res.as_ref().err()
                        .and_then(|e| e.offset).and_then(|n| i32::try_from(n).ok()).unwrap_or(-1);
                    res?;
                    sql = tail;
                    continue;
                }
            }
            // (decision trace only: a caller that gets an error from a batch prepares the
            // failing statement once more to classify it — the shell does —, and that second
            // compilation is the one that reports.)
            #[allow(unexpected_cfgs)]
            {
                #[cfg(sqliters_dtrace)]
                DTRACE_IN_BATCH.with(|c| c.set(true));
            }
            let prepared = Statement::prepare_in_session(
                &self.shared,
                session.inner_mut(),
                sql,
                PrepareMode::V2,
            );
            #[allow(unexpected_cfgs)]
            {
                #[cfg(sqliters_dtrace)]
                DTRACE_IN_BATCH.with(|c| c.set(false));
            }
            let mut stmt = prepared?;
            let next_tail_len = stmt.unparsed_tail.len();
            let cur_len = sql.len();
            let step_res = (|| -> Result<()> {
                while let StepResult::Row(_) =
                    stmt.step_in_session(&self.shared, session.inner_mut())?
                {}
                Ok(())
            })();
            let fin_res = stmt.finalize_in_session(&self.shared, session.inner_mut());
            step_res?;
            fin_res?;
            if next_tail_len == cur_len {
                break;
            }
            sql = &sql[(cur_len - next_tail_len)..];
        }
        Ok(())
    }

    /// Executes a query with optional positional parameters and returns all columns & rows.
    pub fn query(&self, sql: &str, params: &[Value]) -> Result<QueryResult> {
        let mut session = self.shared.enter()?;
        session.inner().ensure_usable()?;
        let mut stmt =
            Statement::prepare_in_session(&self.shared, session.inner_mut(), sql, PrepareMode::V2)?;
        let res = (|| -> Result<QueryResult> {
            stmt.bind_all_in_session(session.inner(), params)?;
            let mut rows = Vec::new();
            while let StepResult::Row(r) =
                stmt.step_in_session(&self.shared, session.inner_mut())?
            {
                rows.push(r);
            }
            Ok(QueryResult {
                column_names: stmt.column_names.clone(),
                rows,
            })
        })();
        let fin_res = stmt.finalize_in_session(&self.shared, session.inner_mut());
        let out = res?;
        fin_res?;
        Ok(out)
    }

    /// Executes a query and returns the first [`Row`] if any (`None` if 0 rows).
    pub fn query_row(&self, sql: &str, params: &[Value]) -> Result<Option<Row>> {
        let mut session = self.shared.enter()?;
        session.inner().ensure_usable()?;
        let mut stmt =
            Statement::prepare_in_session(&self.shared, session.inner_mut(), sql, PrepareMode::V2)?;
        let res = (|| -> Result<Option<Row>> {
            stmt.bind_all_in_session(session.inner(), params)?;
            match stmt.step_in_session(&self.shared, session.inner_mut())? {
                StepResult::Row(r) => Ok(Some(r)),
                StepResult::Done => Ok(None),
            }
        })();
        let fin_res = stmt.finalize_in_session(&self.shared, session.inner_mut());
        let out = res?;
        fin_res?;
        Ok(out)
    }

    /// Enables or disables recording of [`MutationContext`] events dispatched through the shared
    /// row-mutation pipeline.
    pub fn set_mutation_trace_enabled(&self, enabled: bool) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.mutation_pipeline.set_trace_enabled(enabled);
        Ok(())
    }

    /// Drains and returns all [`MutationContext`] events recorded since tracing was enabled or
    /// last drained.
    pub fn take_mutation_trace(&self) -> Result<Vec<MutationContext>> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        Ok(inner.mutation_pipeline.take_events())
    }

    /// Connection-level C diagnostic state (`sqlite3_extended_errcode`, `sqlite3_errmsg`, `sqlite3_error_offset`).
    #[doc(hidden)]
    pub fn c_connection_diagnostic(&self) -> (ErrorCode, String, i32) {
        let session = self.shared.enter().expect("connection lock");
        let inner = session.inner();
        let code = inner.c_connection_diagnostic_code;
        let msg = inner
            .c_retained_error_message
            .as_deref()
            .unwrap_or_else(|| code.as_str())
            .to_owned();
        (code, msg, inner.c_error_byte_offset)
    }

    /// `sqlite3_serialize(db, zSchema, &sz, 0)`: the content of a MemDB store as it is, or else
    /// `PRAGMA "schema".page_count` pages read through the pager (an empty database is first
    /// given its page 1 by "BEGIN IMMEDIATE; COMMIT;"). `None` when there is no such database.
    pub fn serialize(&self, schema: &str) -> Result<Option<Vec<u8>>> {
        {
            let session = self.shared.enter()?;
            let inner = session.inner();
            let Some(db_id) = inner.db_set.find_db_id(schema) else { return Ok(None) };
            let Some(bt) = inner.db_set.slot(db_id).and_then(|s| s.btree.as_ref()) else {
                return Ok(None);
            };
            if let Some(image) = bt.pager().memdb_image() {
                return Ok(Some(image));
            }
        }
        let pc_sql = format!("PRAGMA \"{}\".page_count", schema.replace('"', "\"\""));
        let page_count = |conn: &Self| -> Option<i64> {
            match conn.query_row(&pc_sql, &[]) {
                Ok(Some(row)) => row.get(0).map(Value::to_integer_lossy),
                _ => None,
            }
        };
        let Some(mut n_page) = page_count(self) else { return Ok(None) };
        if n_page == 0 {
            let _ = self.execute_batch("BEGIN IMMEDIATE; COMMIT;");
            n_page = page_count(self).unwrap_or(0);
        }
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        let Some(db_id) = inner.db_set.find_db_id(schema) else { return Ok(None) };
        let Some(bt) = inner.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut()) else {
            return Ok(None);
        };
        bt.begin_read()?;
        let sz_page = bt.pager().page_size() as usize;
        let mut out = vec![0u8; sz_page * usize::try_from(n_page).unwrap_or(0)];
        for pgno in 1..=n_page {
            let at = sz_page * (pgno as usize - 1);
            // (a page that cannot be read is left as zeros)
            if let Ok(page) = bt.pager_mut().read_page(pgno as u32) {
                let n = page.len().min(sz_page);
                out[at..at + n].copy_from_slice(&page[..n]);
            }
        }
        let _ = bt.end_read_if_unused();
        Ok(Some(out))
    }

    /// `sqlite3_file_control(db, schema, SQLITE_FCNTL_SIZE_LIMIT, &limit)` on a MemDB store:
    /// the limit in force afterwards, or `None` (SQLITE_NOTFOUND) for any other database.
    pub fn file_control_size_limit(&self, schema: &str, limit: i64) -> Option<i64> {
        let session = self.shared.enter().ok()?;
        let inner = session.inner();
        let db_id = inner.db_set.find_db_id(schema)?;
        inner.db_set.slot(db_id)?.btree.as_ref()?.pager().memstore_size_limit(limit)
    }

    /// Replaces the `main` database with an in-memory SQLite Format 3 image (`sqlite3_deserialize`).
    pub fn deserialize(&self, data: &[u8], readonly: bool) -> Result<()> {
        self.deserialize_schema("main", data, readonly, None)
    }

    /// `sqlite3_deserialize(db, zSchema, ...)`: reopens `schema` (main or an attached
    /// database; not temp) as a MemDB store holding `data`. Statements running on the other
    /// databases go on.
    /// `max_size` is the `SQLITE_FCNTL_SIZE_LIMIT` applied afterwards (tclsqlite's
    /// `-maxsize`, the shell's `--maxsize`).
    pub fn deserialize_schema(
        &self,
        schema: &str,
        data: &[u8],
        readonly: bool,
        max_size: Option<i64>,
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let Some(db_id) = inner.db_set.find_db_id(schema).filter(|id| *id != DatabaseId::TEMP)
        else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        // attachFunc (REOPEN_AS_MEMDB): SQLITE_BUSY while the database has a transaction
        // (a statement reading it holds one) or a backup reads from it
        let inst = inner.db_set.slots()[db_id.index()].schema_instance_id;
        let busy_bt = inner.db_set.slot(db_id).and_then(|s| s.btree.as_ref()).is_some_and(|bt| {
            bt.transaction_state() != TransactionState::Open || bt.pager().is_in_backup()
        });
        if busy_bt || inner.activity.has_active_tx_on_instance(inst) {
            return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
        }
        inner.with_default_exec_ctx(&self.shared, ActivitySummary::default(), |ctx| {
            crate::vtab::vtab_rollback_all(ctx)
        });
        if let Some(ref mut bt) = inner.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut())
            && bt.transaction_state() != TransactionState::Open
        {
            let _ = bt.rollback_with_trip(extended::SQLITE_ABORT_ROLLBACK, false, false);
        }
        let writable_schema = inner.writable_schema;
        {
            let Some(bt) = inner.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut()) else {
                return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
            };
            bt.pager_mut().load_deserialized_image(data, readonly)?;
            if let Some(limit) = max_size {
                let _ = bt.pager().memstore_size_limit(limit);
            }
            bt.set_writable_schema(writable_schema);
            // `sqlite3_deserialize` reopens the database as a fresh MemDB b-tree (`attach.c`
            // `REOPEN_AS_MEMDB`), so the secure-delete mode falls back to the build default.
            bt.secure_delete(Some(0));
            if db_id == DatabaseId::MAIN && bt.pager().page_count() > 0 {
                inner.connection_encoding = bt.encoding();
            }
        }
        // attachFunc (REOPEN_AS_MEMDB): detachTempTriggers(db, pNew->pSchema) — a TEMP
        // trigger on a table of the replaced schema is orphaned as by DETACH
        inner.db_set.detach_temp_triggers(inst);
        if let Some(slot) = inner.db_set.slot_mut(db_id) {
            slot.schema = Schema::default();
        }
        inner.schema_generation += 1;
        inner.v1_expire_generation += 1;
        inner.explicit_tx = false;
        inner.implicit_savepoint_tx = false;
        inner.in_user_btree_tx = false;
        inner.savepoints.clear();
        inner.deferred_fk_suspects.clear();
        inner.publish(&self.shared);
        Ok(())
    }

    /// Sets an optional base working directory used when resolving relative output paths in
    /// statements such as `VACUUM INTO 'out.db'` inside sandboxed test harnesses.
    pub fn set_working_dir(&self, dir: Option<PathBuf>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.working_dir = dir;
        Ok(())
    }

    /// Enables or disables `testfixture` SQL scalar functions (`randstr`, `sqlite/src/test_func.c`)
    /// on this connection.
    pub fn set_enable_test_functions(&self, enabled: bool) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.runtime.enable_test_functions = enabled;
        Ok(())
    }

    /// Mirrors `SQLITE_TESTCTRL_INTERNAL_FUNCTIONS` for fixture connections.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn toggle_test_internal_functions(&self) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.functions.test_internal_functions = !inner.functions.test_internal_functions;
        Ok(())
    }

    /// Register the FTS5 diagnostic scalars from SQLite's test build.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn register_test_fts5_sql_functions(&self) -> Result<()> {
        let registry = {
            let session = self.shared.enter()?;
            session.inner().db_set.vtab_registry().fts5_aux_registry()
        };
        for (name, tcl) in [("fts5_expr", false), ("fts5_expr_tcl", true)] {
            let registry = Arc::clone(&registry);
            self.create_scalar_function(name, -1, FunctionFlags::NONE, move |args| {
                registry.describe_fts5_expr(args, tcl).map(RuntimeValue::plain)
            })?;
        }
        for (name, detail_none) in [("fts5_decode", false), ("fts5_decode_none", true)] {
            self.create_scalar_function(name, 2, FunctionFlags::NONE, move |args| {
                sqliters_ext::fts5_decode_for_testing(&args[0].value, &args[1].value, detail_none)
                    .map(RuntimeValue::plain)
            })?;
        }
        self.create_scalar_function("fts5_rowid", -1, FunctionFlags::NONE, |args| {
            sqliters_ext::fts5_rowid_for_testing(args).map(RuntimeValue::plain)
        })?;
        self.create_scalar_function("fts5_fold", -1, FunctionFlags::NONE, |args| {
            let (code, mode) = match args {
                [code] => (code, 0),
                [code, mode] => (code, mode.value.to_integer_lossy() as i32),
                _ => return Err(SqliteError::new(
                    ErrorCode::Error, "wrong number of arguments to function fts5_fold",
                )),
            };
            let folded = sqliters_ext::fts5_fold_for_testing(code.value.to_integer_lossy() as i32, mode);
            Ok(RuntimeValue::plain(Value::Integer(i64::from(folded))))
        })?;
        self.create_scalar_function("fts5_isalnum", -1, FunctionFlags::NONE, |args| {
            let [code] = args else {
                return Err(SqliteError::new(
                    ErrorCode::Error, "wrong number of arguments to function fts5_isalnum",
                ));
            };
            let matched = sqliters_ext::fts5_isalnum_for_testing(code.value.to_integer_lossy() as i32);
            Ok(RuntimeValue::plain(Value::Integer(i64::from(matched))))
        })
    }

    /// Register SQLite's `fts5_structure` fixture module.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn register_test_fts5_structure(&self) -> Result<()> {
        self.register_module(Arc::new(sqliters_ext::Fts5StructureModule))
    }

    /// `fts5_api.xCreateFunction` for SQLite's Tcl fixture.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn register_test_fts5_auxiliary(
        &self,
        name: &str,
        callback: impl for<'a> Fn(&mut Fts5TestAuxContext<'a>, &[Value]) -> Result<Value> + Send + Sync + 'static,
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        if !inner.functions.find_scalar("fts5", 1)
            .is_some_and(|function| Arc::ptr_eq(&function.callback, fts5_api_scalar()))
        {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        }
        if !inner.functions.has_scalar_name(name) && !inner.functions.has_aggregate_name(name) {
            let label = name.to_owned();
            inner.prepare_function_change(false)?;
            inner.functions.register_scalar(name, None, FunctionFlags::NONE, move |_args| {
                Err(SqliteError::new(ErrorCode::Error,
                    format!("unable to use function {label} in the requested context")))
            });
        }
        inner.db_set.vtab_registry().fts5_aux_registry().register_test_auxiliary(name, Arc::new(callback));
        Ok(())
    }

    /// Run an FTS5 tokenizer directly, as SQLite's Tcl fixture does.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn tokenize_fts5_for_testing(
        &self,
        spec: &[String],
        text: &[u8],
        emit: &mut dyn FnMut(&[u8], usize, usize),
    ) -> Result<()> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        inner.db_set.vtab_registry().fts5_aux_registry().tokenize_for_testing(spec, text, emit)
    }

    /// Register the `origintext` tokenizer for SQLite's Tcl fixture.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn register_test_fts5_origintext(&self) -> Result<()> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        inner.db_set.vtab_registry().fts5_aux_registry().register_test_origintext();
        Ok(())
    }

    /// Register SQLite's read-only `fts5tokenize` fixture module.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn register_test_fts5_tokenize_module(&self) -> Result<()> {
        let registry = {
            let session = self.shared.enter()?;
            let inner = session.inner();
            inner.ensure_usable()?;
            inner.db_set.vtab_registry().fts5_aux_registry()
        };
        self.register_module(Arc::new(sqliters_ext::Fts5TokenizeModule::new(registry)))
    }

    /// Register a Tcl fixture tokenizer on this connection.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn register_test_fts5_tokenizer(
        &self,
        name: &str,
        parent: Option<&str>,
        locale_aware: bool,
        factory: Arc<Fts5TestTokenizerFactory>,
    ) -> Result<()> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        inner.db_set.vtab_registry().fts5_aux_registry()
            .register_test_tokenizer(name, parent, locale_aware, factory)
    }

    /// `SQLITE_DBSTATUS_DEFERRED_FKS`: "*pCurrent = db->nDeferredImmCons>0 ||
    /// db->nDeferredCons>0" - whether a deferred foreign key constraint is violated now (the
    /// engine's executor keeps suspect rows instead of the counters; they are checked as the
    /// commit would check them).
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn test_deferred_fks_pending(&self) -> Result<bool> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let summary = ActivitySummary::default();
        let mut expire_self_only = false;
        let mut stmt_tx = StmtTxTracker::default();
        let res = inner.with_exec_ctx(&self.shared, summary, &mut stmt_tx, &mut expire_self_only, |ctx| {
            engine::check_deferred_fks(ctx)
        });
        match res {
            Ok(()) => Ok(false),
            Err(e) if e.code == ErrorCode::Constraint => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// Pager bytes currently in use across the connection's databases.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn test_cache_memory_used(&self) -> Result<u64> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        Ok(inner.db_set.slots().iter()
            .filter_map(|slot| slot.btree.as_ref())
            .map(|btree| btree.pager().cache_memory_used())
            .sum())
    }

    /// Reads or resets a pager cache counter across all databases in this connection.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn test_cache_stat(&self, which: usize, reset: bool) -> Result<u64> {
        if which > sqliters_pager::PAGER_STAT_SPILL {
            return Err(SqliteError::misuse("unknown pager cache counter"));
        }
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        Ok(inner.db_set.slots_mut().iter_mut()
            .filter_map(|slot| slot.btree.as_mut())
            .map(|btree| btree.pager_mut().cache_stat(which, reset))
            .fold(0, u64::wrapping_add))
    }

    /// Resolve a fixture B-tree handle without keeping the connection borrowed.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn test_btree_instance(&self, db: DatabaseId) -> Result<Option<SchemaInstanceId>> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        Ok(inner.db_set.slot(db)
            .filter(|slot| slot.btree.is_some())
            .map(|slot| slot.schema_instance_id))
    }

    /// The fixture's `btree_ismemdb` checks whether a VFS handle has opened yet.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn test_btree_is_memory(&self, instance: SchemaInstanceId) -> Result<Option<bool>> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        Ok(inner.db_set.slots().iter()
            .find(|slot| slot.schema_instance_id == instance)
            .and_then(|slot| slot.btree.as_ref())
            .map(|btree| !btree.pager().backing_file_is_open()))
    }

    /// Replace the optimization test flags for subsequently prepared statements.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn set_test_optimization_control(&self, names: &str, enabled: bool) -> Result<i32> {
        use sqliters_codegen::consts::*;

        const OPTIONS: &[(&str, u64)] = &[
            ("all", SQLITE_AllOpts),
            ("none", 0),
            ("query-flattener", SQLITE_QueryFlattener),
            ("groupby-order", SQLITE_GroupByOrder),
            ("distinct-opt", SQLITE_DistinctOpt),
            ("cover-idx-scan", SQLITE_CoverIdxScan),
            ("order-by-idx-join", SQLITE_OrderByIdxJoin),
            ("order-by-subquery", SQLITE_OrderBySubq),
            ("transitive", SQLITE_Transitive),
            ("omit-noop-join", SQLITE_OmitNoopJoin),
            ("stat4", SQLITE_Stat4),
            ("skip-scan", SQLITE_SkipScan),
            ("push-down", SQLITE_PushDown),
            ("balanced-merge", SQLITE_BalancedMerge),
            ("propagate-const", SQLITE_PropagateConst),
            ("one-pass", SQLITE_OnePass),
            ("exists-to-join", SQLITE_ExistsToJoin),
            ("count-of-view", SQLITE_CountOfView),
        ];
        let mask = OPTIONS.iter()
            .filter(|(name, _)| names.contains(name))
            .map(|(_, flag)| *flag as u32)
            .reduce(|mask, flag| mask | flag)
            .ok_or_else(|| {
                let names = OPTIONS.iter().map(|(name, _)| *name).collect::<Vec<_>>().join(" ");
                SqliteError::new(ErrorCode::Error, format!("unknown optimization - should be one of: {names}"))
            })?;
        let mask = if enabled { !mask } else { mask };
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.c_test_optimization_disable_mask = mask;
        Ok(mask as i32)
    }

    /// Sets the maximum byte length passed to the sorter VFS's optional
    /// xFetch method. Zero (the default) leaves external sort reads buffered.
    /// Mirrors SQLITE_TESTCTRL_SORTER_MMAP. This per-connection diagnostic
    /// control is independent of `PRAGMA mmap_size`.
    #[doc(hidden)]
    pub fn set_sorter_mmap_limit(&self, limit: i32) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.db_set.set_sorter_mmap_limit(limit);
        Ok(())
    }

    /// Arms one window-input sorter reservation in this connection.
    #[cfg(feature = "test-diagnostics")]
    #[doc(hidden)]
    pub fn fail_next_window_sort_reserve_for_testing(&self) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.db_set.fail_next_window_sort_reserve = true;
        Ok(())
    }

    /// Reloads the in-memory schema catalog from Page 1 (`sqlite_schema`).
    pub fn reload_schema(&self) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        for slot in inner.db_set.slots_mut() {
            if let Some(ref mut bt) = slot.btree {
                slot.schema = Schema::load_for_schema(bt, Some(&slot.name))?;
            }
        }
        inner.db_set.rebind_all_collations(&inner.collations);
        if inner.db_set.main_btree().pager().page_count() > 0 {
            inner.connection_encoding = inner.db_set.main_btree().encoding();
        }
        inner.schema_generation += 1;
        inner.v1_expire_generation += 1;
        Ok(())
    }

    /// Returns an owned snapshot of the current in-memory [`Schema`] catalog, loading or
    /// refreshing it from disk if needed.
    pub fn schema_snapshot(&self) -> Result<Schema> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let _ = inner.ensure_schemas_loaded_for_prepare(true)?;
        Ok(inner.db_set.main_schema().clone())
    }

    /// Returns an owned copy of the authoritative 100-byte [`DatabaseHeader`], performing a brief
    /// locked header read if the connection is currently in `Open` (`NoLock`) state.
    pub fn database_header(&self) -> Result<DatabaseHeader> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let main_inst = inner.db_set.main_slot().schema_instance_id;
        let can_end = !inner.in_user_btree_tx
            && inner.activity.has_no_active_tx()
            && !inner.activity.has_active_tx_on_instance(main_inst);
        if inner.db_set.main_btree().transaction_state() == TransactionState::Open {
            {
                let slot = &mut inner.db_set.slots_mut()[0];
                let bt = slot.btree.as_mut().unwrap();
                inner.busy_policy.retry_btree(bt, |b| b.begin_read())?;
            }
            let hdr = inner.db_set.main_btree().pager().header().clone();
            if can_end {
                inner
                    .db_set
                    .main_btree_mut()
                    
                    .end_read_if_unused()?;
            }
            Ok(hdr)
        } else {
            Ok(inner.db_set.main_btree().pager().header().clone())
        }
    }

    /// Returns the authoritative database page size (`512..=65536`), performing a brief locked
    /// header read if needed.
    pub fn page_size(&self) -> Result<u32> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner
            .db_set
            .main_btree_mut()
            .pager_mut()
            .effective_page_size()
    }

    /// Returns the authoritative database page count, performing a brief locked header read if
    /// the connection is currently in `Open` (`NoLock`) state.
    pub fn page_count(&self) -> Result<Pgno> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let main_inst = inner.db_set.main_slot().schema_instance_id;
        let can_end = !inner.in_user_btree_tx
            && inner.activity.has_no_active_tx()
            && !inner.activity.has_active_tx_on_instance(main_inst);
        if inner.db_set.main_btree().transaction_state() == TransactionState::Open {
            {
                let slot = &mut inner.db_set.slots_mut()[0];
                let bt = slot.btree.as_mut().unwrap();
                inner.busy_policy.retry_btree(bt, |b| b.begin_read())?;
            }
            let cnt = inner.db_set.main_btree().pager().page_count();
            if can_end {
                inner
                    .db_set
                    .main_btree_mut()
                    
                    .end_read_if_unused()?;
            }
            Ok(cnt)
        } else {
            Ok(inner.db_set.main_btree().pager().page_count())
        }
    }

    /// Rowid of the most recent successful `INSERT` into a rowid table (`sqlite3_last_insert_rowid`).
    /// Lock-free atomic load safe to call from callbacks/hooks and other threads.
    #[inline]
    pub fn last_insert_rowid(&self) -> i64 {
        self.shared.mirror_last_insert_rowid.load(Ordering::Acquire)
    }

    /// Number of rows modified by the most recent `INSERT`, `UPDATE`, or `DELETE` (`sqlite3_changes64`).
    /// Lock-free atomic load safe to call from callbacks/hooks and other threads.
    #[inline]
    pub fn changes(&self) -> u64 {
        self.shared.mirror_changes.load(Ordering::Acquire)
    }

    /// Total number of rows modified since this connection was opened (`sqlite3_total_changes64`).
    /// Lock-free atomic load safe to call from callbacks/hooks and other threads.
    #[inline]
    pub fn total_changes(&self) -> u64 {
        self.shared.mirror_total_changes.load(Ordering::Acquire)
    }

    /// Returns `true` if the connection is in autocommit mode (`sqlite3_get_autocommit`).
    /// Lock-free atomic load safe to call from callbacks/hooks and other threads.
    #[inline]
    pub fn is_autocommit(&self) -> bool {
        self.shared.mirror_autocommit.load(Ordering::Acquire)
    }

    /// Monotonic counter incremented on every transaction/savepoint `ROLLBACK`.
    /// Lock-free atomic load safe to call from callbacks/hooks and other threads.
    #[inline]
    pub fn rollback_count(&self) -> u64 {
        self.shared.mirror_rollback_count.load(Ordering::Acquire)
    }

    /// Returns `true` if this connection was opened read-only.
    #[inline]
    pub fn is_readonly(&self) -> bool {
        self.shared.is_readonly
    }

    /// Returns the canonical path of the main database file (`None` for `:memory:` and `""`).
    #[inline]
    pub fn db_path(&self) -> Option<&Path> {
        self.shared.db_path.as_deref()
    }

    /// Returns the [`DatabaseKind`] (`NamedDisk`, `Memory`, or `PrivateTemporary`) of `main`.
    #[inline]
    pub fn database_kind(&self) -> DatabaseKind {
        self.shared.database_kind
    }

    /// Returns the [`ConnectionOpenOptions`] used to open this connection.
    #[inline]
    pub fn open_options(&self) -> ConnectionOpenOptions {
        self.shared.open_options
    }

    /// Returns a lock-free [`InterruptHandle`] (`Send + Sync + Clone`) for `sqlite3_interrupt`.
    #[inline]
    pub fn interrupt_handle(&self) -> InterruptHandle {
        self.shared
            .has_external_interrupt
            .store(true, Ordering::Release);
        InterruptHandle {
            flag: Arc::clone(&self.shared.interrupt_flag),
        }
    }

    /// Returns the default atomic interrupt flag attached to this connection.
    #[inline]
    pub fn interrupt_flag(&self) -> &Arc<AtomicBool> {
        self.shared
            .has_external_interrupt
            .store(true, Ordering::Release);
        &self.shared.interrupt_flag
    }

    /// Returns the canonical path of the named database (`sqlite3_db_filename`), or `None` for
    /// `"temp"`, `:memory:`, `""` (`PrivateTemporary`), unknown schemas, or a closed connection.
    pub fn db_filename(&self, db_name: &str) -> Option<PathBuf> {
        if let Ok(session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return None;
            }
            session
                .inner()
                .db_set
                .db_filename(db_name)
                .map(Path::to_path_buf)
        } else if db_name.eq_ignore_ascii_case("main") {
            self.shared.db_path.clone()
        } else {
            None
        }
    }

    /// Returns the current `SQLITE_LIMIT_ATTACHED` limit on this connection (`sqlite3_limit(..., -1)`).
    #[inline]
    pub fn attached_limit(&self) -> usize {
        self.shared.mirror_attached_limit.load(Ordering::Acquire)
    }

    /// Queries (`limit < 0`) or updates (`limit >= 0`, clamped to `0..=SQLITE_MAX_ATTACHED`)
    /// `SQLITE_LIMIT_ATTACHED` (`sqlite3_limit`), returning the **previous** limit.
    pub fn set_attached_limit(&self, limit: isize) -> usize {
        if limit < 0 {
            return self.attached_limit();
        }
        let clamped = (limit as usize).min(SQLITE_MAX_ATTACHED);
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return self.attached_limit();
            }
            let prev = session.inner().db_set.max_attached();
            let actual = session.inner_mut().db_set.set_max_attached(clamped);
            self.shared
                .mirror_attached_limit
                .store(actual, Ordering::Release);
            prev
        } else {
            self.attached_limit()
        }
    }

    /// Queries (`enabled == None`) or updates (`enabled == Some(b)`) `SQLITE_DBCONFIG_ENABLE_VIEW`,
    /// returning the current/updated state.
    pub fn db_config_enable_view(&self, enabled: Option<bool>) -> bool {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return true;
            }
            if let Some(flag) = enabled {
                let inner = session.inner_mut();
                let prev = inner.db_set.enable_view();
                let cur = inner.db_set.set_enable_view(flag);
                if prev != cur {
                    inner.schema_generation += 1;
                }
                cur
            } else {
                session.inner().db_set.enable_view()
            }
        } else {
            true
        }
    }

    /// Queries (`enabled = None`) or updates (`enabled = Some(...)`) `SQLITE_DBCONFIG_ENABLE_TRIGGER`,
    /// returning the current/updated state.
    pub fn db_config_enable_trigger(&self, enabled: Option<bool>) -> bool {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return true;
            }
            if let Some(flag) = enabled {
                let inner = session.inner_mut();
                let prev = inner.db_set.enable_trigger();
                let cur = inner.db_set.set_enable_trigger(flag);
                if prev != cur {
                    inner.schema_generation += 1;
                }
                cur
            } else {
                session.inner().db_set.enable_trigger()
            }
        } else {
            true
        }
    }

    /// Queries (`enabled = None`) or updates (`enabled = Some(...)`) `SQLITE_DBCONFIG_DQS_DDL`,
    /// returning the current/updated state.
    pub fn db_config_dqs_ddl(&self, enabled: Option<bool>) -> bool {
        let Ok(mut session) = self.shared.enter() else {
            return false;
        };
        if session.inner().ensure_usable().is_err() {
            return false;
        }
        let inner = session.inner_mut();
        if let Some(flag) = enabled
            && inner.db_set.dqs_ddl() != flag
        {
            inner.db_set.set_dqs_ddl(flag);
            inner.schema_generation += 1;
        }
        inner.db_set.dqs_ddl()
    }

    /// Queries (`enabled = None`) or updates (`enabled = Some(...)`) `SQLITE_DBCONFIG_DQS_DML`,
    /// returning the current/updated state.
    pub fn db_config_dqs_dml(&self, enabled: Option<bool>) -> bool {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return false;
            }
            if let Some(flag) = enabled {
                let inner = session.inner_mut();
                let prev = inner.db_set.dqs_dml();
                let cur = inner.db_set.set_dqs_dml(flag);
                if prev != cur {
                    inner.schema_generation += 1;
                }
                cur
            } else {
                session.inner().db_set.dqs_dml()
            }
        } else {
            false
        }
    }

    /// Whether `PRAGMA count_changes` is on: INSERT, UPDATE and DELETE statements then return
    /// one row holding the number of rows they changed.
    pub fn count_changes(&self) -> bool {
        self.shared.mirror_count_changes.load(Ordering::Acquire)
    }

    /// Queries (`enabled = None`) or updates (`enabled = Some(...)`) `PRAGMA recursive_triggers`,
    /// returning the current/updated state.
    pub fn recursive_triggers(&self, enabled: Option<bool>) -> bool {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return false;
            }
            if let Some(flag) = enabled {
                let inner = session.inner_mut();
                if inner.recursive_triggers != flag {
                    inner.recursive_triggers = flag;
                    inner.schema_generation += 1;
                }
                inner.recursive_triggers
            } else {
                session.inner().recursive_triggers
            }
        } else {
            false
        }
    }

    /// Queries (`limit < 0`) or updates (`limit >= 0`, clamped to `0..=SQLITE_MAX_TRIGGER_STEPS`)
    /// `SQLITE_LIMIT_TRIGGER_STEPS`, returning the **previous** limit.
    pub fn set_trigger_steps_limit(&self, limit: isize) -> usize {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return SQLITE_MAX_TRIGGER_STEPS;
            }
            let prev = session.inner().db_set.trigger_steps_limit();
            if limit >= 0 {
                let inner = session.inner_mut();
                let actual = inner.db_set.set_trigger_steps_limit(limit as usize);
                if actual != prev {
                    inner.schema_generation += 1;
                }
            }
            prev
        } else {
            SQLITE_MAX_TRIGGER_STEPS
        }
    }

    /// Queries (`limit < 0`) or updates (`limit >= 0`, clamped to `1..=SQLITE_MAX_TRIGGER_DEPTH`)
    /// `SQLITE_LIMIT_TRIGGER_DEPTH`, returning the **previous** limit.
    pub fn set_trigger_depth_limit(&self, limit: isize) -> usize {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return SQLITE_MAX_TRIGGER_DEPTH;
            }
            let prev = session.inner().db_set.trigger_depth_limit();
            if limit >= 0 {
                let inner = session.inner_mut();
                let actual = inner.db_set.set_trigger_depth_limit(limit as usize);
                if actual != prev {
                    inner.schema_generation += 1;
                }
            }
            prev
        } else {
            SQLITE_MAX_TRIGGER_DEPTH
        }
    }

    /// Returns all active triggers attached to `(target_db_id, relation_name)` (`TEMP` triggers
    /// followed by permanent triggers in `target_db_id`).
    pub fn triggers_for_relation(
        &self,
        target_db_id: DatabaseId,
        relation_name: &str,
    ) -> Vec<(DatabaseId, TriggerSchema)> {
        if let Ok(mut session) = self.shared.enter() {
            let inner = session.inner_mut();
            if inner.ensure_usable().is_err() {
                return Vec::new();
            }
            let _ = inner.ensure_schemas_loaded_for_prepare(true);
            inner
                .db_set
                .triggers_for_relation(target_db_id, relation_name)
        } else {
            Vec::new()
        }
    }

    /// `sqlite3_limit(db, limit_id, new_limit)`: returns the previous value of the limit, or
    /// -1 for an id outside `0..SQLITE_N_LIMIT`. A negative `new_limit` only queries; a value
    /// above the hard limit is capped, and SQLITE_LIMIT_LENGTH is at least SQLITE_MIN_LENGTH.
    pub fn limit(&self, limit_id: i32, new_limit: i32) -> i32 {
        let Ok(id) = usize::try_from(limit_id) else { return -1 };
        if id >= db_set::SQLITE_N_LIMIT {
            return -1;
        }
        let as_i32 = |n: usize| i32::try_from(n).unwrap_or(i32::MAX);
        let req = new_limit as isize;
        match limit_id {
            0 => self.set_length_limit(new_limit),
            2 => as_i32(self.set_column_limit(req)),
            3 => as_i32(self.set_expr_depth_limit(req)),
            6 => as_i32(self.set_function_arg_limit(req)),
            7 => as_i32(self.set_attached_limit(req)),
            10 => as_i32(self.set_trigger_depth_limit(req)),
            14 => as_i32(self.set_trigger_steps_limit(req)),
            _ => {
                let Ok(mut session) = self.shared.enter() else { return -1 };
                let inner = session.inner_mut();
                let hard = db_set::SQLITE_LIMIT_HARD[id];
                let slot = if id == 11 {
                    &mut inner.db_set.worker_threads_limit
                } else {
                    &mut inner.db_set.c_limits[id]
                };
                let old = *slot;
                if new_limit >= 0 {
                    *slot = new_limit.min(hard);
                    if id == 1 {
                        crate::schema::set_schema_sql_length_limit(new_limit.min(hard));
                    }
                    if id == 8 {
                        inner.runtime.like_pattern_limit = Some(new_limit.min(hard));
                        execution_context::set_current_like_pattern_limit(new_limit.min(hard));
                    }
                }
                old
            }
        }
    }

    /// Queries or changes the connection's string and BLOB length limit.
    /// Returns the previous limit. A negative input leaves the limit unchanged.
    pub fn set_length_limit(&self, limit: i32) -> i32 {
        let hard_limit = SQLITE_MAX_LENGTH as i32;
        let Ok(mut session) = self.shared.enter() else {
            return hard_limit;
        };
        let inner = session.inner_mut();
        if inner.ensure_usable().is_err() {
            return hard_limit;
        }
        let previous = inner.runtime.effective_length_limit();
        if limit >= 0 {
            // sqlite3_limit() clamps SQLITE_LIMIT_LENGTH to SQLITE_MIN_LENGTH.
            let limit = limit.clamp(30, hard_limit);
            inner.runtime.length_limit = Some(limit);
            self.shared.mirror_length_limit.store(limit, Ordering::Relaxed);
            sqliters_vdbe::functions::set_current_length_limit(limit);
        }
        previous
    }

    /// Queries (`limit < 0`) or updates (`limit >= 0`, clamped to `0..=SQLITE_MAX_EXPR_DEPTH`)
    /// `SQLITE_LIMIT_EXPR_DEPTH`, returning the **previous** limit.
    pub fn set_expr_depth_limit(&self, limit: isize) -> usize {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return db_set::SQLITE_MAX_EXPR_DEPTH;
            }
            let prev = session.inner().db_set.expr_depth_limit();
            if limit >= 0 {
                let inner = session.inner_mut();
                let actual = inner.db_set.set_expr_depth_limit(limit as usize);
                if actual != prev {
                    inner.schema_generation += 1;
                }
            }
            prev
        } else {
            db_set::SQLITE_MAX_EXPR_DEPTH
        }
    }

    /// Queries (`limit < 0`) or updates (`limit >= 0`, clamped to `0..=max_column_ceiling`)
    /// `SQLITE_LIMIT_COLUMN`, returning the **previous** limit.
    pub fn set_column_limit(&self, limit: isize) -> usize {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return db_set::SQLITE_MAX_COLUMN;
            }
            let prev = session.inner().db_set.column_limit();
            if limit >= 0 {
                let inner = session.inner_mut();
                let actual = inner.db_set.set_column_limit(limit as usize);
                if actual != prev {
                    inner.schema_generation += 1;
                }
            }
            prev
        } else {
            db_set::SQLITE_MAX_COLUMN
        }
    }

    /// Reads or changes `SQLITE_LIMIT_FUNCTION_ARG`, returning the previous limit.
    /// A negative value leaves the limit unchanged. Existing statements keep their plan.
    pub fn set_function_arg_limit(&self, limit: isize) -> usize {
        let Ok(mut session) = self.shared.enter() else { return SQLITE_MAX_FUNCTION_ARG; };
        if session.inner().ensure_usable().is_err() {
            return SQLITE_MAX_FUNCTION_ARG;
        }
        session.inner_mut().db_set.set_function_arg_limit(limit)
    }

    /// Configures the connection's hard `SQLITE_MAX_COLUMN` ceiling (`1..=32767`, default `2000`)
    /// and sets `SQLITE_LIMIT_COLUMN` to the same effective ceiling, returning the effective ceiling.
    pub fn set_max_column_ceiling(&self, ceiling: usize) -> usize {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return db_set::SQLITE_MAX_COLUMN;
            }
            let prev = session.inner().db_set.column_limit();
            let inner = session.inner_mut();
            let actual = inner.db_set.set_max_column_ceiling(ceiling);
            if actual != prev {
                inner.schema_generation += 1;
            }
            actual
        } else {
            db_set::SQLITE_MAX_COLUMN
        }
    }

    /// Drains accumulated `INSERT` transfer-optimization activations (`sqlite3_xferopt_count`).
    pub fn take_xferopt_delta(&self) -> u64 {
        if let Ok(session) = self.shared.enter() {
            session.inner().db_set.take_xferopt_delta()
        } else {
            0
        }
    }

    /// Returns `true` if `sql` is a `SELECT` statement whose query plan uses a temporary B-tree
    /// sorter for `ORDER BY` (`USE TEMP B-TREE FOR ORDER BY`).
    pub fn select_uses_temp_sort(&self, sql: &str) -> bool {
        self.select_temp_sort_count(sql) > 0
    }

    /// How much `sqlite3_sort_count` (testfixture) grows when `sql` runs: C counts each OP_Sort /
    /// OP_SorterSort its program executes, so this is the number of them in C's program for the
    /// statement; a statement the generator does not cover yet uses the query plan's
    /// "USE TEMP B-TREE FOR ORDER BY".
    #[doc(hidden)]
    pub fn select_temp_sort_count(&self, sql: &str) -> u32 {
        if let Ok(session) = self.shared.enter()
            && let Ok((Some(Stmt::Select(_)), _)) = sqliters_syntax::parse_one(sql)
            && let cgen::CExplain::Program(program) = cgen::c_explain(session.inner(), sql)
        {
            use sqliters_vdbe::opcodes::{OP_Sort, OP_SorterSort};
            return program.a_op.iter().filter(|op| op.opcode == OP_Sort || op.opcode == OP_SorterSort).count() as u32;
        }
        u32::from(self.select_uses_temp_sort_by_plan(sql))
    }

    fn select_uses_temp_sort_by_plan(&self, sql: &str) -> bool {
        if !sql.to_ascii_uppercase().contains("ORDER") {
            return false;
        }
        let Ok((Some(stmt), _)) = sqliters_syntax::parse_one(sql) else {
            return false;
        };
        if !matches!(stmt, Stmt::Select(_)) {
            return false;
        }
        let Ok(session) = self.shared.enter() else {
            return false;
        };
        let Ok(rows) = compiler::explain_query_plan_in_db_set(&stmt, &session.inner().db_set)
        else {
            return false;
        };
        rows.iter().any(|r| {
            matches!(
                r.get(3),
                Some(Value::Text(s)) if s.contains("USE TEMP B-TREE FOR ORDER BY")
            )
        })
    }

    /// Installs or clears the connection commit hook (`sqlite3_commit_hook`).
    /// Returning `true` (non-zero) aborts the commit with `SQLITE_CONSTRAINT_COMMITHOOK` and rolls back.
    pub fn commit_hook(&self, hook: Option<CommitHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.commit_hooks.set_commit_hook(hook);
        Ok(())
    }

    /// Alias for [`Connection::commit_hook`].
    pub fn set_commit_hook(&self, hook: Option<CommitHookCallback>) -> Result<()> {
        self.commit_hook(hook)
    }

    /// Installs or clears the connection rollback hook (`sqlite3_rollback_hook`).
    pub fn rollback_hook(&self, hook: Option<RollbackHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.commit_hooks.set_rollback_hook(hook);
        Ok(())
    }

    /// Alias for [`Connection::rollback_hook`].
    pub fn set_rollback_hook(&self, hook: Option<RollbackHookCallback>) -> Result<()> {
        self.rollback_hook(hook)
    }

    /// Sets the page budget callback for full auto-vacuum (`sqlite3_autovacuum_pages`).
    /// The callback runs during commit while this connection is active.
    pub fn autovacuum_pages(&self, callback: Option<AutoVacuumPagesCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.db_set.set_auto_vacuum_pages(callback);
        Ok(())
    }

    /// Installs or clears the connection row-level update hook (`sqlite3_update_hook`).
    pub fn update_hook(&self, hook: Option<UpdateHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.mutation_pipeline.set_update_hook(hook);
        Ok(())
    }

    /// Alias for [`Connection::update_hook`].
    pub fn set_update_hook(&self, hook: Option<UpdateHookCallback>) -> Result<()> {
        self.update_hook(hook)
    }

    /// Installs or clears the connection SQL statement trace hook (`sqlite3_trace_v2` / `SQLITE_TRACE_STMT`).
    pub fn trace_hook(&self, hook: Option<TraceHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.trace_hook = hook;
        Ok(())
    }

    /// Alias for [`Connection::trace_hook`].
    pub fn set_trace_hook(&self, hook: Option<TraceHookCallback>) -> Result<()> {
        self.trace_hook(hook)
    }

    /// Installs or clears the prepare-time authorization callback (`sqlite3_set_authorizer`).
    ///
    /// Marks all existing prepared statements on this connection as advisory-expired
    /// (`sqlite3ExpirePreparedStatements(db, 1)`): statements that have not yet started (or are
    /// restarted after halting) will automatically reprepare under the new authorizer on the next
    /// [`Statement::step`], while statements already in `Running` state continue to completion.
    pub fn set_authorizer(&self, authorizer: Option<AuthorizerCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.authorizer.set(authorizer);
        inner.advisory_expire_generation += 1;
        Ok(())
    }

    /// Clears the prepare-time authorization callback (`sqlite3_set_authorizer(db, NULL, NULL)`).
    pub fn clear_authorizer(&self) -> Result<()> {
        self.set_authorizer(None)
    }

    /// Replaces or restores the `Btree` atomic interrupt flag under the connection gate.
    pub fn set_interrupt_flag(&self, flag: Option<Arc<AtomicBool>>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        if flag.is_some() {
            self.shared
                .has_external_interrupt
                .store(true, Ordering::Release);
        }
        let eff = flag.unwrap_or_else(|| Arc::clone(&self.shared.interrupt_flag));
        inner.active_interrupt_flag = Arc::clone(&eff);
        inner.db_set.set_interrupt_flag(eff);
        Ok(())
    }

    /// Registers or replaces a connection-local scalar SQL function (`sqlite3_create_function_v2`).
    ///
    /// Names may contain up to 255 UTF-8 bytes. Pass `num_args` in `0..=1000` for a fixed-arity
    /// overload or `num_args == -1` for variadic arity.
    pub fn register_scalar_function(
        &self,
        name: &str,
        num_args: i32,
        flags: FunctionFlags,
        func: impl Fn(&[RuntimeValue]) -> Result<RuntimeValue> + Send + Sync + 'static,
    ) -> Result<()> {
        let arity = Self::checked_function_arity(name, num_args)?;
        self.register_scalar_callback(name, arity, flags, flags, Arc::new(func), None)
    }

    /// Registers a test fixture callback that copies values through `sqlite3_result_value`.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn register_test_result_value_function(
        &self,
        name: &str,
        num_args: i32,
        func: impl Fn(&[RuntimeValue]) -> Result<RuntimeValue> + Send + Sync + 'static,
    ) -> Result<()> {
        // A copied value carries its existing subtype without adding either flag to the
        // SQLite function definition used by the compiler and PRAGMA function_list.
        self.register_scalar_callback(
            name,
            Self::checked_function_arity(name, num_args)?,
            FunctionFlags::NONE,
            FunctionFlags::SUBTYPE | FunctionFlags::RESULT_SUBTYPE,
            Arc::new(func),
            None,
        )
    }

    /// Registers a test fixture callback using the current instruction's auxiliary data.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn register_test_auxiliary_function(
        &self,
        name: &str,
        num_args: i32,
        callback: fn(
            &[RuntimeValue],
            &mut sqliters_vdbe::function_aux::FunctionAuxData<'_>,
        ) -> Result<RuntimeValue>,
    ) -> Result<()> {
        self.register_scalar_callback(
            name,
            Self::checked_function_arity(name, num_args)?,
            FunctionFlags::NONE,
            FunctionFlags::NONE,
            Arc::new(|_| Err(SqliteError::new(ErrorCode::Internal, "missing SQL auxiliary data context"))),
            Some(callback),
        )
    }

    fn checked_function_arity(name: &str, num_args: i32) -> Result<Option<usize>> {
        // sqlite3CreateFunc checks the UTF-8 byte length, independently of the arity.
        if name.len() > 255 || !(-1..=SQLITE_MAX_FUNCTION_ARG as i32).contains(&num_args) {
            return Err(SqliteError::misuse(ErrorCode::Misuse.as_str()));
        }
        Ok(usize::try_from(num_args).ok())
    }

    fn register_scalar_callback(
        &self,
        name: &str,
        arity: Option<usize>,
        flags: FunctionFlags,
        runtime_flags: FunctionFlags,
        func: ScalarFunctionCallback,
        auxiliary_callback: Option<execution_context::ScalarAuxiliaryCallback>,
    ) -> Result<()> {
        self.install_scalar_definition(name, arity, |registry| {
            registry.register_scalar_with_runtime_flags(
                name, arity, flags, runtime_flags, func, auxiliary_callback,
            );
        })
    }

    /// Registers a fixture callback that can borrow the active session at a supported call site.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn register_scoped_scalar_function(
        &self,
        name: &str,
        num_args: i32,
        flags: FunctionFlags,
        callback: impl Fn(&[RuntimeValue], Option<&mut dyn ScopedScalarSql>) -> Result<RuntimeValue>
            + Send
            + Sync
            + 'static,
    ) -> Result<()> {
        let arity = Self::checked_function_arity(name, num_args)?;
        let callback: execution_context::ScopedScalarCallback = Arc::new(callback);
        let plain = Arc::clone(&callback);
        self.install_scalar_definition(name, arity, |registry| {
            registry.register_scalar_with_runtime_flags(
                name, arity, flags, flags, Arc::new(move |args| plain(args, None)), None,
            );
            registry.attach_scoped_scalar(name, arity, callback);
        })
    }

    fn install_scalar_definition(
        &self,
        name: &str,
        arity: Option<usize>,
        register: impl FnOnce(&mut FunctionRegistry),
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let replacing = cgen::registration_replaces_definition(&inner.functions, name, arity);
        inner.prepare_function_change(replacing)?;
        register(&mut inner.functions);
        // (a UTF-8 registration through this API replaces the per-encoding functions)
        inner.enc_scalar_slots.remove(&(name.to_ascii_uppercase(), arity));
        if replacing {
            inner.schema_generation += 1;
            inner.v1_expire_generation += 1;
        }
        Ok(())
    }

    /// `sqlite3_create_function_v2()` for the text encodings `encodings` (one, or the three of
    /// SQLITE_ANY sharing `func`; `None` removes them): a call runs the function of the
    /// database encoding, else the best other one (`matchQuality()`). Only replacing a function
    /// of the same encoding expires prepared statements.
    pub fn create_scalar_function_for_encodings(
        &self,
        name: &str,
        num_args: i32,
        encodings: &[TextEncoding],
        flags: FunctionFlags,
        func: Option<execution_context::ScalarFunctionCallback>,
    ) -> Result<()> {
        let arity = Self::checked_function_arity(name, num_args)?;
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let key = (name.to_ascii_uppercase(), arity);
        let mut slots = inner.enc_scalar_slots.get(&key).cloned().unwrap_or_default();
        let fresh = slots.iter().all(Option::is_none);
        let replacing = encodings.iter().any(|&enc| {
            let i = execution_context::encoding_slot(enc);
            slots[i].is_some()
                || (fresh && i == 0 && cgen::registration_replaces_definition(&inner.functions, name, arity))
        });
        inner.prepare_function_change(replacing)?;
        for &enc in encodings {
            slots[execution_context::encoding_slot(enc)] = func.clone();
        }
        if slots.iter().all(Option::is_none) {
            inner.enc_scalar_slots.remove(&key);
            if replacing {
                inner.functions.unregister_scalar(name, arity);
            }
        } else {
            let chosen = slots.clone();
            let dispatcher: execution_context::ScalarFunctionCallback = Arc::new(move |args| {
                let order = execution_context::encoding_preference(execution_context::current_text_encoding());
                match order.iter().find_map(|&i| chosen[i].as_ref()) {
                    Some(f) => f(args),
                    None => Ok(RuntimeValue::null()),
                }
            });
            inner.functions.register_scalar_with_runtime_flags(name, arity, flags, flags, dispatcher, None);
            inner.enc_scalar_slots.insert(key, slots);
        }
        if replacing {
            inner.schema_generation += 1;
            inner.v1_expire_generation += 1;
        }
        Ok(())
    }

    /// Idiomatic alias for [`Connection::register_scalar_function`].
    pub fn create_scalar_function(
        &self,
        name: &str,
        num_args: i32,
        flags: FunctionFlags,
        func: impl Fn(&[RuntimeValue]) -> Result<RuntimeValue> + Send + Sync + 'static,
    ) -> Result<()> {
        self.register_scalar_function(name, num_args, flags, func)
    }

    /// Unregisters a connection-local scalar SQL function overload (`sqlite3_create_function_v2`
    /// with `xFunc == NULL`). The boolean reports removal of a connection-local
    /// scalar callback. Removing an exact built-in signature masks calls at
    /// that arity on this connection.
    pub fn unregister_scalar_function(&self, name: &str, num_args: i32) -> Result<bool> {
        let arity = Self::checked_function_arity(name, num_args)?;
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let removing = cgen::registration_replaces_definition(&inner.functions, name, arity);
        if !removing {
            return Ok(false);
        }
        inner.prepare_function_change(true)?;
        let removed = inner.functions.unregister_scalar(name, arity);
        inner.functions.mask_scalar_definition(name, arity);
        inner.schema_generation += 1;
        inner.v1_expire_generation += 1;
        Ok(removed)
    }

    /// Idiomatic alias for [`Connection::unregister_scalar_function`].
    pub fn remove_scalar_function(&self, name: &str, num_args: i32) -> Result<bool> {
        self.unregister_scalar_function(name, num_args)
    }

    /// Registers or replaces a connection-local aggregate SQL function (`sqlite3_create_function_v2`).
    pub fn create_aggregate_function(
        &self,
        name: &str,
        num_args: i32,
        flags: FunctionFlags,
        factory: impl Fn() -> Box<dyn execution_context::WindowAggregateInstance>
        + Send
        + Sync
        + 'static,
    ) -> Result<()> {
        self.register_window_function(name, num_args, flags, false, false, factory)
    }

    /// Registers or replaces a connection-local aggregate or window SQL function
    /// (`sqlite3_create_window_function` / `sqlite3_create_function_v2`).
    pub fn register_window_function(
        &self,
        name: &str,
        num_args: i32,
        flags: FunctionFlags,
        supports_window: bool,
        supports_inverse: bool,
        factory: impl Fn() -> Box<dyn execution_context::WindowAggregateInstance>
        + Send
        + Sync
        + 'static,
    ) -> Result<()> {
        let arity = Self::checked_function_arity(name, num_args)?;
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let replacing = cgen::registration_replaces_definition(&inner.functions, name, arity);
        inner.prepare_function_change(replacing)?;
        inner.functions.register_window_aggregate(
            name,
            arity,
            flags,
            supports_window,
            supports_inverse,
            factory,
        );
        if replacing {
            inner.schema_generation += 1;
            inner.v1_expire_generation += 1;
        }
        Ok(())
    }

    /// Idiomatic alias for [`Connection::register_window_function`] with window `xValue`/`xInverse` enabled.
    pub fn create_window_function(
        &self,
        name: &str,
        num_args: i32,
        flags: FunctionFlags,
        factory: impl Fn() -> Box<dyn execution_context::WindowAggregateInstance>
        + Send
        + Sync
        + 'static,
    ) -> Result<()> {
        self.register_window_function(name, num_args, flags, true, true, factory)
    }

    /// Registers or replaces a connection-local collation sequence (`sqlite3_create_collation_v2`).
    pub fn register_collation(
        &self,
        name: &str,
        cmp: impl Fn(&str, &str) -> std::cmp::Ordering + Send + Sync + 'static,
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.prepare_collation_change(name)?;
        inner.collations.register_collation(name, cmp);
        inner.db_set.rebind_all_collations(&inner.collations);
        inner.schema_generation += 1;
        inner.v1_expire_generation += 1;
        Ok(())
    }

    /// Idiomatic alias for [`Connection::register_collation`].
    pub fn create_collation(
        &self,
        name: &str,
        cmp: impl Fn(&str, &str) -> std::cmp::Ordering + Send + Sync + 'static,
    ) -> Result<()> {
        self.register_collation(name, cmp)
    }

    /// Registers or replaces a fallible connection-local collation sequence (`Result<Ordering>`).
    pub fn register_fallible_collation(
        &self,
        name: &str,
        cmp: impl Fn(&str, &str) -> Result<std::cmp::Ordering> + Send + Sync + 'static,
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.prepare_collation_change(name)?;
        inner.collations.register_fallible_collation(name, cmp);
        inner.db_set.rebind_all_collations(&inner.collations);
        inner.schema_generation += 1;
        inner.v1_expire_generation += 1;
        Ok(())
    }

    /// `sqlite3_create_collation_v2()` for one text encoding (`None` clears that encoding's
    /// function): comparisons use the function of the database encoding when there is one.
    pub fn create_collation_for_encoding(
        &self,
        name: &str,
        encoding: TextEncoding,
        cmp: Option<execution_context::CollationFn>,
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.prepare_collation_change_for(name, encoding)?;
        inner.collations.register_collation_for_encoding(name, encoding, cmp);
        inner.db_set.rebind_all_collations(&inner.collations);
        inner.schema_generation += 1;
        inner.v1_expire_generation += 1;
        Ok(())
    }

    /// Idiomatic alias for [`Connection::register_fallible_collation`].
    pub fn create_fallible_collation(
        &self,
        name: &str,
        cmp: impl Fn(&str, &str) -> Result<std::cmp::Ordering> + Send + Sync + 'static,
    ) -> Result<()> {
        self.register_fallible_collation(name, cmp)
    }

    /// Removes a connection-local collation sequence (`sqlite3_create_collation_v2` with `xCompare == NULL`).
    pub fn remove_collation(&self, name: &str) -> Result<bool> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.prepare_collation_change(name)?;
        let removed = inner.collations.unregister_collation(name);
        if removed {
            inner.db_set.rebind_all_collations(&inner.collations);
            inner.schema_generation += 1;
            inner.v1_expire_generation += 1;
        }
        Ok(removed)
    }

    /// Registers or replaces a virtual table module on this connection (`sqlite3_create_module_v2`).
    pub fn create_module(&self, module: Arc<dyn VirtualTableModule>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.db_set.vtab_registry_mut().register_module(module);
        inner.schema_generation += 1;
        inner.v1_expire_generation += 1;
        Ok(())
    }

    /// Idiomatic alias for [`Connection::create_module`].
    pub fn register_module(&self, module: Arc<dyn VirtualTableModule>) -> Result<()> {
        self.create_module(module)
    }

    /// Idiomatic alias for [`Connection::create_module`].
    pub fn register_virtual_table_module(&self, module: Arc<dyn VirtualTableModule>) -> Result<()> {
        self.create_module(module)
    }

    /// Unregisters a virtual table module by name (`sqlite3_create_module_v2` with `pModule == NULL`).
    pub fn unregister_module(&self, name: &str) -> Result<bool> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let removed = inner.db_set.vtab_registry_mut().unregister_module(name);
        if removed {
            inner.schema_generation += 1;
            inner.v1_expire_generation += 1;
        }
        Ok(removed)
    }

    /// Idiomatic alias for [`Connection::unregister_module`].
    pub fn remove_module(&self, name: &str) -> Result<bool> {
        self.unregister_module(name)
    }

    /// Enables or disables `SQLITE_DBCONFIG_DEFENSIVE` mode on this connection
    /// (protecting virtual table shadow tables against direct user DML/DDL).
    pub fn set_defensive(&self, enabled: bool) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let prev = inner.db_set.defensive();
        inner.db_set.set_defensive(enabled);
        inner.sync_writable_schema();
        if prev != enabled {
            inner.schema_generation += 1;
            inner.v1_expire_generation += 1;
        }
        Ok(())
    }

    /// Returns whether `SQLITE_DBCONFIG_DEFENSIVE` mode is currently enabled on this connection.
    pub fn defensive(&self) -> Result<bool> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        Ok(inner.db_set.defensive())
    }

    /// Queries (`enabled == None`) or updates (`enabled == Some(b)`) `SQLITE_DBCONFIG_DEFENSIVE`,
    /// returning the current/updated state.
    pub fn db_config_defensive(&self, enabled: Option<bool>) -> bool {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return false;
            }
            if let Some(flag) = enabled {
                let inner = session.inner_mut();
                let prev = inner.db_set.defensive();
                let cur = inner.db_set.set_defensive(flag);
                inner.sync_writable_schema();
                if prev != cur {
                    inner.schema_generation += 1;
                    inner.v1_expire_generation += 1;
                }
                cur
            } else {
                session.inner().db_set.defensive()
            }
        } else {
            false
        }
    }

    /// `sqlite3_extended_result_codes(db, onoff)`: the connection's error mask. The codes the
    /// API reports are left to the caller; the mask matters where C applies it inside the
    /// library, to the nested statements a virtual table module runs.
    pub fn set_extended_result_codes(&self, onoff: bool) {
        if let Ok(mut session) = self.shared.enter() {
            session.inner_mut().db_set.c_extended_result_codes = onoff;
        }
    }

    /// Queries (`enabled == None`) or sets `SQLITE_DBCONFIG_ENABLE_QPSG`: the
    /// `SQLITE_EnableQPSG` bit of `db->flags` (off by default). A change expires the
    /// connection's prepared statements (`sqlite3ExpirePreparedStatements`).
    pub fn db_config_enable_qpsg(&self, enabled: Option<bool>) -> bool {
        let bit = sqliters_codegen::consts::SQLITE_EnableQPSG;
        let Ok(mut session) = self.shared.enter() else {
            return false;
        };
        let inner = session.inner_mut();
        if inner.ensure_usable().is_err() {
            return false;
        }
        let cur = inner.db_set.c_flags_toggled() & bit != 0;
        if let Some(enabled) = enabled
            && enabled != cur
        {
            inner.db_set.set_c_flag_toggled(bit, enabled);
            inner.db_set.c_expire_all();
        }
        inner.db_set.c_flags_toggled() & bit != 0
    }

    /// `sqlite3_test_control(SQLITE_TESTCTRL_IMPOSTER, db, zDbName, onOff, tnum)`.
    #[doc(hidden)]
    pub fn test_control_imposter(&self, db_name: &str, on: i32, tnum: i64) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        // "iDb = sqlite3FindDbName(db, ...); if( iDb>=0 ){"
        let Some(db_id) = inner.db_set.find_db_id(db_name) else {
            return Ok(());
        };
        let tnum = u32::try_from(tnum).unwrap_or(0);
        inner.db_set.imposter = (on != 0).then_some((db_id, on, tnum));
        // "if( db->init.busy==0 && db->init.newTnum>0 ) sqlite3ResetAllSchemasOfConnection(db);"
        if on == 0 && tnum > 0 {
            for slot in inner.db_set.slots_mut() {
                slot.schema = crate::schema::Schema::default();
            }
            inner.schema_generation += 1;
        }
        Ok(())
    }

    /// Queries or sets `SQLITE_DBCONFIG_RESET_DATABASE` (`SQLITE_ResetDatabase`): while it is
    /// set, every database of the connection reads as empty at the start of its next
    /// transaction (lockBtree), so that a VACUUM rewrites it as a new database.
    pub fn db_config_reset_database(&self, enabled: Option<bool>) -> bool {
        let Ok(mut session) = self.shared.enter() else {
            return false;
        };
        let inner = session.inner_mut();
        if inner.ensure_usable().is_err() {
            return false;
        }
        if let Some(enabled) = enabled
            && enabled != inner.db_set.reset_database
        {
            inner.db_set.reset_database = enabled;
            for slot in inner.db_set.slots_mut() {
                if let Some(bt) = slot.btree.as_mut() {
                    bt.pager_mut().set_reset_database(enabled);
                }
            }
            inner.db_set.c_expire_all();
        }
        inner.db_set.reset_database
    }

    /// Queries or sets `SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE`, returning the current setting.
    /// When enabled, closing a main or attached database skips its automatic WAL checkpoint.
    pub fn db_config_no_ckpt_on_close(&self, enabled: Option<bool>) -> bool {
        let Ok(mut session) = self.shared.enter() else {
            return false;
        };
        let inner = session.inner_mut();
        if inner.ensure_usable().is_err() {
            return false;
        }
        if let Some(enabled) = enabled
            && inner.db_set.no_ckpt_on_close != enabled
        {
            inner.db_set.no_ckpt_on_close = enabled;
            inner.db_set.c_expire_all();
        }
        inner.db_set.no_ckpt_on_close
    }

    /// Queries (`enabled == None`) or updates (`enabled == Some(b)`)
    /// `SQLITE_DBCONFIG_WRITABLE_SCHEMA`, returning the state of the flag. Like
    /// `sqlite3_db_config()` this sets the `SQLITE_WriteSchema` bit even in defensive mode
    /// (where `PRAGMA writable_schema=ON` is ignored); the schema is writable only while the
    /// bit is set and defensive mode is off.
    pub fn db_config_writable_schema(&self, enabled: Option<bool>) -> bool {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return false;
            }
            if let Some(flag) = enabled {
                let inner = session.inner_mut();
                let prev = inner.db_set.writable_schema_flag();
                inner.db_set.set_writable_schema_flag(flag);
                inner.sync_writable_schema();
                if prev != flag {
                    inner.schema_generation += 1;
                    inner.v1_expire_generation += 1;
                }
            }
            session.inner().db_set.writable_schema_flag()
        } else {
            false
        }
    }

    /// Enables or disables `PRAGMA trusted_schema` (`SQLITE_DBCONFIG_TRUSTED_SCHEMA`) on this connection.
    pub fn set_trusted_schema(&self, enabled: bool) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let prev = inner.db_set.trusted_schema();
        inner.db_set.set_trusted_schema(enabled);
        if prev != enabled {
            inner.schema_generation += 1;
            inner.v1_expire_generation += 1;
        }
        Ok(())
    }

    /// Returns whether `PRAGMA trusted_schema` (`SQLITE_DBCONFIG_TRUSTED_SCHEMA`) is currently enabled.
    pub fn trusted_schema(&self) -> Result<bool> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        Ok(inner.db_set.trusted_schema())
    }

    /// Installs or clears the periodic VM/engine progress callback (`sqlite3_progress_handler`).
    ///
    /// When `period_ops >= 1` and `handler` is `Some(cb)`, `cb` is invoked once every `period_ops`
    /// VM/interpreter steps. Returning `true` interrupts the active statement with
    /// [`ErrorCode::Interrupt`]. A legacy C-style step can first report [`ErrorCode::Error`]
    /// while retaining the interruption for reset or finalize.
    /// Passing `period_ops <= 0` or `None` disables the callback.
    pub fn progress_handler(
        &self,
        period_ops: i32,
        handler: Option<Box<dyn FnMut() -> bool + Send>>,
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let interval = u32::try_from(period_ops).unwrap_or(0);
        inner.progress.set_handler(interval, handler);
        Ok(())
    }

    /// Alias for [`Connection::progress_handler`].
    pub fn set_progress_handler(
        &self,
        period_ops: i32,
        handler: Option<Box<dyn FnMut() -> bool + Send>>,
    ) -> Result<()> {
        self.progress_handler(period_ops, handler)
    }

    /// Returns the cumulative VM/interpreter progress-tick count on this connection.
    pub fn progress_op_count(&self) -> Result<u64> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        Ok(inner.progress.op_count())
    }

    /// Resets the cumulative VM/interpreter progress-tick counter to `0`.
    pub fn reset_progress_op_count(&self) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.progress.reset_op_count();
        Ok(())
    }

    /// Runs a WAL checkpoint on `db_name` (`None` / `Some("")` for all schemas, `Some("main")`,
    /// or `Some("temp")`) with explicit [`WalCheckpointMode`] (`sqlite3_wal_checkpoint_v2` in
    /// `sqlite/src/main.c:2604-2703`).
    ///
    /// - Returns `Ok(WalCheckpointResult { busy: false, n_log: -1, n_ckpt: -1 })` when the target
    ///   database is not in WAL mode (e.g., rollback journal mode or `temp`).
    /// - Returns `Ok(WalCheckpointResult { busy: true, n_log, n_ckpt })` when checkpoint progress
    ///   was blocked by another active reader, writer, or checkpointer (preserving `(n_log, n_ckpt)`
    ///   even when busy, matching `sqlite3_wal_checkpoint_v2`).
    /// - Returns `Err(SqliteError)` on hard errors (`ErrorCode::Error` for unknown schema,
    ///   `ErrorCode::Locked` when this connection holds an active B-tree read/write transaction,
    ///   `ErrorCode::ReadOnly`, `ErrorCode::Corrupt`, `ErrorCode::IoErr`, `ErrorCode::Interrupt`).
    pub fn wal_checkpoint_v2(
        &self,
        db_name: Option<&str>,
        mode: WalCheckpointMode,
    ) -> Result<WalCheckpointResult> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let res = inner.wal_checkpoint_internal(db_name, mode);
        if inner.activity.leases.is_empty() {
            self.shared.interrupt_flag.store(false, Ordering::SeqCst);
        }
        res
    }

    /// Runs a `PASSIVE` WAL checkpoint on `db_name` (`sqlite3_wal_checkpoint` in
    /// `sqlite/src/main.c:2582-2589`), returning `Err(ErrorCode::Busy)` if blocked by an active
    /// reader, writer, or checkpointer.
    pub fn wal_checkpoint(&self, db_name: Option<&str>) -> Result<()> {
        let res = self.wal_checkpoint_v2(db_name, WalCheckpointMode::Passive)?;
        if res.busy {
            return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
        }
        Ok(())
    }

    /// Configures the automatic post-commit `PASSIVE` WAL checkpoint frame threshold
    /// (`sqlite3_wal_autocheckpoint` in `sqlite/src/main.c:2531-2546`).
    ///
    /// Passing `n_frames <= 0` disables automatic checkpointing (`0`); every new connection starts
    /// with [`SQLITE_DEFAULT_WAL_AUTOCHECKPOINT`] (`1000`).
    pub fn wal_autocheckpoint(&self, n_frames: i32) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.db_set.set_wal_autocheckpoint(&mut inner.wal_autocheckpoint_threshold, n_frames);
        Ok(())
    }

    /// Observe committed WAL frames for the Tcl fixture. Installing an observer replaces
    /// automatic checkpointing, just as registering a callback does in SQLite.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn set_test_wal_commit_observer(&self, observe: bool) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.wal_autocheckpoint_threshold = 0;
        inner.db_set.wal_commit_events = observe.then(Vec::new);
        Ok(())
    }

    /// Take post-commit events after the statement has returned and released the connection.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn take_test_wal_commit_events(&self) -> Result<Vec<(String, u32)>> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        Ok(inner.db_set.wal_commit_events.as_mut().map_or_else(Vec::new, std::mem::take))
    }

    /// Returns the currently configured `wal_autocheckpoint` threshold (`0` when disabled).
    pub fn wal_autocheckpoint_threshold(&self) -> Result<i32> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        Ok(inner.wal_autocheckpoint_threshold)
    }

    /// Configures a millisecond retry timeout on lock contention (`sqlite3_busy_timeout`).
    /// Passing `0` disables busy retries.
    pub fn busy_timeout(&self, ms: u64) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.busy_policy = if ms == 0 {
            BusyPolicy::None
        } else {
            BusyPolicy::TimeoutMs(ms, Arc::clone(inner.db_set.disk_vfs()))
        };
        Ok(())
    }

    /// Installs or clears a custom busy-handler callback (`sqlite3_busy_handler`).
    /// The callback receives the 0-based retry count and returns `true` to retry or `false` to
    /// propagate `ErrorCode::Busy`.
    pub fn busy_handler(&self, handler: Option<Box<dyn FnMut(u32) -> bool + Send>>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.busy_policy = match handler {
            Some(cb) => BusyPolicy::Custom(cb),
            None => BusyPolicy::None,
        };
        Ok(())
    }

    /// Alias for [`Connection::busy_handler`].
    pub fn set_busy_handler(
        &self,
        handler: Option<Box<dyn FnMut(u32) -> bool + Send>>,
    ) -> Result<()> {
        self.busy_handler(handler)
    }

    /// Initializes an online backup copying pages from `(self, src_db)` into `(dst, dst_db)`
    /// (`sqlite3_backup_init(pDest, zDestName, pSource, zSourceName)` in `sqlite/src/backup.c`).
    pub fn backup_init(&self, src_db: &str, dst: &Connection, dst_db: &str) -> Result<Backup> {
        Backup::init(self, src_db, dst, dst_db)
    }

    /// Opens an incremental BLOB handle on `(db_name, table_name, column_name, rowid)`
    /// (`sqlite3_blob_open` in `sqlite/src/vdbeblob.c`).
    pub fn blob_open(
        &self,
        db_name: &str,
        table_name: &str,
        column_name: &str,
        rowid: i64,
        read_write: bool,
    ) -> Result<Blob> {
        Blob::open(self, db_name, table_name, column_name, rowid, read_write)
    }

    #[inline]
    pub(crate) fn shared(&self) -> &Arc<ConnectionShared> {
        &self.shared
    }

    /// Queries or updates `SQLITE_FCNTL_PERSIST_WAL` on `db_name` (`None`, `Some("")`, or
    /// `Some("main")` / attached schema).
    ///
    /// Passing `mode < 0` queries the current flag without modifying it; `mode == 0` disables
    /// persistent `-wal`/`-shm` across last-connection close; `mode > 0` enables it.
    pub fn file_control_persist_wal(&self, db_name: Option<&str>, mode: i32) -> Result<bool> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let db_id = match db_name {
            None | Some("") => DatabaseId::MAIN,
            Some(s) => match inner.db_set.find_db_id(s) {
                Some(id) if id != DatabaseId::TEMP => id,
                _ => return Err(SqliteError::new(ErrorCode::NotFound, "not found")),
            },
        };
        let Some(slot) = inner.db_set.slot_mut(db_id) else {
            return Err(SqliteError::new(ErrorCode::NotFound, "not found"));
        };
        let Some(ref mut bt) = slot.btree else {
            return Err(SqliteError::new(ErrorCode::NotFound, "not found"));
        };
        if mode < 0 {
            return bt.pager().query_persist_wal(mode);
        }
        bt.pager_mut().set_persist_wal(mode != 0);
        Ok(bt.pager().persist_wal())
    }

    /// Test/internal hook invoking `f(self)` while holding the active execution gate and
    /// `ConnectionInner` guard (simulating an in-engine UDF / commit / progress callback).
    #[doc(hidden)]
    pub fn with_active_execution_hook_for_testing<F, R>(&self, f: F) -> Result<R>
    where
        F: FnOnce(&Connection) -> R,
    {
        let session = self.shared.enter()?;
        session.inner().ensure_usable()?;
        let out = f(self);
        drop(session);
        Ok(out)
    }

    /// Test/internal hook executing `sql` and then invoking `f(self)` inside the SAME active
    /// execution lease and `ConnectionInner` guard so callback scalar mirror visibility,
    /// same-thread `Misuse`, cross-thread `Busy`, and `pending_drops` handoff can be verified.
    #[doc(hidden)]
    pub fn execute_and_invoke_hook_for_testing<F, R>(&self, sql: &str, f: F) -> Result<R>
    where
        F: FnOnce(&Connection) -> R,
    {
        let mut session = self.shared.enter()?;
        session.inner().ensure_usable()?;
        if !sql.trim().is_empty() {
            let mut stmt = Statement::prepare_in_session(
                &self.shared,
                session.inner_mut(),
                sql,
                PrepareMode::V2,
            )?;
            let step_res = (|| -> Result<()> {
                while let StepResult::Row(_) =
                    stmt.step_in_session(&self.shared, session.inner_mut())?
                {}
                Ok(())
            })();
            let fin_res = stmt.finalize_in_session(&self.shared, session.inner_mut());
            step_res?;
            fin_res?;
        }
        let out = f(self);
        drop(session);
        Ok(out)
    }

    /// Opens a representative active `Blob` handle (`writable` or read-only) for Phase 1.1
    /// `ActivityTracker`, `try_close` `Busy`, and `pending_drops` lifecycle testing before full
    /// `sqlite3_blob` arrives in Phase 6.
    #[doc(hidden)]
    pub fn open_test_blob_handle(&self, writable: bool) -> Result<TestBlobHandle> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let main_inst = inner.db_set.main_slot().schema_instance_id;
        if writable {
            let sp_depth = inner.savepoints.len();
            if inner.db_set.main_btree().transaction_state() != TransactionState::Write {
                inner
                    .db_set
                    .main_btree_mut()
                    .pager_mut()
                    .begin_write_with_savepoint_depth(sp_depth)?;
            }
            if !inner.is_autocommit() {
                inner.in_user_btree_tx = true;
            }
            let hid = inner.register_handle(HandleKind::TestBlob { writable: true });
            inner
                .activity
                .start_with_instances(hid, true, true, vec![main_inst], vec![main_inst]);
            Ok(TestBlobHandle {
                shared: Arc::clone(&self.shared),
                handle_id: Some(hid),
                lease_cursor: None,
                writable: true,
            })
        } else {
            if inner.db_set.main_btree().transaction_state() == TransactionState::Open {
                inner.db_set.main_btree_mut().begin_read()?;
            }
            if !inner.is_autocommit() {
                inner.in_user_btree_tx = true;
            }
            let cid = inner.db_set.main_btree_mut().open_table_cursor(1, false);
            if inner.db_set.main_btree().pager().page_count() >= 1 {
                let _ = inner.db_set.main_btree_mut().cursor_first(cid);
            }
            let hid = inner.register_handle(HandleKind::TestBlob { writable: false });
            inner
                .activity
                .start_with_instances(hid, true, false, vec![main_inst], Vec::new());
            Ok(TestBlobHandle {
                shared: Arc::clone(&self.shared),
                handle_id: Some(hid),
                lease_cursor: Some((main_inst, cid)),
                writable: false,
            })
        }
    }

    /// Injects a one-shot simulated I/O error into the next `finish_activity` / `abort_write_statement`
    /// cleanup path to deterministically test `ConnectionState::Poisoned(SqliteError)`.
    #[doc(hidden)]
    pub fn set_simulated_cleanup_io_error_for_testing(
        &self,
        err: Option<SqliteError>,
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        session.inner_mut().simulated_cleanup_io_error = err;
        Ok(())
    }

    /// Returns the number of currently open low-level `BtreeCursor`s under the connection gate.
    #[doc(hidden)]
    pub fn open_cursor_count_for_testing(&self) -> Result<usize> {
        let session = self.shared.enter()?;
        session.inner().ensure_usable()?;
        Ok(session
            .inner()
            .db_set
            .slots()
            .iter()
            .filter_map(|s| s.btree.as_ref())
            .map(Btree::open_cursor_count)
            .sum())
    }

    /// Arms a one-shot panic inside `process_pending_drops` to deterministically verify that
    /// `gate_busy` and `ACTIVE_CONN_STACK` never leak across unwinds in `enter()` or
    /// `drain_and_release_gate()`.
    #[doc(hidden)]
    pub fn arm_panic_on_next_pending_drop_for_testing(&self) -> Result<()> {
        let mut session = self.shared.enter()?;
        session.inner_mut().panic_on_next_pending_drop = true;
        Ok(())
    }

    /// Enqueues `stmt` onto `pending_drops` without draining immediately and arms a one-shot
    /// panic so the next `ConnectionShared::enter()` exercises the `initial_drops` unwind path.
    #[doc(hidden)]
    pub fn enqueue_pending_drop_for_enter_unwind_testing(&self, mut stmt: Statement) -> Result<()> {
        {
            let mut session = self.shared.enter()?;
            session.inner_mut().panic_on_next_pending_drop = true;
        }
        if let Some(hid) = stmt.handle_id.take() {
            let prev = std::mem::replace(&mut stmt.lifecycle, StatementLifecycle::Ready);
            let running = match prev {
                StatementLifecycle::Running(r) => Some(Box::new(r)),
                _ => None,
            };
            let mut pq = self.shared.lock_pending_drops();
            pq.push(PendingDrop::Statement {
                handle_id: hid,
                running,
            });
            self.shared.has_pending_drops.store(true, Ordering::SeqCst);
        }
        Ok(())
    }
}

/// Internal/test handle representing an open `sqlite3_blob` lease for Phase 1.1 ownership,
/// `try_close` `Busy`, `ActivityTracker`, and `pending_drops` tests.
#[doc(hidden)]
pub struct TestBlobHandle {
    shared: Arc<ConnectionShared>,
    handle_id: Option<HandleId>,
    lease_cursor: Option<(SchemaInstanceId, CursorId)>,
    writable: bool,
}

impl TestBlobHandle {
    pub fn close(mut self) -> Result<()> {
        let mut session = self.shared.enter()?;
        let Some(hid) = self.handle_id.take() else {
            return Ok(());
        };
        let lc = self.lease_cursor.take();
        let inner = session.inner_mut();
        let main_inst = inner.db_set.main_slot().schema_instance_id;
        let res = if self.writable {
            let snap = WriteAbortSnapshot {
                stmt_sp_slot: None,
                touched_write_instances: SmallInstVec::single(main_inst),
                started_read_instances: SmallInstVec::new(),
                fk_before: inner.deferred_fk_suspects.clone(),
                rt_before: inner.runtime,
                is_dml: false,
                mutation_len_before: inner.mutation_pipeline.len(),
                schemas_before: inner.snapshot_open_schemas(),
                schema_gen_before: inner.schema_generation,
                v1_expire_gen_before: inner.v1_expire_generation,
                schema_changed_before: inner.schema_changed_in_tx,
            };
            inner.finish_activity(
                hid,
                ActivityFinish::WriteCompleted {
                    abort_snapshot: snap,
                    pending_changes: None,
                },
                &self.shared,
            )
        } else {
            let read_insts = match lc {
                Some((inst, _)) => SmallInstVec::single(inst),
                None => SmallInstVec::single(main_inst),
            };
            inner.finish_activity(
                hid,
                ActivityFinish::ReadDone {
                    lease_cursors: lc.into_iter().collect(),
                    read_instances: read_insts,
                },
                &self.shared,
            )
        };
        inner.open_handles.remove(&hid);
        res
    }
}

impl Drop for TestBlobHandle {
    fn drop(&mut self) {
        if let Some(hid) = self.handle_id.take() {
            self.shared.enqueue_or_run_drop(PendingDrop::TestBlob {
                handle_id: hid,
                lease_cursor: self.lease_cursor.take(),
                writable: self.writable,
            });
        }
    }
}

/// Prepared SQL statement (`sqlite3_stmt*` in `sqlite.h.in`).
///
/// Owns an `Arc` reference to the shared connection state (`Statement: Send`, no `'conn` lifetime).
pub struct Statement {
    shared: Arc<ConnectionShared>,
    handle_id: Option<HandleId>,
    mode: PrepareMode,
    raw_sql: String,
    stmt: Option<Stmt>,
    requires_schema: bool,
    /// A failed reprepare never entered VdbeExec and must not run its IOERR halt rollback.
    read_io_during_prepare: bool,
    /// C bIsReader, independently of the selected execution strategy.
    c_is_reader: bool,
    compiled_defer_fks: bool,
    compiled_ignore_checks: bool,
    compiled_reverse_order: bool,
    compiled_recursive_triggers: bool,
    compiled_count_changes: bool,
    category: Option<StmtCategory>,
    compiled_vdbe: Option<Arc<VdbeProgram>>,
    compiled_fast_read: Option<Arc<fast_read::FastReadPlan>>,
    /// Physical loop order selected for an Engine RTree/rowid join.
    rtree_rowid_join: Option<engine::RtreeRowidJoinPlan>,
    /// Prepared xBestIndex output for an Engine single virtual-table scan.
    prepared_vtab_scan: Option<Arc<engine::PreparedVtabScan>>,
    /// Scalar overloads bound to the Engine SELECT's original result columns.
    prepared_vtab_scalar_projections: Option<engine::PreparedVtabScalarProjections>,
    /// A virtual outer cursor joined to an ordinary rowid seek in the Engine.
    prepared_vtab_rowid_join: Option<Arc<engine::PreparedVtabRowidJoin>>,
    /// Parameter dependencies generated for an Engine LIKE/GLOB virtual-table scan.
    c_vtab_pattern_bind_mask: u32,
    /// Instruction schedule from the generated single-table SELECT scan.
    read_scan_vm_steps: Option<vdbe_host::ReadScanVmSteps>,
    /// `EXPLAIN <stmt>` only: the program C's code generator builds for the statement, when
    /// the port of the generator supports it (its listing is what `EXPLAIN` returns).
    c_explain: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    /// Diagnostic switch `SQLITERS_VDBE_EXEC` only (see `vdbe_host.rs`): the program the port
    /// of C's virtual machine runs for this statement instead of the engine's executor.
    c_machine: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    /// The `Vdbe` of the statement while it is not running: kept between executions
    /// (`sqlite3_reset` + `sqlite3_step` run the same `Vdbe` again, `sqlite3VdbeRewind`).
    c_machine_vm: Option<Box<sqliters_vdbe::vdbe::Vdbe>>,
    engine_sort_operations: u32,
    /// `Vdbe.aCounter` preserved across generated write executions (`VM_STEP`, `REPREPARE`, `SORT`, ...).
    write_vm_counters: [u32; 9],
    /// ORDER BY count recorded by the legacy executor for the current execution.
    legacy_order_sort: Option<u32>,
    /// The cached private sorter was bypassed for this execution's LIMIT binding.
    bound_limit_sort_skipped: bool,
    /// Test oracle of the machine ([`Statement::set_c_program`]): the program C generated for
    /// this INSERT / UPDATE / DELETE, run by the machine in place of the engine's executor.
    c_machine_write: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    /// The program was handed in by [`Statement::set_c_program`]: it is neither generated
    /// again nor given up for the engine's executor.
    c_machine_fixed: bool,
    cached_read_vm: Option<VdbeVm>,
    write_vm_scratch: sqliters_vdbe::VdbeWriteScratch,
    compiled_function_generation: u64,
    compiled_schema_generation: u64,
    compiled_v1_expire_generation: u64,
    c_sorter_owns_rows: bool,
    compiled_advisory_expire_generation: u64,
    compiled_c_expire_seq: u64,
    compiled_slot_cookies: Vec<(SchemaInstanceId, u32, bool)>,
    compiled_late_drop_gens: Vec<(SchemaInstanceId, u64)>,
    op_transaction_db_mask: Option<u32>,
    compiled_read_schemas: Option<PreparedReadSchemas>,
    c_small_int_bind_mask: u32,
    last_execution_path: &'static str,
    expired: bool,
    c_v1_expired_before_run: bool,
    c_v1_late_drop_expired: bool,
    c_v1_retained_expiry_diagnostic: bool,
    c_v1_app_aggregate_diagnostic: bool,
    c_v1_write_exec_diagnostic: bool,
    c_nested_write_diagnostic: bool,
    c_nested_extended_codes: bool,
    // A bind-triggered generated reprepare may consider a scoped partial-index value.
    c_write_expired_by_binding: bool,
    c_reprepare_count: u32,
    c_reprepare_after_schema_check: bool,
    column_names: Vec<String>,
    /// Names from the current prepare of an ordinary SELECT using column-name flags.
    preserve_prepared_column_names: bool,
    params: Vec<Value>,
    param_text_encodings: Vec<Option<TextEncoding>>,
    named_params: HashMap<String, usize>,
    ignored_fk_parent_tables: Vec<(DatabaseId, String)>,
    unparsed_tail: String,
    lifecycle: StatementLifecycle,
    /// The error of a scan that failed after it had produced rows: reported once the rows
    /// are used up (see `StmtTxTracker::partial_rows`).
    deferred_error: Option<SqliteError>,
    /// Constants frozen by pragma.c at prepare time (flag pragmas and analysis_limit).
    c_prepared_pragma: Option<Box<QueryOutput>>,
    /// default_cache_size changes the cache at prepare; only this cookie is written on step.
    c_prepared_default_cache: Option<i32>,
    c_prepared_auto_vacuum: Option<PreparedAutoVacuum>,
}

impl fmt::Debug for Statement {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Statement")
            .field("mode", &self.mode)
            .field("raw_sql", &self.raw_sql)
            .field("column_names", &self.column_names)
            .field("parameter_count", &self.params.len())
            .finish()
    }
}

thread_local! {
    /// Decision trace only: `execute_batch` is compiling a statement.
    static DTRACE_IN_BATCH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// `sqlite3VdbeList()` of a C program for `EXPLAIN`. In a UTF-16 database C's P4_MEM text
/// is held in the database encoding and `sqlite3VdbeDisplayP4()` hands out `pMem->z` as a C
/// string: the bytes of the UTF-16 text up to the first zero byte (`"xyzzy"` lists as `x` in
/// UTF-16le, as an empty string in UTF-16be).
fn c_list_rows(prog: &sqliters_vdbe::vdbeaux::Program, enc: TextEncoding) -> Vec<Vec<Value>> {
    let explain = prog.explain.max(1);
    let mut rows = prog.list(explain);
    if explain != 1 || enc == TextEncoding::Utf8 {
        return rows;
    }
    for ((_, op), row) in prog.list_ops(explain).iter().zip(rows.iter_mut()) {
        if let sqliters_vdbe::vdbeaux::P4::Mem(Value::Text(s)) = &op.p4 {
            let mut z: Vec<u8> = Vec::with_capacity(s.len() * 2);
            for u in s.encode_utf16() {
                let b = if enc == TextEncoding::Utf16Le { u.to_le_bytes() } else { u.to_be_bytes() };
                z.extend_from_slice(&b);
            }
            let end = z.iter().position(|&c| c == 0).unwrap_or(z.len());
            z.truncate(end);
            row[5] = match String::from_utf8(z) {
                Ok(x) => Value::Text(x),
                Err(e) => Value::Blob(e.into_bytes()),
            };
        }
    }
    rows
}

/// The column names of `EXPLAIN`.
fn explain_column_names(explain: u8) -> Vec<String> {
    let names = if explain == 2 {
        &sqliters_vdbe::vdbeaux::EXPLAIN_COLUMN_NAMES[8..]
    } else {
        &sqliters_vdbe::vdbeaux::EXPLAIN_COLUMN_NAMES[..8]
    };
    names.iter().map(|s| (*s).to_owned()).collect()
}

/// The artifacts of an `EXPLAIN <stmt>` statement whose listing comes from C's code generator
/// while the engine's own validation rejected the inner statement.
fn explain_artifacts(stmt: Option<Stmt>) -> CompiledArtifacts {
    let mut max_param = 0usize;
    let mut named_params = HashMap::new();
    if let Some(st) = &stmt {
        collect_stmt_params(st, &mut max_param, &mut named_params);
    }
    CompiledArtifacts {
        stmt,
        requires_schema: false,
        category: Some(StmtCategory::Read),
        compiled_vdbe: None,
        compiled_fast_read: None,
        ast_read_db_mask: None,
        column_names: explain_column_names(1),
        max_param,
        named_params,
        ignored_fk_parent_tables: Vec::new(),
    }
}

/// The statement object of an INSERT / UPDATE / DELETE that C compiles and the engine's
/// prepare rejects: the machine runs C's program ([`Statement::apply_c_write`] fills in the
/// rest).
fn write_artifacts(stmt: Option<Stmt>) -> CompiledArtifacts {
    let mut max_param = 0usize;
    let mut named_params = HashMap::new();
    if let Some(st) = &stmt {
        collect_stmt_params(st, &mut max_param, &mut named_params);
    }
    CompiledArtifacts {
        stmt,
        requires_schema: true,
        category: Some(StmtCategory::Write),
        compiled_vdbe: None,
        compiled_fast_read: None,
        ast_read_db_mask: None,
        column_names: Vec::new(),
        max_param,
        named_params,
        ignored_fk_parent_tables: Vec::new(),
    }
}

/// The statement object of a SELECT that C compiles and the engine's prepare rejects
/// (diagnostic switch `SQLITERS_VDBE_EXEC`): the machine runs C's program
/// ([`Statement::c_machine_of`] fills in the program).
fn read_artifacts(stmt: Option<Stmt>, column_names: Vec<String>) -> CompiledArtifacts {
    let mut max_param = 0usize;
    let mut named_params = HashMap::new();
    if let Some(st) = &stmt {
        collect_stmt_params(st, &mut max_param, &mut named_params);
    }
    CompiledArtifacts {
        stmt,
        requires_schema: true,
        category: Some(StmtCategory::Read),
        compiled_vdbe: None,
        compiled_fast_read: None,
        ast_read_db_mask: None,
        column_names,
        max_param,
        named_params,
        ignored_fk_parent_tables: Vec::new(),
    }
}

struct CompiledArtifacts {
    stmt: Option<Stmt>,
    requires_schema: bool,
    category: Option<StmtCategory>,
    compiled_vdbe: Option<Arc<VdbeProgram>>,
    compiled_fast_read: Option<Arc<fast_read::FastReadPlan>>,
    /// Databases verified by the legacy compiler when its attached-slot plan must run via AST.
    ast_read_db_mask: Option<u16>,
    column_names: Vec<String>,
    max_param: usize,
    named_params: HashMap<String, usize>,
    ignored_fk_parent_tables: Vec<(DatabaseId, String)>,
}

fn select_schema_use_of(inner: &ConnectionInner, stmt: &Stmt, sql: &str) -> Option<cgen::SelectSchemaUse> {
    let mut body = stmt;
    while let Stmt::Explain { stmt: nested, .. } = body { body = nested; }
    matches!(body, Stmt::Select(_)).then(|| cgen::select_schema_use(inner, sql)).flatten()
}

fn small_int_extremum_bind_mask(
    inner: &ConnectionInner, stmt: Option<&Stmt>, usage: Option<&cgen::SelectSchemaUse>, raw_sql: &str,
) -> u32 {
    let mask = usage.filter(|usage| usage.btree_mask.is_some()).map(|usage| usage.smimask & 1);
    if mask == Some(0) || inner.authorizer.is_some()
        || !(compiler::small_int_bound_extremum_index(stmt, &inner.db_set, &inner.functions, &inner.collations)
            || engine::small_int_scalar_prefix_bound(stmt, &inner.db_set, &inner.functions, &inner.collations))
    {
        return 0;
    }
    if let Some(mask) = mask {
        return mask;
    }
    // The schema-use probe can precede the initial catalog load on this connection.
    match cgen::c_prepare_quiet(inner, raw_sql).0 {
        sqliters_codegen::PrepareResult::Program(program) => program.smimask & 1,
        _ => 0,
    }
}

#[derive(Default)]
struct VtabReadPrepare {
    machine: Option<Box<sqliters_vdbe::vdbeaux::Program>>,
    engine: Option<Arc<engine::PreparedVtabScan>>,
    pattern_bind_mask: u32,
}

/// Preserve C's missing-collation and function diagnostics that legacy validation
/// can defer or lose, including the original operator spelling and byte offset.
fn check_c_prepare_error(
    inner: &mut ConnectionInner,
    stmt: Option<&Stmt>,
    usage: Option<&cgen::SelectSchemaUse>,
    sql: &str,
    bound_pattern_values: Option<&[Value]>,
) -> Result<VtabReadPrepare> {
    let write_target = match stmt {
        Some(Stmt::Insert(insert)) => Some(&insert.table),
        Some(Stmt::Update(update)) => Some(&update.table),
        Some(Stmt::Delete(delete)) => Some(&delete.table),
        _ => None,
    };
    if !inner.authorizer.is_some()
        && write_target.is_some_and(|name| {
            matches!(inner.db_set.find_relation_ref_in_set(name),
                Ok(Some((_, db_set::RelationRef::View(_)))))
        })
        && let sqliters_codegen::PrepareResult::Error { code, message, offset } =
            cgen::c_prepare_diagnostic(inner, sql)
        && code == sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ
    {
        return Err(SqliteError::with_extended(code, message)
            .with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }));
    }
    if !usage.is_some_and(|u| u.btree_mask.is_none()) {
        return Ok(VtabReadPrepare::default());
    }
    // The selected executor prepares these call sites. A separate diagnostic compile
    // would ask the same module to choose their implementations again.
    if !inner.authorizer.is_some()
        && !cgen::prepare_dump_requested(sql)
        && engine::prepares_vtab_scalar_projections(stmt, &inner.db_set, &inner.functions)
    {
        return Ok(VtabReadPrepare::default());
    }
    let engine_vtab = !vdbe_host::exec_switch_on()
        && !inner.authorizer.is_some()
        && !cgen::prepare_dump_requested(sql);
    if engine_vtab && (engine::prepares_engine_vtab_read(stmt, &inner.db_set)
        || engine::prepares_live_vtab_rowid_join(stmt, &inner.db_set, &inner.functions))
    {
        // The Engine prepares this scan after validation. Here C would invoke
        // the planner again even though its program is not used.
        return Ok(VtabReadPrepare::default());
    }
    let capture_pattern = engine_vtab && inner.effective_encoding() == TextEncoding::Utf8
        && engine::prepares_engine_vtab_pattern(stmt, &inner.db_set);
    let (result, captured) = if capture_pattern {
        cgen::c_prepare_vtab_pattern(inner, sql, bound_pattern_values)
    } else {
        let (result, _, _) = match bound_pattern_values {
            Some(values) => cgen::c_prepare_bound(inner, sql, values),
            None => cgen::c_prepare_quiet(inner, sql),
        };
        (result, None)
    };
    apply_codegen_pragma_effects(inner)?;
    match result {
        sqliters_codegen::PrepareResult::Error { code, message, offset }
            if capture_pattern
                || code == sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ
                || message.eq_ignore_ascii_case("wrong number of arguments to function sqlite_compileoption_get()")
                || message.eq_ignore_ascii_case("wrong number of arguments to function sqlite_compileoption_used()")
                || message.eq_ignore_ascii_case("no such function: regexp")
                || message.eq_ignore_ascii_case("wrong number of arguments to function regexp()")
                || (code == ErrorCode::Error as i32
                    && matches!(stmt, Some(Stmt::Select(_)))
                    && (message.eq_ignore_ascii_case(
                        "second argument to likelihood() must be a constant between 0.0 and 1.0",
                    ) || message == "ON clause references tables to its right")) =>
        {
            Err(SqliteError::with_extended(code, message)
                .with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }))
        }
        sqliters_codegen::PrepareResult::Program(prog) if capture_pattern => {
            Ok(VtabReadPrepare {
                engine: captured.and_then(|captured| {
                    engine::prepare_c_vtab_pattern(stmt, &inner.db_set, &prog, captured)
                }),
                pattern_bind_mask: prog.expmask,
                ..VtabReadPrepare::default()
            })
        }
        sqliters_codegen::PrepareResult::Program(prog)
            if vdbe_host::exec_switch_on()
                && inner.effective_encoding() == TextEncoding::Utf8
                && !cgen::prepare_dump_requested(sql)
                && is_single_vtab_scan_select(stmt, &prog) =>
        {
            Ok(VtabReadPrepare { machine: Some(prog), ..VtabReadPrepare::default() })
        }
        _ => Ok(VtabReadPrepare::default()),
    }
}

/// The error-checking prepare already generated the machine program for this
/// scan of a connected virtual table. Reuse it within this prepare attempt
/// so the module sees one set of planning callbacks.
fn is_single_vtab_scan_select(
    stmt: Option<&Stmt>,
    prog: &sqliters_vdbe::vdbeaux::Program,
) -> bool {
    use sqliters_syntax::ast::{BinaryOp, Expr, LikeOp, ResultColumn, SelectCore, TableOrSubquery};
    use sqliters_vdbe::opcodes::{OP_VFilter, OP_VInitIn, OP_VNext, OP_VOpen};
    use sqliters_vdbe::vdbeaux::P4;

    let Some(Stmt::Select(select)) = stmt else {
        return false;
    };
    let SelectCore::Select {
        distinct: false,
        from: Some(from),
        projection,
        selection,
        group_by,
        having,
        windows,
    } = &select.body.head else {
        return false;
    };
    fn operand(expr: &Expr) -> bool {
        matches!(expr,
            Expr::Column(_) | Expr::Bind(_) | Expr::Integer(_) | Expr::Float(_)
            | Expr::String(_) | Expr::Blob(_) | Expr::Bool(_) | Expr::Null
        )
    }
    fn simple_filter(expr: &Expr) -> bool {
        match expr {
            Expr::Binary { left, op: BinaryOp::And, right } => {
                simple_filter(left) && simple_filter(right)
            }
            Expr::Binary {
                left, op: BinaryOp::Eq | BinaryOp::Ne | BinaryOp::Lt | BinaryOp::Le
                    | BinaryOp::Gt | BinaryOp::Ge | BinaryOp::Is | BinaryOp::IsNot,
                right,
            } => operand(left) && operand(right),
            Expr::Between { expr, negated: false, low, high } => {
                matches!(expr.as_ref(), Expr::Column(_)) && operand(low) && operand(high)
            }
            Expr::IsNull { expr, .. } => matches!(expr.as_ref(), Expr::Column(_)),
            Expr::Like {
                expr, op: LikeOp::Like | LikeOp::Glob, negated: false, pattern, escape: None,
            } => matches!(expr.as_ref(), Expr::Column(_)) && operand(pattern),
            _ => false,
        }
    }
    let column_equals_integer = |expr: &Expr| {
        matches!(expr, Expr::Binary { left, op: BinaryOp::Eq, right }
            if matches!(&**left, Expr::Column(_)) && matches!(&**right, Expr::Integer(_)))
    };
    let max_scan_ops = match selection {
        None => 1,
        Some(expr) if simple_filter(expr) || engine::simple_vtab_match_filter(expr) => 1,
        Some(Expr::Binary { left, op: BinaryOp::Or, right })
            if column_equals_integer(left) && column_equals_integer(right) => 2,
        Some(Expr::InList { expr, list, negated: false })
            if matches!(&**expr, Expr::Column(_))
                && matches!(&list[..], [Expr::Integer(_), Expr::Integer(_)]) => 1,
        _ => return false,
    };
    prog.read_only
        && prog.explain == 0
        && prog.p_program.is_empty()
        && select.ctes.is_empty()
        && select.body.compounds.is_empty()
        && select.limit.is_none()
        && from.joins.is_empty()
        && matches!(from.head, TableOrSubquery::Table { table_args: None, indexed_by: None, .. })
        && group_by.is_empty()
        && having.is_none()
        && windows.is_empty()
        && projection.iter().all(|rc| {
            matches!(rc, ResultColumn::Star | ResultColumn::TableStar { .. })
                || matches!(rc, ResultColumn::Expr { expr, .. } if operand(expr))
        })
        && select.order_by.iter().all(|term| {
            term.nulls_last.is_none()
                && (matches!(term.expr, Expr::Column(_))
                    || matches!(&term.expr, Expr::Binary { left, op: BinaryOp::Concat, right }
                        if operand(left) && operand(right)))
        })
        && {
            let mut opens = prog.a_op.iter().filter(|op| op.opcode == OP_VOpen);
            let Some(open) = opens.next() else { return false };
            let P4::Vtab(vtab) = &open.p4 else { return false };
            let mut filters = prog.a_op.iter().filter(|op| op.opcode == OP_VFilter);
            // The two OR arms may emit VOpen for the same cursor and table.
            // Both VDBEs reuse that cursor without a second xOpen call.
            opens.next().is_none_or(|second| {
                max_scan_ops == 2 && second.p1 == open.p1
                    && matches!(&second.p4, P4::Vtab(other) if vtab == other)
                    && opens.next().is_none()
            })
                && filters.clone().count() <= max_scan_ops
                && filters.next().is_some_and(|filter| filter.p1 == open.p1)
                && filters.all(|filter| filter.p1 == open.p1)
                && !prog.a_op.iter().any(|op| {
                    op.opcode == OP_VInitIn || (op.opcode == OP_VNext && op.p1 != open.p1)
                })
        }
}

fn vtab_pattern_bind_mask(stmt: Option<&Stmt>) -> u32 {
    use sqliters_syntax::ast::{BinaryOp, BindParam, Expr, LikeOp, SelectCore};

    fn filter_mask(expr: &Expr) -> u32 {
        match expr {
            Expr::Binary { left, op: BinaryOp::And, right } => filter_mask(left) | filter_mask(right),
            Expr::Like { op: LikeOp::Like | LikeOp::Glob, pattern, .. } => match pattern.as_ref() {
                Expr::Bind(BindParam::Anonymous(slot) | BindParam::Numbered(slot)
                    | BindParam::Named(_, slot)) => Statement::c_bind_mask_bit(*slot),
                _ => 0,
            },
            _ => 0,
        }
    }

    let Some(Stmt::Select(select)) = stmt else { return 0 };
    let SelectCore::Select { selection: Some(selection), .. } = &select.body.head
    else { return 0 };
    filter_mask(selection)
}

fn apply_select_schema_use(artifacts: &mut CompiledArtifacts, usage: Option<&cgen::SelectSchemaUse>) {
    if usage.is_some_and(|usage| usage.btree_mask == Some(0)) {
        artifacts.requires_schema = false;
        // Legacy plans may retain a source C eliminated (e.g. an unused CTE).
        if artifacts.compiled_vdbe.as_ref().is_some_and(|p| p.referenced_db_mask() != 0) {
            artifacts.compiled_vdbe = None;
        }
        artifacts.compiled_fast_read = None;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct PreparedReadSchema {
    db_id: DatabaseId,
    instance: SchemaInstanceId,
    cookie: u32,
    generation: i32,
}

#[derive(Clone, Copy)]
enum PreparedReadSchemas {
    One(PreparedReadSchema),
    Two(PreparedReadSchema, PreparedReadSchema),
    Three([PreparedReadSchema; 3]),
    Four([PreparedReadSchema; 4]),
    Five([PreparedReadSchema; 5]),
    Six([PreparedReadSchema; 6]),
    Seven([PreparedReadSchema; 7]),
}

impl PreparedReadSchemas {
    fn changed(self, db_set: &DatabaseSet) -> bool {
        match self {
            Self::One(schema) => schema.changed(db_set),
            Self::Two(left, right) => left.changed(db_set) || right.changed(db_set),
            Self::Three(schemas) => schemas.into_iter().any(|schema| schema.changed(db_set)),
            Self::Four(schemas) => schemas.into_iter().any(|schema| schema.changed(db_set)),
            Self::Five(schemas) => schemas.into_iter().any(|schema| schema.changed(db_set)),
            Self::Six(schemas) => schemas.into_iter().any(|schema| schema.changed(db_set)),
            Self::Seven(schemas) => schemas.into_iter().any(|schema| schema.changed(db_set)),
        }
    }

    fn prepare_join(
        artifacts: &mut CompiledArtifacts,
        usage: Option<&cgen::SelectSchemaUse>,
        machine: Option<&sqliters_vdbe::vdbeaux::Program>,
        db_set: &DatabaseSet,
    ) -> Option<Self> {
        use sqliters_syntax::{JoinConstraint, JoinType};

        let stmt @ Stmt::Select(select) = artifacts.stmt.as_ref()? else {
            return None;
        };
        let SelectCore::Select { from: Some(from), .. } = &select.body.head else {
            return None;
        };
        let needs_unqualified_sources = from.joins.len() >= 6;
        let supported_types = match from.joins.as_slice() {
            [join] => matches!(join.join_type, JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Full),
            [first, second] => matches!((first.join_type, second.join_type),
                (JoinType::Inner, JoinType::Inner | JoinType::Left) | (JoinType::Left, JoinType::Inner)),
            [_, _, _] => from.joins.iter().all(|join| matches!(join.join_type, JoinType::Inner | JoinType::Left))
                && from.joins.iter().any(|join| join.join_type == JoinType::Inner),
            [_, _, _, _] => from.joins.iter().all(|join| matches!(join.join_type, JoinType::Inner | JoinType::Left))
                && from.joins.iter().filter(|join| join.join_type == JoinType::Left).count() <= 2,
            [_, _, _, _, _] => from.joins.iter().all(|join| matches!(join.join_type, JoinType::Inner | JoinType::Left)),
            [_, _, _, _, _, _] => from.joins.iter().all(|join| matches!(join.join_type, JoinType::Inner | JoinType::Left)),
            [_, _, _, _, _, _, _] => from.joins.iter().all(|join| join.join_type == JoinType::Inner),
            _ => false,
        };
        if !supported_types
            || from.joins.iter().any(|join| join.natural || !matches!(join.constraint, Some(JoinConstraint::On(_))))
            || !select.ctes.is_empty() || !select.body.compounds.is_empty()
            || !PreparedReadSchema::can_pin_source(select)
        {
            return None;
        }
        let read_schema = |source: &TableOrSubquery| {
            let TableOrSubquery::Table { name, table_args: None, .. } = source else {
                return None;
            };
            if needs_unqualified_sources && name.schema.is_some() {
                return None;
            }
            let (db, db_set::RelationRef::Table(table)) = db_set.find_relation_ref_in_set(name).ok()?? else {
                return None;
            };
            if (db.is_temp() && from.joins.len() < 3) || table.without_rowid {
                return None;
            }
            PreparedReadSchema::snapshot(db_set, db)
        };
        let left = read_schema(&from.head)?;
        let mut sources = [left; 8];
        for (source, join) in sources[1..].iter_mut().zip(&from.joins) {
            *source = read_schema(&join.right)?;
        }
        let sources = &sources[..=from.joins.len()];
        let mut distinct = [left; 7];
        let mut distinct_count = 0;
        let mut mask = 0u32;
        for schema in sources.iter().copied() {
            let bit = 1 << schema.db_id.index();
            if mask & bit == 0 {
                if from.joins.len() == 7 && distinct_count == 4 {
                    return None;
                }
                distinct[distinct_count] = schema;
                distinct_count += 1;
                mask |= bit;
            }
        }
        if usage?.btree_mask != Some(mask) {
            return None;
        }
        // An interpreter join uses these same cursor roots when it starts the reads.
        let execution_mask = artifacts.read_db_mask(machine).unwrap_or_else(|| {
            prepared_read_roots(stmt, artifacts.requires_schema, db_set).iter().fold(0, |mask, spec| {
                let db = spec.db_id();
                mask | (1 << db.index())
            })
        });
        if execution_mask != mask {
            return None;
        }
        let schemas = match distinct[..distinct_count] {
            [a] => Self::One(a),
            [a, b] => Self::Two(a, b),
            [a, b, c] => Self::Three([a, b, c]),
            [a, b, c, d] => Self::Four([a, b, c, d]),
            [a, b, c, d, e] => Self::Five([a, b, c, d, e]),
            [a, b, c, d, e, f] => Self::Six([a, b, c, d, e, f]),
            [a, b, c, d, e, f, g] => Self::Seven([a, b, c, d, e, f, g]),
            _ => return None,
        };
        // Keep each independently resolved source when the interpreter resolves the AST again.
        if let Some(Stmt::Select(select)) = &mut artifacts.stmt
            && let SelectCore::Select { from: Some(from), .. } = &mut select.body.head
        {
            left.pin_table(&mut from.head, db_set);
            for (join, schema) in from.joins.iter_mut().zip(&sources[1..]) {
                schema.pin_table(&mut join.right, db_set);
            }
        }
        Some(schemas)
    }
}

impl CompiledArtifacts {
    fn read_db_mask(&self, machine: Option<&sqliters_vdbe::vdbeaux::Program>) -> Option<u32> {
        machine.map(|program| program.btree_mask)
            .or_else(|| self.compiled_fast_read.as_ref().map(|plan| 1 << plan.db_id.index()))
            .or_else(|| self.compiled_vdbe.as_ref().map(|program| u32::from(program.referenced_db_mask())))
            .or_else(|| self.ast_read_db_mask.map(u32::from))
    }
}

impl PreparedReadSchema {
    fn snapshot(db_set: &DatabaseSet, db_id: DatabaseId) -> Option<Self> {
        let slot = db_set.slot(db_id).filter(|slot| slot.btree.is_some())?;
        Some(Self {
            db_id,
            instance: slot.schema_instance_id,
            cookie: slot.schema.schema_cookie,
            generation: slot.c_generation,
        })
    }

    fn changed(self, db_set: &DatabaseSet) -> bool {
        Some(self) != Self::snapshot(db_set, self.db_id)
    }

    fn pin_table(self, source: &mut TableOrSubquery, db_set: &DatabaseSet) {
        // C's open opcodes keep the resolved source until a reprepare.
        if let TableOrSubquery::Table { name, .. } = source
            && name.schema.is_none()
            && let Some(slot) = db_set.slot(self.db_id)
        {
            name.schema = Some(slot.name.clone());
        }
    }

    fn prepare_read(
        artifacts: &mut CompiledArtifacts,
        usage: Option<&cgen::SelectSchemaUse>,
        machine: Option<&sqliters_vdbe::vdbeaux::Program>,
        db_set: &DatabaseSet,
    ) -> Option<PreparedReadSchemas> {
        let execution_mask = artifacts.read_db_mask(machine);
        let Some(Stmt::Select(select)) = &mut artifacts.stmt else {
            return None;
        };
        let SelectCore::Select { from: Some(from), .. } = &select.body.head else {
            return None;
        };
        if !from.joins.is_empty() {
            return PreparedReadSchemas::prepare_join(artifacts, usage, machine, db_set);
        }
        let TableOrSubquery::Table { name, table_args: None, .. } = &from.head else {
            return None;
        };
        let unqualified = name.schema.is_none();
        let db_id = if let Some(schema) = &name.schema {
            db_set.find_db_id(schema)?
        } else {
            // A CTE can take precedence over a table of the same unqualified name.
            if !select.ctes.is_empty() || !select.body.compounds.is_empty() {
                return None;
            }
            let Some((db_id, db_set::RelationRef::Table(_))) =
                db_set.find_relation_ref_in_set(name).ok()?
            else {
                return None;
            };
            db_id
        };
        let pin_source = unqualified && !db_id.is_temp();
        let db_mask = 1 << db_id.index();
        if usage?.btree_mask != Some(db_mask) {
            return None;
        }
        if !unqualified && !db_id.is_temp()
            && !matches!(db_set.find_relation_in_set(name), Ok(Some((_, ResolvedRelation::Table(_)))))
        {
            return None;
        }
        // Scope OP_Transaction checks only if the C probe and Rust plan agree.
        if execution_mask != Some(db_mask) {
            return None;
        }
        let schema = Self::snapshot(db_set, db_id)?;
        if pin_source {
            if !Self::can_pin_source(select) {
                return None;
            }
            if let SelectCore::Select { from: Some(from), .. } = &mut select.body.head {
                schema.pin_table(&mut from.head, db_set);
            }
        }
        Some(PreparedReadSchemas::One(schema))
    }

    fn can_pin_source(select: &SelectStmt) -> bool {
        let SelectCore::Select { distinct: false, group_by, having: None, windows, .. } = &select.body.head else {
            return false;
        };
        if !group_by.is_empty() || !windows.is_empty() || !select.order_by.is_empty() || select.limit.is_some() {
            return false;
        }
        let mut single_source = true;
        dml_c::walk_select_level(select, &mut |expr| {
            single_source &= !matches!(expr, Expr::Subquery(_) | Expr::Exists { .. }
                | Expr::InSubquery { .. } | Expr::InTable { .. }
                | Expr::FunctionCall { over: Some(_), .. });
            dml_c::Walk::Shallow
        });
        single_source
    }
}

/// Use C's result names without changing the execution plan of a legacy read.
fn apply_select_column_names(
    inner: &ConnectionInner,
    artifacts: &mut CompiledArtifacts,
    sql: &str,
    machine: Option<&sqliters_vdbe::vdbeaux::Program>,
) -> bool {
    use sqliters_codegen::consts::{SQLITE_FullColNames, SQLITE_ShortColNames};
    use sqliters_syntax::{SelectCore, TableOrSubquery};

    if inner.db_set.c_flags_toggled() & (SQLITE_FullColNames | SQLITE_ShortColNames) == 0
        || artifacts.category != Some(StmtCategory::Read)
    {
        return false;
    }
    // (a read the authorizer ignored is a NULL now: C names that column by its span)
    let changed = if inner.authorizer.is_some() && driver::last_authorization_rewrote() {
        match artifacts.stmt.as_ref().and_then(driver::last_authorization_changed_columns) {
            Some(c) => Some(c),
            None => return false,
        }
    } else {
        None
    };
    let Some(Stmt::Select(select)) = artifacts.stmt.as_ref() else {
        return false;
    };
    let SelectCore::Select { from: Some(from), .. } = &select.body.head else {
        return false;
    };
    let TableOrSubquery::Table { name, table_args: None, .. } = &from.head else {
        return false;
    };
    if !select.ctes.is_empty() || !select.body.compounds.is_empty() || !from.joins.is_empty()
        || inner.db_set.find_user_table_in_set(name).is_none()
    {
        return false;
    }

    let names = if let Some(program) = machine {
        vdbe_host::column_names(program)
    } else if let sqliters_codegen::PrepareResult::Program(program) = cgen::c_prepare_diagnostic(inner, sql) {
        vdbe_host::column_names(&program)
    } else {
        None
    };
    if let Some(names) = names
        && names.len() == artifacts.column_names.len()
    {
        match changed {
            Some(changed) if changed.len() == names.len() => {
                for (i, name) in names.into_iter().enumerate() {
                    if !changed[i] {
                        artifacts.column_names[i] = name;
                    }
                }
            }
            Some(_) => return false,
            None => artifacts.column_names = names,
        }
        return true;
    }
    false
}

fn schema_free_read_fallback(
    inner: &ConnectionInner, stmt: Option<Stmt>, sql: &str,
) -> Result<Option<(CompiledArtifacts, Arc<sqliters_vdbe::vdbeaux::Program>)>> {
    let mut artifacts = read_artifacts(stmt, Vec::new());
    let Some(program) = vdbe_host::schema_free_read_program(inner, artifacts.stmt.as_ref(), sql, artifacts.max_param)? else {
        return Ok(None);
    };
    artifacts.column_names = vdbe_host::column_names(&program).unwrap_or_default();
    artifacts.requires_schema = false;
    Ok(Some((artifacts, program)))
}

fn row_case_read_fallback(
    inner: &ConnectionInner,
    stmt: Option<&Stmt>,
    sql: &str,
    bound_values: Option<&[Value]>,
    error: &SqliteError,
) -> Result<Option<(CompiledArtifacts, Arc<sqliters_vdbe::vdbeaux::Program>)>> {
    let Some(stmt @ Stmt::Select(_)) = stmt else {
        return Ok(None);
    };
    if error.code == ErrorCode::Error
        && inner.functions.test_internal_functions
        && error.message.strip_prefix("no such function: ").is_some_and(|name| {
            ["expr_compare", "expr_implies_expr", "implies_nonnull_row"]
                .iter()
                .any(|f| name.eq_ignore_ascii_case(f))
        })
    {
        let mut artifacts = read_artifacts(Some(stmt.clone()), Vec::new());
        let Some(program) = vdbe_host::internal_test_function_read_program(
            inner, stmt, sql, artifacts.max_param, bound_values,
        )?
        else {
            return Ok(None);
        };
        artifacts.column_names = vdbe_host::column_names(&program).unwrap_or_default();
        return Ok(Some((artifacts, program)));
    }
    if error.code != ErrorCode::Error
        || !(error.message == "row value misused" || error.message.starts_with("sub-select returns "))
    {
        return Ok(None);
    }
    let mut artifacts = read_artifacts(Some(stmt.clone()), Vec::new());
    let Some(program) = vdbe_host::row_case_read_program(inner, stmt, sql, artifacts.max_param, bound_values)? else {
        return Ok(None);
    };
    artifacts.column_names = vdbe_host::column_names(&program).unwrap_or_default();
    Ok(Some((artifacts, program)))
}

fn prepared_read_roots(stmt: &Stmt, requires_schema: bool, db_set: &DatabaseSet) -> Vec<LeaseCursorSpec> {
    if !requires_schema && matches!(stmt, Stmt::Select(_)) {
        Vec::new()
    } else {
        collect_select_referenced_roots(stmt, db_set)
    }
}

#[allow(clippy::too_many_arguments)]
fn compile_first_sql(
    raw_sql: &str,
    db_set: &DatabaseSet,
    writable_schema: bool,
    foreign_keys: bool,
    recursive_triggers: bool,
    count_changes: bool,
    enable_test_functions: bool,
    functions: &FunctionRegistry,
    collations: &CollationRegistry,
    authorizer: &mut AuthorizerSlot,
) -> Result<CompiledArtifacts> {
    let (stmt_opt, _) = parse_one_for_prepare(raw_sql)?;
    compile_parsed_stmt(
        stmt_opt,
        db_set,
        writable_schema,
        foreign_keys,
        recursive_triggers,
        count_changes,
        enable_test_functions,
        functions,
        collations,
        authorizer,
    )
}

#[allow(clippy::too_many_arguments)]
fn compile_parsed_stmt(
    stmt_opt: Option<Stmt>,
    db_set: &DatabaseSet,
    writable_schema: bool,
    foreign_keys: bool,
    recursive_triggers: bool,
    count_changes: bool,
    enable_test_functions: bool,
    functions: &FunctionRegistry,
    collations: &CollationRegistry,
    authorizer: &mut AuthorizerSlot,
) -> Result<CompiledArtifacts> {
    let _tf_guard = TestFunctionsScope::enter(enable_test_functions);
    let Some(mut stmt) = stmt_opt else {
        return Ok(CompiledArtifacts {
            stmt: None,
            requires_schema: false,
            category: None,
            compiled_vdbe: None,
            compiled_fast_read: None,
            ast_read_db_mask: None,
            column_names: Vec::new(),
            max_param: 0,
            named_params: HashMap::new(),
            ignored_fk_parent_tables: Vec::new(),
        });
    };

    let requires_schema = stmt_requires_schema(&stmt);
    let mut max_param = 0usize;
    let mut named_params = HashMap::new();
    collect_stmt_params(&stmt, &mut max_param, &mut named_params);
    truth_is::resolve_simple_truth_tests(&mut stmt, db_set);

    let column_names = validate_and_infer_columns(
        &stmt,
        db_set,
        writable_schema,
        foreign_keys,
        recursive_triggers,
        count_changes,
        functions,
        collations,
    )?;

    let has_authorizer = authorizer.is_some();
    let has_collation = |n: &str| collations.has_collation(n);
    let (stmt_opt_auth, ignored_fk_parent_tables) = driver::authorize_stmt_with_slot_and_fks(
        &stmt,
        db_set,
        functions,
        foreign_keys,
        &has_collation,
        authorizer,
    )?;
    let Some(mut stmt) = stmt_opt_auth else {
        return Ok(CompiledArtifacts {
            stmt: None,
            requires_schema,
            category: None,
            compiled_vdbe: None,
            compiled_fast_read: None,
            ast_read_db_mask: None,
            column_names: Vec::new(),
            max_param,
            named_params,
            ignored_fk_parent_tables,
        });
    };

    engine::validate_check_pragma_table(&stmt, db_set)?;

    if !has_authorizer
        && let Stmt::Select(select) = &mut stmt
        && engine::mixed_collation_table_scan(select, db_set, collations).is_some()
        && let SelectCore::Select { from: Some(from), .. } = &mut select.body.head
        && let TableOrSubquery::Table { indexed_by, .. } = &mut from.head
        && indexed_by.is_none()
    {
        // The legacy compiler, fast read and engine all honor this access hint.
        *indexed_by = Some(sqliters_syntax::IndexHint::NotIndexed);
    }

    if !has_authorizer
        && let Stmt::Select(select) = &mut stmt
        && let Some(index) = compiler::rtrim_extremum_pair_index(select, db_set, functions, collations)
        && let SelectCore::Select { from: Some(from), .. } = &mut select.body.head
        && let TableOrSubquery::Table { indexed_by, .. } = &mut from.head
    {
        *indexed_by = Some(sqliters_syntax::IndexHint::IndexedBy(index));
    }

    let category = Some(classify_stmt_category(&stmt));
    let mixed_index_write = engine::MixedIndexWrite::from_stmt(&stmt, !has_authorizer)
        .is_some_and(|write| engine::mixed_index_write(write, db_set, collations));
    let mut compiled_vdbe = None;
    let mut compiled_fast_read = None;
    let mut ast_read_db_mask = None;
    // Only use fast-path `VdbeVm` when all `DatabaseId` slots are `0` (`main`) or `1` (`temp`),
    // which never shift on `DETACH`. Attached `slots[2..]` queries run via `MaterializedRead`
    // keyed by `SchemaInstanceId` so `DETACH` slot-collapse never shifts active cursor indices!
    match &stmt {
        Stmt::Select(sel) if !engine::schema_free_read_has_collation_override(sel, collations) => {
            if let Some(fp) =
                fast_read::try_compile_fast_read_plan(sel, db_set, functions, collations)
                && fp.db_id == DatabaseId::MAIN
            {
                compiled_fast_read = Some(Arc::new(fp));
            } else if let Some(prog) =
                compiler::try_compile_select_in_db_set_with_collations(sel, db_set, functions, Some(collations))?
            {
                let mask = prog.referenced_db_mask();
                if mask & !0b11 == 0 {
                    compiled_vdbe = Some(Arc::new(prog));
                } else {
                    ast_read_db_mask = Some(mask);
                }
            }
        }
        Stmt::Insert(ins) if !count_changes && !mixed_index_write => {
            if let Some(prog) = compiler::try_compile_insert_in_db_set(ins, db_set, functions)?
                && (prog.referenced_db_mask() & !0b11) == 0
            {
                compiled_vdbe = Some(Arc::new(prog));
            }
        }
        Stmt::Update(upd) if !count_changes && !mixed_index_write => {
            if let Some(prog) = compiler::try_compile_update_in_db_set(upd, db_set, functions)?
                && (prog.referenced_db_mask() & !0b11) == 0
            {
                compiled_vdbe = Some(Arc::new(prog));
            }
        }
        Stmt::Delete(del) if !count_changes && !mixed_index_write => {
            if let Some(prog) = compiler::try_compile_delete_in_db_set(del, db_set, functions)?
                && (prog.referenced_db_mask() & !0b11) == 0
            {
                compiled_vdbe = Some(Arc::new(prog));
            }
        }
        _ => {}
    }

    Ok(CompiledArtifacts {
        stmt: Some(stmt),
        requires_schema,
        category,
        compiled_vdbe,
        compiled_fast_read,
        ast_read_db_mask,
        column_names,
        max_param,
        named_params,
        ignored_fk_parent_tables,
    })
}

fn select_references_temp_catalog(sel: &SelectStmt, db_set: &DatabaseSet) -> bool {
    if sel
        .ctes
        .iter()
        .any(|cte| select_references_temp_catalog(&cte.query, db_set))
    {
        return true;
    }
    let core_refs = |core: &SelectCore| -> bool {
        match core {
            SelectCore::Values(rows) => rows
                .iter()
                .any(|r| r.iter().any(|e| expr_references_temp_catalog(e, db_set))),
            SelectCore::Select {
                projection,
                from,
                selection,
                group_by,
                having,
                windows,
                ..
            } => {
                for rc in projection {
                    if let ResultColumn::Expr { expr, .. } = rc
                        && expr_references_temp_catalog(expr, db_set)
                    {
                        return true;
                    }
                }
                if let Some(fc) = from {
                    let tos_refs = |tos: &TableOrSubquery| -> bool {
                        match tos {
                            TableOrSubquery::Table { name, .. } => matches!(
                                db_set.resolve_catalog_table(name),
                                Ok(Some(DatabaseId::TEMP))
                            ),
                            TableOrSubquery::TableFunction { args, .. } => {
                                args.iter().any(|a| expr_references_temp_catalog(a, db_set))
                            }
                            TableOrSubquery::Subquery { query, .. } => {
                                select_references_temp_catalog(query, db_set)
                            }
                        }
                    };
                    if tos_refs(&fc.head) {
                        return true;
                    }
                    for j in &fc.joins {
                        if tos_refs(&j.right) {
                            return true;
                        }
                        if let Some(sqliters_syntax::JoinConstraint::On(ref e)) = j.constraint
                            && expr_references_temp_catalog(e, db_set)
                        {
                            return true;
                        }
                    }
                }
                if let Some(w) = selection
                    && expr_references_temp_catalog(w, db_set)
                {
                    return true;
                }
                if group_by
                    .iter()
                    .any(|g| expr_references_temp_catalog(g, db_set))
                {
                    return true;
                }
                if let Some(h) = having
                    && expr_references_temp_catalog(h, db_set)
                {
                    return true;
                }
                if windows
                    .iter()
                    .any(|(_, ws)| window_spec_references_temp_catalog(ws, db_set))
                {
                    return true;
                }
                false
            }
        }
    };
    if core_refs(&sel.body.head)
        || sel.body.compounds.iter().any(|(_, c)| core_refs(c))
        || sel
            .order_by
            .iter()
            .any(|ob| expr_references_temp_catalog(&ob.expr, db_set))
    {
        return true;
    }
    if let Some(ref lim) = sel.limit {
        if expr_references_temp_catalog(&lim.limit, db_set) {
            return true;
        }
        if let Some(ref off) = lim.offset
            && expr_references_temp_catalog(off, db_set)
        {
            return true;
        }
    }
    false
}

fn expr_references_temp_catalog(expr: &Expr, db_set: &DatabaseSet) -> bool {
    match expr {
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => expr_references_temp_catalog(inner, db_set),
        Expr::Binary { left, right, .. } => {
            expr_references_temp_catalog(left, db_set)
                || expr_references_temp_catalog(right, db_set)
        }
        Expr::Between {
            expr: v, low, high, ..
        } => {
            expr_references_temp_catalog(v, db_set)
                || expr_references_temp_catalog(low, db_set)
                || expr_references_temp_catalog(high, db_set)
        }
        Expr::InList { expr: v, list, .. } => {
            expr_references_temp_catalog(v, db_set)
                || list
                    .iter()
                    .any(|item| expr_references_temp_catalog(item, db_set))
        }
        Expr::InSubquery {
            expr: v, subquery, ..
        } => {
            expr_references_temp_catalog(v, db_set)
                || select_references_temp_catalog(subquery, db_set)
        }
        Expr::InTable { table, .. } => matches!(
            db_set.resolve_catalog_table(table),
            Ok(Some(DatabaseId::TEMP))
        ),
        Expr::Exists { subquery, .. } | Expr::Subquery(subquery) => {
            select_references_temp_catalog(subquery, db_set)
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            operand
                .as_ref()
                .is_some_and(|e| expr_references_temp_catalog(e, db_set))
                || branches.iter().any(|(w, t)| {
                    expr_references_temp_catalog(w, db_set)
                        || expr_references_temp_catalog(t, db_set)
                })
                || else_expr
                    .as_ref()
                    .is_some_and(|e| expr_references_temp_catalog(e, db_set))
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            let args_ref = args.all_exprs().any(|e| expr_references_temp_catalog(e, db_set));
            args_ref
                || filter
                    .as_ref()
                    .is_some_and(|f| expr_references_temp_catalog(f, db_set))
                || matches!(over, Some(WindowRef::Spec(ws)) if window_spec_references_temp_catalog(ws, db_set))
        }
        Expr::RowValue(items) => items
            .iter()
            .any(|e| expr_references_temp_catalog(e, db_set)),
        _ => false,
    }
}

fn window_spec_references_temp_catalog(ws: &WindowSpec, db_set: &DatabaseSet) -> bool {
    ws.partition_by
        .iter()
        .any(|pe| expr_references_temp_catalog(pe, db_set))
        || ws
            .order_by
            .iter()
            .any(|ob| expr_references_temp_catalog(&ob.expr, db_set))
}

fn from_clause_references_temp_catalog(fc: &FromClause, db_set: &DatabaseSet) -> bool {
    let tos_refs = |tos: &TableOrSubquery| -> bool {
        match tos {
            TableOrSubquery::Table { name, .. } => matches!(
                db_set.resolve_catalog_table(name),
                Ok(Some(DatabaseId::TEMP))
            ),
            TableOrSubquery::TableFunction { args, .. } => {
                args.iter().any(|a| expr_references_temp_catalog(a, db_set))
            }
            TableOrSubquery::Subquery { query, .. } => {
                select_references_temp_catalog(query, db_set)
            }
        }
    };
    if tos_refs(&fc.head) {
        return true;
    }
    for j in &fc.joins {
        if tos_refs(&j.right) {
            return true;
        }
        if let Some(sqliters_syntax::JoinConstraint::On(ref e)) = j.constraint
            && expr_references_temp_catalog(e, db_set)
        {
            return true;
        }
    }
    false
}

fn stmt_references_temp_catalog(stmt: &Stmt, db_set: &DatabaseSet) -> bool {
    match stmt {
        Stmt::Explain { .. } => false,
        Stmt::Select(sel) => select_references_temp_catalog(sel, db_set),
        Stmt::CreateTableAs { query, .. } => select_references_temp_catalog(query, db_set),
        Stmt::Insert(ins) => {
            matches!(
                db_set.resolve_catalog_table(&ins.table),
                Ok(Some(DatabaseId::TEMP))
            ) || ins
                .ctes
                .iter()
                .any(|c| select_references_temp_catalog(&c.query, db_set))
                || match &ins.source {
                    InsertSource::Select(sel) => select_references_temp_catalog(sel, db_set),
                    InsertSource::Values(rows) => rows
                        .iter()
                        .any(|r| r.iter().any(|e| expr_references_temp_catalog(e, db_set))),
                    InsertSource::DefaultValues => false,
                }
                || ins.upsert_clauses.iter().any(|uc| {
                    uc.target.as_ref().is_some_and(|t| {
                        t.columns.iter().any(|ic| {
                            ic.expr
                                .as_ref()
                                .is_some_and(|e| expr_references_temp_catalog(e, db_set))
                        }) || t
                            .where_clause
                            .as_ref()
                            .is_some_and(|w| expr_references_temp_catalog(w, db_set))
                    }) || match &uc.action {
                        UpsertAction::DoNothing => false,
                        UpsertAction::DoUpdate {
                            assignments,
                            where_clause,
                        } => {
                            assignments
                                .iter()
                                .any(|a| expr_references_temp_catalog(&a.expr, db_set))
                                || where_clause
                                    .as_ref()
                                    .is_some_and(|w| expr_references_temp_catalog(w, db_set))
                        }
                    }
                })
                || ins.returning.iter().any(|rc| {
                    matches!(rc, ResultColumn::Expr { expr, .. } if expr_references_temp_catalog(expr, db_set))
                })
        }
        Stmt::Update(upd) => {
            matches!(
                db_set.resolve_catalog_table(&upd.table),
                Ok(Some(DatabaseId::TEMP))
            ) || upd
                .ctes
                .iter()
                .any(|c| select_references_temp_catalog(&c.query, db_set))
                || upd
                    .assignments
                    .iter()
                    .any(|a| expr_references_temp_catalog(&a.expr, db_set))
                || upd
                    .from
                    .as_ref()
                    .is_some_and(|fc| from_clause_references_temp_catalog(fc, db_set))
                || upd
                    .selection
                    .as_ref()
                    .is_some_and(|w| expr_references_temp_catalog(w, db_set))
                || upd.returning.iter().any(|rc| {
                    matches!(rc, ResultColumn::Expr { expr, .. } if expr_references_temp_catalog(expr, db_set))
                })
        }
        Stmt::Delete(del) => {
            matches!(
                db_set.resolve_catalog_table(&del.table),
                Ok(Some(DatabaseId::TEMP))
            ) || del
                .ctes
                .iter()
                .any(|c| select_references_temp_catalog(&c.query, db_set))
                || del
                    .selection
                    .as_ref()
                    .is_some_and(|w| expr_references_temp_catalog(w, db_set))
                || del.returning.iter().any(|rc| {
                    matches!(rc, ResultColumn::Expr { expr, .. } if expr_references_temp_catalog(expr, db_set))
                })
        }
        // pragma.c:457: a pragma on the temp database opens it (sqlite3OpenTempDatabase);
        // integrity_check / quick_check without a schema verify every database
        // (sqlite3CodeVerifySchema(pParse, 1) opens temp, build.c:5447)
        Stmt::Pragma { schema, name, .. } => {
            schema.as_deref().is_some_and(|s| s.eq_ignore_ascii_case("temp"))
                || (schema.is_none()
                    && (name.eq_ignore_ascii_case("integrity_check") || name.eq_ignore_ascii_case("quick_check")))
        }
        _ => false,
    }
}

/// pragma.c:setAllPagerFlags. Pending global flags are applied only in autocommit.
fn apply_all_pragma_pager_flags(inner: &mut ConnectionInner) {
    use sqliters_codegen::consts::{SQLITE_FullFSync, SQLITE_CkptFullFSync};
    if inner.explicit_tx || inner.implicit_savepoint_tx { return; }
    let flags = inner.db_set.c_flags_toggled();
    let spill = inner.db_set.cache_spill;
    for slot in inner.db_set.slots_mut() {
        if let Some(bt) = slot.btree.as_mut() {
            bt.set_cache_spill(spill);
            bt.pager_mut().set_full_sync_flags(flags & SQLITE_FullFSync != 0, flags & SQLITE_CkptFullFSync != 0);
        }
    }
}

/// pragma.c:1158–1204 and :2733: apply the generator's prepare-time changes even
/// under EXPLAIN. OP_Expire still belongs to execution, as in C.
fn apply_codegen_pragma_effects(inner: &mut ConnectionInner) -> Result<()> {
    if cgen::take_c_temp_opened() && !inner.db_set.is_temp_open() {
        let enc = inner.effective_encoding();
        inner.db_set.ensure_temp_open(enc, inner.writable_schema)?;
    }
    for (i_db, table) in cgen::take_c_rowest_clamped() {
        if let Some(slot) = inner.db_set.slot_mut(DatabaseId(i_db)) { slot.c_rowest_tables.insert(table); }
    }
    use sqliters_codegen::consts::*;
    use sqliters_codegen::pragma::PrepareEffect;
    for effect in cgen::take_c_pragma_effects() {
        match effect {
            PrepareEffect::AnalysisLimit(n) => inner.db_set.set_analysis_limit(n),
            PrepareEffect::MmapSize { i_db, limit } => {
                if i_db.is_none() { inner.db_set.mmap_limit = limit; }
                for (id, slot) in inner.db_set.slots_mut().iter_mut().enumerate().rev() {
                    if i_db.is_none_or(|target| target == id)
                        && let Some(bt) = slot.btree.as_mut()
                    { bt.pager_mut().set_mmap_limit(limit); }
                }
            }
            PrepareEffect::LikeFunctions(case_sensitive) => {
                let active = inner.activity.summary_excluding(HandleId(0), &inner.db_set).other_active != 0;
                for arity in [2, 3] {
                    if inner.functions.register_c_like(arity, case_sensitive, active) {
                        inner.db_set.c_expire_all();
                    }
                }
                inner.db_set.set_c_case_sensitive_like(true);
            }
            PrepareEffect::WorkerThreads(n) => inner.db_set.worker_threads_limit = n,
            PrepareEffect::ShrinkMemory => {
                // main.c:922–928: release every open pager, including TEMP and
                // attached databases, regardless of the PRAGMA's schema name.
                for slot in inner.db_set.slots_mut() {
                    if let Some(bt) = slot.btree.as_mut() { bt.shrink_memory(); }
                }
            }
            PrepareEffect::BusyTimeout(n) => {
                inner.busy_policy = if n > 0 {
                    BusyPolicy::TimeoutMs(n as u64, Arc::clone(inner.db_set.disk_vfs()))
                } else {
                    BusyPolicy::None
                };
            }
            PrepareEffect::WalAutocheckpoint(n) => {
                inner.db_set.set_wal_autocheckpoint(&mut inner.wal_autocheckpoint_threshold, n);
            }
            PrepareEffect::Encoding(enc) => {
                let enc = match enc { 2 => TextEncoding::Utf16Le, 3 => TextEncoding::Utf16Be, _ => TextEncoding::Utf8 };
                inner.set_prepared_connection_encoding(enc);
                inner.advisory_expire_generation += 1;
            }
            PrepareEffect::TempStore(mode) => {
                let mode = match mode { 1 => TempStoreMode::File, 2 => TempStoreMode::Memory, _ => TempStoreMode::Default };
                let auto_commit = !(inner.explicit_tx || inner.implicit_savepoint_tx);
                if inner.db_set.set_sql_temp_store(mode, auto_commit)? {
                    inner.schema_generation += 1;
                    inner.v1_expire_generation += 1;
                }
            }
            PrepareEffect::TempStoreDirectory(directory) => {
                let auto_commit = inner.is_autocommit();
                if inner.db_set.set_temp_store_directory(directory, auto_commit)? {
                    inner.schema_generation += 1;
                    inner.v1_expire_generation += 1;
                }
            }
            PrepareEffect::LockingMode { i_db, mode } => {
                let mode = if mode == 0 { LockingMode::Normal } else { LockingMode::Exclusive };
                if let Some(id) = i_db {
                    if let Some(bt) = inner.db_set.slot_mut(DatabaseId(id)).and_then(|s| s.btree.as_mut()) {
                        bt.set_locking_mode(mode);
                    }
                } else {
                    inner.default_locking_mode = mode;
                    for (id, slot) in inner.db_set.slots_mut().iter_mut().enumerate() {
                        if id != 1 && let Some(bt) = slot.btree.as_mut() { bt.set_locking_mode(mode); }
                    }
                }
            }
            PrepareEffect::CacheSpill { i_db, size, enabled } => {
                if let Some(n) = size
                    && let Some(bt) = inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut())
                { bt.set_spill_size(n); }
                inner.db_set.cache_spill = enabled;
                apply_all_pragma_pager_flags(inner);
            }
            PrepareEffect::CacheSize { i_db, size } => {
                inner.db_set.set_pragma_cache_size(DatabaseId(i_db), size);
            }
            PrepareEffect::JournalSizeLimit { i_db, limit } => {
                if let Some(bt) = inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) {
                    bt.pager_mut().set_journal_size_limit(limit);
                }
            }
            PrepareEffect::SecureDelete { i_db, mode } => {
                for (i, slot) in inner.db_set.slots_mut().iter_mut().enumerate() {
                    if i_db.is_none_or(|target| target == i) {
                        if let Some(bt) = slot.btree.as_mut() { bt.secure_delete(Some(mode)); }
                    }
                }
            }
            PrepareEffect::AutoVacuum { i_db, mode } => {
                let mode = match mode { 1 => AutoVacuumMode::Full, 2 => AutoVacuumMode::Incremental, _ => AutoVacuumMode::None };
                inner.db_set.next_auto_vacuum = Some(mode);
                if let Some(bt) = inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) {
                    let _ = bt.set_configured_auto_vacuum(mode);
                }
            }
            PrepareEffect::PageSize { i_db, size } => {
                inner.db_set.next_page_size = size;
                if let Some(bt) = inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) {
                    bt.pager_mut().set_pragma_page_size(size);
                }
            }
            PrepareEffect::Synchronous { i_db, level } => {
                if let Some(bt) = inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) {
                    bt.set_synchronous(level);
                }
                apply_all_pragma_pager_flags(inner);
            }
            PrepareEffect::Flags { flags, reset_deferred, reset_schema } => {
                let defaults = sqliters_codegen::Db::new(&sqliters_codegen::NoHost).flags;
                let mask = sqliters_codegen::pragma::flag_masks().fold(0, |a, b| a | b);
                inner.db_set.set_c_pragma_flags_at_prepare(flags ^ defaults, mask);
                inner.foreign_keys = flags & SQLITE_ForeignKeys != 0;
                inner.recursive_triggers = flags & SQLITE_RecTriggers != 0;
                inner.legacy_alter_table = flags & SQLITE_LegacyAlter != 0;
                inner.count_changes = flags & SQLITE_CountRows != 0;
                inner.db_set.set_writable_schema_flag(flags & SQLITE_WriteSchema != 0);
                inner.writable_schema = inner.db_set.writable_schema_effective();
                inner.db_set.set_trusted_schema(flags & SQLITE_TrustedSchema != 0);
                inner.db_set.set_cell_size_check(flags & SQLITE_CellSizeCk != 0);
                inner.db_set.cache_spill = flags & SQLITE_CacheSpill != 0;
                apply_all_pragma_pager_flags(inner);
                for slot in inner.db_set.slots_mut() {
                    if let Some(bt) = slot.btree.as_mut() { bt.set_writable_schema(inner.writable_schema); }
                }
                if reset_deferred { inner.deferred_fk_suspects.clear(); }
                if reset_schema {
                    inner.db_set.c_reset_all_schemas();
                    for slot in inner.db_set.slots_mut() {
                        if let Some(bt) = slot.btree.as_mut() { bt.reset_schema_cache_initialization(); }
                        slot.schema = Schema::default();
                    }
                    inner.schema_generation += 1;
                    inner.v1_expire_generation += 1;
                }
            }
        }
    }
    Ok(())
}

#[allow(non_upper_case_globals)]
/// Reuse C's parser diagnostics when legacy preparation has already rejected a statement.
fn refine_prepare_error(
    inner: &mut ConnectionInner,
    stmt: Option<&Stmt>,
    sql: &str,
    mut error: SqliteError,
) -> SqliteError {
    if error.code != ErrorCode::Error {
        return error;
    }
    if let Some(Stmt::Select(select)) = stmt {
        if let Some(diagnostic) = vdbe_host::scalar_when_row_subquery_error(inner, select, sql, &error.message) {
            return diagnostic;
        }
        // The AST stores a MATCH operator without its spelling. Recover an unambiguous
        // token for the masked function diagnostic without preparing the virtual scan again.
        let masked_match = inner.functions.scalar_mask_matches("match", Some(2))
            && matches!(&select.body.head, SelectCore::Select {
                selection: Some(Expr::Like { op: sqliters_syntax::LikeOp::Match, escape: None, .. }),
                ..
            });
        let diagnostic = match error.message.as_str() {
            "no such function: match" => Some(("no such function: ", "")),
            "wrong number of arguments to function match()" => {
                Some(("wrong number of arguments to function ", "()"))
            }
            _ => None,
        };
        if masked_match && let Some((prefix, suffix)) = diagnostic
            && let Ok(tokens) = sqliters_syntax::tokenize(sql)
        {
            let mut matches = tokens.iter().filter(|token| token.kind == sqliters_syntax::TokenKind::Match);
            if let (Some(token), None) = (matches.next(), matches.next()) {
                error.message = format!("{prefix}{}{suffix}", token.text);
                return error.with_offset(token.offset);
            }
        }
        return prepare_name_error_offset(inner, sql, error, |_| true);
    }
    // sqlite3TwoPartName reports the original token, before PRAGMA authorization.
    if error.message.starts_with("unknown database ")
        && matches!(stmt, Some(Stmt::Pragma { schema: Some(_), .. }))
        && let sqliters_codegen::PrepareResult::Error { code, message, offset } =
            cgen::c_prepare_diagnostic(inner, sql)
        && code == error.extended_code
        && message.starts_with("unknown database ")
        && let Ok(offset) = usize::try_from(offset)
    {
        return SqliteError::with_extended(code, message).with_offset(offset);
    }
    if inner.authorizer.is_some() {
        return error;
    }
    // ALTER TABLE ... ADD CHECK / ALTER ... DROP|SET NOT NULL: C's generator decides the offset
    // (alterFindCol's "no such column: %s" has none; the CHECK expression's resolution
    // reports the offending node).
    if let Some(Stmt::AlterTable { action, .. }) = stmt
        && matches!(
            action,
            sqliters_syntax::AlterTableAction::AddCheck { .. }
                | sqliters_syntax::AlterTableAction::DropNotNull(_)
                | sqliters_syntax::AlterTableAction::SetNotNull { .. }
        )
        && error.offset.is_none()
    {
        if let sqliters_codegen::PrepareResult::Error { code, message, offset } =
            cgen::c_prepare_diagnostic(inner, sql)
            && code == error.extended_code
            && message == error.message
        {
            return error.with_offset(usize::try_from(offset).unwrap_or(SqliteError::NO_OFFSET));
        }
        return error;
    }
    if matches!(stmt, Some(Stmt::CreateTable(_))) && error.message.starts_with("no such column: ") {
        return prepare_name_error_offset(inner, sql, error, |_| true);
    }
    let has_returning = match stmt {
        Some(Stmt::Insert(insert)) => !insert.returning.is_empty(),
        Some(Stmt::Update(update)) => !update.returning.is_empty(),
        Some(Stmt::Delete(delete)) => !delete.returning.is_empty(),
        _ => false,
    };
    if has_returning
        && error.message.strip_prefix("no such column: ").is_some_and(|name| name.contains('.'))
    {
        return prepare_name_error_offset(inner, sql, error, |offset| {
            returning_qualified_column_offset(sql, offset)
        });
    }
    // sqlite3StartTable uses the original input token and its byte offset.
    let create_name = matches!(
        stmt,
        Some(Stmt::CreateTable(_) | Stmt::CreateTableAs { .. } | Stmt::CreateView(_))
    ) && (error.message.starts_with("unknown database ")
        || (error.message.ends_with(" already exists")
            && (error.message.starts_with("table ") || error.message.starts_with("view "))));
    // sqlite3Insert checks view writability and the INSERT source before rejecting UPSERT.
    let view_upsert = error.message == "cannot UPSERT a view"
        && matches!(stmt, Some(Stmt::Insert(ins))
            if !ins.upsert_clauses.is_empty()
                && ins.returning.is_empty()
                && inner.db_set.find_view_in_set(&ins.table).is_some());
    if !create_name && !view_upsert {
        return error;
    }
    let (result, _, loaded) = cgen::c_prepare_quiet(inner, sql);
    if let Err(e) = apply_codegen_pragma_effects(inner) {
        return e;
    }
    let sqliters_codegen::PrepareResult::Error { code, message, offset } = result else {
        return error;
    };
    if loaded {
        inner.db_set.c_mark_schemas_loaded();
    }
    SqliteError::with_extended(code, message)
        .with_offset(usize::try_from(offset).unwrap_or(SqliteError::NO_OFFSET))
}

/// Add the parser's byte offset when the C and legacy resolvers agree about
/// the column or function diagnostic.
fn prepare_name_error_offset(
    inner: &ConnectionInner,
    sql: &str,
    error: SqliteError,
    accepts_offset: impl FnOnce(usize) -> bool,
) -> SqliteError {
    let column_error = error.message.starts_with("no such column: ")
        || error.message.starts_with("ambiguous column name: ");
    if error.offset.is_some()
        || (column_error && inner.authorizer.is_some())
        || !(column_error
            || error.message.starts_with("wrong number of arguments to function ")
            || error.message.starts_with("no such function: "))
    {
        return error;
    }
    if let sqliters_codegen::PrepareResult::Error { code, message, offset } =
        cgen::c_prepare_diagnostic(inner, sql)
        && code == error.extended_code
        && (message == error.message
            || (!column_error && message.eq_ignore_ascii_case(&error.message)))
        && let Ok(offset) = usize::try_from(offset)
        && accepts_offset(offset)
    {
        if column_error {
            error.with_offset(offset)
        } else {
            SqliteError::with_extended(code, message).with_offset(offset)
        }
    } else {
        error
    }
}

/// The resolver points to the first token of a qualified name. Use the
/// parsed statement's top-level RETURNING marker to check its ownership.
fn returning_qualified_column_offset(sql: &str, offset: usize) -> bool {
    use sqliters_syntax::{TokenKind, tokenize};

    let Ok(tokens) = tokenize(sql) else { return false };
    let Some(index) = tokens.iter().position(|token| token.offset == offset) else { return false };
    if tokens.get(index + 1).map(|token| token.kind) != Some(TokenKind::Dot) {
        return false;
    }
    let mut depth = 0usize;
    for token in &tokens[..index] {
        match token.kind {
            TokenKind::Lp => depth += 1,
            TokenKind::Rp => depth = depth.saturating_sub(1),
            TokenKind::Returning if depth == 0 => return true,
            _ => {}
        }
    }
    false
}

/// The parser actions for generated columns reject constraints in SQL order,
/// before name resolution of the generated expression or any statement writes.
fn check_create_generated_column_errors(
    inner: &mut ConnectionInner,
    stmt: Option<&Stmt>,
    sql: &str,
) -> Result<()> {
    use sqliters_syntax::ColumnConstraint;

    let Some(Stmt::CreateTable(table)) = stmt else {
        return Ok(());
    };
    // (also a CHECK that sqlite3EndTable's NC_IsCheck resolution rejects: a parameter or a
    // subquery, reported with its byte offset while the statement is prepared)
    let bad_check = table.columns.iter().flat_map(|column| column.constraints.iter()).any(|c| {
        matches!(c, ColumnConstraint::Check { expr, .. }
            if crate::engine::check_constraint_not_valid(expr).is_some())
    }) || table.constraints.iter().any(|c| {
        matches!(c, sqliters_syntax::TableConstraint::Check { expr, .. }
            if crate::engine::check_constraint_not_valid(expr).is_some())
    });
    if inner.authorizer.is_some()
        || !(bad_check
            || table.columns.iter().any(|column| {
                column.constraints.iter().any(|constraint| {
                    matches!(constraint, ColumnConstraint::Generated { .. })
                })
            }))
    {
        return Ok(());
    }
    let (result, _, loaded) = cgen::c_prepare_quiet(inner, sql);
    let opened_temp = cgen::take_c_temp_opened();
    let sqliters_codegen::PrepareResult::Error { code, message, offset } = result else {
        let _ = cgen::take_c_pragma_effects();
        return Ok(());
    };
    apply_codegen_pragma_effects(inner)?;
    if opened_temp && !inner.db_set.is_temp_open() {
        let encoding = inner.effective_encoding();
        inner.db_set.ensure_temp_open(encoding, inner.writable_schema)?;
    }
    if loaded {
        inner.db_set.c_mark_schemas_loaded();
    }
    Err(SqliteError::with_extended(code, message)
        .with_offset(usize::try_from(offset).unwrap_or(SqliteError::NO_OFFSET)))
}

fn prepare_pragma_program(inner: &mut ConnectionInner, sql: &str) -> Result<Option<Box<sqliters_vdbe::vdbeaux::Program>>> {
    let (result, _, _) = cgen::c_prepare_quiet(inner, sql);
    finish_pragma_prepare(inner, result)
}

fn finish_pragma_prepare(
    inner: &mut ConnectionInner, result: sqliters_codegen::PrepareResult,
) -> Result<Option<Box<sqliters_vdbe::vdbeaux::Program>>> {
    apply_codegen_pragma_effects(inner)?;
    let program = match result {
        sqliters_codegen::PrepareResult::Program(program) => program,
        sqliters_codegen::PrepareResult::Unsupported(_) => return Ok(None),
        sqliters_codegen::PrepareResult::Error { code, message, offset } => {
            return Err(SqliteError::with_extended(code, message)
                .with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }));
        }
    };
    Ok(Some(program))
}

fn prepare_default_cache_pragma(inner: &mut ConnectionInner, stmt: Option<&Stmt>, sql: &str) -> Result<Option<i32>> {
    if !matches!(stmt, Some(Stmt::Pragma { name, value: Some(_), .. }) if name.eq_ignore_ascii_case("default_cache_size")) {
        return Ok(None);
    }
    Ok(prepare_pragma_program(inner, sql)?.and_then(|p| p.a_op.iter()
        .find(|op| op.opcode == sqliters_vdbe::opcodes::OP_SetCookie && op.p2 == 3).map(|op| op.p3)))
}

fn is_function_list_pragma(stmt: Option<&Stmt>) -> bool {
    matches!(stmt, Some(Stmt::Pragma { name, .. }) if name.eq_ignore_ascii_case("function_list"))
}

/// A data-free PRAGMA with multiple frozen rows runs on the C machine in both
/// diagnostic switch states; execution owns progress and runOnlyOnce expiry.
fn prepare_row_pragma(inner: &mut ConnectionInner, stmt: Option<&Stmt>, sql: &str)
    -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>>
{
    let defer_query = matches!(stmt, Some(Stmt::Pragma { name, value: None, .. })
        if name.eq_ignore_ascii_case("defer_foreign_keys"));
    let function_list_query = !inner.authorizer.is_some() && is_function_list_pragma(stmt);
    if !defer_query && !function_list_query
        && !matches!(stmt, Some(Stmt::Pragma { name, .. }) if name.eq_ignore_ascii_case("database_list") || name.eq_ignore_ascii_case("collation_list") || name.eq_ignore_ascii_case("module_list") || name.eq_ignore_ascii_case("compile_options") || name.eq_ignore_ascii_case("case_sensitive_like") || name.eq_ignore_ascii_case("mmap_size")) {
        return Ok(None);
    }
    let Some(program) = prepare_pragma_program(inner, sql)? else { return Ok(None); };
    if program.btree_mask != 0 || sqliters_vdbe::vdbe::unsupported_reason(&program).is_some() {
        return Ok(None);
    }
    Ok(Some(Arc::new(*program)))
}

fn apply_data_free_program(artifacts: &mut CompiledArtifacts, program: &sqliters_vdbe::vdbeaux::Program) {
    artifacts.category = Some(StmtCategory::Read);
    artifacts.requires_schema = false;
    artifacts.compiled_vdbe = None;
    artifacts.compiled_fast_read = None;
    artifacts.column_names = vdbe_host::column_names(program).unwrap_or_default();
}

/// C can discard an entire comparison (e.g. WHERE 0 AND ... COLLATE missing).
/// The checked integer program also preserves C's counters in both switch states.
fn prepare_integer_collation_select(
    inner: &mut ConnectionInner, stmt: Option<&Stmt>, usage: Option<&cgen::SelectSchemaUse>, sql: &str,
) -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>> {
    if inner.authorizer.is_some() || !matches!(stmt, Some(Stmt::Select(_)))
        || !usage.is_some_and(|u| u.btree_mask == Some(0)) { return Ok(None); }
    let bytes = sql.as_bytes();
    let mut pos = 0;
    let mut collate = false;
    while pos < bytes.len() {
        let (n, token) = sqliters_codegen::tokenize::sqlite3_get_token(&bytes[pos..]);
        if n == 0 { break; }
        if token == sqliters_codegen::tk::TK_COLLATE { collate = true; break; }
        pos += n;
    }
    if !collate { return Ok(None); }
    let (result, _, _) = cgen::c_prepare_quiet(inner, sql);
    apply_codegen_pragma_effects(inner)?;
    if let sqliters_codegen::PrepareResult::Program(p) = result
        && vdbe_host::integer_program_path(&p, true)
        && sqliters_vdbe::vdbe::unsupported_reason(&p).is_none()
    { return Ok(Some(Arc::new(*p))); }
    Ok(None)
}

#[derive(Clone, Copy)]
enum PreparedAutoVacuum { NoOp, SetCookie(i32) }

fn prepare_auto_vacuum_pragma(inner: &mut ConnectionInner, stmt: Option<&Stmt>, sql: &str) -> Result<Option<PreparedAutoVacuum>> {
    if !matches!(stmt, Some(Stmt::Pragma { name, value: Some(_), .. }) if name.eq_ignore_ascii_case("auto_vacuum")) {
        return Ok(None);
    }
    Ok(prepare_pragma_program(inner, sql)?.map(|p| p.a_op.iter()
        .find(|op| op.opcode == sqliters_vdbe::opcodes::OP_SetCookie && op.p2 == 7)
        .map_or(PreparedAutoVacuum::NoOp, |op| PreparedAutoVacuum::SetCookie(op.p3))))
}

#[allow(non_upper_case_globals)]
fn prepare_constant_pragma(
    inner: &mut ConnectionInner, stmt: Option<&Stmt>, sql: &str, row_program: bool,
) -> Result<Option<Box<QueryOutput>>> {
    use sqliters_vdbe::opcodes::{OP_Int64, OP_Integer, OP_String8};
    let Some(Stmt::Pragma { schema, name, value }) = stmt else { return Ok(None); };
    if !inner.authorizer.is_some() {
        let db = match inner.db_set.resolve_schema_or_err(schema.as_deref()) {
            Ok(db) => db,
            Err(error) => {
                // sqlite3Pragma -> sqlite3TwoPartName: "unknown database %T", the qualifier
                // as written (quotes included), at its offset
                if let sqliters_codegen::PrepareResult::Error { code, message, offset } =
                    cgen::c_prepare_diagnostic(inner, sql)
                    && code == error.extended_code
                    && message.starts_with("unknown database ")
                    && let Ok(offset) = usize::try_from(offset)
                {
                    return Err(SqliteError::with_extended(code, message).with_offset(offset));
                }
                return Err(error);
            }
        };
        let value = value.as_ref().map(engine::pragma_to_string);
        if let Some(result) = inner.db_set.pragma_file_control(db, name, value.as_deref())? {
            return Ok(Some(Box::new(QueryOutput {
                column_names: vec![result.clone()],
                rows: vec![vec![Value::Text(result)]],
            })));
        }
    }
    if name.eq_ignore_ascii_case("function_list") {
        if row_program {
            return Ok(None);
        }
        if schema.is_some() {
            // Resolve the qualifier before authorization and preserve its SQL error offset.
            let _ = prepare_pragma_program(inner, sql)?;
        }
        if inner.authorizer.is_some() {
            return Ok(None);
        }
        // pragmaFunclistLine emits literal rows as the direct statement is prepared.
        return Ok(Some(Box::new(engine::pragma_function_list(&inner.functions))));
    }
    if name.eq_ignore_ascii_case("auto_vacuum") && value.is_some() { return Ok(None); }
    if !sqliters_codegen::pragma::prepare_constant(name) {
        return Ok(None);
    }
    let Some(program) = prepare_pragma_program(inner, sql)? else { return Ok(None); };
    let columns = program.a_col_name.iter().take(program.n_res_column as usize).map(|s| s.clone().unwrap_or_default()).collect();
    let mut rows = Vec::new();
    if program.n_res_column != 0 {
        let Some(op) = program.a_op.iter().find(|op| matches!(op.opcode, OP_Integer | OP_Int64 | OP_String8) && op.p2 == 1) else { return Ok(None); };
        let value = match op.opcode {
            OP_Integer => Value::Integer(i64::from(op.p1)),
            OP_Int64 => Value::Integer(sqliters_vdbe::vdbeaux::int32_to_64(op.p1, op.p3)),
            OP_String8 => {
                use sqliters_vdbe::vdbeaux::P4;
                let s = match &op.p4 {
                    P4::Static(s) => (*s).to_owned(),
                    P4::Dynamic(s) => { let Ok(s) = String::from_utf8(s.clone()) else { return Ok(None); }; s },
                    _ => return Ok(None),
                };
                Value::Text(s)
            }
            _ => unreachable!(),
        };
        rows.push(vec![value]);
    }
    Ok(Some(Box::new(QueryOutput { column_names: columns, rows })))
}

/// Called only after the engine has authorized this direct PRAGMA. A denied
/// compilation returned its error already; an absent AST here is SQLITE_IGNORE.
fn prepare_authorized_function_list(
    inner: &mut ConnectionInner,
    original: Option<&Stmt>,
    sql: &str,
    artifacts: &mut CompiledArtifacts,
    prepared: &mut Option<Box<QueryOutput>>,
) -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>> {
    use sqliters_codegen::pragma::FunctionListAuthorization;
    if !inner.authorizer.is_some() || !is_function_list_pragma(original) {
        return Ok(None);
    }
    let decision = match artifacts.stmt.as_ref() {
        Some(stmt) if is_function_list_pragma(Some(stmt)) => FunctionListAuthorization::Allow,
        None => FunctionListAuthorization::Ignore,
        Some(_) => return Ok(None),
    };
    let result = cgen::c_prepare_authorized_function_list(inner, sql, decision);
    let expected_columns = match decision {
        FunctionListAuthorization::Allow => 6,
        FunctionListAuthorization::Ignore => 0,
    };
    let program = finish_pragma_prepare(inner, result)?.filter(|program| {
        program.read_only && !program.b_is_reader && program.btree_mask == 0
            && program.n_res_column == expected_columns
            && sqliters_vdbe::vdbe::unsupported_reason(program).is_none()
    });
    if let Some(program) = program {
        // Preserve the original identity for reset diagnostics, even when the
        // authorized program is the empty SQLITE_IGNORE program.
        if artifacts.stmt.is_none() {
            artifacts.stmt = original.cloned();
        }
        apply_data_free_program(artifacts, &program);
        artifacts.category = Some(StmtCategory::NoLockPragma);
        return Ok(Some(Arc::new(*program)));
    }
    *prepared = Some(Box::new(match decision {
        FunctionListAuthorization::Allow => engine::pragma_function_list(&inner.functions),
        FunctionListAuthorization::Ignore => QueryOutput::default(),
    }));
    Ok(None)
}

fn apply_prepared_pragma(
    artifacts: &mut CompiledArtifacts,
    prepared: &mut Option<Box<QueryOutput>>,
    original: Option<&Stmt>,
) {
    let Some(out) = prepared else { return; };
    if artifacts.stmt.is_none() {
        // SQLITE_IGNORE retains the PRAGMA's run-once lifecycle with an empty program.
        artifacts.stmt = original.cloned();
        **out = QueryOutput::default();
    }
    artifacts.category = Some(StmtCategory::NoLockPragma);
    artifacts.column_names = out.column_names.clone();
}

fn apply_prepare_auto_vacuum_pragma(
    inner: &mut ConnectionInner,
    artifacts: &mut CompiledArtifacts,
    prepared: Option<PreparedAutoVacuum>,
) {
    if let Some(p) = prepared {
        artifacts.category = Some(match p { PreparedAutoVacuum::NoOp => StmtCategory::NoLockPragma, PreparedAutoVacuum::SetCookie(_) => StmtCategory::Write });
        return;
    }
    // Authorizer contexts still use the engine's compiler. Apply the same prepare decision.
    if let Some(Stmt::Pragma { schema, name, value: Some(pv) }) = &artifacts.stmt
        && name.eq_ignore_ascii_case("auto_vacuum")
    {
        let id = schema.as_deref().map_or(Some(DatabaseId::MAIN), |s| inner.db_set.find_db_id(s));
        let mode = parse_auto_vacuum_pragma(pv);
        inner.db_set.next_auto_vacuum = Some(mode);
        let ok = id.and_then(|id| inner.db_set.slot_mut(id)).and_then(|s| s.btree.as_mut())
            .is_some_and(|bt| bt.set_configured_auto_vacuum(mode));
        artifacts.category = Some(if ok && mode != AutoVacuumMode::None { StmtCategory::Write } else { StmtCategory::NoLockPragma });
    }
}

fn target_write_db_for_stmt(stmt: &Stmt, db_set: &DatabaseSet) -> Option<DatabaseId> {
    let resolve_qn_table = |qn: &QualifiedName| -> Option<DatabaseId> {
        if let Some(ref s) = qn.schema {
            db_set.find_db_id(s)
        } else if let Ok(Some(cat_db)) = db_set.resolve_catalog_table(qn) {
            Some(cat_db)
        } else {
            db_set
                .find_relation_in_set(qn)
                .ok()
                .flatten()
                .map(|(id, _)| id)
                .or(Some(DatabaseId::MAIN))
        }
    };
    let resolve_dml_target = |qn: &QualifiedName| -> Option<DatabaseId> {
        if let Ok(Some(cat_db)) = db_set.resolve_catalog_table(qn) {
            return Some(cat_db);
        }
        if let Some((id, _)) = db_set.find_virtual_table_in_set(qn) {
            return Some(id);
        }
        match db_set.find_relation_in_set(qn) {
            // `if (!isView) sqlite3BeginWriteOperation(...)` (`insert.c:1058`): DML on a `VIEW`
            // does NOT pre-acquire a `Write` transaction on the view's database!
            Ok(Some((_, ResolvedRelation::View(_)))) => None,
            Ok(Some((id, ResolvedRelation::Table(_)))) => Some(id),
            _ => {
                if let Some(ref s) = qn.schema {
                    db_set.find_db_id(s)
                } else {
                    Some(DatabaseId::MAIN)
                }
            }
        }
    };
    match stmt {
        Stmt::Insert(ins) => resolve_dml_target(&ins.table),
        Stmt::Update(upd) => resolve_dml_target(&upd.table),
        Stmt::Delete(del) => resolve_dml_target(&del.table),
        Stmt::CreateVirtualTable { name, .. } => {
            if let Some(ref s) = name.schema {
                db_set.find_db_id(s)
            } else {
                Some(DatabaseId::MAIN)
            }
        }
        Stmt::CreateTable(ct) => {
            if ct.temp {
                Some(DatabaseId::TEMP)
            } else if let Some(ref s) = ct.name.schema {
                db_set.find_db_id(s)
            } else {
                Some(DatabaseId::MAIN)
            }
        }
        Stmt::CreateTableAs { temp, name, .. } => {
            if *temp {
                Some(DatabaseId::TEMP)
            } else if let Some(ref s) = name.schema {
                db_set.find_db_id(s)
            } else {
                Some(DatabaseId::MAIN)
            }
        }
        Stmt::CreateView(cv) => {
            if cv.temp {
                Some(DatabaseId::TEMP)
            } else if let Some(ref s) = cv.name.schema {
                db_set.find_db_id(s)
            } else {
                Some(DatabaseId::MAIN)
            }
        }
        Stmt::CreateTrigger(ct) => {
            if ct.temp {
                Some(DatabaseId::TEMP)
            } else if let Some(ref s) = ct.name.schema {
                db_set.find_db_id(s)
            } else if matches!(
                db_set.find_relation_in_set(&ct.on_table),
                Ok(Some((DatabaseId::TEMP, _)))
            ) {
                Some(DatabaseId::TEMP)
            } else {
                Some(DatabaseId::MAIN)
            }
        }
        Stmt::DropTrigger { name, .. } => db_set
            .find_trigger_in_set(name)
            .map(|(id, _)| id)
            .or_else(|| name.schema.as_deref().and_then(|s| db_set.find_db_id(s)))
            .or(Some(DatabaseId::MAIN)),
        Stmt::DropTable { name, .. }
        | Stmt::DropView { name, .. }
        | Stmt::AlterTable { table: name, .. } => resolve_qn_table(name),
        Stmt::CreateIndex(ci) => {
            if let Some(ref s) = ci.name.schema {
                db_set.find_db_id(s)
            } else {
                db_set
                    .find_relation_in_set(&QualifiedName::unqualified(ci.table_name.clone()))
                    .ok()
                    .flatten()
                    .map(|(id, _)| id)
                    .or(Some(DatabaseId::MAIN))
            }
        }
        Stmt::DropIndex { name, .. } => {
            if let Some(ref s) = name.schema {
                db_set.find_db_id(s)
            } else {
                db_set
                    .find_index_including_without_rowid_pk_in_set(name)
                    .map(|(id, _)| id)
                    .or(Some(DatabaseId::MAIN))
            }
        }
        Stmt::Reindex(Some(qn)) => {
            if let Some(ref s) = qn.schema {
                db_set.find_db_id(s)
            } else {
                db_set
                    .find_relation_in_set(qn)
                    .ok()
                    .flatten()
                    .map(|(id, _)| id)
                    .or_else(|| db_set.find_index_in_set(qn).map(|(id, _)| id))
            }
        }
        Stmt::Reindex(None) => None,
        Stmt::Analyze(Some(qn)) => {
            if let Some(ref s) = qn.schema {
                db_set.find_db_id(s)
            } else if let Some(id) = db_set.find_db_id(&qn.name) {
                Some(id)
            } else if let Some(id) = db_set.find_index_in_set(qn).map(|(id, _)| id) {
                Some(id)
            } else {
                db_set
                    .find_relation_in_set(qn)
                    .ok()
                    .flatten()
                    .map(|(id, _)| id)
                    .or_else(|| db_set.resolve_catalog_table(qn).ok().flatten())
            }
        }
        Stmt::Analyze(None) => Some(DatabaseId::MAIN),
        Stmt::Pragma { schema, .. } => match schema.as_deref() {
            Some(s) => db_set.find_db_id(s),
            None => Some(DatabaseId::MAIN),
        },
        _ => None,
    }
}

fn creates_temp_table(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::CreateTable(table)
        if table.temp || table.name.schema.as_deref().is_some_and(|name| name.eq_ignore_ascii_case("temp")))
}

fn is_noop_if_exists_ddl(stmt: &Stmt, db_set: &DatabaseSet) -> bool {
    match stmt {
        Stmt::CreateTable(ct) if ct.if_not_exists => target_write_db_for_stmt(stmt, db_set)
            .and_then(|id| db_set.slot(id))
            .is_some_and(|sl| {
                sl.btree.is_some()
                    && (sl.schema.find_user_table(&ct.name.name).is_some()
                        || sl.schema.find_view(&ct.name.name).is_some()
                        || sl.schema.find_virtual_table(&ct.name.name).is_some())
            }),
        Stmt::CreateVirtualTable {
            if_not_exists: true,
            name,
            ..
        } => target_write_db_for_stmt(stmt, db_set)
            .and_then(|id| db_set.slot(id))
            .is_some_and(|sl| {
                sl.btree.is_some()
                    && (sl.schema.find_user_table(&name.name).is_some()
                        || sl.schema.find_view(&name.name).is_some()
                        || sl.schema.find_virtual_table(&name.name).is_some())
            }),
        Stmt::CreateTableAs {
            if_not_exists: true,
            name,
            ..
        } => target_write_db_for_stmt(stmt, db_set)
            .and_then(|id| db_set.slot(id))
            .is_some_and(|sl| {
                sl.btree.is_some()
                    && (sl.schema.find_user_table(&name.name).is_some()
                        || sl.schema.find_view(&name.name).is_some()
                        || sl.schema.find_virtual_table(&name.name).is_some())
            }),
        Stmt::CreateView(cv) if cv.if_not_exists => target_write_db_for_stmt(stmt, db_set)
            .and_then(|id| db_set.slot(id))
            .is_some_and(|sl| {
                sl.btree.is_some()
                    && (sl.schema.find_user_table(&cv.name.name).is_some()
                        || sl.schema.find_view(&cv.name.name).is_some()
                        || sl.schema.find_virtual_table(&cv.name.name).is_some())
            }),
        Stmt::CreateTrigger(ct) if ct.if_not_exists => target_write_db_for_stmt(stmt, db_set)
            .and_then(|id| db_set.slot(id))
            .is_some_and(|sl| {
                sl.btree.is_some() && sl.schema.find_trigger(&ct.name.name).is_some()
            }),
        Stmt::CreateIndex(ci) if ci.if_not_exists => target_write_db_for_stmt(stmt, db_set)
            .and_then(|id| db_set.slot(id))
            .is_some_and(|sl| sl.btree.is_some() && sl.schema.find_index(&ci.name.name).is_some()),
        Stmt::DropTable {
            if_exists: true,
            name,
        } => {
            if let Some(ref s) = name.schema
                && db_set.find_db_id(s).is_none()
            {
                return true;
            }
            matches!(db_set.find_relation_in_set(name), Ok(None))
        }
        Stmt::DropView {
            if_exists: true,
            name,
        } => {
            if let Some(ref s) = name.schema
                && db_set.find_db_id(s).is_none()
            {
                return true;
            }
            matches!(db_set.find_relation_in_set(name), Ok(None))
        }
        Stmt::DropTrigger {
            if_exists: true,
            name,
        } => db_set.find_trigger_in_set(name).is_none(),
        Stmt::DropIndex {
            if_exists: true,
            name,
        } => {
            if let Some(ref s) = name.schema
                && db_set.find_db_id(s).is_none()
            {
                return true;
            }
            db_set
                .find_index_including_without_rowid_pk_in_set(name)
                .is_none()
        }
        _ => false,
    }
}

impl ConnectionInner {
    fn with_exec_ctx<R>(
        &mut self,
        shared: &ConnectionShared,
        summary: ActivitySummary,
        stmt_tx: &mut StmtTxTracker,
        expire_self_only: &mut bool,
        f: impl FnOnce(&mut ExecContext<'_>) -> R,
    ) -> R {
        self.with_exec_ctx_and_bindings(shared, summary, stmt_tx, expire_self_only, None, f)
    }

    fn with_exec_ctx_and_bindings<R>(
        &mut self,
        shared: &ConnectionShared,
        summary: ActivitySummary,
        stmt_tx: &mut StmtTxTracker,
        expire_self_only: &mut bool,
        read_bindings: Option<engine::ReadBindings<'_>>,
        f: impl FnOnce(&mut ExecContext<'_>) -> R,
    ) -> R {
        self.runtime.text_encoding = self.effective_encoding();
        let mut publish_fn = |rt: &VmRuntimeContext, exp: bool, imp: bool, rb: u64| {
            shared.publish_mirrors(rt, exp, imp, rb);
        };
        let prepared_functions = stmt_tx.prepared_function_generation
            .and_then(|generation| self.functions.function_registry_at(generation));
        let mut ctx = ExecContext {
            db_set: &mut self.db_set,
            connection_encoding: &mut self.connection_encoding,
            uri_enabled: shared.open_options.uri,
            is_connection_readonly: shared.is_readonly,
            runtime: &mut self.runtime,
            datetime_schema_location: None,
            read_bindings,
            interrupt_flag: &self.active_interrupt_flag,
            functions: prepared_functions.as_ref().unwrap_or(&self.functions),
            current_functions: &self.functions,
            authorizer: &mut self.authorizer,
            collations: &self.collations,
            progress: &mut self.progress,
            commit_hooks: &mut self.commit_hooks,
            mutation_pipeline: &mut self.mutation_pipeline,
            strict_subtype: self.strict_subtype,
            explicit_tx: &mut self.explicit_tx,
            implicit_savepoint_tx: &mut self.implicit_savepoint_tx,
            in_user_btree_tx: &mut self.in_user_btree_tx,
            savepoints: &mut self.savepoints,
            schema_generation: &mut self.schema_generation,
            v1_expire_generation: &mut self.v1_expire_generation,
            expire_self_only,
            schema_changed_in_tx: &mut self.schema_changed_in_tx,
            activity: summary,
            stmt_tx,
            staged_scalar_projection: None,
            foreign_keys: &mut self.foreign_keys,
            recursive_triggers: &mut self.recursive_triggers,
            legacy_alter_table: &mut self.legacy_alter_table,
            count_changes: &mut self.count_changes,
            wal_autocheckpoint_threshold: &mut self.wal_autocheckpoint_threshold,
            default_locking_mode: &mut self.default_locking_mode,
            writable_schema: &mut self.writable_schema,
            working_dir: &self.working_dir,
            busy_policy: &mut self.busy_policy,
            rollback_count: &mut self.rollback_count,
            deferred_fk_suspects: &mut self.deferred_fk_suspects,
            trace_hook: &mut self.trace_hook,
            publish_mirrors: &mut publish_fn,
        };
        let res = f(&mut ctx);
        // (`PRAGMA count_changes` runs through this context: keep the lock-free copy current)
        if shared.mirror_count_changes.load(Ordering::Relaxed) != self.count_changes {
            shared
                .mirror_count_changes
                .store(self.count_changes, Ordering::Release);
        }
        // A statement that writes nothing itself can still have made a module step statements
        // on its shadow tables (FTS5 flushing in xSavepoint / xRelease, or for an fts5vocab
        // cursor): `sqlite3_changes()`, `sqlite3_total_changes()` and
        // `sqlite3_last_insert_rowid()` read the lock-free copies.
        let total = self.runtime.total_changes + self.runtime.nested_changes;
        if shared.mirror_total_changes.load(Ordering::Relaxed) != total {
            shared.mirror_total_changes.store(total, Ordering::Release);
        }
        if shared.mirror_changes.load(Ordering::Relaxed) != self.runtime.last_changes {
            shared
                .mirror_changes
                .store(self.runtime.last_changes, Ordering::Release);
        }
        if shared.mirror_last_insert_rowid.load(Ordering::Relaxed) != self.runtime.last_insert_rowid
        {
            shared
                .mirror_last_insert_rowid
                .store(self.runtime.last_insert_rowid, Ordering::Release);
        }
        res
    }

    fn end_autocommit_started_reads(&mut self, started_mask: u16, summary: ActivitySummary) {
        if self.in_user_btree_tx || !self.is_autocommit() || started_mask == 0 {
            return;
        }
        let active_mask = summary.other_read_db_mask | summary.other_write_db_mask;
        for idx in 0..self.db_set.slot_count() {
            let bit = 1u16.checked_shl(idx as u32).unwrap_or(0);
            if (started_mask & bit) != 0
                && (active_mask & bit) == 0
                && summary.other_writers == 0
                && let Some(ref mut bt) = self.db_set.slots_mut()[idx].btree
                && bt.transaction_state() == TransactionState::Read
            {
                let _ = bt.end_read_if_unused();
            }
        }
    }

    pub(crate) fn try_fast_exec_literal_insert_step<'a>(
        &mut self,
        shared: &Arc<ConnectionShared>,
        sql: &'a str,
    ) -> Option<(Result<()>, &'a str)> {
        if !matches!(self.state, ConnectionState::Open)
            || vdbe_host::exec_switch_on()
            || self.trace_hook.is_some()
            || self.authorizer.is_some()
            || self.count_changes
            || self.writable_schema
            || self.mutation_pipeline.has_update_hook()
            || self.mutation_pipeline.is_trace_enabled()
            || !self.activity.leases.is_empty()
            || !self.db_set.open_blobs().is_empty()
            || self.db_set.vtab_registry().has_any_in_tx()
            || self.effective_encoding() != TextEncoding::Utf8
        {
            return None;
        }

        // Quick first-byte rejection before scanning: must start with `I` or `i` (`INSERT`).
        let first_byte = *sql.as_bytes().first()?;
        if first_byte != b'I' && first_byte != b'i' {
            return None;
        }

        if !self.db_set.main_slot().schema.loaded {
            return None;
        }
        if self.foreign_keys
            && self
                .db_set
                .slots()
                .iter()
                .any(|s| s.schema.tables.iter().any(|t| !t.foreign_keys.is_empty()))
        {
            return None;
        }

        let (table_name, n_args, tail) = parse_simple_literal_insert_prefix(
            sql,
            &mut self.lit_insert_params,
            &mut self.lit_insert_shapes,
        )?;

        if let Some((ref neg_tbl, neg_gen)) = self.lit_insert_neg_table
            && neg_gen == self.schema_generation
            && neg_tbl.eq_ignore_ascii_case(table_name)
        {
            return None;
        }

        let temp_open = self.db_set.is_temp_open();
        let main_inst = self.db_set.main_slot().schema_instance_id;
        if self.db_set.main_btree().transaction_state() != TransactionState::Open {
            let bt = self.db_set.main_btree();
            let has_pages = bt.pager().page_count() > 0;
            let cur_cookie = bt.pager().header().schema_cookie;
            let main_schema = &self.db_set.main_slot().schema;
            if main_schema.had_pages != has_pages || main_schema.schema_cookie != cur_cookie {
                return None;
            }
        }
        let main_cookie = self.db_set.main_slot().schema.schema_cookie;
        let main_had_pages = self.db_set.main_slot().schema.had_pages;

        let cache_hit = self.cached_lit_insert.as_ref().is_some_and(|c| {
            c.schema_generation == self.schema_generation
                && c.v1_expire_generation == self.v1_expire_generation
                && c.advisory_expire_generation == self.advisory_expire_generation
                && c.main_instance_id == main_inst
                && c.main_cookie == main_cookie
                && c.main_had_pages == main_had_pages
                && c.temp_open == temp_open
                && c.shapes == self.lit_insert_shapes
                && c.table_name.eq_ignore_ascii_case(table_name)
        });

        let prog = if cache_hit {
            Arc::clone(&self.cached_lit_insert.as_ref().unwrap().program)
        } else {
            let mut synth = String::with_capacity(32 + table_name.len() + n_args * 12);
            synth.push_str("INSERT INTO \"");
            synth.push_str(table_name);
            synth.push_str("\" VALUES (");
            for (i, shape) in self.lit_insert_shapes.iter().enumerate() {
                if i > 0 {
                    synth.push(',');
                }
                let p_idx = i + 1;
                match shape {
                    LitArgShape::Param => {
                        use std::fmt::Write as _;
                        let _ = write!(synth, "?{p_idx}");
                    }
                    LitArgShape::JsonbCall => {
                        use std::fmt::Write as _;
                        let _ = write!(synth, "jsonb(?{p_idx})");
                    }
                }
            }
            synth.push(')');
            let Ok((Some(Stmt::Insert(ins)), _)) = parse_one(&synth) else {
                return None;
            };
            if engine::mixed_index_write(engine::MixedIndexWrite::Insert(&ins), &self.db_set, &self.collations) {
                return None;
            }
            if !temp_open
                && matches!(
                    self.db_set.resolve_catalog_table(&ins.table),
                    Ok(Some(DatabaseId::TEMP))
                )
            {
                return None;
            }
            let compiled = {
                let _tf_guard = TestFunctionsScope::enter(self.runtime.enable_test_functions);
                compiler::try_compile_insert_in_db_set(&ins, &self.db_set, &self.functions)
            };
            let Ok(Some(compiled_prog)) = compiled else {
                self.lit_insert_neg_table = Some((table_name.to_owned(), self.schema_generation));
                return None;
            };
            if compiled_prog.primary_write_db() != DatabaseId::MAIN
                || compiled_prog.referenced_db_mask() != 1u16
            {
                self.lit_insert_neg_table = Some((table_name.to_owned(), self.schema_generation));
                return None;
            }
            let arc_prog = Arc::new(compiled_prog);
            self.cached_lit_insert = Some(CachedLiteralInsert {
                table_name: table_name.to_owned(),
                shapes: self.lit_insert_shapes.clone(),
                schema_generation: self.schema_generation,
                v1_expire_generation: self.v1_expire_generation,
                advisory_expire_generation: self.advisory_expire_generation,
                main_instance_id: main_inst,
                main_cookie,
                main_had_pages,
                temp_open,
                program: Arc::clone(&arc_prog),
            });
            arc_prog
        };

        // (the one-row plan tests every constraint before its first write, whatever the order
        // of the indexes)
        let plan_runs = prog.single_row_insert().is_some_and(|p| {
            !p.has_builtin_jsonb || !self.functions.has_user_functions()
        }) && !self.progress.is_enabled();
        if !self.is_autocommit()
            && !prog.needs_stmt_subsavepoint()
            && !prog.abort_safe_without_stmt_journal()
            && !plan_runs
        {
            // No statement journal in C, and the program is not built to fail before its
            // first write: leave the statement to the general executor.
            return None;
        }
        let base_sp_depth = self.savepoints.len();
        let prev_tx_state = self.db_set.main_btree().transaction_state();
        let opened_write_here = prev_tx_state != TransactionState::Write;
        if opened_write_here {
            let res = {
                let bt = self.db_set.slots_mut()[0].btree.as_mut().unwrap();
                self.busy_policy.retry_btree(bt, |b| {
                    b.pager_mut()
                        .begin_write_with_savepoint_depth(base_sp_depth)
                })
            };
            if let Err(e) = res {
                return Some((Err(e), tail));
            }
            let bt = self.db_set.main_btree();
            let has_pages = bt.pager().page_count() > 0;
            let cur_cookie = bt.pager().header().schema_cookie;
            if cur_cookie != main_cookie || has_pages != main_had_pages {
                let retain_read = prev_tx_state == TransactionState::Read;
                if let Some(ref mut bt_mut) = self.db_set.slots_mut()[0].btree
                    && let Err(rb_err) = bt_mut.rollback_with_trip(
                        extended::SQLITE_ABORT_ROLLBACK,
                        true,
                        retain_read,
                    )
                {
                    return Some((Err(self.poison_with(rb_err)), tail));
                }
                self.cached_lit_insert = None;
                return None;
            }
        } else if base_sp_depth > 0
            && let Err(e) = self.db_set.slots_mut()[0]
                .btree
                .as_mut()
                .unwrap()
                .pager_mut()
                .ensure_subsavepoints(base_sp_depth)
        {
            return Some((Err(e), tail));
        }

        let is_autocommit = self.is_autocommit();
        // C opens a statement journal exactly when the statement was compiled with
        // `usesStmtJournal`; without one an interrupt, SQLITE_FULL or I/O error rolls the whole
        // transaction back (`sqlite3VdbeHalt`), which is what `ELIDED_STMT_SP` does.
        let can_elide_sp = !prog.needs_stmt_subsavepoint();
        sqliters_types::dtrace!("TR|stmt|usj|v={}", u8::from(!can_elide_sp));
        let stmt_sp_slot = if !is_autocommit {
            if can_elide_sp {
                self.in_user_btree_tx = true;
                Some(ELIDED_STMT_SP)
            } else {
                sqliters_types::dtrace!("TR|stmt|journal|open");
                let sp_idx = self.savepoints.len();
                if let Err(e) = self.db_set.slots_mut()[0]
                    .btree
                    .as_mut()
                    .unwrap()
                    .pager_mut()
                    .ensure_subsavepoints(sp_idx + 1)
                {
                    if opened_write_here {
                        let retain_read = prev_tx_state == TransactionState::Read;
                        if let Some(ref mut bt_mut) = self.db_set.slots_mut()[0].btree
                            && let Err(rb_err) = bt_mut.rollback_with_trip(
                                extended::SQLITE_ABORT_ROLLBACK,
                                true,
                                retain_read,
                            )
                        {
                            return Some((Err(self.poison_with(rb_err)), tail));
                        }
                    }
                    return Some((Err(e), tail));
                }
                self.in_user_btree_tx = true;
                Some(sp_idx)
            }
        } else {
            None
        };

        let rt_before = self.runtime;
        let mutation_len_before = self.mutation_pipeline.len();
        let schema_gen_before = self.schema_generation;
        let v1_expire_gen_before = self.v1_expire_generation;
        let schema_changed_before = self.schema_changed_in_tx;

        if let Err(e) = self.check_any_interrupted() {
            let snap = WriteAbortSnapshot {
                stmt_sp_slot,
                touched_write_instances: SmallInstVec::single(main_inst),
                started_read_instances: SmallInstVec::new(),
                fk_before: self.deferred_fk_suspects.clone(),
                rt_before,
                is_dml: true,
                mutation_len_before,
                schemas_before: Vec::new(),
                schema_gen_before,
                v1_expire_gen_before,
                schema_changed_before,
            };
            return Some((
                Err(self.abort_write_statement(HandleId(0), &e, snap, shared)),
                tail,
            ));
        }

        let (mut run_res, new_last_rowid, new_changes) = if let Some(ins_plan) =
            prog.single_row_insert()
            && (!ins_plan.has_builtin_jsonb || !self.functions.has_user_functions())
            && !self.progress.is_enabled()
        {
            let bt = self.db_set.slots_mut()[0].btree.as_mut().unwrap();
            let (scratch_rec, scratch_jb) = self.lit_insert_scratch.scratch_buffers_mut();
            match execute_single_row_insert_plan(
                ins_plan,
                &self.lit_insert_params[..n_args],
                scratch_rec,
                scratch_jb,
                bt,
            ) {
                Ok(rid) => {
                    self.progress
                        .add_ticks_without_handler(prog.ops.len() as u64);
                    (Ok(()), rid, 1u64)
                }
                Err(e) => (Err(e), self.runtime.last_insert_rowid, 0u64),
            }
        } else {
            let prev_ts = self.runtime.stmt_timestamp_ms;
            let stmt_ts = if prev_ts.is_some() {
                prev_ts
            } else if prog.needs_stmt_timestamp() {
                Some(self.db_set.main_btree().pager().vfs().current_unix_millis())
            } else {
                None
            };
            let enc = self.effective_encoding();
            let mut vm_rt = VmRuntimeContext {
                last_insert_rowid: self.runtime.last_insert_rowid,
                last_changes: 0,
                total_changes: 0,
                nested_changes: 0,
                stmt_timestamp_ms: stmt_ts,
                enable_test_functions: self.runtime.enable_test_functions,
                text_encoding: enc,
                length_limit: self.runtime.length_limit,
                like_pattern_limit: self.runtime.like_pattern_limit,
            };
            let svc_rt = vm_rt;
            let r = {
                let mut exec_svc = ExecutionContext {
                    interrupt_flag: &self.active_interrupt_flag,
                    runtime: &svc_rt,
                    encoding: enc,
                    functions: &self.functions,
                    collations: &self.collations,
                    progress: &mut self.progress,
                    strict_subtype: self.strict_subtype,
                };
                sqliters_vdbe::VdbeVm::run_write_program(
                    &prog,
                    &self.lit_insert_params[..n_args],
                    &mut vm_rt,
                    &mut self.lit_insert_scratch,
                    &mut self.db_set,
                    &mut exec_svc,
                )
            };
            (r, vm_rt.last_insert_rowid, vm_rt.last_changes)
        };
        if new_last_rowid != self.runtime.last_insert_rowid {
            self.runtime.last_insert_rowid = new_last_rowid;
        }
        if run_res.is_ok() {
            let slot = self.db_set.main_slot();
            if let Some(ref bt) = slot.btree
                && bt.pager().page_count() > slot.max_page_count
            {
                run_res = Err(SqliteError::new(
                    ErrorCode::Full,
                    "database or disk is full",
                ));
            }
        }
        if let Err(err) = run_res {
            let snap = WriteAbortSnapshot {
                stmt_sp_slot,
                touched_write_instances: SmallInstVec::single(main_inst),
                started_read_instances: SmallInstVec::new(),
                fk_before: self.deferred_fk_suspects.clone(),
                rt_before,
                is_dml: true,
                mutation_len_before,
                schemas_before: Vec::new(),
                schema_gen_before,
                v1_expire_gen_before,
                schema_changed_before,
            };
            return Some((
                Err(self.abort_write_statement(HandleId(0), &err, snap, shared)),
                tail,
            ));
        }

        self.runtime.last_changes = new_changes;
        self.runtime.total_changes += new_changes;

        if !is_autocommit && self.simulated_cleanup_io_error.is_none() {
            if let Some(sp_slot) = stmt_sp_slot
                && let Some(ref mut bt) = self.db_set.slots_mut()[0].btree
                && bt.transaction_state() == TransactionState::Write
            {
                if sp_slot != ELIDED_STMT_SP
                    && let Err(e) = bt.pager_mut().release_subsavepoint(sp_slot)
                {
                    return Some((Err(self.poison_with(e)), tail));
                }
                if let Err(e) = bt.spill_if_over_cache_size() {
                    return Some((Err(self.poison_with(e)), tail));
                }
            }
            self.publish(shared);
            return Some((Ok(()), tail));
        }

        let snap = WriteAbortSnapshot {
            stmt_sp_slot,
            touched_write_instances: SmallInstVec::single(main_inst),
            started_read_instances: SmallInstVec::new(),
            fk_before: self.deferred_fk_suspects.clone(),
            rt_before,
            is_dml: true,
            mutation_len_before,
            schemas_before: Vec::new(),
            schema_gen_before,
            v1_expire_gen_before,
            schema_changed_before,
        };
        let fin_res = self.finish_activity(
            HandleId(0),
            ActivityFinish::WriteCompleted {
                abort_snapshot: snap,
                pending_changes: None,
            },
            shared,
        );
        Some((fin_res, tail))
    }
}

#[inline]
fn skip_ascii_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

#[inline]
fn hex_nibble(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

fn parse_sql_string_into(sql: &str, mut pos: usize, slot: &mut Value) -> Option<usize> {
    let b = sql.as_bytes();
    if pos >= b.len() || b[pos] != b'\'' {
        return None;
    }
    pos += 1;
    let start = pos;
    let mut has_escaped = false;
    while pos < b.len() {
        if b[pos] == b'\'' {
            if pos + 1 < b.len() && b[pos + 1] == b'\'' {
                has_escaped = true;
                pos += 2;
                continue;
            }
            let raw = &sql[start..pos];
            if let Value::Text(s) = slot {
                s.clear();
                if !has_escaped {
                    s.push_str(raw);
                } else {
                    s.reserve(raw.len());
                    let mut chars = raw.chars();
                    while let Some(ch) = chars.next() {
                        s.push(ch);
                        if ch == '\'' {
                            let _ = chars.next();
                        }
                    }
                }
            } else if !has_escaped {
                *slot = Value::Text(raw.to_owned());
            } else {
                let mut s = String::with_capacity(raw.len());
                let mut chars = raw.chars();
                while let Some(ch) = chars.next() {
                    s.push(ch);
                    if ch == '\'' {
                        let _ = chars.next();
                    }
                }
                *slot = Value::Text(s);
            }
            return Some(pos + 1);
        }
        pos += 1;
    }
    None
}

fn parse_sql_hex_blob_into(b: &[u8], mut pos: usize, slot: &mut Value) -> Option<usize> {
    if pos + 1 >= b.len() || (b[pos] != b'X' && b[pos] != b'x') || b[pos + 1] != b'\'' {
        return None;
    }
    pos += 2;
    let start = pos;
    while pos < b.len() && b[pos] != b'\'' {
        pos += 1;
    }
    if pos >= b.len() {
        return None;
    }
    let hex_len = pos - start;
    if !hex_len.is_multiple_of(2) {
        return None;
    }
    let out_len = hex_len / 2;
    let buf = if let Value::Blob(v) = slot {
        v.clear();
        v.reserve(out_len);
        v
    } else {
        *slot = Value::Blob(Vec::with_capacity(out_len));
        let Value::Blob(v) = slot else {
            unreachable!();
        };
        v
    };
    let mut k = start;
    while k < pos {
        let hi = hex_nibble(b[k])?;
        let lo = hex_nibble(b[k + 1])?;
        buf.push((hi << 4) | lo);
        k += 2;
    }
    Some(pos + 1)
}

fn parse_sql_hex_utf8_into(b: &[u8], mut pos: usize, slot: &mut Value) -> Option<usize> {
    if pos + 1 >= b.len() || (b[pos] != b'X' && b[pos] != b'x') || b[pos + 1] != b'\'' {
        return None;
    }
    pos += 2;
    let start = pos;
    while pos < b.len() && b[pos] != b'\'' {
        pos += 1;
    }
    if pos >= b.len() {
        return None;
    }
    let hex_len = pos - start;
    if !hex_len.is_multiple_of(2) {
        return None;
    }
    let out_len = hex_len / 2;
    if out_len <= 256 {
        let mut stack_buf = [0u8; 256];
        let mut k = start;
        let mut idx = 0usize;
        while k < pos {
            let hi = hex_nibble(b[k])?;
            let lo = hex_nibble(b[k + 1])?;
            stack_buf[idx] = (hi << 4) | lo;
            idx += 1;
            k += 2;
        }
        let raw = &stack_buf[..out_len];
        match std::str::from_utf8(raw) {
            Ok(valid) => {
                if let Value::Text(s) = slot {
                    s.clear();
                    s.push_str(valid);
                } else {
                    *slot = Value::Text(valid.to_owned());
                }
            }
            Err(_) => {
                *slot = Value::Text(String::from_utf8_lossy(raw).into_owned());
            }
        }
    } else {
        let mut heap_buf = Vec::with_capacity(out_len);
        let mut k = start;
        while k < pos {
            let hi = hex_nibble(b[k])?;
            let lo = hex_nibble(b[k + 1])?;
            heap_buf.push((hi << 4) | lo);
            k += 2;
        }
        match String::from_utf8(heap_buf) {
            Ok(valid) => *slot = Value::Text(valid),
            Err(e) => *slot = Value::Text(String::from_utf8_lossy(e.as_bytes()).into_owned()),
        }
    }
    Some(pos + 1)
}

fn parse_simple_literal_insert_prefix<'a>(
    sql: &'a str,
    params_out: &mut Vec<Value>,
    shapes_out: &mut Vec<LitArgShape>,
) -> Option<(&'a str, usize, &'a str)> {
    let b = sql.as_bytes();
    if b.len() < 20 || !b[..6].eq_ignore_ascii_case(b"INSERT") {
        return None;
    }
    let mut i = skip_ascii_ws(b, 6);
    if i == 6 || i + 4 >= b.len() || !b[i..i + 4].eq_ignore_ascii_case(b"INTO") {
        return None;
    }
    let after_into = i + 4;
    i = skip_ascii_ws(b, after_into);
    if i == after_into || i >= b.len() {
        return None;
    }
    let tbl_start = i;
    if !(b[i].is_ascii_alphabetic() || b[i] == b'_') {
        return None;
    }
    i += 1;
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
        i += 1;
    }
    let table_name = &sql[tbl_start..i];
    let after_tbl = i;
    i = skip_ascii_ws(b, after_tbl);
    if i == after_tbl || i + 6 >= b.len() || !b[i..i + 6].eq_ignore_ascii_case(b"VALUES") {
        return None;
    }
    i = skip_ascii_ws(b, i + 6);
    if i >= b.len() || b[i] != b'(' {
        return None;
    }
    i += 1;

    shapes_out.clear();
    let mut arg_idx = 0usize;
    loop {
        i = skip_ascii_ws(b, i);
        if i >= b.len() {
            return None;
        }
        if arg_idx == params_out.len() {
            params_out.push(Value::Null);
        }
        let slot = &mut params_out[arg_idx];
        let c = b[i];
        if c == b'\'' {
            i = parse_sql_string_into(sql, i, slot)?;
            shapes_out.push(LitArgShape::Param);
        } else if (c == b'X' || c == b'x') && i + 1 < b.len() && b[i + 1] == b'\'' {
            i = parse_sql_hex_blob_into(b, i, slot)?;
            shapes_out.push(LitArgShape::Param);
        } else if (c == b'N' || c == b'n')
            && i + 4 <= b.len()
            && b[i..i + 4].eq_ignore_ascii_case(b"NULL")
            && (i + 4 == b.len() || matches!(b[i + 4], b',' | b')' | b' ' | b'\t' | b'\r' | b'\n'))
        {
            *slot = Value::Null;
            shapes_out.push(LitArgShape::Param);
            i += 4;
        } else if (c == b'C' || c == b'c')
            && i + 4 < b.len()
            && b[i..i + 4].eq_ignore_ascii_case(b"CAST")
        {
            let mut p = skip_ascii_ws(b, i + 4);
            if p >= b.len() || b[p] != b'(' {
                return None;
            }
            p = skip_ascii_ws(b, p + 1);
            if p < b.len() && b[p] == b'\'' {
                p = parse_sql_string_into(sql, p, slot)?;
            } else {
                p = parse_sql_hex_utf8_into(b, p, slot)?;
            }
            let after_inner = p;
            p = skip_ascii_ws(b, after_inner);
            if p == after_inner || p + 2 >= b.len() || !b[p..p + 2].eq_ignore_ascii_case(b"AS") {
                return None;
            }
            let after_as = p + 2;
            p = skip_ascii_ws(b, after_as);
            if p == after_as || p + 4 >= b.len() || !b[p..p + 4].eq_ignore_ascii_case(b"TEXT") {
                return None;
            }
            p = skip_ascii_ws(b, p + 4);
            if p >= b.len() || b[p] != b')' {
                return None;
            }
            shapes_out.push(LitArgShape::Param);
            i = p + 1;
        } else if (c == b'J' || c == b'j')
            && i + 5 < b.len()
            && b[i..i + 5].eq_ignore_ascii_case(b"jsonb")
        {
            let mut p = skip_ascii_ws(b, i + 5);
            if p >= b.len() || b[p] != b'(' {
                return None;
            }
            p = skip_ascii_ws(b, p + 1);
            p = parse_sql_string_into(sql, p, slot)?;
            p = skip_ascii_ws(b, p);
            if p >= b.len() || b[p] != b')' {
                return None;
            }
            shapes_out.push(LitArgShape::JsonbCall);
            i = p + 1;
        } else if c == b'-' || c == b'+' || c.is_ascii_digit() || c == b'.' {
            let num_start = i;
            if c == b'-' || c == b'+' {
                i += 1;
            }
            let mut has_digits = false;
            let mut is_float = false;
            if i + 1 < b.len() && b[i] == b'0' && (b[i + 1] == b'x' || b[i + 1] == b'X') {
                return None;
            }
            while i < b.len() && b[i].is_ascii_digit() {
                has_digits = true;
                i += 1;
            }
            if i < b.len() && b[i] == b'.' {
                is_float = true;
                i += 1;
                while i < b.len() && b[i].is_ascii_digit() {
                    has_digits = true;
                    i += 1;
                }
            }
            if !has_digits {
                return None;
            }
            if i < b.len() && (b[i] == b'e' || b[i] == b'E') {
                is_float = true;
                i += 1;
                if i < b.len() && (b[i] == b'+' || b[i] == b'-') {
                    i += 1;
                }
                let exp_start = i;
                while i < b.len() && b[i].is_ascii_digit() {
                    i += 1;
                }
                if i == exp_start {
                    return None;
                }
            }
            let num_str = &sql[num_start..i];
            if !is_float {
                if let Ok(iv) = num_str.parse::<i64>() {
                    *slot = Value::Integer(iv);
                } else {
                    let fv = sqliters_types::sqlite_atof(num_str.as_bytes()).0;
                    if !fv.is_finite() {
                        return None;
                    }
                    *slot = Value::real(fv);
                }
            } else {
                let fv = sqliters_types::sqlite_atof(num_str.as_bytes()).0;
                if !fv.is_finite() {
                    return None;
                }
                *slot = Value::real(fv);
            }
            shapes_out.push(LitArgShape::Param);
        } else {
            return None;
        }

        arg_idx += 1;
        i = skip_ascii_ws(b, i);
        if i >= b.len() {
            return None;
        }
        if b[i] == b',' {
            i += 1;
            continue;
        }
        if b[i] == b')' {
            i += 1;
            break;
        }
        return None;
    }

    if arg_idx == 0 {
        return None;
    }
    i = skip_ascii_ws(b, i);
    if i == b.len() {
        Some((table_name, arg_idx, ""))
    } else if b[i] == b';' {
        Some((table_name, arg_idx, &sql[i + 1..]))
    } else {
        None
    }
}

/// Outcome of [`Statement::machine_start`].
enum MachineStart {
    /// The machine ran the first step.
    Stepped(Result<StepResult>),
    /// The statement goes to the engine's executor; the cursors and instances are handed back.
    Fallback(Vec<(SchemaInstanceId, CursorId)>, SmallInstVec),
}

impl Statement {
    /// vdbeaux.c:73–75 clears the mask for the V1 prepare API.
    fn c_bind_expmask(&self) -> u32 {
        if self.mode == PrepareMode::V1 || self.c_machine_fixed { return 0; }
        self.c_machine.as_ref().or(self.c_explain.as_ref()).or(self.c_machine_write.as_ref())
            .map_or(0, |p| p.expmask) | self.c_small_int_bind_mask | self.c_vtab_pattern_bind_mask
    }

    fn c_bind_mask_bit(index_1_based: usize) -> u32 {
        if index_1_based >= 32 { 0x8000_0000 } else { 1 << (index_1_based - 1) }
    }

    /// A masked bind expires the plan. The integer binder in vdbeapi.c keeps it
    /// valid when the slot already holds the same typed integer.
    fn expire_for_binding(&mut self, index_1_based: usize, value: Option<&Value>) {
        let bit = Self::c_bind_mask_bit(index_1_based);
        if self.c_bind_expmask() & bit == 0 {
            return;
        }
        let old = &self.params[index_1_based - 1];
        let changed = if self.c_small_int_bind_mask & bit != 0 {
            matches!(old, Value::Integer(0 | 1)) != matches!(value, Some(Value::Integer(0 | 1)))
        } else {
            !matches!((old, value), (Value::Integer(old), Some(Value::Integer(new))) if old == new)
        };
        if changed {
            self.c_write_expired_by_binding |= !self.expired && self.c_machine_write.is_some();
            self.expired = true;
        }
    }

    /// Test oracle of the port of C's virtual machine: `prog` is the program C SQLite
    /// generated for this statement (`sqliters_vdbe::progdump`), and the machine runs it in
    /// place of the engine's executor — a SELECT through the stepping read path, an INSERT /
    /// UPDATE / DELETE inside the engine's write statement. `Err` names what the machine
    /// does not support yet; the statement is then unchanged.
    #[doc(hidden)]
    pub fn set_c_program(&mut self, mut prog: sqliters_vdbe::vdbeaux::Program) -> std::result::Result<(), String> {
        let write = match (self.category, self.stmt.as_ref()) {
            (Some(StmtCategory::Read), Some(Stmt::Select(_))) => false,
            (Some(StmtCategory::Write), Some(Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_))) => true,
            _ => return Err("statement kind".to_owned()),
        };
        let why = if write {
            sqliters_vdbe::vdbe::unsupported_reason_write(&prog)
        } else {
            sqliters_vdbe::vdbe::unsupported_reason(&prog)
        };
        if let Some(why) = why {
            return Err(why);
        }
        if prog.n_var as usize > self.params.len() {
            return Err("more parameters than the statement has".to_owned());
        }
        self.compiled_vdbe = None;
        self.compiled_fast_read = None;
        self.compiled_read_schemas = None;
        self.c_machine_vm = None;
        if write {
            prog.change_cnt_on = true;
            self.c_machine = None;
            self.c_machine_write = Some(Arc::new(prog));
        } else {
            self.c_machine = Some(Arc::new(prog));
        }
        self.c_machine_fixed = true;
        Ok(())
    }

    /// Current immutable generated program, for C program-equivalence probes.
    #[doc(hidden)]
    pub fn c_program_for_testing(&self) -> Option<&sqliters_vdbe::vdbeaux::Program> {
        self.c_machine.as_deref().or(self.c_explain.as_deref()).or(self.c_machine_write.as_deref())
    }

    /// `sqlite3_stmt_readonly()`: `Vdbe.readOnly` as `resolveP2Values()` sets it over the
    /// statement's program (OP_Transaction with P2 != 0, OP_Checkpoint, OP_Vacuum and
    /// OP_JournalMode clear it; EXPLAIN and EXPLAIN QUERY PLAN keep the program).
    /// Statements the program generator does not cover yet use what C's program for that
    /// kind of statement holds.
    #[doc(hidden)]
    pub fn c_stmt_readonly(&self) -> bool {
        if let Some(program) = self.c_program_for_testing() {
            return program.read_only;
        }
        if let Ok(mut session) = self.shared.enter()
            && let cgen::CExplain::Program(program) = cgen::c_explain(session.inner_mut(), self.sql())
        {
            return program.read_only;
        }
        let mut stmt = self.stmt.as_ref();
        while let Some(Stmt::Explain { stmt: inner, .. }) = stmt {
            stmt = Some(inner.as_ref());
        }
        match stmt {
            None | Some(Stmt::Select(_) | Stmt::Commit | Stmt::Rollback { .. } | Stmt::Savepoint(_)
                | Stmt::Release(_) | Stmt::AttachDatabase { .. } | Stmt::DetachDatabase { .. }) => true,
            Some(Stmt::Begin { mode }) => *mode == sqliters_syntax::ast::TransactionMode::Deferred,
            Some(_) => matches!(self.category, Some(StmtCategory::Read)),
        }
    }

    /// `sqlite3_stmt_isexplain()`: 1 for EXPLAIN, 2 for EXPLAIN QUERY PLAN, else 0.
    #[doc(hidden)]
    pub fn c_stmt_isexplain(&self) -> i32 {
        match self.stmt.as_ref() {
            Some(Stmt::Explain { query_plan: true, .. }) => 2,
            Some(Stmt::Explain { .. }) => 1,
            _ => 0,
        }
    }

    /// Statement-journal flag for DML, exposed to the SQLite test fixture.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn uses_stmt_journal_for_testing(&self) -> Result<bool> {
        if let Some(program) = self.c_program_for_testing() {
            return Ok(program.uses_stmt_journal);
        }
        let Some(stmt @ (Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_))) = self.stmt.as_ref() else {
            return Err(SqliteError::misuse("statement journal diagnostics unavailable for this statement"));
        };
        let mut session = self.shared.enter()?;
        Ok(session.inner_mut().with_default_exec_ctx(&self.shared, ActivitySummary::default(), |ctx| {
            ctx.stmt_tx.prepared_recursive_triggers = Some(self.compiled_recursive_triggers);
            ctx.stmt_tx.prepared_defer_fks = Some(self.compiled_defer_fks);
            ctx.stmt_tx.prepared_vtab_scan = self.prepared_vtab_scan.clone();
            engine::statement_journal_flags(ctx, stmt).0.uses_stmt_journal()
        }))
    }

    /// Execution route actually used by the most recent `step()` (`"vdbe"`, `"engine"`, or `"none"`).
    pub fn last_execution_path(&self) -> &'static str {
        self.last_execution_path
    }

    /// `sqlite3_stmt_status(pStmt, op, resetFlg)` for the available execution counters.
    #[doc(hidden)]
    pub fn machine_stmt_status(&mut self, op: usize, reset: bool) -> u32 {
        if let StatementLifecycle::Running(RunningExec::ParkedReturningWrite(state)) =
            &mut self.lifecycle
        {
            let v = state.vm.stmt_status(op, reset);
            if op == sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT {
                let extra = if reset {
                    std::mem::take(&mut self.engine_sort_operations)
                } else {
                    self.engine_sort_operations
                };
                return v.wrapping_add(extra);
            }
            return v;
        }
        let machine = if let StatementLifecycle::Running(RunningExec::Machine { vm, .. }) = &mut self.lifecycle {
            vm.stmt_status(op, reset)
        } else if let Some(vm) = self.c_machine_vm.as_mut() {
            vm.stmt_status(op, reset)
        } else if let Some(c) = self.write_vm_counters.get_mut(op) {
            if reset { std::mem::take(c) } else { *c }
        } else {
            0
        };
        if op == sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT {
            let extra = if reset {
                std::mem::take(&mut self.engine_sort_operations)
            } else {
                self.engine_sort_operations
            };
            return machine.wrapping_add(extra);
        }
        machine
    }

    /// The last completed execution's SORT count, when the machine recorded it.
    #[doc(hidden)]
    pub fn completed_machine_sort_count(&mut self) -> Option<u32> {
        if self.bound_limit_sort_skipped || !matches!(self.lifecycle, StatementLifecycle::Halted { .. }) {
            return None;
        }
        self.c_machine_vm.as_mut().map(|vm| {
            vm.stmt_status(sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT, false)
        })
    }

    /// The SORT count of a completed execution when its executor recorded it.
    #[doc(hidden)]
    pub fn completed_sort_count(&mut self) -> Option<u32> {
        if !matches!(self.lifecycle, StatementLifecycle::Halted { .. }) {
            return None;
        }
        self.legacy_order_sort.or_else(|| self.completed_machine_sort_count())
    }

    fn reprepare_machine_vm(&mut self, counters: [u32; 9]) {
        self.c_reprepare_count = self.c_reprepare_count.wrapping_add(1);
        self.c_reprepare_after_schema_check = true;
        // vdbeaux.c:152–153: sqlite3VdbeSwap preserves aCounter and counts
        // the successful reprepare, including one before the first step.
        self.c_machine_vm = self.c_machine.as_ref().or(self.c_explain.as_ref()).map(|program| {
            let mut vm = Box::new(sqliters_vdbe::vdbe::Vdbe::new(Arc::clone(program)));
            vm.a_counter = counters;
            let count = &mut vm.a_counter[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_REPREPARE];
            *count = count.wrapping_add(1);
            vm
        });
        if self.c_machine_vm.is_none() {
            self.write_vm_counters = counters;
            let count = &mut self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_REPREPARE];
            *count = count.wrapping_add(1);
        }
    }

    /// The first `sqlite3_step` of an execution on the machine.
    fn machine_start(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        lease_cursors: Vec<(SchemaInstanceId, CursorId)>,
        read_instances: SmallInstVec,
        mapped_program: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    ) -> MachineStart {
        self.machine_start_inner(hid, shared, inner, lease_cursors, read_instances, mapped_program, false)
    }

    fn machine_start_inner(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        lease_cursors: Vec<(SchemaInstanceId, CursorId)>,
        read_instances: SmallInstVec,
        mapped_program: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
        retried: bool,
    ) -> MachineStart {
        let Some(prog) = mapped_program.or_else(|| self.c_machine.clone()) else {
            return MachineStart::Fallback(lease_cursors, read_instances);
        };
        if !self.c_machine_fixed && prog.nonnegative_sort_limit_parameter.is_some_and(|index| {
            let value = index.checked_sub(1).and_then(|slot| self.params.get(slot));
            match value {
                Some(Value::Integer(_)) => false,
                Some(value @ (Value::Text(_) | Value::Real(_))) => {
                    // Use the same lossless conversion as the LIMIT's MustBeInt opcode.
                    let mut cell = sqliters_vdbe::vdbemem::Mem::from_value(value);
                    !cell.must_be_integer()
                }
                _ => true,
            }
        }) {
            // Keep the genuine statement counters but report that this run used the legacy path.
            self.bound_limit_sort_skipped = true;
            return MachineStart::Fallback(lease_cursors, read_instances);
        }
        let mut vm = match self.c_machine_vm.take() {
            Some(vm) if Arc::ptr_eq(&vm.prog, &prog) => vm,
            Some(previous) if previous.prog.binary_sort_column.is_some()
                || prog.binary_sort_column.is_some()
                || (vdbe_host::registered_worker_file_sort(inner, self.stmt.as_ref(), false)
                    && (previous.prog.fallible_file_sort_open.is_some() || prog.fallible_file_sort_open.is_some())) =>
            {
                // Both programs execute this prepared statement on successive snapshots.
                let mut vm = Box::new(sqliters_vdbe::vdbe::Vdbe::new(prog));
                vm.a_counter = previous.a_counter;
                vm
            }
            _ => Box::new(sqliters_vdbe::vdbe::Vdbe::new(prog)),
        };

        let no_lock = self.category == Some(StmtCategory::NoLockPragma);
        let function_generation = self.compiled_function_generation;
        self.last_execution_path = "vdbe";
        let (result, pragma_schema_error_offset) =
            vdbe_host::step(inner, shared, hid, &mut vm, (&self.params, &self.param_text_encodings), true, &self.raw_sql, function_generation);
        if vm.expired_on_reset { self.expired = true; }
        match result {
            Ok(Some(row)) => {
                if vm.prog.uses_vtab() {
                    let keys = vdbe_host::positioned_vtab_keys(inner, &vm);
                    inner.activity.set_vtab_cursors(hid, keys);
                }
                self.lifecycle = StatementLifecycle::Running(RunningExec::Machine {
                    vm,
                    no_lock,
                    lease_cursors,
                    read_instances,
                    function_generation,
                });
                MachineStart::Stepped(Ok(StepResult::Row(Row::new(row))))
            }
            Ok(None) => {
                self.c_machine_vm = Some(vm);
                let fin_res = inner.finish_activity(
                    hid,
                    ConnectionInner::machine_activity_finish(no_lock, false, lease_cursors, read_instances),
                    shared,
                );
                self.lifecycle = StatementLifecycle::Halted {
                    last_error: fin_res.as_ref().err().cloned(),
                };
                MachineStart::Stepped(fin_res.map(|()| StepResult::Done))
            }
            Err(e) if !no_lock && e.code == ErrorCode::Schema && !vm.has_sort_callback_error()
                && !self.legacy_app_aggregate_error(&vm, &e) =>
            {
                // SQLITE_SCHEMA from OP_Transaction (the schema cookie or generation is not the
                // one the program was generated for): sqlite3Reprepare, then run again — once.
                let counters = vm.a_counter;
                let custom_sort = vm.prog.fallible_sort_open().is_some();
                drop(vm);
                if self.c_machine_fixed {
                    let _ = inner.finish_activity(
                        hid,
                        ConnectionInner::machine_activity_finish(no_lock, true, lease_cursors, read_instances),
                        shared,
                    );
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(e.clone()),
                    };
                    return MachineStart::Stepped(Err(e));
                }
                if !retried
                    && let Some(prog) = if custom_sort {
                        vdbe_host::custom_sort_read_program(inner, self.stmt.as_ref(), &self.raw_sql, self.params.len())
                    } else {
                        vdbe_host::strict_without_rowid_ordered_scan_program(
                            inner, self.stmt.as_ref(), &self.raw_sql, self.params.len(),
                        ).or_else(|| vdbe_host::machine_program(
                            inner, self.stmt.as_ref(), &self.raw_sql, self.params.len(),
                        ).ok().flatten())
                    }
                {
                    self.c_machine = Some(prog);
                    self.reprepare_machine_vm(counters);
                    return self.machine_start_inner(hid, shared, inner, lease_cursors, read_instances, None, true);
                }
                self.last_execution_path = "engine";
                MachineStart::Fallback(lease_cursors, read_instances)
            }
            Err(e) => {
                self.c_machine_vm = Some(vm);
                let _ = inner.finish_activity(
                    hid,
                    ConnectionInner::machine_activity_finish(no_lock, true, lease_cursors, read_instances),
                    shared,
                );
                MachineStart::Stepped(Err(self.finish_read_machine_error(inner, e, pragma_schema_error_offset)))
            }
        }
    }

    fn legacy_app_aggregate_error(&self, vm: &sqliters_vdbe::vdbe::Vdbe, error: &SqliteError) -> bool {
        self.mode == PrepareMode::V1 && vdbe_host::exec_switch_on()
            && self.category == Some(StmtCategory::Read) && !self.c_machine_fixed
            && matches!(error.code, ErrorCode::Error | ErrorCode::Busy | ErrorCode::Schema)
            && vm.has_app_aggregate_callback_error()
    }

    fn finish_read_machine_error(
        &mut self,
        inner: &mut ConnectionInner,
        mut error: SqliteError,
        pragma_schema_error_offset: Option<usize>,
    ) -> SqliteError {
        // sqlite3_reset and sqlite3_finalize transfer the saved error without the inner offset.
        self.lifecycle = StatementLifecycle::Halted {
            last_error: Some(error.clone()),
        };
        if self.c_machine_vm.as_ref().is_some_and(|vm| self.legacy_app_aggregate_error(vm, &error)) {
            // The V1 sqlite3_step boundary returns SQLITE_ERROR without
            // transferring the retained execution diagnostic yet.
            self.c_v1_app_aggregate_diagnostic = true;
            inner.c_connection_diagnostic_code = ErrorCode::Error;
            return inner.legacy_c_step_error();
        }
        if self.mode == PrepareMode::V1 && let Some(offset) = pragma_schema_error_offset {
            error.offset = Some(offset);
        }
        error
    }

    /// A further `sqlite3_step` of a statement suspended at a row of the machine.
    fn machine_advance(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<StepResult> {
        let StatementLifecycle::Running(RunningExec::Machine { vm, function_generation, .. }) =
            &mut self.lifecycle
        else {
            unreachable!("machine_advance requires a statement suspended on the machine");
        };
        let (res, pragma_schema_error_offset) =
            vdbe_host::step(inner, shared, hid, vm, (&self.params, &self.param_text_encodings), false, &self.raw_sql, *function_generation);
        if vm.expired_on_reset { self.expired = true; }
        if let Ok(Some(row)) = res {
            if vm.prog.uses_vtab() {
                let keys = vdbe_host::positioned_vtab_keys(inner, vm);
                inner.activity.set_vtab_cursors(hid, keys);
            }
            return Ok(StepResult::Row(Row::new(row)));
        }
        let prev = std::mem::replace(&mut self.lifecycle, StatementLifecycle::Halted { last_error: None });
        let StatementLifecycle::Running(RunningExec::Machine {
            vm,
            no_lock,
            lease_cursors,
            read_instances,
            ..
        }) = prev
        else {
            unreachable!("checked above");
        };
        self.c_machine_vm = Some(vm);
        match res {
            Err(e) => {
                let _ = inner.finish_activity(
                    hid,
                    ConnectionInner::machine_activity_finish(no_lock, true, lease_cursors, read_instances),
                    shared,
                );
                Err(self.finish_read_machine_error(inner, e, pragma_schema_error_offset))
            }
            _ => {
                let fin_res = inner.finish_activity(
                    hid,
                    ConnectionInner::machine_activity_finish(no_lock, false, lease_cursors, read_instances),
                    shared,
                );
                self.lifecycle = StatementLifecycle::Halted {
                    last_error: fin_res.as_ref().err().cloned(),
                };
                fin_res?;
                Ok(StepResult::Done)
            }
        }
    }

    /// Diagnostic switch `SQLITERS_VDBE_EXEC`: the program the port of C's virtual machine
    /// runs for the statement. When there is one, the engine's compiled forms of the
    /// statement are dropped so that its step goes through the general read path, where the
    /// machine takes the place of the executor.
    fn c_machine_of(
        inner: &ConnectionInner,
        artifacts: &mut CompiledArtifacts,
        raw_sql: &str,
        is_explain: bool,
        schema_use: Option<&cgen::SelectSchemaUse>,
        bound_values: Option<&[Value]>,
        prepared_vtab: Option<Box<sqliters_vdbe::vdbeaux::Program>>,
    ) -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>> {
        if is_explain || artifacts.category != Some(StmtCategory::Read) {
            return Ok(None);
        }
        let custom_sort = vdbe_host::custom_sort_read_program(
            inner, artifacts.stmt.as_ref(), raw_sql, artifacts.max_param,
        );
        let result = if custom_sort.is_some() {
            Ok(custom_sort)
        } else if let Some(ordered_scan) = vdbe_host::strict_without_rowid_ordered_scan_program(
            inner, artifacts.stmt.as_ref(), raw_sql, artifacts.max_param,
        ) {
            Ok(Some(ordered_scan))
        } else if let Some(point_read) = vdbe_host::without_rowid_point_read_program(
            inner, artifacts.stmt.as_ref(), raw_sql, artifacts.max_param,
        ) {
            Ok(Some(point_read))
        } else if (schema_use.is_some_and(|usage| usage.has_text_register_read)
            || (schema_use.is_none_or(|usage| usage.btree_mask.is_none())
                && cgen::has_table_text_register_projection(artifacts.stmt.as_ref())))
            && let Some(program) = vdbe_host::text_register_read_program(
                inner, artifacts.stmt.as_ref(), raw_sql, artifacts.max_param,
            )
        {
            Ok(Some(program))
        } else if schema_use.is_some_and(|usage| usage.has_like) {
            vdbe_host::like_machine_program(inner, artifacts.stmt.as_ref(), raw_sql, artifacts.max_param, bound_values)
        } else if vdbe_host::exec_switch_on() {
            let bound_values = bound_values.filter(|_| {
                small_int_extremum_bind_mask(inner, artifacts.stmt.as_ref(), schema_use, raw_sql) != 0
            });
            vdbe_host::machine_program_with_prepare(
                inner, artifacts.stmt.as_ref(), raw_sql, artifacts.max_param, bound_values, prepared_vtab,
            )
        } else {
            vdbe_host::locking_mode_table_read_program(
                inner, artifacts.stmt.as_ref(), raw_sql, artifacts.max_param,
            )
        };
        let program = result?.or_else(|| {
            vdbe_host::reverse_order_join_read_program(
                inner, artifacts.stmt.as_ref(), raw_sql, artifacts.max_param, bound_values,
            )
        }).or_else(|| {
            vdbe_host::live_table_join_read_program(
                inner, artifacts.stmt.as_ref(), raw_sql, artifacts.max_param, bound_values,
            )
        });
        let Some(prog) = program else {
            return Ok(None);
        };
        artifacts.compiled_vdbe = None;
        artifacts.compiled_fast_read = None;
        if let Some(names) = vdbe_host::column_names(&prog)
            && names.len() == artifacts.column_names.len()
        {
            artifacts.column_names = names;
        }
        Ok(Some(prog))
    }

    /// Prepare the Engine's virtual-table scan before any cursor or write is opened.
    fn prepare_engine_vtab_scan(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        stmt: Option<&Stmt>,
        sql: &str,
    ) -> Result<Option<Arc<engine::PreparedVtabScan>>> {
        if vdbe_host::exec_switch_on() || inner.authorizer.is_some() {
            return Ok(None);
        }
        let engine_read = matches!(stmt, Some(Stmt::Select(_)))
            && !cgen::prepare_dump_requested(sql)
            && (engine::prepares_engine_vtab_read(stmt, &inner.db_set)
                || engine::prepares_vtab_scalar_projections(stmt, &inner.db_set, &inner.functions));
        if (!engine_read && !matches!(stmt, Some(Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_))))
            || inner.db_set.slots().iter().all(|slot| slot.schema.virtual_tables.is_empty())
        {
            return Ok(None);
        }
        inner.with_default_exec_ctx(shared, ActivitySummary::default(), |ctx| {
            engine::prepare_engine_vtab_scan(ctx, stmt)
        })
    }

    fn prepare_live_vtab_rowid_join(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        stmt: Option<&Stmt>,
        sql: &str,
    ) -> Result<Option<Arc<engine::PreparedVtabRowidJoin>>> {
        if vdbe_host::exec_switch_on() || inner.authorizer.is_some() || cgen::prepare_dump_requested(sql) {
            return Ok(None);
        }
        inner.with_default_exec_ctx(shared, ActivitySummary::default(), |ctx| {
            engine::prepare_live_vtab_rowid_join(ctx, stmt)
        })
    }

    /// Diagnostic switch `SQLITERS_VDBE_EXEC`: an INSERT / UPDATE / DELETE is compiled by the
    /// port of C's code generator before the engine prepares it. C's program is returned (the
    /// machine runs it); C's compile error is the error of the prepare; `None` leaves the
    /// statement to the engine (switch off, or something the generator / machine does not
    /// support yet).
    fn c_write_of(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        stmt: Option<&Stmt>,
        raw_sql: &str,
        bound_partial: Option<(u32, PartialIndexBinding<'_>)>,
    ) -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>> {
        let use_codegen_switch = vdbe_host::exec_switch_on();
        if (!use_codegen_switch && !vdbe_host::is_returning_dml(stmt) && !vdbe_host::text_register_write(stmt)
            && !vdbe_host::insert_from_recursive_cte(stmt)
            && !(inner.foreign_keys
                && engine::parent_fk_counter_program_scope(stmt, &inner.db_set).is_some()))
            || !matches!(
                stmt,
                Some(
                    Stmt::Insert(_)
                        | Stmt::Update(_)
                        | Stmt::Delete(_)
                        | Stmt::CreateIndex(_)
                        | Stmt::Begin { .. }
                        | Stmt::Commit
                        | Stmt::Rollback { .. }
                        | Stmt::Savepoint(_)
                        | Stmt::Release(_)
                )
            )
        {
            return Ok(None);
        }
        let compile = |inner: &mut ConnectionInner| {
            // C connects the virtual tables named by the statement during preparation.
            if use_codegen_switch && let Some(st) = stmt {
                let _ = inner.with_default_exec_ctx(shared, ActivitySummary::default(), |ctx| {
                    crate::vtab::ensure_stmt_vtabs_connected(ctx, st)
                });
            }
            vdbe_host::machine_write_program(inner, stmt, raw_sql, bound_partial)
        };
        let (mut route, mut loaded) = compile(inner);
        // sqlite3LocateTable sets checkSchema on a missing table. An external connection
        // may already have created that table in WAL while this catalog was idle.
        if matches!(&route, vdbe_host::WriteRoute::Error { code, message, .. }
            if *code == ErrorCode::Error as i32 && message.starts_with("no such table: "))
            && inner.db_set.slots().iter().any(|slot| {
                slot.btree.as_ref().is_some_and(|bt| bt.transaction_state() == TransactionState::Open)
            })
            && inner.ensure_schemas_loaded_for_prepare(true)?
        {
            (route, loaded) = compile(inner);
        }
        match route {
            vdbe_host::WriteRoute::Engine => Ok(None),
            vdbe_host::WriteRoute::Program(p) => Ok(Some(p)),
            vdbe_host::WriteRoute::Error { code, message, offset } => {
                if loaded {
                    // C's sqlite3ReadSchema() loaded the schemas before the error
                    inner.db_set.c_mark_schemas_loaded();
                }
                let e = SqliteError::with_extended(code, message);
                Err(e.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }))
            }
        }
    }

    /// The statement as the engine knows it once C's program decides it (see
    /// [`Self::c_write_of`]): result column names (RETURNING) and parameters are C's, and the
    /// engine's compiled forms are dropped.
    fn apply_c_write(artifacts: &mut CompiledArtifacts, prog: &sqliters_vdbe::vdbeaux::Program) {
        // (the engine's compiled program goes: its fast write paths run before the machine)
        artifacts.compiled_vdbe = None;
        artifacts.compiled_fast_read = None;
        artifacts.category = Some(StmtCategory::Write);
        artifacts.column_names = vdbe_host::column_names(prog).unwrap_or_default();
        artifacts.max_param = artifacts.max_param.max(prog.n_var as usize);
        for (name, num) in &prog.p_vlist.a {
            if !name.starts_with('?') {
                artifacts.named_params.entry(name.clone()).or_insert(*num as usize);
            }
        }
    }

    /// `EXPLAIN <stmt>` (not `EXPLAIN QUERY PLAN`): the program C's code generator builds for
    /// the statement, `None` when the port of the generator does not support the statement
    /// yet (the engine's own listing is then used), or C's compile error.
    fn c_explain_of(
        inner: &ConnectionInner,
        stmt: Option<&Stmt>,
        raw_sql: &str,
        bound_values: Option<&[Value]>,
    ) -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>> {
        let Some(Stmt::Explain { stmt: nested, .. }) = stmt else {
            return Ok(None);
        };
        let explain = if !inner.authorizer.is_some()
            && let Stmt::Select(select) = nested.as_ref()
            && let Some((root, _)) = engine::mixed_collation_table_scan(select, &inner.db_set, &inner.collations)
        {
            match cgen::c_prepare_table_scan(inner, raw_sql, bound_values, root) {
                sqliters_codegen::PrepareResult::Program(p) => cgen::CExplain::Program(Arc::new(*p)),
                sqliters_codegen::PrepareResult::Error { code, message, offset } => cgen::CExplain::Error { code, message, offset },
                sqliters_codegen::PrepareResult::Unsupported(_) => cgen::CExplain::Unsupported,
            }
        } else {
            bound_values.map_or_else(|| cgen::c_explain(inner, raw_sql), |values| cgen::c_explain_bound(inner, raw_sql, values))
        };
        match explain {
            cgen::CExplain::Program(p) => Ok(Some(p)),
            cgen::CExplain::Unsupported => Ok(None),
            cgen::CExplain::Error { code, message, offset } => {
                let e = SqliteError::with_extended(code, message);
                Err(e.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }))
            }
        }
    }

    fn prepare_in_session(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        sql: &str,
        mode: PrepareMode,
    ) -> Result<Self> {
        // tokenize.c:616–617 clears interruptions only when no VM is active.
        inner.clear_idle_interrupt(shared);
        // (sqlite3Prepare: sqlite3VtabUnlockList) The virtual tables the new program uses
        // (its `P4_VTAB` operands) are noted for it.
        inner.db_set.vtab_registry_mut().unlock_pending();
        let (program, prev_stmt) = inner.db_set.vtab_registry_mut().begin_program();
        let result = Self::prepare_program_in_session(shared, inner, sql, mode);
        let registry = inner.db_set.vtab_registry_mut();
        registry.enter_stmt(prev_stmt);
        match result.as_ref().ok().and_then(|stmt| stmt.handle_id) {
            Some(handle) => registry.adopt_program(program, handle.0),
            None => registry.release_stmt(program),
        }
        result
    }

    fn prepare_program_in_session(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        sql: &str,
        mode: PrepareMode,
    ) -> Result<Self> {
        let result = if inner.default_interrupt_pending(shared) {
            cgen::c_prepare_while_interrupted(inner, sql)
                .and_then(|connect| Self::compile_in_session(shared, inner, sql, mode, connect))
        } else if let Some(ld) = inner.db_set.late_drop_cookie_ahead().cloned() {
            // Temporarily expose C's stale post-reload `pSchema` (`schema_cookie = C + 1` and
            // dropped column absent) for prepare, then restore the B-tree-consistent schema.
            let mut saved: Option<(usize, schema::ColumnSchema, String, u32)> = None;
            if let Some(slot) = inner.db_set.slots_mut().get_mut(ld.db_idx)
                && slot.schema_instance_id == ld.inst_id
            {
                let old_cookie = slot.schema.schema_cookie;
                slot.schema.schema_cookie = old_cookie.wrapping_add(1);
                if let Some(tbl) = slot
                    .schema
                    .tables
                    .iter_mut()
                    .find(|t| t.name.eq_ignore_ascii_case(&ld.table_name))
                    && let Some(cidx) = tbl
                        .columns
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(&ld.col_name))
                {
                    let removed = tbl.columns.remove(cidx);
                    let old_sql = std::mem::replace(&mut tbl.raw_sql, ld.post_drop_sql.clone());
                    saved = Some((cidx, removed, old_sql, old_cookie));
                } else {
                    saved = None;
                }
            }
            let first = Self::compile_in_session(shared, inner, sql, mode, false);
            if let Some(slot) = inner.db_set.slots_mut().get_mut(ld.db_idx)
                && slot.schema_instance_id == ld.inst_id
            {
                if let Some((cidx, removed, old_sql, old_cookie)) = saved {
                    slot.schema.schema_cookie = old_cookie;
                    if let Some(tbl) = slot
                        .schema
                        .tables
                        .iter_mut()
                        .find(|t| t.name.eq_ignore_ascii_case(&ld.table_name))
                    {
                        tbl.raw_sql = old_sql;
                        if cidx <= tbl.columns.len()
                            && !tbl
                                .columns
                                .iter()
                                .any(|c| c.name.eq_ignore_ascii_case(&removed.name))
                        {
                            tbl.columns.insert(cidx, removed);
                        }
                    }
                } else {
                    slot.schema.schema_cookie = slot.schema.schema_cookie.wrapping_sub(1);
                }
            }
            match first {
                Err(e) if e.code == ErrorCode::Error && !cgen::is_explain(sql) => {
                    // prepare.c `schemaIsValid` + `sqlite3LockAndPrepare`: on prepare error when
                    // the in-memory cookie differs from B-tree cookie, reset the stale schema and retry.
                    inner.db_set.clear_late_drop_cookie_ahead();
                    Self::compile_in_session(shared, inner, sql, mode, false)
                }
                other => other,
            }
        } else {
            Self::compile_in_session(shared, inner, sql, mode, false)
        };
        // prepare.c:821–842 clears the diagnostic on success and copies the parser error otherwise.
        inner.record_c_prepare_error(result.as_ref().err());
        result
    }

    /// build.c sqlite3Reindex(): the indexes the statement rebuilds get their KeyInfo while
    /// it is coded (sqlite3RefillIndex -> sqlite3LocateCollSeq): one whose collation the
    /// connection does not define fails the prepare. The name is a collation when an index
    /// uses it (its CollSeq entry exists from the schema) or the connection defines it.
    fn c_reindex_collation_error(
        inner: &mut ConnectionInner,
        target: Option<&sqliters_syntax::QualifiedName>,
    ) -> Option<SqliteError> {
        inner.ensure_schemas_loaded_for_prepare(false).ok()?;
        let uses = |ix: &crate::schema::IndexSchema, c: &str| {
            ix.columns.iter().any(|col| col.sort_order.collation_name().eq_ignore_ascii_case(c))
        };
        let name_is_collation = target.is_some_and(|qn| {
            qn.schema.is_none()
                && (inner.collations.has_collation(&qn.name)
                    || inner.db_set.slots().iter().any(|s| s.schema.indexes.iter().any(|ix| uses(ix, &qn.name))))
        });
        for slot in inner.db_set.slots() {
            if let Some(qn) = target
                && let Some(sch) = &qn.schema
                && !slot.name.eq_ignore_ascii_case(sch)
            {
                continue;
            }
            for ix in &slot.schema.indexes {
                let selected = match target {
                    None => true,
                    Some(qn) if name_is_collation => uses(ix, &qn.name),
                    Some(qn) => {
                        ix.table_name.eq_ignore_ascii_case(&qn.name) || ix.name.eq_ignore_ascii_case(&qn.name)
                    }
                };
                if !selected {
                    continue;
                }
                for col in &ix.columns {
                    if let Some(cc) = &col.sort_order.custom_collation
                        && !inner.collations.has_collation(&cc.name)
                    {
                        return Some(SqliteError::new(
                            ErrorCode::Error,
                            format!("no such collation sequence: {}", cc.name),
                        ));
                    }
                }
            }
        }
        None
    }

    /// pragma.c integrity_check: the program compares the keys of every index of the checked
    /// tables with its KeyInfo, which sqlite3LocateCollSeq() builds when the pragma is coded:
    /// an index whose collation the connection does not define fails the prepare.
    fn c_integrity_check_collation_error(
        inner: &mut ConnectionInner,
        schema: Option<&str>,
        value: Option<&sqliters_syntax::PragmaValue>,
    ) -> Option<SqliteError> {
        let table = match value {
            Some(sqliters_syntax::PragmaValue::Ident(t) | sqliters_syntax::PragmaValue::String(t))
                if t.parse::<i64>().is_err() => Some(t.clone()),
            _ => None,
        };
        inner.ensure_schemas_loaded_for_prepare(false).ok()?;
        let wanted = schema.map(str::to_ascii_lowercase);
        for slot in inner.db_set.slots() {
            if wanted.as_deref().is_some_and(|w| !slot.name.eq_ignore_ascii_case(w)) {
                continue;
            }
            for ix in &slot.schema.indexes {
                if table.as_deref().is_some_and(|t| !ix.table_name.eq_ignore_ascii_case(t)) {
                    continue;
                }
                for col in &ix.columns {
                    if let Some(cc) = &col.sort_order.custom_collation
                        && !inner.collations.has_collation(&cc.name)
                    {
                        return Some(SqliteError::new(
                            ErrorCode::Error,
                            format!("no such collation sequence: {}", cc.name),
                        ));
                    }
                }
            }
        }
        None
    }

    /// The statement just parsed nests deeply enough for C's expression-height or parser-depth
    /// limit to apply (see `sqliters_syntax::parser::last_parse_nesting`).
    fn nesting_near_c_limits(inner: &ConnectionInner) -> bool {
        let nesting = sqliters_syntax::parser::last_parse_nesting();
        let parser_depth = usize::try_from(inner.db_set.c_limits[12]).unwrap_or(0);
        let limit = inner.db_set.expr_depth_limit().min(parser_depth);
        if nesting.saturating_mul(3) >= limit {
            return true;
        }
        // the other limits C's parser and code generator apply (SQLITE_LIMIT_SQL_LENGTH,
        // _COMPOUND_SELECT, _VDBE_OP, _VARIABLE_NUMBER, _PARSER_DEPTH), when the statement
        // may reach them
        let limits = &inner.db_set.c_limits;
        let defaults = &db_set::SQLITE_LIMIT_DEFAULTS;
        if [1, 5, 12, 13].iter().any(|&i| limits[i] != defaults[i])
            || inner.runtime.effective_length_limit() != defaults[0]
        {
            return true;
        }
        let counts = sqliters_syntax::parser::last_parse_counts();
        let compound = usize::try_from(limits[4]).unwrap_or(0);
        let variables = usize::try_from(limits[9]).unwrap_or(0);
        // (a `?` takes the number after the largest one assigned so far: the largest number
        // C assigns is at most the largest `?NNN` plus the number of parameters)
        counts.compound_ops >= compound
            || counts.variables > variables
            || counts.max_variable_number.saturating_add(counts.variables as u64) > variables as u64
    }

    fn compile_in_session(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        sql: &str,
        mode: PrepareMode,
        interrupted_constructor: bool,
    ) -> Result<Self> {
        // `EXPLAIN <stmt>` that the engine's parser rejects, while C's parser and code
        // generator (the port) handle it: the listing (or the error) is C's. The statement
        // object is then built around a stand-in parse tree; only C's program is listed.
        let mut c_explain_of_rejected: Option<Arc<sqliters_vdbe::vdbeaux::Program>> = None;
        // C's schema-load state (DB_SchemaLoaded) when this prepare starts
        let c_unloaded = inner.db_set.c_any_schema_unloaded();
        inner.db_set.c_note_encoding_fixed();
        inner.db_set.set_c_prepare_unloaded(c_unloaded);
        let _ = cgen::take_c_temp_opened();
        let _ = cgen::take_c_rowest_clamped();
        let _ = cgen::take_c_pragma_effects();
        let (stmt_opt, tail) = match parse_one_for_prepare_limited(sql, inner.db_set.function_arg_limit()) {
            Ok((Some(Stmt::Reindex(target)), _))
                if let Some(e) = Self::c_reindex_collation_error(inner, target.as_ref()) =>
            {
                return Err(e);
            }
            Ok((Some(Stmt::Pragma { schema, name, value }), _))
                if (name.eq_ignore_ascii_case("integrity_check") || name.eq_ignore_ascii_case("quick_check"))
                    && let Some(e) = Self::c_integrity_check_collation_error(inner, schema.as_deref(), value.as_ref()) =>
            {
                return Err(e);
            }
            Ok(x) if Self::nesting_near_c_limits(inner) => {
                // C limits the height of expression trees (sqlite3ExprCheckHeight), the depth
                // of its parser stack ("Recursion limit"), the terms of a compound SELECT, the
                // host parameters, the size of the program and the length of the SQL: near
                // those limits the port of C's parser and code generator decides.
                if inner.db_set.c_limits[13] != db_set::SQLITE_LIMIT_DEFAULTS[13] {
                    // (C's sqlite3InitCallback() counts the rows the engine reads here)
                    inner.ensure_schemas_loaded_for_prepare(false)?;
                }
                if let sqliters_codegen::PrepareResult::Error { code, message, offset } =
                    cgen::c_prepare_diagnostic(inner, sql)
                    && (message == "Recursion limit"
                        || message.starts_with("Expression tree is too large")
                        || message == "too many terms in compound SELECT"
                        || message.starts_with("variable number must be between")
                        || message == "too many SQL variables"
                        || message == "too many schema objects"
                        || code == sqliters_codegen::sqliteint::SQLITE_NOMEM
                        || code & 0xff == sqliters_codegen::sqliteint::SQLITE_TOOBIG
                        || message.contains("string or blob too big"))
                {
                    let ce = SqliteError::with_extended(code, message);
                    return Err(ce.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }));
                }
                x
            }
            Ok(x) => x,
            Err(e) => {
                if !cgen::is_explain(sql) {
                    // A statement the engine's parser rejects: when C's parser (the port)
                    // rejects it too, the message and the byte offset are C's (e.g. the
                    // first `SELECT` of a connection loses the offset of an error that
                    // `sqlite3Init()` clears, see `Db.encoding_fixed`).
                    let mut result = cgen::c_explain_tail(inner, sql);
                    apply_codegen_pragma_effects(inner)?;
                    if c_unloaded && result.2 && !inner.authorizer.is_some() && cgen::starts_create_table(sql) {
                        inner.ensure_schemas_loaded_for_prepare(false)?;
                        result = cgen::c_explain_tail(inner, sql);
                        apply_codegen_pragma_effects(inner)?;
                    }
                    if let (cgen::CExplain::Error { code, message, offset }, _, loaded) = result {
                        if loaded {
                            // C's sqlite3ReadSchema() loaded the schemas before the error
                            inner.db_set.c_mark_schemas_loaded();
                        }
                        let ce = SqliteError::with_extended(code, message);
                        return Err(ce.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }));
                    }
                    return Err(e);
                }
                let result = cgen::c_explain_tail(inner, sql);
                apply_codegen_pragma_effects(inner)?;
                match result {
                    (cgen::CExplain::Error { code, message, offset }, _, loaded) => {
                        if loaded {
                            // C's sqlite3ReadSchema() loaded the schemas before the error
                            inner.db_set.c_mark_schemas_loaded();
                        }
                        let ce = SqliteError::with_extended(code, message);
                        return Err(ce.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }));
                    }
                    (cgen::CExplain::Program(prog), tail_ofs, _) => {
                        c_explain_of_rejected = Some(prog);
                        let (stand_in, _) = parse_one("EXPLAIN SELECT 1")?;
                        (stand_in, &sql[tail_ofs.min(sql.len())..])
                    }
                    (cgen::CExplain::Unsupported, _, _) => return Err(e),
                }
            }
        };
        let consumed_len = sql.len().saturating_sub(tail.len());
        let raw_sql = sql[..consumed_len].to_owned();
        let unparsed_tail = tail.to_owned();

        let select_schema_use = stmt_opt.as_ref().and_then(|st| select_schema_use_of(inner, st, &raw_sql));
        // EXPLAIN does not open TEMP. Without its Btree the PRAGMA
        // file-control fails before SQLite loads any schemas.
        let unopened_temp_pragma_explain = !inner.db_set.is_temp_open()
            && matches!(stmt_opt.as_ref(), Some(Stmt::Explain { stmt, .. })
                if matches!(stmt.as_ref(), Stmt::Pragma { schema: Some(schema), .. }
                    if schema.eq_ignore_ascii_case("temp")));
        let needs_schema = !unopened_temp_pragma_explain && select_schema_use.as_ref().map_or_else(
            || stmt_opt.as_ref().is_some_and(stmt_loads_schema_on_prepare), |usage| usage.reads_schema,
        );
        // A statement that writes sqlite_stat1: C's in-memory statistics and the engine's may
        // differ until the next ANALYZE.
        {
            let target = match &stmt_opt {
                Some(Stmt::Insert(i)) => Some(&i.table),
                Some(Stmt::Update(u)) => Some(&u.table),
                Some(Stmt::Delete(d)) => Some(&d.table),
                Some(Stmt::DropTable { name, .. }) => Some(name),
                _ => None,
            };
            if let Some(t) = target
                && t.name.eq_ignore_ascii_case("sqlite_stat1")
            {
                // (the database whose sqlite_stat1 it is; every database if that is not known)
                let i_db = inner.db_set.find_relation_in_set(t).ok().flatten().map(|(id, _)| id.index());
                inner.db_set.c_mark_stat_dirty(i_db);
            }
        }
        // C reads the schema at prepare for more statements than the engine loads it for
        // (pragmas with PragFlg_NeedSchema, the query form of PRAGMA encoding).
        let journal_mode_schema = stmt_opt.as_ref()
            .is_some_and(|stmt| inner.journal_mode_needs_schema(stmt));
        let c_reads_schema = needs_schema || journal_mode_schema
            || stmt_opt.as_ref().is_some_and(crate::engine::c_pragma_reads_schema);
        let c_first_load = c_reads_schema && inner.db_set.c_any_schema_unloaded();
        if needs_schema
            && !matches!(stmt_opt, Some(Stmt::Explain { .. } | Stmt::AttachDatabase { .. }))
        {
            // ATTACH prepares against the schema without an OP_Transaction cookie check.
            // EXPLAIN only lists the program and leaves the cookie state pending.
            inner.db_set.c_apply_cookie_ahead();
        }
        if c_reads_schema {
            // sqlite3Pragma opens an explicitly named TEMP Btree before
            // sqlite3ReadSchema initializes the TEMP schema's cache setting.
            if !inner.db_set.is_temp_open()
                && matches!(stmt_opt.as_ref(), Some(Stmt::Pragma { schema: Some(schema), .. })
                    if schema.eq_ignore_ascii_case("temp"))
            {
                let encoding = inner.effective_encoding();
                inner.db_set.ensure_temp_open(encoding, inner.writable_schema)?;
            }
            inner.db_set.c_mark_schemas_loaded();
        }
        if !inner.db_set.is_temp_open()
            && let Some(ref st) = stmt_opt
            && stmt_references_temp_catalog(st, &inner.db_set)
        {
            let enc = inner.effective_encoding();
            inner.db_set.ensure_temp_open(enc, inner.writable_schema)?;
        }
        if needs_schema {
            inner.refresh_open_tx_schemas()?;
        }
        if journal_mode_schema
            || (needs_schema && inner.db_set.slots().iter().any(|s| s.btree.is_some() && !s.schema.loaded))
        {
            let _ = inner.ensure_schemas_loaded_for_prepare(false)?;
        }

        let VtabReadPrepare { machine: prepared_vtab, engine: prepared_pattern, pattern_bind_mask } =
            check_c_prepare_error(inner, stmt_opt.as_ref(), select_schema_use.as_ref(), &raw_sql, None)?;

        if c_first_load {
            // sqlite3Init() -> sqlite3AnalysisLoad() on fresh schema objects
            inner.db_set.c_note_stats(false);
        }

        // The parser probe reached a virtual table constructor. Connect it once here
        // so declare_vtab sees the pending interrupt and errors bypass schema retry.
        if interrupted_constructor
            && let Some(ref st) = stmt_opt
        {
            inner.with_default_exec_ctx(shared, ActivitySummary::default(), |ctx| {
                ctx.stmt_tx.interrupt_vtab_declaration = true;
                crate::vtab::ensure_stmt_vtabs_connected(ctx, st)
            })?;
        }

        // The port of C's code generator reaches the virtual tables through the engine's
        // connected instances (C connects them while it prepares the statement): connect the
        // ones an EXPLAIN names now. An error is the engine's to report (try_compile below).
        if !interrupted_constructor
            && let Some(ref st @ Stmt::Explain { .. }) = stmt_opt
        {
            let _ = inner.with_default_exec_ctx(shared, ActivitySummary::default(), |ctx| {
                crate::vtab::ensure_stmt_vtabs_connected(ctx, st)
            });
        }

        // `EXPLAIN <stmt>`: C's listing (or C's compile error) when the port of C's code
        // generator supports the statement; the engine's own output otherwise.
        let _ = cgen::take_c_temp_opened();
        let _ = cgen::take_c_rowest_clamped();
        let _ = cgen::take_c_pragma_effects();
        let c_explain = match c_explain_of_rejected {
            Some(prog) => Some(prog),
            None => {
                let result = Self::c_explain_of(inner, stmt_opt.as_ref(), &raw_sql, None);
                apply_codegen_pragma_effects(inner)?;
                result?
            }
        };
        let c_row_pragma = prepare_row_pragma(inner, stmt_opt.as_ref(), &raw_sql)?;
        let mut c_prepared_pragma = prepare_constant_pragma(
            inner, stmt_opt.as_ref(), &raw_sql, c_row_pragma.is_some(),
        )?;
        let authorized_pragma = if inner.authorizer.is_some()
            && (c_prepared_pragma.is_some() || is_function_list_pragma(stmt_opt.as_ref()))
        {
            stmt_opt.clone()
        } else {
            None
        };
        let c_integer_collation = prepare_integer_collation_select(inner, stmt_opt.as_ref(), select_schema_use.as_ref(), &raw_sql)?;
        let c_prepared_default_cache = prepare_default_cache_pragma(inner, stmt_opt.as_ref(), &raw_sql)?;
        let c_prepared_auto_vacuum = prepare_auto_vacuum_pragma(inner, stmt_opt.as_ref(), &raw_sql)?;
        // C's ALTER TABLE (RENAME TO, RENAME COLUMN, DROP COLUMN of a non-TEMP table) reads
        // `temp.sqlite_schema` in a nested statement, which opens the temp database while the
        // statement is prepared (`sqlite3OpenTempDatabase()`, also under EXPLAIN: the nested
        // parse clears `explain`). The port of C's code generator decides; the engine's temp
        // database follows.
        // The prepare of C's CREATE INDEX raises the row estimate of C's live table (also under
        // EXPLAIN; `sqlite3DefaultRowEst()`): recorded for the generator's later statements.
        // (CREATE INDEX only raises an estimate below 99, which only statistics give: without
        // any, C's prepare has no side effect to mirror and is not run)
        let c_has_stats = || {
            inner
                .db_set
                .slots()
                .iter()
                .any(|s| !s.schema.stat1_rows.is_empty() || !s.c_stat_seen.is_empty())
        };
        if matches!(stmt_opt, Some(Stmt::AlterTable { .. }))
            || (matches!(stmt_opt, Some(Stmt::CreateIndex(_)))
                && !vdbe_host::exec_switch_on()
                && c_has_stats())
        {
            let (r, _, _) = cgen::c_prepare_quiet(inner, &raw_sql);
            inner.db_set.c_alter_compiled =
                matches!(r, sqliters_codegen::PrepareResult::Program(_));
        }
        if cgen::take_c_temp_opened() && !inner.db_set.is_temp_open() {
            let enc = inner.effective_encoding();
            inner.db_set.ensure_temp_open(enc, inner.writable_schema)?;
        }
        for (i_db, t) in cgen::take_c_rowest_clamped() {
            if let Some(slot) = inner.db_set.slot_mut(DatabaseId(i_db)) {
                slot.c_rowest_tables.insert(t);
            }
        }

        // Diagnostic switch SQLITERS_VDBE_EXEC: C's compile result of an INSERT / UPDATE /
        // DELETE / CREATE INDEX decides before the engine's prepare (C's error is the error of the prepare).
        let c_write = Self::c_write_of(shared, inner, stmt_opt.as_ref(), &raw_sql, None)?;
        if cgen::take_c_temp_opened() && !inner.db_set.is_temp_open() {
            let enc = inner.effective_encoding();
            inner.db_set.ensure_temp_open(enc, inner.writable_schema)?;
        }
        for (i_db, t) in cgen::take_c_rowest_clamped() {
            if let Some(slot) = inner.db_set.slot_mut(DatabaseId(i_db)) {
                slot.c_rowest_tables.insert(t);
            }
        }

        let try_compile =
            |inner: &mut ConnectionInner, stmt_opt: Option<Stmt>| -> Result<CompiledArtifacts> {
                check_create_generated_column_errors(inner, stmt_opt.as_ref(), &raw_sql)?;
                if !interrupted_constructor
                    && let Some(ref st) = stmt_opt
                {
                    inner.with_default_exec_ctx(shared, ActivitySummary::default(), |ctx| {
                        crate::vtab::ensure_stmt_vtabs_connected(ctx, st)
                    })?;
                }
                compile_parsed_stmt(
                    stmt_opt,
                    &inner.db_set,
                    inner.writable_schema,
                    inner.foreign_keys,
                    inner.recursive_triggers,
                    inner.count_changes,
                    inner.runtime.enable_test_functions,
                    &inner.functions,
                    &inner.collations,
                    &mut inner.authorizer,
                )
            };

        // (decision trace only: the statement, to report what a failed compilation had
        // decided before it failed)
        #[allow(unexpected_cfgs)]
        let tr_stmt: Option<Stmt> = {
            #[cfg(sqliters_dtrace)]
            {
                stmt_opt.clone()
            }
            #[cfg(not(sqliters_dtrace))]
            {
                None
            }
        };
        let tr_failed = |inner: &ConnectionInner| {
            if !DTRACE_IN_BATCH.with(std::cell::Cell::get)
                && let Some(Stmt::Insert(ins)) = &tr_stmt
            {
                engine::dtrace_xfer_decision_of_failed_compile(
                    ins,
                    &inner.db_set,
                    inner.foreign_keys,
                    inner.count_changes,
                );
            }
        };
        // Diagnostic switch SQLITERS_VDBE_EXEC: a SELECT the engine's prepare rejects is
        // decided by C's compile result, as an INSERT / UPDATE / DELETE is (c_write_of): C's
        // error is the error of the prepare; a statement C compiles runs C's program on the
        // machine. `err` stays when the generator leaves the statement to the engine.
        let schema_free_fallback = std::cell::RefCell::new(None);
        let row_case_fallback = std::cell::RefCell::new(None);
        let c_read_decides = |inner: &mut ConnectionInner, stmt: Option<Stmt>, err: SqliteError| -> Result<CompiledArtifacts> {
            let err = refine_prepare_error(inner, stmt.as_ref(), &raw_sql, err);
            if err.code == ErrorCode::Error && err.message.starts_with("no such table:")
                && select_schema_use.as_ref().is_some_and(|usage| usage.btree_mask == Some(0))
                && let Some((artifacts, program)) = schema_free_read_fallback(inner, stmt.clone(), &raw_sql)?
            {
                schema_free_fallback.replace(Some(program));
                return Ok(artifacts);
            }
            if let Some((artifacts, program)) =
                row_case_read_fallback(inner, stmt.as_ref(), &raw_sql, None, &err)?
            {
                row_case_fallback.replace(Some(program));
                return Ok(artifacts);
            }
            if !vdbe_host::exec_switch_on() || !matches!(stmt, Some(Stmt::Select(_))) {
                return Err(err);
            }
            let probe = read_artifacts(stmt.clone(), Vec::new());
            match vdbe_host::machine_program(inner, stmt.as_ref(), &raw_sql, probe.max_param) {
                Err(c_err) => Err(c_err),
                Ok(Some(prog)) => Ok(read_artifacts(stmt, vdbe_host::column_names(&prog).unwrap_or_default())),
                Ok(None) => Err(err),
            }
        };
        let is_create_vtab = matches!(stmt_opt, Some(Stmt::CreateVirtualTable { .. }));
        let mut artifacts = match try_compile(inner, stmt_opt.clone()) {
            Ok(a) => a,
            // CREATE VIRTUAL TABLE with an unknown module: C compiles the statement and fails
            // at OP_VCreate, after OP_ParseSchema changed the schema; in autocommit mode
            // sqlite3RollbackAll() then resets all schemas (the engine fails at prepare).
            Err(err)
                if is_create_vtab
                    && (err.message.starts_with("no such module:")
                        || err.message.starts_with("vtable constructor failed")) =>
            {
                if inner.is_autocommit() {
                    inner.db_set.c_reset_all_schemas();
                } else {
                    // Inside a transaction only the statement is rolled back: C's in-memory
                    // schema cookie stays ahead of the file until the next cookie check.
                    let i_db = match &stmt_opt {
                        Some(Stmt::CreateVirtualTable { name, .. }) => name
                            .schema
                            .as_deref()
                            .and_then(|s| inner.db_set.find_db_id(s))
                            .map_or(0, |id| id.index()),
                        _ => 0,
                    };
                    inner.db_set.c_note_cookie_ahead(i_db);
                }
                tr_failed(inner);
                return Err(err);
            }
            // (C compiles the statement: an error of the engine's own validation is the
            // engine's defect, not a reason for EXPLAIN to fail)
            Err(err) if c_explain.is_some() && err.code == ErrorCode::Error => {
                explain_artifacts(stmt_opt.clone())
            }
            // (C compiled the statement and the machine runs C's program: the engine's own
            // rejection does not count)
            Err(_) if c_write.is_some() => write_artifacts(stmt_opt.clone()),
            Err(err)
                if needs_schema
                    && err.code == ErrorCode::Error
                    && inner.db_set.slots().iter().any(|s| {
                        s.btree
                            .as_ref()
                            .is_some_and(|bt| bt.transaction_state() == TransactionState::Open)
                    }) =>
            {
                // Cached schema might be stale due to an external writer: check on-disk cookies once!
                if inner.ensure_schemas_loaded_for_prepare(true)? {
                    match try_compile(inner, stmt_opt.clone()) {
                        Ok(a) => a,
                        Err(e) => match c_read_decides(inner, stmt_opt, e) {
                            Ok(a) => a,
                            Err(e) => {
                                tr_failed(inner);
                                return Err(e);
                            }
                        },
                    }
                } else {
                    match c_read_decides(inner, stmt_opt, err) {
                        Ok(a) => a,
                        Err(e) => {
                            tr_failed(inner);
                            return Err(e);
                        }
                    }
                }
            }
            Err(err) => match c_read_decides(inner, stmt_opt.clone(), err) {
                Ok(a) => a,
                Err(e) => {
                    tr_failed(inner);
                    return Err(e);
                }
            },
        };

        if !inner.db_set.is_temp_open()
            && artifacts.stmt.as_ref().is_some_and(creates_temp_table)
        {
            // sqlite3StartTable reads the TEMP schema before opening its Btree
            // in sqlite3BeginWriteOperation. Preparing the DDL creates no table.
            let encoding = inner.effective_encoding();
            let temp = inner.db_set.ensure_temp_open(encoding, inner.writable_schema)?;
            temp.schema.loaded = true;
        }
        apply_prepare_auto_vacuum_pragma(inner, &mut artifacts, c_prepared_auto_vacuum);
        if let Some(prog) = &c_explain {
            // sqlite3VdbeList lists instructions; it does not run their transactions.
            artifacts.category = Some(StmtCategory::NoLockPragma);
            artifacts.requires_schema = false;
            artifacts.column_names = explain_column_names(prog.explain);
            // The parameters of the statement as C numbers them.
            artifacts.max_param = artifacts.max_param.max(prog.n_var as usize);
            for (name, num) in &prog.p_vlist.a {
                if !name.starts_with('?') {
                    artifacts.named_params.entry(name.clone()).or_insert(*num as usize);
                }
            }
        }

        let authorized_program = prepare_authorized_function_list(
            inner, authorized_pragma.as_ref(), &raw_sql, &mut artifacts, &mut c_prepared_pragma,
        )?;
        let c_machine = if authorized_program.is_some() {
            authorized_program
        } else if let Some(program) = c_row_pragma.or(c_integer_collation.filter(|p| p.n_var as usize == artifacts.max_param)) {
            apply_data_free_program(&mut artifacts, &program);
            Some(program)
        } else if let Some(program) = row_case_fallback.into_inner() {
            Some(program)
        } else {
            Self::c_machine_of(inner, &mut artifacts, &raw_sql, c_explain.is_some(), select_schema_use.as_ref(), None, prepared_vtab)?
                .or_else(|| schema_free_fallback.into_inner())
        };
        let rtree_rowid_join = c_machine.is_none().then(|| {
            engine::prepare_rtree_rowid_join(inner, artifacts.stmt.as_ref(), &raw_sql)
        }).flatten();
        let read_scan_vm_steps = c_machine.is_none().then(|| {
            vdbe_host::ReadScanVmSteps::prepare(inner, artifacts.stmt.as_ref(), &raw_sql)
        }).flatten();
        let prepared_vtab_scan = if prepared_pattern.is_some() {
            prepared_pattern
        } else if c_write.is_none() && c_machine.is_none() {
            Self::prepare_engine_vtab_scan(shared, inner, artifacts.stmt.as_ref(), &raw_sql)?
        } else {
            None
        };
        let prepared_vtab_rowid_join = if c_machine.is_none() {
            Self::prepare_live_vtab_rowid_join(shared, inner, artifacts.stmt.as_ref(), &raw_sql)?
        } else {
            None
        };
        let prepared_vtab_scalar_projections = if c_machine.is_none() {
            engine::prepare_vtab_scalar_projections(artifacts.stmt.as_ref(), &inner.db_set, &inner.functions)?
        } else {
            None
        };
        apply_prepared_pragma(&mut artifacts, &mut c_prepared_pragma, authorized_pragma.as_ref());
        if let Some(prog) = &c_write
            && artifacts.category != Some(StmtCategory::Control)
        {
            Self::apply_c_write(&mut artifacts, prog);
        }

        let hid = inner.register_handle(HandleKind::Statement);
        apply_select_schema_use(&mut artifacts, select_schema_use.as_ref());
        let preserve_prepared_column_names =
            apply_select_column_names(inner, &mut artifacts, &raw_sql, c_machine.as_deref());
        let compiled_read_schemas = PreparedReadSchema::prepare_read(
            &mut artifacts, select_schema_use.as_ref(), c_machine.as_deref(), &inner.db_set,
        );
        let c_is_reader = c_explain.as_ref().or(c_machine.as_ref()).or(c_write.as_ref())
            .map(|p| p.b_is_reader).or_else(|| select_schema_use.as_ref().and_then(|u| u.is_reader))
            .unwrap_or(artifacts.category.is_some_and(|c| c != StmtCategory::NoLockPragma));
        let c_small_int_bind_mask = small_int_extremum_bind_mask(
            inner, artifacts.stmt.as_ref(), select_schema_use.as_ref(), &raw_sql,
        );
        let op_transaction_db_mask = compute_op_transaction_db_mask(
            &artifacts,
            select_schema_use.as_ref(),
            c_machine.as_deref(),
            c_write.as_deref(),
            &inner.db_set,
        );
        Ok(Self {
            shared: Arc::clone(shared),
            handle_id: Some(hid),
            mode,
            raw_sql,
            stmt: artifacts.stmt,
            requires_schema: artifacts.requires_schema,
            read_io_during_prepare: false,
            c_is_reader,
            compiled_defer_fks: inner.db_set.c_defer_foreign_keys(),
            compiled_ignore_checks: inner.db_set.c_ignore_checks(),
            compiled_reverse_order: inner.db_set.c_flags_toggled()
                & sqliters_codegen::consts::SQLITE_ReverseOrder != 0,
            compiled_recursive_triggers: inner.recursive_triggers,
            compiled_count_changes: inner.count_changes,
            category: artifacts.category,
            compiled_vdbe: artifacts.compiled_vdbe,
            compiled_fast_read: artifacts.compiled_fast_read,
            rtree_rowid_join,
            prepared_vtab_scan,
            prepared_vtab_scalar_projections,
            prepared_vtab_rowid_join,
            c_vtab_pattern_bind_mask: pattern_bind_mask,
            read_scan_vm_steps,
            c_explain,
            c_machine,
            c_machine_vm: None,
            engine_sort_operations: 0,
            write_vm_counters: [0; 9],
            legacy_order_sort: None,
            bound_limit_sort_skipped: false,
            c_machine_write: c_write,
            c_machine_fixed: false,
            cached_read_vm: None,
            write_vm_scratch: sqliters_vdbe::VdbeWriteScratch::default(),
            compiled_function_generation: inner.functions.function_generation(),
            compiled_schema_generation: inner.schema_generation,
            compiled_v1_expire_generation: inner.v1_expire_generation,
            c_sorter_owns_rows: select_schema_use.as_ref().is_some_and(|usage| usage.sorter_owns_rows),
            compiled_advisory_expire_generation: inner.advisory_expire_generation,
            compiled_c_expire_seq: inner.db_set.c_expire_seq(),
            compiled_slot_cookies: inner.snapshot_slot_cookies(),
            compiled_late_drop_gens: inner.snapshot_late_drop_gens(),
            op_transaction_db_mask,
            compiled_read_schemas,
            c_small_int_bind_mask,
            last_execution_path: "none",
            expired: false,
            c_v1_expired_before_run: false,
            c_v1_late_drop_expired: false,
            c_v1_retained_expiry_diagnostic: false,
            c_v1_app_aggregate_diagnostic: false,
            c_v1_write_exec_diagnostic: false,
            c_nested_write_diagnostic: false,
            c_nested_extended_codes: true,
            c_write_expired_by_binding: false,
            c_reprepare_count: 0,
            c_reprepare_after_schema_check: false,
            column_names: artifacts.column_names,
            preserve_prepared_column_names,
            params: vec![Value::Null; artifacts.max_param],
            param_text_encodings: vec![None; artifacts.max_param],
            named_params: artifacts.named_params,
            ignored_fk_parent_tables: artifacts.ignored_fk_parent_tables,
            unparsed_tail,
            lifecycle: StatementLifecycle::Ready,
            deferred_error: None,
            c_prepared_pragma,
            c_prepared_default_cache,
            c_prepared_auto_vacuum,
        })
    }

    /// Remaining uncompiled SQL text after the first semicolon (`pzTail` in `sqlite3_prepare_v2`).
    #[inline]
    pub fn tail(&self) -> &str {
        &self.unparsed_tail
    }

    /// Original SQL text compiled for this statement (`sqlite3_sql`).
    #[inline]
    pub fn sql(&self) -> &str {
        &self.raw_sql
    }

    /// Preparation mode (`V2` or `V1`).
    #[inline]
    pub fn prepare_mode(&self) -> PrepareMode {
        self.mode
    }

    /// Reports the automatic reprepare count and whether the last one followed
    /// a schema check during execution.
    #[doc(hidden)]
    pub fn c_reprepare_status(&self) -> (u32, bool) {
        (self.c_reprepare_count, self.c_reprepare_after_schema_check)
    }

    /// `sqlite3_expired()`: `sqlite3ExpirePreparedStatements()` has run since the statement
    /// was prepared (it is prepared again before its next step).
    pub fn c_expired(&self) -> bool {
        if self.expired {
            return true;
        }
        let Ok(session) = self.shared.enter() else { return false };
        let inner = session.inner();
        self.compiled_c_expire_seq != inner.db_set.c_expire_seq()
            || self.compiled_advisory_expire_generation != inner.advisory_expire_generation
    }

    /// Whether the legacy step failed before executing an instruction.
    #[doc(hidden)]
    pub fn c_v1_expired_before_run(&self) -> bool {
        self.c_v1_expired_before_run
    }

    /// Whether SQLite's reset/finalize transfers this statement's diagnostic.
    #[doc(hidden)]
    pub fn c_cleanup_transfers_diagnostic(&self) -> bool {
        !matches!(self.lifecycle, StatementLifecycle::Ready) && !self.c_v1_expired_before_run
    }

    /// A C adapter supplies the connection error mask used by nested SQLite APIs.
    #[doc(hidden)]
    pub fn set_c_nested_extended_codes(&mut self, enabled: bool) {
        self.c_nested_extended_codes = enabled;
    }

    /// The last legacy write step retained the nested API's connection message.
    #[doc(hidden)]
    pub fn c_nested_write_diagnostic(&self) -> bool {
        self.c_nested_write_diagnostic
    }

    fn c_v1_read_exec_diagnostic(&self, error: Option<&SqliteError>) -> bool {
        self.mode == PrepareMode::V1
            && self.category == Some(StmtCategory::Read)
            && !self.read_io_during_prepare
            && error.is_some_and(|error| matches!(error.code, ErrorCode::Mismatch | ErrorCode::TooBig))
    }

    /// A legacy step can autoreset a previously run statement and transfer its diagnostic.
    #[doc(hidden)]
    pub fn c_legacy_autoreset_transfers_diagnostic(&self) -> bool {
        let StatementLifecycle::Halted { last_error } = &self.lifecycle else {
            return false;
        };
        self.mode == PrepareMode::V1
            && !self.c_v1_expired_before_run
            && (self.is_journal_mode_pragma()
                || self.c_v1_write_exec_diagnostic
                || self.c_v1_read_exec_diagnostic(last_error.as_ref())
                || last_error.as_ref().is_some_and(|error| self.is_readonly_application_header_error(error))
                || self.expired
                    && (self.is_integrity_or_quick_check_pragma()
                        || last_error.as_ref().is_some_and(|error| error.code == ErrorCode::Schema)))
    }

    /// Number of bind parameters in this statement (`sqlite3_bind_parameter_count`).
    #[inline]
    pub fn parameter_count(&self) -> usize {
        self.params.len()
    }

    /// Named parameter map (`:name` / `$name` / `@name` -> 1-based parameter index).
    #[inline]
    pub fn named_parameters(&self) -> &HashMap<String, usize> {
        &self.named_params
    }

    /// Number of result columns (`sqlite3_column_count`).
    #[inline]
    pub fn column_count(&self) -> usize {
        self.column_names.len()
    }

    /// Result column names (`sqlite3_column_name`).
    #[inline]
    pub fn column_names(&self) -> &[String] {
        &self.column_names
    }

    /// Declared column type string (`sqlite3_column_decltype`) for result column `col_idx`, if
    /// the column directly references a table or virtual table column.
    pub fn column_decltype(&self, col_idx: usize) -> Option<String> {
        let Some(Stmt::Select(ref sel)) = self.stmt else {
            return None;
        };
        if !sel.body.compounds.is_empty() {
            return None;
        }
        let SelectCore::Select {
            projection: ref columns,
            from: Some(ref fc),
            ..
        } = sel.body.head
        else {
            return None;
        };
        let guard = self.shared.inner.try_lock().ok()?;
        let db_set = &guard.db_set;

        struct SrcTable {
            alias: String,
            all_cols: Vec<(String, Option<String>, bool)>,
        }
        let load_tos = |tos: &sqliters_syntax::TableOrSubquery| -> Option<SrcTable> {
            let sqliters_syntax::TableOrSubquery::Table {
                ref name,
                ref alias,
                ..
            } = *tos
            else {
                return None;
            };
            let eff = alias.clone().unwrap_or_else(|| name.name.clone());
            if let Ok(Some((_, crate::db_set::ResolvedRelation::Table(tbl)))) =
                db_set.find_relation_in_set(name)
            {
                let cols = tbl
                    .columns
                    .iter()
                    .map(|c| (c.name.clone(), Some(c.type_name.clone()), false))
                    .collect();
                return Some(SrcTable {
                    alias: eff,
                    all_cols: cols,
                });
            }
            if let Some((_, _, entry)) = db_set.find_connected_vtab_entry_in_set(name, true) {
                let decl = &entry.declared;
                let function_list = entry.is_eponymous_only
                    && entry.module_name.eq_ignore_ascii_case("pragma_function_list");
                let cols = decl
                    .table_schema
                    .columns
                    .iter()
                    .enumerate()
                    .map(|(i, c)| {
                        let datatype = (!function_list || !c.type_name.is_empty())
                            .then(|| c.type_name.clone());
                        (c.name.clone(), datatype, decl.is_hidden(i))
                    })
                    .collect();
                return Some(SrcTable {
                    alias: eff,
                    all_cols: cols,
                });
            }
            None
        };

        let mut srcs = Vec::new();
        if let Some(h) = load_tos(&fc.head) {
            srcs.push(h);
        }
        for j in &fc.joins {
            if let Some(r) = load_tos(&j.right) {
                srcs.push(r);
            }
        }

        let mut decls: Vec<Option<String>> = Vec::new();
        for rc in columns {
            match rc {
                sqliters_syntax::ResultColumn::Star => {
                    for s in &srcs {
                        for (_, dt, hidden) in &s.all_cols {
                            if !*hidden {
                                decls.push(dt.clone());
                            }
                        }
                    }
                }
                sqliters_syntax::ResultColumn::TableStar { table: tname, .. } => {
                    for s in &srcs {
                        if s.alias.eq_ignore_ascii_case(tname) {
                            for (_, dt, hidden) in &s.all_cols {
                                if !*hidden {
                                    decls.push(dt.clone());
                                }
                            }
                        }
                    }
                }
                sqliters_syntax::ResultColumn::Expr { expr, .. } => {
                    if let sqliters_syntax::Expr::Column(cref) = expr {
                        let mut found = None;
                        for s in &srcs {
                            if cref
                                .table
                                .as_ref()
                                .is_some_and(|t| !s.alias.eq_ignore_ascii_case(t))
                            {
                                continue;
                            }
                            if let Some((_, dt, _)) = s
                                .all_cols
                                .iter()
                                .find(|(cn, _, _)| cn.eq_ignore_ascii_case(&cref.column))
                            {
                                found = dt.clone();
                                break;
                            }
                        }
                        decls.push(found);
                    } else {
                        decls.push(None);
                    }
                }
            }
        }
        decls.into_iter().nth(col_idx).flatten()
    }

    /// Returns `true` if this statement is currently paused in `Running` (`SQLITE_ROW` / retryable `Busy`)
    /// (`sqlite3_stmt_busy`).
    #[inline]
    pub fn is_busy(&self) -> bool {
        matches!(self.lifecycle, StatementLifecycle::Running(_))
    }

    /// Marks this prepared statement as expired (`sqlite3ExpirePreparedStatements`), forcing V2
    /// statements to reprepare on the next [`Statement::step`] (`PrepareMode::V1` returns
    /// `ErrorCode::Schema`).
    #[inline]
    pub fn expire(&mut self) {
        self.expired = true;
        self.c_write_expired_by_binding = false;
    }

    fn ensure_ready_for_bind(&self) -> Result<()> {
        if !matches!(self.lifecycle, StatementLifecycle::Ready) {
            return Err(SqliteError::misuse(format!(
                "bind on a busy prepared statement: [{}]",
                self.raw_sql.trim()
            )));
        }
        Ok(())
    }

    fn check_bind_index(&self, index_1_based: usize) -> Result<()> {
        if index_1_based == 0 || index_1_based > self.params.len() {
            return Err(SqliteError::new(
                ErrorCode::Range,
                format!("column/bind index {index_1_based} out of range"),
            ));
        }
        Ok(())
    }

    fn check_bind_size(&mut self, index: usize, len: usize, limit: usize) -> Result<()> {
        if len > limit {
            // C vdbeUnbind clears the old value before validating the new payload.
            self.params[index] = Value::Null;
            self.param_text_encodings[index] = None;
            return Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big"));
        }
        Ok(())
    }

    fn set_bound_value(&mut self, index_1_based: usize, value: impl Into<Value>, settings: BindingSettings) -> Result<()> {
        self.check_bind_index(index_1_based)?;
        let value = value.into();
        self.expire_for_binding(index_1_based, Some(&value));
        let index = index_1_based - 1;
        self.check_bind_size(index, value.as_bytes().map_or(0, <[u8]>::len), settings.length_limit)?;
        self.param_text_encodings[index] = matches!(value, Value::Text(_)).then_some(settings.encoding);
        self.params[index] = value;
        Ok(())
    }

    fn set_bound_text(&mut self, index_1_based: usize, text: &str, settings: BindingSettings) -> Result<()> {
        self.check_bind_index(index_1_based)?;
        self.expire_for_binding(index_1_based, None);
        let index = index_1_based - 1;
        self.check_bind_size(index, text.len(), settings.length_limit)?;
        self.param_text_encodings[index] = Some(settings.encoding);
        let slot = &mut self.params[index];
        if let Value::Text(buffer) = slot {
            buffer.clear();
            buffer.push_str(text);
        } else {
            *slot = Value::Text(text.to_owned());
        }
        Ok(())
    }

    fn set_bound_values(&mut self, values: &[Value], settings: BindingSettings) -> Result<()> {
        self.ensure_ready_for_bind()?;
        if values.len() > self.params.len() {
            return Err(SqliteError::new(
                ErrorCode::Range,
                format!(
                    "bind_all supplied {} values for {} parameters",
                    values.len(),
                    self.params.len()
                ),
            ));
        }
        for (i, v) in values.iter().enumerate() {
            self.expire_for_binding(i + 1, Some(v));
            self.check_bind_size(i, v.as_bytes().map_or(0, <[u8]>::len), settings.length_limit)?;
            self.param_text_encodings[i] = matches!(v, Value::Text(_)).then_some(settings.encoding);
            self.params[i] = v.clone();
        }
        Ok(())
    }

    fn bind_all_in_session(&mut self, inner: &ConnectionInner, values: &[Value]) -> Result<()> {
        inner.ensure_usable()?;
        self.set_bound_values(values, inner.binding_settings())
    }

    #[inline]
    fn can_fast_bind(&self) -> bool {
        self.handle_id.is_some()
            && self.shared.conn_state.load(Ordering::Acquire) == CONN_STATE_OPEN
            && !self.shared.has_pending_drops.load(Ordering::Acquire)
            && !self.shared.gate_busy.load(Ordering::Acquire)
    }

    fn positional_bind_error(inner: &mut ConnectionInner, error: SqliteError) -> SqliteError {
        if matches!(error.code, ErrorCode::Range | ErrorCode::TooBig) {
            // sqlite3Error replaces the message and retains the previous byte offset.
            inner.c_retained_error_message = None;
            inner.c_connection_diagnostic_code = error.code;
            let offset = usize::try_from(inner.c_error_byte_offset).unwrap_or(SqliteError::NO_OFFSET);
            return SqliteError::new(error.code, error.code.as_str()).with_offset(offset);
        }
        error
    }

    fn check_fast_positional_bind(&self, result: Result<()>) -> Result<()> {
        if let Err(error) = result {
            if matches!(error.code, ErrorCode::Range | ErrorCode::TooBig) {
                let mut session = self.shared.enter()?;
                return Err(Self::positional_bind_error(session.inner_mut(), error));
            }
            return Err(error);
        }
        Ok(())
    }

    /// Binds a 1-based parameter (`?1`, `?`, etc.) (`sqlite3_bind_*`).
    /// Requires the statement to be in `Ready` state (`ErrorCode::Misuse` if `Running` or `Halted` without `reset()`).
    #[inline]
    pub fn bind(&mut self, index_1_based: usize, value: impl Into<Value>) -> Result<&mut Self> {
        if self.can_fast_bind() {
            self.ensure_ready_for_bind()?;
            let result = self.set_bound_value(index_1_based, value, self.shared.binding_settings());
            self.check_fast_positional_bind(result)?;
            return Ok(self);
        }
        let shared = Arc::clone(&self.shared);
        let mut session = shared.enter()?;
        session.inner().ensure_usable()?;
        self.ensure_ready_for_bind()?;
        self.set_bound_value(index_1_based, value, session.inner().binding_settings())
            .map_err(|e| Self::positional_bind_error(session.inner_mut(), e))?;
        drop(session);
        Ok(self)
    }

    /// `sqlite3_bind_zeroblob()`: a BLOB of `n` zero bytes. Unlike the other binds, its size
    /// is not checked against SQLITE_LIMIT_LENGTH here: `OP_Variable` checks it when the
    /// statement runs.
    pub fn bind_zeroblob(&mut self, index_1_based: usize, n: usize) -> Result<&mut Self> {
        self.bind_unchecked_size(index_1_based, Value::Blob(vec![0u8; n]))
    }

    /// A bind whose size the caller has checked against SQLITE_LIMIT_LENGTH in C's terms
    /// (`sqlite3_bind_text16()` counts the UTF-16 bytes), or that C does not check.
    pub fn bind_unchecked_size(&mut self, index_1_based: usize, value: Value) -> Result<&mut Self> {
        let shared = Arc::clone(&self.shared);
        let mut session = shared.enter()?;
        session.inner().ensure_usable()?;
        self.ensure_ready_for_bind()?;
        let mut settings = session.inner().binding_settings();
        settings.length_limit = usize::MAX;
        self.set_bound_value(index_1_based, value, settings)
            .map_err(|e| Self::positional_bind_error(session.inner_mut(), e))?;
        drop(session);
        Ok(self)
    }

    /// Binds a 1-based text parameter (`sqlite3_bind_text`) from a borrowed `&str`, reusing any
    /// existing `String` buffer in the parameter slot without locking the connection gate.
    #[inline]
    pub fn bind_text(&mut self, index_1_based: usize, text: &str) -> Result<&mut Self> {
        if self.can_fast_bind() {
            self.ensure_ready_for_bind()?;
            let result = self.set_bound_text(index_1_based, text, self.shared.binding_settings());
            self.check_fast_positional_bind(result)?;
            return Ok(self);
        }
        let shared = Arc::clone(&self.shared);
        let mut session = shared.enter()?;
        session.inner().ensure_usable()?;
        self.ensure_ready_for_bind()?;
        self.set_bound_text(index_1_based, text, session.inner().binding_settings())
            .map_err(|e| Self::positional_bind_error(session.inner_mut(), e))?;
        drop(session);
        Ok(self)
    }

    /// Binds a named parameter (`:name`, `@name`, or `$name`).
    /// Requires the statement to be in `Ready` state (`ErrorCode::Misuse` if `Running` or `Halted` without `reset()`).
    #[inline]
    pub fn bind_named(&mut self, name: &str, value: impl Into<Value>) -> Result<&mut Self> {
        if self.can_fast_bind() {
            self.ensure_ready_for_bind()?;
            let Some(&idx) = self.named_params.get(name) else {
                return Err(SqliteError::new(
                    ErrorCode::Range,
                    format!("unknown bind parameter: {name}"),
                ));
            };
            let result = self.set_bound_value(idx, value, self.shared.binding_settings());
            self.check_fast_positional_bind(result)?;
            return Ok(self);
        }
        let shared = Arc::clone(&self.shared);
        let mut session = shared.enter()?;
        session.inner().ensure_usable()?;
        self.ensure_ready_for_bind()?;
        let Some(&idx) = self.named_params.get(name) else {
            return Err(SqliteError::new(
                ErrorCode::Range,
                format!("unknown bind parameter: {name}"),
            ));
        };
        self.set_bound_value(idx, value, session.inner().binding_settings())
            .map_err(|error| Self::positional_bind_error(session.inner_mut(), error))?;
        drop(session);
        Ok(self)
    }

    /// Binds a slice of positional parameters (`1..=values.len()`).
    /// Requires `Ready` state and `values.len() <= self.parameter_count()`.
    #[inline]
    pub fn bind_all(&mut self, values: &[Value]) -> Result<&mut Self> {
        if self.can_fast_bind() {
            let result = self.set_bound_values(values, self.shared.binding_settings());
            if result.as_ref().is_err_and(|error| error.code == ErrorCode::TooBig) {
                self.check_fast_positional_bind(result)?;
            } else {
                result?;
            }
            return Ok(self);
        }
        let shared = Arc::clone(&self.shared);
        let mut session = shared.enter()?;
        self.bind_all_in_session(session.inner(), values).map_err(|error| {
            if error.code == ErrorCode::TooBig {
                Self::positional_bind_error(session.inner_mut(), error)
            } else {
                error
            }
        })?;
        drop(session);
        Ok(self)
    }

    /// Clears all bound parameters to `NULL` (`sqlite3_clear_bindings`).
    ///
    /// Matches C `vdbeapi.c:sqlite3_clear_bindings`: enters the connection gate, does **not**
    /// require `Ready` state (`Ok(())` in `Ready`, `Running`, and `Halted`), and does **not**
    /// reset execution position, close cursors, or end active `ActivityTracker` leases.
    pub fn clear_bindings(&mut self) -> Result<()> {
        if self.can_fast_bind() {
            if self.c_bind_expmask() != 0 { self.expired = true; }
            self.params.fill(Value::Null);
            self.param_text_encodings.fill(None);
            return Ok(());
        }
        let shared = Arc::clone(&self.shared);
        let session = shared.enter()?;
        session.inner().ensure_usable()?;
        if self.c_bind_expmask() != 0 { self.expired = true; }
        self.params.fill(Value::Null);
        self.param_text_encodings.fill(None);
        Ok(())
    }

    fn transfer_c_cleanup_diagnostic(
        &self,
        inner: &mut ConnectionInner,
        shared: &ConnectionShared,
        ran: bool,
        result: &Result<()>,
    ) {
        if ran
            && let Err(error) = result
            && (self.c_v1_write_exec_diagnostic
                || (self.mode == PrepareMode::V2 && self.category == Some(StmtCategory::Write))
                || self.c_v1_read_exec_diagnostic(Some(error))
                || self.is_readonly_application_header_error(error))
        {
            inner.transfer_c_read_error(Some(error));
            return;
        }
        if !ran || !inner.uses_default_interrupt_flag(shared) {
            return;
        }
        if self.category != Some(StmtCategory::Read) {
            if result.is_ok() && self.category.is_some() && inner.c_flag_pragma_expiry().is_some() {
                inner.transfer_c_read_error(None);
            }
            return;
        }
        match result {
            Ok(()) => inner.transfer_c_read_error(None),
            Err(e)
                if !self.read_io_during_prepare
                    && (matches!(e.code, ErrorCode::Error | ErrorCode::Interrupt)
                        || self.c_v1_app_aggregate_diagnostic
                        || (self.legacy_ddl_rollback_reader(inner)
                            && e.extended_code == extended::SQLITE_ABORT_ROLLBACK)) =>
            {
                inner.transfer_c_read_error(Some(e));
            }
            Err(_) => {}
        }
    }

    /// Resets execution back to `Ready` while preserving bound parameter values (`sqlite3_reset`).
    ///
    /// Surfaces any error recorded on the prior `step()` or encountered while halting/committing
    /// active execution (`sqlite3VdbeReset`), while leaving the statement rewound to `Ready`
    /// (unless cleanup I/O poisoned the connection).
    pub fn reset(&mut self) -> Result<()> {
        self.c_v1_expired_before_run = false;
        self.deferred_error = None;
        if (matches!(self.lifecycle, StatementLifecycle::Ready)
            || (self.category != Some(StmtCategory::Read)
                && matches!(self.lifecycle, StatementLifecycle::Halted { last_error: None })))
            && self.can_fast_bind()
        {
            self.lifecycle = StatementLifecycle::Ready;
            return Ok(());
        }
        let shared = Arc::clone(&self.shared);
        let mut session = shared.enter()?;
        self.reset_in_session(&shared, session.inner_mut())
    }

    fn reset_in_session(
        &mut self,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<()> {
        let Some(hid) = self.handle_id else {
            return Err(SqliteError::misuse("statement already finalized"));
        };
        if let StatementLifecycle::Running(RunningExec::ParkedReturningWrite(state)) = &self.lifecycle {
            self.write_vm_counters = state.vm.a_counter;
        }
        if let ConnectionState::Poisoned(ref p_err) = inner.state {
            let p_err = p_err.clone();
            let prev = std::mem::replace(&mut self.lifecycle, StatementLifecycle::Ready);
            if let StatementLifecycle::Running(run) = prev {
                let _ = inner.finish_running_exec(hid, run, shared);
            }
            return Err(p_err);
        }
        inner.ensure_usable()?;

        let prev = std::mem::replace(&mut self.lifecycle, StatementLifecycle::Ready);
        let ran = !matches!(prev, StatementLifecycle::Ready);
        let retained_expiry_diagnostic = std::mem::take(&mut self.c_v1_retained_expiry_diagnostic);
        let result = match prev {
            StatementLifecycle::Ready => Ok(()),
            StatementLifecycle::Halted { last_error } => match last_error {
                Some(_) if retained_expiry_diagnostic => Err(inner.legacy_c_error_with_diagnostic(
                    ErrorCode::Schema, inner.c_connection_diagnostic_code,
                )),
                Some(err) => Err(err),
                None => Ok(()),
            },
            StatementLifecycle::Running(RunningExec::Vdbe {
                mut vm,
                read_instances,
                ..
            }) => {
                vm.reset_with_btree(&mut inner.db_set);
                self.cached_read_vm = Some(vm);
                inner.finish_activity(
                    hid,
                    ActivityFinish::ReadDone {
                        lease_cursors: Vec::new(),
                        read_instances,
                    },
                    shared,
                )
            }
            StatementLifecycle::Running(RunningExec::Machine {
                mut vm,
                no_lock,
                lease_cursors,
                read_instances,
                ..
            }) => {
                // sqlite3_reset in the middle of a result: sqlite3VdbeHalt, the Vdbe is kept
                vdbe_host::halt(inner, &mut vm);
                self.c_machine_vm = Some(vm);
                inner.finish_activity(
                    hid,
                    ConnectionInner::machine_activity_finish(no_lock, false, lease_cursors, read_instances),
                    shared,
                )
            }
            StatementLifecycle::Running(run) => inner.finish_running_exec(hid, run, shared),
        };
        self.transfer_c_cleanup_diagnostic(inner, shared, ran, &result);
        self.c_v1_app_aggregate_diagnostic = false;
        self.c_v1_write_exec_diagnostic = false;
        self.c_nested_write_diagnostic = false;
        result
    }

    /// Explicitly finalizes and consumes this [`Statement`] (`sqlite3_finalize`), finishing any
    /// active execution, unregistering the handle from the connection **once** (`Drop` becomes a
    /// no-op), and returning any prior execution or halt/cleanup error.
    pub fn finalize(mut self) -> Result<()> {
        let shared = Arc::clone(&self.shared);
        let mut session = shared.enter()?;
        self.finalize_in_session(&shared, session.inner_mut())
    }

    fn finalize_in_session(
        &mut self,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<()> {
        let Some(hid) = self.handle_id.take() else {
            return Ok(());
        };
        let prev = std::mem::replace(&mut self.lifecycle, StatementLifecycle::Ready);
        let ran = !matches!(prev, StatementLifecycle::Ready);
        let res = match prev {
            StatementLifecycle::Ready => {
                if let ConnectionState::Poisoned(ref p_err) = inner.state {
                    Err(p_err.clone())
                } else {
                    Ok(())
                }
            }
            StatementLifecycle::Halted { last_error } => match last_error {
                Some(_) if self.c_v1_retained_expiry_diagnostic => Err(inner.legacy_c_error_with_diagnostic(
                    ErrorCode::Schema, inner.c_connection_diagnostic_code,
                )),
                Some(err) => Err(err),
                None => {
                    if let ConnectionState::Poisoned(ref p_err) = inner.state {
                        Err(p_err.clone())
                    } else {
                        Ok(())
                    }
                }
            },
            StatementLifecycle::Running(run) => inner.finish_running_exec(hid, run, shared),
        };
        inner.open_handles.remove(&hid);
        inner.db_set.vtab_registry_mut().release_stmt(hid.0);
        self.transfer_c_cleanup_diagnostic(inner, shared, ran, &res);
        res
    }

    fn has_detached_slot(&self, inner: &ConnectionInner) -> bool {
        self.compiled_slot_cookies.iter().any(|&(inst, _, _)| {
            !inner
                .db_set
                .slots()
                .iter()
                .any(|s| s.schema_instance_id == inst && s.btree.is_some())
        })
    }

    fn late_drop_gen_changed(&self, inner: &ConnectionInner) -> bool {
        if self.compiled_late_drop_gens.is_empty() {
            return false;
        }
        for &(inst, compiled_gen) in &self.compiled_late_drop_gens {
            let Some((idx, slot)) = inner
                .db_set
                .slots()
                .iter()
                .enumerate()
                .find(|(_, s)| s.schema_instance_id == inst && s.btree.is_some())
            else {
                continue;
            };
            if let Some(mask) = self.op_transaction_db_mask
                && (mask & (1u32.checked_shl(idx as u32).unwrap_or(0))) == 0
            {
                continue;
            }
            if slot.late_drop_tx_gen != compiled_gen {
                return true;
            }
        }
        false
    }

    fn touches_late_drop_ahead(&self, inner: &ConnectionInner) -> bool {
        let Some(ld) = inner.db_set.late_drop_cookie_ahead() else {
            return false;
        };
        let bit = 1u32.checked_shl(ld.db_idx as u32).unwrap_or(0);
        match self.op_transaction_db_mask {
            Some(mask) => (mask & bit) != 0,
            None => self.requires_schema,
        }
    }

    #[inline]
    fn slot_cookies_changed(&self, inner: &ConnectionInner) -> bool {
        if self.late_drop_gen_changed(inner) {
            return true;
        }
        if let Some(schemas) = self.compiled_read_schemas {
            return schemas.changed(&inner.db_set);
        }
        if let Some(mask) = self.op_transaction_db_mask {
            return slot_cookies_changed_masked(&self.compiled_slot_cookies, &inner.db_set, mask);
        }
        if let [(inst, cookie, had_pages)] = *self.compiled_slot_cookies.as_slice() {
            let main_slot = inner.db_set.main_slot();
            if main_slot.schema_instance_id == inst && main_slot.btree.is_some() {
                return main_slot.schema.schema_cookie != cookie
                    || main_slot.schema.had_pages != had_pages;
            }
        }
        slot_cookies_changed_slice(&self.compiled_slot_cookies, &inner.db_set)
    }

    fn needs_reprepare(&self, inner: &ConnectionInner) -> bool {
        if self.expired
            || self.compiled_advisory_expire_generation != inner.advisory_expire_generation
            || self.compiled_c_expire_seq != inner.db_set.c_expire_seq()
        {
            return true;
        }
        // C detects schema changes through OP_Transaction. A constant PRAGMA
        // has no such check and keeps its prepared result when TEMP closes.
        if !self.requires_schema {
            return false;
        }
        // OP_Transaction tests the cookie and generation for its own database.
        if self.compiled_read_schemas.is_some() {
            return self.slot_cookies_changed(inner);
        }
        if self.category != Some(StmtCategory::Control) && self.has_detached_slot(inner) {
            return true;
        }
        match self.mode {
            PrepareMode::V1 => {
                self.compiled_v1_expire_generation != inner.v1_expire_generation
                    || self.slot_cookies_changed(inner)
            }
            PrepareMode::V2 => {
                self.compiled_schema_generation != inner.schema_generation
                    || self.compiled_v1_expire_generation != inner.v1_expire_generation
                    || self.slot_cookies_changed(inner)
            }
        }
    }

    fn reprepare_in_open_tx(&mut self, inner: &mut ConnectionInner) -> Result<()> {
        inner.db_set.vtab_registry_mut().unlock_pending();
        let (program, prev_stmt) = inner.db_set.vtab_registry_mut().begin_program();
        let result = self.recompile_in_open_tx(inner);
        let registry = inner.db_set.vtab_registry_mut();
        registry.enter_stmt(prev_stmt);
        match (result.is_ok(), self.handle_id) {
            (true, Some(handle)) => registry.adopt_program(program, handle.0),
            // (sqlite3Reprepare keeps the old program when the new one cannot be built)
            _ => registry.release_stmt(program),
        }
        inner.record_c_prepare_error(result.as_ref().err());
        result
    }

    fn recompile_in_open_tx(&mut self, inner: &mut ConnectionInner) -> Result<()> {
        for _ in 0..SQLITE_MAX_SCHEMA_RETRY {
            let parsed_stmt = match parse_one_for_prepare_limited(&self.raw_sql, inner.db_set.function_arg_limit()) {
                Ok((stmt, _)) => stmt,
                Err(_) if cgen::is_explain(&self.raw_sql) => None,
                Err(error) => return Err(error),
            };
            let select_schema_use = parsed_stmt.as_ref().and_then(|st| select_schema_use_of(inner, st, &self.raw_sql));
            let needs_schema = select_schema_use.as_ref().map_or_else(
                || parsed_stmt.as_ref().is_some_and(stmt_loads_schema_on_prepare), |usage| usage.reads_schema,
            );
            if !inner.db_set.is_temp_open()
                && let Some(ref st) = parsed_stmt
                && stmt_references_temp_catalog(st, &inner.db_set)
            {
                let enc = inner.effective_encoding();
                inner.db_set.ensure_temp_open(enc, inner.writable_schema)?;
            }
            if needs_schema || select_schema_use.is_none() {
                inner.refresh_open_tx_schemas()?;
            }
            let journal_mode_schema = parsed_stmt.as_ref()
                .is_some_and(|stmt| inner.journal_mode_needs_schema(stmt));
            if journal_mode_schema
                || (needs_schema && inner.db_set.slots().iter().any(|s| s.btree.is_some() && !s.schema.loaded))
            {
                let _ = inner.ensure_schemas_loaded_for_prepare(false)?;
            }
            if parsed_stmt.as_ref().is_some_and(creates_temp_table) {
                inner.db_set.c_mark_schemas_loaded();
            }
            let pattern_slots = vtab_pattern_bind_mask(parsed_stmt.as_ref());
            let engine_pattern = self.c_vtab_pattern_bind_mask & pattern_slots != 0
                && engine::prepares_engine_vtab_pattern(parsed_stmt.as_ref(), &inner.db_set);
            let machine_pattern = self.c_machine.as_ref().is_some_and(|program| {
                is_single_vtab_scan_select(parsed_stmt.as_ref(), program)
                    && program.expmask & pattern_slots != 0
            });
            let bound_pattern_values = (self.mode == PrepareMode::V2
                && !self.c_machine_fixed
                && !cgen::prepare_dump_requested(&self.raw_sql)
                && (engine_pattern || machine_pattern))
                .then_some(self.params.as_slice());
            let VtabReadPrepare { machine: prepared_vtab, engine: prepared_pattern, pattern_bind_mask }
                = check_c_prepare_error(
                inner, parsed_stmt.as_ref(), select_schema_use.as_ref(), &self.raw_sql,
                bound_pattern_values,
            )?;
            let (parsed_stmt, c_explain) = match parsed_stmt {
                None if cgen::is_explain(&self.raw_sql) => match cgen::c_explain_bound(inner, &self.raw_sql, &self.params) {
                    cgen::CExplain::Program(prog) => {
                        (parse_one("EXPLAIN SELECT 1").ok().and_then(|(st, _)| st), Some(prog))
                    }
                    _ => (None, None),
                },
                st => {
                    let c = Self::c_explain_of(inner, st.as_ref(), &self.raw_sql, Some(&self.params))?;
                    (st, c)
                }
            };
            apply_codegen_pragma_effects(inner)?;
            let c_row_pragma = prepare_row_pragma(inner, parsed_stmt.as_ref(), &self.raw_sql)?;
            let mut c_prepared_pragma = prepare_constant_pragma(
                inner, parsed_stmt.as_ref(), &self.raw_sql, c_row_pragma.is_some(),
            )?;
            let c_integer_collation = prepare_integer_collation_select(inner, parsed_stmt.as_ref(), select_schema_use.as_ref(), &self.raw_sql)?;
            self.c_prepared_default_cache = prepare_default_cache_pragma(inner, parsed_stmt.as_ref(), &self.raw_sql)?;
            let c_prepared_auto_vacuum = prepare_auto_vacuum_pragma(inner, parsed_stmt.as_ref(), &self.raw_sql)?;
            self.c_prepared_auto_vacuum = c_prepared_auto_vacuum;
            let shared = Arc::clone(&self.shared);
            let try_compile = |inner: &mut ConnectionInner,
                               parsed_stmt: &Option<Stmt>|
             -> Result<CompiledArtifacts> {
                check_create_generated_column_errors(inner, parsed_stmt.as_ref(), &self.raw_sql)?;
                if let Some(st) = parsed_stmt {
                    inner.with_default_exec_ctx(&shared, ActivitySummary::default(), |ctx| {
                        crate::vtab::ensure_stmt_vtabs_connected(ctx, st)
                    })?;
                }
                compile_first_sql(
                    &self.raw_sql,
                    &inner.db_set,
                    inner.writable_schema,
                    inner.foreign_keys,
                    inner.recursive_triggers,
                    inner.count_changes,
                    inner.runtime.enable_test_functions,
                    &inner.functions,
                    &inner.collations,
                    &mut inner.authorizer,
                )
            };
            let c_write = if self.c_machine_fixed {
                None
            } else {
                let bound_partial = if self.c_write_expired_by_binding
                    && self.mode == PrepareMode::V2
                    && self.c_machine_write.is_some()
                    && inner.explicit_tx
                    && inner.db_set.main_btree().transaction_state() == TransactionState::Write
                    && inner.effective_encoding() == TextEncoding::Utf8
                    && self.compiled_schema_generation == inner.schema_generation
                    && self.compiled_v1_expire_generation == inner.v1_expire_generation
                    && self.compiled_advisory_expire_generation == inner.advisory_expire_generation
                    && self.compiled_c_expire_seq == inner.db_set.c_expire_seq()
                    && !self.params.is_empty()
                {
                    parsed_stmt.as_ref()
                        .and_then(|stmt| {
                            engine::bound_view_partial_index(stmt, &inner.db_set, &self.raw_sql, self.params.len())
                        })
                        .and_then(|(root, slot, predicate)| {
                            let value = self.params.get(slot - 1)?;
                            (self.c_bind_expmask() == Self::c_bind_mask_bit(slot)
                                && matches!(value, Value::Integer(_) | Value::Real(_))
                                && inner.collations.get_custom("BINARY").is_none()
                                && !self.has_detached_slot(inner)
                                && !self.slot_cookies_changed(inner))
                            .then_some((root, PartialIndexBinding { predicate, slot, value }))
                        })
                } else {
                    None
                };
                let _ = cgen::take_c_temp_opened();
                let _ = cgen::take_c_rowest_clamped();
                let res = Self::c_write_of(&shared, inner, parsed_stmt.as_ref(), &self.raw_sql, bound_partial)?;
                if cgen::take_c_temp_opened() && !inner.db_set.is_temp_open() {
                    let enc = inner.effective_encoding();
                    inner.db_set.ensure_temp_open(enc, inner.writable_schema)?;
                }
                for (i_db, t) in cgen::take_c_rowest_clamped() {
                    if let Some(slot) = inner.db_set.slot_mut(DatabaseId(i_db)) {
                        slot.c_rowest_tables.insert(t);
                    }
                }
                res
            };
            let mut schema_free_fallback = None;
            let mut row_case_fallback = None;
            let mut recover_row_case = |inner: &mut ConnectionInner, err: SqliteError| {
                let err = refine_prepare_error(inner, parsed_stmt.as_ref(), &self.raw_sql, err);
                let Some((artifacts, program)) =
                    row_case_read_fallback(inner, parsed_stmt.as_ref(), &self.raw_sql, Some(&self.params), &err)?
                else {
                    return Err(err);
                };
                row_case_fallback = Some(program);
                Ok(artifacts)
            };
            let mut artifacts = match try_compile(inner, &parsed_stmt) {
                Ok(a) => a,
                Err(err) if c_explain.is_some() && err.code == ErrorCode::Error => {
                    explain_artifacts(parsed_stmt.clone())
                }
                Err(_) if c_write.is_some() => write_artifacts(parsed_stmt.clone()),
                Err(err) if err.code == ErrorCode::Error && err.message.starts_with("no such table:")
                    && select_schema_use.as_ref().is_some_and(|usage| usage.btree_mask == Some(0)) =>
                {
                    let Some((artifacts, program)) = schema_free_read_fallback(inner, parsed_stmt.clone(), &self.raw_sql)? else {
                        return Err(err);
                    };
                    schema_free_fallback = Some(program);
                    artifacts
                }
                Err(err)
                    if err.code == ErrorCode::Error
                        && inner.db_set.slots().iter().any(|s| {
                            s.btree
                                .as_ref()
                                .is_some_and(|bt| bt.transaction_state() == TransactionState::Open)
                        }) =>
                {
                    if inner.ensure_schemas_loaded_for_prepare(true)? {
                        match try_compile(inner, &parsed_stmt) {
                            Ok(artifacts) => artifacts,
                            Err(err) => recover_row_case(inner, err)?,
                        }
                    } else {
                        recover_row_case(inner, err)?
                    }
                }
                Err(err) => recover_row_case(inner, err)?,
            };
            apply_prepare_auto_vacuum_pragma(inner, &mut artifacts, c_prepared_auto_vacuum);
            let authorized_program = prepare_authorized_function_list(
                inner, parsed_stmt.as_ref(), &self.raw_sql, &mut artifacts, &mut c_prepared_pragma,
            )?;
            apply_prepared_pragma(&mut artifacts, &mut c_prepared_pragma, parsed_stmt.as_ref());
            self.c_prepared_pragma = c_prepared_pragma;
            if let Some(prog) = &c_explain {
                artifacts.category = Some(StmtCategory::NoLockPragma);
                artifacts.requires_schema = false;
                artifacts.column_names = explain_column_names(prog.explain);
            }
            let c_machine = if authorized_program.is_some() {
                authorized_program
            } else if let Some(program) = c_row_pragma.or(c_integer_collation.filter(|p| p.n_var as usize == artifacts.max_param)) {
                apply_data_free_program(&mut artifacts, &program);
                Some(program)
            } else if let Some(program) = row_case_fallback {
                Some(program)
            } else {
                Self::c_machine_of(inner, &mut artifacts, &self.raw_sql, c_explain.is_some(), select_schema_use.as_ref(), Some(&self.params), prepared_vtab)?
                    .or(schema_free_fallback)
            };
            self.rtree_rowid_join = c_machine.is_none().then(|| {
                engine::prepare_rtree_rowid_join(inner, artifacts.stmt.as_ref(), &self.raw_sql)
            }).flatten();
            self.read_scan_vm_steps = c_machine.is_none().then(|| {
                vdbe_host::ReadScanVmSteps::prepare(inner, artifacts.stmt.as_ref(), &self.raw_sql)
            }).flatten();
            self.c_vtab_pattern_bind_mask = pattern_bind_mask;
            self.prepared_vtab_scan = if prepared_pattern.is_some() {
                prepared_pattern
            } else if c_write.is_none() && c_machine.is_none() {
                Self::prepare_engine_vtab_scan(&shared, inner, artifacts.stmt.as_ref(), &self.raw_sql)?
            } else {
                None
            };
            self.prepared_vtab_rowid_join = if c_machine.is_none() {
                Self::prepare_live_vtab_rowid_join(&shared, inner, artifacts.stmt.as_ref(), &self.raw_sql)?
            } else {
                None
            };
            self.prepared_vtab_scalar_projections = if c_machine.is_none() {
                engine::prepare_vtab_scalar_projections(artifacts.stmt.as_ref(), &inner.db_set, &inner.functions)?
            } else {
                None
            };
            if let Some(prog) = &c_write
                && artifacts.category != Some(StmtCategory::Control)
            {
                Self::apply_c_write(&mut artifacts, prog);
            }
            let mut transferred = vec![Value::Null; artifacts.max_param];
            apply_select_schema_use(&mut artifacts, select_schema_use.as_ref());
            self.preserve_prepared_column_names =
                apply_select_column_names(inner, &mut artifacts, &self.raw_sql, c_machine.as_deref());
            self.compiled_read_schemas = if self.c_machine_fixed {
                None
            } else {
                PreparedReadSchema::prepare_read(
                    &mut artifacts, select_schema_use.as_ref(), c_machine.as_deref(), &inner.db_set,
                )
            };
            let copy_len = self.params.len().min(artifacts.max_param);
            transferred[..copy_len].clone_from_slice(&self.params[..copy_len]);

            self.compiled_defer_fks = inner.db_set.c_defer_foreign_keys();
            self.compiled_ignore_checks = inner.db_set.c_ignore_checks();
            self.compiled_reverse_order = inner.db_set.c_flags_toggled()
                & sqliters_codegen::consts::SQLITE_ReverseOrder != 0;
            self.compiled_recursive_triggers = inner.recursive_triggers;
            self.compiled_count_changes = inner.count_changes;
            self.c_is_reader = c_explain.as_ref().or(c_machine.as_ref()).or(c_write.as_ref())
                .map(|p| p.b_is_reader).or_else(|| select_schema_use.as_ref().and_then(|u| u.is_reader))
                .unwrap_or(artifacts.category.is_some_and(|c| c != StmtCategory::NoLockPragma));
            self.c_small_int_bind_mask = small_int_extremum_bind_mask(
                inner, artifacts.stmt.as_ref(), select_schema_use.as_ref(), &self.raw_sql,
            );
            let op_tx_mask = compute_op_transaction_db_mask(
                &artifacts,
                select_schema_use.as_ref(),
                c_machine.as_deref(),
                c_write.as_deref(),
                &inner.db_set,
            );
            self.stmt = artifacts.stmt;
            self.requires_schema = artifacts.requires_schema;
            self.category = artifacts.category;
            self.compiled_vdbe = artifacts.compiled_vdbe;
            self.compiled_fast_read = artifacts.compiled_fast_read;
            self.c_sorter_owns_rows = select_schema_use.as_ref().is_some_and(|usage| usage.sorter_owns_rows);
            self.c_explain = c_explain;
            if self.c_machine_fixed {
                // (a program handed in by `set_c_program` belongs to the schema it was
                // generated for: the statement stays on it)
                self.compiled_vdbe = None;
                self.compiled_fast_read = None;
            } else {
                self.c_machine = c_machine;
                self.c_machine_write = c_write;
                self.op_transaction_db_mask = op_tx_mask;
            }
            let counters = self
                .c_machine_vm
                .take()
                .map_or(self.write_vm_counters, |vm| vm.a_counter);
            self.reprepare_machine_vm(counters);
            self.column_names = artifacts.column_names;
            self.params = transferred;
            self.param_text_encodings.resize(artifacts.max_param, None);
            self.named_params = artifacts.named_params;
            self.ignored_fk_parent_tables = artifacts.ignored_fk_parent_tables;
            self.compiled_function_generation = inner.functions.function_generation();
            self.compiled_schema_generation = inner.schema_generation;
            self.compiled_v1_expire_generation = inner.v1_expire_generation;
            self.compiled_advisory_expire_generation = inner.advisory_expire_generation;
            self.compiled_c_expire_seq = inner.db_set.c_expire_seq();
            self.compiled_slot_cookies = inner.snapshot_slot_cookies();
            self.compiled_late_drop_gens = inner.snapshot_late_drop_gens();
            self.expired = false;
            self.c_v1_late_drop_expired = false;
            self.c_write_expired_by_binding = false;
            if !self.needs_reprepare(inner) {
                return Ok(());
            }
        }
        Err(SqliteError::new(
            ErrorCode::Schema,
            "database schema has changed",
        ))
    }

    /// Advances statement execution by one step (`sqlite3_step`).
    ///
    /// Implements C SQLite default **autoreset** (`SQLITE_OMIT_AUTORESET` off): calling `step()`
    /// on a statement in `Halted` (`Done` or post-error) automatically rewinds under the held
    /// connection lease, preserves bound parameters, and starts a fresh execution.
    pub fn step(&mut self) -> Result<StepResult> {
        let res = self.step_inner();
        self.shared.mirror_error_offset.store(-1, Ordering::Relaxed);
        res.map_err(|e| self.shared.c_errmsg(e))
    }

    fn step_inner(&mut self) -> Result<StepResult> {
        // Zero-`Arc::clone` fast completion for step #2 of a single-row `rowid` point `SELECT`.
        if let StatementLifecycle::Running(RunningExec::PointSelectRowYielded {
            ref read_instances,
        }) = self.lifecycle
            && let Some(hid) = self.handle_id
        {
            let r_insts = read_instances.clone();
            let mut session = self.shared.enter()?;
            let inner = session.inner_mut();
            inner.ensure_usable()?;
            let fin_res = inner.finish_point_read(hid, r_insts, &self.shared);
            self.lifecycle = StatementLifecycle::Halted {
                last_error: fin_res.as_ref().err().cloned(),
            };
            fin_res.map_err(|e| Self::read_step_error(inner, &self.shared, self.mode, e))?;
            inner.note_c_step_status(ErrorCode::Done, true);
            return Ok(StepResult::Done);
        }

        // Zero-`Arc::clone` / zero-`VdbeVm` / zero-`BtreeCursor` fast path for step #1 of
        // `SELECT <cols> FROM main.<tbl> WHERE <rowid/ipk> = ?`.
        if let Some(hid) = self.handle_id
            && matches!(
                self.lifecycle,
                StatementLifecycle::Ready | StatementLifecycle::Halted { .. }
            )
            && self.category == Some(StmtCategory::Read)
            && !self.expired
            && let Some(ref prog) = self.compiled_vdbe
            && prog.referenced_db_mask() == 1u16
            && let Some(plan) = prog.rowid_point_select()
            && plan.db == DatabaseId::MAIN
        {
            enum PointOutcome {
                Fallback,
                EarlyErr(SqliteError),
                HaltedErr(SqliteError),
                Hit(Vec<Value>, SmallInstVec),
                Miss,
            }
            let mut session = self.shared.enter()?;
            let inner = session.inner_mut();
            let outcome = {
                if let Err(e) = inner.ensure_usable() {
                    PointOutcome::EarlyErr(e)
                } else if self.compiled_advisory_expire_generation
                    != inner.advisory_expire_generation
                    || self.compiled_schema_generation != inner.schema_generation
                    || self.compiled_v1_expire_generation != inner.v1_expire_generation
                    || inner.trace_hook.is_some()
                    || inner.authorizer.is_some()
                    || inner.progress.is_enabled()
                    || inner.db_set.c_defer_foreign_keys()
                    || inner.simulated_cleanup_io_error.is_some()
                    || inner.db_set.vtab_registry().has_any_in_tx()
                    || inner.db_set.late_drop_cookie_ahead().is_some()
                    || self.late_drop_gen_changed(inner)
                    || inner.db_set.main_slot().btree.as_ref().is_some_and(|bt| bt.pager().uses_fetch())
                    || inner.binds_require_length_check(&self.params, &self.param_text_encodings)
                {
                    PointOutcome::Fallback
                } else {
                    self.last_execution_path = "engine";
                    let main_slot = inner.db_set.main_slot();
                    if !main_slot.schema.loaded || main_slot.btree.is_none() {
                        PointOutcome::Fallback
                    } else {
                        let main_inst = main_slot.schema_instance_id;
                        let main_cookie = main_slot.schema.schema_cookie;
                        let main_had_pages = main_slot.schema.had_pages;
                        let cookie_mismatch = if inner.db_set.main_btree().transaction_state()
                            != TransactionState::Open
                        {
                            let bt = inner.db_set.main_btree();
                            (bt.pager().page_count() > 0) != main_had_pages
                                || bt.pager().header().schema_cookie != main_cookie
                        } else {
                            false
                        };
                        if cookie_mismatch || self.slot_cookies_changed(inner) {
                            PointOutcome::Fallback
                        } else {
                            inner.clear_idle_interrupt(&self.shared);
                            let started_here = inner.db_set.main_btree().transaction_state()
                                == TransactionState::Open;
                            let mut begin_err = None;
                            let mut stale_after_begin = false;
                            if started_here {
                                let res = {
                                    let bt = inner.db_set.slots_mut()[0].btree.as_mut().unwrap();
                                    inner.busy_policy.retry_btree(bt, |b| b.begin_read())
                                };
                                if let Err(e) = res {
                                    begin_err = Some(e);
                                } else {
                                    let bt = inner.db_set.main_btree();
                                    if (bt.pager().page_count() > 0) != main_had_pages
                                        || bt.pager().header().schema_cookie != main_cookie
                                    {
                                        stale_after_begin = true;
                                        if !inner.in_user_btree_tx && inner.is_autocommit() {
                                            let sum = inner
                                                .activity
                                                .summary_excluding(hid, &inner.db_set);
                                            if (sum.other_read_db_mask & 1) == 0
                                                && (sum.other_write_db_mask & 1) == 0
                                                && sum.other_writers == 0
                                                && let Some(ref mut bt_mut) =
                                                    inner.db_set.slots_mut()[0].btree
                                                && bt_mut.transaction_state()
                                                    == TransactionState::Read
                                            {
                                                let _ = bt_mut.end_read_if_unused();
                                            }
                                        }
                                    }
                                }
                            }

                            if let Some(e) = begin_err {
                                PointOutcome::HaltedErr(e)
                            } else if stale_after_begin {
                                PointOutcome::Fallback
                            } else {
                                let rowid_opt = match plan.key {
                                    RowidKeySource::ConstRowid(r) => Some(r),
                                    RowidKeySource::Param1Based(p) => self
                                        .params
                                        .get((p as usize) - 1)
                                        .and_then(Value::to_exact_rowid_i64),
                                };
                                let lookup_res = match inner.check_any_interrupted() {
                                    Err(e) => Err(e),
                                    Ok(()) => match rowid_opt {
                                        None => Ok(None),
                                        Some(rowid) => inner.db_set.slots_mut()[0]
                                            .btree
                                            .as_mut()
                                            .unwrap()
                                            .point_lookup_table_columns(
                                                plan.root_pgno,
                                                rowid,
                                                &plan.cols,
                                            ),
                                    },
                                };

                                match lookup_res {
                                    Ok(Some(vals)) => {
                                        if !inner.is_autocommit() {
                                            inner.in_user_btree_tx = true;
                                        }
                                        let read_instances = SmallInstVec::single(main_inst);
                                        inner.activity.start_with_instances(
                                            hid,
                                            true,
                                            false,
                                            read_instances.clone(),
                                            SmallInstVec::new(),
                                        );
                                        PointOutcome::Hit(vals, read_instances)
                                    }
                                    Ok(None) => {
                                        if !inner.is_autocommit() || inner.in_user_btree_tx {
                                            // `sqlite3VdbeHalt` → `closeAllCursors`: the
                                            // statement ends here, its cursor gives the pages
                                            // of the failed seek back.
                                            let sum = inner
                                                .activity
                                                .summary_excluding(hid, &inner.db_set);
                                            if sum.other_active == 0
                                                && let Some(ref mut bt) =
                                                    inner.db_set.slots_mut()[0].btree
                                            {
                                                bt.statement_end();
                                            }
                                        }
                                        if !inner.is_autocommit() {
                                            inner.in_user_btree_tx = true;
                                            PointOutcome::Miss
                                        } else if inner.in_user_btree_tx {
                                            PointOutcome::Miss
                                        } else {
                                            let sum = inner
                                                .activity
                                                .summary_excluding(hid, &inner.db_set);
                                            if (sum.other_read_db_mask & 1) == 0
                                                && (sum.other_write_db_mask & 1) == 0
                                                && sum.other_writers == 0
                                                && let Some(ref mut bt) =
                                                    inner.db_set.slots_mut()[0].btree
                                                && bt.transaction_state() == TransactionState::Read
                                                && let Err(e) = bt.end_read_if_unused()
                                            {
                                                PointOutcome::HaltedErr(inner.poison_with(e))
                                            } else {
                                                PointOutcome::Miss
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        if !inner.in_user_btree_tx && inner.is_autocommit() {
                                            let sum = inner
                                                .activity
                                                .summary_excluding(hid, &inner.db_set);
                                            if (sum.other_read_db_mask & 1) == 0
                                                && (sum.other_write_db_mask & 1) == 0
                                                && sum.other_writers == 0
                                                && let Some(ref mut bt) =
                                                    inner.db_set.slots_mut()[0].btree
                                                && bt.transaction_state() == TransactionState::Read
                                            {
                                                let _ = bt.end_read_if_unused();
                                            }
                                        }
                                        PointOutcome::HaltedErr(e)
                                    }
                                }
                            }
                        }
                    }
                }
            };

            match outcome {
                PointOutcome::Fallback => {}
                PointOutcome::EarlyErr(e) => return Err(e),
                PointOutcome::HaltedErr(e) => {
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(e.clone()),
                    };
                    return Err(Self::read_step_error(inner, &self.shared, self.mode, e));
                }
                PointOutcome::Hit(vals, read_instances) => {
                    self.lifecycle =
                        StatementLifecycle::Running(RunningExec::PointSelectRowYielded {
                            read_instances,
                        });
                    inner.note_c_step_status(ErrorCode::Row, true);
                    return Ok(StepResult::Row(Row::new(vals)));
                }
                PointOutcome::Miss => {
                    self.lifecycle = StatementLifecycle::Halted { last_error: None };
                    inner.note_c_step_status(ErrorCode::Done, true);
                    return Ok(StepResult::Done);
                }
            }
        }

        // Zero-`Arc::clone` fast path for compiled single-DB `main` writes (`INSERT`/`UPDATE`/`DELETE`).
        if let Some(hid) = self.handle_id
            && matches!(
                self.lifecycle,
                StatementLifecycle::Ready | StatementLifecycle::Halted { .. }
            )
            && self.category == Some(StmtCategory::Write)
            && !self.expired
            && self.compiled_vdbe.is_some()
            && !self.c_v1_write_exec_diagnostic
        {
            let fast_write = {
                let mode = self.mode;
                let Self {
                    ref shared,
                    category,
                    expired,
                    compiled_advisory_expire_generation,
                    compiled_schema_generation,
                    compiled_v1_expire_generation,
                    ref compiled_slot_cookies,
                    ref compiled_vdbe,
                    ref params,
                    ref mut lifecycle,
                    ref mut write_vm_scratch,
                    ref mut c_v1_write_exec_diagnostic,
                    ..
                } = *self;
                let mut session = shared.enter()?;
                let inner = session.inner_mut();
                let result = if let Err(e) = inner.ensure_usable() {
                    Some(Err(e))
                } else {
                    inner.clear_idle_interrupt(shared);
                    try_fast_compiled_main_write_fields(
                        hid,
                        shared,
                        inner,
                        category,
                        expired,
                        compiled_advisory_expire_generation,
                        compiled_schema_generation,
                        compiled_v1_expire_generation,
                        compiled_slot_cookies,
                        compiled_vdbe.as_deref(),
                        params,
                        lifecycle,
                        write_vm_scratch,
                    )
                };
                result.map(|result| {
                    inner.note_c_step_result(&result, false);
                    *c_v1_write_exec_diagnostic = mode == PrepareMode::V1
                        && result.as_ref().is_err_and(|error| matches!(error.code, ErrorCode::Constraint | ErrorCode::TooBig));
                    result.map_err(|error| Self::write_step_error(inner, mode, error))
                })
            };
            if let Some(res) = fast_write {
                return res;
            }
        }

        // Zero-`Arc::clone` fast path for pre-compiled `FastReadPlan` on `main`.
        if let Some(hid) = self.handle_id
            && matches!(
                self.lifecycle,
                StatementLifecycle::Ready | StatementLifecycle::Halted { .. }
            )
            && self.category == Some(StmtCategory::Read)
            && !self.expired
            && self.compiled_fast_read.is_some()
            && !matches!(&self.lifecycle, StatementLifecycle::Halted { last_error }
                if self.c_v1_read_exec_diagnostic(last_error.as_ref()))
        {
            let mode = self.mode;
            let fast_read_res = {
                let Self {
                    ref shared,
                    category,
                    expired,
                    compiled_advisory_expire_generation,
                    compiled_schema_generation,
                    compiled_v1_expire_generation,
                    ref compiled_slot_cookies,
                    ref compiled_fast_read,
                    ref stmt,
                    ref params,
                    ref param_text_encodings,
                    ref mut lifecycle,
                    ..
                } = *self;
                let mut session = shared.enter()?;
                let inner = session.inner_mut();
                let result = if let Err(e) = inner.ensure_usable() {
                    Some(Err(e))
                } else if inner.trace_hook.is_some() || inner.authorizer.is_some()
                    || engine::registered_builtin_memory_sort(
                        stmt.as_ref(), &inner.db_set, &inner.collations, inner.effective_encoding(),
                    )
                    || vdbe_host::registered_worker_file_sort(inner, stmt.as_ref(), false)
                    || inner.db_set.main_slot().btree.as_ref().is_some_and(|bt| bt.pager().uses_fetch())
                {
                    None
                } else {
                    inner.clear_idle_interrupt(shared);
                    try_fast_read_plan_fields(
                        hid,
                        shared,
                        inner,
                        category,
                        expired,
                        compiled_advisory_expire_generation,
                        compiled_schema_generation,
                        compiled_v1_expire_generation,
                        compiled_slot_cookies,
                        compiled_fast_read.as_deref(),
                        params,
                        param_text_encodings,
                        lifecycle,
                    )
                };
                result.map(|res| {
                    inner.note_c_step_result(&res, true);
                    res.map_err(|e| Self::read_step_error(inner, shared, mode, e))
                })
            };
            if let Some(res) = fast_read_res {
                return res;
            }
        }

        let shared = Arc::clone(&self.shared);
        let mut session = shared.enter()?;
        self.step_in_session(&shared, session.inner_mut())
    }

    fn step_in_session(
        &mut self,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<StepResult> {
        inner.ensure_usable()?;
        self.read_io_during_prepare = false;
        let prior_diagnostic = self.legacy_ddl_rollback_reader(inner).then(|| {
            (
                inner.c_retained_error_message.clone(),
                inner.c_error_byte_offset,
                inner.c_connection_diagnostic_code,
            )
        });
        let prev_stmt = inner.db_set.vtab_registry_mut().enter_stmt(self.handle_id.map(|h| h.0));
        let result = self.step_in_session_impl(shared, inner);
        inner.db_set.vtab_registry_mut().enter_stmt(prev_stmt);
        if let (Some((message, offset, prior_code)), Err(error)) = (prior_diagnostic, &result)
            && !self.read_io_during_prepare
        {
            let executed = error.extended_code == extended::SQLITE_ABORT_ROLLBACK;
            let expired = self.c_v1_expired_before_run && error.code == ErrorCode::Schema;
            if executed || expired {
                // An executed V1 step sets db->errCode only. A V1 expiration
                // returns before changing even that code (vdbeapi.c:838,951).
                inner.c_retained_error_message = message;
                inner.c_error_byte_offset = offset;
                let diagnostic = if executed { ErrorCode::Error } else { prior_code };
                inner.c_connection_diagnostic_code = diagnostic;
                return Err(inner.legacy_c_step_error_with_diagnostic(diagnostic));
            }
        }
        if self.expired && self.is_integrity_or_quick_check_pragma() {
            match &result {
                Ok(StepResult::Row(_)) => inner.c_connection_diagnostic_code = ErrorCode::Row,
                Ok(StepResult::Done) => inner.c_connection_diagnostic_code = ErrorCode::Done,
                Err(_) => {}
            }
        }
        inner.note_c_step_result(&result, self.category == Some(StmtCategory::Read));
        if self.mode == PrepareMode::V1
            && self.is_journal_mode_pragma()
            && result.as_ref().is_err_and(|error| {
                matches!(error.code, ErrorCode::Error | ErrorCode::Busy | ErrorCode::Schema | ErrorCode::ReadOnly)
                    || error.extended_code == extended::SQLITE_IOERR_LOCK
            })
        {
            // Legacy OP_JournalMode step callers see SQLITE_ERROR. Reset and finalize
            // read the underlying error from the statement.
            return Err(inner.legacy_c_step_error());
        }
        let file_reader = self.category == Some(StmtCategory::Read)
            && self.c_machine.as_ref().map_or(self.requires_schema, |program| program.b_is_reader);
        if file_reader && !self.read_io_during_prepare
            && let Err(error) = &result && error.code == ErrorCode::IoErr
            && !self.c_machine_vm.as_ref().is_some_and(|vm| vm.has_sort_callback_error())
            && let Some(hid) = self.handle_id
        {
            let error = inner.abort_read_io_error(hid, error, shared);
            self.lifecycle = StatementLifecycle::Halted { last_error: Some(error.clone()) };
            return Err(error);
        }
        if self.category == Some(StmtCategory::Write) {
            if matches!(result, Ok(StepResult::Done)) && self.is_application_header_write() {
                // A successful pragma.c HEADER_VALUE setter is run-only-once.
                self.expired = true;
            }
            if let Err(error) = &result && self.is_readonly_application_header_error(error) {
                // pragma.c emits OP_Expire before OP_Transaction rejects this write.
                self.expired = true;
                if self.mode == PrepareMode::V1 {
                    inner.c_connection_diagnostic_code = ErrorCode::Error;
                    return Err(inner.legacy_c_step_error().with_conflict_effect(error.conflict_effect));
                }
                inner.transfer_c_read_error(Some(error));
            }
            let alter_v1_exec_err = self.mode == PrepareMode::V1
                && matches!(self.stmt, Some(Stmt::AlterTable { .. }))
                && result.as_ref().is_err_and(|error| error.code == ErrorCode::Error);
            self.c_v1_write_exec_diagnostic |= self.mode == PrepareMode::V1
                && (alter_v1_exec_err
                    || result.as_ref().is_err_and(|error| matches!(error.code, ErrorCode::Constraint | ErrorCode::TooBig)));
            if alter_v1_exec_err {
                return result.map_err(|error| {
                    inner.c_connection_diagnostic_code = ErrorCode::Error;
                    inner.legacy_c_step_error().with_conflict_effect(error.conflict_effect)
                });
            }
            return result.map_err(|error| Self::write_step_error(inner, self.mode, error));
        }
        if (self.category == Some(StmtCategory::Read) || self.has_function_list_no_lock_program())
            && !self.read_io_during_prepare
        {
            return result.map_err(|e| Self::read_step_error(inner, shared, self.mode, e));
        }
        result
    }

    fn legacy_ddl_rollback_reader(&self, inner: &ConnectionInner) -> bool {
        self.mode == PrepareMode::V1
            && self.category == Some(StmtCategory::Read)
            && inner.db_set.c_ddl_rollback_expiry()
                .is_some_and(|generation| self.compiled_c_expire_seq != generation)
    }

    fn has_function_list_no_lock_program(&self) -> bool {
        self.category == Some(StmtCategory::NoLockPragma)
            && self.c_machine.is_some()
            && is_function_list_pragma(self.stmt.as_ref())
    }

    fn is_application_header_write(&self) -> bool {
        matches!(self.stmt.as_ref(), Some(Stmt::Pragma { name, value: Some(_), .. })
            if name.eq_ignore_ascii_case("user_version") || name.eq_ignore_ascii_case("application_id"))
    }

    fn is_readonly_application_header_error(&self, error: &SqliteError) -> bool {
        error.extended_code == ErrorCode::ReadOnly as i32
            && self.shared.is_readonly
            && self.is_application_header_write()
            && matches!(self.stmt.as_ref(), Some(Stmt::Pragma { schema, .. })
                if schema.as_deref().is_none_or(|name| name.eq_ignore_ascii_case("main")))
    }

    fn is_integrity_or_quick_check_pragma(&self) -> bool {
        self.stmt.as_ref().is_some_and(engine::is_check_pragma)
    }

    fn is_table_info_pragma(&self) -> bool {
        matches!(
            self.stmt.as_ref(),
            Some(Stmt::Pragma {
                name,
                value: None | Some(PragmaValue::Ident(_) | PragmaValue::String(_)),
                ..
            }) if name.eq_ignore_ascii_case("table_info") || name.eq_ignore_ascii_case("table_xinfo")
        )
    }

    fn check_pragma_runs_once(&self, inner: &ConnectionInner) -> bool {
        let Some(stmt @ Stmt::Pragma { schema, value, .. }) = self.stmt.as_ref() else {
            return false;
        };
        if !engine::is_check_pragma(stmt) {
            return false;
        }
        match value {
            None => true,
            Some(PragmaValue::Ident(table) | PragmaValue::String(table)) => {
                let target = QualifiedName { schema: schema.clone(), name: table.clone() };
                matches!(inner.db_set.find_relation_ref_in_set(&target),
                    Ok(Some((_, db_set::RelationRef::Table(_) | db_set::RelationRef::CatalogTable))))
            }
            Some(PragmaValue::Integer(limit)) => (0..=i64::from(i32::MAX)).contains(limit),
        }
    }

    fn is_journal_mode_pragma(&self) -> bool {
        matches!(self.stmt.as_ref(), Some(Stmt::Pragma { name, .. }) if name.eq_ignore_ascii_case("journal_mode"))
    }

    fn write_step_error(inner: &mut ConnectionInner, mode: PrepareMode, error: SqliteError) -> SqliteError {
        if mode == PrepareMode::V2 {
            inner.transfer_c_read_error(Some(&error));
        } else if error.code == ErrorCode::TooBig {
            inner.c_connection_diagnostic_code = ErrorCode::Error;
        }
        if mode == PrepareMode::V1 && matches!(error.code, ErrorCode::Full | ErrorCode::Constraint | ErrorCode::TooBig) {
            // V1 reports the generic step result while the statement stores its own error.
            return inner.legacy_c_step_error().with_conflict_effect(error.conflict_effect);
        }
        error
    }

    fn read_step_error(
        inner: &mut ConnectionInner,
        shared: &ConnectionShared,
        mode: PrepareMode,
        error: SqliteError,
    ) -> SqliteError {
        if error.code == ErrorCode::TooBig {
            if mode == PrepareMode::V1 {
                inner.c_connection_diagnostic_code = ErrorCode::Error;
            } else {
                inner.transfer_c_read_error(Some(&error));
            }
        }
        if mode == PrepareMode::V1 && matches!(error.code, ErrorCode::Mismatch | ErrorCode::TooBig) {
            return inner.legacy_c_step_error();
        }
        if mode == PrepareMode::V1 && error.code == ErrorCode::Auth && inner.authorizer.is_some() {
            // A nested PRAGMA authorization failure is retained for reset/finalize.
            return inner.legacy_c_step_error();
        }
        // vdbe.c:9501–9510 and vdbeapi.c:951–956: only a saved-SQL statement exposes
        // its execution error at step. Reset/finalize retain the actual interruption.
        if inner.uses_default_interrupt_flag(shared) {
            if mode == PrepareMode::V1 && error.code == ErrorCode::Interrupt {
                return inner.legacy_c_step_error();
            }
            if mode == PrepareMode::V2 && matches!(error.code, ErrorCode::Error | ErrorCode::Interrupt) {
                inner.transfer_c_read_error(Some(&error));
            }
        }
        error
    }

    fn step_in_session_impl(
        &mut self,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<StepResult> {
        inner.ensure_usable()?;
        let Some(hid) = self.handle_id else {
            return Err(SqliteError::misuse("statement already finalized"));
        };

        // Autoreset a completed execution while retaining its bindings.
        if let StatementLifecycle::Halted { last_error } = &self.lifecycle {
            if self.c_v1_write_exec_diagnostic || self.c_v1_read_exec_diagnostic(last_error.as_ref())
                || self.mode == PrepareMode::V1
                    && (self.expired && !self.c_v1_expired_before_run && self.is_integrity_or_quick_check_pragma()
                        || last_error.as_ref()
                            .is_some_and(|error| self.is_readonly_application_header_error(error)))
            {
                inner.transfer_c_read_error(last_error.as_ref());
            }
            self.lifecycle = StatementLifecycle::Ready;
        }
        self.c_v1_expired_before_run = false;
        self.c_v1_retained_expiry_diagnostic = false;
        self.c_v1_app_aggregate_diagnostic = false;
        self.c_v1_write_exec_diagnostic = false;
        self.c_nested_write_diagnostic = false;

        // Empty / comment-only SQL (`stmt.is_none()` with no parsed statement)
        if self.stmt.is_none() && matches!(parse_one(&self.raw_sql), Ok((None, _))) {
            self.lifecycle = StatementLifecycle::Halted { last_error: None };
            return Ok(StepResult::Done);
        }

        if matches!(self.lifecycle, StatementLifecycle::Ready) {
            self.legacy_order_sort = None;
            self.bound_limit_sort_skipped = false;
            // vdbeapi.c:865–867: a fresh VM can discard an idle interrupt.
            inner.clear_idle_interrupt(shared);
            if let Some(ref mut cb) = inner.trace_hook
                && let Err(e) =
                    execution_context::catch_infallible_callback_panic("trace_hook", || {
                        cb(&self.raw_sql)
                    })
            {
                self.lifecycle = StatementLifecycle::Halted {
                    last_error: Some(e.clone()),
                };
                return Err(e);
            }
            if self.stmt.is_none()
                && !self.expired
                && self.compiled_advisory_expire_generation == inner.advisory_expire_generation
            {
                self.lifecycle = StatementLifecycle::Halted { last_error: None };
                return Ok(StepResult::Done);
            }
            return self.start_execution_in_session(hid, shared, inner);
        }

        // Advance already-running execution (`StatementLifecycle::Running`)
        self.advance_running_in_session(hid, shared, inner)
    }

    fn try_fast_compiled_main_write(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Option<Result<StepResult>> {
        if inner.db_set.late_drop_cookie_ahead().is_some() || self.late_drop_gen_changed(inner) {
            return None;
        }
        try_fast_compiled_main_write_fields(
            hid,
            shared,
            inner,
            self.category,
            self.expired,
            self.compiled_advisory_expire_generation,
            self.compiled_schema_generation,
            self.compiled_v1_expire_generation,
            &self.compiled_slot_cookies,
            self.compiled_vdbe.as_deref(),
            &self.params,
            &mut self.lifecycle,
            &mut self.write_vm_scratch,
        )
    }

    fn try_fast_read_plan(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Option<Result<StepResult>> {
        if inner.db_set.late_drop_cookie_ahead().is_some() || self.late_drop_gen_changed(inner) {
            return None;
        }
        try_fast_read_plan_fields(
            hid,
            shared,
            inner,
            self.category,
            self.expired,
            self.compiled_advisory_expire_generation,
            self.compiled_schema_generation,
            self.compiled_v1_expire_generation,
            &self.compiled_slot_cookies,
            self.compiled_fast_read.as_deref(),
            &self.params,
            &self.param_text_encodings,
            &mut self.lifecycle,
        )
    }

    fn try_fast_compiled_main_read(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Option<Result<StepResult>> {
        if self.category != Some(StmtCategory::Read)
            || self.expired
            || inner.db_set.c_defer_foreign_keys()
            || inner.db_set.late_drop_cookie_ahead().is_some()
            || self.late_drop_gen_changed(inner)
            || self.compiled_advisory_expire_generation != inner.advisory_expire_generation
            || self.compiled_schema_generation != inner.schema_generation
            || self.compiled_v1_expire_generation != inner.v1_expire_generation
            || inner.db_set.vtab_registry().has_any_in_tx()
        {
            return None;
        }
        let prog = self.compiled_vdbe.as_ref()?;
        if prog.referenced_db_mask() != 1u16 {
            return None;
        }
        let main_slot = inner.db_set.main_slot();
        if !main_slot.schema.loaded || main_slot.btree.is_none() {
            return None;
        }
        let main_inst = main_slot.schema_instance_id;
        let main_cookie = main_slot.schema.schema_cookie;
        let main_had_pages = main_slot.schema.had_pages;
        if inner.db_set.main_btree().transaction_state() != TransactionState::Open {
            let bt = inner.db_set.main_btree();
            let has_pages = bt.pager().page_count() > 0;
            let cur_cookie = bt.pager().header().schema_cookie;
            if main_had_pages != has_pages || main_cookie != cur_cookie {
                return None;
            }
        }
        if self.slot_cookies_changed(inner) {
            return None;
        }

        let started_here = inner.db_set.main_btree().transaction_state() == TransactionState::Open;
        if started_here {
            let res = {
                let bt = inner.db_set.slots_mut()[0].btree.as_mut().unwrap();
                inner.busy_policy.retry_btree(bt, |b| b.begin_read())
            };
            if let Err(e) = res {
                self.lifecycle = StatementLifecycle::Halted {
                    last_error: Some(e.clone()),
                };
                return Some(Err(e));
            }
            let bt = inner.db_set.main_btree();
            let has_pages = bt.pager().page_count() > 0;
            let cur_cookie = bt.pager().header().schema_cookie;
            if has_pages != main_had_pages || cur_cookie != main_cookie {
                if !inner.in_user_btree_tx && inner.is_autocommit() {
                    let sum = inner.activity.summary_excluding(hid, &inner.db_set);
                    if (sum.other_read_db_mask & 1) == 0
                        && (sum.other_write_db_mask & 1) == 0
                        && sum.other_writers == 0
                        && let Some(ref mut bt_mut) = inner.db_set.slots_mut()[0].btree
                        && bt_mut.transaction_state() == TransactionState::Read
                    {
                        let _ = bt_mut.end_read_if_unused();
                    }
                }
                return None;
            }
        }

        if !inner.is_autocommit() {
            inner.in_user_btree_tx = true;
        }
        let read_instances = SmallInstVec::single(main_inst);
        inner.activity.start_with_instances(
            hid,
            true,
            false,
            read_instances.clone(),
            SmallInstVec::new(),
        );
        let mut vm_rt = inner.runtime;
        vm_rt.text_encoding = inner.effective_encoding();
        if vm_rt.stmt_timestamp_ms.is_none()
            && prog.needs_stmt_timestamp()
            && !prog.uses_step_clock(inner.db_set.main_btree().pager().db_kind())
        {
            vm_rt.stmt_timestamp_ms = Some(
                inner
                    .db_set
                    .main_btree()
                    .pager()
                    .vfs()
                    .current_unix_millis(),
            );
        }
        let mut vm = if let Some(mut reused) = self.cached_read_vm.take() {
            reused.prepare_for_reuse(prog, &self.params, vm_rt);
            reused
        } else {
            VdbeVm::from_shared(Arc::clone(prog), &self.params, vm_rt)
        };
        vm.set_param_text_encodings(&self.param_text_encodings);
        self.lifecycle = StatementLifecycle::Running(RunningExec::Vdbe {
            vm,
            scan_vm: vdbe_host::ReadScanVm::for_legacy(self.read_scan_vm_steps, prog),
            read_instances,
            function_generation: self.compiled_function_generation,
        });
        Some(self.advance_running_in_session(hid, shared, inner))
    }

    /// One `sqlite3_step` of a transaction-control statement the machine runs (see
    /// [`vdbe_host::run_control`]).
    fn step_machine_control(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        vm: &mut Box<sqliters_vdbe::vdbe::Vdbe>,
        start: bool,
    ) -> Result<StepResult> {
        let summary = inner.activity.summary_excluding(hid, &inner.db_set);
        let mut expire_self_only = false;
        let mut stmt_tx = StmtTxTracker::default();
        let sql = self.raw_sql.clone();
        let res = inner.with_exec_ctx(shared, summary, &mut stmt_tx, &mut expire_self_only, |ctx| {
            vdbe_host::run_control(ctx, vm, start, &sql)
        });
        match res {
            Ok(()) => {
                inner.activity.remove(hid);
                inner.maybe_run_wal_autocheckpoint();
                self.lifecycle = StatementLifecycle::Halted { last_error: None };
                Ok(StepResult::Done)
            }
            Err(e) if vm.not_halted && e.code == ErrorCode::Busy => {
                let vm = std::mem::replace(vm, Box::new(sqliters_vdbe::vdbe::Vdbe::new(Arc::clone(&vm.prog))));
                self.lifecycle = StatementLifecycle::Running(RunningExec::MachineControl { vm, last_busy: e.clone() });
                Err(e)
            }
            Err(e) => {
                if vm.not_halted {
                    // (a deferred foreign key violation: sqlite3_reset halts the statement,
                    // which then has nothing to commit or roll back)
                    inner.with_default_exec_ctx(shared, summary, |ctx| vdbe_host::halt_control(ctx, vm));
                }
                inner.activity.remove(hid);
                inner.finish_deferred_fk_reader(vm.prog.b_is_reader, summary);
                self.lifecycle = StatementLifecycle::Halted { last_error: Some(e.clone()) };
                Err(e)
            }
        }
    }

    fn uses_registered_builtin_memory_sort(&self, inner: &ConnectionInner) -> bool {
        self.category == Some(StmtCategory::Read)
            && !self.c_machine_fixed
            && !matches!(&self.stmt, Some(Stmt::Select(select))
                if engine::binary_sort_order_collation(select, &inner.db_set, &inner.collations).is_some())
            && engine::registered_builtin_memory_sort(
                self.stmt.as_ref(), &inner.db_set, &inner.collations, inner.effective_encoding(),
            )
    }

    fn mapped_read_program(&self, inner: &ConnectionInner) -> Option<Arc<sqliters_vdbe::vdbeaux::Program>> {
        if self.category != Some(StmtCategory::Read) || self.expired
            || self.uses_registered_builtin_memory_sort(inner)
        {
            return None;
        }
        if let Some(program) = self.registered_worker_file_sort_program(inner) {
            return Some(program);
        }
        let binary_serial_policy_changed = !self.c_machine_fixed && self.c_machine.as_ref().is_some_and(|program| {
            program.binary_sort_column.is_some() && program.fallible_file_sort_open.is_some()
                && !vdbe_host::custom_sort_policy_matches(inner, program, self.stmt.as_ref(), true)
        });
        if let Some(program) = &self.c_machine && !binary_serial_policy_changed {
            // TEMP storage can change after prepare without expiring the standard
            // program. A validated DEFAULT sorter must use the registered callback.
            return if !self.c_machine_fixed && program.fallible_sort_open().is_none()
                && inner.db_set.temp_store() == TempStoreMode::Default
            {
                vdbe_host::custom_file_sort_read_program(
                    inner, self.stmt.as_ref(), &self.raw_sql, self.params.len(),
                )
            } else {
                None
            };
        }
        vdbe_host::custom_sort_read_program(inner, self.stmt.as_ref(), &self.raw_sql, self.params.len())
            .or_else(|| {
                let program = vdbe_host::worker_sort_read_program(
                    inner, self.stmt.as_ref(), &self.raw_sql, self.params.len(), binary_serial_policy_changed,
                )?;
                // Retain the statement's VM and counters when the validated stock sorter is unchanged.
                Some(self.c_machine_vm.as_ref().filter(|vm| vm.prog == program)
                    .map_or(program, |vm| Arc::clone(&vm.prog)))
            })
            .or_else(|| {
                let prepared_functions = inner.functions.function_registry_at(self.compiled_function_generation);
                vdbe_host::mapped_table_read_program(
                    inner, prepared_functions.as_ref().unwrap_or(&inner.functions),
                    self.stmt.as_ref(), &self.raw_sql, self.params.len(),
                )
            })
    }

    fn registered_worker_file_sort_program(
        &self, inner: &ConnectionInner,
    ) -> Option<Arc<sqliters_vdbe::vdbeaux::Program>> {
        if self.c_machine_fixed || !vdbe_host::registered_worker_file_sort(inner, self.stmt.as_ref(), true) {
            return None;
        }
        self.c_machine_vm.as_ref()
            .filter(|vm| vm.prog.fallible_file_sort_open.is_some() && vm.prog.worker_file_sort
                && vdbe_host::custom_sort_policy_matches(inner, &vm.prog, self.stmt.as_ref(), true))
            .map(|vm| Arc::clone(&vm.prog))
            .or_else(|| vdbe_host::registered_worker_file_sort_read_program(
                inner, self.stmt.as_ref(), &self.raw_sql, self.params.len(),
            ))
    }

    fn start_execution_in_session(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<StepResult> {
        self.last_execution_path = "engine";
        if let Some(fast_res) = self.try_fast_compiled_main_write(hid, shared, inner) {
            return fast_res;
        }
        // TEMP may change without expiring a held statement when the TEMP schema
        // is unopened. The private sort must still use the active storage policy.
        let mut serial_sort = None;
        if let Some(vm) = self.c_machine_vm.as_ref().filter(|vm| vm.prog.binary_sort_column.is_none()
            && !vdbe_host::custom_sort_policy_matches(inner, &vm.prog, self.stmt.as_ref(), false))
        {
            if vm.prog.worker_file_sort && !self.c_machine_fixed && !self.expired {
                serial_sort = vdbe_host::mixed_stock_without_rowid_serial_sort_program(
                    inner, self.stmt.as_ref(), &self.raw_sql, self.params.len(),
                );
            }
            if serial_sort.is_none() {
                self.c_machine_vm = None;
            }
        }
        let mut mapped_program = serial_sort.or_else(|| self.mapped_read_program(inner));
        if mapped_program.is_none() && !self.uses_registered_builtin_memory_sort(inner)
            && (self.c_machine_fixed || !vdbe_host::registered_worker_file_sort(inner, self.stmt.as_ref(), false))
        {
            if let Some(fast_res) = self.try_fast_read_plan(hid, shared, inner) {
                return fast_res;
            }
            if let Some(fast_res) = self.try_fast_compiled_main_read(hid, shared, inner) {
                return fast_res;
            }
        }
        let is_advisory_expired = self.expired
            || self.compiled_advisory_expire_generation != inner.advisory_expire_generation;
        let prepare_pending = is_advisory_expired
            || (self.category != Some(StmtCategory::Control) && self.needs_reprepare(inner));
        if self.category != Some(StmtCategory::Control)
            && (self.requires_schema || !matches!(self.stmt, Some(Stmt::Select(_))))
            && let Err(e) = inner.refresh_open_tx_schemas()
        {
            self.read_io_during_prepare = prepare_pending;
            self.lifecycle = StatementLifecycle::Halted {
                last_error: Some(e.clone()),
            };
            return Err(e);
        }

        if is_advisory_expired
            || (self.category != Some(StmtCategory::Control) && self.needs_reprepare(inner))
        {
            let late_drop_op_tx = !is_advisory_expired
                && self.compiled_c_expire_seq == inner.db_set.c_expire_seq()
                && (self.touches_late_drop_ahead(inner) || self.late_drop_gen_changed(inner));
            if late_drop_op_tx && self.touches_late_drop_ahead(inner) {
                // `OP_Transaction` detected `C + 1 != C` and called `sqlite3ResetOneSchema`.
                inner.db_set.clear_late_drop_cookie_ahead();
            }
            let expired_before_run = is_advisory_expired
                || self.compiled_c_expire_seq != inner.db_set.c_expire_seq()
                || !self.slot_cookies_changed(inner) && !late_drop_op_tx;
            if self.mode == PrepareMode::V1 {
                self.c_v1_expired_before_run = expired_before_run;
                // A slot-cookie mismatch reaches OP_Transaction, which sets expired
                // for subsequent steps. The first step transfers an execution error.
                if !self.c_v1_expired_before_run {
                    self.expired = true;
                }
                let err = SqliteError::new(ErrorCode::Schema, "database schema has changed");
                self.lifecycle = StatementLifecycle::Halted {
                    last_error: Some(err.clone()),
                };
                if late_drop_op_tx {
                    self.c_v1_late_drop_expired = true;
                    self.c_v1_write_exec_diagnostic = true;
                    inner.c_connection_diagnostic_code = ErrorCode::Error;
                    return Err(inner.legacy_c_step_error());
                }
                let prepared_function_list = (self.c_prepared_pragma.is_some() || self.c_machine.is_some())
                    && is_function_list_pragma(self.stmt.as_ref());
                let flag_pragma_expired = matches!(self.category, Some(StmtCategory::Read | StmtCategory::Write))
                    && inner.c_flag_pragma_expiry()
                        .is_some_and(|seq| self.compiled_c_expire_seq != seq);
                let function_expired = self.category == Some(StmtCategory::Read)
                    && inner.c_function_expire_seq.is_some_and(|seq| {
                        seq == inner.db_set.c_expire_seq() && self.compiled_c_expire_seq != seq
                    });
                let builtin_collation_expired = self.category == Some(StmtCategory::Read)
                    && inner.c_builtin_collation_expire_seq.is_some_and(|seq| {
                        seq == inner.db_set.c_expire_seq() && self.compiled_c_expire_seq != seq
                    });
                let header_write_expired = self.expired && self.is_application_header_write();
                let read_pragma_expired = self.expired
                    && (self.is_integrity_or_quick_check_pragma() || self.is_table_info_pragma());
                let ddl_rollback_expired = self.legacy_ddl_rollback_reader(inner);
                if expired_before_run
                    && (prepared_function_list || flag_pragma_expired || function_expired
                        || builtin_collation_expired || header_write_expired || read_pragma_expired
                        || ddl_rollback_expired || self.c_v1_late_drop_expired)
                {
                    // Legacy step leaves the connection diagnostic unchanged.
                    // Reset and finalize still return the statement's SQLITE_SCHEMA.
                    self.c_v1_retained_expiry_diagnostic = true;
                    return Err(inner.legacy_c_step_error_with_diagnostic(inner.c_connection_diagnostic_code));
                }
                if self.expired
                    && self.c_machine_write.is_none()
                    && self
                        .stmt
                        .as_ref()
                        .is_some_and(|stmt| engine::is_main_rowid_view_update(stmt, &inner.db_set))
                {
                    if !expired_before_run {
                        inner.c_connection_diagnostic_code = ErrorCode::Error;
                    }
                    return Err(inner.legacy_c_step_error());
                }
                return Err(err);
            }
            if let Err(e) = self.reprepare_in_open_tx(inner) {
                self.read_io_during_prepare = true;
                self.lifecycle = StatementLifecycle::Halted {
                    last_error: Some(e.clone()),
                };
                return Err(e);
            }
            if expired_before_run {
                self.c_reprepare_after_schema_check = false;
            }
            mapped_program = self.mapped_read_program(inner);
            if mapped_program.is_none()
                && let Some(fast_res) = self.try_fast_read_plan(hid, shared, inner)
            {
                return fast_res;
            }
        }

        let Some(category) = self.category else {
            self.lifecycle = StatementLifecycle::Halted { last_error: None };
            return Ok(StepResult::Done);
        };

        match category {
            StmtCategory::Control if self.c_machine_write.is_some() => {
                // Diagnostic switch SQLITERS_VDBE_EXEC: C's program on the machine
                self.last_execution_path = "vdbe";
                let prog = Arc::clone(self.c_machine_write.as_ref().expect("checked"));
                let mut vm = Box::new(sqliters_vdbe::vdbe::Vdbe::new(prog));
                // Preserve the machine's handling of a caller-supplied Rust interrupt flag.
                if !inner.uses_default_interrupt_flag(shared)
                    && inner.activity.summary_excluding(hid, &inner.db_set).other_active == 0
                {
                    inner.active_interrupt_flag.store(false, Ordering::SeqCst);
                }
                inner.activity.start(hid, false, false);
                self.step_machine_control(hid, shared, inner, &mut vm, true)
            }
            StmtCategory::Control => {
                let stmt_clone = self.stmt.clone().expect("non-empty statement");
                inner.activity.start(hid, false, false);
                let summary = inner.activity.summary_excluding(hid, &inner.db_set);
                let mut expire_self_only = false;
                let mut stmt_tx = StmtTxTracker::default();
                let res = inner.with_exec_ctx(
                    shared,
                    summary,
                    &mut stmt_tx,
                    &mut expire_self_only,
                    |ctx| execute_control_stmt(ctx, &stmt_clone),
                );
                match res {
                    Ok(()) => {
                        inner.activity.remove(hid);
                        inner.maybe_run_wal_autocheckpoint();
                        self.lifecycle = StatementLifecycle::Halted { last_error: None };
                        Ok(StepResult::Done)
                    }
                    Err(e)
                        if e.code == ErrorCode::Busy
                            && summary.other_writers == 0
                            && matches!(stmt_clone, Stmt::Commit | Stmt::Release(_)) =>
                    {
                        let rel_sp = match stmt_clone {
                            Stmt::Release(name) => Some(name),
                            _ => None,
                        };
                        self.lifecycle = StatementLifecycle::Running(RunningExec::PendingCommit {
                            release_savepoint: rel_sp,
                            last_busy: e.clone(),
                        });
                        Err(e)
                    }
                    Err(e) => {
                        inner.activity.remove(hid);
                        inner.finish_deferred_fk_reader(self.c_is_reader, summary);
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        Err(e)
                    }
                }
            }

            StmtCategory::NoLockPragma if self.has_function_list_no_lock_program() => {
                inner.activity.start(hid, self.c_is_reader, false);
                match self.machine_start(hid, shared, inner, Vec::new(), SmallInstVec::new(), None) {
                    MachineStart::Stepped(result) => result,
                    MachineStart::Fallback(..) => unreachable!("prepared function_list program"),
                }
            }
            StmtCategory::NoLockPragma => {
                if self.is_table_info_pragma() {
                    // The argumentless program expires itself without opening a read transaction.
                    self.expired = true;
                }
                if self.mode == PrepareMode::V1 && self.is_journal_mode_pragma() {
                    // pragma.c emits OP_Expire before OP_JournalMode, even when
                    // execution later aborts before returning a result row.
                    self.expired = true;
                }
                let stmt_clone = self.stmt.clone().expect("non-empty statement");
                let default_main_optimize = !inner.authorizer.is_some()
                    && matches!(&stmt_clone, Stmt::Pragma { name, .. }
                        if name.eq_ignore_ascii_case("optimize"));
                let expires_all = self.c_prepared_pragma.is_some()
                    && matches!(&stmt_clone, Stmt::Pragma { name, value: Some(_), .. }
                        if sqliters_codegen::pragma::flag_mask(name).is_some());
                inner.activity.start(
                    hid,
                    self.c_is_reader,
                    self.c_explain.as_ref().is_some_and(|p| !p.read_only),
                );
                let summary = inner.activity.summary_excluding(hid, &inner.db_set);
                let prev_ts = inner.runtime.stmt_timestamp_ms;
                if prev_ts.is_none() && self.c_explain.is_none() {
                    inner.runtime.stmt_timestamp_ms = Some(
                        inner
                            .db_set
                            .main_btree()
                            .pager()
                            .vfs()
                            .current_unix_millis(),
                    );
                }
                let mut expire_self_only = false;
                let mut stmt_tx = StmtTxTracker::default();
                let res = inner.with_exec_ctx(
                    shared,
                    summary,
                    &mut stmt_tx,
                    &mut expire_self_only,
                    |ctx| {
                        if let Some(prog) = &self.c_explain {
                            Ok(QueryOutput {
                                column_names: explain_column_names(prog.explain),
                                rows: c_list_rows(prog, ctx.encoding()),
                            })
                        } else if let Some(out) = &self.c_prepared_pragma {
                            *ctx.expire_self_only = true;
                            if matches!(&stmt_clone, Stmt::Pragma { name, value: Some(_), .. }
                                if sqliters_codegen::pragma::flag_mask(name).is_some())
                            {
                                ctx.db_set.c_expire_all();
                            }
                            Ok((**out).clone())
                        } else if let Stmt::Pragma {
                            ref name,
                            value: Some(_),
                            ..
                        } = stmt_clone
                            && name.eq_ignore_ascii_case("auto_vacuum")
                        {
                            // Prepare-time already handled `next_auto_vacuum` and `set_configured_auto_vacuum`;
                            // when classified as `NoLockPragma`, execution is a 0-op `SQLITE_DONE`!
                            *ctx.expire_self_only = true;
                            Ok(QueryOutput::default())
                        } else if default_main_optimize {
                            engine::execute_optimize(ctx, &self.raw_sql)
                        } else {
                            execute_nolock_stmt(ctx, &stmt_clone, &self.params)
                        }
                    },
                );
                inner.runtime.stmt_timestamp_ms = prev_ts;
                if res.is_ok() && matches!(stmt_clone, Stmt::AttachDatabase { .. }) {
                    // attach.c:271 -> sqlite3Init: the newly attached catalog's
                    // column CollSeq entries survive a later DETACH.
                    let n = inner.db_set.slot_count();
                    for i in std::iter::once(0).chain((1..n).rev()) {
                        for name in &inner.db_set.slots()[i].schema.c_collation_entries {
                            inner.collations.note_entry(name);
                        }
                    }
                }
                if expires_all && res.is_ok() {
                    inner.advisory_expire_generation += 1;
                    if matches!(&stmt_clone, Stmt::Pragma { name, .. }
                        if name.eq_ignore_ascii_case("foreign_keys")
                            || name.eq_ignore_ascii_case("recursive_triggers")
                            || name.eq_ignore_ascii_case("count_changes"))
                    {
                        inner.c_flag_pragma_expire_seq = Some(inner.db_set.c_expire_seq());
                    }
                }
                inner.end_autocommit_started_reads(stmt_tx.started_read_mask, summary);
                if expire_self_only || stmt_tx.coordinated_journal_mode {
                    self.expired = true;
                }
                let staged = std::mem::take(&mut stmt_tx.staged_journal_modes);
                let journal_mode_snapshot = (!staged.is_empty()
                    || (stmt_tx.coordinated_journal_mode && res.is_err()))
                    .then(|| WriteAbortSnapshot {
                        stmt_sp_slot: None,
                        touched_write_instances: staged.clone(),
                        started_read_instances: staged,
                        fk_before: inner.deferred_fk_suspects.clone(),
                        rt_before: inner.runtime,
                        is_dml: false,
                        mutation_len_before: inner.mutation_pipeline.len(),
                        schemas_before: inner.snapshot_open_schemas(),
                        schema_gen_before: inner.schema_generation,
                        v1_expire_gen_before: inner.v1_expire_generation,
                        schema_changed_before: inner.schema_changed_in_tx,
                    });
                match res {
                    Ok(out) => {
                        if !out.column_names.is_empty() {
                            self.column_names = out.column_names;
                        }
                        let mut iter = out.rows.into_iter();
                        if let Some(first_row) = iter.next() {
                            self.lifecycle = if let Some(abort_snapshot) = journal_mode_snapshot {
                                // sqlite3Pragma marks its program run-only-once.
                                self.expired = true;
                                inner.activity.update_instances(
                                    hid,
                                    &abort_snapshot.started_read_instances,
                                    &abort_snapshot.touched_write_instances,
                                );
                                StatementLifecycle::Running(RunningExec::ReturningWrite {
                                    rows: iter,
                                    vm_steps: None,
                                    engine_tracker: None,
                                    n_cols: 0,
                                    abort_snapshot,
                                    pending_changes: None,
                                })
                            } else {
                                StatementLifecycle::Running(RunningExec::MaterializedNoLock {
                                    rows: iter,
                                    explain: self.c_explain.clone(),
                                })
                            };
                            Ok(StepResult::Row(Row::new(first_row)))
                        } else if self.c_explain.is_some() {
                            // Even an empty EQP remains VDBE_RUN_STATE (vdbeaux.c:2288).
                            self.lifecycle = StatementLifecycle::Running(
                                RunningExec::MaterializedNoLock {
                                    rows: iter,
                                    explain: self.c_explain.clone(),
                                },
                            );
                            Ok(StepResult::Done)
                        } else {
                            let _ = inner.finish_activity(hid, ActivityFinish::NoLock, shared);
                            inner.maybe_run_wal_autocheckpoint();
                            self.lifecycle = StatementLifecycle::Halted { last_error: None };
                            Ok(StepResult::Done)
                        }
                    }
                    Err(e) => {
                        let e = if let Some(snapshot) = journal_mode_snapshot {
                            // OP_JournalMode errors halt the autocommit writer and roll back
                            // across all slots, even after a partial preparation.
                            if stmt_tx.coordinated_journal_mode
                                && e.extended_code == ErrorCode::Busy as i32
                                && stmt_tx.journal_mode_cleanup_error.is_none()
                            {
                                for &instance in &snapshot.touched_write_instances {
                                    if let Some(id) = inner.db_set.find_db_id_by_instance(instance)
                                        && let Some(btree) = inner.db_set.slot_mut(id).and_then(|slot| slot.btree.as_mut())
                                    {
                                        btree.pager_mut().preserve_sql_journal_mode_on_busy();
                                    }
                                }
                            }
                            let rollback = e.clone().with_conflict_effect(ConflictResolutionEffect::Rollback);
                            let aborted = inner.abort_write_statement(hid, &rollback, snapshot, shared);
                            if let Some(cleanup) = stmt_tx.journal_mode_cleanup_error {
                                inner.poison_with(cleanup);
                                inner.publish(shared);
                            }
                            if aborted == rollback { e } else { aborted }
                        } else {
                            let _ = inner.finish_activity(hid, ActivityFinish::NoLock, shared);
                            e
                        };
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        Err(e)
                    }
                }
            }

            StmtCategory::Vacuum => {
                let Some(Stmt::Vacuum {
                    schema: vac_schema,
                    into: vac_into,
                }) = self.stmt.clone()
                else {
                    unreachable!("StmtCategory::Vacuum requires Stmt::Vacuum");
                };
                inner.activity.start(hid, true, true);
                let summary = inner.activity.summary_excluding(hid, &inner.db_set);
                let mut expire_self_only = false;
                let mut stmt_tx = StmtTxTracker::default();
                let res = inner.with_exec_ctx(
                    shared,
                    summary,
                    &mut stmt_tx,
                    &mut expire_self_only,
                    |ctx| {
                        engine::exec_vacuum_checked(
                            ctx,
                            vac_schema.as_deref(),
                            vac_into.as_ref(),
                            &self.params,
                        )
                    },
                );
                inner.activity.remove(hid);
                // The CREATE INDEX statements of the rebuild expired every prepared statement
                // (OP_Expire 0 1), whatever happened after them.
                if stmt_tx.advisory_expired_all {
                    inner.advisory_expire_generation += 1;
                }
                // sqlite3RunVacuum() ends (`end_of_vacuum:`) with
                // sqlite3ResetAllSchemasOfConnection(), except for the errors it returns
                // before it starts. That expires no statement (unlike sqlite3RollbackAll).
                let early = matches!(
                    &res,
                    Err(engine::VacuumFail::Clean(e))
                        if e.message.starts_with("cannot VACUUM") || e.message == "non-text filename"
                );
                if !early {
                    inner.db_set.c_clear_all_schemas();
                }
                if let Some(sim_err) = inner.take_simulated_cleanup_error() {
                    let p_err = inner.poison_with(sim_err);
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(p_err.clone()),
                    };
                    return Err(p_err);
                }
                match res {
                    Ok(_) => {
                        if self.compiled_schema_generation != inner.schema_generation
                            || self.compiled_v1_expire_generation != inner.v1_expire_generation
                        {
                            self.compiled_schema_generation = inner.schema_generation;
                            self.compiled_v1_expire_generation = inner.v1_expire_generation;
                            self.compiled_slot_cookies = inner.snapshot_slot_cookies();
                        }
                        inner.maybe_run_wal_autocheckpoint();
                        self.lifecycle = StatementLifecycle::Halted { last_error: None };
                        Ok(StepResult::Done)
                    }
                    Err(engine::VacuumFail::Clean(e) | engine::VacuumFail::LockRecoveryPending(e)) => {
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        Err(e)
                    }
                    Err(engine::VacuumFail::Poison(e)) => {
                        let p_err = inner.poison_with(e);
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(p_err.clone()),
                        };
                        Err(p_err)
                    }
                }
            }

            StmtCategory::Read => {
                let mut started_here = SmallInstVec::new();
                let mut read_instances = SmallInstVec::new();

                let cleanup_started_reads =
                    |inner: &mut ConnectionInner, started: &[SchemaInstanceId]| {
                        if !inner.in_user_btree_tx && inner.is_autocommit() {
                            let sum = inner.activity.summary_excluding(hid, &inner.db_set);
                            let active = sum.other_read_db_mask | sum.other_write_db_mask;
                            for &inst in started {
                                if let Some(db_id) = inner.db_set.find_db_id_by_instance(inst) {
                                    let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
                                    if (active & bit) == 0
                                        && sum.other_writers == 0
                                        && let Some(slot) = inner.db_set.slot_mut(db_id)
                                        && let Some(ref mut bt) = slot.btree
                                        && bt.transaction_state() == TransactionState::Read
                                    {
                                        let _ = bt.end_read_if_unused();
                                    }
                                }
                            }
                        }
                    };

                // If any virtual table has buffered in-tx writes, flush them before a `Read`
                // statement executes so direct shadow-table queries or VDBE reads see fresh rows.
                if inner.db_set.vtab_registry().has_any_in_tx() {
                    let pre_sum = inner.activity.summary_excluding(hid, &inner.db_set);
                    if let Err(e) = inner.with_default_exec_ctx(shared, pre_sum, |ctx| {
                        crate::vtab::vtab_flush_shadow_all(ctx)
                    }) {
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                }

                if mapped_program.is_none() && !self.uses_registered_builtin_memory_sort(inner)
                    && let Some(ref prog) = self.compiled_vdbe
                {
                    let tx_db_mask = prog.referenced_db_mask();
                    let mut rem = tx_db_mask;
                    while rem != 0 {
                        let idx = rem.trailing_zeros() as usize;
                        rem &= rem - 1;
                        let db_id = DatabaseId(idx);
                        let Some(inst) = inner
                            .db_set
                            .slot(db_id)
                            .filter(|s| s.btree.is_some())
                            .map(|s| s.schema_instance_id)
                        else {
                            continue;
                        };
                        let is_open = inner
                            .db_set
                            .slot(db_id)
                            .unwrap()
                            .btree
                            .as_ref()
                            .unwrap()
                            .transaction_state()
                            == TransactionState::Open;
                        if is_open {
                            let res = {
                                let bt = inner
                                    .db_set
                                    .slot_mut(db_id)
                                    .unwrap()
                                    .btree
                                    .as_mut()
                                    .unwrap();
                                inner.busy_policy.retry_btree(bt, |b| b.begin_read())
                            };
                            if let Err(e) = res {
                                cleanup_started_reads(inner, &started_here);
                                self.lifecycle = StatementLifecycle::Halted {
                                    last_error: Some(e.clone()),
                                };
                                return Err(e);
                            }
                            push_unique_instance(&mut started_here, inst);
                        }
                        push_unique_instance(&mut read_instances, inst);
                    }

                    if !started_here.is_empty() && tx_db_mask != 0 && self.requires_schema {
                        if let Err(e) = inner.refresh_open_tx_schemas() {
                            cleanup_started_reads(inner, &started_here);
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            return Err(e);
                        }
                        if self.needs_reprepare(inner) {
                            if self.mode == PrepareMode::V1 {
                                cleanup_started_reads(inner, &started_here);
                                let err = SqliteError::new(
                                    ErrorCode::Schema,
                                    "database schema has changed",
                                );
                                self.lifecycle = StatementLifecycle::Halted {
                                    last_error: Some(err.clone()),
                                };
                                return Err(err);
                            }
                            if let Err(e) = self.reprepare_in_open_tx(inner) {
                                cleanup_started_reads(inner, &started_here);
                                self.lifecycle = StatementLifecycle::Halted {
                                    last_error: Some(e.clone()),
                                };
                                return Err(e);
                            }
                            if self.category != Some(StmtCategory::Read) {
                                cleanup_started_reads(inner, &started_here);
                                return self.start_execution_in_session(hid, shared, inner);
                            }
                            if let Some(ref prog2) = self.compiled_vdbe {
                                let mut rem2 = prog2.referenced_db_mask();
                                while rem2 != 0 {
                                    let idx2 = rem2.trailing_zeros() as usize;
                                    rem2 &= rem2 - 1;
                                    let db_id = DatabaseId(idx2);
                                    let Some(inst) = inner
                                        .db_set
                                        .slot(db_id)
                                        .filter(|s| s.btree.is_some())
                                        .map(|s| s.schema_instance_id)
                                    else {
                                        continue;
                                    };
                                    let is_open = inner
                                        .db_set
                                        .slot(db_id)
                                        .unwrap()
                                        .btree
                                        .as_ref()
                                        .unwrap()
                                        .transaction_state()
                                        == TransactionState::Open;
                                    if is_open {
                                        let res = {
                                            let bt = inner
                                                .db_set
                                                .slot_mut(db_id)
                                                .unwrap()
                                                .btree
                                                .as_mut()
                                                .unwrap();
                                            inner.busy_policy.retry_btree(bt, |b| b.begin_read())
                                        };
                                        if let Err(e) = res {
                                            cleanup_started_reads(inner, &started_here);
                                            self.lifecycle = StatementLifecycle::Halted {
                                                last_error: Some(e.clone()),
                                            };
                                            return Err(e);
                                        }
                                        push_unique_instance(&mut started_here, inst);
                                    }
                                    push_unique_instance(&mut read_instances, inst);
                                }
                            }
                        }
                    }

                    mapped_program = self.registered_worker_file_sort_program(inner);
                    if let Some(ref prog_final) = self.compiled_vdbe
                        && mapped_program.is_none() && !self.uses_registered_builtin_memory_sort(inner)
                    {
                        if !inner.is_autocommit()
                            && (!read_instances.is_empty() || inner.db_set.any_in_transaction())
                        {
                            inner.in_user_btree_tx = true;
                        }
                        inner.activity.start_with_instances(
                            hid,
                            self.c_is_reader,
                            false,
                            read_instances.clone(),
                            SmallInstVec::new(),
                        );
                        let mut vm_rt = inner.runtime;
                        vm_rt.text_encoding = inner.effective_encoding();
                        if vm_rt.stmt_timestamp_ms.is_none()
                            && prog_final.needs_stmt_timestamp()
                            && !prog_final.uses_step_clock(inner.db_set.main_btree().pager().db_kind())
                        {
                            vm_rt.stmt_timestamp_ms = Some(
                                inner
                                    .db_set
                                    .main_btree()
                                    .pager()
                                    .vfs()
                                    .current_unix_millis(),
                            );
                        }
                        let mut vm = if let Some(mut reused) = self.cached_read_vm.take() {
                            reused.prepare_for_reuse(prog_final, &self.params, vm_rt);
                            reused
                        } else {
                            VdbeVm::from_shared(Arc::clone(prog_final), &self.params, vm_rt)
                        };
                        vm.set_param_text_encodings(&self.param_text_encodings);
                        self.lifecycle = StatementLifecycle::Running(RunningExec::Vdbe {
                            vm,
                            scan_vm: vdbe_host::ReadScanVm::for_legacy(
                                self.read_scan_vm_steps, prog_final,
                            ),
                            read_instances,
                            function_generation: self.compiled_function_generation,
                        });
                        return self.advance_running_in_session(hid, shared, inner);
                    }
                }

                // Check both mapped and interpreted reads. Only the connection's default
                // interrupt flag can be cleared when starting an idle statement.
                if let Err(e) = inner.check_any_interrupted() {
                    cleanup_started_reads(inner, &started_here);
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(e.clone()),
                    };
                    return Err(e);
                }

                if let Some(Stmt::Pragma {
                    schema: Some(ref s),
                    ..
                }) = self.stmt
                    && s.eq_ignore_ascii_case("temp")
                {
                    let enc = inner.effective_encoding();
                    if let Err(e) = inner.db_set.ensure_temp_open(enc, inner.writable_schema) {
                        cleanup_started_reads(inner, &started_here);
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                }

                let mut specs = prepared_read_roots(
                    self.stmt.as_ref().expect("non-empty statement"),
                    self.requires_schema,
                    &inner.db_set,
                );
                for spec in &specs {
                    let db_id = spec.db_id();
                    let Some(inst) = inner
                        .db_set
                        .slot(db_id)
                        .filter(|s| s.btree.is_some())
                        .map(|s| s.schema_instance_id)
                    else {
                        continue;
                    };
                    let is_open = inner
                        .db_set
                        .slot(db_id)
                        .unwrap()
                        .btree
                        .as_ref()
                        .unwrap()
                        .transaction_state()
                        == TransactionState::Open;
                    if is_open {
                        let res = {
                            let bt = inner
                                .db_set
                                .slot_mut(db_id)
                                .unwrap()
                                .btree
                                .as_mut()
                                .unwrap();
                            inner.busy_policy.retry_btree(bt, |b| b.begin_read())
                        };
                        if let Err(e) = res {
                            cleanup_started_reads(inner, &started_here);
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            return Err(e);
                        }
                        push_unique_instance(&mut started_here, inst);
                    }
                    push_unique_instance(&mut read_instances, inst);
                }

                if !read_instances.is_empty() && self.requires_schema {
                    if let Err(e) = inner.refresh_open_tx_schemas() {
                        cleanup_started_reads(inner, &started_here);
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                    if self.needs_reprepare(inner) {
                        if self.mode == PrepareMode::V1 {
                            cleanup_started_reads(inner, &started_here);
                            let err =
                                SqliteError::new(ErrorCode::Schema, "database schema has changed");
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(err.clone()),
                            };
                            return Err(err);
                        }
                        if let Err(e) = self.reprepare_in_open_tx(inner) {
                            cleanup_started_reads(inner, &started_here);
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            return Err(e);
                        }
                        if self.category != Some(StmtCategory::Read) {
                            cleanup_started_reads(inner, &started_here);
                            return self.start_execution_in_session(hid, shared, inner);
                        }
                        mapped_program = self.mapped_read_program(inner);
                        specs = prepared_read_roots(
                            self.stmt.as_ref().expect("non-empty statement"),
                            self.requires_schema,
                            &inner.db_set,
                        );
                        for spec in &specs {
                            let db_id = spec.db_id();
                            let Some(inst) = inner
                                .db_set
                                .slot(db_id)
                                .filter(|s| s.btree.is_some())
                                .map(|s| s.schema_instance_id)
                            else {
                                continue;
                            };
                            let is_open = inner
                                .db_set
                                .slot(db_id)
                                .unwrap()
                                .btree
                                .as_ref()
                                .unwrap()
                                .transaction_state()
                                == TransactionState::Open;
                            if is_open {
                                let res = {
                                    let bt = inner
                                        .db_set
                                        .slot_mut(db_id)
                                        .unwrap()
                                        .btree
                                        .as_mut()
                                        .unwrap();
                                    inner.busy_policy.retry_btree(bt, |b| b.begin_read())
                                };
                                if let Err(e) = res {
                                    cleanup_started_reads(inner, &started_here);
                                    self.lifecycle = StatementLifecycle::Halted {
                                        last_error: Some(e.clone()),
                                    };
                                    return Err(e);
                                }
                                push_unique_instance(&mut started_here, inst);
                            }
                            push_unique_instance(&mut read_instances, inst);
                        }
                    }
                }

                if !inner.is_autocommit()
                    && (!read_instances.is_empty() || inner.db_set.any_in_transaction())
                {
                    inner.in_user_btree_tx = true;
                }
                inner.activity.start_with_instances(
                    hid,
                    self.c_is_reader,
                    false,
                    read_instances.clone(),
                    Vec::new(),
                );

                let point_read = self.c_machine.as_deref().is_some_and(|prog| {
                    vdbe_host::machine_owns_without_rowid_seek(inner, self.stmt.as_ref(), prog)
                });
                if point_read {
                    // The machine's SeekGE positions its own cursor. A legacy
                    // lease would read the unrelated leftmost path before the seek.
                    match self.machine_start(hid, shared, inner, Vec::new(), read_instances, None) {
                        MachineStart::Stepped(result) => return result,
                        MachineStart::Fallback(_, instances) => read_instances = instances,
                    }
                }

                let mut lease_cursors: Vec<(SchemaInstanceId, CursorId)> =
                    Vec::with_capacity(specs.len());
                let mut join_ordinary_cursor = None;
                for spec in specs {
                    match spec {
                        LeaseCursorSpec::ReadTransaction(_) => {}
                        LeaseCursorSpec::Table(db_id, root) => {
                            let Some(slot) = inner.db_set.slot_mut(db_id) else {
                                continue;
                            };
                            let inst = slot.schema_instance_id;
                            let Some(ref mut bt) = slot.btree else {
                                continue;
                            };
                            let page_cnt = bt.pager().page_count();
                            let cid = bt.open_table_cursor(root, false);
                            if self.prepared_vtab_rowid_join.as_ref().is_some_and(|plan| {
                                plan.owns_ordinary_cursor(db_id, root)
                            }) {
                                join_ordinary_cursor = Some((inst, cid));
                            } else if page_cnt >= root
                                && let Err(e) = bt.cursor_first(cid)
                            {
                                lease_cursors.push((inst, cid));
                                let _ = inner.finish_activity(
                                    hid,
                                    ActivityFinish::ReadAborted {
                                        lease_cursors,
                                        read_instances,
                                    },
                                    shared,
                                );
                                self.lifecycle = StatementLifecycle::Halted {
                                    last_error: Some(e.clone()),
                                };
                                return Err(e);
                            }
                            lease_cursors.push((inst, cid));
                        }
                        LeaseCursorSpec::Index(db_id, root, orders) => {
                            let Some(slot) = inner.db_set.slot_mut(db_id) else {
                                continue;
                            };
                            let inst = slot.schema_instance_id;
                            let Some(ref mut bt) = slot.btree else {
                                continue;
                            };
                            let page_cnt = bt.pager().page_count();
                            let cid = bt.open_index_cursor(root, orders, false);
                            if page_cnt >= root
                                && let Err(e) = bt.cursor_first(cid)
                            {
                                lease_cursors.push((inst, cid));
                                let _ = inner.finish_activity(
                                    hid,
                                    ActivityFinish::ReadAborted {
                                        lease_cursors,
                                        read_instances,
                                    },
                                    shared,
                                );
                                self.lifecycle = StatementLifecycle::Halted {
                                    last_error: Some(e.clone()),
                                };
                                return Err(e);
                            }
                            lease_cursors.push((inst, cid));
                        }
                    }
                }

                // Diagnostic switch SQLITERS_VDBE_EXEC: the statement runs on the port of C's
                // virtual machine, one row per step.
                if !point_read && mapped_program.is_none() {
                    mapped_program = self.registered_worker_file_sort_program(inner);
                }
                if !point_read
                    && (self.c_machine.as_ref().is_some_and(|prog| vdbe_host::custom_sort_policy_matches(
                            inner, prog, self.stmt.as_ref(), true,
                        )) || mapped_program.is_some())
                    && !self.uses_registered_builtin_memory_sort(inner)
                {
                    match self.machine_start(hid, shared, inner, lease_cursors, read_instances, mapped_program) {
                        MachineStart::Stepped(r) => return r,
                        // (the program is of another schema version, or names a database the
                        // engine did not put in a transaction: the engine's executor)
                        MachineStart::Fallback(lc, ri) => {
                            lease_cursors = lc;
                            read_instances = ri;
                        }
                    }
                }

                if self.check_pragma_runs_once(inner) || self.is_table_info_pragma() {
                    // pragma.c emits OP_Expire(1, 1) before the PRAGMA body.
                    // The current execution continues. The next step sees expiration.
                    self.expired = true;
                }
                let stmt_ref = self.stmt.as_ref().expect("non-empty statement");
                let summary = inner.activity.summary_excluding(hid, &inner.db_set);
                let prev_ts = inner.runtime.stmt_timestamp_ms;
                if prev_ts.is_none() {
                    inner.runtime.stmt_timestamp_ms = Some(
                        inner
                            .db_set
                            .main_btree()
                            .pager()
                            .vfs()
                            .current_unix_millis(),
                    );
                }
                let mut expire_self_only = false;
                let mut stmt_tx = StmtTxTracker {
                    prepared_function_generation: Some(self.compiled_function_generation),
                    prepared_ignore_checks: Some(self.compiled_ignore_checks),
                    prepared_vtab_scan: self.prepared_vtab_scan.clone(),
                    prepared_vtab_scalar_projections: self.prepared_vtab_scalar_projections.clone(),
                    rtree_rowid_join: self.rtree_rowid_join,
                    read_scan_vm_steps: self.read_scan_vm_steps,
                    ..StmtTxTracker::default()
                };
                let stmt_timestamp_ms = inner.runtime.stmt_timestamp_ms;
                let exec_res = inner.with_exec_ctx_and_bindings(
                    shared,
                    summary,
                    &mut stmt_tx,
                    &mut expire_self_only,
                    Some(engine::ReadBindings {
                        values: &self.params,
                        text_encodings: &self.param_text_encodings,
                    }),
                    |ctx| {
                        crate::vtab::ensure_stmt_vtabs_connected(ctx, stmt_ref)?;
                        if let Some(plan) = &self.prepared_vtab_rowid_join
                            && let Some(ordinary) = join_ordinary_cursor
                        {
                            let joined = engine::open_live_vtab_rowid_join(
                                ctx, stmt_ref, Arc::clone(plan), ordinary, &self.params,
                            );
                            engine::note_corrupt_in_transaction(ctx, &joined);
                            let (scan, names) = joined?;
                            return Ok(EngineReadStart::Rows(engine::EngineReadRows::VirtualRowidJoin(scan), names));
                        }
                        let live = engine::try_open_live_vtab_select(ctx, stmt_ref, &self.params);
                        engine::note_corrupt_in_transaction(ctx, &live);
                        if let Some((scan, names)) = live? {
                            return Ok(EngineReadStart::Rows(engine::EngineReadRows::VirtualTable(scan), names));
                        }
                        let output = execute_read_body(ctx, stmt_ref, &self.params)?;
                        if let Some(projection) = ctx.staged_scalar_projection.take() {
                            return Ok(EngineReadStart::Rows(
                                engine::EngineReadRows::ScalarProjection(projection), output.column_names,
                            ));
                        }
                        Ok(EngineReadStart::Materialized(output))
                    },
                );
                self.legacy_order_sort = stmt_tx.legacy_order_sort;
                // `EXPLAIN <stmt>` of a statement C's code generator (the port) supports: the
                // rows are C's listing.
                let exec_res = match &self.c_explain {
                    Some(prog) => Ok(EngineReadStart::Materialized(engine::QueryOutput {
                        column_names: explain_column_names(prog.explain),
                        rows: c_list_rows(prog, inner.effective_encoding()),
                    })),
                    None => exec_res,
                };
                inner.runtime.stmt_timestamp_ms = prev_ts;

                let extra_read = mask_to_instances(&inner.db_set, stmt_tx.read_db_mask);
                merge_instances(&mut read_instances, &extra_read);
                inner.activity.update_instances(hid, &read_instances, &[]);
                if !inner.is_autocommit()
                    && (!read_instances.is_empty() || inner.db_set.any_in_transaction())
                {
                    inner.in_user_btree_tx = true;
                }

                let exec_res = match exec_res {
                    Ok(EngineReadStart::Rows(rows, names)) => {
                        if !self.preserve_prepared_column_names && !names.is_empty() {
                            self.column_names = names;
                        }
                        self.lifecycle = StatementLifecycle::Running(RunningExec::EngineRows {
                            rows,
                            lease_cursors,
                            read_instances,
                            stmt_timestamp_ms,
                        });
                        return self.advance_running_in_session(hid, shared, inner);
                    }
                    Ok(EngineReadStart::Materialized(out)) => Ok(out),
                    Err(e) => Err(e),
                };

                // A scan the engine stepped row by row failed after it had produced rows:
                // they come out first (`sqlite3_step` returned SQLITE_ROW for each of
                // them), the error when they are used up.
                let exec_res = match exec_res {
                    Err(e) => match stmt_tx.partial_rows.take() {
                        Some((column_names, rows)) if !rows.is_empty() => {
                            self.deferred_error = Some(e);
                            Ok(QueryOutput { column_names, rows })
                        }
                        _ => Err(e),
                    },
                    ok => ok,
                };
                match exec_res {
                    Ok(out) => {
                        if !self.preserve_prepared_column_names && !out.column_names.is_empty() {
                            self.column_names = out.column_names;
                        }
                        let mut vm_steps = stmt_tx.buffered_scan_vm_steps.take()
                            .filter(|steps| steps.len() == out.rows.len().saturating_add(1))
                            .map(Vec::into_iter);
                        if let Some(ops) = vm_steps.as_mut().and_then(Iterator::next) {
                            let counter = &mut self.write_vm_counters[
                                sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP
                            ];
                            *counter = counter.wrapping_add(ops);
                        }
                        let mut iter = out.rows.into_iter();
                        if let Some(first_row) = iter.next() {
                            // A row of a scan that streams from an r-tree is out: C's cursor
                            // sits on it until the statement is stepped to its end or reset.
                            let keys = engine::streaming_vtab_cursor_keys(stmt_ref, &inner.db_set);
                            if !keys.is_empty() {
                                inner.activity.set_vtab_cursors(hid, keys);
                            }
                            self.lifecycle =
                                StatementLifecycle::Running(RunningExec::MaterializedRead {
                                    rows: iter,
                                    vm_steps,
                                    lease_cursors,
                                    read_instances,
                                });
                            Ok(StepResult::Row(Row::new(first_row)))
                        } else {
                            let fin_res = inner.finish_activity(
                                hid,
                                ActivityFinish::ReadDone {
                                    lease_cursors,
                                    read_instances,
                                },
                                shared,
                            );
                            if let Err(e) = fin_res {
                                self.lifecycle = StatementLifecycle::Halted {
                                    last_error: Some(e.clone()),
                                };
                                return Err(e);
                            }
                            self.lifecycle = StatementLifecycle::Halted { last_error: None };
                            Ok(StepResult::Done)
                        }
                    }
                    Err(e) => {
                        let _ = inner.finish_activity(
                            hid,
                            ActivityFinish::ReadAborted {
                                lease_cursors,
                                read_instances,
                            },
                            shared,
                        );
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        Err(e)
                    }
                }
            }

            StmtCategory::IncrementalVacuum => {
                let Some(Stmt::Pragma {
                    ref schema,
                    ref value,
                    ..
                }) = self.stmt
                else {
                    unreachable!("StmtCategory::IncrementalVacuum requires Stmt::Pragma");
                };
                let db_id = match inner.db_set.resolve_schema_or_err(schema.as_deref()) {
                    Ok(id) => id,
                    Err(e) => {
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                };
                if db_id == DatabaseId::TEMP {
                    self.lifecycle = StatementLifecycle::Halted { last_error: None };
                    return Ok(StepResult::Done);
                }
                let mut remaining = parse_incremental_vacuum_limit(value.as_ref());
                let Some(db_inst) = inner
                    .db_set
                    .slot(db_id)
                    .filter(|s| s.btree.is_some())
                    .map(|s| s.schema_instance_id)
                else {
                    self.lifecycle = StatementLifecycle::Halted { last_error: None };
                    return Ok(StepResult::Done);
                };

                let prev_tx_state = inner
                    .db_set
                    .slot(db_id)
                    .unwrap()
                    .btree
                    .as_ref()
                    .unwrap()
                    .transaction_state();
                let opened_write_here = prev_tx_state != TransactionState::Write;
                let base_sp_depth = inner.savepoints.len();
                if opened_write_here {
                    let res = {
                        let bt = inner
                            .db_set
                            .slot_mut(db_id)
                            .unwrap()
                            .btree
                            .as_mut()
                            .unwrap();
                        inner.busy_policy.retry_btree(bt, |b| {
                            b.pager_mut()
                                .begin_write_with_savepoint_depth(base_sp_depth)
                        })
                    };
                    if let Err(e) = res {
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                } else if base_sp_depth > 0 {
                    let bt = inner
                        .db_set
                        .slot_mut(db_id)
                        .unwrap()
                        .btree
                        .as_mut()
                        .unwrap();
                    if let Err(e) = bt.pager_mut().ensure_subsavepoints(base_sp_depth) {
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                }

                let pre_summary = inner.activity.summary_excluding(hid, &inner.db_set);
                let db_bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
                let cleanup_unstarted_write = |inner: &mut ConnectionInner| {
                    if opened_write_here
                        && (pre_summary.other_write_db_mask & db_bit) == 0
                        && pre_summary.other_writers == 0
                    {
                        let retain_read = prev_tx_state == TransactionState::Read
                            || (pre_summary.other_read_db_mask & db_bit) != 0;
                        if let Some(slot) = inner.db_set.slot_mut(db_id)
                            && let Some(ref mut bt) = slot.btree
                            && let Err(rb_err) = bt.rollback_with_trip(
                                extended::SQLITE_ABORT_ROLLBACK,
                                true,
                                retain_read,
                            )
                        {
                            let _ = inner.poison_with(rb_err);
                        }
                    }
                };

                let stmt_sp_slot = if !inner.is_autocommit() || pre_summary.other_writers > 0 {
                    let sp_idx = inner.savepoints.len();
                    let ensure_res = inner
                        .db_set
                        .slot_mut(db_id)
                        .unwrap()
                        .btree
                        .as_mut()
                        .unwrap()
                        .pager_mut()
                        .ensure_subsavepoints(sp_idx + 1);
                    if let Err(e) = ensure_res {
                        cleanup_unstarted_write(inner);
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                    Some(sp_idx)
                } else {
                    None
                };

                if !inner.is_autocommit() {
                    inner.in_user_btree_tx = true;
                }

                let abort_snapshot = WriteAbortSnapshot {
                    stmt_sp_slot,
                    touched_write_instances: SmallInstVec::single(db_inst),
                    started_read_instances: SmallInstVec::new(),
                    fk_before: inner.deferred_fk_suspects.clone(),
                    rt_before: inner.runtime,
                    is_dml: false,
                    mutation_len_before: inner.mutation_pipeline.len(),
                    schemas_before: inner.snapshot_open_schemas(),
                    schema_gen_before: inner.schema_generation,
                    v1_expire_gen_before: inner.v1_expire_generation,
                    schema_changed_before: inner.schema_changed_in_tx,
                };

                inner.activity.start_with_instances(
                    hid,
                    true,
                    true,
                    SmallInstVec::single(db_inst),
                    SmallInstVec::single(db_inst),
                );
                if let Err(e) = inner.check_any_interrupted() {
                    let final_err = inner.abort_write_statement(hid, &e, abort_snapshot, shared);
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(final_err.clone()),
                    };
                    return Err(final_err);
                }

                if remaining == 0 {
                    return match inner.finish_activity(
                        hid,
                        ActivityFinish::WriteCompleted {
                            abort_snapshot,
                            pending_changes: None,
                        },
                        shared,
                    ) {
                        Ok(()) => {
                            self.lifecycle = StatementLifecycle::Halted { last_error: None };
                            Ok(StepResult::Done)
                        }
                        Err(e) => {
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            Err(e)
                        }
                    };
                }

                remaining -= 1;
                let step_res = inner
                    .db_set
                    .slot_mut(db_id)
                    .unwrap()
                    .btree
                    .as_mut()
                    .unwrap()
                    .incremental_vacuum_step();
                match step_res {
                    Ok(true) => {
                        self.lifecycle =
                            StatementLifecycle::Running(RunningExec::IncrementalVacuum {
                                db_instance: db_inst,
                                remaining,
                                abort_snapshot,
                            });
                        Ok(StepResult::Row(Row::new(Vec::new())))
                    }
                    Ok(false) => match inner.finish_activity(
                        hid,
                        ActivityFinish::WriteCompleted {
                            abort_snapshot,
                            pending_changes: None,
                        },
                        shared,
                    ) {
                        Ok(()) => {
                            self.lifecycle = StatementLifecycle::Halted { last_error: None };
                            Ok(StepResult::Done)
                        }
                        Err(e) => {
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            Err(e)
                        }
                    },
                    Err(err) => {
                        let final_err =
                            inner.abort_write_statement(hid, &err, abort_snapshot, shared);
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(final_err.clone()),
                        };
                        Err(final_err)
                    }
                }
            }

            StmtCategory::Write => {
                let pre_summary = inner.activity.summary_excluding(hid, &inner.db_set);
                let base_sp_depth = inner.savepoints.len();
                let (target_db, skip_prelock) = if let Some(ref prog) = self.compiled_vdbe {
                    (Some(prog.primary_write_db()), false)
                } else {
                    let stmt_ref = self.stmt.as_ref().expect("non-empty statement");
                    (
                        target_write_db_for_stmt(stmt_ref, &inner.db_set),
                        is_noop_if_exists_ddl(stmt_ref, &inner.db_set),
                    )
                };

                let mut prelocked_write: Option<(DatabaseId, SchemaInstanceId)> = None;
                if !skip_prelock
                    && let Some(db_id) = target_db
                    && let Some(inst) = inner
                        .db_set
                        .slot(db_id)
                        .filter(|s| s.btree.is_some())
                        .map(|s| s.schema_instance_id)
                {
                    let prev_tx_state = inner
                        .db_set
                        .slot(db_id)
                        .unwrap()
                        .btree
                        .as_ref()
                        .unwrap()
                        .transaction_state();
                    let opened_write_here = prev_tx_state != TransactionState::Write;
                    if opened_write_here {
                        let res = {
                            let bt = inner
                                .db_set
                                .slot_mut(db_id)
                                .unwrap()
                                .btree
                                .as_mut()
                                .unwrap();
                            inner.busy_policy.retry_btree(bt, |b| {
                                b.pager_mut()
                                    .begin_write_with_savepoint_depth(base_sp_depth)
                            })
                        };
                        if let Err(e) = res {
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            return Err(e);
                        }
                    } else if base_sp_depth > 0 {
                        let bt = inner
                            .db_set
                            .slot_mut(db_id)
                            .unwrap()
                            .btree
                            .as_mut()
                            .unwrap();
                        if let Err(e) = bt.pager_mut().ensure_subsavepoints(base_sp_depth) {
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            return Err(e);
                        }
                    }

                    let db_bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
                    let cleanup_unstarted_write = |inner: &mut ConnectionInner| {
                        if opened_write_here
                            && (pre_summary.other_write_db_mask & db_bit) == 0
                            && pre_summary.other_writers == 0
                        {
                            let retain_read = prev_tx_state == TransactionState::Read
                                || (pre_summary.other_read_db_mask & db_bit) != 0;
                            if let Some(slot) = inner.db_set.slot_mut(db_id)
                                && let Some(ref mut bt) = slot.btree
                                && let Err(rb_err) = bt.rollback_with_trip(
                                    extended::SQLITE_ABORT_ROLLBACK,
                                    true,
                                    retain_read,
                                )
                            {
                                let _ = inner.poison_with(rb_err);
                            }
                        }
                    };

                    let temp_cookie_changed = if self.requires_schema {
                        match inner.refresh_open_tx_schemas() {
                            Ok(changed) => changed,
                            Err(e) => {
                                cleanup_unstarted_write(inner);
                                self.lifecycle = StatementLifecycle::Halted {
                                    last_error: Some(e.clone()),
                                };
                                return Err(e);
                            }
                        }
                    } else {
                        false
                    };

                    if self.needs_reprepare(inner) {
                        let late_drop_op_tx = self.touches_late_drop_ahead(inner)
                            || self.late_drop_gen_changed(inner);
                        if late_drop_op_tx && self.touches_late_drop_ahead(inner) {
                            inner.db_set.clear_late_drop_cookie_ahead();
                        }
                        if self.mode == PrepareMode::V1 {
                            cleanup_unstarted_write(inner);
                            let err =
                                SqliteError::new(ErrorCode::Schema, "database schema has changed");
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(err.clone()),
                            };
                            if late_drop_op_tx {
                                self.expired = true;
                                self.c_v1_late_drop_expired = true;
                                self.c_v1_write_exec_diagnostic = true;
                                inner.c_connection_diagnostic_code = ErrorCode::Error;
                                return Err(inner.legacy_c_step_error());
                            }
                            if temp_cookie_changed && db_id == DatabaseId::TEMP
                                && self.stmt.as_ref().is_some_and(creates_temp_table)
                            {
                                // OP_Transaction ran. Legacy step updates only the connection
                                // code, and reset/finalize retain the statement's SQLITE_SCHEMA.
                                inner.c_connection_diagnostic_code = ErrorCode::Error;
                                return Err(inner.legacy_c_step_error());
                            }
                            return Err(err);
                        }
                        if let Err(e) = self.reprepare_in_open_tx(inner) {
                            cleanup_unstarted_write(inner);
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            return Err(e);
                        }
                        if self.category != Some(StmtCategory::Write)
                            || target_write_db_for_stmt(
                                self.stmt.as_ref().expect("non-empty statement"),
                                &inner.db_set,
                            ) != Some(db_id)
                        {
                            cleanup_unstarted_write(inner);
                            return self.start_execution_in_session(hid, shared, inner);
                        }
                    }

                    // (For INSERT / UPDATE / DELETE the statement savepoint is opened by
                    // `ExecContext::ensure_write_db`, after `engine::apply_stmt_journal_policy`
                    // has decided whether C would open a statement journal at all.)
                    let stmt_is_dml = matches!(
                        self.stmt.as_ref(),
                        Some(Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_))
                    );
                    if !stmt_is_dml && (!inner.is_autocommit() || pre_summary.other_writers > 0) {
                        let sp_idx = inner.savepoints.len();
                        let ensure_res = inner
                            .db_set
                            .slot_mut(db_id)
                            .unwrap()
                            .btree
                            .as_mut()
                            .unwrap()
                            .pager_mut()
                            .ensure_subsavepoints(sp_idx + 1);
                        if let Err(e) = ensure_res {
                            cleanup_unstarted_write(inner);
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            return Err(e);
                        }
                    }

                    prelocked_write = Some((db_id, inst));
                } else if !skip_prelock && self.requires_schema {
                    if let Err(e) = inner.refresh_open_tx_schemas() {
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                    if self.needs_reprepare(inner) {
                        let late_drop_op_tx = self.touches_late_drop_ahead(inner)
                            || self.late_drop_gen_changed(inner);
                        if late_drop_op_tx && self.touches_late_drop_ahead(inner) {
                            inner.db_set.clear_late_drop_cookie_ahead();
                        }
                        if self.mode == PrepareMode::V1 {
                            let err =
                                SqliteError::new(ErrorCode::Schema, "database schema has changed");
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(err.clone()),
                            };
                            if late_drop_op_tx {
                                self.expired = true;
                                self.c_v1_late_drop_expired = true;
                                self.c_v1_write_exec_diagnostic = true;
                                inner.c_connection_diagnostic_code = ErrorCode::Error;
                                return Err(inner.legacy_c_step_error());
                            }
                            return Err(err);
                        }
                        if let Err(e) = self.reprepare_in_open_tx(inner) {
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            return Err(e);
                        }
                        if self.category != Some(StmtCategory::Write)
                            || target_write_db_for_stmt(
                                self.stmt.as_ref().expect("non-empty statement"),
                                &inner.db_set,
                            )
                            .is_some()
                        {
                            return self.start_execution_in_session(hid, shared, inner);
                        }
                    }
                }

                let machine_write_ref = self.c_machine_write.as_ref().filter(|_| {
                    // These can change without expiring a prepared statement.
                    self.c_machine_fixed
                        || (!inner.authorizer.is_some()
                            && !inner.mutation_pipeline.is_trace_enabled()
                            && inner.db_set.open_blobs().is_empty())
                });
                if machine_write_ref.is_some() {
                    self.last_execution_path = "vdbe";
                }
                // Open an anonymous statement subsavepoint whenever an outer tx or another writer exists!
                let stmt_sp_slot = (!inner.is_autocommit() || pre_summary.other_writers > 0)
                    .then_some(inner.savepoints.len());
                let top_level_sql = inner.trace_hook.is_some().then(|| self.raw_sql.clone());
                let mut stmt_tx = StmtTxTracker {
                    prepared_vtab_scan: self.prepared_vtab_scan.clone(),
                    prepared_defer_fks: Some(self.compiled_defer_fks),
                    prepared_function_generation: Some(self.compiled_function_generation),
                    prepared_ignore_checks: Some(self.compiled_ignore_checks),
                    prepared_reverse_order: self.compiled_reverse_order,
                    view_update_range_tokens: !inner.authorizer.is_some()
                        && machine_write_ref.is_none()
                        && self.stmt.as_ref().is_some_and(|stmt| {
                            inner.explicit_tx
                                && inner.db_set.main_btree().transaction_state() == TransactionState::Write
                                && engine::view_update_range_tokens(stmt, &inner.db_set, &self.raw_sql)
                        }),
                    rowid_view_text_range_tokens: !inner.authorizer.is_some()
                        && machine_write_ref.is_none()
                        && self.stmt.as_ref().is_some_and(|stmt| {
                            engine::rowid_view_text_range_tokens(stmt, &inner.db_set, &self.raw_sql)
                        }),
                    prepared_recursive_triggers: Some(self.compiled_recursive_triggers),
                    prepared_count_changes: Some(self.compiled_count_changes),
                    allow_mixed_where_one: !inner.authorizer.is_some(),
                    stmt_sp_slot,
                    top_level_sql,
                    ignored_fk_parent_tables: self.ignored_fk_parent_tables.clone(),
                    prepared_default_cache_size: self.c_prepared_default_cache,
                    prepared_incremental_vacuum: match self.c_prepared_auto_vacuum { Some(PreparedAutoVacuum::SetCookie(n)) => Some(n), _ => None },
                    ..StmtTxTracker::default()
                };
                let initial_insts = match prelocked_write {
                    Some((db_id, inst)) => {
                        let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
                        stmt_tx.touched_write_mask |= bit;
                        stmt_tx.write_db_mask |= bit;
                        stmt_tx.read_db_mask |= bit;
                        if !inner.is_autocommit() {
                            inner.in_user_btree_tx = true;
                        }
                        SmallInstVec::single(inst)
                    }
                    None => SmallInstVec::new(),
                };

                let is_dml = self.compiled_vdbe.is_some()
                    || self.stmt.as_ref().is_some_and(|st| {
                        matches!(st, Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_))
                    });
                let schemas_before = if is_dml && !inner.writable_schema {
                    Vec::new()
                } else {
                    inner.snapshot_open_schemas()
                };
                let fk_before = inner.deferred_fk_suspects.clone();
                let rt_before = inner.runtime;
                let mutation_len_before = inner.mutation_pipeline.len();
                let schema_gen_before = inner.schema_generation;
                let v1_expire_gen_before = inner.v1_expire_generation;
                let schema_changed_before = inner.schema_changed_in_tx;

                inner.activity.start_with_instances(
                    hid,
                    true,
                    true,
                    initial_insts.clone(),
                    initial_insts.clone(),
                );
                let summary = inner.activity.summary_excluding(hid, &inner.db_set);

                if let Err(e) = inner.check_any_interrupted() {
                    let early_snap = WriteAbortSnapshot {
                        stmt_sp_slot,
                        touched_write_instances: initial_insts,
                        started_read_instances: SmallInstVec::new(),
                        fk_before,
                        rt_before,
                        is_dml,
                        mutation_len_before,
                        schemas_before,
                        schema_gen_before,
                        v1_expire_gen_before,
                        schema_changed_before,
                    };
                    let final_err = inner.abort_write_statement(hid, &e, early_snap, shared);
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(final_err.clone()),
                    };
                    return Err(final_err);
                }

                let stmt_ref = self.stmt.as_ref().expect("non-empty statement");
                let compiled_prog_ref = self.compiled_vdbe.as_ref();
                let legacy_view_cookie = if self.mode == PrepareMode::V1
                    && machine_write_ref.is_none()
                    && compiled_prog_ref.is_none()
                    && engine::is_main_rowid_view_update(stmt_ref, &inner.db_set)
                {
                    let instance = inner.db_set.main_slot().schema_instance_id;
                    self.compiled_slot_cookies
                        .iter()
                        .find(|(id, _, _)| *id == instance)
                } else {
                    None
                };
                let raw_sql_ref = self.raw_sql.as_str();
                let write_scratch = &mut self.write_vm_scratch;
                let params_ref = &self.params;
                let param_text_encodings = &self.param_text_encodings;
                let prev_ts = inner.runtime.stmt_timestamp_ms;
                let needs_ts_for_compiled =
                    compiled_prog_ref.is_none_or(|p| p.needs_stmt_timestamp());
                if prev_ts.is_none() && needs_ts_for_compiled {
                    inner.runtime.stmt_timestamp_ms = Some(
                        inner
                            .db_set
                            .main_btree()
                            .pager()
                            .vfs()
                            .current_unix_millis(),
                    );
                }
                let mut expire_self_only = false;
                let mut legacy_view_schema_changed = false;
                let returning_cols = match stmt_ref {
                    Stmt::Insert(insert) => insert.returning.len(),
                    Stmt::Update(update) => update.returning.len(),
                    Stmt::Delete(delete) => delete.returning.len(),
                    _ => 0,
                };
                let returning = returning_cols > 0;
                let step_live_vm = !self.c_machine_fixed
                    && machine_write_ref.is_some_and(|program| {
                        if returning {
                            vdbe_host::has_parkable_returning_tail(program)
                        } else {
                            program.n_res_column == 0
                        }
                    });
                let mut vm_steps = (returning && machine_write_ref.is_some() && !step_live_vm)
                    .then(vdbe_host::ReturningVmSteps::default);
                let prior_write_counters = self.write_vm_counters;
                let prior_vm_step =
                    prior_write_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                let is_create_index = matches!(stmt_ref, Stmt::CreateIndex(_));
                if machine_write_ref.is_none() && is_create_index {
                    stmt_tx.create_index_steps =
                        vdbe_host::engine_create_index_steps(inner, raw_sql_ref);
                    stmt_tx.engine_vm_tracker =
                        Some(vdbe_host::EngineVmTracker::new(prior_vm_step, inner.progress.interval()));
                }
                let mut engine_returning_tracker = None;
                let mut saved_returning_progress = None;
                let mut early_returning_interrupt: Option<SqliteError> = None;
                if machine_write_ref.is_none() && returning {
                    let mut tracker =
                        vdbe_host::EngineVmTracker::new(prior_vm_step, inner.progress.interval());
                    if let Err(int_err) = tracker.advance(&mut inner.progress, 4, true) {
                        early_returning_interrupt = Some(int_err);
                    } else {
                        saved_returning_progress =
                            Some(std::mem::replace(&mut inner.progress, execution_context::ProgressTracker::new()));
                    }
                    engine_returning_tracker = Some(tracker);
                }
                let mut parked_vm = None;
                let mut engine_interrupted = early_returning_interrupt.is_some();
                let exec_res = if let Some(int_err) = early_returning_interrupt {
                    Err(int_err)
                } else {
                    inner.with_exec_ctx(
                    shared,
                    summary,
                    &mut stmt_tx,
                    &mut expire_self_only,
                    |ctx| {
                        if let Some(prog) = machine_write_ref {
                            // (test oracle: C's program for the statement, on the machine)
                            if ctx.runtime.stmt_timestamp_ms.is_none() {
                                ctx.runtime.stmt_timestamp_ms =
                                    Some(ctx.db_set.main_btree().pager().vfs().current_unix_millis());
                            }
                            if step_live_vm {
                                let mut vm = Box::new(vdbe_host::begin_write_vm(
                                    ctx, prog, (params_ref, param_text_encodings), raw_sql_ref,
                                )?);
                                vm.a_counter = prior_write_counters;
                                let step = vdbe_host::step_parked_write(ctx, &mut vm, false, raw_sql_ref);
                                parked_vm = Some(vm);
                                return step.map(|row| engine::QueryOutput {
                                    rows: row.into_iter().collect(),
                                    column_names: Vec::new(),
                                });
                            }
                            return vdbe_host::run_write(
                                ctx, prog, (params_ref, param_text_encodings), raw_sql_ref,
                                vm_steps.as_mut(),
                            );
                        }
                        if let Some(cookie) = legacy_view_cookie {
                            // Use the snapshot that normal view materialization will read.
                            ctx.ensure_read_db(DatabaseId::MAIN, true)?;
                            if slot_cookies_changed_slice(std::slice::from_ref(cookie), ctx.db_set)
                            {
                                legacy_view_schema_changed = true;
                                return Err(SqliteError::new(
                                    ErrorCode::Schema,
                                    "database schema has changed",
                                ));
                            }
                        }
                        engine::apply_stmt_journal_policy(ctx, stmt_ref);
                        engine::check_autoinc_sequence_tables(ctx)?;
                        if let Some(sp_slot) = ctx.stmt_tx.stmt_sp_slot
                            && ctx.db_set.vtab_registry().has_any_in_tx()
                        {
                            engine::vtab_savepoint_before_stmt(ctx, sp_slot)?;
                        }
                        if let (Some(prog), Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_)) =
                            (compiled_prog_ref, stmt_ref)
                            && let Some(out) = engine::try_execute_compiled_insert(
                                ctx,
                                prog,
                                write_scratch,
                                params_ref,
                            )?
                        {
                            return Ok(out);
                        }
                        if ctx.runtime.stmt_timestamp_ms.is_none() {
                            ctx.runtime.stmt_timestamp_ms =
                                Some(ctx.db_set.main_btree().pager().vfs().current_unix_millis());
                        }
                        crate::vtab::ensure_stmt_vtabs_connected(ctx, stmt_ref)?;
                        engine::vtab_begin_for_dml(ctx, stmt_ref)?;
                        ctx.stmt_tx.defer_returning_changes = returning;
                        if returning
                            && let Stmt::Update(update) = stmt_ref
                            && update.from.is_none()
                            && update.assignments.iter().any(|assignment| {
                                !assignment.row_value && matches!(assignment.expr, Expr::Case { .. })
                            })
                        {
                            ctx.stmt_tx.update_case_visits = Some(HashMap::new());
                        }
                        let result = execute_write_body(ctx, stmt_ref, params_ref);
                        engine_interrupted = (returning || is_create_index)
                            && result.as_ref().is_err_and(|error| error.code == ErrorCode::Interrupt);
                        result
                    },
                )
                };
                if let Some(restored) = saved_returning_progress {
                    inner.progress = restored;
                }
                inner.runtime.stmt_timestamp_ms = prev_ts;
                self.engine_sort_operations =
                    self.engine_sort_operations.wrapping_add(stmt_tx.sort_operations);

                let mut exec_res = exec_res;
                if machine_write_ref.is_none()
                    && returning
                    && !engine_interrupted
                    && let Some(ref mut tracker) = engine_returning_tracker
                {
                    let n_rows = exec_res.as_ref().map_or(0, |o| o.rows.len());
                    let aborted = exec_res.is_err();
                    let step0_ops = vdbe_host::estimate_engine_returning_step0(
                        inner,
                        &self.raw_sql,
                        n_rows,
                        returning_cols,
                        aborted,
                        &stmt_tx,
                    );
                    let rem_ops = step0_ops.saturating_sub(4);
                    if aborted {
                        let _ = tracker.advance(&mut inner.progress, rem_ops, false);
                    } else if n_rows > 0 {
                        if let Err(int_err) = tracker.advance(&mut inner.progress, rem_ops, true) {
                            engine_interrupted = true;
                            exec_res = Err(int_err);
                        }
                    } else {
                        if let Err(int_err) = tracker
                            .advance(&mut inner.progress, rem_ops.saturating_sub(1), true)
                            .and_then(|()| tracker.advance(&mut inner.progress, 1, false))
                        {
                            engine_interrupted = true;
                            exec_res = Err(int_err);
                        }
                    }
                }

                if self.c_prepared_default_cache.is_some() || self.c_prepared_auto_vacuum.is_some() { self.expired = true; }
                let mut touched_write_instances =
                    mask_to_instances(&inner.db_set, stmt_tx.touched_write_mask);
                merge_instances(&mut touched_write_instances, &initial_insts);
                let started_read_instances =
                    mask_to_instances(&inner.db_set, stmt_tx.started_read_mask);
                if legacy_view_schema_changed && let Err(error) = &exec_res {
                    // No trigger or statement journal started. Preserve prior DML changes.
                    let cleanup = inner.finish_activity(
                        hid,
                        ActivityFinish::ReadAborted {
                            lease_cursors: Vec::new(),
                            read_instances: started_read_instances,
                        },
                        shared,
                    );
                    self.expired = true;
                    let error = cleanup.err().unwrap_or_else(|| error.clone());
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(error.clone()),
                    };
                    if error.code == ErrorCode::Schema {
                        inner.c_connection_diagnostic_code = ErrorCode::Error;
                        return Err(inner.legacy_c_step_error());
                    }
                    return Err(error);
                }
                let mut read_insts = mask_to_instances(&inner.db_set, stmt_tx.read_db_mask);
                merge_instances(&mut read_insts, &touched_write_instances);
                inner
                    .activity
                    .update_instances(hid, &read_insts, &touched_write_instances);
                if !inner.is_autocommit()
                    && (!touched_write_instances.is_empty()
                        || !read_insts.is_empty()
                        || inner.db_set.any_in_transaction())
                {
                    inner.in_user_btree_tx = true;
                }

                // (C generated this statement's code without a statement journal: see
                // `engine::apply_stmt_journal_policy`.)
                let stmt_sp_slot = if stmt_tx.no_stmt_journal {
                    Some(ELIDED_STMT_SP)
                } else {
                    stmt_sp_slot
                };
                let abort_snapshot = WriteAbortSnapshot {
                    stmt_sp_slot,
                    touched_write_instances,
                    started_read_instances,
                    fk_before,
                    rt_before,
                    is_dml,
                    mutation_len_before,
                    schemas_before,
                    schema_gen_before,
                    v1_expire_gen_before,
                    schema_changed_before,
                };

                match exec_res {
                    Ok(out) => {
                        if !out.column_names.is_empty() {
                            self.column_names = out.column_names;
                        }
                        if stmt_tx.temp_ddl_expired {
                            self.compiled_c_expire_seq = inner.db_set.c_expire_seq();
                        }
                        if stmt_tx.advisory_expired_all {
                            inner.advisory_expire_generation += 1;
                        }
                        if self.compiled_schema_generation != inner.schema_generation
                            || self.compiled_v1_expire_generation != inner.v1_expire_generation
                        {
                            self.compiled_schema_generation = inner.schema_generation;
                            self.compiled_v1_expire_generation = inner.v1_expire_generation;
                            self.compiled_slot_cookies = inner.snapshot_slot_cookies();
                            self.compiled_late_drop_gens = inner.snapshot_late_drop_gens();
                        }

                        if let Some(mut vm) = parked_vm {
                            let mut rows = out.rows.into_iter();
                            if let Some(row) = rows.next() {
                                debug_assert!(rows.next().is_none());
                                debug_assert_eq!(stmt_tx.exec_depth, 1);
                                debug_assert!(stmt_tx.subprogram_stack.is_empty());
                                self.lifecycle = StatementLifecycle::Running(
                                    RunningExec::ParkedReturningWrite(Box::new(ParkedReturningWrite {
                                        vm,
                                        function_generation: stmt_tx.prepared_function_generation,
                                        statement_savepoint: stmt_tx.stmt_sp_slot,
                                        abort_snapshot,
                                    })),
                                );
                                return Ok(StepResult::Row(Row::new(row)));
                            }
                            let completion = inner.finish_activity(
                                hid,
                                ActivityFinish::WriteCompleted {
                                    abort_snapshot,
                                    pending_changes: stmt_tx.pending_changes.take(),
                                },
                                shared,
                            );
                            return self.complete_parked_returning(inner, shared, &mut vm, completion);
                        }
                        if let Some(steps) = &vm_steps {
                            debug_assert_eq!(steps.rows.len(), out.rows.len());
                        }
                        let mut iter = out.rows.into_iter();
                        if let Some(first_row) = iter.next() {
                            // Keep write lease & transaction open while paused at `StepResult::Row`!
                            if let Some(ref tracker) = engine_returning_tracker {
                                self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP] =
                                    tracker.total_counter();
                            } else {
                                let delta = vm_steps.as_mut().map_or(0, vdbe_host::ReturningVmSteps::next_row);
                                let step_cnt = &mut self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                                *step_cnt = step_cnt.wrapping_add(delta);
                            }
                            self.lifecycle =
                                StatementLifecycle::Running(RunningExec::ReturningWrite {
                                    rows: iter,
                                    vm_steps,
                                    engine_tracker: engine_returning_tracker,
                                    n_cols: returning_cols,
                                    abort_snapshot,
                                    pending_changes: stmt_tx.pending_changes.take(),
                                });
                            Ok(StepResult::Row(Row::new(first_row)))
                        } else {
                            let mut active_tracker =
                                stmt_tx.engine_vm_tracker.take().or(engine_returning_tracker);
                            if let Some(ref tracker) = active_tracker {
                                self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP] =
                                    tracker.total_counter();
                            } else {
                                let terminal = vm_steps.as_ref().map_or(0, |steps| steps.terminal);
                                let step_cnt = &mut self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                                *step_cnt = step_cnt.wrapping_add(terminal);
                            }
                            let completion = inner.finish_activity(
                                hid,
                                ActivityFinish::WriteCompleted {
                                    abort_snapshot,
                                    pending_changes: None,
                                },
                                shared,
                            );
                            if let Some(ref mut tracker) = active_tracker {
                                let progress_tail = tracker.finish_return(&mut inner.progress);
                                self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP] =
                                    tracker.total_counter();
                                let interrupted = progress_tail
                                    .as_ref()
                                    .is_err_and(|e| e.code == ErrorCode::Interrupt);
                                let combined = progress_tail.and(completion);
                                return self.complete_parked_returning_step(
                                    inner, shared, combined, interrupted,
                                );
                            }
                            match completion {
                                Ok(()) => {
                                    self.lifecycle =
                                        StatementLifecycle::Halted { last_error: None };
                                    Ok(StepResult::Done)
                                }
                                Err(e) => {
                                    self.lifecycle = StatementLifecycle::Halted {
                                        last_error: Some(e.clone()),
                                    };
                                    Err(e)
                                }
                            }
                        }
                    }
                    Err(mut err) => {
                        let nested_error = stmt_tx.add_column_virtual_type_error.take();
                        if nested_error.is_some() && !self.c_nested_extended_codes {
                            // pragmaVtabNext returns sqlite3_finalize's masked code.
                            err.extended_code = err.code as i32;
                        }
                        let mut active_tracker =
                            stmt_tx.engine_vm_tracker.take().or(engine_returning_tracker);
                        let mut vm_interrupted = vm_steps.as_ref().is_some_and(|steps| steps.interrupted)
                            || active_tracker.as_ref().is_some_and(|t| t.interrupted)
                            || (parked_vm.is_some() && err.code == ErrorCode::Interrupt);
                        if let Some(ref tracker) = active_tracker {
                            self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP] =
                                tracker.total_counter();
                        } else {
                            let executed = vm_steps.map_or(0, |steps| {
                                steps.rows.into_iter().fold(steps.terminal, u32::wrapping_add)
                            });
                            let step_cnt = &mut self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                            *step_cnt = step_cnt.wrapping_add(executed);
                        }
                        let had_stmt_sp = abort_snapshot.stmt_sp_slot.is_some();
                        let mut final_err =
                            inner.abort_write_statement(hid, &err, abort_snapshot, shared);
                        if let Some((inst_id, db_idx, table_name, col_name, post_drop_sql)) =
                            stmt_tx.late_drop_failed.take()
                            && had_stmt_sp
                            && final_err.conflict_effect == ConflictResolutionEffect::Abort
                        {
                            // Keep unrelated databases unaffected; scope cookie-ahead + generation
                            // strictly to `db_idx` (`vdbeCloseStatement` rollback).
                            inner.schema_generation = schema_gen_before;
                            inner.v1_expire_generation = v1_expire_gen_before;
                            inner.db_set.set_late_drop_cookie_ahead(
                                db_set::LateDropCookieAhead {
                                    inst_id,
                                    db_idx,
                                    table_name,
                                    col_name,
                                    post_drop_sql,
                                },
                            );
                        }
                        if let Some(ref mut tracker) = active_tracker
                            && err.code != ErrorCode::Interrupt
                            && let Err(int_err) = tracker.finish_return(&mut inner.progress)
                        {
                            vm_interrupted = int_err.code == ErrorCode::Interrupt;
                            final_err = SqliteError::new(int_err.code, &final_err.message);
                            self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP] =
                                tracker.total_counter();
                        }
                        if let Some(mut vm) = parked_vm {
                            if err.code != ErrorCode::Interrupt
                                && !vm.not_halted
                                && let Err(int_err) = vdbe_host::complete_parked_write_progress(inner, &mut vm)
                            {
                                vm_interrupted = int_err.code == ErrorCode::Interrupt;
                                stmt_tx.fk_check_before_result = false;
                                final_err = SqliteError::new(int_err.code, &final_err.message);
                            }
                            self.write_vm_counters = vm.a_counter;
                        }
                        let retained = if self.mode == PrepareMode::V1
                            && stmt_tx.fk_check_before_result
                            && final_err.extended_code == extended::SQLITE_CONSTRAINT_FOREIGNKEY
                        {
                            // OP_FkCheck turns the V1 immediate check's status into
                            // SQLITE_ERROR before the VM stores it for reset/finalize.
                            SqliteError::new(ErrorCode::Error, &final_err.message)
                        } else {
                            final_err.clone()
                        };
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(retained),
                        };
                        if self.mode == PrepareMode::V1
                            && final_err == err
                            && let Some(nested_error) = nested_error
                        {
                            // The legacy step preserves the nested connection message.
                            // Reset/finalize later expose the outer VM's generic constraint.
                            inner.transfer_c_read_error(Some(&nested_error));
                            inner.c_connection_diagnostic_code = ErrorCode::Error;
                            self.c_nested_write_diagnostic = true;
                        }
                        if self.mode == PrepareMode::V1
                            && (vm_interrupted || engine_interrupted)
                            && final_err.code == ErrorCode::Interrupt
                            && inner.uses_default_interrupt_flag(shared)
                        {
                            // sqlite3Step returns SQLITE_ERROR for V1 while sqlite3_reset
                            // and sqlite3_finalize use the interruption retained above.
                            self.c_v1_write_exec_diagnostic = true;
                            inner.c_connection_diagnostic_code = ErrorCode::Error;
                            return Err(inner.legacy_c_step_error().with_conflict_effect(final_err.conflict_effect));
                        }
                        if self.mode == PrepareMode::V1
                            && let Some(offset) = stmt_tx.legacy_schema_reparse_offset
                            && final_err == err
                        {
                            // V1 step keeps the nested parser's connection offset.
                            // Reset/finalize transfer the outer statement error.
                            inner.c_error_byte_offset = i32::try_from(offset).unwrap_or(-1);
                            return Err(final_err.with_offset(offset));
                        }
                        Err(final_err)
                    }
                }
            }
        }
    }

    fn complete_parked_returning(
        &mut self,
        inner: &mut ConnectionInner,
        shared: &ConnectionShared,
        vm: &mut sqliters_vdbe::vdbe::Vdbe,
        completion: Result<()>,
    ) -> Result<StepResult> {
        let progress = vdbe_host::complete_parked_write_progress(inner, vm);
        let interrupted = progress.as_ref().is_err_and(|error| error.code == ErrorCode::Interrupt);
        self.write_vm_counters = vm.a_counter;
        let result = progress.and(completion);
        self.complete_parked_returning_step(inner, shared, result, interrupted)
    }

    fn complete_parked_returning_step(
        &mut self,
        inner: &mut ConnectionInner,
        shared: &ConnectionShared,
        result: Result<()>,
        interrupted: bool,
    ) -> Result<StepResult> {
        self.lifecycle = StatementLifecycle::Halted {
            last_error: result.as_ref().err().cloned(),
        };
        if interrupted && self.mode == PrepareMode::V1 && inner.uses_default_interrupt_flag(shared)
            && let Err(error) = &result && error.code == ErrorCode::Interrupt
        {
            self.c_v1_write_exec_diagnostic = true;
            inner.c_connection_diagnostic_code = ErrorCode::Error;
            return Err(inner.legacy_c_step_error().with_conflict_effect(error.conflict_effect));
        }
        result.map(|()| StepResult::Done)
    }

    fn advance_parked_returning(
        &mut self,
        hid: HandleId,
        shared: &ConnectionShared,
        inner: &mut ConnectionInner,
        mut state: Box<ParkedReturningWrite>,
    ) -> Result<StepResult> {
        let summary = inner.activity.summary_excluding(hid, &inner.db_set);
        let prev_timestamp = inner.runtime.stmt_timestamp_ms;
        if prev_timestamp.is_none() {
            inner.runtime.stmt_timestamp_ms =
                Some(inner.db_set.main_btree().pager().vfs().current_unix_millis());
        }
        let mut stmt_tx = state.returning_tail_tracker();
        let mut expire_self_only = false;
        let step = inner.with_exec_ctx(shared, summary, &mut stmt_tx, &mut expire_self_only, |ctx| {
            vdbe_host::step_parked_write(ctx, &mut state.vm, true, &self.raw_sql)
        });
        inner.runtime.stmt_timestamp_ms = prev_timestamp;
        match step {
            Ok(Some(row)) => {
                self.lifecycle = StatementLifecycle::Running(RunningExec::ParkedReturningWrite(state));
                Ok(StepResult::Row(Row::new(row)))
            }
            Ok(None) => {
                let completion = inner.finish_activity(
                    hid,
                    ActivityFinish::WriteCompleted {
                        abort_snapshot: state.abort_snapshot,
                        pending_changes: stmt_tx.pending_changes.take(),
                    },
                    shared,
                );
                self.complete_parked_returning(inner, shared, &mut state.vm, completion)
            }
            Err(error) => {
                let mut interrupted = error.code == ErrorCode::Interrupt;
                let mut final_err = inner.abort_write_statement(hid, &error, state.abort_snapshot, shared);
                if !interrupted
                    && !state.vm.not_halted
                    && let Err(int_err) = vdbe_host::complete_parked_write_progress(inner, &mut state.vm)
                {
                    interrupted = int_err.code == ErrorCode::Interrupt;
                    final_err = SqliteError::new(int_err.code, &final_err.message);
                }
                self.write_vm_counters = state.vm.a_counter;
                self.complete_parked_returning_step(inner, shared, Err(final_err), interrupted)
            }
        }
    }

    fn advance_running_in_session(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<StepResult> {
        let StatementLifecycle::Running(ref mut running) = self.lifecycle else {
            unreachable!("advance_running_in_session requires Running state");
        };

        match running {
            RunningExec::PointSelectRowYielded { read_instances } => {
                let read_instances = std::mem::take(read_instances);
                let fin_res = inner.finish_point_read(hid, read_instances, shared);
                self.lifecycle = StatementLifecycle::Halted {
                    last_error: fin_res.as_ref().err().cloned(),
                };
                fin_res?;
                Ok(StepResult::Done)
            }
            RunningExec::Vdbe { vm, scan_vm, read_instances, function_generation } => {
                // `db->nChange`, `db->nTotalChange` and `db->lastRowid` belong to the
                // connection: statements that ran since this one last returned a row have
                // moved them, and this statement goes on from their values.
                vm.runtime_ctx.last_insert_rowid = inner.runtime.last_insert_rowid;
                vm.runtime_ctx.last_changes = inner.runtime.last_changes;
                vm.runtime_ctx.total_changes = inner.runtime.total_changes;
                vm.runtime_ctx.nested_changes = inner.runtime.nested_changes;
                vm.runtime_ctx.length_limit = inner.runtime.length_limit;
                let mut scan_events = sqliters_vdbe::ReadScanEvents::default();
                let step_res = {
                    let encoding = inner.effective_encoding();
                    let rt_snapshot = vm.runtime_ctx;
                    let prepared_functions = inner.functions.function_registry_at(*function_generation);
                    #[cfg(feature = "test-diagnostics")]
                    let scoped_step = self.compiled_vdbe.as_ref().filter(|program| {
                        use sqliters_vdbe::{Opcode, P4};
                        let functions = prepared_functions.as_ref().unwrap_or(&inner.functions);
                        program.read_only
                            && program.num_cursors == 0
                            && program.referenced_db_mask() == 0
                            && !program.uses_step_clock(inner.db_set.main_btree().pager().db_kind())
                            && (encoding == TextEncoding::Utf8
                                || !program.ops.iter().any(|op| op.opcode == Opcode::Cast))
                            && program.ops.iter().any(|op| {
                                matches!(&op.p4, P4::Func { name, argc }
                                    if functions.has_scoped_scalar(name, *argc))
                            })
                    }).map(|_| {
                        // This program never holds a B-tree borrow. The normal
                        // active statement lease stays registered while SQL runs.
                        let functions = prepared_functions.as_ref().unwrap_or(&inner.functions).clone();
                        let mut services = execution_context::ScopedReadServices {
                            shared, inner, functions, runtime: rt_snapshot,
                        };
                        let result = vm.step_observing_scan(
                            &mut execution_context::TablelessStorage, &mut services,
                            scan_vm.as_ref().map(|_| &mut scan_events),
                        );
                        services.refresh_changes();
                        vm.runtime_ctx.last_insert_rowid = services.runtime.last_insert_rowid;
                        vm.runtime_ctx.last_changes = services.runtime.last_changes;
                        vm.runtime_ctx.total_changes = services.runtime.total_changes;
                        vm.runtime_ctx.nested_changes = services.runtime.nested_changes;
                        result
                    });
                    #[cfg(not(feature = "test-diagnostics"))]
                    let scoped_step = None;
                    if let Some(result) = scoped_step {
                        result
                    } else {
                        let mut services = ExecutionContext {
                            interrupt_flag: &inner.active_interrupt_flag,
                            runtime: &rt_snapshot,
                            encoding,
                            functions: prepared_functions.as_ref().unwrap_or(&inner.functions),
                            collations: &inner.collations,
                            progress: &mut inner.progress,
                            strict_subtype: inner.strict_subtype,
                        };
                        vm.step_observing_scan(
                            &mut inner.db_set, &mut services, scan_vm.as_ref().map(|_| &mut scan_events),
                        )
                    }
                };
                if let Some(scan_vm) = scan_vm {
                    scan_vm.record(scan_events);
                    match &step_res {
                        Ok(VmStep::Row(_)) => scan_vm.emitted(),
                        Ok(VmStep::Done) => scan_vm.halted(),
                        Err(_) => {}
                    }
                    let counter = &mut self.write_vm_counters[
                        sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP
                    ];
                    *counter = counter.wrapping_add(scan_vm.take());
                }
                match step_res {
                    Ok(VmStep::Row(vals)) => {
                        let rt_changed = inner.runtime.last_insert_rowid
                            != vm.runtime_ctx.last_insert_rowid
                            || inner.runtime.last_changes != vm.runtime_ctx.last_changes
                            || inner.runtime.total_changes != vm.runtime_ctx.total_changes;
                        inner.runtime = vm.runtime_ctx;
                        inner.runtime.stmt_timestamp_ms = None;
                        if rt_changed {
                            inner.publish(shared);
                        }
                        Ok(StepResult::Row(Row::new(vals)))
                    }
                    Ok(VmStep::Done) => {
                        vm.close_cursors(&mut inner.db_set);
                        let r_insts = std::mem::take(read_instances);
                        let rt_changed = inner.runtime.last_insert_rowid
                            != vm.runtime_ctx.last_insert_rowid
                            || inner.runtime.last_changes != vm.runtime_ctx.last_changes
                            || inner.runtime.total_changes != vm.runtime_ctx.total_changes;
                        inner.runtime = vm.runtime_ctx;
                        inner.runtime.stmt_timestamp_ms = None;
                        if rt_changed {
                            inner.publish(shared);
                        }
                        let fin_res = inner.finish_activity(
                            hid,
                            ActivityFinish::ReadDone {
                                lease_cursors: Vec::new(),
                                read_instances: r_insts,
                            },
                            shared,
                        );
                        let prev = std::mem::replace(
                            &mut self.lifecycle,
                            StatementLifecycle::Halted {
                                last_error: fin_res.as_ref().err().cloned(),
                            },
                        );
                        if let StatementLifecycle::Running(RunningExec::Vdbe { vm, .. }) = prev {
                            self.cached_read_vm = Some(vm);
                        }
                        fin_res?;
                        Ok(StepResult::Done)
                    }
                    Err(e) => {
                        vm.close_cursors(&mut inner.db_set);
                        let r_insts = std::mem::take(read_instances);
                        inner.runtime.stmt_timestamp_ms = None;
                        let _ = inner.finish_activity(
                            hid,
                            ActivityFinish::ReadAborted {
                                lease_cursors: Vec::new(),
                                read_instances: r_insts,
                            },
                            shared,
                        );
                        let prev = std::mem::replace(
                            &mut self.lifecycle,
                            StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            },
                        );
                        if let StatementLifecycle::Running(RunningExec::Vdbe { vm, .. }) = prev {
                            self.cached_read_vm = Some(vm);
                        }
                        Err(e)
                    }
                }
            }

            RunningExec::Machine { .. } => self.machine_advance(hid, shared, inner),

            RunningExec::EngineRows { rows, lease_cursors, read_instances, stmt_timestamp_ms } => {
                let stepped = inner.check_any_interrupted().and_then(|()| {
                    let summary = inner.activity.summary_excluding(hid, &inner.db_set);
                    let prev_ts = inner.runtime.stmt_timestamp_ms;
                    inner.runtime.stmt_timestamp_ms = *stmt_timestamp_ms;
                    let mut expire_self_only = false;
                    let mut stmt_tx = StmtTxTracker {
                        prepared_function_generation: Some(self.compiled_function_generation),
                        prepared_ignore_checks: Some(self.compiled_ignore_checks),
                            exec_depth: 1,
                        ..StmtTxTracker::default()
                    };
                    let result = inner.with_exec_ctx_and_bindings(
                        shared,
                        summary,
                        &mut stmt_tx,
                        &mut expire_self_only,
                        Some(engine::ReadBindings {
                            values: &self.params,
                            text_encodings: &self.param_text_encodings,
                        }),
                        |ctx| {
                            let result = rows.step(ctx);
                            engine::note_corrupt_in_transaction(ctx, &result);
                            result
                        },
                    );
                    inner.runtime.stmt_timestamp_ms = prev_ts;
                    let extra_read = mask_to_instances(&inner.db_set, stmt_tx.read_db_mask);
                    merge_instances(read_instances, &extra_read);
                    inner.activity.update_instances(hid, read_instances, &[]);
                    result
                });
                let counter = &mut self.write_vm_counters[
                    sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP
                ];
                *counter = counter.wrapping_add(rows.take_vm_steps());
                let error = match stepped {
                    Ok(Some(values)) => return Ok(StepResult::Row(Row::new(values))),
                    Ok(None) => None,
                    Err(error) => Some(error),
                };
                let lease_cursors = std::mem::take(lease_cursors);
                let read_instances = std::mem::take(read_instances);
                let finish = if error.is_none() {
                    ActivityFinish::ReadDone { lease_cursors, read_instances }
                } else {
                    ActivityFinish::ReadAborted { lease_cursors, read_instances }
                };
                // Drop staged rows or release the virtual cursor before ending read activity.
                self.lifecycle = StatementLifecycle::Halted { last_error: error.clone() };
                let cleanup = inner.finish_activity(hid, finish, shared);
                if let Some(error) = error {
                    return Err(error);
                }
                if let Err(error) = cleanup {
                    self.lifecycle = StatementLifecycle::Halted { last_error: Some(error.clone()) };
                    return Err(error);
                }
                Ok(StepResult::Done)
            }

            RunningExec::MaterializedRead {
                rows,
                vm_steps,
                lease_cursors,
                read_instances,
            } => {
                if let Err(e) = inner.check_any_interrupted() {
                    let cursors = std::mem::take(lease_cursors);
                    let r_insts = std::mem::take(read_instances);
                    let _ = inner.finish_activity(
                        hid,
                        ActivityFinish::ReadAborted {
                            lease_cursors: cursors,
                            read_instances: r_insts,
                        },
                        shared,
                    );
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(e.clone()),
                    };
                    return Err(e);
                }

                for &(inst, cid) in lease_cursors.iter() {
                    let Some(slot) = inner.db_set.slot_by_instance_mut(inst) else {
                        continue;
                    };
                    let Some(ref mut bt) = slot.btree else {
                        continue;
                    };
                    if let Some(&BtreeCursorState::Fault(code)) = bt.cursor_state(cid) {
                        // A fully fed C sorter advances without using this tripped Btree cursor.
                        if code == extended::SQLITE_ABORT_ROLLBACK
                            && self.c_sorter_owns_rows && self.deferred_error.is_none()
                        {
                            continue;
                        }
                        let msg = if code == extended::SQLITE_ABORT_ROLLBACK {
                            "abort due to ROLLBACK"
                        } else {
                            ErrorCode::from_raw_primary(code).as_str()
                        };
                        let err = SqliteError::with_extended(code, msg);
                        let cursors = std::mem::take(lease_cursors);
                        let r_insts = std::mem::take(read_instances);
                        let _ = inner.finish_activity(
                            hid,
                            ActivityFinish::ReadAborted {
                                lease_cursors: cursors,
                                read_instances: r_insts,
                            },
                            shared,
                        );
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(err.clone()),
                        };
                        return Err(err);
                    }
                    if let Err(e) = bt.restore_cursor_position(cid) {
                        let cursors = std::mem::take(lease_cursors);
                        let r_insts = std::mem::take(read_instances);
                        let _ = inner.finish_activity(
                            hid,
                            ActivityFinish::ReadAborted {
                                lease_cursors: cursors,
                                read_instances: r_insts,
                            },
                            shared,
                        );
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                }

                if let Some(ops) = vm_steps.as_mut().and_then(Iterator::next) {
                    let counter = &mut self.write_vm_counters[
                        sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP
                    ];
                    *counter = counter.wrapping_add(ops);
                }
                if let Some(vals) = rows.next() {
                    Ok(StepResult::Row(Row::new(vals)))
                } else if let Some(e) = self.deferred_error.take() {
                    let cursors = std::mem::take(lease_cursors);
                    let r_insts = std::mem::take(read_instances);
                    let _ = inner.finish_activity(
                        hid,
                        ActivityFinish::ReadAborted {
                            lease_cursors: cursors,
                            read_instances: r_insts,
                        },
                        shared,
                    );
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(e.clone()),
                    };
                    Err(e)
                } else {
                    let cursors = std::mem::take(lease_cursors);
                    let r_insts = std::mem::take(read_instances);
                    let fin_res = inner.finish_activity(
                        hid,
                        ActivityFinish::ReadDone {
                            lease_cursors: cursors,
                            read_instances: r_insts,
                        },
                        shared,
                    );
                    if let Err(e) = fin_res {
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                    self.lifecycle = StatementLifecycle::Halted { last_error: None };
                    Ok(StepResult::Done)
                }
            }

            RunningExec::FastSingleTextArena {
                arena,
                spans,
                pos,
                lease_cursors,
                read_instances,
            } => {
                if let Err(e) = inner.check_any_interrupted() {
                    std::mem::take(arena);
                    std::mem::take(spans);
                    let cursors = std::mem::take(lease_cursors);
                    let r_insts = std::mem::take(read_instances);
                    let _ = inner.finish_activity(
                        hid,
                        ActivityFinish::ReadAborted {
                            lease_cursors: cursors,
                            read_instances: r_insts,
                        },
                        shared,
                    );
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(e.clone()),
                    };
                    return Err(e);
                }

                for &(inst, cid) in lease_cursors.iter() {
                    let Some(slot) = inner.db_set.slot_by_instance_mut(inst) else {
                        continue;
                    };
                    let Some(ref mut bt) = slot.btree else {
                        continue;
                    };
                    if let Some(&BtreeCursorState::Fault(code)) = bt.cursor_state(cid) {
                        let msg = if code == extended::SQLITE_ABORT_ROLLBACK {
                            "abort due to ROLLBACK"
                        } else {
                            ErrorCode::from_raw_primary(code).as_str()
                        };
                        let err = SqliteError::with_extended(code, msg);
                        std::mem::take(arena);
                        std::mem::take(spans);
                        let cursors = std::mem::take(lease_cursors);
                        let r_insts = std::mem::take(read_instances);
                        let _ = inner.finish_activity(
                            hid,
                            ActivityFinish::ReadAborted {
                                lease_cursors: cursors,
                                read_instances: r_insts,
                            },
                            shared,
                        );
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(err.clone()),
                        };
                        return Err(err);
                    }
                    if let Err(e) = bt.restore_cursor_position(cid) {
                        std::mem::take(arena);
                        std::mem::take(spans);
                        let cursors = std::mem::take(lease_cursors);
                        let r_insts = std::mem::take(read_instances);
                        let _ = inner.finish_activity(
                            hid,
                            ActivityFinish::ReadAborted {
                                lease_cursors: cursors,
                                read_instances: r_insts,
                            },
                            shared,
                        );
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                }

                if *pos < spans.len() {
                    let (off, len) = spans[*pos];
                    *pos += 1;
                    let val = if len == u32::MAX {
                        Value::Null
                    } else {
                        Value::Text(arena[off as usize..(off + len) as usize].to_owned())
                    };
                    Ok(StepResult::Row(Row::new(vec![val])))
                } else {
                    std::mem::take(arena);
                    std::mem::take(spans);
                    let cursors = std::mem::take(lease_cursors);
                    let r_insts = std::mem::take(read_instances);
                    let fin_res = inner.finish_activity(
                        hid,
                        ActivityFinish::ReadDone {
                            lease_cursors: cursors,
                            read_instances: r_insts,
                        },
                        shared,
                    );
                    if let Err(e) = fin_res {
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                    self.lifecycle = StatementLifecycle::Halted { last_error: None };
                    Ok(StepResult::Done)
                }
            }

            RunningExec::MaterializedNoLock { rows, explain } => {
                // sqlite3VdbeList: "if( AtomicLoad(&db->u1.isInterrupted) ){ p->rc =
                // SQLITE_INTERRUPT; rc = SQLITE_ERROR; sqlite3VdbeError(p, ...); }"
                if let Some(prog) = explain.clone()
                    && let Err(e) = inner.check_any_interrupted()
                {
                    let _ = inner.finish_explain(hid, &prog, shared);
                    self.lifecycle = StatementLifecycle::Halted { last_error: Some(e.clone()) };
                    return Err(e);
                }
                if let Some(vals) = rows.next() {
                    Ok(StepResult::Row(Row::new(vals)))
                } else if explain.is_some() {
                    // sqlite3VdbeNextOpcode returns DONE without sqlite3VdbeHalt.
                    Ok(StepResult::Done)
                } else {
                    let _ = inner.finish_activity(hid, ActivityFinish::NoLock, shared);
                    inner.maybe_run_wal_autocheckpoint();
                    self.lifecycle = StatementLifecycle::Halted { last_error: None };
                    Ok(StepResult::Done)
                }
            }

            RunningExec::ReturningWrite {
                rows,
                vm_steps,
                engine_tracker,
                n_cols,
                abort_snapshot,
                pending_changes,
            } => {
                if let Err(e) = inner.check_any_interrupted() {
                    let snap = abort_snapshot.clone();
                    let final_err = inner.abort_write_statement(hid, &e, snap, shared);
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(final_err.clone()),
                    };
                    if self.mode == PrepareMode::V1
                        && final_err.code == ErrorCode::Interrupt
                        && inner.uses_default_interrupt_flag(shared)
                    {
                        self.c_v1_write_exec_diagnostic = true;
                        inner.c_connection_diagnostic_code = ErrorCode::Error;
                        return Err(inner.legacy_c_step_error().with_conflict_effect(final_err.conflict_effect));
                    }
                    return Err(final_err);
                }

                let n_cols_val = *n_cols;
                if let Some(vals) = rows.next() {
                    if let Some(tracker) = engine_tracker.as_mut() {
                        // Sync with any intervening `machine_stmt_status(VM_STEP, true)` reset!
                        let cur_cnt =
                            self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                        if cur_cnt != tracker.total_counter() {
                            *tracker = vdbe_host::EngineVmTracker::new(
                                cur_cnt,
                                inner.progress.interval(),
                            );
                        } else {
                            tracker.begin_next_step_call(inner.progress.interval());
                        }
                        // `OP_Next` (1 op, jump check) + `n_cols` x `OP_Column` + `OP_ResultRow` (`vdbe_return:` check).
                        let step_res = tracker
                            .advance(&mut inner.progress, 1, true)
                            .and_then(|()| {
                                tracker.advance(&mut inner.progress, (n_cols_val as u64) + 1, true)
                            });
                        self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP] =
                            tracker.total_counter();
                        if let Err(int_err) = step_res {
                            let snap = abort_snapshot.clone();
                            let final_err =
                                inner.abort_write_statement(hid, &int_err, snap, shared);
                            return self.complete_parked_returning_step(
                                inner,
                                shared,
                                Err(final_err),
                                true,
                            );
                        }
                    } else {
                        let delta =
                            vm_steps.as_mut().map_or(0, vdbe_host::ReturningVmSteps::next_row);
                        let step_cnt = &mut self.write_vm_counters
                            [sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                        *step_cnt = step_cnt.wrapping_add(delta);
                    }
                    Ok(StepResult::Row(Row::new(vals)))
                } else {
                    if let Some(mut tracker) = engine_tracker.take() {
                        let cur_cnt =
                            self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                        if cur_cnt != tracker.total_counter() {
                            tracker = vdbe_host::EngineVmTracker::new(
                                cur_cnt,
                                inner.progress.interval(),
                            );
                        } else {
                            tracker.begin_next_step_call(inner.progress.interval());
                        }
                        // Step 1: `OP_Next` EOF (1 op, checks interrupt BEFORE commit -> rollback!).
                        if let Err(int_err) = tracker.advance(&mut inner.progress, 1, true) {
                            self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP] =
                                tracker.total_counter();
                            let snap = abort_snapshot.clone();
                            let final_err =
                                inner.abort_write_statement(hid, &int_err, snap, shared);
                            return self.complete_parked_returning_step(
                                inner,
                                shared,
                                Err(final_err),
                                true,
                            );
                        }
                        // Step 2: Commit (`WriteCompleted`)!
                        let snap = abort_snapshot.clone();
                        let completion = inner.finish_activity(
                            hid,
                            ActivityFinish::WriteCompleted {
                                abort_snapshot: snap,
                                pending_changes: pending_changes.take(),
                            },
                            shared,
                        );
                        // Step 3: `OP_Halt` (1 op) + `vdbe_return:` progress check AFTER commit!
                        let progress_tail = tracker
                            .advance(&mut inner.progress, 1, false)
                            .and_then(|()| tracker.finish_return(&mut inner.progress));
                        self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP] =
                            tracker.total_counter();
                        let interrupted = progress_tail
                            .as_ref()
                            .is_err_and(|e| e.code == ErrorCode::Interrupt);
                        let combined = progress_tail.and(completion);
                        return self.complete_parked_returning_step(
                            inner,
                            shared,
                            combined,
                            interrupted,
                        );
                    }
                    let terminal = vm_steps.as_ref().map_or(0, |steps| {
                        debug_assert!(steps.rows.is_empty());
                        steps.terminal
                    });
                    let step_cnt =
                        &mut self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                    *step_cnt = step_cnt.wrapping_add(terminal);
                    let snap = abort_snapshot.clone();
                    match inner.finish_activity(
                        hid,
                        ActivityFinish::WriteCompleted {
                            abort_snapshot: snap,
                            pending_changes: pending_changes.take(),
                        },
                        shared,
                    ) {
                        Ok(()) => {
                            self.lifecycle = StatementLifecycle::Halted { last_error: None };
                            Ok(StepResult::Done)
                        }
                        Err(e) => {
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            Err(e)
                        }
                    }
                }
            }

            RunningExec::ParkedReturningWrite(_) => {
                let StatementLifecycle::Running(RunningExec::ParkedReturningWrite(state)) =
                    std::mem::replace(&mut self.lifecycle, StatementLifecycle::Ready)
                else {
                    unreachable!("matched above");
                };
                self.advance_parked_returning(hid, shared, inner, state)
            }

            RunningExec::IncrementalVacuum {
                db_instance,
                remaining,
                abort_snapshot,
            } => {
                if let Err(e) = inner.check_any_interrupted() {
                    let snap = abort_snapshot.clone();
                    let final_err = inner.abort_write_statement(hid, &e, snap, shared);
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(final_err.clone()),
                    };
                    return Err(final_err);
                }

                if *remaining == 0 {
                    let snap = abort_snapshot.clone();
                    return match inner.finish_activity(
                        hid,
                        ActivityFinish::WriteCompleted {
                            abort_snapshot: snap,
                            pending_changes: None,
                        },
                        shared,
                    ) {
                        Ok(()) => {
                            self.lifecycle = StatementLifecycle::Halted { last_error: None };
                            Ok(StepResult::Done)
                        }
                        Err(e) => {
                            self.lifecycle = StatementLifecycle::Halted {
                                last_error: Some(e.clone()),
                            };
                            Err(e)
                        }
                    };
                }

                *remaining -= 1;
                let step_res = match inner
                    .db_set
                    .slot_by_instance_mut(*db_instance)
                    .and_then(|s| s.btree.as_mut())
                {
                    Some(bt) => bt.incremental_vacuum_step(),
                    None => Ok(false),
                };
                match step_res {
                    Ok(true) => Ok(StepResult::Row(Row::new(Vec::new()))),
                    Ok(false) => {
                        let snap = abort_snapshot.clone();
                        match inner.finish_activity(
                            hid,
                            ActivityFinish::WriteCompleted {
                                abort_snapshot: snap,
                                pending_changes: None,
                            },
                            shared,
                        ) {
                            Ok(()) => {
                                self.lifecycle = StatementLifecycle::Halted { last_error: None };
                                Ok(StepResult::Done)
                            }
                            Err(e) => {
                                self.lifecycle = StatementLifecycle::Halted {
                                    last_error: Some(e.clone()),
                                };
                                Err(e)
                            }
                        }
                    }
                    Err(err) => {
                        let snap = abort_snapshot.clone();
                        let final_err = inner.abort_write_statement(hid, &err, snap, shared);
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(final_err.clone()),
                        };
                        Err(final_err)
                    }
                }
            }

            RunningExec::MachineControl { .. } => {
                let Some(StatementLifecycle::Running(RunningExec::MachineControl { mut vm, .. })) =
                    Some(std::mem::replace(&mut self.lifecycle, StatementLifecycle::Ready))
                else {
                    unreachable!("matched above")
                };
                self.step_machine_control(hid, shared, inner, &mut vm, false)
            }
            RunningExec::PendingCommit {
                release_savepoint,
                last_busy,
            } => {
                let summary = inner.activity.summary_excluding(hid, &inner.db_set);
                let rel_opt = release_savepoint.clone();
                let mut expire_self_only = false;
                let mut stmt_tx = StmtTxTracker::default();
                let res = inner.with_exec_ctx(
                    shared,
                    summary,
                    &mut stmt_tx,
                    &mut expire_self_only,
                    |ctx| match rel_opt {
                        Some(ref sp) => release_savepoint_op(ctx, sp),
                        None => commit_transaction(ctx),
                    },
                );

                match res {
                    Ok(()) => {
                        inner.activity.remove(hid);
                        inner.maybe_run_wal_autocheckpoint();
                        self.lifecycle = StatementLifecycle::Halted { last_error: None };
                        Ok(StepResult::Done)
                    }
                    Err(e) if e.code == ErrorCode::Busy && summary.other_writers == 0 => {
                        *last_busy = e.clone();
                        Err(e)
                    }
                    Err(e) => {
                        inner.activity.remove(hid);
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        Err(e)
                    }
                }
            }
        }
    }

    /// Steps through all remaining rows and collects them into a `Vec<Row>`.
    pub fn collect_rows(&mut self) -> Result<Vec<Row>> {
        let mut rows = Vec::new();
        while let StepResult::Row(r) = self.step()? {
            rows.push(r);
        }
        Ok(rows)
    }
}

fn compute_op_transaction_db_mask(
    artifacts: &CompiledArtifacts,
    usage: Option<&cgen::SelectSchemaUse>,
    c_machine: Option<&sqliters_vdbe::vdbeaux::Program>,
    c_write: Option<&sqliters_vdbe::vdbeaux::Program>,
    db_set: &DatabaseSet,
) -> Option<u32> {
    if !artifacts.requires_schema
        || matches!(
            artifacts.category,
            None | Some(StmtCategory::Control | StmtCategory::NoLockPragma)
        )
    {
        return Some(0);
    }
    if let Some(prog) = c_machine.or(c_write) {
        return Some(prog.btree_mask);
    }
    if let Some(mask) = usage.and_then(|u| u.btree_mask) {
        return Some(mask);
    }
    if let Some(mask) = artifacts.read_db_mask(None) {
        return Some(mask);
    }
    if artifacts.category == Some(StmtCategory::Write)
        && let Some(Stmt::Insert(ins)) = artifacts.stmt.as_ref()
        && ins.ctes.is_empty()
        && ins.returning.is_empty()
        && ins.upsert_clauses.is_empty()
        && matches!(ins.source, sqliters_syntax::InsertSource::Values(_))
        && let Ok(Some((db_id, db_set::ResolvedRelation::Table(tbl)))) =
            db_set.find_relation_in_set(&ins.table)
        && tbl.foreign_keys.is_empty()
        && db_set.triggers_for_relation(db_id, &tbl.name).is_empty()
    {
        return Some(1u32.checked_shl(db_id.index() as u32).unwrap_or(0));
    }
    None
}

#[inline]
fn slot_cookies_changed_masked(
    compiled_slot_cookies: &[(SchemaInstanceId, u32, bool)],
    db_set: &DatabaseSet,
    mask: u32,
) -> bool {
    if mask == 0 {
        return false;
    }
    for &(inst, cookie, had_pages) in compiled_slot_cookies {
        let Some((idx, slot)) = db_set
            .slots()
            .iter()
            .enumerate()
            .find(|(_, s)| s.schema_instance_id == inst && s.btree.is_some())
        else {
            continue;
        };
        if (mask & (1u32.checked_shl(idx as u32).unwrap_or(0))) == 0 {
            continue;
        }
        if slot.schema.schema_cookie != cookie || slot.schema.had_pages != had_pages {
            return true;
        }
    }
    false
}

#[inline]
fn slot_cookies_changed_slice(
    compiled_slot_cookies: &[(SchemaInstanceId, u32, bool)],
    db_set: &DatabaseSet,
) -> bool {
    if let [(inst, cookie, had_pages)] = *compiled_slot_cookies {
        let main_slot = db_set.main_slot();
        if main_slot.schema_instance_id == inst && main_slot.btree.is_some() {
            return main_slot.schema.schema_cookie != cookie
                || main_slot.schema.had_pages != had_pages;
        }
    }
    for &(inst, cookie, had_pages) in compiled_slot_cookies {
        let Some(slot) = db_set
            .slots()
            .iter()
            .find(|s| s.schema_instance_id == inst && s.btree.is_some())
        else {
            return true;
        };
        if slot.schema.schema_cookie != cookie || slot.schema.had_pages != had_pages {
            return true;
        }
    }
    false
}

#[inline(always)]
fn affinity_is_noop_for_insert(aff: TypeAffinity, val: &Value) -> bool {
    match (aff, val) {
        (TypeAffinity::Blob, _) => true,
        (TypeAffinity::Text, Value::Null | Value::Blob(_) | Value::Text(_)) => true,
        (
            TypeAffinity::Numeric | TypeAffinity::Integer,
            Value::Null | Value::Blob(_) | Value::Integer(_),
        ) => true,
        (TypeAffinity::Real, Value::Null | Value::Blob(_)) => true,
        (TypeAffinity::Real, Value::Real(r)) => r.to_bits() != (-0.0_f64).to_bits(),
        _ => false,
    }
}

#[inline(always)]
fn resolve_insert_val_source<'a>(src: &'a InsertValSource, params: &'a [Value]) -> &'a Value {
    match src {
        InsertValSource::Null => &Value::Null,
        InsertValSource::Const(v) => v,
        InsertValSource::Param1Based(p) | InsertValSource::JsonbParam1Based(p) => {
            params.get((*p as usize) - 1).unwrap_or(&Value::Null)
        }
    }
}

#[inline]
fn reclaim_jsonb_scratch(coerced: &mut [Value], scratch_jsonb: &mut Vec<u8>) {
    for v in coerced {
        if let Value::Blob(b) = v
            && b.capacity() > scratch_jsonb.capacity()
        {
            *scratch_jsonb = std::mem::take(b);
        }
    }
}

fn execute_single_row_insert_plan(
    plan: &SingleRowInsertPlan,
    params: &[Value],
    scratch_rec: &mut Vec<u8>,
    scratch_jsonb: &mut Vec<u8>,
    bt: &mut Btree,
) -> Result<i64> {
    if bt.transaction_state() != TransactionState::Write {
        bt.begin_write()?;
    }

    let n_cols = plan.cols.len();
    let mut coerced: [Value; 16] = std::array::from_fn(|_| Value::Null);
    let mut is_coerced = [false; 16];

    // 1. Evaluate any built-in `jsonb(?p)` expressions first (matching VDBE step-2 expression order).
    if plan.has_builtin_jsonb {
        for (i, col) in plan.cols.iter().enumerate() {
            if let InsertValSource::JsonbParam1Based(p) = col.src {
                let raw_arg = params.get((p as usize) - 1).unwrap_or(&Value::Null);
                let mut jb_buf = std::mem::take(scratch_jsonb);
                match sqliters_types::eval_jsonb_value_into(raw_arg, &mut jb_buf) {
                    Ok(true) => {
                        coerced[i] = Value::Blob(jb_buf);
                        is_coerced[i] = true;
                    }
                    Ok(false) => {
                        *scratch_jsonb = jb_buf;
                        coerced[i] = Value::Null;
                        is_coerced[i] = true;
                    }
                    Err(e) => {
                        *scratch_jsonb = jb_buf;
                        reclaim_jsonb_scratch(&mut coerced[..n_cols], scratch_jsonb);
                        return Err(e);
                    }
                }
            }
        }
    }

    let run_res = (|| -> Result<i64> {
        let explicit_rowid = match plan.rowid_src {
            None => None,
            Some(ref src) => {
                let raw_rid = resolve_insert_val_source(src, params);
                if raw_rid.is_null() {
                    None
                } else if let Value::Integer(rid) = *raw_rid {
                    Some(rid)
                } else {
                    match TypeAffinity::Integer.apply(raw_rid.clone()) {
                        Value::Integer(rid) => Some(rid),
                        _ => {
                            return Err(SqliteError::new(ErrorCode::Mismatch, "datatype mismatch"));
                        }
                    }
                }
            }
        };

        for (i, col) in plan.cols.iter().enumerate() {
            if is_coerced[i] {
                if coerced[i].is_null()
                    && let Some(ref msg) = col.notnull_msg
                {
                    return Err(SqliteError::constraint(
                        extended::SQLITE_CONSTRAINT_NOTNULL,
                        msg.clone(),
                    ));
                }
                continue;
            }
            let raw_val = resolve_insert_val_source(&col.src, params);
            if affinity_is_noop_for_insert(col.affinity, raw_val) {
                if raw_val.is_null()
                    && let Some(ref msg) = col.notnull_msg
                {
                    return Err(SqliteError::constraint(
                        extended::SQLITE_CONSTRAINT_NOTNULL,
                        msg.clone(),
                    ));
                }
            } else {
                let v = col.affinity.apply(raw_val.clone());
                if v.is_null()
                    && let Some(ref msg) = col.notnull_msg
                {
                    return Err(SqliteError::constraint(
                        extended::SQLITE_CONSTRAINT_NOTNULL,
                        msg.clone(),
                    ));
                }
                coerced[i] = v;
                is_coerced[i] = true;
            }
        }

        if plan.real_as_int {
            for (i, col) in plan.cols.iter().enumerate() {
                if col.affinity != TypeAffinity::Real {
                    continue;
                }
                let cur = if is_coerced[i] {
                    &coerced[i]
                } else {
                    resolve_insert_val_source(&col.src, params)
                };
                if let Value::Real(r) = cur
                    && let Some(iv) = sqliters_types::real_affinity_storage_int(*r)
                {
                    coerced[i] = Value::Integer(iv);
                    is_coerced[i] = true;
                }
            }
        }

        let mut val_refs: [&Value; 16] = [&Value::Null; 16];
        for (i, col) in plan.cols.iter().enumerate() {
            val_refs[i] = if is_coerced[i] {
                &coerced[i]
            } else {
                resolve_insert_val_source(&col.src, params)
            };
        }

        let (rowid, need_dup_check) = match explicit_rowid {
            Some(rid) => (rid, true),
            None => (bt.next_rowid(plan.root_pgno)?, false),
        };

        let enc = bt.encoding();
        // `sqlite3CompleteInsertion`: the index entries are written before the table row. The
        // rowid uniqueness test therefore comes first when there are indexes (`OP_NotExists`;
        // nothing may be written if it fails: the plan runs without a statement savepoint) and
        // the table insert reuses the leaf it found.
        let probed_leaf = if need_dup_check && !plan.indexes.is_empty() {
            match bt.probe_table_insert_leaf(plan.root_pgno, rowid)? {
                Some(leaf) => Some(leaf),
                None => {
                    return Err(SqliteError::constraint(
                        plan.dup_ext_code,
                        plan.dup_msg.clone(),
                    ));
                }
            }
        } else {
            None
        };

        if !plan.indexes.is_empty() {
            let rid_val = Value::Integer(rowid);
            // `sqlite3GenerateConstraintChecks`: every UNIQUE index is tested before anything
            // is written (`OP_NoConflict` on its write cursor, in `pTab->pIndex` order; a key
            // with a NULL is never in conflict). Nothing of the row exists if one fails.
            if plan.indexes.iter().any(|i| i.unique.is_some()) {
                bt.cc_clear_seek_hints();
                for idx in &plan.indexes {
                    let Some((ext_code, msg)) = idx.unique.as_ref() else {
                        continue;
                    };
                    let mut key_vals: Vec<Value> = Vec::with_capacity(idx.col_slots.len());
                    for &slot in &idx.col_slots {
                        let v = match slot {
                            None => &rid_val,
                            Some(ci) => val_refs[ci],
                        };
                        if v.is_null() {
                            break;
                        }
                        key_vals.push(v.clone());
                    }
                    if key_vals.len() != idx.col_slots.len() {
                        continue;
                    }
                    let n_key = key_vals.len().min(idx.orders.len());
                    let hits =
                        bt.seek_index_no_conflict(idx.root_pgno, &key_vals, &idx.orders[..n_key])?;
                    if !hits.is_empty() {
                        return Err(SqliteError::constraint(*ext_code, msg.clone()));
                    }
                }
            }
            // (`OP_Close` at the end of the statement: the index cursors in the order of the
            // list)
            if plan.indexes.len() >= 2 && !bt.cc_index_order_has(plan.indexes[0].root_pgno) {
                let roots: Vec<Pgno> = plan.indexes.iter().map(|i| i.root_pgno).collect();
                bt.cc_index_order(&roots);
            }
            let mut idx_refs: [&Value; 17] = [&Value::Null; 17];
            for idx in &plan.indexes {
                let k_len = idx.col_slots.len();
                for (k, &slot) in idx.col_slots.iter().enumerate() {
                    idx_refs[k] = match slot {
                        None => &rid_val,
                        Some(ci) => val_refs[ci],
                    };
                }
                idx_refs[k_len] = &rid_val;
                encode_value_refs_record_into(&idx_refs[..=k_len], enc, scratch_rec);
                bt.insert_index(idx.root_pgno, scratch_rec, &idx.orders)?;
            }
        }

        encode_value_refs_record_into(&val_refs[..n_cols], enc, scratch_rec);
        if let Some(leaf) = probed_leaf {
            bt.insert_table_at_leaf(plan.root_pgno, rowid, scratch_rec, leaf)?;
        } else if need_dup_check {
            if !bt.insert_table_unique(plan.root_pgno, rowid, scratch_rec)? {
                return Err(SqliteError::constraint(
                    plan.dup_ext_code,
                    plan.dup_msg.clone(),
                ));
            }
        } else {
            bt.insert_table(plan.root_pgno, rowid, scratch_rec)?;
        }

        Ok(rowid)
    })();

    if plan.has_builtin_jsonb {
        reclaim_jsonb_scratch(&mut coerced[..n_cols], scratch_jsonb);
    }
    run_res
}

/// Result of a direct point `UPDATE` / `DELETE` plan.
enum PointDmlOutcome {
    /// The statement ran to completion: `changes` rows changed, and the VDBE program would have
    /// executed `ticks` instructions.
    Done { changes: u64, ticks: u64 },
    /// Nothing was modified; the VDBE program must run the statement.
    NotHandled,
}

#[cfg(test)]
thread_local! {
    /// Statements completed by a direct point plan on this thread (test instrumentation).
    static POINT_DML_PLAN_RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Columns / key fields a point plan handles (`POINT_DML_MAX_COLS` in the compiler).
const POINT_DML_MAX_FIELDS: usize = 16;

/// Reads the row `rowid` of a point plan: `Ok(Some((leaf_pgno, cell_idx)))` with its record in
/// `row` and its first `n_cols` fields in `spans`, `Ok(None)` when there is no such row, and
/// `Err(())` when the plan has to decline (record on overflow pages, unreadable page, a field
/// the program would read that does not survive `decode -> encode`, or fewer stored fields
/// than columns).
#[allow(clippy::too_many_arguments)]
fn point_dml_read_row(
    bt: &mut Btree,
    root_pgno: Pgno,
    rowid: i64,
    n_cols: usize,
    read_mask: u32,
    parse_record: bool,
    row: &mut Vec<u8>,
    spans: &mut [RawFieldSpan; POINT_DML_MAX_FIELDS],
) -> std::result::Result<Option<(Pgno, usize)>, ()> {
    match bt.seek_table_row_local(root_pgno, rowid, row) {
        Ok(sqliters_btree::TableRowSeek::Missing) => Ok(None),
        Ok(sqliters_btree::TableRowSeek::Local {
            leaf_pgno,
            cell_idx,
        }) => {
            if parse_record
                && !locate_roundtrip_stable_fields(
                    row,
                    bt.encoding(),
                    read_mask,
                    &mut spans[..n_cols],
                )
            {
                return Err(());
            }
            Ok(Some((leaf_pgno, cell_idx)))
        }
        Ok(sqliters_btree::TableRowSeek::Spilled) | Err(_) => Err(()),
    }
}

/// Builds the key record of `idx` for the row `rowid`: stored fields are copied from `row`
/// except the columns overridden by `new_vals` (assigned columns of an `UPDATE`).
fn point_dml_index_key(
    idx: &PointDmlIndex,
    row: &[u8],
    spans: &[RawFieldSpan; POINT_DML_MAX_FIELDS],
    new_vals: Option<&[Option<&Value>; POINT_DML_MAX_FIELDS]>,
    rid_val: &Value,
    enc: TextEncoding,
    out: &mut Vec<u8>,
) {
    let mut parts = [RecordPart::Value(rid_val); POINT_DML_MAX_FIELDS + 1];
    let k_len = idx.col_slots.len();
    for (part, slot) in parts.iter_mut().zip(&idx.col_slots) {
        if let Some(ci) = *slot {
            *part = match new_vals.and_then(|nv| nv[ci]) {
                Some(v) => RecordPart::Value(v),
                None => RecordPart::Raw {
                    serial_type: spans[ci].serial_type,
                    body: &row[spans[ci].start..spans[ci].end],
                },
            };
        }
    }
    encode_record_parts_into(&parts[..=k_len], enc, out);
}

/// Runs `DELETE FROM <tbl> WHERE <rowid> = <param|literal>` directly on the B-tree: the same
/// index and table deletions, with the same key bytes, as the VDBE program compiled for the
/// statement. Declines (`NotHandled`, nothing modified) whenever it cannot prove that.
fn execute_rowid_point_delete_plan(
    plan: &RowidPointDeletePlan,
    params: &[Value],
    row: &mut Vec<u8>,
    rec: &mut Vec<u8>,
    bt: &mut Btree,
) -> Result<PointDmlOutcome> {
    let enc = bt.encoding();
    if enc != TextEncoding::Utf8
        || plan.n_cols > POINT_DML_MAX_FIELDS
        || plan
            .indexes
            .iter()
            .any(|i| i.col_slots.len() >= POINT_DML_MAX_FIELDS)
    {
        return Ok(PointDmlOutcome::NotHandled);
    }
    bt.check_interrupted()?;
    if bt.transaction_state() != TransactionState::Write {
        bt.begin_write()?;
    }
    let Some(rowid) = resolve_insert_val_source(&plan.key, params).to_exact_rowid_i64() else {
        return Ok(PointDmlOutcome::Done {
            changes: 0,
            ticks: plan.ticks_miss,
        });
    };
    let mut spans = [RawFieldSpan::default(); POINT_DML_MAX_FIELDS];
    // OP_SeekRowid on the table's write cursor (the loop of a `rowid = ?` statement).
    bt.cc_seek_rowid(plan.root_pgno, sqliters_btree::VC_WRITE, rowid)?;
    let position = match point_dml_read_row(
        bt,
        plan.root_pgno,
        rowid,
        plan.n_cols,
        plan.read_mask,
        !plan.indexes.is_empty(),
        row,
        &mut spans,
    ) {
        Ok(Some(position)) => position,
        Ok(None) => {
            return Ok(PointDmlOutcome::Done {
                changes: 0,
                ticks: plan.ticks_miss,
            });
        }
        Err(()) => return Ok(PointDmlOutcome::NotHandled),
    };

    let rid_val = Value::Integer(rowid);
    for idx in &plan.indexes {
        point_dml_index_key(idx, row, &spans, None, &rid_val, enc, rec);
        bt.delete_index_raw(idx.root_pgno, rec, &idx.orders)?;
    }

    let deleted = bt.delete_table_at(plan.root_pgno, rowid, Some(position))?;
    Ok(PointDmlOutcome::Done {
        changes: u64::from(deleted),
        ticks: plan.ticks_hit,
    })
}

/// Runs `UPDATE <tbl> SET c = <param|literal>, ... WHERE <rowid> = <param|literal>` directly on
/// the B-tree: the same index deletions / insertions and row replacement, with the same record
/// bytes, as the VDBE program compiled for the statement. Declines (`NotHandled`, nothing
/// modified) whenever it cannot prove that — including a NOT NULL violation, which the program
/// then reports.
fn execute_rowid_point_update_plan(
    plan: &RowidPointUpdatePlan,
    params: &[Value],
    row: &mut Vec<u8>,
    rec: &mut Vec<u8>,
    bt: &mut Btree,
) -> Result<PointDmlOutcome> {
    let enc = bt.encoding();
    if enc != TextEncoding::Utf8
        || plan.n_cols > POINT_DML_MAX_FIELDS
        || plan.sets.len() > POINT_DML_MAX_FIELDS
        || plan
            .indexes
            .iter()
            .any(|i| i.col_slots.len() >= POINT_DML_MAX_FIELDS)
    {
        return Ok(PointDmlOutcome::NotHandled);
    }
    bt.check_interrupted()?;
    if bt.transaction_state() != TransactionState::Write {
        bt.begin_write()?;
    }
    let Some(rowid) = resolve_insert_val_source(&plan.key, params).to_exact_rowid_i64() else {
        return Ok(PointDmlOutcome::Done {
            changes: 0,
            ticks: plan.ticks_miss,
        });
    };
    let mut spans = [RawFieldSpan::default(); POINT_DML_MAX_FIELDS];
    // OP_SeekRowid on the table's write cursor (the loop of a `rowid = ?` statement).
    bt.cc_seek_rowid(plan.root_pgno, sqliters_btree::VC_WRITE, rowid)?;
    let position = match point_dml_read_row(
        bt,
        plan.root_pgno,
        rowid,
        plan.n_cols,
        plan.read_mask,
        true,
        row,
        &mut spans,
    ) {
        Ok(Some(position)) => position,
        Ok(None) => {
            return Ok(PointDmlOutcome::Done {
                changes: 0,
                ticks: plan.ticks_miss,
            });
        }
        Err(()) => return Ok(PointDmlOutcome::NotHandled),
    };

    // New values: column affinity, then NOT NULL (left to the program to report).
    let mut coerced: [Value; POINT_DML_MAX_FIELDS] = std::array::from_fn(|_| Value::Null);
    let mut is_coerced = [false; POINT_DML_MAX_FIELDS];
    for (i, set) in plan.sets.iter().enumerate() {
        let raw_val = resolve_insert_val_source(&set.src, params);
        let is_null = if set.affinity == TypeAffinity::Blob
            || affinity_is_noop_for_insert(set.affinity, raw_val)
        {
            raw_val.is_null()
        } else {
            coerced[i] = set.affinity.apply(raw_val.clone());
            is_coerced[i] = true;
            coerced[i].is_null()
        };
        if is_null && set.not_null {
            return Ok(PointDmlOutcome::NotHandled);
        }
    }
    let mut new_vals: [Option<&Value>; POINT_DML_MAX_FIELDS] = [None; POINT_DML_MAX_FIELDS];
    for (i, set) in plan.sets.iter().enumerate() {
        new_vals[set.col] = Some(if is_coerced[i] {
            &coerced[i]
        } else {
            resolve_insert_val_source(&set.src, params)
        });
    }

    let rid_val = Value::Integer(rowid);
    // update.c: every old index entry is deleted first (`sqlite3GenerateRowIndexDelete`), then
    // the new entries are inserted and the table row is written last
    // (`sqlite3CompleteInsertion`).
    for idx in &plan.indexes {
        point_dml_index_key(idx, row, &spans, None, &rid_val, enc, rec);
        bt.delete_index_raw(idx.root_pgno, rec, &idx.orders)?;
    }
    // REAL-affinity columns are re-encoded in the statement's storage form, whether assigned
    // or carried over from the old record (see `RowidPointUpdatePlan::real_cols`).
    let mut real_fix: Vec<(usize, Value)> = Vec::new();
    for &ci in &plan.real_cols {
        let fixed = match new_vals[ci] {
            Some(&Value::Real(r)) if plan.real_as_int => {
                sqliters_types::real_affinity_storage_int(r).map(Value::Integer)
            }
            Some(_) => None,
            None => {
                let span = &spans[ci];
                let body = &row[span.start..span.end];
                match span.serial_type {
                    7 if plan.real_as_int && body.len() == 8 => {
                        let mut b = [0u8; 8];
                        b.copy_from_slice(body);
                        sqliters_types::real_affinity_storage_int(f64::from_bits(
                            u64::from_be_bytes(b),
                        ))
                        .map(Value::Integer)
                    }
                    1..=6 | 8 | 9 if !plan.real_as_int => {
                        let iv = match span.serial_type {
                            8 => 0i64,
                            9 => 1i64,
                            _ => body.iter().fold(
                                if body.first().is_some_and(|b| b & 0x80 != 0) {
                                    -1i64
                                } else {
                                    0i64
                                },
                                |acc, &b| (acc << 8) | i64::from(b),
                            ),
                        };
                        Some(Value::real(iv as f64))
                    }
                    _ => None,
                }
            }
        };
        if let Some(v) = fixed {
            real_fix.push((ci, v));
        }
    }
    for (ci, v) in &real_fix {
        new_vals[*ci] = Some(v);
    }
    for idx in &plan.indexes {
        point_dml_index_key(idx, row, &spans, Some(&new_vals), &rid_val, enc, rec);
        bt.insert_index(idx.root_pgno, rec, &idx.orders)?;
    }

    let mut parts = [RecordPart::Value(&Value::Null); POINT_DML_MAX_FIELDS];
    for (ci, part) in parts[..plan.n_cols].iter_mut().enumerate() {
        if plan.rowid_alias_col == Some(ci) {
            continue;
        }
        *part = match new_vals[ci] {
            Some(v) => RecordPart::Value(v),
            None => RecordPart::Raw {
                serial_type: spans[ci].serial_type,
                body: &row[spans[ci].start..spans[ci].end],
            },
        };
    }
    encode_record_parts_into(&parts[..plan.n_cols], enc, rec);
    bt.insert_table_at(plan.root_pgno, rowid, rec, Some(position))?;
    Ok(PointDmlOutcome::Done {
        changes: 1,
        ticks: plan.ticks_hit,
    })
}

#[allow(clippy::too_many_arguments)]
fn try_fast_read_plan_fields(
    hid: HandleId,
    shared: &Arc<ConnectionShared>,
    inner: &mut ConnectionInner,
    category: Option<StmtCategory>,
    expired: bool,
    compiled_advisory_expire_generation: u64,
    compiled_schema_generation: u64,
    compiled_v1_expire_generation: u64,
    compiled_slot_cookies: &[(SchemaInstanceId, u32, bool)],
    fast_plan: Option<&fast_read::FastReadPlan>,
    params: &[Value],
    param_text_encodings: &[Option<TextEncoding>],
    lifecycle: &mut StatementLifecycle,
) -> Option<Result<StepResult>> {
    if category != Some(StmtCategory::Read)
        || expired
        || inner.db_set.c_defer_foreign_keys()
        || compiled_advisory_expire_generation != inner.advisory_expire_generation
        || compiled_schema_generation != inner.schema_generation
        || compiled_v1_expire_generation != inner.v1_expire_generation
        || inner.progress.is_enabled()
        || inner.simulated_cleanup_io_error.is_some()
        || inner.db_set.vtab_registry().has_any_in_tx()
        || inner.binds_require_length_check(params, param_text_encodings)
    {
        return None;
    }
    let fast_plan = fast_plan?;
    if fast_plan.db_id != DatabaseId::MAIN {
        return None;
    }
    let main_slot = inner.db_set.main_slot();
    if !main_slot.schema.loaded || main_slot.btree.is_none() {
        return None;
    }
    let main_inst = main_slot.schema_instance_id;
    let main_cookie = main_slot.schema.schema_cookie;
    let main_had_pages = main_slot.schema.had_pages;
    if inner.db_set.main_btree().transaction_state() != TransactionState::Open {
        let bt = inner.db_set.main_btree();
        let has_pages = bt.pager().page_count() > 0;
        let cur_cookie = bt.pager().header().schema_cookie;
        if main_had_pages != has_pages || main_cookie != cur_cookie {
            return None;
        }
    }
    if slot_cookies_changed_slice(compiled_slot_cookies, &inner.db_set) {
        return None;
    }

    let started_here = inner.db_set.main_btree().transaction_state() == TransactionState::Open;
    if started_here {
        let res = {
            let bt = inner.db_set.slots_mut()[0].btree.as_mut().unwrap();
            inner.busy_policy.retry_btree(bt, |b| b.begin_read())
        };
        if let Err(e) = res {
            *lifecycle = StatementLifecycle::Halted {
                last_error: Some(e.clone()),
            };
            return Some(Err(e));
        }
        let bt = inner.db_set.main_btree();
        let has_pages = bt.pager().page_count() > 0;
        let cur_cookie = bt.pager().header().schema_cookie;
        if has_pages != main_had_pages || cur_cookie != main_cookie {
            if !inner.in_user_btree_tx && inner.is_autocommit() {
                let sum = inner.activity.summary_excluding(hid, &inner.db_set);
                if (sum.other_read_db_mask & 1) == 0
                    && (sum.other_write_db_mask & 1) == 0
                    && sum.other_writers == 0
                    && let Some(ref mut bt_mut) = inner.db_set.slots_mut()[0].btree
                    && bt_mut.transaction_state() == TransactionState::Read
                {
                    let _ = bt_mut.end_read_if_unused();
                }
            }
            return None;
        }
    }

    if let Err(e) = inner.check_any_interrupted() {
        if !inner.in_user_btree_tx && inner.is_autocommit() {
            let sum = inner.activity.summary_excluding(hid, &inner.db_set);
            if (sum.other_read_db_mask & 1) == 0
                && (sum.other_write_db_mask & 1) == 0
                && sum.other_writers == 0
                && let Some(ref mut bt) = inner.db_set.slots_mut()[0].btree
                && bt.transaction_state() == TransactionState::Read
            {
                let _ = bt.end_read_if_unused();
            }
        }
        *lifecycle = StatementLifecycle::Halted {
            last_error: Some(e.clone()),
        };
        return Some(Err(e));
    }

    let enc = inner.effective_encoding();
    let exec_res = {
        let bt = inner.db_set.slots_mut()[0].btree.as_mut().unwrap();
        fast_plan.execute(bt, params, enc)
    };

    match exec_res {
        Ok(None) => {
            if started_here && !inner.in_user_btree_tx && inner.is_autocommit() {
                let sum = inner.activity.summary_excluding(hid, &inner.db_set);
                if (sum.other_read_db_mask & 1) == 0
                    && (sum.other_write_db_mask & 1) == 0
                    && sum.other_writers == 0
                    && let Some(ref mut bt) = inner.db_set.slots_mut()[0].btree
                    && bt.transaction_state() == TransactionState::Read
                    && let Err(e) = bt.end_read_if_unused()
                {
                    let error = inner.poison_with(e);
                    *lifecycle = StatementLifecycle::Halted {
                        last_error: Some(error.clone()),
                    };
                    return Some(Err(error));
                }
            }
            None
        }
        Ok(Some(fast_read::FastReadExecOut::Empty)) => {
            if !inner.is_autocommit() {
                inner.in_user_btree_tx = true;
            } else if !inner.in_user_btree_tx {
                let sum = inner.activity.summary_excluding(hid, &inner.db_set);
                if (sum.other_read_db_mask & 1) == 0
                    && (sum.other_write_db_mask & 1) == 0
                    && sum.other_writers == 0
                    && let Some(ref mut bt) = inner.db_set.slots_mut()[0].btree
                    && bt.transaction_state() == TransactionState::Read
                    && let Err(e) = bt.end_read_if_unused()
                {
                    let p_err = inner.poison_with(e);
                    *lifecycle = StatementLifecycle::Halted {
                        last_error: Some(p_err.clone()),
                    };
                    return Some(Err(p_err));
                }
            }
            *lifecycle = StatementLifecycle::Halted { last_error: None };
            Some(Ok(StepResult::Done))
        }
        Ok(Some(fast_read::FastReadExecOut::SingleRow(vals))) => {
            if !inner.is_autocommit() {
                inner.in_user_btree_tx = true;
            }
            let read_instances = SmallInstVec::single(main_inst);
            inner.activity.start_with_instances(
                hid,
                true,
                false,
                read_instances.clone(),
                SmallInstVec::new(),
            );
            *lifecycle =
                StatementLifecycle::Running(RunningExec::PointSelectRowYielded { read_instances });
            Some(Ok(StepResult::Row(Row::new(vals))))
        }
        Ok(Some(out_multi)) => {
            if !inner.is_autocommit() {
                inner.in_user_btree_tx = true;
            }
            let read_instances = SmallInstVec::single(main_inst);
            inner.activity.start_with_instances(
                hid,
                true,
                false,
                read_instances.clone(),
                SmallInstVec::new(),
            );
            let mut lease_cursors: Vec<(SchemaInstanceId, CursorId)> =
                Vec::with_capacity(fast_plan.lease_roots.len());
            for &root in fast_plan.lease_roots.iter() {
                let bt = inner.db_set.slots_mut()[0].btree.as_mut().unwrap();
                let page_cnt = bt.pager().page_count();
                let cid = bt.open_table_cursor(root, false);
                if page_cnt >= root
                    && let Err(e) = bt.cursor_first(cid)
                {
                    lease_cursors.push((main_inst, cid));
                    let _ = inner.finish_activity(
                        hid,
                        ActivityFinish::ReadAborted {
                            lease_cursors,
                            read_instances,
                        },
                        shared,
                    );
                    *lifecycle = StatementLifecycle::Halted {
                        last_error: Some(e.clone()),
                    };
                    return Some(Err(e));
                }
                lease_cursors.push((main_inst, cid));
            }

            match out_multi {
                fast_read::FastReadExecOut::Rows(rows) => {
                    let mut iter = rows.into_iter();
                    let first = iter.next().expect("Rows has >= 2 elements");
                    *lifecycle = StatementLifecycle::Running(RunningExec::MaterializedRead {
                        rows: iter,
                        vm_steps: None,
                        lease_cursors,
                        read_instances,
                    });
                    Some(Ok(StepResult::Row(Row::new(first))))
                }
                fast_read::FastReadExecOut::SingleTextArena { arena, spans } => {
                    let (off0, len0) = spans[0];
                    let first_val = if len0 == u32::MAX {
                        Value::Null
                    } else {
                        Value::Text(arena[off0 as usize..(off0 + len0) as usize].to_owned())
                    };
                    *lifecycle = StatementLifecycle::Running(RunningExec::FastSingleTextArena {
                        arena,
                        spans,
                        pos: 1,
                        lease_cursors,
                        read_instances,
                    });
                    Some(Ok(StepResult::Row(Row::new(vec![first_val]))))
                }
                _ => unreachable!(),
            }
        }
        Err(e) => {
            if !inner.in_user_btree_tx && inner.is_autocommit() {
                let sum = inner.activity.summary_excluding(hid, &inner.db_set);
                if (sum.other_read_db_mask & 1) == 0
                    && (sum.other_write_db_mask & 1) == 0
                    && sum.other_writers == 0
                    && let Some(ref mut bt) = inner.db_set.slots_mut()[0].btree
                    && bt.transaction_state() == TransactionState::Read
                {
                    let _ = bt.end_read_if_unused();
                }
            }
            *lifecycle = StatementLifecycle::Halted {
                last_error: Some(e.clone()),
            };
            Some(Err(e))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_fast_compiled_main_write_fields(
    hid: HandleId,
    shared: &Arc<ConnectionShared>,
    inner: &mut ConnectionInner,
    category: Option<StmtCategory>,
    expired: bool,
    compiled_advisory_expire_generation: u64,
    compiled_schema_generation: u64,
    compiled_v1_expire_generation: u64,
    compiled_slot_cookies: &[(SchemaInstanceId, u32, bool)],
    prog: Option<&VdbeProgram>,
    params: &[Value],
    lifecycle: &mut StatementLifecycle,
    write_vm_scratch: &mut sqliters_vdbe::VdbeWriteScratch,
) -> Option<Result<StepResult>> {
    if category != Some(StmtCategory::Write)
        || expired
        || compiled_advisory_expire_generation != inner.advisory_expire_generation
        || compiled_schema_generation != inner.schema_generation
        || compiled_v1_expire_generation != inner.v1_expire_generation
        || !inner.activity.leases.is_empty()
        || inner.authorizer.is_some()
        || inner.trace_hook.is_some()
        || inner.count_changes
        || inner.writable_schema
        || inner.mutation_pipeline.has_update_hook()
        || inner.mutation_pipeline.is_trace_enabled()
        || !inner.db_set.open_blobs().is_empty()
        || inner.db_set.vtab_registry().has_any_in_tx()
        || inner.binds_require_length_check(params, &[])
    {
        return None;
    }
    let prog = prog?;
    if prog.primary_write_db() != DatabaseId::MAIN || prog.referenced_db_mask() != 1u16 {
        return None;
    }
    let plan_runs = prog.single_row_insert().is_some_and(|p| {
        !p.has_builtin_jsonb || !inner.functions.has_user_functions()
    }) && !inner.progress.is_enabled();
    if !inner.is_autocommit()
        && !prog.needs_stmt_subsavepoint()
        && !prog.abort_safe_without_stmt_journal()
        && !plan_runs
    {
        return None;
    }
    if !inner.db_set.main_slot().schema.loaded {
        return None;
    }
    if inner.foreign_keys
        && inner
            .db_set
            .slots()
            .iter()
            .any(|s| s.schema.tables.iter().any(|t| !t.foreign_keys.is_empty()))
    {
        return None;
    }

    let main_inst = inner.db_set.main_slot().schema_instance_id;
    let main_cookie = inner.db_set.main_slot().schema.schema_cookie;
    let main_had_pages = inner.db_set.main_slot().schema.had_pages;
    if inner.db_set.main_btree().transaction_state() != TransactionState::Open {
        let bt = inner.db_set.main_btree();
        let has_pages = bt.pager().page_count() > 0;
        let cur_cookie = bt.pager().header().schema_cookie;
        if main_had_pages != has_pages || main_cookie != cur_cookie {
            return None;
        }
    }
    if slot_cookies_changed_slice(compiled_slot_cookies, &inner.db_set) {
        return None;
    }

    let base_sp_depth = inner.savepoints.len();
    let prev_tx_state = inner.db_set.main_btree().transaction_state();
    let opened_write_here = prev_tx_state != TransactionState::Write;
    if opened_write_here {
        let res = {
            let bt = inner.db_set.slots_mut()[0].btree.as_mut().unwrap();
            inner.busy_policy.retry_btree(bt, |b| {
                b.pager_mut()
                    .begin_write_with_savepoint_depth(base_sp_depth)
            })
        };
        if let Err(e) = res {
            *lifecycle = StatementLifecycle::Halted {
                last_error: Some(e.clone()),
            };
            return Some(Err(e));
        }
        let bt = inner.db_set.main_btree();
        let has_pages = bt.pager().page_count() > 0;
        let cur_cookie = bt.pager().header().schema_cookie;
        if cur_cookie != main_cookie || has_pages != main_had_pages {
            let retain_read = prev_tx_state == TransactionState::Read;
            if let Some(ref mut bt_mut) = inner.db_set.slots_mut()[0].btree
                && let Err(rb_err) =
                    bt_mut.rollback_with_trip(extended::SQLITE_ABORT_ROLLBACK, true, retain_read)
            {
                let p_err = inner.poison_with(rb_err);
                *lifecycle = StatementLifecycle::Halted {
                    last_error: Some(p_err.clone()),
                };
                return Some(Err(p_err));
            }
            return None;
        }
    } else if base_sp_depth > 0
        && let Err(e) = inner.db_set.slots_mut()[0]
            .btree
            .as_mut()
            .unwrap()
            .pager_mut()
            .ensure_subsavepoints(base_sp_depth)
    {
        *lifecycle = StatementLifecycle::Halted {
            last_error: Some(e.clone()),
        };
        return Some(Err(e));
    }

    let is_autocommit = inner.is_autocommit();
    // (C's `usesStmtJournal`; see `try_fast_exec_literal_insert_step`.)
    let can_elide_sp = !prog.needs_stmt_subsavepoint();
    sqliters_types::dtrace!("TR|stmt|usj|v={}", u8::from(!can_elide_sp));
    let stmt_sp_slot = if !is_autocommit {
        if can_elide_sp {
            inner.in_user_btree_tx = true;
            Some(ELIDED_STMT_SP)
        } else {
            sqliters_types::dtrace!("TR|stmt|journal|open");
            let sp_idx = inner.savepoints.len();
            if let Err(e) = inner.db_set.slots_mut()[0]
                .btree
                .as_mut()
                .unwrap()
                .pager_mut()
                .ensure_subsavepoints(sp_idx + 1)
            {
                if opened_write_here {
                    let retain_read = prev_tx_state == TransactionState::Read;
                    if let Some(ref mut bt_mut) = inner.db_set.slots_mut()[0].btree
                        && let Err(rb_err) = bt_mut.rollback_with_trip(
                            extended::SQLITE_ABORT_ROLLBACK,
                            true,
                            retain_read,
                        )
                    {
                        let p_err = inner.poison_with(rb_err);
                        *lifecycle = StatementLifecycle::Halted {
                            last_error: Some(p_err.clone()),
                        };
                        return Some(Err(p_err));
                    }
                }
                *lifecycle = StatementLifecycle::Halted {
                    last_error: Some(e.clone()),
                };
                return Some(Err(e));
            }
            inner.in_user_btree_tx = true;
            Some(sp_idx)
        }
    } else {
        None
    };

    let rt_before = inner.runtime;
    let mutation_len_before = inner.mutation_pipeline.len();
    let schema_gen_before = inner.schema_generation;
    let v1_expire_gen_before = inner.v1_expire_generation;
    let schema_changed_before = inner.schema_changed_in_tx;

    if let Err(e) = inner.check_any_interrupted() {
        let snap = WriteAbortSnapshot {
            stmt_sp_slot,
            touched_write_instances: SmallInstVec::single(main_inst),
            started_read_instances: SmallInstVec::new(),
            fk_before: inner.deferred_fk_suspects.clone(),
            rt_before,
            is_dml: true,
            mutation_len_before,
            schemas_before: Vec::new(),
            schema_gen_before,
            v1_expire_gen_before,
            schema_changed_before,
        };
        let final_err = inner.abort_write_statement(hid, &e, snap, shared);
        *lifecycle = StatementLifecycle::Halted {
            last_error: Some(final_err.clone()),
        };
        return Some(Err(final_err));
    }

    let (mut run_res, new_last_rowid, new_changes) = if let Some(ins_plan) =
        prog.single_row_insert()
        && (!ins_plan.has_builtin_jsonb || !inner.functions.has_user_functions())
        && !inner.progress.is_enabled()
    {
        let bt = inner.db_set.slots_mut()[0].btree.as_mut().unwrap();
        let (scratch_rec, scratch_jb) = write_vm_scratch.scratch_buffers_mut();
        match execute_single_row_insert_plan(ins_plan, params, scratch_rec, scratch_jb, bt) {
            Ok(rid) => {
                inner
                    .progress
                    .add_ticks_without_handler(prog.ops.len() as u64);
                (Ok(()), rid, 1u64)
            }
            Err(e) => (Err(e), inner.runtime.last_insert_rowid, 0u64),
        }
    } else if let Some(point_res) = {
        // Direct B-tree plan for single-row `UPDATE` / `DELETE` by rowid, when one is attached
        // and applies; otherwise the VDBE program below runs.
        let point_outcome = if inner.progress.is_enabled() {
            None
        } else if let Some(upd_plan) = prog.rowid_point_update() {
            let bt = inner.db_set.slots_mut()[0].btree.as_mut().unwrap();
            let (row, rec) = write_vm_scratch.point_dml_buffers_mut();
            Some(execute_rowid_point_update_plan(
                upd_plan, params, row, rec, bt,
            ))
        } else if let Some(del_plan) = prog.rowid_point_delete() {
            let bt = inner.db_set.slots_mut()[0].btree.as_mut().unwrap();
            let (row, rec) = write_vm_scratch.point_dml_buffers_mut();
            Some(execute_rowid_point_delete_plan(
                del_plan, params, row, rec, bt,
            ))
        } else {
            None
        };
        match point_outcome {
            Some(Ok(PointDmlOutcome::Done { changes, ticks })) => {
                #[cfg(test)]
                POINT_DML_PLAN_RUNS.with(|runs| runs.set(runs.get() + 1));
                inner.progress.add_ticks_without_handler(ticks);
                Some((Ok(()), inner.runtime.last_insert_rowid, changes))
            }
            Some(Err(e)) => Some((Err(e), inner.runtime.last_insert_rowid, 0u64)),
            Some(Ok(PointDmlOutcome::NotHandled)) | None => None,
        }
    } {
        point_res
    } else {
        let prev_ts = inner.runtime.stmt_timestamp_ms;
        let stmt_ts = if prev_ts.is_some() {
            prev_ts
        } else if prog.needs_stmt_timestamp() {
            Some(
                inner
                    .db_set
                    .main_btree()
                    .pager()
                    .vfs()
                    .current_unix_millis(),
            )
        } else {
            None
        };
        let enc = inner.effective_encoding();
        let mut vm_rt = VmRuntimeContext {
            last_insert_rowid: inner.runtime.last_insert_rowid,
            last_changes: 0,
            total_changes: 0,
            nested_changes: 0,
            stmt_timestamp_ms: stmt_ts,
            enable_test_functions: inner.runtime.enable_test_functions,
            text_encoding: enc,
            length_limit: inner.runtime.length_limit,
            like_pattern_limit: inner.runtime.like_pattern_limit,
        };
        let svc_rt = vm_rt;
        let r = {
            let mut exec_svc = ExecutionContext {
                interrupt_flag: &inner.active_interrupt_flag,
                runtime: &svc_rt,
                encoding: enc,
                functions: &inner.functions,
                collations: &inner.collations,
                progress: &mut inner.progress,
                strict_subtype: inner.strict_subtype,
            };
            sqliters_vdbe::VdbeVm::run_write_program(
                prog,
                params,
                &mut vm_rt,
                write_vm_scratch,
                &mut inner.db_set,
                &mut exec_svc,
            )
        };
        (r, vm_rt.last_insert_rowid, vm_rt.last_changes)
    };

    if new_last_rowid != inner.runtime.last_insert_rowid {
        inner.runtime.last_insert_rowid = new_last_rowid;
    }
    if run_res.is_ok() {
        let slot = inner.db_set.main_slot();
        if let Some(ref bt) = slot.btree
            && bt.pager().page_count() > slot.max_page_count
        {
            run_res = Err(SqliteError::new(
                ErrorCode::Full,
                "database or disk is full",
            ));
        }
    }
    if let Err(err) = run_res {
        let snap = WriteAbortSnapshot {
            stmt_sp_slot,
            touched_write_instances: SmallInstVec::single(main_inst),
            started_read_instances: SmallInstVec::new(),
            fk_before: inner.deferred_fk_suspects.clone(),
            rt_before,
            is_dml: true,
            mutation_len_before,
            schemas_before: Vec::new(),
            schema_gen_before,
            v1_expire_gen_before,
            schema_changed_before,
        };
        let final_err = inner.abort_write_statement(hid, &err, snap, shared);
        *lifecycle = StatementLifecycle::Halted {
            last_error: Some(final_err.clone()),
        };
        return Some(Err(final_err));
    }

    inner.runtime.last_changes = new_changes;
    inner.runtime.total_changes += new_changes;

    if !is_autocommit && inner.simulated_cleanup_io_error.is_none() {
        if let Some(sp_slot) = stmt_sp_slot
            && let Some(ref mut bt) = inner.db_set.slots_mut()[0].btree
            && bt.transaction_state() == TransactionState::Write
        {
            if sp_slot != ELIDED_STMT_SP
                && let Err(e) = bt.pager_mut().release_subsavepoint(sp_slot)
            {
                let p_err = inner.poison_with(e);
                *lifecycle = StatementLifecycle::Halted {
                    last_error: Some(p_err.clone()),
                };
                return Some(Err(p_err));
            }
            if let Err(e) = bt.spill_if_over_cache_size() {
                let p_err = inner.poison_with(e);
                *lifecycle = StatementLifecycle::Halted {
                    last_error: Some(p_err.clone()),
                };
                return Some(Err(p_err));
            }
        }
        inner.publish(shared);
        *lifecycle = StatementLifecycle::Halted { last_error: None };
        return Some(Ok(StepResult::Done));
    }

    let snap = WriteAbortSnapshot {
        stmt_sp_slot,
        touched_write_instances: SmallInstVec::single(main_inst),
        started_read_instances: SmallInstVec::new(),
        fk_before: inner.deferred_fk_suspects.clone(),
        rt_before,
        is_dml: true,
        mutation_len_before,
        schemas_before: Vec::new(),
        schema_gen_before,
        v1_expire_gen_before,
        schema_changed_before,
    };
    match inner.finish_activity(
        hid,
        ActivityFinish::WriteCompleted {
            abort_snapshot: snap,
            pending_changes: None,
        },
        shared,
    ) {
        Ok(()) => {
            *lifecycle = StatementLifecycle::Halted { last_error: None };
            Some(Ok(StepResult::Done))
        }
        Err(e) => {
            *lifecycle = StatementLifecycle::Halted {
                last_error: Some(e.clone()),
            };
            Some(Err(e))
        }
    }
}

impl Drop for Statement {
    fn drop(&mut self) {
        let Some(hid) = self.handle_id.take() else {
            return;
        };
        let prev = std::mem::replace(&mut self.lifecycle, StatementLifecycle::Ready);
        let running = match prev {
            StatementLifecycle::Running(run) => Some(Box::new(run)),
            StatementLifecycle::Ready | StatementLifecycle::Halted { .. } => None,
        };
        self.shared.enqueue_or_run_drop(PendingDrop::Statement {
            handle_id: hid,
            running,
        });
    }
}

// ============================================================================
// AST Bind Parameter Discovery
// ============================================================================

#[doc(hidden)]
#[cfg(feature = "test-diagnostics")]
pub fn test_sql_parameter_metadata(stmt: &Stmt) -> (usize, HashMap<String, usize>) {
    let mut max_idx = 0;
    let mut named = HashMap::new();
    collect_stmt_params(stmt, &mut max_idx, &mut named);
    (max_idx, named)
}

fn collect_stmt_params(stmt: &Stmt, max_idx: &mut usize, named: &mut HashMap<String, usize>) {
    match stmt {
        Stmt::Explain { stmt: inner, .. } => collect_stmt_params(inner, max_idx, named),
        Stmt::Vacuum {
            into: Some(expr), ..
        } => collect_expr_params(expr, max_idx, named),
        Stmt::AttachDatabase {
            expr,
            schema_name,
            key,
        } => {
            collect_expr_params(expr, max_idx, named);
            collect_expr_params(schema_name, max_idx, named);
            if let Some(k) = key {
                collect_expr_params(k, max_idx, named);
            }
        }
        Stmt::DetachDatabase { schema_name } => {
            collect_expr_params(schema_name, max_idx, named);
        }
        Stmt::Select(sel) => collect_select_params(sel, max_idx, named),
        Stmt::CreateTableAs { query, .. } => collect_select_params(query, max_idx, named),
        Stmt::Insert(ins) => {
            for cte in &ins.ctes {
                collect_select_params(&cte.query, max_idx, named);
            }
            match &ins.source {
                InsertSource::Values(rows) => {
                    for r in rows {
                        for e in r {
                            collect_expr_params(e, max_idx, named);
                        }
                    }
                }
                InsertSource::Select(sel) => collect_select_params(sel, max_idx, named),
                InsertSource::DefaultValues => {}
            }
            for uc in &ins.upsert_clauses {
                if let Some(target) = &uc.target {
                    for ic in &target.columns {
                        if let Some(e) = &ic.expr {
                            collect_expr_params(e, max_idx, named);
                        }
                    }
                    if let Some(w) = &target.where_clause {
                        collect_expr_params(w, max_idx, named);
                    }
                }
                if let UpsertAction::DoUpdate {
                    assignments,
                    where_clause,
                } = &uc.action
                {
                    for assign in assignments {
                        collect_expr_params(&assign.expr, max_idx, named);
                    }
                    if let Some(w) = where_clause {
                        collect_expr_params(w, max_idx, named);
                    }
                }
            }
            for rc in &ins.returning {
                if let ResultColumn::Expr { expr, .. } = rc {
                    collect_expr_params(expr, max_idx, named);
                }
            }
        }
        Stmt::Update(upd) => {
            for cte in &upd.ctes {
                collect_select_params(&cte.query, max_idx, named);
            }
            for assign in &upd.assignments {
                collect_expr_params(&assign.expr, max_idx, named);
            }
            if let Some(fc) = &upd.from {
                collect_from_params(fc, max_idx, named);
            }
            if let Some(w) = &upd.selection {
                collect_expr_params(w, max_idx, named);
            }
            for rc in &upd.returning {
                if let ResultColumn::Expr { expr, .. } = rc {
                    collect_expr_params(expr, max_idx, named);
                }
            }
        }
        Stmt::Delete(del) => {
            for cte in &del.ctes {
                collect_select_params(&cte.query, max_idx, named);
            }
            if let Some(w) = &del.selection {
                collect_expr_params(w, max_idx, named);
            }
            for rc in &del.returning {
                if let ResultColumn::Expr { expr, .. } = rc {
                    collect_expr_params(expr, max_idx, named);
                }
            }
        }
        _ => {}
    }
}

fn collect_from_params(fc: &FromClause, max_idx: &mut usize, named: &mut HashMap<String, usize>) {
    match &fc.head {
        TableOrSubquery::Subquery { query, .. } => collect_select_params(query, max_idx, named),
        TableOrSubquery::TableFunction { args, .. } => {
            for a in args {
                collect_expr_params(a, max_idx, named);
            }
        }
        TableOrSubquery::Table { .. } => {}
    }
    for j in &fc.joins {
        match &j.right {
            TableOrSubquery::Subquery { query, .. } => {
                collect_select_params(query, max_idx, named);
            }
            TableOrSubquery::TableFunction { args, .. } => {
                for a in args {
                    collect_expr_params(a, max_idx, named);
                }
            }
            TableOrSubquery::Table { .. } => {}
        }
        if let Some(sqliters_syntax::JoinConstraint::On(e)) = &j.constraint {
            collect_expr_params(e, max_idx, named);
        }
    }
}

fn collect_select_params(
    sel: &SelectStmt,
    max_idx: &mut usize,
    named: &mut HashMap<String, usize>,
) {
    for cte in &sel.ctes {
        collect_select_params(&cte.query, max_idx, named);
    }
    collect_core_params(&sel.body.head, max_idx, named);
    for (_, core) in &sel.body.compounds {
        collect_core_params(core, max_idx, named);
    }
    for ob in &sel.order_by {
        collect_expr_params(&ob.expr, max_idx, named);
    }
    if let Some(lim) = &sel.limit {
        collect_expr_params(&lim.limit, max_idx, named);
        if let Some(off) = &lim.offset {
            collect_expr_params(off, max_idx, named);
        }
    }
}

fn collect_core_params(core: &SelectCore, max_idx: &mut usize, named: &mut HashMap<String, usize>) {
    match core {
        SelectCore::Values(rows) => {
            for r in rows {
                for e in r {
                    collect_expr_params(e, max_idx, named);
                }
            }
        }
        SelectCore::Select {
            projection,
            from,
            selection,
            group_by,
            having,
            windows,
            ..
        } => {
            for rc in projection {
                if let ResultColumn::Expr { expr, .. } = rc {
                    collect_expr_params(expr, max_idx, named);
                }
            }
            if let Some(fc) = from {
                collect_from_params(fc, max_idx, named);
            }
            if let Some(w) = selection {
                collect_expr_params(w, max_idx, named);
            }
            for g in group_by {
                collect_expr_params(g, max_idx, named);
            }
            if let Some(h) = having {
                collect_expr_params(h, max_idx, named);
            }
            for (_, ws) in windows {
                collect_window_spec_params(ws, max_idx, named);
            }
        }
    }
}

fn collect_expr_params(expr: &Expr, max_idx: &mut usize, named: &mut HashMap<String, usize>) {
    match expr {
        Expr::Bind(bp) => match bp {
            BindParam::Anonymous(i) | BindParam::Numbered(i) => {
                *max_idx = (*max_idx).max(*i);
            }
            BindParam::Named(name, i) => {
                *max_idx = (*max_idx).max(*i);
                named.insert(name.clone(), *i);
            }
        },
        Expr::Unary { expr: inner, .. }
        | Expr::Collate { expr: inner, .. }
        | Expr::IsNull { expr: inner, .. }
        | Expr::Cast { expr: inner, .. } => collect_expr_params(inner, max_idx, named),
        Expr::Binary { left, right, .. } => {
            collect_expr_params(left, max_idx, named);
            collect_expr_params(right, max_idx, named);
        }
        Expr::Between {
            expr: v, low, high, ..
        } => {
            collect_expr_params(v, max_idx, named);
            collect_expr_params(low, max_idx, named);
            collect_expr_params(high, max_idx, named);
        }
        Expr::InList { expr: v, list, .. } => {
            collect_expr_params(v, max_idx, named);
            for item in list {
                collect_expr_params(item, max_idx, named);
            }
        }
        Expr::InSubquery {
            expr: v, subquery, ..
        } => {
            collect_expr_params(v, max_idx, named);
            collect_select_params(subquery, max_idx, named);
        }
        Expr::InTable { expr: v, .. } => {
            collect_expr_params(v, max_idx, named);
        }
        Expr::Like {
            expr: v,
            pattern,
            escape,
            ..
        } => {
            collect_expr_params(v, max_idx, named);
            collect_expr_params(pattern, max_idx, named);
            if let Some(esc) = escape {
                collect_expr_params(esc, max_idx, named);
            }
        }
        Expr::Case {
            operand,
            branches,
            else_expr,
        } => {
            if let Some(op) = operand {
                collect_expr_params(op, max_idx, named);
            }
            for (w, t) in branches {
                collect_expr_params(w, max_idx, named);
                collect_expr_params(t, max_idx, named);
            }
            if let Some(el) = else_expr {
                collect_expr_params(el, max_idx, named);
            }
        }
        Expr::FunctionCall {
            args, filter, over, ..
        } => {
            for a in args.all_exprs() {
                collect_expr_params(a, max_idx, named);
            }
            // The parser counts variables even in an ORDER BY ignored by a zero-argument call.
            if let sqliters_syntax::FunctionArgs::Ordered { exprs, order_by } = args
                && exprs.is_empty()
            {
                for term in order_by {
                    collect_expr_params(&term.expr, max_idx, named);
                }
            }
            if let Some(f) = filter {
                collect_expr_params(f, max_idx, named);
            }
            if let Some(WindowRef::Spec(ws)) = over {
                collect_window_spec_params(ws, max_idx, named);
            }
        }
        Expr::Subquery(sub) | Expr::Exists { subquery: sub, .. } => {
            collect_select_params(sub, max_idx, named);
        }
        Expr::RowValue(elems) => {
            for e in elems {
                collect_expr_params(e, max_idx, named);
            }
        }
        _ => {}
    }
}

fn collect_window_spec_params(
    ws: &WindowSpec,
    max_idx: &mut usize,
    named: &mut HashMap<String, usize>,
) {
    for pe in &ws.partition_by {
        collect_expr_params(pe, max_idx, named);
    }
    for ob in &ws.order_by {
        collect_expr_params(&ob.expr, max_idx, named);
    }
    if let Some(ref wf) = ws.frame {
        for b in [&wf.start, &wf.end] {
            if let WindowFrameBound::Preceding(e) | WindowFrameBound::Following(e) = b
                && window::is_window_bound_constant(e)
            {
                collect_expr_params(e, max_idx, named);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqliters_vfs::MemoryVfs;

    #[test]
    fn write_returning_v1_cancellation_keeps_reset_error() {
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP as VM_STEP;

        for force_engine in [false, true] {
            for mode in [PrepareMode::V1, PrepareMode::V2] {
                for custom_interrupt in [false, true] {
                    let db = Connection::open_in_memory().unwrap();
                    db.execute_batch(
                        "PRAGMA foreign_keys=ON;
                         CREATE TABLE parent(id INTEGER PRIMARY KEY);
                         INSERT INTO parent VALUES(1);
                         CREATE TABLE item(id INTEGER PRIMARY KEY, owner INTEGER REFERENCES parent(id), value TEXT);",
                    )
                    .unwrap();
                    if force_engine {
                        db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok)))
                            .unwrap();
                    }
                    if custom_interrupt {
                        db.set_interrupt_flag(Some(Arc::new(AtomicBool::new(false))))
                            .unwrap();
                    }
                    let mut stmt = db
                        .prepare_with_mode(
                            "INSERT INTO item VALUES(10,1,'valid'),(11,1,'valid') RETURNING id;",
                            mode,
                        )
                        .unwrap();
                    assert_eq!(stmt.c_program_for_testing().is_some(), !force_engine);
                    db.progress_handler(1, Some(Box::new(|| true))).unwrap();
                    let error = stmt.step().unwrap_err();
                    let legacy = mode == PrepareMode::V1 && !custom_interrupt;
                    assert_eq!(
                        error.code,
                        if legacy {
                            ErrorCode::Error
                        } else {
                            ErrorCode::Interrupt
                        }
                    );
                    assert_eq!(stmt.c_legacy_autoreset_transfers_diagnostic(), legacy);
                    assert_eq!(stmt.machine_stmt_status(VM_STEP, false), 4);

                    db.progress_handler(0, None).unwrap();
                    let reset = stmt.reset().unwrap_err();
                    assert_eq!(
                        (reset.code, reset.message.as_str()),
                        (ErrorCode::Interrupt, "interrupted")
                    );
                    assert_eq!(stmt.machine_stmt_status(VM_STEP, true), 4);
                    assert!(db.query("SELECT id FROM item", &[]).unwrap().rows.is_empty());
                    assert!(matches!(stmt.step().unwrap(), StepResult::Row(_)));
                    assert!(matches!(stmt.step().unwrap(), StepResult::Row(_)));
                    assert_eq!(stmt.step().unwrap(), StepResult::Done);
                    assert_eq!(
                        stmt.last_execution_path(),
                        if force_engine { "engine" } else { "vdbe" }
                    );
                    assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
                }
            }
        }
    }

    #[test]
    fn write_returning_vm_drives_progress_at_public_boundaries() {
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP as VM_STEP;
        use std::sync::atomic::AtomicU32;

        // The matching SQLite 3.54.1 program returns rows at steps 57 and 60.
        // Step 61 is the final Next, and step 62 halts and commits.
        // Verify BOTH the live VDBE path ("vdbe", in OFF and ON) AND the Engine fallback
        // path ("engine", forced via an active authorizer callback).
        for force_engine in [false, true] {
            for (cancel_at, terminal_steps, expected_rows) in [(0, 62, 2), (61, 61, 0), (62, 62, 2)]
            {
                let db = Connection::open_in_memory().unwrap();
                db.execute_batch(
                    "PRAGMA foreign_keys=ON;
                     CREATE TABLE item(k INTEGER PRIMARY KEY, label TEXT);",
                )
                .unwrap();
                if force_engine {
                    db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok)))
                        .unwrap();
                }
                let mut stmt = db
                    .prepare("INSERT INTO item VALUES(10,'one'),(20,'two') RETURNING k;")
                    .unwrap();
                let calls = Arc::new(AtomicU32::new(0));
                let progress_count = Arc::clone(&calls);
                db.progress_handler(
                    1,
                    Some(Box::new(move || {
                        let step = progress_count.fetch_add(1, Ordering::Relaxed) + 1;
                        cancel_at != 0 && step >= cancel_at
                    })),
                )
                .unwrap();
                for (id, steps) in [(10, 57), (20, 60)] {
                    assert!(matches!(stmt.step().unwrap(), StepResult::Row(row) if row.get_i64(0) == Some(id)));
                    assert_eq!(
                        stmt.last_execution_path(),
                        if force_engine { "engine" } else { "vdbe" }
                    );
                    assert!(stmt.is_busy());
                    assert_eq!(stmt.machine_stmt_status(VM_STEP, false), steps);
                    assert_eq!(calls.load(Ordering::Relaxed), steps);
                }
                let terminal = stmt.step();
                assert_eq!(stmt.machine_stmt_status(VM_STEP, false), terminal_steps);
                assert_eq!(calls.load(Ordering::Relaxed), terminal_steps);
                db.progress_handler(0, None).unwrap();
                if cancel_at == 0 {
                    assert_eq!(terminal.unwrap(), StepResult::Done);
                    stmt.reset().unwrap();
                } else {
                    assert_eq!(terminal.unwrap_err().code, ErrorCode::Interrupt);
                    assert_eq!(stmt.reset().unwrap_err().code, ErrorCode::Interrupt);
                }
                assert!(db.is_autocommit());
                let result = db.query("SELECT count(*) FROM item", &[]).unwrap();
                assert_eq!(result.rows[0].get_i64(0), Some(expected_rows));
                assert!(db.query("PRAGMA foreign_key_check", &[]).unwrap().rows.is_empty());
            }
        }
    }

    #[test]
    fn write_returning_vm_steps_follow_public_boundaries() {
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP as VM_STEP;

        for force_engine in [false, true] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(
                "PRAGMA foreign_keys=ON;
                 CREATE TABLE parent(id INTEGER PRIMARY KEY);
                 INSERT INTO parent VALUES(1);
                 CREATE TABLE item(id INTEGER PRIMARY KEY, owner INTEGER REFERENCES parent(id), value TEXT);
                 INSERT INTO item VALUES(1,1,'start'),(2,1,'start'),(3,1,'start'),
                                        (4,1,'start'),(5,1,'start'),(6,1,'start');",
            )
            .unwrap();
            if force_engine {
                db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok)))
                    .unwrap();
            }
            let mut stmt = db
                .prepare(
                    "INSERT INTO item(id,owner,value) VALUES(?1,1,'one'),(?2,1,'two')
                     RETURNING id AS written,owner;",
                )
                .unwrap();
            assert_eq!(stmt.c_program_for_testing().is_some(), !force_engine);

            stmt.bind(1, Value::Integer(10)).unwrap();
            stmt.bind(2, Value::Integer(11)).unwrap();
            assert!(matches!(stmt.step().unwrap(), StepResult::Row(_)));
            assert_eq!(
                stmt.last_execution_path(),
                if force_engine { "engine" } else { "vdbe" }
            );
            assert_eq!(stmt.machine_stmt_status(VM_STEP, true), 78);
            assert_eq!(stmt.machine_stmt_status(VM_STEP, false), 0);
            assert!(matches!(stmt.step().unwrap(), StepResult::Row(_)));
            assert_eq!(stmt.machine_stmt_status(VM_STEP, false), 4);
            stmt.reset().unwrap();
            assert_eq!(stmt.machine_stmt_status(VM_STEP, false), 4);

            stmt.bind(1, Value::Integer(12)).unwrap();
            stmt.bind(2, Value::Integer(13)).unwrap();
            assert!(matches!(stmt.step().unwrap(), StepResult::Row(_)));
            assert_eq!(stmt.machine_stmt_status(VM_STEP, false), 82);
            assert!(matches!(stmt.step().unwrap(), StepResult::Row(_)));
            assert_eq!(stmt.machine_stmt_status(VM_STEP, false), 86);
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            assert_eq!(stmt.machine_stmt_status(VM_STEP, true), 88);
            assert_eq!(stmt.machine_stmt_status(VM_STEP, false), 0);
        }
    }

    /// The direct point `UPDATE` / `DELETE` plans must be indistinguishable from the VDBE
    /// programs they shadow: same outcome and error per statement, same `changes()` /
    /// `total_changes()`, same progress-tick count, same table and index contents. One
    /// connection runs the plans; the other has a (never firing) progress handler installed,
    /// which routes every statement through the VDBE program.
    ///
    /// Covers bound parameters and literals of every type (column affinity, NOT NULL, rowid keys
    /// given as text / real / NULL / blob), missing rows, rows on overflow pages (old or new),
    /// rows shorter than the table (`ALTER TABLE ADD COLUMN`), NOCASE / DESC / rowid index
    /// columns, explicit transactions and savepoints with rollbacks, a `SELECT` being stepped
    /// on the same table, and schema changes (index, trigger, dropped index) under statements
    /// that stay prepared.
    #[test]
    fn point_update_delete_plans_match_vdbe_programs() {
        let _off = vdbe_host::ForceMachine::off();
        #[derive(Clone, Copy, PartialEq, Eq, Debug)]
        enum Plan {
            Update,
            Delete,
            None,
        }
        fn next(state: &mut u64) -> u64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        }
        /// A value of any type; text / blob stay short (they may land in indexed columns).
        fn value(state: &mut u64) -> Value {
            let r = next(state);
            let ints: [i64; 10] = [
                0,
                1,
                -1,
                100,
                -129,
                40_000,
                -9_000_000,
                3_000_000_000,
                150_000_000_000_000,
                i64::MIN,
            ];
            match (r >> 8) % 12 {
                0 => Value::Null,
                1..=3 => Value::Integer(ints[((r >> 16) % 10) as usize]),
                4 => Value::Integer(((r >> 16) % 50) as i64),
                5 => Value::Real([1.5, -0.0, 3.0, -2.25, 1e300][((r >> 16) % 5) as usize]),
                6 => Value::Text(
                    [
                        "12", " 7 ", "1e2", "abc", "ABC", "", "h\u{e9}", "0x10", "-3.0",
                    ][((r >> 16) % 9) as usize]
                        .to_owned(),
                ),
                7 => Value::Text(format!("C-{:04}", (r >> 16) % 40)),
                8 => Value::Text("x".repeat(((r >> 16) % 40) as usize)),
                9 => Value::Blob(vec![(r >> 16) as u8; ((r >> 24) % 5) as usize]),
                _ => Value::Integer(((r >> 16) % 10_000) as i64),
            }
        }
        /// A value for non-indexed columns: often long enough to push the row (or, on small
        /// pages, the value alone) onto overflow pages.
        fn wide_value(state: &mut u64, page_size: u32) -> Value {
            let r = next(state);
            match (r >> 8) % 6 {
                0 => Value::Text("w".repeat(((r >> 16) % (2 * page_size as u64)) as usize)),
                1 => Value::Blob(vec![7u8; ((r >> 16) % (page_size as u64 / 2)) as usize]),
                2 => Value::Text("m".repeat(((r >> 16) % 200) as usize)),
                _ => value(state),
            }
        }
        fn key(state: &mut u64, n_rows: i64) -> Value {
            let r = next(state);
            let id = 1 + ((r >> 16) % (n_rows as u64 + 5)) as i64;
            match (r >> 8) % 16 {
                0 => Value::Null,
                1 => Value::Text(id.to_string()),
                2 => Value::Real(id as f64),
                3 => Value::Real(id as f64 + 0.5),
                4 => Value::Blob(vec![1]),
                5 => Value::Text("nope".to_owned()),
                6 => Value::Text(format!(" {id}.0 ")),
                _ => Value::Integer(id),
            }
        }

        const SCHEMA: &str =
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a, b TEXT, c REAL NOT NULL, d INT, e BLOB);
             CREATE INDEX t_ad ON t(a, d);
             CREATE INDEX t_b ON t(b COLLATE NOCASE);
             CREATE INDEX t_c ON t(c DESC, id, a);
             CREATE TABLE u(x NOT NULL, y);
             CREATE TABLE v(id INTEGER PRIMARY KEY, p UNIQUE, q);
             CREATE TABLE w(k INTEGER PRIMARY KEY, a, b);
             CREATE TABLE log(id, a);";
        // Rows of `w` written before this are two fields short of the table.
        const WIDEN_W: &str = "ALTER TABLE w ADD COLUMN z;
             ALTER TABLE w ADD COLUMN y TEXT;
             CREATE INDEX w_za ON w(z, a);";
        // ?1, ?2: short values; ?3: rowid key; ?4: wide value (never indexed).
        let statements: [(&str, Plan); 30] = [
            ("UPDATE t SET d = ?1, a = ?2 WHERE id = ?3", Plan::Update),
            ("UPDATE t SET b = ?1 WHERE id = ?3", Plan::Update),
            ("UPDATE t SET c = ?2 WHERE id = ?3", Plan::Update),
            (
                "UPDATE t SET e = ?4, c = ?2, b = ?1 WHERE rowid = ?3",
                Plan::Update,
            ),
            ("UPDATE t SET a = 7, d = 'seven' WHERE id = 5", Plan::Update),
            (
                "UPDATE t SET a = NULL, b = x'00ff', c = 2.5, d = TRUE WHERE id = '7'",
                Plan::Update,
            ),
            (
                "UPDATE t SET d = 3.0, a = '12', c = 4, b = 5 WHERE id = 9.0",
                Plan::Update,
            ),
            ("UPDATE t SET c = NULL WHERE id = ?3", Plan::Update),
            ("UPDATE t SET e = ?4 WHERE ?3 = id", Plan::Update),
            (
                "UPDATE t SET e = ?4, d = ?1 WHERE _rowid_ = ?3",
                Plan::Update,
            ),
            ("DELETE FROM t WHERE id = ?3", Plan::Delete),
            ("DELETE FROM t WHERE id = 11", Plan::Delete),
            ("DELETE FROM t WHERE rowid = '13'", Plan::Delete),
            ("DELETE FROM t WHERE 17.0 = id", Plan::Delete),
            ("UPDATE u SET x = ?1, y = ?4 WHERE rowid = ?3", Plan::Update),
            ("DELETE FROM u WHERE rowid = ?3", Plan::Delete),
            ("UPDATE v SET q = ?4 WHERE id = ?3", Plan::Update),
            ("DELETE FROM v WHERE id = ?3", Plan::Delete),
            ("UPDATE w SET a = ?1 WHERE k = ?3", Plan::Update),
            ("UPDATE w SET z = ?2, b = ?4 WHERE k = ?3", Plan::Update),
            ("UPDATE w SET y = ?1 WHERE k = ?3", Plan::Update),
            ("DELETE FROM w WHERE k = ?3", Plan::Delete),
            // Shapes a point plan must not be attached to.
            ("UPDATE v SET p = ?1 WHERE id = ?3", Plan::None),
            ("UPDATE t SET d = d + 1 WHERE id = ?3", Plan::None),
            (
                "UPDATE t SET a = ?1 WHERE id = ?3 AND d IS NOT NULL",
                Plan::None,
            ),
            ("UPDATE OR REPLACE t SET a = ?1 WHERE id = ?3", Plan::None),
            ("DELETE FROM t WHERE id = ?3 + 0", Plan::None),
            // Refills, so that the tables do not drain.
            (
                "INSERT OR IGNORE INTO t VALUES (?3, ?1, ?2, 0.5, ?2, ?4)",
                Plan::None,
            ),
            ("INSERT OR IGNORE INTO v VALUES (?3, ?3, ?4)", Plan::None),
            (
                "INSERT OR IGNORE INTO w(k, a, b) VALUES (?3, ?1, ?2)",
                Plan::None,
            ),
        ];
        let dumps = [
            "SELECT * FROM t ORDER BY id",
            "SELECT id FROM t ORDER BY a, d, id",
            "SELECT id FROM t ORDER BY b COLLATE NOCASE, id",
            "SELECT id FROM t ORDER BY c DESC, id, a",
            "SELECT rowid, * FROM u ORDER BY rowid",
            "SELECT * FROM v ORDER BY id",
            "SELECT k FROM v, w WHERE k = id AND p IS q ORDER BY p",
            "SELECT * FROM w ORDER BY k",
            "SELECT k FROM w ORDER BY z, a, k",
            "SELECT count(*), total(id), group_concat(a) FROM log",
            "PRAGMA integrity_check",
        ];
        let tx_controls = [
            "BEGIN",
            "COMMIT",
            "ROLLBACK",
            "SAVEPOINT s1",
            "RELEASE s1",
            "ROLLBACK TO s1",
            "COMMIT",
            "SAVEPOINT s2",
        ];
        // Applied one after another while the statements stay prepared.
        let schema_changes = [
            "CREATE INDEX t_d ON t(d, b)",
            "CREATE TRIGGER t_au AFTER UPDATE OF a ON t BEGIN INSERT INTO log VALUES (old.id, new.a); END",
            "DROP INDEX t_ad",
            "DROP TRIGGER t_au",
        ];

        for (page_size, n_rows, auto_vacuum) in [
            (4096u32, 600i64, false),
            (512, 300, false),
            (1024, 40, true),
            (65_536, 200, false),
        ] {
            let plan_conn = Connection::open_in_memory().unwrap();
            let vdbe_conn = Connection::open_in_memory().unwrap();
            let conns = [&plan_conn, &vdbe_conn];
            let mut seed = 0x51_7C_C1_B7_27_22_0A_95u64 ^ u64::from(page_size);
            for conn in conns {
                conn.execute_batch(&format!(
                    "PRAGMA page_size={page_size}; PRAGMA auto_vacuum={};",
                    u8::from(auto_vacuum)
                ))
                .unwrap();
                conn.execute_batch(SCHEMA).unwrap();
            }
            for id in 1..=n_rows {
                let params = [
                    Value::Integer(id),
                    value(&mut seed),
                    value(&mut seed),
                    Value::Real(id as f64 / 4.0),
                    value(&mut seed),
                    wide_value(&mut seed, page_size),
                ];
                for conn in conns {
                    conn.query("INSERT INTO t VALUES (?1, ?2, ?3, ?4, ?5, ?6)", &params)
                        .unwrap();
                    // `u.x` is NOT NULL: a NULL here is simply skipped on both connections.
                    conn.query(
                        "INSERT INTO u VALUES (?1, ?2)",
                        &[params[1].clone(), params[5].clone()],
                    )
                    .ok();
                    conn.query(
                        "INSERT INTO v VALUES (?1, ?1, ?2)",
                        &[params[0].clone(), params[5].clone()],
                    )
                    .unwrap();
                    conn.query("INSERT INTO w VALUES (?1, ?2, ?3)", &params[..3])
                        .unwrap();
                }
            }
            for conn in conns {
                conn.execute_batch(WIDEN_W).unwrap();
            }
            vdbe_conn
                .progress_handler(i32::MAX, Some(Box::new(|| false)))
                .unwrap();

            let mut plan_stmts: Vec<Statement> = statements
                .iter()
                .map(|(sql, _)| plan_conn.prepare(sql).unwrap())
                .collect();
            let mut vdbe_stmts: Vec<Statement> = statements
                .iter()
                .map(|(sql, _)| vdbe_conn.prepare(sql).unwrap())
                .collect();
            for (stmt, (sql, expect)) in plan_stmts.iter().zip(statements) {
                let got = match stmt.compiled_vdbe.as_deref() {
                    Some(prog) if prog.rowid_point_update().is_some() => Plan::Update,
                    Some(prog) if prog.rowid_point_delete().is_some() => Plan::Delete,
                    _ => Plan::None,
                };
                assert_eq!(got, expect, "point plan of {sql}");
            }
            let mut plan_readers: Vec<Statement> = Vec::new();
            let mut vdbe_readers: Vec<Statement> = Vec::new();
            for sql in ["SELECT id, a, d FROM t ORDER BY id", "SELECT k, z FROM w"] {
                plan_readers.push(plan_conn.prepare(sql).unwrap());
                vdbe_readers.push(vdbe_conn.prepare(sql).unwrap());
            }

            let plan_runs_before = POINT_DML_PLAN_RUNS.with(std::cell::Cell::get);
            let mut rows_changed = 0u64;
            let mut readers_open = false;
            let n_ops = 9_000u32;
            for op in 0..n_ops {
                let r = next(&mut seed);
                if r.is_multiple_of(97) {
                    let sql = tx_controls[((r >> 8) % tx_controls.len() as u64) as usize];
                    let a = plan_conn.execute_batch(sql).map_err(|e| e.to_string());
                    let b = vdbe_conn.execute_batch(sql).map_err(|e| e.to_string());
                    assert_eq!(a, b, "op {op}: {sql}");
                    continue;
                }
                if r.is_multiple_of(if readers_open { 151 } else { 1_201 }) {
                    // Start (or finish) scans that stay open across the following statements.
                    for (readers, label) in
                        [(&mut plan_readers, "plan"), (&mut vdbe_readers, "vdbe")]
                    {
                        for reader in readers.iter_mut() {
                            if readers_open {
                                reader.reset().unwrap();
                            } else {
                                assert!(
                                    matches!(reader.step(), Ok(StepResult::Row(_))),
                                    "{label} reader"
                                );
                            }
                        }
                    }
                    readers_open = !readers_open;
                    continue;
                }
                if readers_open && r.is_multiple_of(7) {
                    let mut seen = Vec::new();
                    for readers in [&mut plan_readers, &mut vdbe_readers] {
                        for reader in readers.iter_mut() {
                            seen.push(match reader.step() {
                                Ok(StepResult::Row(row)) => Ok(Some(row.get(0).cloned())),
                                Ok(StepResult::Done) => Ok(None),
                                Err(e) => Err(e.to_string()),
                            });
                        }
                    }
                    let (plan_seen, vdbe_seen) = seen.split_at(plan_readers.len());
                    assert_eq!(plan_seen, vdbe_seen, "op {op}: open scans diverged");
                }
                if op > n_ops / 2 && (op - n_ops / 2).is_multiple_of(n_ops / 10) {
                    let idx = ((op - n_ops / 2) / (n_ops / 10)) as usize - 1;
                    if let Some(sql) = schema_changes.get(idx) {
                        // DDL on a table with a scan in progress is refused (SQLITE_LOCKED).
                        if readers_open {
                            for reader in plan_readers.iter_mut().chain(&mut vdbe_readers) {
                                reader.reset().unwrap();
                            }
                            readers_open = false;
                        }
                        for conn in conns {
                            conn.execute_batch(sql).unwrap();
                        }
                    }
                }
                let which = ((r >> 8) % statements.len() as u64) as usize;
                let sql = statements[which].0;
                let params = [
                    value(&mut seed),
                    value(&mut seed),
                    key(&mut seed, n_rows),
                    wide_value(&mut seed, page_size),
                ];
                let ticks_before = (
                    plan_conn.progress_op_count().unwrap(),
                    vdbe_conn.progress_op_count().unwrap(),
                );
                let mut outcomes = Vec::new();
                for (conn, stmts) in [(&plan_conn, &mut plan_stmts), (&vdbe_conn, &mut vdbe_stmts)]
                {
                    let stmt = &mut stmts[which];
                    for (i, p) in params.iter().enumerate() {
                        if sql.contains(&format!("?{}", i + 1)) {
                            stmt.bind(i + 1, p.clone()).unwrap();
                        }
                    }
                    let res = stmt
                        .step()
                        .map(|r| matches!(r, StepResult::Done))
                        .map_err(|e| (e.extended_code, e.to_string()));
                    stmt.reset().ok();
                    outcomes.push((res, conn.changes(), conn.total_changes()));
                }
                assert_eq!(outcomes[0], outcomes[1], "op {op}: {sql} with {params:?}");
                if statements[which].1 != Plan::None {
                    assert_eq!(
                        plan_conn.progress_op_count().unwrap() - ticks_before.0,
                        vdbe_conn.progress_op_count().unwrap() - ticks_before.1,
                        "op {op}: tick count of {sql} with {params:?}"
                    );
                }
                if outcomes[0].0.is_ok() {
                    rows_changed += outcomes[0].1;
                }
                if op % 500 == 499 || op + 1 == n_ops {
                    for sql in dumps {
                        let a = plan_conn.query(sql, &[]).unwrap().rows;
                        let b = vdbe_conn.query(sql, &[]).unwrap().rows;
                        assert_eq!(a, b, "{sql} after op {op}");
                    }
                }
            }
            assert!(rows_changed > 1_500, "only {rows_changed} rows changed");
            let plan_runs = POINT_DML_PLAN_RUNS.with(std::cell::Cell::get) - plan_runs_before;
            // (On 64 KiB pages only statements that find no row are completed by a plan.)
            assert!(
                plan_runs > 3_000,
                "only {plan_runs} statements took a point plan"
            );
            drop((plan_readers, vdbe_readers));
            for conn in conns {
                while conn.execute_batch("COMMIT").is_ok() {}
                let ok = conn
                    .query_row("PRAGMA integrity_check", &[])
                    .unwrap()
                    .unwrap();
                assert_eq!(ok.get(0), Some(&Value::Text("ok".to_owned())));
            }
        }
    }

    /// The integer row kernel of the covering-index aggregate plans (and the integer range
    /// probe of the index seek under them) must be invisible: for every statement and binding,
    /// the plan with its kernel and the same plan with the kernel removed (every row through
    /// the general row code) return the same rows or the same error. Where the result cannot
    /// depend on the order rows reach the aggregates (no i64 overflow), the generic executor
    /// (a connection with a progress handler never takes a fast-read plan) must agree too.
    ///
    /// Covers statements re-used across bindings of every type (INTEGER, REAL, numeric and
    /// other TEXT, BLOB, NULL, the i64 extremes), `=` / `<` / `<=` / `>` / `>=` / `!=` / `IS` /
    /// `BETWEEN` / `NOT BETWEEN`, `count` / `sum` / `total` / `avg` / `min` / `max` including
    /// integer overflow, rowid columns read from the index, a `DESC` index, group keys mixing
    /// `1`, `1.0`, text, blobs and NULL, rows that leave the kernel mid-scan (NULL / REAL /
    /// TEXT / BLOB values in otherwise integer columns), ranges that are empty, cover
    /// everything or end on duplicate keys, and 512-byte to 64 KiB pages (multi-level indexes).
    #[test]
    fn int_kernel_covering_aggregates_match_general_row_code() {
        let _off = vdbe_host::ForceMachine::off();
        fn next(state: &mut u64) -> u64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        }
        /// A value for an indexed column: mostly small integers.
        fn cell(state: &mut u64, span: u64, odd_per_64: u64, extremes: bool) -> Value {
            let r = next(state);
            if (r >> 40) % 64 >= odd_per_64 {
                return Value::Integer(((r >> 8) % span) as i64);
            }
            match (r >> 8) % if extremes { 8 } else { 6 } {
                0 | 1 => Value::Null,
                2 => Value::Real(((r >> 16) % span) as f64 + 0.5),
                3 => Value::Real(((r >> 16) % span) as f64),
                4 => Value::Text(["abc", "", "7x", "Z"][((r >> 16) % 4) as usize].to_owned()),
                5 => Value::Blob(vec![1u8; ((r >> 16) % 3) as usize]),
                6 => Value::Integer(
                    [i64::MAX, i64::MIN, i64::MAX / 2, -40_000, 1 << 40][((r >> 16) % 5) as usize],
                ),
                7 => Value::Integer(-(((r >> 16) % span) as i64)),
                _ => Value::Integer(-(((r >> 16) % span) as i64)),
            }
        }
        /// A comparison operand: mostly integers in (and just around) the stored range.
        fn operand(state: &mut u64, span: u64) -> Value {
            let r = next(state);
            let i = ((r >> 8) % (span + 2)) as i64 - 1;
            match (r >> 40) % 24 {
                0 => Value::Null,
                1 => Value::Real(i as f64 + 0.5),
                2 => Value::Real(i as f64),
                3 => Value::Text(i.to_string()),
                4 => Value::Text("abc".to_owned()),
                5 => Value::Blob(vec![1]),
                6 => Value::Integer([i64::MAX, i64::MIN, i64::MAX / 2][((r >> 16) % 3) as usize]),
                _ => Value::Integer(i),
            }
        }

        const SCHEMA: &str = "CREATE TABLE t(id INTEGER PRIMARY KEY, g INT, s INT, x, y TEXT);
             CREATE INDEX t_gs ON t(g, s);
             CREATE INDEX t_xg ON t(x, g, id);
             CREATE TABLE u(a INTEGER, b INTEGER, c INTEGER, d);
             CREATE INDEX u_abc ON u(a, b, c);
             CREATE INDEX u_c_desc ON u(c DESC, a);";
        // (statement, must carry an integer kernel)
        let statements: [(&str, bool); 22] = [
            (
                "SELECT count(*), sum(s) FROM t WHERE g = ?1 AND s BETWEEN ?2 AND ?3",
                true,
            ),
            (
                "SELECT g, count(*), sum(s), avg(s) FROM t WHERE s > ?2 GROUP BY g ORDER BY g",
                true,
            ),
            (
                "SELECT g, count(*), total(s), min(s), max(s) FROM t \
                 WHERE s >= ?2 AND s < ?3 GROUP BY g ORDER BY g DESC",
                true,
            ),
            (
                "SELECT count(s), min(s), max(s), total(s), avg(s) FROM t WHERE g = ?1",
                true,
            ),
            (
                "SELECT count(*), sum(s), max(id), min(id) FROM t WHERE g = ?1 AND s > ?2",
                true,
            ),
            (
                "SELECT count(*), sum(s) FROM t WHERE g = ?1 AND s NOT BETWEEN ?2 AND ?3",
                true,
            ),
            (
                "SELECT count(*), count(s), sum(s) FROM t WHERE g IS ?1 AND s != ?2",
                true,
            ),
            (
                "SELECT count(*), sum(s) FROM t WHERE g = ?1 AND s <= ?3 AND ?2 <= s",
                true,
            ),
            (
                "SELECT g, count(*), sum(s) FROM t WHERE s BETWEEN ?2 AND ?3 GROUP BY g",
                true,
            ),
            ("SELECT g, max(s), min(s), count(g) FROM t GROUP BY g", true),
            (
                "SELECT count(*), sum(b), sum(c) FROM u WHERE a = ?1 AND b >= ?2",
                true,
            ),
            (
                "SELECT count(*), total(b), avg(c), min(c), max(b) FROM u WHERE a = ?1 AND b = ?2",
                true,
            ),
            (
                "SELECT a, sum(b), total(b), avg(c), count(c) FROM u WHERE c != ?2 GROUP BY a",
                true,
            ),
            (
                "SELECT a, sum(c), count(*) FROM u WHERE b < ?3 GROUP BY a ORDER BY a DESC",
                true,
            ),
            (
                "SELECT c, count(*), sum(a) FROM u INDEXED BY u_c_desc GROUP BY c ORDER BY c DESC",
                true,
            ),
            (
                "SELECT count(*), sum(a), max(a) FROM u INDEXED BY u_c_desc WHERE c = ?2 AND a > ?1",
                true,
            ),
            (
                "SELECT x, count(*), sum(g), min(id) FROM t INDEXED BY t_xg \
                 WHERE g < ?1 GROUP BY x ORDER BY x",
                true,
            ),
            (
                "SELECT count(*), sum(g), sum(id) FROM t INDEXED BY t_xg WHERE x = ?1 AND g >= ?1",
                true,
            ),
            (
                "SELECT count(*), sum(s), total(g) FROM t INDEXED BY t_gs",
                true,
            ),
            // Shapes outside the kernel: they must simply keep working.
            (
                "SELECT count(*), sum(s) FROM t WHERE g = ?1 AND (s < ?2 OR s > ?3)",
                false,
            ),
            (
                "SELECT count(*), sum(s + 1) FROM t WHERE g = ?1 AND s BETWEEN ?2 AND ?3",
                false,
            ),
            (
                "SELECT count(*), sum(s) FROM t WHERE g = ?1 AND y BETWEEN ?2 AND ?3",
                false,
            ),
        ];

        type Outcome = std::result::Result<Vec<Vec<Value>>, (i32, String)>;
        fn run(stmt: &mut Statement, sql: &str, params: &[Value]) -> Outcome {
            for (i, p) in params.iter().enumerate() {
                if sql.contains(&format!("?{}", i + 1)) {
                    stmt.bind(i + 1, p.clone()).unwrap();
                }
            }
            let mut rows = Vec::new();
            let res = loop {
                match stmt.step() {
                    Ok(StepResult::Row(row)) => rows.push(row.into_values()),
                    Ok(StepResult::Done) => break Ok(rows),
                    Err(e) => break Err((e.extended_code, e.to_string())),
                }
            };
            stmt.reset().ok();
            res
        }

        // `extremes`: values near the i64 limits, so that sums overflow (then the outcome
        // depends on the order rows are aggregated in, which only the two plan variants share).
        for (page_size, n_rows, odd_per_64, extremes) in [
            (4096u32, 5_000u64, 2u64, true),
            (4096, 3_000, 2, false),
            (512, 2_000, 3, true),
            (512, 2_000, 4, false),
            (65_536, 1_500, 0, true),
            (1024, 1_000, 20, false),
            (4096, 0, 0, false),
            (512, 1, 0, false),
        ] {
            let kernel_conn = Connection::open_in_memory().unwrap();
            let general_conn = Connection::open_in_memory().unwrap();
            let generic_conn = Connection::open_in_memory().unwrap();
            let conns = [&kernel_conn, &general_conn, &generic_conn];
            let mut seed = 0x0D15_EA5E_F00D_4B1Du64 ^ (u64::from(page_size) << 20) ^ n_rows;
            for conn in conns {
                conn.execute_batch(&format!("PRAGMA page_size={page_size};"))
                    .unwrap();
                conn.execute_batch(SCHEMA).unwrap();
                conn.execute_batch("BEGIN").unwrap();
            }
            for id in 1..=n_rows {
                let t_row = [
                    Value::Integer(id as i64),
                    cell(&mut seed, 12, odd_per_64, extremes),
                    cell(&mut seed, 10_000, odd_per_64, extremes),
                    cell(&mut seed, 4, 24, extremes),
                    Value::Text(format!("y{}", id % 7)),
                ];
                // `u`: integers only, with sums that overflow i64 for some `a`.
                let r = next(&mut seed);
                let big = [i64::MAX / 2, i64::MAX / 3, i64::MIN / 2, 1 << 50];
                let u_row = [
                    Value::Integer(((r >> 8) % 9) as i64),
                    if extremes && (r >> 16).is_multiple_of(5) {
                        Value::Integer(big[((r >> 24) % 4) as usize])
                    } else {
                        Value::Integer(((r >> 24) % 300) as i64 - 20)
                    },
                    if extremes && (r >> 40).is_multiple_of(40) {
                        Value::Integer(i64::MAX - ((r >> 48) % 3) as i64)
                    } else {
                        Value::Integer(((r >> 48) % 50) as i64)
                    },
                    cell(&mut seed, 5, odd_per_64, extremes),
                ];
                for conn in conns {
                    conn.query("INSERT INTO t VALUES (?1, ?2, ?3, ?4, ?5)", &t_row)
                        .unwrap();
                    conn.query("INSERT INTO u VALUES (?1, ?2, ?3, ?4)", &u_row)
                        .unwrap();
                }
            }
            for conn in conns {
                conn.execute_batch("COMMIT").unwrap();
            }
            generic_conn
                .progress_handler(i32::MAX, Some(Box::new(|| false)))
                .unwrap();

            let mut stmts: Vec<[Statement; 3]> = statements
                .iter()
                .map(|(sql, _)| conns.map(|conn| conn.prepare(sql).unwrap()))
                .collect();
            for (trio, (sql, expect_kernel)) in stmts.iter_mut().zip(statements) {
                let plan = trio[0].compiled_fast_read.as_deref();
                assert_eq!(
                    plan.is_some_and(fast_read::FastReadPlan::has_int_kernel),
                    expect_kernel,
                    "integer kernel of {sql}"
                );
                // Same plan, every row through the general row code.
                let stripped = trio[1]
                    .compiled_fast_read
                    .as_deref()
                    .map(|p| Arc::new(p.without_int_kernel()));
                trio[1].compiled_fast_read = stripped;
            }

            let rows_before = fast_read::INT_KERNEL_ROWS.with(std::cell::Cell::get);
            let mut errors = 0u32;
            let mut nonempty = 0u32;
            for op in 0..700u32 {
                let which = (next(&mut seed) % statements.len() as u64) as usize;
                let sql = statements[which].0;
                let lo = operand(&mut seed, 10_000);
                let mut hi = operand(&mut seed, 10_000);
                if let (Value::Integer(a), Value::Integer(b)) = (&lo, &hi)
                    && !next(&mut seed).is_multiple_of(6)
                {
                    hi = Value::Integer((*a).max(*b));
                }
                let params = [operand(&mut seed, 12), lo, hi];
                let [k, g, v] = &mut stmts[which];
                let with_kernel = run(k, sql, &params);
                let without_kernel = run(g, sql, &params);
                let generic = run(v, sql, &params);
                assert_eq!(
                    with_kernel, without_kernel,
                    "op {op} page {page_size}: kernel vs general row code: {sql} with {params:?}"
                );
                if !extremes {
                    assert_eq!(
                        with_kernel, generic,
                        "op {op} page {page_size}: fast-read plan vs generic executor: {sql} with {params:?}"
                    );
                }
                match &with_kernel {
                    Err(_) => errors += 1,
                    Ok(rows) => {
                        if rows
                            .iter()
                            .any(|r| !matches!(r.first(), Some(Value::Integer(0))))
                        {
                            nonempty += 1;
                        }
                    }
                }
            }
            let (hits, misses) = fast_read::INT_KERNEL_ROWS.with(std::cell::Cell::get);
            let (hits, misses) = (hits - rows_before.0, misses - rows_before.1);
            if n_rows >= 1_000 {
                assert!(hits > 50_000, "page {page_size}: only {hits} kernel rows");
                assert!(
                    nonempty > 250,
                    "page {page_size}: only {nonempty} non-empty results"
                );
                if extremes {
                    assert!(
                        errors > 5,
                        "page {page_size}: only {errors} overflow errors"
                    );
                } else {
                    assert_eq!(errors, 0, "page {page_size}: unexpected errors");
                }
                if odd_per_64 > 0 {
                    assert!(
                        misses > 3_000,
                        "page {page_size}: only {misses} fallback rows"
                    );
                }
            }
        }
    }

    /// Streaming aggregate plans over a non-covering index scan must visit rows in index order
    /// (ascending groups, per-group rowid order here) and group `1` with `1.0`.
    #[test]
    fn fast_aggregate_over_non_covering_index_scan_and_mixed_numeric_group_keys() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE j(id INTEGER PRIMARY KEY, b, p, r REAL);
             CREATE INDEX j_b ON j(b, id);
             INSERT INTO j VALUES
               (1, 1,    '{\"v\":1,\"a\":true}',     0.5),
               (2, 1.0,  '{\"v\":2.5,\"a\":true}',   0.25),
               (3, 0,    '{\"v\":\"7\",\"a\":false}', 1.0),
               (4, NULL, '{\"v\":4,\"a\":true}',     2.0),
               (5, 'x',  '{\"a\":true}',             3.0),
               (6, 1,    jsonb('{\"v\":10,\"a\":1}'), 4.0),
               (7, 0,    '{\"v\":3,\"a\":true}',     5.0);",
        )
        .unwrap();
        let rows = |sql: &str| -> Vec<Vec<Value>> {
            conn.query(sql, &[])
                .unwrap()
                .rows
                .into_iter()
                .map(Row::into_values)
                .collect()
        };
        let text = |s: &str| Value::Text(s.to_owned());

        assert_eq!(
            rows(
                "SELECT b, count(*), sum(p ->> '$.v'), group_concat(id) FROM j \
                  WHERE (p ->> '$.a') = 1 GROUP BY b ORDER BY b"
            ),
            vec![
                vec![Value::Null, Value::Integer(1), Value::Integer(4), text("4")],
                vec![
                    Value::Integer(0),
                    Value::Integer(1),
                    Value::Integer(3),
                    text("7")
                ],
                vec![
                    Value::Integer(1),
                    Value::Integer(3),
                    Value::Real(13.5),
                    text("1,2,6")
                ],
                vec![text("x"), Value::Integer(1), Value::Null, text("5")],
            ]
        );
        let counts = vec![
            vec![Value::Null, Value::Integer(1)],
            vec![Value::Integer(0), Value::Integer(2)],
            vec![Value::Integer(1), Value::Integer(3)],
            vec![text("x"), Value::Integer(1)],
        ];
        assert_eq!(
            rows("SELECT b, count(p) FROM j INDEXED BY j_b GROUP BY b"),
            counts
        );
        assert_eq!(
            rows("SELECT b, count(p) FROM j NOT INDEXED GROUP BY b ORDER BY b"),
            counts
        );
        assert_eq!(
            rows(
                "SELECT count(*), sum(r), group_concat(id) FROM j INDEXED BY j_b \
                  WHERE p IS NOT NULL"
            ),
            vec![vec![
                Value::Integer(7),
                Value::Real(15.75),
                text("4,3,7,1,2,6,5")
            ]]
        );

        conn.execute("INSERT INTO j VALUES (8, 0, '{\"v\":1,', 6.0)")
            .unwrap();
        let err = conn
            .query(
                "SELECT b, sum(p ->> '$.v') FROM j GROUP BY b ORDER BY b",
                &[],
            )
            .unwrap_err();
        assert_eq!(err.message, "malformed JSON");
    }

    #[test]
    fn multi_db_attach_detach_temp_ddl_dml_tx_and_pragmas_smoke() {
        let vfs = Arc::new(MemoryVfs::new());
        let opts = ConnectionOpenOptions {
            uri: true,
            ..ConnectionOpenOptions::default()
        };
        let conn = Connection::open_with_vfs_and_options(
            vfs.clone(),
            Some(Path::new("/main.db")),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
            opts,
        )
        .unwrap();

        assert_eq!(conn.db_filename("main"), Some(PathBuf::from("/main.db")));
        assert_eq!(conn.db_filename("temp"), None);
        assert_eq!(conn.attached_limit(), 10);
        assert_eq!(conn.set_attached_limit(-1), 10);
        assert_eq!(conn.set_attached_limit(2), 10);
        assert_eq!(conn.attached_limit(), 2);

        // Unopened `temp` cannot be attached over ("already in use"), and DETACH before open says "no such database"
        assert_eq!(
            conn.execute("ATTACH ':memory:' AS TEMP;")
                .unwrap_err()
                .message,
            "database TEMP is already in use"
        );
        assert_eq!(
            conn.execute("DETACH Temp;").unwrap_err().message,
            "no such database: Temp"
        );
        assert_eq!(
            conn.execute("DETACH Main;").unwrap_err().message,
            "cannot detach database Main"
        );

        // Lazy temp open + TEMP shadowing main + attached
        conn.execute(
            "CREATE TABLE shared(src TEXT, v INT);
             INSERT INTO shared VALUES ('main', 1);
             CREATE TEMP TABLE shared(src TEXT, v INT);
             INSERT INTO shared VALUES ('temp', 2);",
        )
        .unwrap();
        assert_eq!(
            conn.execute("DETACH Temp;").unwrap_err().message,
            "cannot detach database Temp"
        );

        // 9000-char URI with mode=memory + disk-backed aux1 via VFS
        let long_uri = format!("file:/{}/memdb?mode=memory", "a".repeat(9000));
        let mut att = conn.prepare("ATTACH ?1 AS aux_mem;").unwrap();
        att.bind(1, Value::Text(long_uri)).unwrap();
        assert_eq!(att.step().unwrap(), StepResult::Done);
        // ATTACH expires itself on V1 if re-stepped? On V2 prepare() it reprepares cleanly; check attached_limit(2):
        conn.execute("ATTACH '/aux1.db' AS aux1;").unwrap();
        assert_eq!(
            conn.execute("ATTACH ':memory:' AS over_limit;")
                .unwrap_err()
                .message,
            "too many attached databases - max 2"
        );
        conn.set_attached_limit(10);
        assert_eq!(conn.db_filename("aux1"), Some(PathBuf::from("/aux1.db")));
        assert_eq!(conn.db_filename("aux_mem"), None);

        // Per-DB AUTOINCREMENT & cross-DB query/DML + strict intra-DB FK isolation
        conn.execute(
            "CREATE TABLE aux1.items(id INTEGER PRIMARY KEY AUTOINCREMENT, label TEXT UNIQUE);
             INSERT INTO aux1.items(label) VALUES ('a1'), ('a2');
             CREATE TABLE aux_mem.mirror(id INT, src TEXT);
             INSERT INTO aux_mem.mirror SELECT v, src FROM main.shared;",
        )
        .unwrap();
        let seq_cnt = conn
            .query_row(
                "SELECT seq FROM aux1.sqlite_sequence WHERE name='items';",
                &[],
            )
            .unwrap()
            .unwrap();
        assert_eq!(seq_cnt.get_i64(0), Some(2));

        // Shadow resolution: unqualified `shared` hits `temp`, `main.shared` hits `main`
        assert_eq!(
            conn.query_row("SELECT src FROM shared;", &[])
                .unwrap()
                .unwrap()
                .get_str(0),
            Some("temp")
        );
        assert_eq!(
            conn.query_row("SELECT src FROM main.shared;", &[])
                .unwrap()
                .unwrap()
                .get_str(0),
            Some("main")
        );

        // Idle/reset Statement does NOT block DETACH, active stepped Statement DOES block DETACH with SQLITE_ERROR!
        let mut s_aux = conn
            .prepare("SELECT id, label FROM aux1.items ORDER BY id;")
            .unwrap();
        assert!(matches!(s_aux.step().unwrap(), StepResult::Row(_)));
        let det_locked = conn.execute("DETACH aux1;").unwrap_err();
        assert_eq!(det_locked.code, ErrorCode::Error);
        assert_eq!(det_locked.message, "database aux1 is locked");
        s_aux.reset().unwrap();

        // Slot collapse: DETACH aux_mem (slot 2) shifts aux1 from slot 3 -> slot 2 seamlessly!
        conn.execute("DETACH aux_mem;").unwrap();
        let rows = s_aux.collect_rows().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].get_str(1), Some("a1"));

        // Multi-DB BEGIN + subsavepoint statement abort preserves outer transaction across both DBs!
        conn.execute("BEGIN;").unwrap();
        conn.execute("INSERT INTO main.shared VALUES ('main2', 10);")
            .unwrap();
        conn.execute("INSERT INTO aux1.items(label) VALUES ('a3');")
            .unwrap();
        //Untouched newly attached DB inside BEGIN can be detached, touched aux1 cannot!
        conn.execute("ATTACH ':memory:' AS transient_db;").unwrap();
        conn.execute("DETACH transient_db;").unwrap();
        assert_eq!(
            conn.execute("DETACH aux1;").unwrap_err().message,
            "database aux1 is locked"
        );
        // Failing multi-row INSERT on aux1 rolls back ONLY this statement on aux1, keeping 'main2' and 'a3' alive!
        let dup_err = conn
            .execute("INSERT INTO aux1.items(label) VALUES ('a4_temp'), ('a1');")
            .unwrap_err();
        assert_eq!(dup_err.code, ErrorCode::Constraint);
        assert!(!conn.is_autocommit());
        conn.execute("COMMIT;").unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM main.shared;", &[])
                .unwrap()
                .unwrap()
                .get_i64(0),
            Some(2)
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM aux1.items;", &[])
                .unwrap()
                .unwrap()
                .get_i64(0),
            Some(3)
        );

        // Commit hook returning true aborts with SQLITE_CONSTRAINT_COMMITHOOK and rolls back BOTH DBs atomically!
        conn.commit_hook(Some(Box::new(|| true))).unwrap();
        conn.execute("BEGIN; INSERT INTO main.shared VALUES ('hook_m', 99); INSERT INTO aux1.items(label) VALUES ('hook_a');")
            .unwrap();
        let hk_err = conn.execute("COMMIT;").unwrap_err();
        assert_eq!(hk_err.code, ErrorCode::Constraint);
        assert_eq!(
            hk_err.extended_code,
            sqliters_types::extended::SQLITE_CONSTRAINT_COMMITHOOK
        );
        assert!(conn.is_autocommit());
        conn.commit_hook(None).unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM main.shared;", &[])
                .unwrap()
                .unwrap()
                .get_i64(0),
            Some(2)
        );
        assert_eq!(
            conn.query_row("SELECT count(*) FROM aux1.items;", &[])
                .unwrap()
                .unwrap()
                .get_i64(0),
            Some(3)
        );

        // Pragmas & VACUUM aux1 + VACUUM aux1 INTO
        let db_list = conn.query("PRAGMA database_list;", &[]).unwrap();
        assert_eq!(db_list.rows.len(), 3); // main (0), temp (1), aux1 (2)
        let lock_st = conn.query("PRAGMA lock_status;", &[]).unwrap();
        assert_eq!(lock_st.rows.len(), 3);
        let ic = conn.query("PRAGMA integrity_check;", &[]).unwrap();
        assert_eq!(ic.rows[0].get_str(0), Some("ok"));
        conn.execute("VACUUM aux1;").unwrap();
        conn.execute("VACUUM aux1 INTO '/aux1_copy.db';").unwrap();
        conn.execute("ATTACH '/aux1_copy.db' AS copy_db;").unwrap();
        assert_eq!(
            conn.query_row("SELECT count(*) FROM copy_db.items;", &[])
                .unwrap()
                .unwrap()
                .get_i64(0),
            Some(3)
        );
    }

    /// The R-Tree module mutates cached nodes in place, keeps a cached bounding box per node and
    /// undoes failed statements / savepoints from small undo records. The tree that leaves
    /// behind must be the tree a cold cache computes.
    ///
    /// Connection `warm` runs every batch of statements inside one transaction (the cache stays
    /// dirty, so the in-place / incremental paths do all the work). Connection `cold` runs the
    /// same statements but reads a shadow table directly after each one, which flushes the
    /// module and drops its cache: every statement there starts from freshly decoded nodes.
    /// Each statement must have the same outcome on both; after each batch the two trees must
    /// be the same tree (same cells in the same order in every node, walking down from the
    /// root; node numbers are not compared because the number given to a new node depends on
    /// whether a node deleted by the same statement has reached the shadow table yet) and the
    /// rowid table must hold the same rows, `rtreecheck` must pass, a failed statement must
    /// leave the table as it was, and bounding-box aggregates (prepared once, re-bound every
    /// time) must equal a brute-force evaluation over the table's rows.
    #[test]
    fn rtree_warm_cache_tree_matches_cold_cache_tree() {
        fn next(state: &mut u64) -> u64 {
            *state ^= *state << 13;
            *state ^= *state >> 7;
            *state ^= *state << 17;
            *state
        }
        type Outcome = std::result::Result<Vec<Vec<Value>>, (i32, String)>;
        fn run(stmt: &mut Statement, params: &[Value]) -> Outcome {
            for (i, p) in params.iter().enumerate() {
                stmt.bind(i + 1, p.clone()).unwrap();
            }
            let mut rows = Vec::new();
            let res = loop {
                match stmt.step() {
                    Ok(StepResult::Row(row)) => rows.push(row.into_values()),
                    Ok(StepResult::Done) => break Ok(rows),
                    Err(e) => break Err((e.extended_code, e.to_string())),
                }
            };
            stmt.reset().ok();
            res
        }
        fn num(v: &Value) -> f64 {
            match v {
                Value::Integer(i) => *i as f64,
                Value::Real(r) => *r,
                other => panic!("non-numeric coordinate {other:?}"),
            }
        }
        /// One box: `2 * n_dim` coordinate values (`bad`: first dimension has min > max).
        fn coords(state: &mut u64, n_dim: usize, span: u64, bad: bool) -> Vec<Value> {
            let mut out = Vec::with_capacity(n_dim * 2);
            for d in 0..n_dim {
                let r = next(state);
                let lo = ((r >> 8) % span) as i64;
                let w = match (r >> 40) % 8 {
                    0 | 1 => 0,
                    2 | 3 => 1,
                    4 => 7,
                    5 => (span / 16) as i64,
                    6 => (span / 4) as i64,
                    _ => 3,
                };
                let (lo, hi) = if bad && d == 0 {
                    (lo + w + 5, lo)
                } else {
                    (lo, lo + w)
                };
                if (r >> 52).is_multiple_of(4) {
                    out.push(Value::Real(lo as f64 + 0.25));
                    out.push(Value::Real(hi as f64 + 0.75));
                } else if (r >> 52) % 4 == 1 {
                    out.push(Value::Real(lo as f64));
                    out.push(Value::Integer(hi));
                } else {
                    out.push(Value::Integer(lo));
                    out.push(Value::Integer(hi));
                }
            }
            out
        }

        /// The tree as (level, cell bytes) in depth-first cell order; child pointers left out.
        fn tree_shape(conn: &Connection, n_dim: usize) -> Vec<(u16, Vec<u8>)> {
            fn walk(
                nodes: &HashMap<i64, Vec<u8>>,
                nodeno: i64,
                level: u16,
                cell_len: usize,
                out: &mut Vec<(u16, Vec<u8>)>,
            ) {
                let data = &nodes[&nodeno];
                let n_cell = usize::from(u16::from_be_bytes([data[2], data[3]]));
                for cell in data[4..4 + n_cell * cell_len].chunks_exact(cell_len) {
                    if level == 0 {
                        out.push((0, cell.to_vec()));
                    } else {
                        out.push((level, cell[8..].to_vec()));
                        let child = i64::from_be_bytes(cell[..8].try_into().unwrap());
                        walk(nodes, child, level - 1, cell_len, out);
                    }
                }
            }
            let mut nodes = HashMap::new();
            for row in conn
                .query("SELECT nodeno, data FROM t_node", &[])
                .unwrap()
                .rows
            {
                let mut vals = row.into_values();
                let Some(Value::Blob(data)) = vals.pop() else {
                    panic!("node data is not a blob");
                };
                nodes.insert(vals[0].as_i64().unwrap(), data);
            }
            let depth = u16::from_be_bytes([nodes[&1][0], nodes[&1][1]]);
            let mut out = Vec::new();
            walk(&nodes, 1, depth, 8 + n_dim * 8, &mut out);
            out
        }

        let mut deepest = 0i64;
        for (module, n_dim, n_aux, page_size, n_batches, batch_ops, span) in [
            ("rtree", 2usize, 0usize, 4096u32, 14u64, 260u64, 2000u64),
            ("rtree", 1, 1, 512, 24, 60, 400),
            ("rtree_i32", 2, 0, 512, 24, 70, 300),
            ("rtree", 3, 2, 1024, 16, 80, 100),
            ("rtree_i32", 5, 0, 4096, 6, 120, 50),
            ("rtree", 2, 0, 512, 30, 50, 1_000_000),
        ] {
            let mut seed = 0x5EED_0FA7_7EE5_u64 ^ (u64::from(page_size) << 24) ^ (n_dim as u64);
            let warm = Connection::open_in_memory().unwrap();
            let cold = Connection::open_in_memory().unwrap();
            let conns = [&warm, &cold];
            let coord_cols: Vec<String> = (0..n_dim * 2).map(|i| format!("c{i}")).collect();
            let aux_cols: Vec<String> = (0..n_aux).map(|i| format!("+a{i}")).collect();
            let n_cols = 1 + n_dim * 2 + n_aux;
            for conn in conns {
                conn.execute_batch(&format!(
                    "PRAGMA page_size={page_size};
                     CREATE VIRTUAL TABLE t USING {module}(id, {}{}{});",
                    coord_cols.join(", "),
                    if n_aux > 0 { ", " } else { "" },
                    aux_cols.join(", "),
                ))
                .unwrap();
            }
            let ph = |from: usize| -> String {
                (from..from + n_cols)
                    .map(|i| format!("?{i}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            let mut bbox_sql = String::from(
                "SELECT count(*), coalesce(sum(id), 0) FROM t WHERE c1 >= ?1 AND c0 <= ?2",
            );
            if n_dim >= 2 {
                bbox_sql.push_str(" AND c3 >= ?3 AND c2 <= ?4");
            }
            let sqls: Vec<String> = vec![
                format!("INSERT INTO t VALUES ({})", ph(1)),
                format!("INSERT OR REPLACE INTO t VALUES ({})", ph(1)),
                format!(
                    "INSERT INTO t VALUES ({}), ({}), ({})",
                    ph(1),
                    ph(1 + n_cols),
                    ph(1 + 2 * n_cols)
                ),
                "UPDATE t SET c0 = ?1, c1 = ?2 WHERE id = ?3".to_owned(),
                "UPDATE t SET id = ?1 WHERE id = ?2".to_owned(),
                "UPDATE OR REPLACE t SET id = ?1 WHERE id = ?2".to_owned(),
                "DELETE FROM t WHERE id = ?1".to_owned(),
                "DELETE FROM t WHERE c0 >= ?1 AND c1 <= ?2".to_owned(),
                bbox_sql,
                "SELECT * FROM t".to_owned(),
                "SELECT count(*) FROM t_node".to_owned(),
            ];
            const BBOX: usize = 8;
            const ALL_ROWS: usize = 9;
            const SHADOW_READ: usize = 10;
            let mut stmts: Vec<[Statement; 2]> = sqls
                .iter()
                .map(|sql| conns.map(|conn| conn.prepare(sql).unwrap()))
                .collect();
            let id_span = (n_batches * batch_ops) as i64;
            let mut next_seq = 0i64;
            let aux_vals = |state: &mut u64| -> Vec<Value> {
                (0..n_aux)
                    .map(|_| match next(state) % 4 {
                        0 => Value::Null,
                        1 => Value::Integer((next(state) % 100) as i64),
                        2 => Value::Text("aux".repeat((next(state) % 40) as usize)),
                        _ => Value::Real(1.5),
                    })
                    .collect()
            };

            for batch in 0..n_batches {
                let rolled_back = batch % 5 == 3;
                let sp_at = (batch % 3 == 1).then_some(batch_ops / 3);
                for conn in conns {
                    conn.execute_batch("BEGIN").unwrap();
                }
                // Shrinking phases delete much more than they insert (condense / re-insert).
                let shrinking = batch % 7 == 5;
                for op in 0..batch_ops {
                    if Some(op) == sp_at {
                        for conn in conns {
                            conn.execute_batch("SAVEPOINT s").unwrap();
                        }
                    }
                    if sp_at.is_some_and(|at| op == at + batch_ops / 3) {
                        let sql = if batch % 2 == 1 {
                            "ROLLBACK TO s; RELEASE s"
                        } else {
                            "RELEASE s"
                        };
                        for conn in conns {
                            conn.execute_batch(sql).unwrap();
                        }
                    }
                    let r = next(&mut seed);
                    let some_id = |state: &mut u64| -> Value {
                        Value::Integer((next(state) % (id_span as u64 + 2)) as i64)
                    };
                    let new_id = |state: &mut u64, seq: &mut i64| -> Value {
                        match next(state) % 8 {
                            0 => Value::Null,
                            1..=3 => {
                                *seq += 1;
                                Value::Integer(id_span + *seq)
                            }
                            _ => Value::Integer((next(state) % (id_span as u64 + 2)) as i64),
                        }
                    };
                    let pick = (r >> 8) % 100;
                    let (which, params): (usize, Vec<Value>) =
                        if pick < if shrinking { 20 } else { 62 } {
                            let mut p = vec![new_id(&mut seed, &mut next_seq)];
                            p.extend(coords(&mut seed, n_dim, span, (r >> 32).is_multiple_of(40)));
                            p.extend(aux_vals(&mut seed));
                            (usize::from((r >> 20).is_multiple_of(6)), p)
                        } else if pick < if shrinking { 24 } else { 68 } {
                            let mut p = Vec::new();
                            for row in 0..3 {
                                p.push(new_id(&mut seed, &mut next_seq));
                                p.extend(coords(
                                    &mut seed,
                                    n_dim,
                                    span,
                                    row == 2 && (r >> 32).is_multiple_of(2),
                                ));
                                p.extend(aux_vals(&mut seed));
                            }
                            (2, p)
                        } else if pick < 76 {
                            let c = coords(&mut seed, 1, span, (r >> 32).is_multiple_of(30));
                            (3, vec![c[0].clone(), c[1].clone(), some_id(&mut seed)])
                        } else if pick < 82 {
                            let target = new_id(&mut seed, &mut next_seq);
                            (
                                4 + usize::from((r >> 20).is_multiple_of(2)),
                                vec![target, some_id(&mut seed)],
                            )
                        } else if pick < if shrinking { 97 } else { 99 } {
                            (6, vec![some_id(&mut seed)])
                        } else {
                            let lo = ((r >> 16) % span) as i64;
                            (
                                7,
                                vec![Value::Integer(lo), Value::Integer(lo + (span / 3) as i64)],
                            )
                        };
                    // Read on the cold connection only: a SELECT inside the transaction would
                    // flush the warm connection's module too (it holds the same rows).
                    let before = run(&mut stmts[ALL_ROWS][1], &[]).unwrap();
                    let [w_stmt, c_stmt] = &mut stmts[which];
                    let w_res = run(w_stmt, &params);
                    let c_res = run(c_stmt, &params);
                    assert_eq!(
                        w_res, c_res,
                        "{module} batch {batch} op {op}: {} {params:?}",
                        sqls[which]
                    );
                    assert_eq!(warm.changes(), cold.changes(), "{} {params:?}", sqls[which]);
                    if w_res.is_err() {
                        let mut after = run(&mut stmts[ALL_ROWS][0], &[]).unwrap();
                        let mut before = before;
                        let key = |row: &Vec<Value>| row[0].as_i64().unwrap();
                        before.sort_by_key(key);
                        after.sort_by_key(key);
                        assert_eq!(
                            before, after,
                            "failed statement changed the table: {}",
                            sqls[which]
                        );
                    }
                    // Flushes the cold connection's tree and drops its node cache.
                    run(&mut stmts[SHADOW_READ][1], &[]).unwrap();
                }
                let end = if rolled_back { "ROLLBACK" } else { "COMMIT" };
                for conn in conns {
                    conn.execute_batch(end).unwrap();
                }

                assert!(
                    tree_shape(&warm, n_dim) == tree_shape(&cold, n_dim),
                    "{module} dim {n_dim} page {page_size} batch {batch}: trees differ"
                );
                let rowid_rows = |conn: &Connection| -> Vec<Vec<Value>> {
                    conn.query("SELECT * FROM t_rowid ORDER BY rowid", &[])
                        .unwrap()
                        .rows
                        .into_iter()
                        .map(|row| {
                            let mut vals = row.into_values();
                            vals.remove(1); // the leaf's node number
                            vals
                        })
                        .collect()
                };
                assert!(
                    rowid_rows(&warm) == rowid_rows(&cold),
                    "{module} dim {n_dim} page {page_size} batch {batch}: rowid tables differ"
                );
                for conn in conns {
                    let chk = conn.query("SELECT rtreecheck('t')", &[]).unwrap();
                    assert_eq!(chk.rows[0].get_str(0), Some("ok"), "{module} batch {batch}");
                }
                let depth = warm
                    .query("SELECT rtreedepth(data) FROM t_node WHERE nodeno = 1", &[])
                    .unwrap()
                    .rows[0]
                    .get_i64(0)
                    .unwrap();
                deepest = deepest.max(depth);

                let all = run(&mut stmts[ALL_ROWS][0], &[]).unwrap();
                for q in 0..12u64 {
                    let r = next(&mut seed);
                    let mut bounds = Vec::new();
                    for d in 0..n_dim.min(2) {
                        let lo = ((r >> (8 + 20 * d)) % span) as i64;
                        let w = ((r >> 50) % (span / 2 + 1)) as i64;
                        if q % 3 == 0 {
                            bounds.push(Value::Integer(lo));
                            bounds.push(Value::Integer(lo + w));
                        } else {
                            bounds.push(Value::Real(lo as f64 + 0.5));
                            bounds.push(Value::Real((lo + w) as f64 + 0.5));
                        }
                    }
                    let mut want_n = 0i64;
                    let mut want_sum = 0i64;
                    for row in &all {
                        let hit = (0..n_dim.min(2)).all(|d| {
                            num(&row[2 + 2 * d]) >= num(&bounds[2 * d])
                                && num(&row[1 + 2 * d]) <= num(&bounds[2 * d + 1])
                        });
                        if hit {
                            want_n += 1;
                            want_sum += row[0].as_i64().unwrap();
                        }
                    }
                    for (ci, stmt) in stmts[BBOX].iter_mut().enumerate() {
                        let got = run(stmt, &bounds).unwrap();
                        assert_eq!(
                            got,
                            vec![vec![Value::Integer(want_n), Value::Integer(want_sum)]],
                            "{module} dim {n_dim} batch {batch} conn {ci} bounds {bounds:?}"
                        );
                    }
                }
            }
        }
        assert!(
            deepest >= 2,
            "no configuration reached a three-level tree (depth {deepest})"
        );
    }

    /// Several virtual tables written by the same transactions must leave the same database
    /// file behind every time. Their dirty state reaches the shadow tables when the transaction
    /// callbacks fan out over the participating tables, so that order decides which b-tree
    /// gets which page; it has to be the order in which the tables joined the transaction, not
    /// the iteration order of a hash map (each connection's registry hashes with its own
    /// random seed, so fresh connections inside one process do exercise that).
    #[test]
    fn multi_vtab_transactions_write_identical_files_on_every_connection() {
        const SCHEMA: &str = "PRAGMA page_size=1024;
             CREATE VIRTUAL TABLE b USING rtree(id, x0, x1, y0, y1, +tag);
             CREATE VIRTUAL TABLE bi USING rtree_i32(id, x0, x1);
             CREATE VIRTUAL TABLE c USING rtree(id, x0, x1, y0, y1, z0, z1);
             CREATE VIRTUAL TABLE d USING rtree_i32(id, x0, x1, y0, y1);
             CREATE VIRTUAL TABLE docs USING fts5(body);
             CREATE TABLE n(id INTEGER PRIMARY KEY, v);";
        fn build_script() -> String {
            let mut state = 0x00C0_FFEE_1234_5678_u64;
            let mut next = || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let mut sql = String::new();
            let mut id = 0u64;
            for block in 0..18u64 {
                let explicit = block % 4 != 3;
                if explicit {
                    sql.push_str("BEGIN;\n");
                }
                for _ in 0..40 {
                    id += 1;
                    let x = next() % 9000;
                    let y = next() % 9000;
                    let w = next() % 300;
                    // The tables join each transaction in an order that changes from block to
                    // block, and not every table takes part in every block.
                    let mut order = [0usize, 1, 2, 3, 4];
                    order.rotate_left((block % 5) as usize);
                    if block % 2 == 1 {
                        order.reverse();
                    }
                    for which in order {
                        if (block + which as u64) % 6 == 5 {
                            continue;
                        }
                        let stmt = match which {
                            0 => format!(
                                "INSERT INTO b VALUES({id},{x}.5,{}.25,{y},{},'t{}');\n",
                                x + w + 1,
                                y + w,
                                id % 7
                            ),
                            1 => format!("INSERT INTO bi VALUES({id},{x},{});\n", x + w),
                            2 => format!(
                                "INSERT INTO c VALUES({id},{x},{},{y},{},{w},{});\n",
                                x + w,
                                y + 3,
                                w + 1
                            ),
                            3 => {
                                format!("INSERT INTO d VALUES({id},{x},{},{y},{});\n", x + w, y + w)
                            }
                            _ => format!(
                                "INSERT INTO docs(rowid, body) VALUES({id}, 'w{} w{} common');\n",
                                x % 50,
                                y % 50
                            ),
                        };
                        sql.push_str(&stmt);
                    }
                    sql.push_str(&format!("INSERT INTO n VALUES({id},{});\n", id % 11));
                    if id.is_multiple_of(9) {
                        let victim = 1 + next() % id;
                        sql.push_str(&format!(
                            "DELETE FROM b WHERE id={victim}; DELETE FROM d WHERE id={victim};\n"
                        ));
                    }
                    if id.is_multiple_of(13) {
                        let target = 1 + next() % id;
                        sql.push_str(&format!(
                            "UPDATE bi SET x0={x}, x1={} WHERE id={target};\n",
                            x + 5
                        ));
                    }
                }
                if explicit {
                    sql.push_str(if block % 6 == 4 {
                        "ROLLBACK;\n"
                    } else {
                        "COMMIT;\n"
                    });
                }
            }
            sql
        }
        fn file_bytes(vfs: &MemoryVfs, path: &Path) -> Vec<u8> {
            let file = vfs
                .open(Some(path), OpenFlags::READONLY | OpenFlags::MAIN_DB)
                .unwrap();
            let mut bytes = vec![0u8; file.file_size().unwrap() as usize];
            assert_eq!(file.read_at(&mut bytes, 0).unwrap(), bytes.len());
            bytes
        }

        let script = build_script();
        let path = Path::new("/multi.db");
        let mut first: Option<Vec<u8>> = None;
        for run in 0..16 {
            let vfs = Arc::new(MemoryVfs::new());
            let conn = Connection::open_with_vfs(
                vfs.clone(),
                Some(path),
                OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
            )
            .unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute_batch(&script).unwrap();
            for table in ["b", "bi", "c", "d"] {
                let chk = conn
                    .query(&format!("SELECT rtreecheck('{table}')"), &[])
                    .unwrap();
                assert_eq!(chk.rows[0].get_str(0), Some("ok"), "{table}");
            }
            let ic = conn.query("PRAGMA integrity_check", &[]).unwrap();
            assert_eq!(ic.rows[0].get_str(0), Some("ok"));
            assert!(conn.try_close().is_ok());
            let bytes = file_bytes(&vfs, path);
            assert!(
                bytes.len() > 100 * 1024,
                "only {} bytes written",
                bytes.len()
            );
            match &first {
                None => first = Some(bytes),
                Some(want) => {
                    let diff = want.iter().zip(&bytes).position(|(a, b)| a != b);
                    assert!(
                        *want == bytes,
                        "run {run}: file differs from run 0 (lengths {} / {}, first difference at {diff:?})",
                        want.len(),
                        bytes.len()
                    );
                }
            }
        }
    }

    #[test]
    fn shrink_memory_releases_all_file_caches_during_prepare_only() {
        fn cached(conn: &Connection) -> Vec<u32> {
            conn.shared.lock_inner().db_set.slots().iter().filter_map(|slot| {
                slot.btree.as_ref().map(|bt| bt.pager().cache_page_count())
            }).collect()
        }
        for sql in ["PRAGMA shrink_memory", "PRAGMA aux.shrink_memory='ignored'",
                    "EXPLAIN PRAGMA shrink_memory", "EXPLAIN QUERY PLAN PRAGMA shrink_memory"] {
            let vfs = Arc::new(MemoryVfs::new());
            let conn = Connection::open_with_vfs(
                vfs, Some(Path::new("/shrink.db")),
                OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
            ).unwrap();
            conn.execute_batch("CREATE TABLE t(a); INSERT INTO t VALUES(1),(2);
                ATTACH '/shrink_aux.db' AS aux; CREATE TABLE aux.u(a);
                INSERT INTO aux.u VALUES(3),(4);").unwrap();
            assert!(cached(&conn).iter().all(|&n| n > 0), "{sql}: before");
            let mut stmt = conn.prepare(sql).unwrap();
            assert!(cached(&conn).iter().all(|&n| n == 0), "{sql}: prepare");
            conn.query("SELECT * FROM t UNION ALL SELECT * FROM aux.u", &[]).unwrap();
            assert!(cached(&conn).iter().all(|&n| n > 0), "{sql}: refill");
            while matches!(stmt.step().unwrap(), StepResult::Row(_)) {}
            assert!(cached(&conn).iter().all(|&n| n > 0), "{sql}: step");
            // Normal execution expires this runOnlyOnce PRAGMA. EXPLAIN only
            // lists instructions, so its reset does not repeat preparation.
            stmt.reset().unwrap();
            while matches!(stmt.step().unwrap(), StepResult::Row(_)) {}
            assert!(cached(&conn).iter().all(|&n| (n == 0) == !sql.starts_with("EXPLAIN")), "{sql}: reset");
        }
    }

    #[test]
    fn ignore_check_constraints_is_frozen_for_prepared_writes() {
        for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 CREATE TABLE ck(
                     id INTEGER PRIMARY KEY, v INT CONSTRAINT positive CHECK(v > 0),
                     label TEXT NOT NULL UNIQUE
                 ) STRICT;
                 INSERT INTO ck VALUES(1, 1, 'a'), (2, 2, 'b');"
            ))
            .unwrap();
            let mut checked = conn.prepare("UPDATE ck SET v = -1 WHERE id = 1").unwrap();
            let enable = conn.prepare("PRAGMA ignore_check_constraints = ON").unwrap();
            let mut unchecked = conn.prepare("INSERT INTO ck VALUES(3, -3, 'c')").unwrap();
            assert_eq!(
                checked.step().unwrap_err().extended_code,
                extended::SQLITE_CONSTRAINT_CHECK
            );
            let _ = checked.finalize();
            assert_eq!(conn.execute("UPDATE ck SET v = -1 WHERE id = 1").unwrap(), 1);

            for (sql, expected) in [
                ("INSERT INTO ck VALUES(4, -4, NULL)", extended::SQLITE_CONSTRAINT_NOTNULL),
                ("UPDATE ck SET v = -2, label = 'a' WHERE id = 2", extended::SQLITE_CONSTRAINT_UNIQUE),
                ("INSERT INTO ck VALUES(4, 'bad', 'd')", extended::SQLITE_CONSTRAINT_DATATYPE),
            ] {
                assert_eq!(conn.execute(sql).unwrap_err().extended_code, expected);
            }

            let disable = conn.prepare("PRAGMA ignore_check_constraints = OFF").unwrap();
            assert_eq!(unchecked.step().unwrap(), StepResult::Done);
            unchecked.finalize().unwrap();
            assert_eq!(
                conn.execute("UPDATE ck SET v = -2 WHERE id = 2").unwrap_err().extended_code,
                extended::SQLITE_CONSTRAINT_CHECK
            );
            enable.finalize().unwrap();
            disable.finalize().unwrap();
        }
    }

    fn assert_main_check_pragma_lifecycle(cases: &[String], uses_comparator: bool) {
        fn assert_connection_status(conn: &Connection, code: ErrorCode, message: &str, offset: i32) {
            let session = conn.shared.enter().unwrap();
            let inner = session.inner();
            assert_eq!(inner.c_connection_diagnostic_code, code);
            assert_eq!(inner.c_retained_error_message.as_deref().unwrap_or(code.as_str()), message);
            assert_eq!(inner.c_error_byte_offset, offset);
        }

        fn run(conn: &Connection, stmt: &mut Statement) {
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_connection_status(conn, ErrorCode::Row, "another row available", -1);
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
            assert_connection_status(conn, ErrorCode::Done, "no more rows available", -1);
        }

        let conn = Connection::open_in_memory().unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = Arc::clone(&calls);
        conn.register_collation("BINARY", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        }).unwrap();
        conn.execute_batch(
            "CREATE TABLE t(x TEXT, y TEXT);
             CREATE INDEX ix ON t(x);
             CREATE INDEX iy ON t(y DESC);
             INSERT INTO t VALUES ('a', 'one'), ('b', 'two'), ('c', 'three');"
        ).unwrap();

        for sql in cases {
            calls.lock().unwrap().clear();
            let mut legacy = conn.prepare_v1(sql).unwrap();
            run(&conn, &mut legacy);
            let pairs = std::mem::take(&mut *calls.lock().unwrap());
            assert_eq!(!pairs.is_empty(), uses_comparator);
            assert!(legacy.c_legacy_autoreset_transfers_diagnostic());
            legacy.reset().unwrap();
            assert_connection_status(&conn, ErrorCode::Ok, "not an error", -1);

            let error = legacy.step().unwrap_err();
            assert_eq!((error.extended_code, error.message.as_str(), error.c_offset()), (1, "not an error", -1));
            assert!(legacy.c_v1_expired_before_run());
            assert!(!legacy.c_cleanup_transfers_diagnostic());
            let error = legacy.reset().unwrap_err();
            assert_eq!((error.extended_code, error.message.as_str(), error.c_offset()), (17, "not an error", -1));
            assert_connection_status(&conn, ErrorCode::Ok, "not an error", -1);

            let prior = conn.prepare("SELECT absent FROM main.t").err().unwrap();
            assert_eq!((prior.code, prior.message.as_str(), prior.offset),
                (ErrorCode::Error, "no such column: absent", Some(7)));
            for _ in 0..2 {
                let error = legacy.step().unwrap_err();
                assert_eq!((error.extended_code, error.message, error.offset), (1, prior.message.clone(), prior.offset));
                assert_connection_status(&conn, ErrorCode::Error, "no such column: absent", 7);
            }
            let error = legacy.finalize().unwrap_err();
            assert_eq!((error.extended_code, error.message, error.offset), (17, prior.message, prior.offset));
            assert_connection_status(&conn, ErrorCode::Error, "no such column: absent", 7);
            assert!(calls.lock().unwrap().is_empty());

            let mut stmt = conn.prepare(sql).unwrap();
            for reprepare_count in 0u32..3 {
                assert_eq!(stmt.c_reprepare_status().0, reprepare_count.saturating_sub(1));
                run(&conn, &mut stmt);
                assert_eq!(stmt.c_reprepare_status(), (reprepare_count, false));
                assert_eq!(std::mem::take(&mut *calls.lock().unwrap()), pairs);
                if reprepare_count < 2 {
                    stmt.reset().unwrap();
                    assert_eq!(stmt.c_reprepare_status(), (reprepare_count, false));
                    assert_connection_status(&conn, ErrorCode::Ok, "not an error", -1);
                }
            }
            stmt.finalize().unwrap();
            assert_connection_status(&conn, ErrorCode::Ok, "not an error", -1);

            let mut auto = conn.prepare_v1(sql).unwrap();
            run(&conn, &mut auto);
            let error = auto.step().unwrap_err();
            assert_eq!((error.extended_code, error.message.as_str()), (1, "not an error"));
            assert_connection_status(&conn, ErrorCode::Ok, "not an error", -1);
            assert_eq!(auto.finalize().unwrap_err().extended_code, 17);
        }

        for sql in ["EXPLAIN PRAGMA main.integrity_check", "EXPLAIN PRAGMA main.quick_check", "SELECT 1"] {
            let mut stmt = conn.prepare(sql).unwrap();
            for _ in 0..2 {
                while let StepResult::Row(_) = stmt.step().unwrap() {}
                stmt.reset().unwrap();
                assert_eq!(stmt.c_reprepare_status().0, 0, "{sql}");
            }
            stmt.finalize().unwrap();
        }
    }

    fn main_check_pragma_table_cases(pragma: &str) -> [String; 4] {
        [
            format!("PRAGMA main.{pragma}"),
            format!("PRAGMA main.{pragma}(t)"),
            format!("PRAGMA {pragma}"),
            format!("PRAGMA {pragma}('t')"),
        ]
    }

    #[test]
    fn main_integrity_check_has_c_one_shot_prepare_lifecycle() {
        assert_main_check_pragma_lifecycle(&main_check_pragma_table_cases("integrity_check"), true);
    }

    #[test]
    fn main_quick_check_has_c_one_shot_prepare_lifecycle() {
        assert_main_check_pragma_lifecycle(&main_check_pragma_table_cases("quick_check"), false);
    }

    #[test]
    fn main_check_pragma_numeric_limit_has_c_one_shot_prepare_lifecycle() {
        for (pragma, uses_comparator) in [("integrity_check", true), ("quick_check", false)] {
            let mut cases = Vec::new();
            for (arg, limit) in [
                ("1", 1), ("+2", 2), ("0", 0), ("-0", 0), ("-2", 2),
                ("2147483647", i64::from(i32::MAX)), ("-2147483647", i64::from(i32::MAX)),
                ("0x7fffffff", i64::from(i32::MAX)), ("-0x7", 7), ("0007", 7),
            ] {
                for schema in ["main.", ""] {
                    let sql = format!("PRAGMA {schema}{pragma}({arg})");
                    let (stmt, _) = parse_one(&sql).unwrap();
                    assert!(matches!(stmt, Some(Stmt::Pragma { value: Some(PragmaValue::Integer(n)), .. })
                        if n == limit), "{sql}");
                    cases.push(sql);
                }
            }
            for arg in ["2147483648", "-2147483648", "0x80000000"] {
                let sql = format!("PRAGMA main.{pragma}({arg})");
                let (stmt, _) = parse_one(&sql).unwrap();
                assert!(matches!(stmt, Some(Stmt::Pragma { value: Some(PragmaValue::String(name)), .. })
                    if name == arg), "{sql}");
            }
            assert_main_check_pragma_lifecycle(&cases, uses_comparator);
        }
    }

    #[test]
    fn main_check_pragma_decimal_limit_has_c_one_shot_prepare_lifecycle() {
        for (pragma, uses_comparator) in [("integrity_check", true), ("quick_check", false)] {
            let mut cases = Vec::new();
            for (arg, limit) in [
                ("1.5", 1), ("-1.5", 1), ("+1.5", 1),
                ("0.5", 0), ("-0.5", 0), ("00.9", 0),
                ("2e2", 2), ("-2E-3", 2), ("+0e4", 0), ("1e+2", 1),
                ("2147483647.9", i64::from(i32::MAX)),
                ("-2147483647e9", i64::from(i32::MAX)), ("1.", 1),
            ] {
                for schema in ["main.", ""] {
                    let sql = format!("PRAGMA {schema}{pragma}({arg})");
                    let (stmt, _) = parse_one(&sql).unwrap();
                    assert!(matches!(stmt, Some(Stmt::Pragma { value: Some(PragmaValue::Integer(n)), .. })
                        if n == limit), "{sql}");
                    cases.push(sql);
                }
            }
            for (arg, name) in [
                (".5", ".5"), ("-.5", "-.5"), ("+.5", ".5"),
                ("2147483648.0", "2147483648.0"), ("-2147483648.0", "-2147483648.0"),
                ("2147483648e-10", "2147483648e-10"),
            ] {
                let sql = format!("PRAGMA main.{pragma}({arg})");
                let (stmt, _) = parse_one(&sql).unwrap();
                assert!(matches!(stmt, Some(Stmt::Pragma { value: Some(PragmaValue::String(token)), .. })
                    if token == name), "{sql}");
            }
            for arg in ["0.5_0", "1e1_0"] {
                assert!(parse_one(&format!("PRAGMA main.{pragma}({arg})")).is_err());
            }
            assert_main_check_pragma_lifecycle(&cases, uses_comparator);
        }
    }

    #[test]
    fn main_check_pragma_resolves_missing_table_during_c_prepare() {
        fn diagnostic(conn: &Connection) -> (ErrorCode, i32, Option<String>, TransactionState) {
            let session = conn.shared.enter().unwrap();
            let inner = session.inner();
            (
                inner.c_connection_diagnostic_code,
                inner.c_error_byte_offset,
                inner.c_retained_error_message.clone(),
                inner.db_set.main_btree().transaction_state(),
            )
        }

        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"CREATE TABLE item(x); INSERT INTO item VALUES (1);
              CREATE TABLE ".5"(x); INSERT INTO ".5" VALUES (2);
              CREATE TABLE "2147483648.0"(x); INSERT INTO "2147483648.0" VALUES (3);"#
        ).unwrap();
        for transaction in [false, true] {
            if transaction {
                conn.execute_batch("BEGIN; SELECT x FROM main.item;").unwrap();
            }
            let transaction_state = diagnostic(&conn).3;
            for mode in [PrepareMode::V1, PrepareMode::V2] {
                for pragma in ["integrity_check", "quick_check"] {
                    for (schema, prefix) in [("main.", "main."), ("MAIN.", "main."), ("", "")] {
                        for (arg, name) in [
                            ("missing_table", "missing_table"), ("'missing name'", "missing name"),
                            ("-.5", "-.5"), ("2147483648", "2147483648"), ("0x80000000", "0x80000000"),
                        ] {
                            let prior = conn.prepare("SELECT absent FROM main.item").err().unwrap();
                            assert_eq!(prior.c_offset(), 7);
                            let sql = format!("PRAGMA {schema}{pragma}({arg})");
                            let err = conn.prepare_with_mode(&sql, mode).err().expect(&sql);
                            let message = format!("no such table: {prefix}{name}");
                            assert_eq!((err.extended_code, err.c_offset(), err.message.as_str()),
                                (1, -1, message.as_str()), "{sql}");
                            assert_eq!(diagnostic(&conn), (ErrorCode::Error, -1, Some(message), transaction_state));
                            assert_eq!(conn.is_autocommit(), !transaction);

                            let mut next = conn.prepare("SELECT x FROM main.item").unwrap();
                            assert_eq!(diagnostic(&conn), (ErrorCode::Ok, -1, None, transaction_state));
                            assert_eq!(next.step().unwrap(), StepResult::Row(Row::new(vec![Value::Integer(1)])));
                            assert_eq!(next.step().unwrap(), StepResult::Done);
                            next.finalize().unwrap();
                            assert_eq!(diagnostic(&conn), (ErrorCode::Ok, -1, None, transaction_state));
                        }
                    }
                    for arg in ["item", ".5", "2147483648.0", "1.5"] {
                        let sql = format!("PRAGMA main.{pragma}({arg})");
                        let mut stmt = conn.prepare_with_mode(&sql, mode).unwrap();
                        assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
                        assert_eq!(stmt.step().unwrap(), StepResult::Done);
                        stmt.finalize().unwrap();
                    }
                }
            }
            if transaction {
                conn.execute_batch("ROLLBACK").unwrap();
                assert!(conn.is_autocommit());
            }
        }
    }

    #[test]
    fn main_check_pragma_resolves_double_quoted_table_name() {
        let conn = Connection::open_in_memory().unwrap();
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let observed = Arc::clone(&calls);
        conn.register_collation("BINARY", move |left, right| {
            observed.lock().unwrap().push((left.to_owned(), right.to_owned()));
            right.cmp(left)
        }).unwrap();
        let names = ["4", "4.5", "-7", "+7", "", "a.b", "ordinary"];
        for (index, name) in names.iter().enumerate() {
            conn.execute_batch(&format!(
                r#"CREATE TABLE "{name}"(x TEXT COLLATE NOCASE);
                   CREATE INDEX i{index} ON "{name}"(x COLLATE BINARY);
                   INSERT INTO "{name}" VALUES ('{index}:b'), ('{index}:a'), ('{index}:c');"#
            )).unwrap();
        }
        let query = |sql: &str| {
            calls.lock().unwrap().clear();
            let output = conn.query(sql, &[]).unwrap();
            assert_eq!(output.rows, [Row::new(vec![Value::Text("ok".into())])], "{sql}");
            std::mem::take(&mut *calls.lock().unwrap())
        };
        let full = query("PRAGMA main.integrity_check");
        for (index, name) in names.iter().enumerate() {
            for (pragma, uses_comparator) in [("integrity_check", true), ("quick_check", false)] {
                let double = format!(r#"PRAGMA main.{pragma}("{name}")"#);
                let (stmt, _) = parse_one(&double).unwrap();
                assert!(matches!(stmt, Some(Stmt::Pragma { value: Some(PragmaValue::String(n)), .. })
                    if n == *name));
                let observed = query(&double);
                let single = format!("PRAGMA main.{pragma}('{name}')");
                assert_eq!(observed, query(&single));
                assert_eq!(!observed.is_empty(), uses_comparator);
                let prefix = format!("{index}:");
                assert!(observed.iter().all(|(left, right)| left.starts_with(&prefix) && right.starts_with(&prefix)));
                assert!(observed.len() < full.len());
            }
        }
        for value in ["4", "4.5"] {
            assert_eq!(query(&format!("PRAGMA main.integrity_check({value})")), full);
        }
        for mode in [PrepareMode::V1, PrepareMode::V2] {
            for pragma in ["integrity_check", "quick_check"] {
                let sql = format!(r#"PRAGMA MAIN.{pragma}("7missing")"#);
                let err = conn.prepare_with_mode(&sql, mode).err().expect(&sql);
                assert_eq!((err.extended_code, err.c_offset(), err.message.as_str()),
                    (1, -1, "no such table: main.7missing"));
            }
        }
    }

    #[test]
    fn main_check_pragma_resolves_bracket_and_backtick_table_names() {
        let conn = Connection::open_in_memory().unwrap();
        let tick = char::from(96);
        let escaped_name = format!("tick{tick}ed");
        let names = ["4", "4.5", "-7", "+7", "", "a.b", "ordinary", escaped_name.as_str()];
        for name in names {
            conn.execute_batch(&format!(
                r#"CREATE TABLE "{name}"(x); INSERT INTO "{name}" VALUES (1);"#
            )).unwrap();
        }
        for pragma in ["integrity_check", "quick_check"] {
            for name in names {
                let escaped = name.replace(tick, &format!("{tick}{tick}"));
                for arg in [format!("[{name}]"), format!("{tick}{escaped}{tick}")] {
                    let sql = format!("PRAGMA MAIN.{pragma}({arg})");
                    let (stmt, _) = parse_one(&sql).unwrap();
                    assert!(matches!(stmt, Some(Stmt::Pragma { value: Some(PragmaValue::String(n)), .. })
                        if n == name));
                    for mode in [PrepareMode::V1, PrepareMode::V2] {
                        let mut stmt = conn.prepare_with_mode(&sql, mode).unwrap();
                        assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
                        assert_eq!(stmt.step().unwrap(), StepResult::Done);
                        stmt.finalize().unwrap();
                    }
                }
            }
            for arg in ["[7missing]".to_owned(), format!("{tick}7missing{tick}")] {
                for mode in [PrepareMode::V1, PrepareMode::V2] {
                    let sql = format!("PRAGMA MAIN.{pragma}({arg})");
                    let err = conn.prepare_with_mode(&sql, mode).err().expect(&sql);
                    assert_eq!((err.extended_code, err.c_offset(), err.message.as_str()),
                        (1, -1, "no such table: main.7missing"));
                }
            }
        }
    }

    #[test]
    fn explicit_temp_check_pragma_has_c_one_shot_prepare_lifecycle() {
        fn rows(stmt: &mut Statement) {
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_eq!(stmt.step().unwrap(), StepResult::Done);
        }

        for storage in ["MEMORY", "FILE"] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!(
                r#"PRAGMA temp_store={storage};
                   CREATE TABLE item(x); INSERT INTO main.item VALUES (9);
                   CREATE TEMP TABLE item(x); INSERT INTO temp.item VALUES (1);
                   CREATE TEMP TABLE "4"(x); INSERT INTO temp."4" VALUES (2);"#
            )).unwrap();
            for pragma in ["integrity_check", "quick_check"] {
                for arg in ["", "(item)", r#"("4")"#] {
                    let sql = format!("PRAGMA TEMP.{pragma}{arg}");
                    let mut legacy = conn.prepare_v1(&sql).unwrap();
                    rows(&mut legacy);
                    legacy.reset().unwrap();
                    let prior = conn.prepare("SELECT absent FROM temp.item").err().unwrap();
                    assert_eq!(prior.c_offset(), 7);
                    for _ in 0..2 {
                        let step = legacy.step().unwrap_err();
                        assert_eq!((step.extended_code, step.c_offset(), step.message.as_str()),
                            (1, 7, prior.message.as_str()));
                    }
                    let reset = legacy.reset().unwrap_err();
                    assert_eq!((reset.extended_code, reset.c_offset(), reset.message.as_str()),
                        (17, 7, prior.message.as_str()));
                    legacy.finalize().unwrap();

                    let mut stmt = conn.prepare(&sql).unwrap();
                    for count in 0..3 {
                        rows(&mut stmt);
                        assert_eq!(stmt.c_reprepare_status(), (count, false));
                        stmt.reset().unwrap();
                        assert_eq!(stmt.c_reprepare_status(), (count, false));
                    }
                    stmt.finalize().unwrap();
                }
                for mode in [PrepareMode::V1, PrepareMode::V2] {
                    let missing = format!(r#"PRAGMA TEMP.{pragma}("7missing")"#);
                    let error = conn.prepare_with_mode(&missing, mode).err().expect(&missing);
                    assert_eq!((error.extended_code, error.c_offset(), error.message.as_str()),
                        (1, -1, "no such table: temp.7missing"));
                }
            }
            assert_eq!(conn.query("SELECT x FROM main.item", &[]).unwrap().rows,
                [Row::new(vec![Value::Integer(9)])]);
        }
    }

    #[test]
    fn explicit_temp_check_numeric_limit_has_c_one_shot_prepare_lifecycle() {
        fn temp_is_open(conn: &Connection) -> bool {
            conn.shared.enter().unwrap().inner().db_set.is_temp_open()
        }

        for storage in ["MEMORY", "FILE"] {
            for present in [false, true] {
                for mode in [PrepareMode::V1, PrepareMode::V2] {
                    for pragma in ["integrity_check", "quick_check"] {
                        for limit in ["0", "1", "-2", "1.5"] {
                            let conn = Connection::open_in_memory().unwrap();
                            conn.execute_batch(&format!("PRAGMA temp_store={storage}")).unwrap();
                            if present {
                                conn.execute_batch(
                                    r#"CREATE TEMP TABLE "4"(x); INSERT INTO temp."4" VALUES(1);"#
                                ).unwrap();
                            }
                            assert_eq!(temp_is_open(&conn), present);
                            let sql = format!("PRAGMA TEMP.{pragma}({limit})");
                            let mut stmt = conn.prepare_with_mode(&sql, mode).unwrap();
                            assert!(temp_is_open(&conn));
                            for run in 0..3 {
                                if mode == PrepareMode::V1 && run > 0 {
                                    let step = stmt.step().unwrap_err();
                                    assert_eq!((step.extended_code, step.c_offset(), step.message.as_str()),
                                        (1, -1, "not an error"));
                                    let reset = stmt.reset().unwrap_err();
                                    assert_eq!((reset.extended_code, reset.c_offset(), reset.message.as_str()),
                                        (17, -1, "not an error"));
                                } else {
                                    assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
                                    assert_eq!(stmt.step().unwrap(), StepResult::Done);
                                    stmt.reset().unwrap();
                                }
                                let count = if mode == PrepareMode::V1 { 0 } else { run };
                                assert_eq!(stmt.c_reprepare_status(), (count, false));
                            }
                            stmt.finalize().unwrap();

                            let quoted = format!(r#"PRAGMA TEMP.{pragma}("4")"#);
                            if present {
                                assert_eq!(conn.query(&quoted, &[]).unwrap().rows,
                                    [Row::new(vec![Value::Text("ok".into())])]);
                            } else {
                                let error = conn.prepare_with_mode(&quoted, mode).err().expect(&quoted);
                                assert_eq!((error.extended_code, error.c_offset(), error.message.as_str()),
                                    (1, -1, "no such table: temp.4"));
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn explicit_attached_check_pragma_has_c_one_shot_prepare_lifecycle() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE item(x);
            INSERT INTO item VALUES(9);
            ATTACH ':memory:' AS Spare;
            ATTACH ':memory:' AS Aux;
            CREATE TABLE Aux.item(x);
            CREATE TABLE Aux."4"(x);
            INSERT INTO Aux.item VALUES(3);
            "#
        ).unwrap();

        for pragma in ["integrity_check", "quick_check"] {
            for arg in ["", "(item)", r#"("4")"#, "(0)", "(2)", "(-2)"] {
                let sql = format!("PRAGMA aUx.{pragma}{arg}");
                let mut legacy = conn.prepare_v1(&sql).unwrap();
                assert_eq!(legacy.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
                assert_eq!(legacy.step().unwrap(), StepResult::Done);
                legacy.reset().unwrap();
                for _ in 0..2 {
                    let step = legacy.step().unwrap_err();
                    assert_eq!((step.extended_code, step.c_offset(), step.message.as_str()),
                        (1, -1, "not an error"));
                    let reset = legacy.reset().unwrap_err();
                    assert_eq!((reset.extended_code, reset.c_offset(), reset.message.as_str()),
                        (17, -1, "not an error"));
                }
                legacy.finalize().unwrap();

                let mut stmt = conn.prepare(&sql).unwrap();
                for run in 0..3 {
                    assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
                    assert_eq!(stmt.c_reprepare_status(), (run, false));
                    stmt.reset().unwrap();
                    assert_eq!(stmt.c_reprepare_status(), (run, false));
                }
                stmt.finalize().unwrap();
            }
            for mode in [PrepareMode::V1, PrepareMode::V2] {
                for (schema, arg, offset, message) in [
                    ("AUX", "missing_table", -1, "no such table: Aux.missing_table"),
                    ("Ghost", "item", 7, "unknown database Ghost"),
                    (r#""Gh ost""#, "item", 7, r#"unknown database "Gh ost""#),
                ] {
                    let sql = format!("PRAGMA {schema}.{pragma}({arg})");
                    let error = conn.prepare_with_mode(&sql, mode).err().expect(&sql);
                    assert_eq!((error.extended_code, error.c_offset(), error.message.as_str()),
                        (1, offset, message));
                }
            }
        }
        assert_eq!(conn.query("SELECT x FROM main.item", &[]).unwrap().rows,
            [Row::new(vec![Value::Integer(9)])]);
        assert_eq!(conn.query("SELECT x FROM Aux.item", &[]).unwrap().rows,
            [Row::new(vec![Value::Integer(3)])]);
    }

    #[test]
    fn unqualified_multi_schema_check_pragma_has_c_one_shot_prepare_lifecycle() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE same_name(x);
            INSERT INTO same_name VALUES(9);
            CREATE TABLE ".5"(x);
            CREATE TEMP TABLE same_name(x);
            INSERT INTO temp.same_name VALUES(1);
            ATTACH ':memory:' AS Aux;
            CREATE TABLE Aux.attach_tie(x);
            ATTACH ':memory:' AS Spare;
            CREATE TABLE Spare.attach_tie(x);
            "#
        ).unwrap();

        for pragma in ["integrity_check", "quick_check"] {
            for arg in ["", "(same_name)", "(attach_tie)", "(.5)", "(0)", "(-2)"] {
                let sql = format!("PRAGMA {pragma}{arg}");
                let mut legacy = conn.prepare_v1(&sql).unwrap();
                assert_eq!(legacy.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
                assert_eq!(legacy.step().unwrap(), StepResult::Done);
                legacy.reset().unwrap();
                for _ in 0..2 {
                    let step = legacy.step().unwrap_err();
                    assert_eq!((step.extended_code, step.c_offset(), step.message.as_str()),
                        (1, -1, "not an error"));
                    let reset = legacy.reset().unwrap_err();
                    assert_eq!((reset.extended_code, reset.c_offset(), reset.message.as_str()),
                        (17, -1, "not an error"));
                }
                legacy.finalize().unwrap();

                let mut stmt = conn.prepare(&sql).unwrap();
                for run in 0..3 {
                    assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
                    assert_eq!(stmt.c_reprepare_status(), (run, false));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
            for mode in [PrepareMode::V1, PrepareMode::V2] {
                for (arg, name) in [
                    ("missing_table", "missing_table"),
                    (r#""7missing""#, "7missing"),
                    (".6", ".6"),
                    ("2147483648", "2147483648"),
                ] {
                    let sql = format!("PRAGMA {pragma}({arg})");
                    let error = conn.prepare_with_mode(&sql, mode).err().expect(&sql);
                    assert_eq!((error.extended_code, error.c_offset(), error.message.as_str()),
                        (1, -1, format!("no such table: {name}").as_str()));
                }
            }
        }
        assert_eq!(conn.query("SELECT x FROM same_name", &[]).unwrap().rows,
            [Row::new(vec![Value::Integer(1)])]);
        assert_eq!(conn.query("SELECT x FROM main.same_name", &[]).unwrap().rows,
            [Row::new(vec![Value::Integer(9)])]);
    }

    #[test]
    fn check_pragma_resolves_catalog_aliases_by_database() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE main.m(x);
             CREATE TEMP TABLE t(x);
             ATTACH ':memory:' AS Aux;
             CREATE TABLE Aux.a(x);"
        ).unwrap();
        for (schema, name, db_id) in [
            (None, "sqlite_schema", DatabaseId::MAIN),
            (None, "sqlite_master", DatabaseId::MAIN),
            (None, "sqlite_temp_schema", DatabaseId::TEMP),
            (None, "sqlite_temp_master", DatabaseId::TEMP),
            (Some("TeMp"), "sqlite_master", DatabaseId::TEMP),
            (Some("aUx"), "sqlite_schema", DatabaseId(2)),
        ] {
            let target = QualifiedName { schema: schema.map(str::to_owned), name: name.to_owned() };
            let session = conn.shared.enter().unwrap();
            assert_eq!(session.inner().db_set.resolve_catalog_table(&target).unwrap(), Some(db_id));
        }

        for pragma in ["integrity_check", "quick_check"] {
            for (schema, name) in [
                ("", "sqlite_schema"),
                ("", "sqlite_temp_master"),
                ("TeMp.", "sqlite_master"),
                ("aUx.", "sqlite_schema"),
            ] {
                let sql = format!("PRAGMA {schema}{pragma}({name})");
                let mut stmt = conn.prepare(&sql).unwrap();
                for pass in 0..3 {
                    assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
                    assert_eq!(stmt.c_reprepare_status(), (pass, false));
                    stmt.reset().unwrap();
                }
                stmt.finalize().unwrap();
            }
            for (schema, actual) in [("mAiN", "main"), ("aUx", "Aux")] {
                for name in ["sqlite_temp_master", "sqlite_temp_schema"] {
                    for mode in [PrepareMode::V1, PrepareMode::V2] {
                        let sql = format!("PRAGMA {schema}.{pragma}({name})");
                        let err = conn.prepare_with_mode(&sql, mode).err().expect(&sql);
                        let message = format!("no such table: {actual}.{name}");
                        assert_eq!((err.extended_code, err.c_offset(), err.message.as_str()),
                            (1, -1, message.as_str()));
                    }
                }
            }
        }
    }

    #[test]
    fn plain_main_quick_check_executes_its_generated_program() {
        use sqliters_vdbe::opcodes::{OP_IntegrityCk, OP_OpenRead};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;
        use sqliters_vdbe::vdbeaux::P4;

        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE t(x); INSERT INTO t VALUES (NULL),(1),(2.5),('text'),(x'0102');
             CREATE TABLE typed(x REAL NOT NULL DEFAULT 17.5); INSERT INTO typed DEFAULT VALUES;"
        ).unwrap();
        let sql = "PRAGMA main.quick_check(t)";
        for use_machine in [false, true] {
            let _switch = if use_machine { vdbe_host::ForceMachine::on() }
                else { vdbe_host::ForceMachine::off() };
            let explain = db.prepare("EXPLAIN PRAGMA main.quick_check(t)").unwrap();
            let program = explain.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), 28);
            let check = &program.a_op[4];
            assert_eq!((check.opcode, check.p1, check.p2, check.p3, check.p5),
                (OP_IntegrityCk, 1, 2, 8, 0));
            assert_eq!(check.p4, P4::IntArray(vec![0, 2]));
            let read = &program.a_op[12];
            assert_eq!((read.opcode, read.p2, read.p3), (OP_OpenRead, 2, 0));
            explain.finalize().unwrap();

            let mut stmt = db.prepare(sql).unwrap();
            assert_eq!(stmt.c_program_for_testing().is_some(), use_machine);
            if let Some(program) = stmt.c_program_for_testing() {
                assert_eq!(program.a_op.len(), 28);
                assert_eq!(program.a_op[4].p4, P4::IntArray(vec![0, 2]));
            }
            for run in 0..3 {
                assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
                assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0, use_machine);
                assert_eq!(stmt.c_reprepare_status(), (run, false));
                stmt.reset().unwrap();
            }
            stmt.finalize().unwrap();

            for fallback in ["PRAGMA quick_check(t)", "PRAGMA main.integrity_check(t)",
                             "PRAGMA main.quick_check(typed)"] {
                let mut statement = db.prepare(fallback).unwrap();
                assert!(statement.c_program_for_testing().is_none());
                assert_eq!(statement.step().unwrap(),
                    StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
                statement.finalize().unwrap();
            }
        }
    }

    #[test]
    fn text_main_quick_check_uses_the_generated_storage_type_check() {
        use sqliters_vdbe::opcodes::OP_IsType;
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;
        use sqliters_vdbe::vdbeaux::P4;

        let _switch = vdbe_host::ForceMachine::on();
        for declared in ["TEXT", "VARCHAR(17)", "CLOB"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(x {declared});
                 INSERT INTO t VALUES (NULL),(1),(2.5),('text'),(x'0102');"
            )).unwrap();
            let types = db.query("SELECT typeof(x) FROM t ORDER BY rowid", &[]).unwrap();
            assert_eq!(types.rows.iter().map(|row| row.get_str(0).unwrap()).collect::<Vec<_>>(),
                ["null", "text", "text", "text", "blob"]);

            let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), 33);
            let op = &program.a_op[17];
            assert_eq!((op.opcode, op.p1, op.p2, op.p3, op.p5), (OP_IsType, 1, 22, 0, 0x1c));
            assert_eq!(op.p4, P4::Int32(5));
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0);
            stmt.reset().unwrap();
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_eq!(stmt.c_reprepare_status(), (1, false));
            stmt.finalize().unwrap();
        }
    }

    #[test]
    fn numeric_main_quick_check_rechecks_text_after_affinity() {
        use sqliters_vdbe::opcodes::{OP_Affinity, OP_IsType, OP_RealAffinity};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;
        use sqliters_vdbe::vdbeaux::P4;

        let _switch = vdbe_host::ForceMachine::on();
        for declared in ["INT", "INTEGER", "NUMERIC"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(x {declared});
                 INSERT INTO t VALUES (NULL),(1),('2.5'),('3.0'),('0x10'),('ordinary'),(x'0102');"
            )).unwrap();
            let types = db.query("SELECT typeof(x) FROM t ORDER BY rowid", &[]).unwrap();
            assert_eq!(types.rows.iter().map(|row| row.get_str(0).unwrap()).collect::<Vec<_>>(),
                ["null", "integer", "real", "integer", "text", "text", "blob"]);

            let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), 36);
            for (pc, p1, p3, p5) in [(17, 1, 0, 0x1b), (20, -1, 3, 0x1c)] {
                let op = &program.a_op[pc];
                assert_eq!((op.opcode, op.p1, op.p2, op.p3, op.p5),
                    (OP_IsType, p1, 25, p3, p5));
                assert_eq!(op.p4, P4::Int32(5));
            }
            let op = &program.a_op[19];
            assert_eq!((op.opcode, op.p1, op.p2, op.p3), (OP_Affinity, 3, 1, 0));
            assert_eq!(op.p4, P4::Static("C"));
            assert!(program.a_op.iter().all(|op| op.opcode != OP_RealAffinity));

            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0);
            stmt.reset().unwrap();
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_eq!(stmt.c_reprepare_status(), (1, false));
            stmt.finalize().unwrap();
        }
    }

    #[test]
    fn real_main_quick_check_affinity_follows_the_column_load() {
        use sqliters_vdbe::opcodes::{OP_Affinity, OP_Column, OP_IsType, OP_RealAffinity};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;
        use sqliters_vdbe::vdbeaux::P4;

        let _switch = vdbe_host::ForceMachine::on();
        for declared in ["REAL", "FLOAT", "DOUBLE PRECISION"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(x {declared});
                 INSERT INTO t VALUES (NULL),(1),('2.5'),('3.0'),('0x10'),('ordinary'),(x'0102');"
            )).unwrap();
            let values = db.query("SELECT x FROM t ORDER BY rowid", &[]).unwrap();
            assert_eq!(values.rows, [
                Row::new(vec![Value::Null]),
                Row::new(vec![Value::Real(1.0)]),
                Row::new(vec![Value::Real(2.5)]),
                Row::new(vec![Value::Real(3.0)]),
                Row::new(vec![Value::Text("0x10".into())]),
                Row::new(vec![Value::Text("ordinary".into())]),
                Row::new(vec![Value::Blob(vec![1, 2])]),
            ]);

            let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), 37);
            for (pc, p1, p3, p5) in [(17, 1, 0, 0x1b), (21, -1, 3, 0x1c)] {
                let op = &program.a_op[pc];
                assert_eq!((op.opcode, op.p1, op.p2, op.p3, op.p5),
                    (OP_IsType, p1, 26, p3, p5));
                assert_eq!(op.p4, P4::Int32(5));
            }
            let column = &program.a_op[18];
            assert_eq!((column.opcode, column.p1, column.p2, column.p3), (OP_Column, 1, 0, 3));
            let real = &program.a_op[19];
            assert_eq!((real.opcode, real.p1, real.p2, real.p3, real.p5),
                (OP_RealAffinity, 3, 0, 0, 0));
            assert!(!real.p4.is_used());
            let numeric = &program.a_op[20];
            assert_eq!((numeric.opcode, numeric.p1, numeric.p2, numeric.p3), (OP_Affinity, 3, 1, 0));
            assert_eq!(numeric.p4, P4::Static("C"));

            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0);
            stmt.reset().unwrap();
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_eq!(stmt.c_reprepare_status(), (1, false));
            stmt.finalize().unwrap();
        }
    }

    #[test]
    #[allow(non_upper_case_globals)]
    fn blob_main_quick_check_accepts_each_storage_class() {
        use sqliters_vdbe::opcodes::{OP_Affinity, OP_Column, OP_IsType, OP_Next, OP_RealAffinity};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

        let _switch = vdbe_host::ForceMachine::on();
        for declared in ["BLOB", "bLoB"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(x {declared});
                 INSERT INTO t VALUES (NULL),(1),(2.5),('3.0'),(x'0102');
                 CREATE TABLE sized(x BLOB(8) NOT NULL DEFAULT x'99'); INSERT INTO sized DEFAULT VALUES;"
            )).unwrap();
            let values = db.query("SELECT x FROM t ORDER BY rowid", &[]).unwrap();
            assert_eq!(values.rows, [
                Row::new(vec![Value::Null]),
                Row::new(vec![Value::Integer(1)]),
                Row::new(vec![Value::Real(2.5)]),
                Row::new(vec![Value::Text("3.0".into())]),
                Row::new(vec![Value::Blob(vec![1, 2])]),
            ]);

            let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), 28);
            let column = &program.a_op[16];
            assert_eq!((column.opcode, column.p1, column.p2, column.p3, column.p5),
                (OP_Column, 1, 0, 3, 128));
            assert_eq!(program.a_op[17].opcode, OP_Next);
            assert!(program.a_op.iter().all(|op|
                !matches!(op.opcode, OP_IsType | OP_Affinity | OP_RealAffinity)));
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0);
            stmt.reset().unwrap();
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_eq!(stmt.c_reprepare_status(), (1, false));
            stmt.finalize().unwrap();

            let mut sized = db.prepare("PRAGMA main.quick_check(sized)").unwrap();
            assert!(sized.c_program_for_testing().is_none());
            assert_eq!(sized.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            sized.finalize().unwrap();
        }
    }

    #[test]
    fn sized_blob_main_quick_check_uses_resolved_affinity() {
        use sqliters_vdbe::opcodes::{OP_IsType, OP_Next};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

        let _switch = vdbe_host::ForceMachine::on();
        for (declared, opcodes, type_tests) in [
            ("BLOB(8)", 28, 0),
            ("BLOB(32)", 28, 0),
            ("bLoB ( 16 )", 28, 0),
            ("opaque BLOB", 28, 0),
            ("BLOB TEXT", 33, 1),
            ("BLOB INT", 36, 2),
        ] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(x {declared});
                 INSERT INTO t VALUES (NULL),(1),(2.5),('3.0'),(x'0102');"
            )).unwrap();
            let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), opcodes);
            assert_eq!(program.a_op.iter().filter(|op| op.opcode == OP_IsType).count(), type_tests);
            if type_tests == 0 {
                assert_eq!(program.a_op[17].opcode, OP_Next);
            }
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0);
            stmt.reset().unwrap();
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_eq!(stmt.c_reprepare_status(), (1, false));
            stmt.finalize().unwrap();
        }
    }

    #[test]
    fn not_null_blob_main_quick_check_loads_real_values() {
        use sqliters_vdbe::opcodes::{OP_Column, OP_IsType, OP_Next, OP_NotNull};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;
        use sqliters_vdbe::vdbeaux::P4;

        let _switch = vdbe_host::ForceMachine::on();
        for declared in ["", "BLOB ", "BLOB(8) "] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(x {declared}NOT NULL);
                 INSERT INTO t VALUES (0),(2.5),('3.0'),(x'0102');"
            )).unwrap();
            let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), 35);
            let type_check = &program.a_op[17];
            assert_eq!((type_check.opcode, type_check.p1, type_check.p2, type_check.p3, type_check.p5),
                (OP_IsType, 1, 24, 0, 0x0d));
            assert_eq!(type_check.p4, P4::Int32(5));
            let column = &program.a_op[18];
            assert_eq!((column.opcode, column.p1, column.p2, column.p3, column.p5),
                (OP_Column, 1, 0, 3, 0));
            let not_null = &program.a_op[19];
            assert_eq!((not_null.opcode, not_null.p1, not_null.p2), (OP_NotNull, 3, 24));
            assert_eq!(program.a_op[24].opcode, OP_Next);
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0);
            stmt.reset().unwrap();
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_eq!(stmt.c_reprepare_status(), (1, false));
            stmt.finalize().unwrap();
        }
    }

    #[test]
    fn not_null_text_main_quick_check_runs_both_checks() {
        use sqliters_vdbe::opcodes::{OP_Column, OP_Goto, OP_IsType, OP_Next, OP_NotNull, OP_ResultRow};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;
        use sqliters_vdbe::vdbeaux::P4;

        let _switch = vdbe_host::ForceMachine::on();
        for declared in ["TEXT", "VARCHAR(17)", "CLOB"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(x {declared} NOT NULL);
                 INSERT INTO t VALUES (0),(2.5),('3.0'),(x'0102');"
            )).unwrap();
            let data = db.query("SELECT typeof(x) FROM t ORDER BY rowid", &[]).unwrap();
            assert_eq!(data.rows.iter().map(|row| row.get_str(0).unwrap()).collect::<Vec<_>>(),
                ["text", "text", "text", "blob"]);

            let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), 38);
            for (pc, target, mask) in [(17, 22, 0x0d), (22, 27, 0x1c)] {
                let op = &program.a_op[pc];
                assert_eq!((op.opcode, op.p1, op.p2, op.p3, op.p5),
                    (OP_IsType, 1, target, 0, mask));
                assert_eq!(op.p4, P4::Int32(5));
            }
            assert_eq!(program.a_op[18].opcode, OP_Column);
            assert_eq!((program.a_op[19].opcode, program.a_op[19].p2), (OP_NotNull, 22));
            assert_eq!((program.a_op[21].opcode, program.a_op[21].p2), (OP_Goto, 24));
            assert_eq!(program.a_op[24].opcode, OP_ResultRow);
            assert_eq!(program.a_op[27].opcode, OP_Next);
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0);
            stmt.reset().unwrap();
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_eq!(stmt.c_reprepare_status(), (1, false));
            stmt.finalize().unwrap();
        }
    }

    #[test]
    fn not_null_numeric_main_quick_check_rechecks_text_after_loading() {
        use sqliters_vdbe::opcodes::{OP_Affinity, OP_Column, OP_Goto, OP_IsType, OP_NotNull, OP_RealAffinity};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;
        use sqliters_vdbe::vdbeaux::P4;

        let _switch = vdbe_host::ForceMachine::on();
        for declared in ["INT", "INTEGER", "NUMERIC"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(x {declared} NOT NULL);
                 INSERT INTO t VALUES (0),(1),(2.5),('3.0'),('0x10'),('ordinary'),(x'0102');"
            )).unwrap();
            let data = db.query("SELECT typeof(x) FROM t ORDER BY rowid", &[]).unwrap();
            assert_eq!(data.rows.iter().map(|row| row.get_str(0).unwrap()).collect::<Vec<_>>(),
                ["integer", "integer", "real", "integer", "text", "text", "blob"]);

            let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), 41);
            for (pc, p1, p2, p3, mask) in [(17, 1, 22, 0, 0x0d), (22, 1, 30, 0, 0x1b),
                                          (25, -1, 30, 3, 0x1c)] {
                let op = &program.a_op[pc];
                assert_eq!((op.opcode, op.p1, op.p2, op.p3, op.p5), (OP_IsType, p1, p2, p3, mask));
                assert_eq!(op.p4, P4::Int32(5));
            }
            assert_eq!((program.a_op[19].opcode, program.a_op[19].p2), (OP_NotNull, 22));
            assert_eq!((program.a_op[21].opcode, program.a_op[21].p2), (OP_Goto, 27));
            let column = &program.a_op[23];
            assert_eq!((column.opcode, column.p1, column.p2, column.p3), (OP_Column, 1, 0, 3));
            let affinity = &program.a_op[24];
            assert_eq!((affinity.opcode, affinity.p1, affinity.p2), (OP_Affinity, 3, 1));
            assert_eq!(affinity.p4, P4::Static("C"));
            assert!(program.a_op.iter().all(|op| op.opcode != OP_RealAffinity));
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0);
            stmt.reset().unwrap();
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_eq!(stmt.c_reprepare_status(), (1, false));
            stmt.finalize().unwrap();
        }
    }

    #[test]
    fn not_null_real_main_quick_check_applies_real_affinity_twice() {
        use sqliters_vdbe::opcodes::{OP_Affinity, OP_Column, OP_Goto, OP_IsType, OP_NotNull, OP_RealAffinity};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;
        use sqliters_vdbe::vdbeaux::P4;

        let _switch = vdbe_host::ForceMachine::on();
        for declared in ["REAL", "FLOAT", "DOUBLE PRECISION"] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(x {declared} NOT NULL);
                 INSERT INTO t VALUES (0),(1),(2.5),('3.0'),('0x10'),('ordinary'),(x'0102');"
            )).unwrap();
            let data = db.query("SELECT typeof(x) FROM t ORDER BY rowid", &[]).unwrap();
            assert_eq!(data.rows.iter().map(|row| row.get_str(0).unwrap()).collect::<Vec<_>>(),
                ["real", "real", "real", "real", "text", "text", "blob"]);

            let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), 43);
            for (pc, p1, p2, p3, mask) in [(17, 1, 23, 0, 0x0d), (23, 1, 32, 0, 0x1b),
                                          (27, -1, 32, 3, 0x1c)] {
                let op = &program.a_op[pc];
                assert_eq!((op.opcode, op.p1, op.p2, op.p3, op.p5), (OP_IsType, p1, p2, p3, mask));
                assert_eq!(op.p4, P4::Int32(5));
            }
            for pc in [18, 24] {
                let column = &program.a_op[pc];
                assert_eq!((column.opcode, column.p1, column.p2, column.p3), (OP_Column, 1, 0, 3));
                let real = &program.a_op[pc + 1];
                assert_eq!((real.opcode, real.p1, real.p2, real.p3), (OP_RealAffinity, 3, 0, 0));
            }
            assert_eq!((program.a_op[20].opcode, program.a_op[20].p2), (OP_NotNull, 23));
            assert_eq!((program.a_op[22].opcode, program.a_op[22].p2), (OP_Goto, 29));
            let numeric = &program.a_op[26];
            assert_eq!((numeric.opcode, numeric.p1, numeric.p2), (OP_Affinity, 3, 1));
            assert_eq!(numeric.p4, P4::Static("C"));
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0);
            stmt.reset().unwrap();
            assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            assert_eq!(stmt.c_reprepare_status(), (1, false));
            stmt.finalize().unwrap();
        }
    }

    #[test]
    fn blob_main_quick_check_runs_a_simple_check_on_the_cursor_row() {
        use sqliters_vdbe::opcodes::{OP_Column, OP_Gt, OP_Integer};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

        let _switch = vdbe_host::ForceMachine::on();
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE t(x BLOB CHECK (x > 0));
             INSERT INTO t VALUES (NULL),(1),(2.5),('ordinary'),(x'0102');
             CREATE TABLE outside(x BLOB CHECK (x >= 0));
             INSERT INTO outside VALUES (1);"
        ).unwrap();
        let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
        let program = stmt.c_program_for_testing().unwrap();
        assert_eq!(program.a_op.len(), 35);
        let load = &program.a_op[17];
        assert_eq!((load.opcode, load.p1, load.p2, load.p3), (OP_Column, 1, 0, 11));
        let zero = &program.a_op[18];
        assert_eq!((zero.opcode, zero.p1, zero.p2), (OP_Integer, 0, 12));
        let compare = &program.a_op[19];
        assert_eq!((compare.opcode, compare.p1, compare.p2, compare.p3, compare.p5),
            (OP_Gt, 12, 24, 11, 81));
        assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
        assert!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false) > 0);
        stmt.reset().unwrap();
        assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
        assert_eq!(stmt.c_reprepare_status(), (1, false));
        stmt.finalize().unwrap();

        let mut other = db.prepare("PRAGMA main.quick_check(outside)").unwrap();
        assert!(other.c_program_for_testing().is_none());
        assert_eq!(other.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
        other.finalize().unwrap();

        db.execute_batch("PRAGMA ignore_check_constraints=ON;").unwrap();
        let mut ignored = db.prepare("PRAGMA main.quick_check(t)").unwrap();
        assert_eq!(ignored.c_program_for_testing().unwrap().a_op.len(), 28);
        assert_eq!(ignored.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
        ignored.finalize().unwrap();
    }

    #[test]
    fn blob_main_quick_check_uses_the_record_header_for_check_is_not_null() {
        use sqliters_vdbe::opcodes::{OP_Column, OP_Next, OP_NotNull};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

        let _switch = vdbe_host::ForceMachine::on();
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE t(x BLOB CHECK (x IS NOT NULL));
             INSERT INTO t VALUES (0),(1),(2.5),('3.0'),('0x10'),('ordinary'),(x'0102');"
        ).unwrap();
        let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
        let program = stmt.c_program_for_testing().unwrap();
        assert_eq!(program.a_op.len(), 34);
        let load = &program.a_op[17];
        assert_eq!((load.opcode, load.p1, load.p2, load.p3, load.p5), (OP_Column, 1, 0, 11, 128));
        let not_null = &program.a_op[18];
        assert_eq!((not_null.opcode, not_null.p1, not_null.p2), (OP_NotNull, 11, 23));
        assert_eq!(program.a_op[23].opcode, OP_Next);
        assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
        assert_eq!(stmt.step().unwrap(), StepResult::Done);
        assert_eq!(stmt.machine_stmt_status(SQLITE_STMTSTATUS_VM_STEP, false), 52);
        stmt.reset().unwrap();
        assert_eq!(stmt.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
        assert_eq!(stmt.c_reprepare_status(), (1, false));
        stmt.finalize().unwrap();
    }

    #[test]
    fn ignore_check_constraints_is_frozen_for_prepared_integrity_checks() {
        for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!(
                "PRAGMA encoding='{encoding}';
                 CREATE TABLE ck(v INTEGER CHECK(v > 0));
                 PRAGMA ignore_check_constraints = ON;
                 INSERT INTO ck VALUES(-1);"
            ))
            .unwrap();
            let mut full = conn.prepare("PRAGMA integrity_check").unwrap();
            let mut quick = conn.prepare("PRAGMA quick_check").unwrap();
            let disable = conn.prepare("PRAGMA ignore_check_constraints = OFF").unwrap();
            for stmt in [&mut full, &mut quick] {
                let StepResult::Row(row) = stmt.step().unwrap() else {
                    panic!("expected integrity diagnostic row");
                };
                assert_eq!(row.get_str(0), Some("ok"));
                assert_eq!(stmt.step().unwrap(), StepResult::Done);
                stmt.reset().unwrap();
            }
            for sql in ["PRAGMA integrity_check", "PRAGMA quick_check"] {
                let result = conn.query(sql, &[]).unwrap();
                assert_eq!(result.rows[0].get_str(0), Some("CHECK constraint failed in ck"));
            }
            disable.finalize().unwrap();
            conn.execute("PRAGMA ignore_check_constraints = OFF").unwrap();
            for stmt in [&mut full, &mut quick] {
                let StepResult::Row(row) = stmt.step().unwrap() else {
                    panic!("expected integrity diagnostic row after reprepare");
                };
                assert_eq!(row.get_str(0), Some("CHECK constraint failed in ck"));
                assert_eq!(stmt.step().unwrap(), StepResult::Done);
            }
        }
    }

    /// `PRAGMA integrity_check` / `quick_check` must answer like C SQLite 3.54.1. Every expected
    /// row below is what the reference `sqlite3` prints for the same file.
    #[test]
    fn integrity_check_reports_what_c_sqlite_reports() {
        fn open(vfs: &Arc<MemoryVfs>, path: &Path) -> Connection {
            Connection::open_with_vfs(
                vfs.clone(),
                Some(path),
                OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
            )
            .unwrap()
        }
        fn rows(conn: &Connection, sql: &str) -> Vec<String> {
            conn.query(sql, &[])
                .unwrap()
                .rows
                .iter()
                .map(|r| r.get_str(0).unwrap().to_owned())
                .collect()
        }
        fn patch(vfs: &MemoryVfs, path: &Path, offset: u64, bytes: &[u8]) {
            let file = vfs
                .open(Some(path), OpenFlags::READWRITE | OpenFlags::MAIN_DB)
                .unwrap();
            file.write_at(bytes, offset).unwrap();
        }

        // 1. Rows that violate what the (edited) schema declares.
        let vfs = Arc::new(MemoryVfs::new());
        let path = Path::new("/rows.db");
        let conn = open(&vfs, path);
        conn.execute_batch(
            "PRAGMA page_size=1024;
             CREATE TABLE t1(a,b);
             CREATE INDEX t1a ON t1(a);
             INSERT INTO t1 VALUES(1,1),(2,2),(3,3),(2,4),(NULL,5),(NULL,6);
             CREATE TABLE s(id INTEGER PRIMARY KEY, i, t, r, bl, any1);
             INSERT INTO s VALUES(1, 5, 'x', 1.5, x'00', 1),(2, 'five', 7, 'r', 9, 'z'),
                                 (3, 2.5, x'01', 3, 'b', NULL),(4, NULL, NULL, NULL, NULL, NULL);
             CREATE TABLE aff(x, y, z);
             INSERT INTO aff VALUES(1, '12', 'abc'),(2.5, '1e2', 5),('t', ' 7 ', 7.5),(x'00', 'x1', NULL);
             CREATE TABLE ck(p, q);
             INSERT INTO ck VALUES(1, 2),(5, 1),(NULL, 3),(7, NULL),(0, 0);
             CREATE TABLE w(k TEXT PRIMARY KEY, v) WITHOUT ROWID;
             INSERT INTO w VALUES('a',1),('b',2),('c',NULL);",
        )
        .unwrap();
        assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
        assert_eq!(rows(&conn, "PRAGMA quick_check"), ["ok"]);
        conn.execute_batch(
            "PRAGMA writable_schema=ON;
             UPDATE sqlite_master SET sql='CREATE UNIQUE INDEX t1a ON t1(a)' WHERE name='t1a';
             UPDATE sqlite_master SET sql='CREATE TABLE t1(a NOT NULL,b)' WHERE name='t1';
             UPDATE sqlite_master SET sql='CREATE TABLE s(id INTEGER PRIMARY KEY, i INT, t TEXT, r REAL, bl BLOB, any1 ANY) STRICT' WHERE name='s';
             UPDATE sqlite_master SET sql='CREATE TABLE aff(x TEXT, y NUMERIC, z INTEGER)' WHERE name='aff';
             UPDATE sqlite_master SET sql='CREATE TABLE ck(p, q, CHECK(p > q), CHECK(q <> 3))' WHERE name='ck';
             UPDATE sqlite_master SET sql='CREATE TABLE w(k TEXT PRIMARY KEY, v NOT NULL) WITHOUT ROWID' WHERE name='w';
             PRAGMA writable_schema=OFF;",
        )
        .unwrap();
        assert!(conn.try_close().is_ok());
        let conn = open(&vfs, path);
        let full = [
            "NULL value in w.v",
            "CHECK constraint failed in ck",
            "CHECK constraint failed in ck",
            "CHECK constraint failed in ck",
            "non-unique entry in index t1a",
            "NULL value in t1.a",
            "non-unique entry in index t1a",
            "NULL value in t1.a",
            "non-INT value in s.i",
            "non-TEXT value in s.t",
            "non-REAL value in s.r",
            "non-BLOB value in s.bl",
            "non-INT value in s.i",
            "non-TEXT value in s.t",
            "non-BLOB value in s.bl",
            "NUMERIC value in aff.x",
            "TEXT value in aff.y",
            "NUMERIC value in aff.x",
            "TEXT value in aff.y",
            "TEXT value in aff.y",
        ];
        assert_eq!(rows(&conn, "PRAGMA integrity_check"), full);
        // quick_check skips the index checks only.
        let quick: Vec<&str> = full
            .iter()
            .copied()
            .filter(|m| !m.starts_with("non-unique"))
            .collect();
        assert_eq!(rows(&conn, "PRAGMA quick_check"), quick);
        // The argument is an error limit or the one table to check.
        assert_eq!(rows(&conn, "PRAGMA integrity_check(4)"), full[..4]);
        assert_eq!(rows(&conn, "PRAGMA integrity_check(1)"), full[..1]);
        assert_eq!(rows(&conn, "PRAGMA integrity_check(0)"), full);
        assert_eq!(rows(&conn, "PRAGMA integrity_check(s)"), full[8..15]);
        assert_eq!(rows(&conn, "PRAGMA quick_check(aff)"), full[15..]);
        assert_eq!(rows(&conn, "PRAGMA main.integrity_check(w)"), full[..1]);
        assert_eq!(rows(&conn, "PRAGMA integrity_check(sqlite_schema)"), ["ok"]);
        for (sql, missing) in [
            ("PRAGMA integrity_check(xyz)", "xyz"),
            ("PRAGMA integrity_check='4'", "4"),
        ] {
            let err = conn.query(sql, &[]).unwrap_err();
            assert_eq!(err.message, format!("no such table: {missing}"), "{sql}");
        }
        assert_eq!(
            conn.query("PRAGMA quick_check", &[]).unwrap().column_names,
            ["quick_check"]
        );
        assert_eq!(
            conn.query("PRAGMA integrity_check", &[])
                .unwrap()
                .column_names,
            ["integrity_check"]
        );
        assert!(conn.try_close().is_ok());

        // 2. An index that lost its entries (`pragma-3.2` .. `pragma-3.7` of pragma.test) and a
        //    page whose header disagrees with its content.
        let vfs = Arc::new(MemoryVfs::new());
        let path = Path::new("/pages.db");
        let conn = open(&vfs, path);
        conn.execute_batch(
            "PRAGMA page_size=1024; PRAGMA auto_vacuum=OFF;
             BEGIN;
             CREATE TABLE t2(a,b,c);
             CREATE INDEX i2 ON t2(a);
             INSERT INTO t2 VALUES(11,2,3);
             INSERT INTO t2 VALUES(22,3,4);
             COMMIT;",
        )
        .unwrap();
        let roots = conn
            .query("SELECT rootpage FROM sqlite_master ORDER BY name", &[])
            .unwrap();
        let root_of = |i: usize| match roots.rows[i].values()[0] {
            Value::Integer(pg) => pg as u64,
            ref other => panic!("rootpage {other:?}"),
        };
        let (i2_root, t2_root) = (root_of(0), root_of(1));
        assert!(conn.try_close().is_ok());

        // The index root becomes an empty leaf.
        patch(
            &vfs,
            path,
            1024 * (i2_root - 1),
            &[0x0a, 0, 0, 0, 0, 0x04, 0, 0, 0, 0, 0],
        );
        let conn = open(&vfs, path);
        let lost = [
            "wrong # of entries in index i2",
            "row 1 missing from index i2",
            "row 2 missing from index i2",
        ];
        assert_eq!(rows(&conn, "PRAGMA integrity_check"), lost);
        assert_eq!(rows(&conn, "PRAGMA integrity_check=1"), lost[..1]);
        assert_eq!(rows(&conn, "PRAGMA integrity_check=t2"), lost);
        assert_eq!(rows(&conn, "PRAGMA quick_check"), lost[..1]);
        assert_eq!(rows(&conn, "PRAGMA integrity_check=sqlite_schema"), ["ok"]);
        conn.execute_batch("REINDEX t2").unwrap();
        assert_eq!(rows(&conn, "PRAGMA integrity_check"), ["ok"]);
        assert!(conn.try_close().is_ok());

        // The table leaf claims five fragmented bytes it does not have: all b-tree level
        // findings of one database come back as a single row.
        patch(&vfs, path, 1024 * (t2_root - 1) + 7, &[5]);
        let conn = open(&vfs, path);
        let frag = format!(
            "*** in database main ***\nFragmentation of 0 bytes reported as 5 on page {t2_root}"
        );
        assert_eq!(rows(&conn, "PRAGMA integrity_check"), [frag.as_str()]);
        assert_eq!(rows(&conn, "PRAGMA quick_check"), [frag.as_str()]);
        assert_eq!(rows(&conn, "PRAGMA integrity_check(t2)"), [frag.as_str()]);
        assert_eq!(rows(&conn, "PRAGMA integrity_check(sqlite_schema)"), ["ok"]);
        assert!(conn.try_close().is_ok());
    }
}

#[cfg(test)]
mod backup_c_align_5i_tests;
#[cfg(test)]
mod backup_c_align_5j_tests;
#[cfg(test)]
mod backup_locking_tests;
#[cfg(test)]
mod c_align_5g_tests;
#[cfg(test)]
mod c_align_5h_tests;
#[cfg(test)]
mod c_align_5j_tests;
#[cfg(test)]
mod c_align_h1_tests;
#[cfg(test)]
mod c_align_h1b_tests;
#[cfg(test)]
mod c_align_h2_tests;
#[cfg(test)]
mod c_align_h3_tests;
#[cfg(test)]
mod c_align_h4_tests;
#[cfg(test)]
mod c_align_h5_tests;
#[cfg(test)]
mod c_align_h6_tests;
#[cfg(test)]
mod c_align_h7_tests;
#[cfg(test)]
mod c_align_h7b_tests;
#[cfg(test)]
mod c_align_h6b_tests;
#[cfg(test)]
mod c_align_v1_tests;
#[cfg(test)]
mod c_align_v2_tests;
#[cfg(test)]
mod c_align_v3_tests;
#[cfg(test)]
mod c_align_m1_tests;
#[cfg(test)]
mod c_align_m2_tests;
#[cfg(test)]
mod c_align_m3_tests;
#[cfg(test)]
mod c_align_m3c_tests;
/// Regression tests for behaviour that has to match C SQLite 3.54.1 (step 5e): every expected
/// value below is what the reference `sqlite3` produces for the same statements.
#[cfg(test)]
mod fts5_c_compat_tests;

#[cfg(test)]
mod c_parity_tests {
    use super::*;
    use sqliters_vfs::MemoryVfs;


    #[test]
    fn connection_drop_rollback_hook_catches_panic_and_prevents_reentry() {
        for explicit in [false, true] {
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch("CREATE TABLE t(x); BEGIN; INSERT INTO t VALUES(1);")
                .unwrap();
            let weak = Arc::downgrade(&conn.shared);
            let attempts = Arc::new(Mutex::new(Vec::new()));
            let observed = Arc::clone(&attempts);
            conn.rollback_hook(Some(Box::new(move || {
                let reentry = weak.upgrade().map(|shared| match shared.enter() {
                    Err(error) => error.code,
                    Ok(_) => panic!("rollback callback reentered closing connection"),
                });
                observed.lock().unwrap().push(reentry);
                panic!("rollback callback panic");
            })))
            .unwrap();

            let closed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if explicit {
                    assert!(conn.try_close().is_ok());
                } else {
                    drop(conn);
                }
            }));
            assert!(closed.is_ok());
            let expected = explicit.then_some(ErrorCode::Misuse);
            assert_eq!(&*attempts.lock().unwrap(), &[expected]);
        }
    }

    fn open(vfs: &Arc<MemoryVfs>, path: &Path) -> Connection {
        Connection::open_with_vfs(
            vfs.clone(),
            Some(path),
            OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MAIN_DB,
        )
        .unwrap()
    }
    fn file_bytes(vfs: &MemoryVfs, path: &Path) -> Vec<u8> {
        let file = vfs
            .open(Some(path), OpenFlags::READONLY | OpenFlags::MAIN_DB)
            .unwrap();
        let mut bytes = vec![0u8; file.file_size().unwrap() as usize];
        assert_eq!(file.read_at(&mut bytes, 0).unwrap(), bytes.len());
        bytes
    }
    fn count(haystack: &[u8], needle: &[u8]) -> usize {
        haystack
            .windows(needle.len())
            .filter(|w| *w == needle)
            .count()
    }
    /// The single integer a statement returns, or `None` when it returns no row.
    fn int(conn: &Connection, sql: &str) -> Option<i64> {
        let res = conn.query(sql, &[]).unwrap();
        res.rows.first().map(|r| r.get_i64(0).unwrap())
    }
    fn texts(conn: &Connection, sql: &str) -> Vec<String> {
        conn.query(sql, &[])
            .unwrap()
            .rows
            .iter()
            .map(|r| r.get_str(0).unwrap().to_owned())
            .collect()
    }

    /// `PRAGMA secure_delete` (`pragma.c` `PragTyp_SECURE_DELETE`): every form returns the
    /// setting, `FAST` is 2, other values are booleans, an unqualified assignment reaches every
    /// open database, `ATTACH` inherits the mode of `main`.
    #[test]
    fn secure_delete_pragma_forms() {
        let conn = Connection::open_in_memory().unwrap();
        let col = conn.query("PRAGMA secure_delete", &[]).unwrap();
        assert_eq!(col.column_names, ["secure_delete"]);
        for (sql, want) in [
            ("PRAGMA secure_delete", 0),
            ("PRAGMA secure_delete=FAST", 2),
            ("PRAGMA secure_delete", 2),
            ("PRAGMA secure_delete=ON", 1),
            ("PRAGMA main.secure_delete=0", 0),
            ("PRAGMA secure_delete", 0),
            ("PRAGMA secure_delete=2", 1),
            ("PRAGMA secure_delete=3", 1),
            ("PRAGMA secure_delete=foo", 0),
            ("PRAGMA secure_delete(1)", 1),
            // `temp` is opened by the qualified query and was not open for the assignments.
            ("PRAGMA temp.secure_delete", 0),
            ("PRAGMA secure_delete='fast'", 2),
            ("PRAGMA temp.secure_delete", 2),
            ("PRAGMA temp.secure_delete=off", 0),
            ("PRAGMA secure_delete", 2),
            ("PRAGMA secure_delete=-1", 0),
            ("PRAGMA secure_delete=256", 1),
            ("PRAGMA secure_delete=1.5", 1),
            ("PRAGMA secure_delete=0x10", 1),
            ("PRAGMA secure_delete=00", 0),
            ("PRAGMA secure_delete=yes", 1),
            ("PRAGMA secure_delete=no", 0),
            ("PRAGMA secure_delete=fAsT", 2),
        ] {
            assert_eq!(int(&conn, sql), Some(want), "{sql}");
        }
        conn.execute_batch("ATTACH ':memory:' AS a2").unwrap();
        assert_eq!(int(&conn, "PRAGMA a2.secure_delete"), Some(2));
        assert_eq!(int(&conn, "PRAGMA a2.secure_delete=1"), Some(1));
        assert_eq!(int(&conn, "PRAGMA secure_delete"), Some(2));
        assert_eq!(int(&conn, "PRAGMA secure_delete=off"), Some(0));
        assert_eq!(int(&conn, "PRAGMA a2.secure_delete"), Some(0));
    }

    /// With `secure_delete` on, nothing of a deleted / replaced / dropped row may stay in the
    /// database file — in rollback and WAL mode, with and without auto-vacuum, for table rows,
    /// index entries, overflow pages, truncated and dropped tables, deleted schema rows and
    /// after `VACUUM`. With the mode off the same script leaves the content behind (which is
    /// what makes the assertion meaningful) and the file is otherwise identical in structure.
    #[test]
    fn secure_delete_leaves_no_deleted_content_in_the_file() {
        fn script(mode: &str, journal: &str, auto_vacuum: &str) -> String {
            let mut sql = format!(
                "PRAGMA auto_vacuum={auto_vacuum};\nPRAGMA journal_mode={journal};\n\
                 PRAGMA secure_delete={mode};\n\
                 CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT);\n\
                 CREATE INDEX tb ON t(b);\n\
                 CREATE TABLE big(id INTEGER PRIMARY KEY, b TEXT);\n\
                 CREATE TABLE gone(id INTEGER PRIMARY KEY, b TEXT);\n\
                 CREATE INDEX gone_b ON gone(b);\n\
                 CREATE TABLE emptied(id INTEGER PRIMARY KEY, b TEXT);\n\
                 CREATE TABLE one(id INTEGER PRIMARY KEY, b TEXT UNIQUE);\n\
                 CREATE VIEW v_doomed AS SELECT 'DELME-in-a-view-definition' AS x;\n\
                 BEGIN;\n"
            );
            for i in 1..=400 {
                let tag = if i % 3 == 0 { "DELME" } else { "KEEPME" };
                let pad = "p".repeat(5 + (i * 7) % 60);
                sql.push_str(&format!(
                    "INSERT INTO t VALUES({i},{i},'{tag}-{i}-{pad}');\n"
                ));
                sql.push_str(&format!(
                    "INSERT INTO gone VALUES({i},'DELME-{i}-{pad}');\n"
                ));
                sql.push_str(&format!(
                    "INSERT INTO emptied VALUES({i},'DELME-{i}-{pad}');\n"
                ));
            }
            for i in 1..=6 {
                let wide = "DELME".repeat(1500);
                sql.push_str(&format!("INSERT INTO big VALUES({i},'{wide}{i}');\n"));
            }
            sql.push_str("INSERT INTO one VALUES(1,'DELME-only-row');\nCOMMIT;\n");
            sql.push_str(
                "DELETE FROM t WHERE id%3=0 AND id%2=0;\n\
                 UPDATE t SET b='KEEPME-'||id WHERE id%3=0 AND id%2=1 AND id<200;\n\
                 UPDATE t SET b='KEEPME-'||id||'-grown-well-beyond-the-length-of-the-old-value-\
                 so-that-the-cell-has-to-move-somewhere-else' WHERE id%3=0 AND id%2=1;\n\
                 DELETE FROM big WHERE id<>3;\n\
                 UPDATE big SET b='KEEPME';\n\
                 DELETE FROM emptied;\n\
                 DROP TABLE gone;\n\
                 DELETE FROM one;\n\
                 DROP VIEW v_doomed;\n",
            );
            sql
        }
        for journal in ["delete", "wal"] {
            for auto_vacuum in ["none", "full"] {
                let mut residue = Vec::new();
                for mode in ["OFF", "ON", "FAST"] {
                    let vfs = Arc::new(MemoryVfs::new());
                    let path = Path::new("/sd.db");
                    let conn = open(&vfs, path);
                    conn.execute_batch(&script(mode, journal, auto_vacuum))
                        .unwrap();
                    assert_eq!(texts(&conn, "PRAGMA integrity_check"), ["ok"]);
                    assert_eq!(int(&conn, "SELECT count(*) FROM t"), Some(334));
                    if journal == "wal" {
                        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                            .unwrap();
                    }
                    let before_vacuum = count(&file_bytes(&vfs, path), b"DELME");
                    conn.execute_batch("VACUUM").unwrap();
                    if journal == "wal" {
                        conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                            .unwrap();
                    }
                    assert!(conn.try_close().is_ok());
                    let bytes = file_bytes(&vfs, path);
                    assert_eq!(
                        count(&bytes, b"DELME"),
                        0,
                        "{journal}/{auto_vacuum}/{mode}: content survived VACUUM"
                    );
                    assert!(count(&bytes, b"KEEPME") >= 334);
                    residue.push((mode, before_vacuum));
                }
                assert!(
                    residue[0].1 > 0,
                    "{journal}/{auto_vacuum}: with secure_delete=OFF deleted cells stay in place"
                );
                assert_eq!(residue[1].1, 0, "{journal}/{auto_vacuum}: secure_delete=ON");
                // FAST zeroes freed cells but, as in C (`freePage2` tests `BTS_SECURE_DELETE`
                // only), not the pages that go to the free list.
                assert!(
                    residue[2].1 <= residue[0].1,
                    "{journal}/{auto_vacuum}: secure_delete=FAST leaves {} markers, OFF {}",
                    residue[2].1,
                    residue[0].1
                );
            }
        }
    }

    /// Verify the rows and result columns of setting PRAGMAs on an in-memory connection.
    #[test]
    fn pragmas_that_report_a_setting_return_one_row() {
        let conn = Connection::open_in_memory().unwrap();
        for (sql, want) in [
            ("PRAGMA analysis_limit", Some(0)),
            ("PRAGMA analysis_limit=100", Some(100)),
            ("PRAGMA analysis_limit=-5", Some(100)),
            ("PRAGMA analysis_limit=abc", Some(100)),
            ("PRAGMA analysis_limit=0x10", Some(16)),
            ("PRAGMA analysis_limit=1.5", Some(16)),
            ("PRAGMA analysis_limit='20'", Some(20)),
            ("PRAGMA analysis_limit=4294967297", Some(1)),
            ("PRAGMA analysis_limit=2147483648", Some(0)),
            (
                "PRAGMA analysis_limit=9223372036854775807",
                Some(2_147_483_647),
            ),
            ("PRAGMA main.analysis_limit=3", Some(3)),
            ("PRAGMA temp.analysis_limit", Some(3)),
            ("PRAGMA analysis_limit(44)", Some(44)),
            ("PRAGMA analysis_limit=+7", Some(7)),
            ("PRAGMA analysis_limit=on", Some(7)),
            ("PRAGMA analysis_limit=' 12 '", Some(12)),
            ("PRAGMA analysis_limit='0X1f'", Some(31)),
            ("PRAGMA analysis_limit='12abc'", Some(31)),
            ("PRAGMA analysis_limit=0", Some(0)),
            ("PRAGMA cell_size_check", Some(0)),
            ("PRAGMA cell_size_check=1", None),
            ("PRAGMA cell_size_check", Some(1)),
            ("PRAGMA cell_size_check=off", None),
            ("PRAGMA cell_size_check", Some(0)),
            ("PRAGMA main.cell_size_check=yes", None),
            ("PRAGMA temp.cell_size_check", Some(1)),
            ("PRAGMA cell_size_check=foo", None),
            ("PRAGMA cell_size_check", Some(0)),
            ("PRAGMA cell_size_check(true)", None),
            ("PRAGMA cell_size_check", Some(1)),
            ("PRAGMA cell_size_check=-1", None),
            ("PRAGMA cell_size_check", Some(0)),
            ("PRAGMA mmap_size", None),
            ("PRAGMA mmap_size=1048576", None),
            ("PRAGMA main.mmap_size", None),
            ("PRAGMA data_version", Some(1)),
            ("PRAGMA data_version=7", Some(1)),
            ("PRAGMA temp.data_version", Some(1)),
        ] {
            assert_eq!(int(&conn, sql), want, "{sql}");
        }
        for (sql, name) in [
            ("PRAGMA analysis_limit", "analysis_limit"),
            ("PRAGMA cell_size_check", "cell_size_check"),
            ("PRAGMA mmap_size", "mmap_size"),
            ("PRAGMA data_version", "data_version"),
        ] {
            assert_eq!(conn.query(sql, &[]).unwrap().column_names, [name], "{sql}");
        }
    }

    /// `ANALYZE` under `PRAGMA analysis_limit` produces the `sqlite_stat1` rows C produces:
    /// the scan of an index stops (or skips ahead) once the limit is exceeded, the first number
    /// is still the exact entry count, the averages come from the rows visited.
    #[test]
    fn analyze_honours_analysis_limit() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, a INT, b TEXT, c INT);
             CREATE INDEX ta ON t(a);
             CREATE INDEX tab ON t(a,b);
             CREATE INDEX tc ON t(c DESC, a);
             CREATE TABLE same(a INT, b INT);
             CREATE INDEX sab ON same(a,b);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<2000)
               INSERT INTO t SELECT i, CASE WHEN i%40=0 THEN NULL ELSE i%7 END, 'v'||(i%13), i/50 FROM n;
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<900)
               INSERT INTO same SELECT 5, i%3 FROM n;",
        )
        .unwrap();
        let unlimited = [
            "sab=900 900 300",
            "ta=2000 250",
            "tab=2000 250 20",
            "tc=2000 49 7",
        ];
        for (limit, want) in [
            (0, unlimited),
            (
                1,
                ["sab=900 2 2", "ta=2000 2", "tab=2000 2 2", "tc=2000 1 1"],
            ),
            (
                10,
                [
                    "sab=900 11 11",
                    "ta=2000 11",
                    "tab=2000 11 6",
                    "tc=2000 6 3",
                ],
            ),
            (
                300,
                [
                    "sab=900 301 151",
                    "ta=2000 151",
                    "tab=2000 151 13",
                    "tc=2000 43 7",
                ],
            ),
            (5000, unlimited),
        ] {
            assert_eq!(
                int(&conn, &format!("PRAGMA analysis_limit={limit}")),
                Some(limit)
            );
            conn.execute_batch("ANALYZE").unwrap();
            assert_eq!(
                texts(
                    &conn,
                    "SELECT idx||'='||stat FROM sqlite_stat1 ORDER BY idx"
                ),
                want,
                "analysis_limit={limit}"
            );
        }
    }

    /// `PRAGMA data_version` moves when another connection commits and stays put for commits,
    /// rollbacks, `VACUUM` and checkpoints of the connection itself. The absolute values are
    /// C's (1 after open; +1 for the first snapshot through a WAL).
    #[test]
    fn data_version_changes_only_for_other_connections() {
        for (journal, start) in [("delete", 1i64), ("wal", 2), ("truncate", 1)] {
            let vfs = Arc::new(MemoryVfs::new());
            let path = Path::new("/dv.db");
            let a = open(&vfs, path);
            let b = open(&vfs, path);
            let dv = |c: &Connection| int(c, "PRAGMA data_version").unwrap();
            a.execute_batch(&format!(
                "PRAGMA journal_mode={journal}; CREATE TABLE t(a);"
            ))
            .unwrap();
            assert_eq!(int(&b, "SELECT count(*) FROM t"), Some(0));
            assert_eq!(dv(&a), start, "{journal}");
            a.execute_batch(
                "INSERT INTO t VALUES(1);
                 BEGIN; INSERT INTO t VALUES(2); COMMIT;
                 BEGIN; INSERT INTO t VALUES(3); ROLLBACK;
                 CREATE INDEX ta ON t(a); DROP INDEX ta;
                 PRAGMA user_version=3;
                 VACUUM;",
            )
            .unwrap();
            assert_eq!(dv(&a), start, "{journal}: own commits");

            b.execute_batch("INSERT INTO t VALUES(10)").unwrap();
            assert_eq!(dv(&a), start + 1, "{journal}: commit by another connection");
            assert_eq!(dv(&a), start + 1, "{journal}: stable between changes");
            b.execute_batch("BEGIN; INSERT INTO t VALUES(11); ROLLBACK;")
                .unwrap();
            assert_eq!(int(&b, "SELECT count(*) FROM t"), Some(3));
            assert_eq!(dv(&a), start + 1, "{journal}: rollback / read elsewhere");
            b.execute_batch("BEGIN; INSERT INTO t VALUES(12); INSERT INTO t VALUES(13); COMMIT;")
                .unwrap();
            assert_eq!(dv(&a), start + 2, "{journal}: one transaction, one step");
            a.execute_batch("INSERT INTO t VALUES(4)").unwrap();
            assert_eq!(
                dv(&a),
                start + 2,
                "{journal}: own commit after a foreign one"
            );

            // Inside a read transaction the snapshot, and with it the value, is frozen.
            a.execute_batch("BEGIN; SELECT count(*) FROM t;").unwrap();
            if journal == "wal" {
                b.execute_batch("INSERT INTO t VALUES(30)").unwrap();
            }
            assert_eq!(dv(&a), start + 2, "{journal}: inside own read transaction");
            a.execute_batch("COMMIT").unwrap();
            let expect = if journal == "wal" {
                start + 3
            } else {
                start + 2
            };
            assert_eq!(dv(&a), expect, "{journal}: after the read transaction");

            // The other connection kept its own count.
            assert!(dv(&b) > 1);
            assert!(a.try_close().is_ok());
            assert!(b.try_close().is_ok());
        }
    }

    /// `PRAGMA cell_size_check=ON` (`btreeCellSizeCheck`): a b-tree page with a cell pointer
    /// outside the cell content area, or a cell that runs past the end of the page, is refused
    /// with `SQLITE_CORRUPT` as soon as the page is loaded — also for statements that never
    /// touch the damaged cell, which is all the lazy validation without the pragma notices.
    #[test]
    fn cell_size_check_validates_pages_on_load() {
        let vfs = Arc::new(MemoryVfs::new());
        let path = Path::new("/csc.db");
        let conn = open(&vfs, path);
        conn.execute_batch(
            "PRAGMA page_size=1024;
             CREATE TABLE t(id INTEGER PRIMARY KEY, b TEXT);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM n WHERE i<600)
               INSERT INTO t SELECT i, 'row-'||i||'-'||substr('xxxxxxxxxxxxxxxxxxxxxxxx',1,i%23) FROM n;
             CREATE TABLE healthy(id INTEGER PRIMARY KEY, b TEXT);
             INSERT INTO healthy VALUES(1,'one');",
        )
        .unwrap();
        let root = int(&conn, "SELECT rootpage FROM sqlite_schema WHERE name='t'").unwrap();
        assert!(conn.try_close().is_ok());

        // The root is an interior page; damage its second leaf: point the last cell at
        // `usable - 2`, beyond the last possible cell offset (`usable - 4`).
        let bytes = file_bytes(&vfs, path);
        let page = |n: usize| &bytes[(n - 1) * 1024..n * 1024];
        let root_page = page(root as usize);
        assert_eq!(root_page[0], 0x05, "table root must be an interior page");
        let cell1 = u16::from_be_bytes([root_page[14], root_page[15]]) as usize;
        let leaf = u32::from_be_bytes(root_page[cell1..cell1 + 4].try_into().unwrap()) as usize;
        let leaf_page = page(leaf);
        assert_eq!(leaf_page[0], 0x0d);
        let n_cell = u16::from_be_bytes([leaf_page[3], leaf_page[4]]) as usize;
        let first_ptr = u16::from_be_bytes([leaf_page[8], leaf_page[9]]) as usize;
        // Rowid of the first cell of that leaf: payload-size varint, then the rowid varint.
        let (_, n1) = sqliters_types::get_varint(&leaf_page[first_ptr..]).unwrap();
        let (first_rowid, _) =
            sqliters_types::get_varint_i64(&leaf_page[first_ptr + n1..]).unwrap();
        {
            let file = vfs
                .open(Some(path), OpenFlags::READWRITE | OpenFlags::MAIN_DB)
                .unwrap();
            let slot = (leaf - 1) * 1024 + 8 + 2 * (n_cell - 1);
            file.write_at(&1022u16.to_be_bytes(), slot as u64).unwrap();
        }

        let probe = format!("SELECT id FROM t WHERE id={first_rowid}");
        // Without the check the undamaged first cell of the page is still served.
        let conn = open(&vfs, path);
        assert_eq!(int(&conn, "PRAGMA cell_size_check"), Some(0));
        assert_eq!(int(&conn, &probe), Some(first_rowid));
        assert!(conn.try_close().is_ok());

        let conn = open(&vfs, path);
        conn.execute_batch("PRAGMA cell_size_check=ON").unwrap();
        for sql in [
            probe.clone(),
            format!("UPDATE t SET b='z' WHERE id={first_rowid}"),
            format!("DELETE FROM t WHERE id={}", first_rowid + 1),
            "SELECT sum(length(b)) FROM t".to_owned(),
        ] {
            let err = conn.query(&sql, &[]).unwrap_err();
            assert_eq!(err.code, ErrorCode::Corrupt, "{sql}");
            assert_eq!(err.message, "database disk image is malformed", "{sql}");
        }
        // Pages without a bad cell are not affected, in this and in other tables.
        assert_eq!(int(&conn, "SELECT id FROM t WHERE id=1"), Some(1));
        assert_eq!(texts(&conn, "SELECT b FROM healthy"), ["one"]);
        assert!(conn.try_close().is_ok());

        // The flag belongs to the connection: a database attached later is checked as well.
        let other = open(&vfs, Path::new("/other.db"));
        other
            .execute_batch("PRAGMA cell_size_check=ON; ATTACH '/csc.db' AS x;")
            .unwrap();
        let attached_probe = format!("SELECT id FROM x.t WHERE id={first_rowid}");
        let err = other.query(&attached_probe, &[]).unwrap_err();
        assert_eq!(err.code, ErrorCode::Corrupt);
        other.execute_batch("PRAGMA cell_size_check=OFF").unwrap();
        assert_eq!(int(&other, &attached_probe), Some(first_rowid));
        assert!(other.try_close().is_ok());
    }

    /// `ALTER TABLE ... ADD COLUMN` (`sqlite3AlterFinishAddColumn`, `alter.c`): the column
    /// definition is spliced into the stored `CREATE TABLE` text exactly as written (C's
    /// `addColOffset` rule), rows that predate the column read the default the way
    /// `sqlite3ValueFromExpr` folds it, and every refusal carries C's message and
    /// `SQLITE_ERROR` — the checks that only apply to a table with rows included. Each expected
    /// value is what the reference `sqlite3` 3.54.1 produces: `Ok((stored sql,
    /// typeof|quote of the new column in the first existing row))` or `Err(message)`.
    #[test]
    fn alter_table_add_column_matches_c() {
        type Want = std::result::Result<(&'static str, &'static str), &'static str>;
        #[rustfmt::skip]
        let cases: &[(&str, &str, &str, usize, bool, Want)] = &[
            ("CREATE TABLE t(a);", "t", "b", 2, false, Ok(("CREATE TABLE t(a, b)", "null|NULL"))),
            ("CREATE TABLE t(a);", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE t(a);", "t", "c TEXT DEFAULT 'x y'", 2, false, Ok(("CREATE TABLE t(a, c TEXT DEFAULT 'x y')", "text|'x y'"))),
            ("CREATE TABLE t(a);", "t", "e DEFAULT -5", 2, false, Ok(("CREATE TABLE t(a, e DEFAULT -5)", "integer|-5"))),
            ("CREATE TABLE t(a);", "t", "f DEFAULT NULL", 2, false, Ok(("CREATE TABLE t(a, f DEFAULT NULL)", "null|NULL"))),
            ("CREATE TABLE t(a);", "t", "g INT NOT NULL DEFAULT 0 CHECK(g >= 0)", 2, false, Ok(("CREATE TABLE t(a, g INT NOT NULL DEFAULT 0 CHECK(g >= 0))", "integer|0"))),
            ("CREATE TABLE t(a);", "t", "h REFERENCES t(a)", 2, false, Ok(("CREATE TABLE t(a, h REFERENCES t(a))", "null|NULL"))),
            ("CREATE TABLE t(a);", "t", "i GENERATED ALWAYS AS (a+1)", 2, false, Ok(("CREATE TABLE t(a, i GENERATED ALWAYS AS (a+1))", "integer|11"))),
            ("CREATE TABLE t(a);", "t", "i2 AS (a+1) VIRTUAL", 2, false, Ok(("CREATE TABLE t(a, i2 AS (a+1) VIRTUAL)", "integer|11"))),
            ("CREATE TABLE t(a);", "t", "j DEFAULT 1.5 COLLATE nocase", 2, false, Ok(("CREATE TABLE t(a, j DEFAULT 1.5 COLLATE nocase)", "real|1.5"))),
            ("CREATE TABLE t(a);", "t", "\"k k\" DEFAULT x'00'", 2, false, Ok(("CREATE TABLE t(a, \"k k\" DEFAULT x'00')", "blob|X'00'"))),
            ("CREATE TABLE t(a);", "t", "k2 BLOB DEFAULT X'0102ff'", 2, false, Ok(("CREATE TABLE t(a, k2 BLOB DEFAULT X'0102ff')", "blob|X'0102FF'"))),
            ("CREATE TABLE t(a);", "t", "m VARCHAR(10, 2) DEFAULT 'a''b'", 2, false, Ok(("CREATE TABLE t(a, m VARCHAR(10, 2) DEFAULT 'a''b')", "text|'a''b'"))),
            ("CREATE TABLE t(a);", "t", "[n n] INT", 2, false, Ok(("CREATE TABLE t(a, [n n] INT)", "null|NULL"))),
            ("CREATE TABLE t(a);", "t", "`o` REAL", 2, false, Ok(("CREATE TABLE t(a, `o` REAL)", "null|NULL"))),
            ("CREATE TABLE t(a);", "t", "p DEFAULT \"str\"", 2, false, Ok(("CREATE TABLE t(a, p DEFAULT \"str\")", "text|'str'"))),
            ("CREATE TABLE t(a);", "t", "b DEFAULT a", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT a)", "text|'a'"))),
            ("CREATE TABLE t(a);", "t", "s DEFAULT TRUE", 2, false, Ok(("CREATE TABLE t(a, s DEFAULT TRUE)", "integer|1"))),
            ("CREATE TABLE t(a);", "t", "b /* c */ INT /* d */ ", 2, false, Ok(("CREATE TABLE t(a, b /* c */ INT /* d */)", "null|NULL"))),
            ("CREATE TABLE t(a);", "t", "b\n  INT\n  DEFAULT 5\n", 2, false, Ok(("CREATE TABLE t(a, b\n  INT\n  DEFAULT 5)", "integer|5"))),
            ("CREATE TABLE t(a);", "t", "b INT   ;; ", 2, false, Ok(("CREATE TABLE t(a, b INT)", "null|NULL"))),
            ("CREATE TABLE t(a);", "t", "b CONSTRAINT nn NOT NULL DEFAULT 5", 2, false, Ok(("CREATE TABLE t(a, b CONSTRAINT nn NOT NULL DEFAULT 5)", "integer|5"))),
            ("CREATE TABLE t(a);", "t", "b DEFAULT (CAST(5 AS TEXT))", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT (CAST(5 AS TEXT)))", "text|'5'"))),
            ("CREATE TABLE t(a);", "t", "b DEFAULT (-(5))", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT (-(5)))", "integer|-5"))),
            ("CREATE TABLE t(a);", "t", "b DEFAULT ((2))", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT ((2)))", "integer|2"))),
            ("CREATE TABLE t(a);", "t", "b DEFAULT -9223372036854775808", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT -9223372036854775808)", "integer|-9223372036854775808"))),
            ("CREATE TABLE t(a);", "t", "b DEFAULT (-x'31')", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT (-x'31'))", "integer|-1"))),
            ("CREATE TABLE t(a);", "t", "b DEFAULT (CAST(x'31' AS INT))", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT (CAST(x'31' AS INT)))", "integer|1"))),
            ("CREATE TABLE t(a);", "t", "b REAL DEFAULT 3", 2, false, Ok(("CREATE TABLE t(a, b REAL DEFAULT 3)", "real|3.0"))),
            ("CREATE TABLE t(a);", "t", "b INT DEFAULT '12'", 2, false, Ok(("CREATE TABLE t(a, b INT DEFAULT '12')", "integer|12"))),
            ("CREATE TABLE t(a);", "t", "b REFERENCES t(a) DEFAULT 5", 2, false, Ok(("CREATE TABLE t(a, b REFERENCES t(a) DEFAULT 5)", "integer|5"))),
            ("CREATE TABLE t(a);", "t", "b REFERENCES t(a) DEFAULT 5", 0, true, Ok(("CREATE TABLE t(a, b REFERENCES t(a) DEFAULT 5)", ""))),
            ("CREATE TABLE t(a);", "t", "b REFERENCES t(a) DEFAULT 5", 2, true, Err("Cannot add a REFERENCES column with non-NULL default value")),
            ("CREATE TABLE t(a);", "t", "b REFERENCES t(a) DEFAULT NULL", 2, true, Ok(("CREATE TABLE t(a, b REFERENCES t(a) DEFAULT NULL)", "null|NULL"))),
            ("CREATE TABLE t(a);", "t", "b INT REFERENCES t(a) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED", 2, true, Ok(("CREATE TABLE t(a, b INT REFERENCES t(a) ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED)", "null|NULL"))),
            ("CREATE TABLE t(a);", "t", "b CHECK(b>0) DEFAULT 1", 2, false, Ok(("CREATE TABLE t(a, b CHECK(b>0) DEFAULT 1)", "integer|1"))),
            ("CREATE TABLE t(a);", "t", "b CHECK(b>0) DEFAULT -1", 0, false, Ok(("CREATE TABLE t(a, b CHECK(b>0) DEFAULT -1)", ""))),
            ("CREATE TABLE t(a);", "t", "b CHECK(b>0) DEFAULT -1", 2, false, Err("CHECK constraint failed")),
            ("CREATE TABLE t(a);", "t", "b INT NOT NULL AS (NULL)", 0, false, Ok(("CREATE TABLE t(a, b INT NOT NULL AS (NULL))", ""))),
            ("CREATE TABLE t(a);", "t", "b INT NOT NULL AS (NULL)", 2, false, Err("NOT NULL constraint failed")),
            ("CREATE TABLE t(a);", "t", "b INT NOT NULL AS (a) VIRTUAL", 2, false, Ok(("CREATE TABLE t(a, b INT NOT NULL AS (a) VIRTUAL)", "integer|10"))),
            ("CREATE TABLE t(a);", "t", "d DEFAULT (1+2)", 0, false, Ok(("CREATE TABLE t(a, d DEFAULT (1+2))", ""))),
            ("CREATE TABLE t(a);", "t", "d DEFAULT (1+2)", 2, false, Err("Cannot add a column with non-constant default")),
            ("CREATE TABLE t(a);", "t", "l DEFAULT CURRENT_TIMESTAMP", 0, false, Ok(("CREATE TABLE t(a, l DEFAULT CURRENT_TIMESTAMP)", ""))),
            ("CREATE TABLE t(a);", "t", "l DEFAULT CURRENT_TIMESTAMP", 2, false, Err("Cannot add a column with non-constant default")),
            ("CREATE TABLE t(a);", "t", "b DEFAULT (abs(-3))", 0, false, Ok(("CREATE TABLE t(a, b DEFAULT (abs(-3)))", ""))),
            ("CREATE TABLE t(a);", "t", "b DEFAULT (abs(-3))", 2, false, Err("Cannot add a column with non-constant default")),
            ("CREATE TABLE t(a);", "t", "b DEFAULT (a)", 2, false, Err("default value of column [b] is not constant")),
            ("CREATE TABLE t(a);", "t", "b DEFAULT (?)", 2, false, Err("default value of column [b] is not constant")),
            ("CREATE TABLE t(a);", "t", "i3 INT AS (a) STORED", 0, false, Ok(("CREATE TABLE t(a, i3 INT AS (a) STORED)", ""))),
            ("CREATE TABLE t(a);", "t", "i3 INT AS (a) STORED", 2, false, Err("cannot add a STORED column")),
            ("CREATE TABLE t(a);", "t", "v NOT NULL", 0, false, Ok(("CREATE TABLE t(a, v NOT NULL)", ""))),
            ("CREATE TABLE t(a);", "t", "v NOT NULL", 2, false, Err("Cannot add a NOT NULL column with default value NULL")),
            ("CREATE TABLE t(a);", "t", "w NOT NULL DEFAULT NULL", 0, false, Ok(("CREATE TABLE t(a, w NOT NULL DEFAULT NULL)", ""))),
            ("CREATE TABLE t(a);", "t", "w NOT NULL DEFAULT NULL", 2, false, Err("Cannot add a NOT NULL column with default value NULL")),
            ("CREATE TABLE t(a);", "t", "x PRIMARY KEY", 2, false, Err("Cannot add a PRIMARY KEY column")),
            ("CREATE TABLE t(a);", "t", "x2 INTEGER PRIMARY KEY AUTOINCREMENT", 2, false, Err("Cannot add a PRIMARY KEY column")),
            ("CREATE TABLE t(a);", "t", "y UNIQUE", 2, false, Err("Cannot add a UNIQUE column")),
            ("CREATE TABLE t(a);", "t", "rowid INT", 2, false, Err("cannot add rowid alias: rowid")),
            ("CREATE TABLE t(a);", "t", "A INT", 2, false, Err("duplicate column name: A")),
            ("CREATE TABLE t(a);", "t", "b COLLATE nosuchcoll", 2, false, Err("no such collation sequence: nosuchcoll")),
            ("CREATE TABLE t(a);", "t", "b AS (a) DEFAULT 5", 2, false, Err("cannot use DEFAULT on a generated column")),
            ("CREATE TABLE t(a);", "t", "b AS (a) PRIMARY KEY", 2, false, Err("generated columns cannot be part of the PRIMARY KEY")),
            ("CREATE TABLE t(a);", "t", "b AS (c)", 2, false, Err("error in table t after add column: no such column: c")),
            ("CREATE TABLE t(a INT, b0 TEXT, PRIMARY KEY(a));", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(a INT, b0 TEXT, b DEFAULT 7, PRIMARY KEY(a))", "integer|7"))),
            ("CREATE TABLE t(a , CONSTRAINT c1 CHECK(a>0) );", "t", "c TEXT DEFAULT 'x y'", 2, false, Ok(("CREATE TABLE t(a , c TEXT DEFAULT 'x y', CONSTRAINT c1 CHECK(a>0) )", "text|'x y'"))),
            ("CREATE TABLE t(a INT,b0,UNIQUE(b0),FOREIGN KEY(a) REFERENCES t(b0));", "t", "b", 2, false, Ok(("CREATE TABLE t(a INT,b0, b,UNIQUE(b0),FOREIGN KEY(a) REFERENCES t(b0))", "null|NULL"))),
            ("CREATE TABLE \"t t\"(a)  ;", "\"t t\"", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE \"t t\"(a, b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE t(a /* c */ )   ;", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(a /* c */ , b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE t(\n  a INT, -- first\n  b0 TEXT -- second\n);", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(\n  a INT, -- first\n  b0 TEXT -- second\n, b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE t(a PRIMARY KEY) WITHOUT ROWID;", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(a PRIMARY KEY, b DEFAULT 7) WITHOUT ROWID", "integer|7"))),
            ("CREATE TABLE t(a PRIMARY KEY) WITHOUT ROWID;", "t", "rowid INT", 2, false, Ok(("CREATE TABLE t(a PRIMARY KEY, rowid INT) WITHOUT ROWID", "null|NULL"))),
            ("CREATE TABLE t(a INT) STRICT;", "t", "b ANY DEFAULT 'x'", 2, false, Ok(("CREATE TABLE t(a INT, b ANY DEFAULT 'x') STRICT", "text|'x'"))),
            ("CREATE TABLE t(a INT) STRICT;", "t", "b INT DEFAULT 'x'", 0, false, Ok(("CREATE TABLE t(a INT, b INT DEFAULT 'x') STRICT", ""))),
            ("CREATE TABLE t(a INT) STRICT;", "t", "b INT DEFAULT 'x'", 2, false, Err("type mismatch on DEFAULT")),
            ("CREATE TABLE t(a INT) STRICT;", "t", "b BADTYPE", 2, false, Err("error in table t after add column: unknown datatype for t.b: \"BADTYPE\"")),
            ("CREATE TABLE t(a INT) STRICT;", "t", "b", 2, false, Err("error in table t after add column: missing datatype for t.b")),
            ("create table t(a);", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE IF NOT EXISTS main.t(a);", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE old(a); ALTER TABLE old RENAME TO t;", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE \"t\"(a, b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE t(a); ALTER TABLE t ADD COLUMN z0 INT DEFAULT 3;", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(a, z0 INT DEFAULT 3, b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE t(a, z0, z1); ALTER TABLE t DROP COLUMN z1;", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(a, z0, b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE \"tü\"(a TEXT);", "\"tü\"", "\"ö\" DEFAULT 'ß'", 2, false, Ok(("CREATE TABLE \"tü\"(a TEXT, \"ö\" DEFAULT 'ß')", "text|'ß'"))),
            ("CREATE TABLE\tt\t(\ta\t)\t;", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t\t(\ta\t, b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE t(a,PRIMARY KEY(a));", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT 7,PRIMARY KEY(a))", "integer|7"))),
            ("CREATE TABLE src(a); CREATE TABLE t AS SELECT a FROM src;", "t", "b DEFAULT 7", 2, false, Ok(("CREATE TABLE t(a, b DEFAULT 7)", "integer|7"))),
            ("CREATE TABLE t(a); CREATE VIEW v AS SELECT a FROM t;", "v", "b", 0, false, Err("Cannot add a column to a view")),
            ("CREATE TABLE t(a INTEGER PRIMARY KEY AUTOINCREMENT);", "sqlite_sequence", "b", 0, false, Err("table sqlite_sequence may not be altered")),
            ("CREATE TABLE t(a);", "sqlite_schema", "b", 0, false, Err("table sqlite_master may not be altered")),
            ("CREATE TABLE t(a);", "nosuch", "b", 0, false, Err("no such table: nosuch")),
        ];
        let stored = |conn: &Connection| -> Vec<String> {
            texts(
                conn,
                "SELECT sql FROM sqlite_schema WHERE type='table' AND name IN ('t','t t','tü')",
            )
        };
        for &(setup, table, col, rows, fk, want) in cases {
            let what = format!("{setup} / ADD COLUMN {col} / rows={rows} fk={fk}");
            let conn = Connection::open_in_memory().unwrap();
            conn.execute_batch(&format!("PRAGMA foreign_keys={}", i32::from(fk)))
                .unwrap();
            conn.execute_batch(setup).unwrap();
            for k in 0..rows {
                conn.execute_batch(&format!("INSERT INTO {table}(a) VALUES({})", 10 * (k + 1)))
                    .unwrap();
            }
            let before = stored(&conn);
            let res = conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {col};"));
            match want {
                Ok((sql, val)) => {
                    res.unwrap_or_else(|e| panic!("{what}: {}", e.message));
                    assert_eq!(stored(&conn), [sql], "{what}");
                    if rows > 0 {
                        let name = sqliters_syntax::parse_one(&format!("ALTER TABLE x ADD {col}"))
                            .ok()
                            .and_then(|(stmt, _)| match stmt {
                                Some(Stmt::AlterTable {
                                    action:
                                        sqliters_syntax::AlterTableAction::AddColumn { column, .. },
                                    ..
                                }) => Some(column.name),
                                _ => None,
                            })
                            .unwrap();
                        let q = format!("\"{}\"", name.replace('"', "\"\""));
                        assert_eq!(
                            texts(
                                &conn,
                                &format!(
                                    "SELECT typeof({q})||'|'||quote({q}) FROM {table} LIMIT 1"
                                )
                            ),
                            [val],
                            "{what}"
                        );
                    }
                    assert_eq!(texts(&conn, "PRAGMA integrity_check"), ["ok"], "{what}");
                }
                Err(msg) => {
                    let err = res.expect_err(&what);
                    assert_eq!(err.message, msg, "{what}");
                    // C returns SQLITE_ERROR for every one of these, the two failures of the
                    // post-ALTER row check included (`raise(ABORT, ..)` outside a trigger).
                    assert_eq!(err.code, ErrorCode::Error, "{what}");
                    assert_eq!(stored(&conn), before, "{what}: schema must be unchanged");
                }
            }
        }

        // A rejected ALTER inside a transaction leaves the table usable and unchanged, and the
        // text survives a round trip through another connection's schema load.
        let vfs = Arc::new(MemoryVfs::new());
        let path = Path::new("/alter.db");
        let conn = open(&vfs, path);
        conn.execute_batch(
            "CREATE TABLE t(a, PRIMARY KEY(a)); INSERT INTO t VALUES(1),(2);
             BEGIN;
             ALTER TABLE t ADD COLUMN k DEFAULT x'00ff10';",
        )
        .unwrap();
        assert!(
            conn.execute_batch("ALTER TABLE t ADD COLUMN c CHECK(c>0) DEFAULT -1")
                .is_err()
        );
        conn.execute_batch("ALTER TABLE t ADD COLUMN c CHECK(c>0) DEFAULT 1; COMMIT;")
            .unwrap();
        let want_sql =
            "CREATE TABLE t(a, k DEFAULT x'00ff10', c CHECK(c>0) DEFAULT 1, PRIMARY KEY(a))";
        assert_eq!(stored(&conn), [want_sql]);
        assert!(conn.try_close().is_ok());
        let conn = open(&vfs, path);
        assert_eq!(stored(&conn), [want_sql]);
        conn.execute_batch("INSERT INTO t(a) VALUES(3)").unwrap();
        assert_eq!(
            texts(&conn, "SELECT a||'|'||quote(k)||'|'||c FROM t ORDER BY a"),
            ["1|X'00FF10'|1", "2|X'00FF10'|1", "3|X'00FF10'|1"]
        );
    }

    /// Header of a database that has no table yet (inventory class H2): after a first
    /// statement such as `PRAGMA journal_mode=WAL`, `auto_vacuum`, `user_version`, an empty
    /// write transaction or `VACUUM`, the schema format (offset 44) and the text encoding
    /// (offset 56) are still 0 as in C, and `PRAGMA encoding` is honoured until the connection
    /// has seen a schema object (`DBFLAG_EncodingFixed`).
    #[test]
    fn table_less_database_header_and_pragma_encoding_rule() {
        fn fields(vfs: &MemoryVfs, path: &Path) -> (u32, u32) {
            let b = file_bytes(vfs, path);
            let u = |off: usize| u32::from_be_bytes(b[off..off + 4].try_into().unwrap());
            (u(44), u(56))
        }
        let path = Path::new("/h2.db");
        for (first, encoding, want_code) in [
            ("PRAGMA journal_mode=WAL", "UTF-16be", 3u32),
            ("PRAGMA auto_vacuum=FULL", "UTF-16le", 2),
            ("PRAGMA user_version=5", "UTF-16be", 3),
            ("PRAGMA application_id=7", "UTF-16le", 2),
            ("BEGIN IMMEDIATE; COMMIT", "UTF-16be", 3),
            ("VACUUM", "UTF-16le", 2),
            ("PRAGMA page_size=8192; VACUUM", "UTF-16be", 3),
            ("PRAGMA schema_version=9", "UTF-8", 1),
        ] {
            let vfs = Arc::new(MemoryVfs::new());
            let conn = open(&vfs, path);
            conn.execute_batch(first).unwrap();
            if first.contains("WAL") {
                conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                    .unwrap();
            }
            assert_eq!(fields(&vfs, path), (0, 0), "{first}");
            assert_eq!(texts(&conn, "PRAGMA encoding"), ["UTF-8"], "{first}");
            assert!(conn.try_close().is_ok());

            // A second connection finds page 1 on disk and may still choose the encoding.
            let conn = open(&vfs, path);
            conn.execute_batch(&format!("PRAGMA encoding='{encoding}'"))
                .unwrap();
            assert_eq!(texts(&conn, "PRAGMA encoding"), [encoding], "{first}");
            conn.execute_batch("PRAGMA user_version=11").unwrap();
            assert_eq!(texts(&conn, "PRAGMA encoding"), [encoding], "{first}");
            conn.execute_batch(
                "CREATE TABLE t(a TEXT); INSERT INTO t VALUES('\u{e9}xyz');                  PRAGMA wal_checkpoint(TRUNCATE);",
            )
            .unwrap();
            assert_eq!(fields(&vfs, path), (4, want_code), "{first}");
            // Once a table exists the encoding is final.
            conn.execute_batch("PRAGMA encoding='UTF-8'; PRAGMA encoding='latin1';")
                .unwrap();
            assert_eq!(texts(&conn, "PRAGMA encoding"), [encoding], "{first}");
            assert!(conn.try_close().is_ok());
            let stored: &[u8] = match want_code {
                1 => b"\xc3\xa9xyz",
                2 => b"\xe9\0x\0y\0z\0",
                _ => b"\0\xe9\0x\0y\0z",
            };
            assert_eq!(count(&file_bytes(&vfs, path), stored), 1, "{first}");
            let conn = open(&vfs, path);
            assert_eq!(texts(&conn, "PRAGMA encoding"), [encoding], "{first}");
            assert_eq!(texts(&conn, "SELECT a FROM t"), ["\u{e9}xyz"], "{first}");
            assert_eq!(texts(&conn, "PRAGMA integrity_check"), ["ok"]);
            assert!(conn.try_close().is_ok());
        }

        // `DBFLAG_EncodingFixed`: a schema object anywhere in the connection (a TEMP table is
        // enough) ends the choice; an unknown name is only an error while it could apply.
        let vfs = Arc::new(MemoryVfs::new());
        let conn = open(&vfs, path);
        conn.execute_batch("PRAGMA user_version=5").unwrap();
        let err = conn.execute_batch("PRAGMA encoding='latin1'").unwrap_err();
        assert_eq!(err.message, "unsupported encoding: latin1");
        assert_eq!(err.code, ErrorCode::Error);
        conn.execute_batch("CREATE TEMP TABLE tt(a); PRAGMA encoding='UTF-16be';")
            .unwrap();
        assert_eq!(texts(&conn, "PRAGMA encoding"), ["UTF-8"]);
        conn.execute_batch("PRAGMA encoding='latin1'; CREATE TABLE t(a TEXT);")
            .unwrap();
        assert_eq!(fields(&vfs, path), (4, 1));
        assert!(conn.try_close().is_ok());

        // VACUUM copies the header fields as stored: a file whose only table was dropped keeps
        // its recorded encoding and loses the schema format, as in C.
        let vfs = Arc::new(MemoryVfs::new());
        let conn = open(&vfs, path);
        conn.execute_batch("CREATE TABLE z(a); DROP TABLE z;")
            .unwrap();
        assert_eq!(fields(&vfs, path), (4, 1));
        conn.execute_batch("VACUUM").unwrap();
        assert_eq!(fields(&vfs, path), (0, 1));
        assert!(conn.try_close().is_ok());
        let conn = open(&vfs, path);
        conn.execute_batch("PRAGMA encoding='UTF-16be'; CREATE TABLE t(a TEXT);")
            .unwrap();
        assert_eq!(texts(&conn, "PRAGMA encoding"), ["UTF-8"]);
        assert_eq!(fields(&vfs, path), (4, 1));
        assert!(conn.try_close().is_ok());

        // An attached database that has no table yet follows the connection encoding.
        let vfs = Arc::new(MemoryVfs::new());
        let conn = open(&vfs, path);
        conn.execute_batch(
            "PRAGMA user_version=5; ATTACH '/h2aux.db' AS aux; PRAGMA aux.user_version=6;
             PRAGMA encoding='UTF-16be';
             CREATE TABLE aux.t(a TEXT); INSERT INTO aux.t VALUES('q');",
        )
        .unwrap();
        assert_eq!(texts(&conn, "PRAGMA encoding"), ["UTF-16be"]);
        assert_eq!(fields(&vfs, Path::new("/h2aux.db")), (4, 3));
        assert_eq!(fields(&vfs, path), (0, 0));
        assert!(conn.try_close().is_ok());
    }
}

#[cfg(test)]
#[test]
fn group64_named_collation_reverse_covering_index_uses_last_and_prev() {
    use sqliters_vdbe::Opcode;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for (physical, query_order, expected) in [
            ("ASC", "DESC", [Some("one"), Some("three"), Some("two"), None]),
            ("DESC", "ASC", [None, Some("two"), Some("three"), Some("one")]),
        ] {
            let db = Connection::open_in_memory().unwrap();
            let comparisons = Arc::new(AtomicUsize::new(0));
            let observed = Arc::clone(&comparisons);
            db.register_collation("reverse sort", move |left, right| {
                observed.fetch_add(1, Ordering::Relaxed);
                right.cmp(left)
            }).unwrap();
            db.execute_batch(&format!(
                r#"PRAGMA encoding='{encoding}'; CREATE TABLE rq(x COLLATE "reverse sort");
                   INSERT INTO rq VALUES ('one'), (NULL), ('two'), ('three');
                   CREATE INDEX rq_i ON rq(x {physical});"#
            )).unwrap();

            for order_expression in ["x", r#"x COLLATE "reverse sort""#] {
                let sql = format!("SELECT x FROM rq ORDER BY {order_expression} {query_order}");
                let mut statement = db.prepare(&sql).unwrap();
                let program = statement.compiled_vdbe.as_ref().unwrap();
                let code: Vec<_> = program.ops.iter().map(|op| op.opcode).collect();
                assert!(code.contains(&Opcode::OpenReadIndex));
                assert!(code.contains(&Opcode::Last) && code.contains(&Opcode::Prev));
                assert!(!code.contains(&Opcode::SorterOpen));
                assert!(!db.select_uses_temp_sort(&sql));
                comparisons.store(0, Ordering::Relaxed);
                for _ in 0..2 {
                    let mut rows = Vec::new();
                    while let StepResult::Row(row) = statement.step().unwrap() {
                        assert!(matches!(&statement.lifecycle, StatementLifecycle::Running(RunningExec::Vdbe { .. })));
                        rows.push(row.get_str(0).map(str::to_owned));
                    }
                    assert_eq!(rows.iter().map(|row| row.as_deref()).collect::<Vec<_>>(), expected);
                    assert_eq!(comparisons.load(Ordering::Relaxed), 0, "{encoding}: {sql}");
                    statement.reset().unwrap();
                }
                println!("{encoding} {physical} {order_expression} {query_order}: Last/Prev, native cursor, zero comparisons");
            }
        }
    }
}


#[cfg(test)]
#[test]
fn group64_named_collation_desc_covering_index_uses_rewind_and_next() {
    use sqliters_vdbe::Opcode;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        let comparisons = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&comparisons);
        db.register_collation("reverse sort", move |left, right| {
            observed.fetch_add(1, Ordering::Relaxed);
            right.cmp(left)
        })
        .unwrap();
        db.execute_batch(&format!(
            r#"PRAGMA encoding='{encoding}'; CREATE TABLE rq(x COLLATE "reverse sort");
               INSERT INTO rq VALUES ('one'), (NULL), ('two'), ('three');
               CREATE INDEX rq_i ON rq(x DESC);"#
        ))
        .unwrap();

        for order_expression in ["x", r#"x COLLATE "reverse sort""#] {
            let sql = format!("SELECT x FROM rq ORDER BY {order_expression} DESC");
            let mut statement = db.prepare(&sql).unwrap();
            let program = statement.compiled_vdbe.as_ref().unwrap();
            let cursor = program.ops.iter()
                .find(|op| op.opcode == Opcode::OpenReadIndex).unwrap().p1;
            for opcode in [Opcode::Rewind, Opcode::Next] {
                assert!(program.ops.iter().any(|op| op.opcode == opcode && op.p1 == cursor));
            }
            assert!(!program.ops.iter().any(|op| matches!(
                op.opcode, Opcode::Last | Opcode::Prev | Opcode::SorterOpen
            )));
            assert!(!db.select_uses_temp_sort(&sql));
            comparisons.store(0, Ordering::Relaxed);
            for _ in 0..2 {
                let mut rows = Vec::new();
                while let StepResult::Row(row) = statement.step().unwrap() {
                    assert!(matches!(
                        &statement.lifecycle, StatementLifecycle::Running(RunningExec::Vdbe { .. })
                    ));
                    rows.push(row.get_str(0).map(str::to_owned));
                }
                assert_eq!(
                    rows.iter().map(|row| row.as_deref()).collect::<Vec<_>>(),
                    [Some("one"), Some("three"), Some("two"), None]
                );
                assert_eq!(comparisons.load(Ordering::Relaxed), 0, "{encoding}: {sql}");
                statement.reset().unwrap();
            }
            println!("{encoding} {order_expression} DESC: Rewind/Next, native cursor, zero comparisons");
        }
    }
}

#[cfg(test)]
#[test]
fn group64_named_collation_temp_covering_index_uses_temp_cursor() {
    use sqliters_vdbe::Opcode;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        let db = Connection::open_in_memory().unwrap();
        let comparisons = Arc::new(AtomicUsize::new(0));
        let observed = Arc::clone(&comparisons);
        db.register_collation("reverse sort", move |left, right| {
            observed.fetch_add(1, Ordering::Relaxed);
            right.cmp(left)
        })
        .unwrap();
        db.execute_batch(&format!(
            r#"PRAGMA encoding='{encoding}';
               CREATE TABLE same_name(x COLLATE "reverse sort");
               INSERT INTO main.same_name VALUES ('main-z'), (NULL), ('main-a');
               CREATE INDEX main.same_ix ON same_name(x ASC);
               CREATE TEMP TABLE same_name(x COLLATE "reverse sort");
               INSERT INTO temp.same_name VALUES ('one'), (NULL), ('two'), ('three');"#
        ))
        .unwrap();

        let temp_asc = [None, Some("two"), Some("three"), Some("one")];
        let temp_desc = [Some("one"), Some("three"), Some("two"), None];
        let main_asc = [None, Some("main-z"), Some("main-a")];
        for physical_order in ["ASC", "DESC"] {
            db.execute_batch(&format!(
                "CREATE INDEX temp.same_ix ON same_name(x {physical_order})"
            )).unwrap();
            for (table, expected_db, query_order, expected) in [
                ("same_name", DatabaseId::TEMP, "ASC", &temp_asc[..]),
                ("same_name", DatabaseId::TEMP, "DESC", &temp_desc[..]),
                ("temp.same_name", DatabaseId::TEMP, "ASC", &temp_asc[..]),
                ("temp.same_name", DatabaseId::TEMP, "DESC", &temp_desc[..]),
                ("main.same_name", DatabaseId::MAIN, "ASC", &main_asc[..]),
            ] {
                let reversed = expected_db == DatabaseId::TEMP && physical_order != query_order;
                let forward_ops = [Opcode::Rewind, Opcode::Next];
                let reverse_ops = [Opcode::Last, Opcode::Prev];
                let (scan_ops, other_ops) = if reversed {
                    (reverse_ops, forward_ops)
                } else {
                    (forward_ops, reverse_ops)
                };
                let shapes = [
                    ("x", "x"),
                    ("x", r#"x COLLATE "reverse sort""#),
                    (r#"x COLLATE "reverse sort" AS label"#, "label"),
                    (r#"x COLLATE "reverse sort" AS "new name""#, r#""new name""#),
                ];
                let queries = if expected_db == DatabaseId::TEMP { &shapes[..] } else { &shapes[..3] };
                for (projection, order) in queries {
                    let sql = format!("SELECT {projection} FROM {table} ORDER BY {order} {query_order}");
                    let mut statement = db.prepare(&sql).unwrap();
                    let program = statement.compiled_vdbe.as_ref().unwrap();
                    assert_eq!(program.referenced_db_mask(), 1u16 << expected_db.index());
                    let index_open = program.ops.iter()
                        .find(|op| op.opcode == Opcode::OpenReadIndex).unwrap();
                    assert_eq!(index_open.db, expected_db);
                    for opcode in scan_ops {
                        assert!(program.ops.iter().any(|op| op.opcode == opcode && op.p1 == index_open.p1));
                    }
                    assert!(!program.ops.iter().any(|op| {
                        op.opcode == Opcode::SorterOpen || other_ops.contains(&op.opcode)
                    }));
                    assert!(!db.select_uses_temp_sort(&sql));
                    comparisons.store(0, Ordering::Relaxed);
                    for _ in 0..2 {
                        let mut rows = Vec::new();
                        while let StepResult::Row(row) = statement.step().unwrap() {
                            assert!(matches!(
                                &statement.lifecycle, StatementLifecycle::Running(RunningExec::Vdbe { .. })
                            ));
                            rows.push(row.get_str(0).map(str::to_owned));
                        }
                        assert_eq!(rows.iter().map(|row| row.as_deref()).collect::<Vec<_>>(), expected);
                        assert_eq!(comparisons.load(Ordering::Relaxed), 0, "{encoding}: {sql}");
                        statement.reset().unwrap();
                    }
                    println!(
                        "{encoding} {physical_order} {sql}: {scan_ops:?} on DatabaseId({}), zero comparisons",
                        expected_db.index()
                    );
                }
            }
            db.execute_batch("DROP INDEX temp.same_ix").unwrap();
        }
    }
}

#[cfg(test)]
#[test]
fn group64_named_collation_temp_concat_alias_reads_expression_index() {
    use sqliters_vdbe::Opcode;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    let asc = [None, Some("two"), Some("three"), Some("one"), Some("17"), Some("02")];
    let desc = [Some("02"), Some("17"), Some("one"), Some("three"), Some("two"), None];
    for encoding in ["UTF-8", "UTF-16le", "UTF-16be"] {
        for store in ["DEFAULT", "FILE", "MEMORY"] {
            for physical in ["ASC", "DESC"] {
                let db = Connection::open_in_memory().unwrap();
                db.register_collation("reverse sort", |left, right| right.cmp(left)).unwrap();
                db.execute_batch(&format!(
                    r#"PRAGMA encoding='{encoding}'; PRAGMA temp_store={store};
                       CREATE TABLE same_name(x COLLATE "reverse sort");
                       INSERT INTO main.same_name VALUES('main-z'), (NULL), ('main-a');
                       CREATE INDEX main.same_ix ON same_name(x);
                       CREATE TEMP TABLE same_name(x COLLATE "reverse sort", label TEXT);
                       INSERT INTO temp.same_name VALUES
                           ('one','f'), (NULL,'e'), ('two','d'), ('three','c'), (17,'b'), ('02','a');
                       CREATE INDEX temp.same_ix
                           ON same_name((x || '') COLLATE "reverse sort" {physical});"#
                )).unwrap();

                let comparisons = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&comparisons);
                db.register_fallible_collation("reverse sort", move |_, _| {
                    seen.fetch_add(1, Ordering::Relaxed);
                    Err(SqliteError::new(ErrorCode::Error, "unused compare"))
                }).unwrap();

                for (table, alias) in [("temp.same_name", "shifted"), ("same_name", r#""new name""#)] {
                    for (order, natural_nulls, expected) in [
                        ("ASC", " NULLS FIRST", &asc[..]), ("DESC", " NULLS LAST", &desc[..]),
                    ] {
                        let scan_ops = if order == physical {
                            [Opcode::Rewind, Opcode::Next]
                        } else {
                            [Opcode::Last, Opcode::Prev]
                        };
                        for nulls in ["", natural_nulls] {
                            let sql = format!(
                                r#"SELECT (x || '') COLLATE "reverse sort" AS {alias}
                                   FROM {table} ORDER BY {alias} {order}{nulls}"#
                            );
                            let mut stmt = db.prepare(&sql).unwrap();
                            let program = stmt.compiled_vdbe.as_ref().unwrap();
                            assert_eq!(program.referenced_db_mask(), 1 << DatabaseId::TEMP.index());
                            let open = program.ops.iter()
                                .find(|op| op.opcode == Opcode::OpenReadIndex).unwrap();
                            assert_eq!(open.db, DatabaseId::TEMP);
                            assert_eq!(open.comment.as_deref(), Some("same_ix"));
                            for opcode in scan_ops {
                                assert!(program.ops.iter().any(|op| op.opcode == opcode && op.p1 == open.p1));
                            }
                            assert!(program.ops.iter().any(|op| {
                                op.opcode == Opcode::Column && op.p1 == open.p1 && op.p2 == 0
                            }));
                            assert!(!program.ops.iter().any(|op| matches!(
                                op.opcode, Opcode::SorterOpen | Opcode::Concat
                            )));
                            assert!(!db.select_uses_temp_sort(&sql));

                            for _ in 0..2 {
                                let mut actual = Vec::new();
                                while let StepResult::Row(row) = stmt.step().unwrap() {
                                    assert!(matches!(
                                        &stmt.lifecycle, StatementLifecycle::Running(RunningExec::Vdbe { .. })
                                    ));
                                    actual.push(row.get_str(0).map(str::to_owned));
                                }
                                assert_eq!(actual.iter().map(|row| row.as_deref()).collect::<Vec<_>>(), expected);
                                assert_eq!(comparisons.load(Ordering::Relaxed), 0);
                                stmt.reset().unwrap();
                            }
                            println!(
                                "{encoding} {store} {physical} {table} {order}{nulls}: expression index key, zero comparisons"
                            );
                        }
                    }
                }

                let calls = Arc::new(AtomicUsize::new(0));
                let seen = Arc::clone(&calls);
                db.register_scalar_function("fail_text", 1, FunctionFlags::NONE, move |_| {
                    seen.fetch_add(1, Ordering::Relaxed);
                    Err(SqliteError::new(ErrorCode::Error, "scalar stopped"))
                }).unwrap();
                let error = db.query(
                    r#"SELECT (fail_text(x) || '') COLLATE "reverse sort" AS shifted
                       FROM temp.same_name ORDER BY shifted"#, &[],
                ).unwrap_err();
                assert_eq!(error.code, ErrorCode::Error);
                assert_eq!(error.message, "scalar stopped");
                assert_eq!(calls.load(Ordering::Relaxed), 1);
                assert_eq!(comparisons.load(Ordering::Relaxed), 0);
            }
        }
    }
}
