//! `sqliters-core`: High-level SQLite 3.54.1 database engine, schema catalog, compiler,
//! and public `Connection` / `Statement` / `Row` API (`main.c`, `legacy.c`, `vdbeapi.c`).
#![forbid(unsafe_code)]

mod percentile;
pub mod qrf;
pub mod backup;
pub mod blob;
#[cfg(feature = "rbu-code")]
pub mod rbu;
#[cfg(feature = "vec1")]
pub mod vec1;
pub mod session;
pub(crate) mod attach;
pub(crate) mod busy;
pub(crate) mod cgen;
pub(crate) mod ast_util;
pub mod db_set;
mod dbpage;
mod bytecode_vtab;
mod stmt_vtab;
#[cfg(feature = "memstatvtab")]
mod memstat_vtab;
#[cfg(feature = "sqllog")]
pub mod sqllog;
pub(crate) mod exec_ctx;
pub(crate) mod hook_call;
pub(crate) mod driver;
pub(crate) mod journal;
pub(crate) mod stmt_class;
pub(crate) mod vtab_calls;
pub(crate) mod vtab_sql;
pub mod execution_context;
pub mod misc_ext;
pub mod schema;
pub(crate) mod module_blob;
pub(crate) mod txn;
pub(crate) mod uri;
pub mod trigger;
pub(crate) mod vdbe_host;
pub mod vtab;
pub(crate) mod ast_window;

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

use sqliters_btree::Btree;
use sqliters_btree::btcursor::BcParked;
pub use sqliters_btree::AutoVacuumPagesCallback;
pub use sqliters_ext::{
    Fts5AuxRegistry, Fts5Module, Fts5VocabModule, JsonEachModule,
    JsonTreeModule, JsonbEachModule, JsonbTreeModule, RTreeCoordMode, RTreeModule,
};
#[cfg(feature = "ext-closure")]
pub use sqliters_ext::ClosureModule;
#[cfg(feature = "ext-csv")]
pub use sqliters_ext::CsvModule;
#[cfg(feature = "ext-explain")]
pub use sqliters_ext::ExplainModule;
#[cfg(feature = "ext-fuzzer")]
pub use sqliters_ext::FuzzerModule;
#[cfg(feature = "ext-prefixes")]
pub use sqliters_ext::{PrefixesModule, prefixes::prefix_length};
#[cfg(feature = "ext-series")]
pub use sqliters_ext::GenerateSeriesModule;
#[doc(hidden)]
#[cfg(feature = "test-diagnostics")]
pub use sqliters_ext::FTS3_ENABLE_PARENTHESES;
pub use sqliters_ext::{NearPhrase as Fts3NearPhrase, fts3_near_match_counts, fts3_test_tokenizer_blob, fts3_test_varint};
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
#[cfg(feature = "snapshot-code")]
pub use sqliters_pager::WalSnapshot;
#[cfg(feature = "unlock-notify")]
pub use sqliters_types::unlock_notify::{UnlockNotifyFn, UnlockNotifyRegistration};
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
    ConflictResolutionEffect, DatabaseKind, ErrorCode, LockGeometry, Pgno, Result,
    SQLITE_DEFAULT_PAGE_SIZE, SQLITE_MAX_FUNCTION_ARG, SQLITE_MAX_LENGTH, SqliteError,
    StorageClass, TextEncoding, Value, extended,
};
pub use sqliters_vdbe::BtreeAccess;
#[cfg(feature = "stmt-scanstatus")]
pub use sqliters_vdbe::vdbeaux::{
    ScanStatus, ScanStatusValue, SQLITE_SCANSTAT_COMPLEX, SQLITE_SCANSTAT_EST,
    SQLITE_SCANSTAT_EXPLAIN, SQLITE_SCANSTAT_NAME, SQLITE_SCANSTAT_NCYCLE,
    SQLITE_SCANSTAT_NLOOP, SQLITE_SCANSTAT_NVISIT, SQLITE_SCANSTAT_PARENTID,
    SQLITE_SCANSTAT_SELECTID,
};
use sqliters_vdbe::VmRuntimeContext;
use sqliters_vdbe::vdbeaux::{VAR_REPREP_ANY, VAR_REPREP_WAS01};
use sqliters_vfs::{MemoryVfs, OpenFlags, OsVfs, Vfs};

use crate::exec_ctx::{ActivitySummary, ExecContext, SqlSavepoint, StmtTxTracker};

use crate::busy::BusyPolicy;

use crate::txn::{CommitFailureDisposition, commit_all_databases, commit_transaction, release_savepoint_op, rollback_all_databases};


use crate::stmt_class::{StmtCategory, classify_stmt_category, stmt_requires_schema};

use crate::uri::parse_sqlite_uri;
pub use db_set::{
    DatabaseSet, DbSlot, ResolvedRelation, SQLITE_MAX_PAGE_COUNT, SchemaInstanceId, TempStoreMode,
    TempTriggerBinding,
};
pub use driver::{AuthorizerAction, AuthorizerCallback, AuthorizerResult, AuthorizerSlot, ScopedAuthorizerCallback};

/// `sqlite3_config(SQLITE_CONFIG_COVERING_INDEX_SCAN, on)`: `sqlite3GlobalConfig.bUseCis`, which
/// lets the planner scan a covering index in place of the table.
pub fn set_global_covering_index_scan(on: bool) {
    sqliters_codegen::consts::set_global_use_cis(on);
}

/// `sqlite3GlobalConfig.bUseCis`
pub fn global_covering_index_scan() -> bool {
    sqliters_codegen::consts::global_use_cis()
}
pub use busy::SQLITE_DEFAULT_WAL_AUTOCHECKPOINT;
pub use exec_ctx::QueryOutput;
pub use execution_context::{
    CollationCallback, CollationDestroy, CollationRegistry, CommitCoordinatorHooks, CommitHookCallback,
    ExecutionContext, FunctionRegistry, MutationContext, MutationOrigin,
    MutationPipeline, MutationRow, ProgressCallback, ProgressTracker, RollbackHookCallback,
    ScalarFunctionCallback, ScalarFunctionDef, TraceHookCallback, TraceStmtText, TraceV2Callback, TraceV2Event,
    UpdateHookCallback, TRACE_CLOSE, TRACE_PROFILE, TRACE_ROW, TRACE_STMT,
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

#[cfg(feature = "memory-management")]
static LIVE_CONNECTIONS: Mutex<Vec<std::sync::Weak<ConnectionShared>>> = Mutex::new(Vec::new());

#[cfg(feature = "memory-management")]
fn register_live_connection_for_memory_mgmt(shared: &Arc<ConnectionShared>) {
    static HOOK_INIT: std::sync::Once = std::sync::Once::new();
    HOOK_INIT.call_once(|| {
        sqliters_types::membudget::set_release_memory_hook(release_memory_all_connections);
    });
    let mut list = LIVE_CONNECTIONS
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    list.retain(|w| w.strong_count() > 0);
    list.push(Arc::downgrade(shared));
}

#[cfg(feature = "memory-management")]
fn release_memory_all_connections(n_req: i32) -> i32 {
    let conns: Vec<Arc<ConnectionShared>> = {
        let mut list = LIVE_CONNECTIONS
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let mut live = Vec::with_capacity(list.len());
        list.retain(|w| match w.upgrade() {
            Some(c) => {
                live.push(c);
                true
            }
            None => false,
        });
        live
    };
    let mut total_freed: i32 = 0;
    for shared in conns {
        if n_req >= 0 && total_freed >= n_req {
            break;
        }
        if shared.conn_state.load(Ordering::Acquire) != CONN_STATE_OPEN {
            continue;
        }
        let Ok(mut inner) = shared.inner.try_lock() else {
            continue;
        };
        for slot in inner.db_set.slots_mut() {
            if n_req >= 0 && total_freed >= n_req {
                break;
            }
            let Some(bt) = slot.btree.as_mut() else {
                continue;
            };
            let Some(needs_leave) = bt.try_enter_for_release() else {
                continue;
            };
            let remaining = if n_req < 0 { -1 } else { n_req - total_freed };
            let freed = bt.release_memory(remaining);
            if needs_leave {
                bt.leave();
            }
            total_freed = total_freed.saturating_add(freed);
        }
    }
    total_freed
}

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
    fts3_tokenizers: Arc<sqliters_ext::Fts3TokenizerRegistry>,
) {
    if sqliters_types::fts3_enabled() {
        // sqlite3Fts3InitHashTable (fts3_tokenizer.c:~220): fts3_tokenizer(name) and
        // fts3_tokenizer(name, pointer), SQLITE_UTF8|SQLITE_DIRECTONLY
        for n_arg in [1usize, 2] {
            let reg = Arc::clone(&fts3_tokenizers);
            functions.register_scalar_shared(
                "fts3_tokenizer",
                Some(n_arg),
                FunctionFlags::DIRECTONLY,
                Arc::new(move |args: &[RuntimeValue]| reg.tokenizer_function(args).map(RuntimeValue::plain)),
            );
        }
    }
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

    if sqliters_types::fts3_enabled() {
        // The auxiliary functions of FTS3 (sqlite3Fts3Init: `sqlite3_overload_function(db,
        // "snippet", -1)`, "offsets" 1, "matchinfo" 1 and 2, "optimize" 1): called with a column of
        // an FTS3 table as first argument `xFindFunction` of the table replaces them.
        for (name, n_arg) in [("offsets", 1), ("matchinfo", 1), ("matchinfo", 2), ("optimize", 1)] {
            functions.register_scalar(name, Some(n_arg), FunctionFlags::NONE, move |_args| {
                Err(SqliteError::new(
                    ErrorCode::Error,
                    format!("unable to use function {name} in the requested context"),
                ))
            });
        }

    }

    // The auxiliary functions of FTS5 (`sqlite3_overload_function`): called with a column
    // of an FTS5 table as first argument they run on that table's cursor (the core
    // dispatches those calls, `fts5ApiCallback`); anywhere else they are not usable.
    // ("snippet" is also an overload of FTS3, sqlite3Fts3Init)
    for name in ["snippet", "highlight", "bm25", "fts5_get_locale"] {
        if !sqliters_types::fts5_enabled() && !(name == "snippet" && sqliters_types::fts3_enabled()) {
            continue;
        }
        functions.register_scalar(name, None, FunctionFlags::NONE, move |_args| {
            Err(SqliteError::new(
                ErrorCode::Error,
                format!("unable to use function {name} in the requested context"),
            ))
        });
    }

    if sqliters_types::fts5_enabled() {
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
    }

    if sqliters_types::rtree_enabled() {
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

        // sqlite3_geopoly_init() (rtree.c:4436, SQLITE_ENABLE_GEOPOLY): the geopoly_*()
        // functions, then the aggregate geopoly_group_bbox()
        #[cfg(feature = "geopoly-code")]
        if sqliters_types::geopoly_enabled() {
            use sqliters_ext::rtree::geopoly;
            for &(name, n_arg, pure) in geopoly::GEOPOLY_FUNCS.iter() {
                let flags = if pure {
                    FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS
                } else {
                    FunctionFlags::DIRECTONLY
                };
                functions.register_scalar(name, usize::try_from(n_arg).ok(), flags, move |args| {
                    // sqlite3_str_appendf(): the %g and %!0.17g of a coordinate
                    geopoly::call_function(name, args, &|fmt, v| {
                        sqliters_vdbe::printf::sqlite_printf(fmt, &[Value::Real(v)]).unwrap_or_default()
                    })
                });
            }
            functions.register_window_aggregate(
                "geopoly_group_bbox",
                Some(1),
                FunctionFlags::DETERMINISTIC | FunctionFlags::INNOCUOUS,
                false,
                false,
                || Box::<GeopolyGroupBBox>::default(),
            );
        }
    }
}

/// `geopoly_group_bbox(X)` (`geopolyBBoxStep` / `geopolyBBoxFinal`)
#[cfg(feature = "geopoly-code")]
#[derive(Default)]
struct GeopolyGroupBBox(sqliters_ext::rtree::geopoly::GeoBBox);

#[cfg(feature = "geopoly-code")]
impl execution_context::WindowAggregateInstance for GeopolyGroupBBox {
    fn step(&mut self, args: &[RuntimeValue]) -> Result<()> {
        self.0.step(&args[0]);
        Ok(())
    }

    fn finalize(&mut self) -> Result<RuntimeValue> {
        Ok(self.0.finish())
    }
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

    /// Returns raw UTF-8 bytes of a SQL TEXT column (`Value::Text` or `Value::RawText`) without
    /// lossy UTF-8 replacement (`C-47`), or `None` if the column is out of bounds or not TEXT.
    #[inline]
    pub fn get_text_bytes(&self, idx: usize) -> Option<&[u8]> {
        self.values.get(idx).and_then(Value::as_text_bytes)
    }

    /// Number of columns in this row (`sqlite3_data_count`).
    #[inline]
    pub fn column_count(&self) -> usize {
        self.values.len()
    }

    /// Fundamental storage class of column `idx` (`sqlite3_column_type`).
    #[inline]
    pub fn column_type(&self, idx: usize) -> StorageClass {
        self.values
            .get(idx)
            .map_or(StorageClass::Null, Value::storage_class)
    }

    /// Column `idx` coerced to 32-bit signed integer (`sqlite3_column_int`).
    #[inline]
    pub fn column_int(&self, idx: usize) -> i32 {
        self.column_int64(idx) as i32
    }

    /// Column `idx` coerced to 64-bit signed integer (`sqlite3_column_int64`).
    #[inline]
    pub fn column_int64(&self, idx: usize) -> i64 {
        self.values.get(idx).map_or(0, Value::to_integer_lossy)
    }

    /// Column `idx` coerced to 64-bit IEEE float (`sqlite3_column_double`).
    #[inline]
    pub fn column_double(&self, idx: usize) -> f64 {
        self.values.get(idx).map_or(0.0, Value::to_real_lossy)
    }

    /// Column `idx` coerced to UTF-8 text (`sqlite3_column_text`, lossy for non-UTF-8 bytes;
    /// use [`Self::column_text_bytes`] for lossless raw bytes). Returns `None` for `NULL`.
    #[inline]
    pub fn column_text(&self, idx: usize) -> Option<String> {
        let v = self.values.get(idx)?;
        if v.is_null() {
            None
        } else {
            Some(v.to_text_lossy())
        }
    }

    /// Column `idx` as lossless SQL TEXT bytes (`sqlite3_column_text` without `U+FFFD`
    /// corruption on `Value::RawText`, `C-47`). Returns `None` for `NULL` or out-of-bounds.
    #[inline]
    pub fn column_text_bytes(&self, idx: usize) -> Option<std::borrow::Cow<'_, [u8]>> {
        self.values.get(idx).and_then(Value::to_text_bytes)
    }

    /// Byte length of column `idx` as UTF-8 text or BLOB (`sqlite3_column_bytes`).
    #[inline]
    pub fn column_bytes(&self, idx: usize) -> usize {
        self.column_text_bytes(idx).map_or(0, |b| b.len())
    }

    /// Column `idx` as raw BLOB/TEXT bytes (`sqlite3_column_blob`). Returns `None` for `NULL`.
    #[inline]
    pub fn column_blob(&self, idx: usize) -> Option<std::borrow::Cow<'_, [u8]>> {
        self.column_text_bytes(idx)
    }

    /// Raw [`Value`] reference for column `idx` (`sqlite3_column_value`).
    #[inline]
    pub fn column_value(&self, idx: usize) -> Option<&Value> {
        self.values.get(idx)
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

/// One statement a query function ran through [`ScopedScalarSql::query_one`].
pub struct ScopedQuery {
    /// Bytes of the SQL text the statement took (`pzTail`), its text (`sqlite3_sql()`) and
    /// whether there was a statement at all (only white space or comments otherwise).
    pub consumed: usize,
    pub sql: String,
    pub has_statement: bool,
    /// `sqlite3_stmt_readonly()`; a statement that is not read-only is not run.
    pub readonly: bool,
    pub column_count: usize,
    /// The rows stepped before the statement ended, and the error that ended it, if any.
    pub rows: Vec<Row>,
    pub step_error: Option<SqliteError>,
}

/// A callback's temporary access to its already-active SQL session.
#[doc(hidden)]
pub trait ScopedScalarSql {
    /// Execute one ordinary statement and report how much SQL was consumed.
    fn execute_one(
        &mut self,
        sql: &str,
        first_row_only: bool,
        binding: &mut dyn FnMut(&str) -> Option<Value>,
    ) -> Result<(usize, QueryResult)>;

    /// Prepare the first statement of `sql` (an error is the prepare's) and, if it is
    /// read-only, step it to its end, as sha1_query() / sha3_query() run their SQL.
    fn query_one(&mut self, sql: &str) -> Result<ScopedQuery> {
        self.run_statement(sql, true)
    }

    /// Prepare the first statement of `sql` (an error is the prepare's) and step it to its
    /// end whatever it does (`sqlite3_prepare_v2()` + `sqlite3_step()` until not SQLITE_ROW).
    fn run_one(&mut self, sql: &str) -> Result<ScopedQuery> {
        self.run_statement(sql, false)
    }

    /// [`Self::run_one`] with `sqlite3_prepare_v3()` `prep_flags`.
    fn run_one_flags(&mut self, sql: &str, prep_flags: u32) -> Result<ScopedQuery> {
        let _ = prep_flags;
        self.run_statement(sql, false)
    }

    /// `sqlite3_prepare()`/`_v2()`/`_v3()` on the connection (`flags`: `SQLITE_PREPARE_*`); the
    /// statement outlives the callback and is stepped and finalized like any other.
    fn prepare_stmt(&mut self, _sql: &str, _mode: PrepareMode, _flags: u32) -> Result<Statement> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// `sqlite3_finalize()` of a statement from inside a callback.
    fn finalize_stmt(&mut self, _stmt: Statement) -> Result<()> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// `sqlite3_step()` of a statement of the connection from inside a callback.
    fn step_stmt(&mut self, _stmt: &mut Statement) -> Result<StepResult> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// `sqlite3_blob_open()` from inside a callback.
    fn blob_open(&mut self, _db: &str, _table: &str, _column: &str, _rowid: i64, _rw: bool) -> Result<Blob> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// `sqlite3_blob_close()` from inside a callback.
    fn blob_close(&mut self, _blob: Blob) -> Result<()> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// Installs, replaces or removes a hook of the connection from inside a callback.
    fn set_hook(&mut self, _hook: LentHook) -> Result<()> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// `sqlite3_reset()` of a statement of the connection from inside a callback.
    fn reset_stmt(&mut self, _stmt: &mut Statement) -> Result<()> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// `sqlite3_table_column_metadata()` from inside a callback.
    fn table_column_metadata(&mut self, _db: Option<&str>, _table: &str, _column: Option<&str>) -> Result<ColumnMetadata> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    /// Database text encoding (`ENC(db)`).
    fn text_encoding(&self) -> TextEncoding {
        TextEncoding::Utf8
    }

    /// Prepare the first statement of `sql`, step it ONCE and finalize it: the statement of
    /// test_func.c `test_eval()` (the first row's columns, or the error of the step/finalize).
    fn step_first(&mut self, _sql: &str) -> Result<ScopedQuery> {
        Err(SqliteError::misuse("no SQL access here"))
    }

    #[doc(hidden)]
    fn run_statement(&mut self, _sql: &str, _readonly_only: bool) -> Result<ScopedQuery> {
        Err(SqliteError::misuse("no SQL access here"))
    }
}

thread_local! {
    static LENT_BIND_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// While alive, `Statement::bind*` on this thread works on the connection a callback is lent
/// (`sqlite3_bind_*()` under `db->mutex`); without it a bind from inside a callback is a
/// re-entry into the gate and fails with misuse.
#[doc(hidden)]
pub struct LentBindGuard(());

impl LentBindGuard {
    pub fn enter() -> Self {
        LENT_BIND_DEPTH.with(|d| d.set(d.get() + 1));
        Self(())
    }
}

impl Drop for LentBindGuard {
    fn drop(&mut self) {
        LENT_BIND_DEPTH.with(|d| d.set(d.get() - 1));
    }
}

/// A hook a callback installs, replaces or removes on the connection it is lent (the `db`
/// methods `progress`, `commit_hook`, ... of tclsqlite.c used inside a callback).
#[doc(hidden)]
pub enum LentHook {
    Progress(i32, Option<execution_context::ScopedProgressCallback>),
    /// `sqlite3_set_authorizer()`
    Authorizer(Option<ScopedAuthorizerCallback>),
    Commit(Option<execution_context::ScopedCommitHookCallback>),
    Rollback(Option<execution_context::ScopedRollbackHookCallback>),
    Update(Option<execution_context::ScopedUpdateHookCallback>),
    Preupdate(Option<execution_context::ScopedPreUpdateCallback>),
    /// `sqlite3_trace()` (legacy: the callback gets the expanded text) or the scoped trace hook
    Trace(bool, Option<execution_context::ScopedTraceHookCallback>),
    TraceV2(u32, Option<execution_context::ScopedTraceV2Callback>),
    Profile(Option<execution_context::ScopedProfileCallback>),
    /// `sqlite3_create_function()` of a scalar function the callback registers
    ScalarFunction { name: String, num_args: i32, flags: FunctionFlags, callback: execution_context::ScopedScalarCallback },
    /// `sqlite3_create_collation_v2()` of a collation the callback registers
    Collation {
        name: String,
        cmp: execution_context::ScopedCollationCallback,
        destroy: Option<Arc<execution_context::CollationDestroy>>,
    },
}

impl ConnectionInner {
    pub(crate) fn apply_lent_hook(&mut self, hook: LentHook) -> Result<()> {
        match hook {
            LentHook::ScalarFunction { name, num_args, flags, callback } => {
                let arity = Connection::checked_function_arity(&name, num_args)?;
                let replacing = cgen::registration_replaces_definition(&self.functions, &name, arity);
                self.prepare_function_change(replacing)?;
                let plain = Arc::clone(&callback);
                self.functions.register_scalar_with_runtime_flags(
                    &name, arity, flags, flags, Arc::new(move |args| plain(args, None)), None,
                );
                self.functions.attach_scoped_scalar(&name, arity, callback);
                self.enc_scalar_slots.remove(&(name.to_ascii_uppercase(), arity));
                if replacing {
                    self.schema_generation += 1;
                    self.v1_expire_generation += 1;
                }
                return Ok(());
            }
            LentHook::Collation { name, cmp, destroy } => {
                self.prepare_collation_change(&name)?;
                let plain = Arc::clone(&cmp);
                self.collations.register_comparator_v2(&name, move |a, b| plain(None, a, b), destroy);
                self.collations.attach_scoped(&name, cmp);
                self.db_set.rebind_all_collations(&self.collations);
                self.schema_generation += 1;
                self.v1_expire_generation += 1;
                let destroys = self.collations.take_pending_destroy();
                destroys.iter().for_each(|d| d.fire());
                return Ok(());
            }
            _ => {}
        }
        match hook {
            LentHook::Progress(period_ops, h) => {
                self.progress.set_scoped_handler(u32::try_from(period_ops).unwrap_or(0), h);
            }
            LentHook::Authorizer(h) => {
                self.authorizer.set_scoped(h);
                self.advisory_expire_generation += 1;
            }
            LentHook::Commit(h) => self.commit_hooks.set_scoped_commit_hook(h),
            LentHook::Rollback(h) => self.commit_hooks.set_scoped_rollback_hook(h),
            LentHook::Update(h) => self.mutation_pipeline.set_scoped_update_hook(h),
            LentHook::Preupdate(h) => self.mutation_pipeline.set_scoped_preupdate_hook(h),
            LentHook::Trace(legacy, h) => {
                self.trace_xprofile = false;
                self.trace_legacy = legacy && h.is_some();
                self.trace_v2 = None;
                self.trace_hook = h;
            }
            LentHook::TraceV2(mask, h) => {
                self.trace_xprofile = false;
                self.trace_hook = None;
                self.trace_legacy = false;
                self.trace_v2 = h.filter(|_| mask != 0).map(|h| (mask, h));
            }
            LentHook::Profile(h) => {
                if self.trace_legacy {
                    self.trace_legacy = false;
                    self.trace_hook = None;
                }
                self.trace_xprofile = h.is_some();
                self.profile_hook = h;
            }
            LentHook::ScalarFunction { .. } | LentHook::Collation { .. } => {}
        }
        Ok(())
    }
}

pub(crate) struct ScopedScalarSession<'a> {
    pub(crate) shared: &'a Arc<ConnectionShared>,
    pub(crate) inner: &'a mut ConnectionInner,
}

impl ScopedScalarSession<'_> {
    /// Prepare the first statement of `sql`, step it (to its end, or once with `first_only`) and
    /// finalize it. `readonly_only`: a statement that is not read-only is prepared, not run.
    fn run_statement_limit(&mut self, sql: &str, readonly_only: bool, first_only: bool) -> Result<ScopedQuery> {
        self.run_statement_limit_flags(sql, readonly_only, first_only, 0)
    }

    fn run_statement_limit_flags(
        &mut self,
        sql: &str,
        readonly_only: bool,
        first_only: bool,
        prep_flags: u32,
    ) -> Result<ScopedQuery> {
        let shared = self.shared;
        self.inner.with_all_btrees(|inner| {
            let parsed = parse_one_for_prepare(sql).map(|(parsed, _)| parsed);
            inner.ensure_usable()?;
            let mut stmt = match Statement::prepare_in_session_flags(
                shared,
                inner,
                sql,
            PrepareMode::V2,
            prep_flags as u8,
        ) {
            Ok(stmt) => stmt,
            // (the error of the prepare carries its `pzTail`: where C's parser stopped)
            Err(e) => return Err(e),
        };
        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(e) => {
                let _ = stmt.finalize_in_session(self.shared, inner);
                return Err(e);
            }
        };
        let consumed = sql.len() - stmt.tail().len();
        let mut q = ScopedQuery {
            consumed,
            sql: stmt.sql().to_owned(),
            has_statement: parsed.is_some(),
            readonly: stmt.c_stmt_readonly(),
            column_count: stmt.column_count(),
            rows: Vec::new(),
            step_error: None,
        };
        if q.has_statement && (q.readonly || !readonly_only) {
            loop {
                match stmt.step_in_session(shared, inner) {
                    Ok(StepResult::Row(row)) => {
                        q.rows.push(row);
                        if first_only {
                            break;
                        }
                    }
                    Ok(StepResult::Done) => break,
                    Err(e) => {
                        q.step_error = Some(e);
                        break;
                    }
                }
            }
        }
        let _ = stmt.finalize_in_session(shared, inner);
        Ok(q)
        })
    }
}

impl sqliters_types::LentSql for ScopedScalarSession<'_> {
    fn execute_one(
        &mut self,
        sql: &str,
        first_row_only: bool,
        binding: &mut dyn FnMut(&str) -> Option<Value>,
    ) -> Result<(usize, Vec<String>, Vec<Vec<Value>>)> {
        let (n, result) = ScopedScalarSql::execute_one(self, sql, first_row_only, binding)?;
        Ok((n, result.column_names, result.rows.into_iter().map(Row::into_values).collect()))
    }

    fn prepare_stmt(&mut self, sql: &str, v2: bool, flags: u32) -> Result<Box<dyn std::any::Any + Send>> {
        let mode = if v2 { PrepareMode::V2 } else { PrepareMode::V1 };
        Ok(Box::new(ScopedScalarSql::prepare_stmt(self, sql, mode, flags)?))
    }

    fn finalize_stmt(&mut self, stmt: Box<dyn std::any::Any + Send>) -> Result<()> {
        match stmt.downcast::<Statement>() {
            Ok(stmt) => ScopedScalarSql::finalize_stmt(self, *stmt),
            Err(_) => Err(SqliteError::misuse("not a statement")),
        }
    }

    fn step_stmt(&mut self, stmt: &mut dyn std::any::Any) -> Result<Option<Vec<Value>>> {
        let Some(stmt) = stmt.downcast_mut::<Statement>() else {
            return Err(SqliteError::misuse("not a statement"));
        };
        Ok(match ScopedScalarSql::step_stmt(self, stmt)? {
            StepResult::Row(row) => Some(row.into_values()),
            StepResult::Done => None,
        })
    }

    fn reset_stmt(&mut self, stmt: &mut dyn std::any::Any) -> Result<()> {
        let Some(stmt) = stmt.downcast_mut::<Statement>() else {
            return Err(SqliteError::misuse("not a statement"));
        };
        ScopedScalarSql::reset_stmt(self, stmt)
    }

    fn connection_id(&self) -> u64 {
        self.shared.conn_id
    }
}

impl ScopedScalarSql for ScopedScalarSession<'_> {
    fn prepare_stmt(&mut self, sql: &str, mode: PrepareMode, flags: u32) -> Result<Statement> {
        // (Connection::prepare_with_flags: v2/v3 add SQLITE_PREPARE_SAVESQL)
        let mut prep = (flags & sqliters_codegen::consts::SQLITE_PREPARE_MASK as u32) as u8;
        if mode == PrepareMode::V2 {
            prep |= sqliters_codegen::consts::SQLITE_PREPARE_SAVESQL as u8;
        }
        let shared = self.shared;
        self.inner.with_all_btrees(|inner| {
            inner.ensure_usable()?;
            Statement::prepare_in_session_flags(shared, inner, sql, mode, prep)
        })
    }

    fn finalize_stmt(&mut self, mut stmt: Statement) -> Result<()> {
        let shared = self.shared;
        self.inner.with_all_btrees(|inner| stmt.finalize_in_session(shared, inner))
    }

    fn step_stmt(&mut self, stmt: &mut Statement) -> Result<StepResult> {
        // (Statement::step on the lent connection)
        let shared = self.shared;
        let res = self.inner.with_all_btrees(|inner| stmt.step_in_session(shared, inner));
        stmt.shared.mirror_error_offset.store(-1, Ordering::Relaxed);
        res.map_err(|e| stmt.shared.c_errmsg(e))
    }

    fn reset_stmt(&mut self, stmt: &mut Statement) -> Result<()> {
        let shared = self.shared;
        self.inner.with_all_btrees(|inner| stmt.reset_lent(shared, inner))
    }

    fn table_column_metadata(&mut self, db: Option<&str>, table: &str, column: Option<&str>) -> Result<ColumnMetadata> {
        self.inner.with_all_btrees(|inner| {
            inner.ensure_usable()?;
            inner.ensure_schemas_loaded_for_prepare(false)?;
            table_column_metadata_in(inner, db, table, column)
        })
    }

    fn text_encoding(&self) -> TextEncoding {
        self.inner
            .db_set
            .main_slot()
            .btree
            .as_ref()
            .map_or(TextEncoding::Utf8, |b| b.encoding())
    }

    fn blob_open(&mut self, db: &str, table: &str, column: &str, rowid: i64, rw: bool) -> Result<Blob> {
        let shared = self.shared;
        self.inner.with_all_btrees(|inner| Blob::open_lent(shared, inner, db, table, column, rowid, rw))
    }

    fn blob_close(&mut self, blob: Blob) -> Result<()> {
        self.inner.with_all_btrees(|inner| blob.close_lent(inner))
    }

    fn set_hook(&mut self, hook: LentHook) -> Result<()> {
        self.inner.ensure_usable()?;
        self.inner.apply_lent_hook(hook)
    }

    fn step_first(&mut self, sql: &str) -> Result<ScopedQuery> {
        self.run_statement_limit(sql, false, true)
    }

    fn run_statement(&mut self, sql: &str, readonly_only: bool) -> Result<ScopedQuery> {
        self.run_statement_limit(sql, readonly_only, false)
    }

    fn run_one_flags(&mut self, sql: &str, prep_flags: u32) -> Result<ScopedQuery> {
        self.run_statement_limit_flags(sql, false, false, prep_flags)
    }

    fn execute_one(
        &mut self,
        sql: &str,
        first_row_only: bool,
        binding: &mut dyn FnMut(&str) -> Option<Value>,
    ) -> Result<(usize, QueryResult)> {
        // (any statement: the core's own checks refuse what C refuses while another
        // statement runs, such as DROP TABLE under an active reader)
        let shared = self.shared;
        self.inner.with_all_btrees(|inner| {
            inner.ensure_usable()?;
            let mut stmt = Statement::prepare_in_session(shared, inner, sql, PrepareMode::V2)?;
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
                while let StepResult::Row(row) = stmt.step_in_session(shared, inner)? {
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
            let finalized = stmt.finalize_in_session(shared, inner);
            let result = result?;
            finalized?;
            Ok((consumed, result))
        })
    }
}

pub(crate) fn load_extension_in_inner(
    inner: &mut ConnectionInner,
    file: &str,
    _proc_name: Option<&str>,
) -> Result<()> {
    let raw = file.trim();
    let tail = Path::new(raw)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(raw);
    let stem = tail
        .strip_suffix(".so")
        .or_else(|| tail.strip_suffix(".dylib"))
        .or_else(|| tail.strip_suffix(".dll"))
        .unwrap_or(tail);
    #[cfg(feature = "vec1")]
    if stem.eq_ignore_ascii_case("vec1") || stem.eq_ignore_ascii_case("vec1testscalar") {
        return crate::vec1::register_vec1_in_inner(inner);
    }
    #[cfg(feature = "ext-fossildelta")]
    if stem.eq_ignore_ascii_case("fossildelta") {
        return crate::misc_ext::fossildelta::register_in_inner(inner);
    }
    #[cfg(feature = "memstatvtab")]
    if stem.eq_ignore_ascii_case("memstat") || stem.eq_ignore_ascii_case("sqlite_memstat") {
        inner
            .db_set
            .vtab_registry_mut()
            .register_module(Arc::new(crate::memstat_vtab::MemstatVtabModule::new(
                "sqlite_memstat",
            )));
        inner
            .db_set
            .vtab_registry_mut()
            .register_module(Arc::new(crate::memstat_vtab::MemstatVtabModule::new(
                "memstat",
            )));
        inner.schema_generation += 1;
        inner.v1_expire_generation += 1;
        return Ok(());
    }
    let _ = (inner, stem);
    Err(SqliteError::new(
        ErrorCode::Error,
        format!("{file}: cannot open shared object file: No such file or directory"),
    ))
}

pub(crate) fn call_scoped_scalar_in_session(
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

/// `pColl->xCmp` of an application collation that runs SQL: the callback gets the session
/// of the statement that is comparing (C: the callback runs under the recursive `db->mutex`).
pub(crate) fn call_scoped_collation_in_session(
    shared: &Arc<ConnectionShared>,
    inner: &mut ConnectionInner,
    callback: &execution_context::ScopedCollationCallback,
    a: &[u8],
    b: &[u8],
) -> Result<i32> {
    inner.publish(shared);
    let (sa, sb) = (sqliters_types::value::c_utf8_text(a), sqliters_types::value::c_utf8_text(b));
    callback(Some(&mut ScopedScalarSession { shared, inner }), &sa, &sb).map(|order| order as i32)
}

/// An automatic extension (`sqlite3_auto_extension`): run on each new connection; an error
/// is `(result code, message)`.
pub type AutoExtension = Arc<dyn Fn(&Connection) -> std::result::Result<(), (i32, Option<String>)> + Send + Sync>;

static AUTO_EXTENSIONS: Mutex<Vec<AutoExtension>> = Mutex::new(Vec::new());

fn auto_extensions() -> Vec<AutoExtension> {
    AUTO_EXTENSIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}

/// `sqlite3_auto_extension(xInit)`: registers `ext` (once) for every connection opened later.
pub fn auto_extension(ext: &AutoExtension) -> i32 {
    let mut list = AUTO_EXTENSIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !list.iter().any(|e| Arc::ptr_eq(e, ext)) {
        list.push(Arc::clone(ext));
    }
    0
}

/// `sqlite3_cancel_auto_extension(xInit)`: 1 when `ext` was registered and is removed.
pub fn cancel_auto_extension(ext: &AutoExtension) -> i32 {
    let mut list = AUTO_EXTENSIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match list.iter().rposition(|e| Arc::ptr_eq(e, ext)) {
        Some(i) => {
            list.remove(i);
            1
        }
        None => 0,
    }
}

/// `sqlite3_reset_auto_extension()`.
/// `sqlite3_global_recover()`: deprecated, kept for compatibility; it does nothing and
/// returns SQLITE_OK.
#[deprecated(note = "sqlite3_global_recover() does nothing")]
pub fn global_recover() -> i32 {
    0
}

pub fn reset_auto_extension() {
    AUTO_EXTENSIONS.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clear();
}

/// Outcome of [`Statement::step`] (`SQLITE_ROW` vs `SQLITE_DONE`).
#[derive(Debug, Clone, PartialEq)]
pub enum StepResult {
    Row(Row),
    Done,
}

/// `sqlite3_prepare_v3()` flags (sqlite3.h).
pub const SQLITE_PREPARE_PERSISTENT: u32 = 0x01;
pub const SQLITE_PREPARE_NORMALIZE: u32 = 0x02;
pub const SQLITE_PREPARE_NO_VTAB: u32 = 0x04;
pub const SQLITE_PREPARE_DONT_LOG: u32 = 0x10;
pub const SQLITE_PREPARE_FROM_DDL: u32 = 0x20;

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
    /// Keys (`crate::vtab_calls::vtab_cursor_key`) of the virtual tables this statement has a cursor
    /// positioned on a row of: it is a SELECT that streams its rows from them and has
    /// returned a row without having finished.
    pub(crate) vtab_cursors: Vec<u64>,
    /// The tables (database, root page) the statement's program, or one of its trigger
    /// sub-programs, opens a write cursor on (`vdbeProgramOpensWriter`): set for a statement
    /// that runs C's program
    pub(crate) write_roots: Vec<(usize, u32)>,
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
            write_roots: Vec::new(),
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
            write_roots: Vec::new(),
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

    /// Records the tables statement `id` opens write cursors on (its C program).
    #[inline]
    pub(crate) fn set_write_roots(&mut self, id: HandleId, roots: Vec<(usize, u32)>) {
        if let Some((_, lease)) = self.leases.iter_mut().find(|(hid, _)| *hid == id) {
            lease.write_roots = roots;
        }
    }

    /// The tables the other running statements open write cursors on.
    pub(crate) fn other_write_roots(&self, exclude: HandleId) -> Vec<(usize, u32)> {
        let mut out = Vec::new();
        for (hid, lease) in &self.leases {
            if *hid != exclude {
                out.extend_from_slice(&lease.write_roots);
            }
        }
        out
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
const ELIDED_STMT_SP: usize = usize::MAX;

#[derive(Debug, Clone)]
pub(crate) enum ConnectionState {
    Open,
    Closing,
    Closed,
}

#[derive(Clone)]
pub(crate) struct WriteAbortSnapshot {
    pub(crate) stmt_sp_slot: Option<usize>,
    pub(crate) touched_write_instances: SmallInstVec,
    pub(crate) started_read_instances: SmallInstVec,
    pub(crate) fk_before: crate::txn::FkSuspects,
    pub(crate) rt_before: VmRuntimeContext,
    pub(crate) is_dml: bool,
    pub(crate) mutation_len_before: usize,
    pub(crate) schemas_before: Vec<(SchemaInstanceId, Schema)>,
    pub(crate) schema_gen_before: u64,
    pub(crate) v1_expire_gen_before: u64,
    pub(crate) schema_changed_before: bool,
}

pub(crate) enum RunningExec {
    MaterializedRead {
        rows: std::vec::IntoIter<Vec<Value>>,
        vm_steps: Option<std::vec::IntoIter<u32>>,
        read_instances: SmallInstVec,
    },
    /// The statement is suspended at a result row of C's virtual machine (`sqlite3_step`
    /// returned `SQLITE_ROW`).
    Machine {
        vm: Box<sqliters_vdbe::vdbe::Vdbe>,
        no_lock: bool,
        read_instances: SmallInstVec,
        function_generation: u64,
    },
    MaterializedNoLock {
        rows: std::vec::IntoIter<Vec<Value>>,
        /// `sqlite3VdbeList` leaves the VM running at EOF; reset/finalize halt it.
        explain: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    },
    ReturningWrite {
        rows: std::vec::IntoIter<Vec<Value>>,
        vm_steps: Option<vdbe_host::ReturningVmSteps>,
        abort_snapshot: WriteAbortSnapshot,
        /// `p->nChange` while the statement is suspended at a result row.
        pending_changes: Option<i64>,
    },
    ParkedReturningWrite(Box<ParkedReturningWrite>),
    PendingCommit {
        release_savepoint: Option<String>,
        last_busy: SqliteError,
    },
    /// A transaction-control statement stopped without halting (`SQLITE_BUSY` of
    /// `OP_Transaction` / `OP_AutoCommit` / `OP_Savepoint`): the next `sqlite3_step` repeats
    /// the instruction.
    MachineControl {
        vm: Box<sqliters_vdbe::vdbe::Vdbe>,
        last_busy: SqliteError,
    },
}

enum ReadStart {
    Materialized(QueryOutput),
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
        lease_cursor: Option<(SchemaInstanceId, BcParked)>,
        writable: bool,
    },
}

pub(crate) enum ActivityFinish {
    NoLock,
    /// EXPLAIN's transaction and change counters were handled by `finish_explain`.
    ExplainHalted,
    ReadDone {
        read_instances: SmallInstVec,
    },
    ReadAborted {
        read_instances: SmallInstVec,
    },
    WriteCompleted {
        abort_snapshot: WriteAbortSnapshot,
        pending_changes: Option<i64>,
    },
    PendingCommitAborted,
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
    /// Live prepared statement metadata in creation order (`sqlite3_next_stmt` iterates in reverse,
    /// newest first, matching `db->pVdbe` prepend in `vdbeaux.c:83`), backing `sqlite_stmt` and
    /// `SQLITE_DBSTATUS_STMT_USED` (3rd tuple element: exact tracked `MemGuard` bytes).
    pub(crate) live_stmts: Vec<(HandleId, sqliters_types::StmtVtabRow, usize)>,
    /// Currently executing statement handle inside `vdbe_host::step` (for live `sqlite_stmt` sync).
    pub(crate) running_stmt_hid: Option<HandleId>,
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
    pub(crate) trace_hook: Option<execution_context::ScopedTraceHookCallback>,
    /// The trace hook is the legacy `sqlite3_trace` one (expanded SQL text).
    pub(crate) trace_legacy: bool,
    /// `sqlite3_trace_v2`: the event mask and the callback.
    pub(crate) trace_v2: Option<(u32, execution_context::ScopedTraceV2Callback)>,
    /// `sqlite3_profile`: the statement text and the nanoseconds it ran (db->xProfile).
    pub(crate) profile_hook: Option<execution_context::ScopedProfileCallback>,
    /// The owning handle (`ConnectionShared::weak_self`): hooks are lent the connection through it.
    pub(crate) shared_weak: std::sync::Weak<ConnectionShared>,
    /// `db->mTrace & SQLITE_TRACE_XPROFILE`: sqlite3_profile() set it; sqlite3_trace() and
    /// sqlite3_trace_v2() replace the whole mask and clear it (db->xProfile stays).
    pub(crate) trace_xprofile: bool,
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
    /// `db->xWalCallback` of `sqlite3_wal_hook` (main.c:2556); `None` leaves the default
    /// hook of `sqlite3_wal_autocheckpoint` (`wal_autocheckpoint_threshold`, main.c:2509).
    pub(crate) wal_hook: Option<execution_context::ScopedWalHookCallback>,
    pub(crate) c_error_byte_offset: i32,
    /// `db->dbOptFlags`: the optimizations SQLITE_TESTCTRL_OPTIMIZATIONS disabled.
    c_test_optimization_disable_mask: u64,
    // An ordinary prepare or read error may outlive a later successful API call.
    c_retained_error_message: Option<String>,
    c_connection_diagnostic_code: ErrorCode,
    c_flag_pragma_expire_seq: Option<u64>,
    c_function_expire_seq: Option<u64>,
    c_builtin_collation_expire_seq: Option<u64>,
    pub(crate) default_locking_mode: LockingMode,
    pub(crate) writable_schema: bool,
    pub(crate) load_ext_enabled: bool,
    pub(crate) load_ext_sql_enabled: bool,
    pub(crate) working_dir: Option<PathBuf>,
    pub(crate) busy_policy: BusyPolicy,
    #[cfg(feature = "setlk-timeout")]
    pub(crate) setlk_timeout: i32,
    #[cfg(feature = "setlk-timeout")]
    pub(crate) setlk_flags: i32,
    /// The read transactions a read program began itself (OP_Transaction:
    /// `sqlite3BtreeBeginTrans(pBt, 0)` on a database the statement's step had not begun one
    /// on); `vdbe_host::step` adds them to the statement's activity.
    pub(crate) machine_lazy_reads: Vec<SchemaInstanceId>,
    pub(crate) rollback_count: u64,
    pub(crate) deferred_fk_suspects: crate::txn::FkSuspects,
    pub(crate) schema_generation: u64,
    pub(crate) v1_expire_generation: u64,
    /// The error of the schema-row read a prepare that only sees the connection asked for
    /// ([`Self::c_prefetch_schema_rows`]); the statement that needs the schema takes it.
    pub(crate) c_schema_read_err: Option<SqliteError>,
    /// The rows [`Self::c_check_schema_load`] read for a load of C's schema, until the caller keeps them for the generator.
    pub(crate) c_checked_rows: Option<(usize, crate::db_set::LoadRows)>,
    /// `schemaIsValid()` ran for the error of the prepare in progress (prepare.c:818-820 runs it
    /// once, when `Parse.checkSchema` is set): the compile that found the error checked the
    /// schema already, and the prepare's own check is that one.
    pub(crate) c_schema_valid_checked: bool,
    /// A schema that was loaded was found changed (its cookie differs from the file's) by the last
    /// [`Self::ensure_schemas_loaded_for_prepare`]: `schemaIsValid()`'s SQLITE_SCHEMA.
    c_schema_cookie_changed: bool,
    pub(crate) advisory_expire_generation: u64,
    pub(crate) simulated_cleanup_io_error: Option<SqliteError>,
    pub(crate) panic_on_next_pending_drop: bool,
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

/// The process-wide threading mode, `sqlite3_config(SQLITE_CONFIG_SINGLETHREAD / MULTITHREAD /
/// SERIALIZED)` (main.c:470-495): the pair `bCoreMutex`/`bFullMutex` of `sqlite3GlobalConfig`.
/// The default is serialized (`SQLITE_THREADSAFE=1`, sqlite3.c `sqlite3Config` initialiser).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThreadingMode {
    /// `bCoreMutex=0, bFullMutex=0` (main.c:473-474).
    SingleThread,
    /// `bCoreMutex=1, bFullMutex=0` (main.c:482-483).
    MultiThread,
    /// `bCoreMutex=1, bFullMutex=1` (main.c:491-492).
    Serialized,
}

static GLOBAL_THREADING_MODE: AtomicU8 = AtomicU8::new(2);

impl ThreadingMode {
    /// `sqlite3_config(SQLITE_CONFIG_SINGLETHREAD | MULTITHREAD | SERIALIZED)`: sets the mode
    /// connections opened afterwards use. The caller (the `sqlite3_config` entry) has already
    /// refused the call while the library is initialized (main.c:`sqlite3_config`).
    pub fn set_global(mode: Self) {
        let v = match mode {
            Self::SingleThread => 0,
            Self::MultiThread => 1,
            Self::Serialized => 2,
        };
        GLOBAL_THREADING_MODE.store(v, Ordering::Relaxed);
    }

    /// The current process-wide mode.
    pub fn global() -> Self {
        match GLOBAL_THREADING_MODE.load(Ordering::Relaxed) {
            0 => Self::SingleThread,
            1 => Self::MultiThread,
            _ => Self::Serialized,
        }
    }

    /// `isThreadsafe` of `openDatabase` (main.c:3416-3423): whether the connection gets a
    /// `db->mutex` (`sqlite3MutexAlloc(SQLITE_MUTEX_RECURSIVE)`, main.c:3458-3463) for the given
    /// open flags. When `false`, C's `sqlite3_mutex_enter(db->mutex)` is a no-op and concurrent
    /// use from several threads is undefined; the port serialises such use anyway (note U2).
    pub fn is_threadsafe(flags: OpenFlags) -> bool {
        let g = Self::global();
        if g == Self::SingleThread {
            false
        } else if flags.contains(OpenFlags::NOMUTEX) {
            false
        } else if flags.contains(OpenFlags::FULLMUTEX) {
            true
        } else {
            g == Self::Serialized
        }
    }
}

/// main.c:3425-3430: `SQLITE_OPEN_PRIVATECACHE` removes `SQLITE_OPEN_SHAREDCACHE`, otherwise a
/// process that enabled the shared cache adds it.
pub(crate) fn apply_shared_cache_default(flags: OpenFlags) -> OpenFlags {
    if flags.contains(OpenFlags::PRIVATECACHE) {
        OpenFlags(flags.0 & !OpenFlags::SHAREDCACHE.0)
    } else if sqliters_btree::shared_cache_enabled() {
        flags | OpenFlags::SHAREDCACHE
    } else {
        flags
    }
}

/// Whether `sqlite3BtreeOpen` gets `SQLITE_OPEN_SHAREDCACHE` after `sqlite3ParseUri` applied a
/// `cache=` parameter (main.c:3291-3296: it replaces both cache bits). `flags` are the bits of
/// `db->openFlags` (`SHAREDCACHE`/`PRIVATECACHE` as left by [`apply_shared_cache_default`]).
pub(crate) fn share_requested(flags: u32, uri_cache: Option<bool>) -> bool {
    match uri_cache {
        Some(shared) => shared,
        None => flags & OpenFlags::SHAREDCACHE.0 != 0,
    }
}

pub(crate) struct ConnectionShared {
    /// The `Arc` this lives in (set by `Arc::new_cyclic`): a nested statement a callback
    /// prepares through the context needs an owning handle on the connection.
    weak_self: std::sync::Weak<ConnectionShared>,
    pub(crate) conn_id: u64,
    /// `isThreadsafe` as recorded at open (main.c:3416-3423): informational, every mode serialises.
    pub(crate) is_threadsafe: AtomicBool,
    pub(crate) db_path: Option<PathBuf>,
    pub(crate) database_kind: DatabaseKind,
    pub(crate) is_readonly: bool,
    pub(crate) open_options: ConnectionOpenOptions,
    pub(crate) interrupt_flag: Arc<AtomicBool>,
    /// `db->mallocFailed` (malloc.c:834): set by `sqlite3OomFault`, cleared by
    /// `sqlite3OomClear` (malloc.c:861) once no statement is running.
    pub(crate) malloc_failed: AtomicBool,
    /// A VFS callback of a checkpoint runs SQL on the connection (`db->nVdbeExec>0` of the
    /// outer statement): only then does an OOM interrupt the statement that is running.
    pub(crate) in_vfs_callback: AtomicBool,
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
    /// `db->nFpDigit` (main.c:3480): digits of REAL -> text (`vdbeMemRenderNum`, vdbemem.c:131).
    pub(crate) fp_digits: AtomicU8,
    pub(crate) mirror_autocommit: AtomicBool,
    pub(crate) mirror_rollback_count: AtomicU64,
    pub(crate) mirror_attached_limit: AtomicUsize,
    /// SQLITE_LIMIT_LENGTH, for the error messages the API returns (see
    /// [`ConnectionShared::c_errmsg`]).
    pub(crate) mirror_length_limit: std::sync::atomic::AtomicI32,
    /// `db->errByteOffset`: the byte offset of the most recent prepare error, -1 otherwise.
    pub(crate) mirror_error_offset: std::sync::atomic::AtomicI64,
    /// `db->nVdbeExec`: statements of the connection inside a step right now.
    pub(crate) steps_active: AtomicUsize,
    /// `db->nVdbeExec` / `db->nPrepare` / `db->mxRecursion` / `SQLITE_LIMIT_RECURSION` (trunk 0fe0bc3).
    pub(crate) recursion: Arc<db_set::RecursionState>,
    /// `sqlite3_collation_needed()`: called with the name of a collation sequence a statement
    /// needs that is not defined; it may define it.
    pub(crate) collation_needed: std::sync::Mutex<Option<Arc<dyn Fn(&str) + Send + Sync>>>,
    mirror_binding_settings: AtomicU64,
    pub(crate) pending_drops: Mutex<Vec<PendingDrop>>,
    /// Live prepared programs indexed by `HandleId` for re-entrant `sqlite3_stmt_scanstatus_v2`
    /// lookups (e.g. from `trace_v2` callbacks or `db version -last-stmt-ptr`).
    #[cfg(feature = "stmt-scanstatus")]
    pub(crate) live_scan_programs: Mutex<HashMap<u64, Arc<sqliters_vdbe::vdbeaux::Program>>>,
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
    /// leave when `may_wait`, otherwise fails with `SQLITE_BUSY` (the caller is inside another connection's gate, see
    /// [`Self::enter_dual`]).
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

    /// Enters the connection: the counterpart of `sqlite3_mutex_enter(db->mutex)` at every C API
    /// entry point (`sqlite3_step` vdbeapi.c:1000, `sqlite3_exec` legacy.c:46, ...).
    ///
    /// A thread that finds the connection inside another thread **waits** for it, like C's
    /// recursive `db->mutex` in serialized mode (main.c:3458-3463); `SQLITE_BUSY` is not a result C
    /// gives here (C experiment in docs/tasarim/y13-yeniden-giris.md section 5). In C the mutex
    /// exists only when `isThreadsafe` (main.c:3416-3423, [`ThreadingMode`]); concurrent use of one
    /// connection from several threads is undefined in the other modes, and here it is serialised
    /// in every mode (note U2).
    ///
    /// Re-entry from the thread that already owns the connection is `SQLITE_MISUSE` for now: C's
    /// recursive mutex lets a callback run statements on its own connection, which needs the
    /// context hand-over of Y-13 steps S2/S3 (the owner holds `&mut ConnectionInner`).
    /// The owning handle of this connection state (see `weak_self`).
    pub(crate) fn arc(&self) -> Arc<ConnectionShared> {
        self.weak_self.upgrade().expect("ConnectionShared lives in an Arc")
    }

    pub(crate) fn enter(&self) -> Result<ConnSession<'_>> {
        self.enter_with_btree_mask(None)
    }

    /// Enters the connection locking either all sharable btrees (`mask == None`, matching
    /// `sqlite3BtreeEnterAll`, btmutex.c:200-222) or only the btrees in `mask` (`Some(mask)`,
    /// matching `sqlite3VdbeEnter`, vdbeaux.c:2125-2142). When pending drops are queued, all
    /// btrees are entered so drop cleanup can safely release any btree resources.
    pub(crate) fn enter_with_btree_mask(&self, mask: Option<u32>) -> Result<ConnSession<'_>> {
        if is_conn_active_on_current_thread(self.conn_id) {
            return Err(SqliteError::misuse(
                "reentrant call into active Connection on the same thread",
            ));
        }
        if !self.try_acquire_gate() {
            self.acquire_gate_blocking();
        }

        let mut gate_unwind = GateReleaseOnUnwind {
            shared: self,
            armed: true,
        };
        let stack_guard = ActiveConnStackGuard::push(self.conn_id);
        let inner_guard = self.lock_inner();
        let has_drops = self.has_pending_drops.load(Ordering::SeqCst);
        let effective_mask = if has_drops { None } else { mask };
        // Transfer gate release responsibility to `ConnSession` BEFORE running `process_pending_drops`!
        gate_unwind.armed = false;
        let mut session = ConnSession {
            shared: self,
            guard: Some(inner_guard),
            entered_btree_mask: effective_mask,
            _stack_guard: stack_guard,
        };
        match effective_mask {
            None => session.inner_mut().db_set.enter_btrees(),
            Some(m) => session.inner_mut().db_set.enter_btrees_mask(m),
        }
        sqliters_types::fp::set_fp_digits(self.fp_digits.load(Ordering::Relaxed));
        crate::schema::set_schema_sql_length_limit(session.inner().db_set.c_limits[1]);
        execution_context::set_current_text_encoding(session.inner().effective_encoding());
        sqliters_vdbe::functions::set_current_length_limit(session.inner().runtime.effective_length_limit());
        execution_context::set_current_like_pattern_limit(
            session.inner().runtime.like_pattern_limit.unwrap_or(sqliters_types::SQLITE_MAX_LIKE_PATTERN_LENGTH as i32),
        );
        if has_drops {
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
    /// * a thread that is already inside some connection's gate (it is running in a callback)
    ///   does not wait here, it gets `SQLITE_BUSY` at once; so
    /// * the waits of backups are those of threads that own nothing but (possibly) the
    ///   lower-numbered gate of their own pair, and such waits are ordered by `conn_id`.
    ///
    /// [`Self::enter`] and the release of handles wait for a gate too (Y-35), so a callback that
    /// uses a second connection can close a wait cycle with another thread exactly as in C
    /// (ABBA on the two `db->mutex`); backups themselves stay cycle-free.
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

        // A thread inside the source writes a page and `backupUpdate()` waits for the destination
        // (`sqlite3BackupUpdate`, backup.c:694), the opposite of the global order here: the
        // holder of the first gate does not wait for the second while keeping the first.
        let mut second_acquired = second.try_acquire_gate();
        while !second_acquired && may_wait {
            {
                let _stack_guard = ActiveConnStackGuard::push(first.conn_id);
                first.drain_and_release_gate();
            }
            second.acquire_gate_blocking();
            second.release_gate();
            first.acquire_gate_for_dual(may_wait)?;
            second_acquired = second.try_acquire_gate();
        }
        let second_result = if second_acquired {
            Ok(())
        } else {
            Err(SqliteError::new(ErrorCode::Busy, "database connection is busy"))
        };
        if let Err(err) = second_result {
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
            entered_second_mask: 0,
            src_is_first,
            _second_stack: second_stack,
            _first_stack: first_stack,
        };
        // Lock all sharable btrees from both connections together in ascending `SharedSlot::id`
        // order (`btmutex.c:90-136`) so opposite-order backups cannot AB-BA deadlock on shared
        // slots. Skip duplicate `SharedSlot`s already owned by `first` to avoid self-deadlock.
        let mut entered_second_mask = 0u64;
        if let (Some(fg), Some(sg)) = (session.first_guard.as_mut(), session.second_guard.as_mut()) {
            let mut first_slot_ids = Vec::new();
            let mut handles = Vec::new();
            for slot in fg.db_set.slots_mut() {
                if let Some(bt) = slot.btree.as_mut()
                    && bt.sharable()
                {
                    if let Some(s) = bt.shared_slot() {
                        first_slot_ids.push(s.id());
                    }
                    handles.push(bt);
                }
            }
            for (idx, slot) in sg.db_set.slots_mut().iter_mut().enumerate() {
                if let Some(bt) = slot.btree.as_mut()
                    && bt.sharable()
                    && !bt.shared_slot().is_some_and(|s| first_slot_ids.contains(&s.id()))
                {
                    if idx < 64 {
                        entered_second_mask |= 1u64 << idx;
                    }
                    handles.push(bt);
                }
            }
            if !handles.is_empty() {
                Btree::enter_all(&mut handles);
            }
        }
        session.entered_second_mask = entered_second_mask;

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

    /// Runs `f` on this connection from a thread that is inside another connection (the source
    /// of a backup, writing a page): `sqlite3BackupUpdate()` -> `backupUpdate()` enters
    /// `p->pDestDb->mutex` (backup.c:694) and waits for it like any other `sqlite3_mutex_enter`.
    /// `None` when this connection is already active on the calling thread.
    pub(crate) fn with_inner_for_backup_update<R>(
        &self,
        f: impl FnOnce(&mut ConnectionInner) -> R,
    ) -> Option<R> {
        if is_conn_active_on_current_thread(self.conn_id) {
            return None;
        }
        if !self.try_acquire_gate() {
            self.acquire_gate_blocking();
        }
        let mut gate_unwind = GateReleaseOnUnwind { shared: self, armed: true };
        let _stack_guard = ActiveConnStackGuard::push(self.conn_id);
        let mut inner = self.lock_inner();
        inner.db_set.enter_btrees();
        let result = f(&mut inner);
        inner.db_set.leave_btrees();
        drop(inner);
        gate_unwind.armed = false;
        self.drain_and_release_gate();
        Some(result)
    }

    /// Releases a handle (`Statement`, `Blob`, backup) of this connection.
    ///
    /// C's `sqlite3_finalize`/`sqlite3_blob_close`/`sqlite3_backup_finish` take `db->mutex` and so
    /// wait for a thread that is inside the connection (vdbeapi.c:105-130): from a thread that owns
    /// no connection this waits for the gate and releases the handle itself. A thread that owns
    /// this connection (the drop runs inside one of its callbacks) cannot take a second `&mut` to
    /// it, so the item is queued and the owner releases it on leaving (Y-13 step S3 makes this a
    /// direct call). A thread inside another connection's gate keeps the non-waiting rule of
    /// [`Self::enter_dual`] (queue, or release at once when the gate happens to be free).
    pub(crate) fn enqueue_or_run_drop(&self, item: PendingDrop) {
        let may_wait = !is_any_conn_active_on_current_thread();
        {
            let mut pq = self.lock_pending_drops();
            pq.push(item);
            self.has_pending_drops.store(true, Ordering::SeqCst);
        }
        if !self.try_acquire_gate() {
            if !may_wait {
                // the owner (another thread, or this thread's own callback) drains on release
                return;
            }
            self.acquire_gate_blocking();
        }
        let _stack_guard = ActiveConnStackGuard::push(self.conn_id);
        self.drain_and_release_gate();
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
            inner.db_set.enter_btrees();
            inner.process_pending_drops(batch, self);
            self.sync_conn_state(&inner.state);
            self.sync_binding_settings(&inner);
            inner.db_set.leave_btrees();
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
        #[cfg(feature = "sqllog")]
        crate::sqllog::on_close(self as *const Self as usize);
        self.conn_state.store(CONN_STATE_CLOSED, Ordering::Release);
        let inner = self.inner.get_mut().unwrap_or_else(PoisonError::into_inner);
        inner.db_set.enter_btrees();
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
                        if let RunningExec::Machine { mut vm, .. } = *boxed_run {
                            vdbe_host::halt(inner, &mut vm);
                        }
                    }
                    inner.activity.remove(handle_id);
                    inner.open_handles.remove(&handle_id);
                    inner.remove_live_stmt(handle_id);
                    #[cfg(feature = "stmt-scanstatus")]
                    self.live_scan_programs
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&handle_id.0);
                    inner.db_set.vtab_registry_mut().release_stmt(handle_id.0);
                }
                PendingDrop::Blob { handle_id, .. } => {
                    inner.remove_open_blob(handle_id.0);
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
                    if let Some((inst, parked)) = lease_cursor
                        && let Some(slot) = inner.db_set.slot_by_instance_mut(inst)
                        && let Some(ref mut bt) = slot.btree
                    {
                        bt.bc_close_parked(parked);
                    }
                    inner.activity.remove(handle_id);
                    inner.open_handles.remove(&handle_id);
                }
            }
        }
        if !matches!(inner.state, ConnectionState::Closed) {
            let mut notify_rollback = !inner.is_autocommit();
            let mut any_in_tx = false;
            let schema_changed = inner.schema_changed_in_tx;
            for slot in inner.db_set.slots_mut().iter_mut().rev() {
                if let Some(ref mut bt) = slot.btree {
                    bt.close_all_cursors();
                    let state = bt.transaction_state();
                    if state != TransactionState::Open {
                        notify_rollback |= state == TransactionState::Write;
                        any_in_tx = true;
                        let _ =
                            bt.rollback_with_trip(extended::SQLITE_ABORT_ROLLBACK, false, false);
                    }
                }
            }
            if schema_changed && any_in_tx {
                inner.db_set.c_clear_all_schemas();
                inner.schema_changed_in_tx = false;
            }
            if notify_rollback {
                let _ = inner.call_rollback_hook(None);
            }
            let _ = inner.db_set.close_all();
            inner.state = ConnectionState::Closed;
        }
        inner.db_set.leave_btrees();
        #[cfg(feature = "unlock-notify")]
        sqliters_types::unlock_notify::connection_closed(self.conn_id);
    }
}

pub(crate) struct ConnSession<'a> {
    pub(crate) shared: &'a ConnectionShared,
    guard: Option<MutexGuard<'a, ConnectionInner>>,
    entered_btree_mask: Option<u32>,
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
        if let Some(ref mut g) = self.guard {
            match self.entered_btree_mask {
                None => g.db_set.leave_btrees(),
                Some(m) => g.db_set.leave_btrees_mask(m),
            }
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
    entered_second_mask: u64,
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
        if let Some(g) = self.second_guard.as_mut() {
            for (idx, slot) in g.db_set.slots_mut().iter_mut().enumerate() {
                if idx < 64
                    && (self.entered_second_mask & (1u64 << idx)) != 0
                    && let Some(bt) = slot.btree.as_mut()
                {
                    bt.leave();
                }
            }
        }
        if let Some(g) = self.first_guard.as_mut() {
            g.db_set.leave_btrees();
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

    /// Ensures all sharable btrees on this connection are entered for the duration of `f`
    /// (`sqlite3BtreeEnterAll`, btmutex.c:200-222). Zero-cost pass-through when all btrees are
    /// already held; safely escalates via `btreeLockCarefully` when under a partial `lockMask`.
    pub(crate) fn with_all_btrees<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        if self.db_set.all_btrees_held() {
            return f(self);
        }
        struct LeaveAllOnDrop<'a>(&'a mut ConnectionInner);
        impl Drop for LeaveAllOnDrop<'_> {
            fn drop(&mut self) {
                self.0.db_set.leave_btrees();
            }
        }
        self.db_set.enter_btrees();
        let guard = LeaveAllOnDrop(self);
        f(guard.0)
    }

    pub(crate) fn ensure_usable(&self) -> Result<()> {
        match &self.state {
            ConnectionState::Open => Ok(()),
            ConnectionState::Closing | ConnectionState::Closed => {
                Err(SqliteError::misuse("cannot use a closed connection"))
            }
        }
    }

    #[inline]
    pub(crate) fn effective_encoding(&self) -> TextEncoding {
        if self.db_set.main_btree().holds_mutex() && self.db_set.main_btree().pager().page_count() > 0 {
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
        if !self.collations.can_insert_entry(name) {
            return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
        }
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
            shared.malloc_failed.store(false, Ordering::SeqCst);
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

    fn note_c_step_result(&mut self, result: &Result<StepResult>, is_read: bool) {
        match result {
            Ok(StepResult::Row(_)) => self.note_c_step_status(ErrorCode::Row, is_read),
            Ok(StepResult::Done) => self.note_c_step_status(ErrorCode::Done, is_read),
            Err(_) => {}
        }
    }

    #[inline]
    pub(crate) fn check_any_interrupted(&self) -> Result<()> {
        if self.active_interrupt_flag.load(Ordering::SeqCst)
            || self.db_set.interrupt_flag().load(Ordering::SeqCst)
        {
            return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
        }
        Ok(())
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

    pub(crate) fn register_live_stmt(
        &mut self,
        id: HandleId,
        row: sqliters_types::StmtVtabRow,
        budget_bytes: usize,
    ) {
        self.live_stmts.push((id, row, budget_bytes));
    }

    pub(crate) fn update_live_stmt(
        &mut self,
        id: HandleId,
        row: sqliters_types::StmtVtabRow,
        budget_bytes: usize,
    ) {
        if let Some((_, slot, bytes)) = self.live_stmts.iter_mut().find(|(hid, _, _)| *hid == id) {
            *slot = row;
            *bytes = budget_bytes;
        }
    }

    pub(crate) fn update_live_stmt_counters(
        &mut self,
        id: HandleId,
        a_counter: &[u32; 9],
        mem_used: usize,
        budget_bytes: Option<usize>,
        busy: bool,
    ) {
        if let Some((_, slot, bytes)) = self.live_stmts.iter_mut().find(|(hid, _, _)| *hid == id) {
            slot.busy = i32::from(busy);
            slot.nscan = a_counter[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_FULLSCAN_STEP] as i32;
            slot.nsort = a_counter[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT] as i32;
            slot.naidx = a_counter[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_AUTOINDEX] as i32;
            slot.nstep = a_counter[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP] as i32;
            let reprep = a_counter[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_REPREPARE] as i32;
            if reprep > slot.reprep {
                slot.reprep = reprep;
            }
            slot.run = a_counter[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_RUN] as i32;
            slot.mem = i32::try_from(mem_used).unwrap_or(i32::MAX);
            if let Some(b) = budget_bytes {
                *bytes = b;
            }
        }
    }

    pub(crate) fn remove_live_stmt(&mut self, id: HandleId) {
        self.live_stmts.retain(|(hid, _, _)| *hid != id);
    }

    /// `sqlite3_next_stmt` order (newest prepared statement first, `vdbeaux.c:83`).
    pub(crate) fn stmt_vtab_rows(&self) -> Vec<sqliters_types::StmtVtabRow> {
        self.live_stmts.iter().rev().map(|(_, row, _)| row.clone()).collect()
    }

    /// `sqlite3_db_status64` usable while `ConnectionInner` is already locked (e.g. from `sqlite_memstat`).
    pub(crate) fn db_status64_in_inner(&mut self, op: i32, reset: bool) -> Result<(i64, i64)> {
        const LOOKASIDE_USED: i32 = 0;
        const CACHE_USED: i32 = 1;
        const SCHEMA_USED: i32 = 2;
        const STMT_USED: i32 = 3;
        const LOOKASIDE_HIT: i32 = 4;
        const LOOKASIDE_MISS_FULL: i32 = 6;
        const CACHE_HIT: i32 = 7;
        const CACHE_MISS: i32 = 8;
        const CACHE_WRITE: i32 = 9;
        const DEFERRED_FKS: i32 = 10;
        const CACHE_USED_SHARED: i32 = 11;
        const CACHE_SPILL: i32 = 12;
        match op {
            LOOKASIDE_USED | LOOKASIDE_HIT..=LOOKASIDE_MISS_FULL => Ok((0, 0)),
            SCHEMA_USED => {
                #[cfg(feature = "stat4")]
                {
                    let used = self
                        .db_set
                        .c_schema_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_deref()
                        .map_or(0, |c| c.stat4_sample_bytes());
                    return Ok((used as i64, 0));
                }
                #[cfg(not(feature = "stat4"))]
                Ok((0, 0))
            }
            STMT_USED => {
                let used: usize = self.live_stmts.iter().map(|(_, _, bytes)| *bytes).sum();
                Ok((used as i64, 0))
            }
            CACHE_USED | CACHE_USED_SHARED => {
                let used: u64 = self
                    .db_set
                    .slots()
                    .iter()
                    .filter_map(|slot| slot.btree.as_ref())
                    .map(|btree| {
                        let n_byte = btree.pager().cache_memory_used();
                        if op == CACHE_USED_SHARED {
                            n_byte / btree.connection_count().max(1) as u64
                        } else {
                            n_byte
                        }
                    })
                    .sum();
                Ok((used as i64, 0))
            }
            CACHE_HIT | CACHE_MISS | CACHE_WRITE | CACHE_SPILL => {
                let which = match op {
                    CACHE_HIT => sqliters_pager::PAGER_STAT_HIT,
                    CACHE_MISS => sqliters_pager::PAGER_STAT_MISS,
                    CACHE_WRITE => sqliters_pager::PAGER_STAT_WRITE,
                    _ => sqliters_pager::PAGER_STAT_SPILL,
                };
                let n = self
                    .db_set
                    .slots_mut()
                    .iter_mut()
                    .filter_map(|slot| slot.btree.as_mut())
                    .map(|btree| btree.pager_mut().cache_stat(which, reset))
                    .fold(0u64, u64::wrapping_add);
                Ok((n as i64, 0))
            }
            DEFERRED_FKS => Ok((
                i64::from(
                    self.deferred_fk_suspects.n_deferred_cons > 0
                        || self.deferred_fk_suspects.n_deferred_imm_cons > 0,
                ),
                0,
            )),
            _ => Err(SqliteError::new(ErrorCode::Error, "SQL logic error")),
        }
    }

    pub(crate) fn take_simulated_cleanup_error(&mut self) -> Option<SqliteError> {
        self.simulated_cleanup_io_error.take()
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

    /// The handle's statement is finalized (`sqlite3_blob_close`, or the blob was aborted): its
    /// b-tree cursor leaves the cursor list of the b-tree (`sqlite3VdbeFinalize` closes it).
    pub(crate) fn remove_open_blob(&mut self, handle: u64) -> Option<crate::db_set::OpenBlobState> {
        let state = self.db_set.open_blobs_mut().remove(&handle)?;
        if let Some(id) = state.cursor
            && let Some(slot) = self.db_set.slot_by_instance_mut(state.schema_instance_id)
            && let Some(ref mut bt) = slot.btree
        {
            bt.bc_close_parked(id);
        }
        Some(state)
    }

    pub(crate) fn finish_blob_activity(
        &mut self,
        hid: HandleId,
        inst: SchemaInstanceId,
        writable: bool,
        shared: &ConnectionShared,
    ) -> Result<()> {
        let write_error = self.remove_open_blob(hid.0).and_then(|st| st.write_error);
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
            // (sqlite3_blob_close -> sqlite3VdbeFinalize: a statement whose write failed halts
            // with that error, which for SQLITE_IOERR rolls the transaction back)
            if let Some(err) = write_error {
                return Err(self.abort_write_statement(hid, &err, snap, shared));
            }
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


    fn restore_schemas_snapshot(&mut self, prev: &[(SchemaInstanceId, Schema)]) {
        for slot in self.db_set.slots_mut() {
            if let Some((_, saved)) = prev
                .iter()
                .find(|(inst, _)| *inst == slot.schema_instance_id)
            {
                slot.replace_schema(saved.clone());
            } else if slot.btree.is_some() {
                // (sqlite3ResetAllSchemasOfConnection: the next prepare reads it)
                slot.replace_schema(Schema::default());
            }
        }
        self.db_set.sync_temp_trigger_bindings_from_schema();
        self.db_set.rebind_all_collations(&self.collations);
    }

    /// Ensures `sqlite_schema` catalogs across open database slots are loaded for `prepare`,
    /// releasing any temporary `Read` transaction immediately if no user/statement B-tree
    /// transaction was active (`sqlite3InitOne.openedTransaction`).
    /// prepare.c:331-345 (`sqlite3InitOne`): "if( meta[BTREE_TEXT_ENCODING-1] ){ if( iDb==0 &&
    /// (db->mDbFlags & DBFLAG_EncodingFixed)==0 ){ ENC(db) = meta&3 (0 -> UTF-8) } else if(
    /// (meta&3)!=ENC(db) ) -> error }". Returns true when the stored encoding mismatches ENC(db)
    /// (the main database once its encoding is fixed, and every attached one); otherwise sets
    /// `connection_encoding` for the main database whose encoding is not fixed yet.
    fn c_init_one_encoding_mismatch(&mut self, idx: usize) -> bool {
        let enc_fixed = idx != 0 || self.db_set.c_encoding_fixed();
        let Some(bt) = self.db_set.slots()[idx].btree.as_ref() else { return false };
        if bt.pager().page_count() == 0 || idx == 1 {
            return false;
        }
        if !enc_fixed {
            self.connection_encoding = bt.encoding();
            return false;
        }
        let hdr = bt.pager().header();
        let raw = if hdr.text_encoding_stored != 0 { hdr.text_encoding_stored & 3 } else { hdr.text_encoding };
        !hdr.text_encoding_unset && raw != self.connection_encoding as u32
    }

    /// `sqlite3InitOne()` (prepare.c:392-402): the rows of `SELECT*FROM"%w".sqlite_master ORDER BY
    /// rowid` of database `i_db`, read from its schema table b-tree in a read transaction of its
    /// own when none is open (`openedTransaction`, prepare.c:360-368). `None`: the database has
    /// no b-tree yet. The error is the load's: the error of opening the read transaction
    /// (`sqlite3BtreeBeginTrans()` of prepare.c:362: the busy handler ran, a hot journal was
    /// rolled back ...) or of the scan (`rc = sqlite3_exec(...)`, prepare.c:392-410).
    ///
    /// `scan_error`: the scan's error is the result (the load itself); false for the read the
    /// port makes ahead of a load (`c_prefetch_schema_rows`, `c_read_pending_schema_rows`): C
    /// reads nothing there, the load reads again and has its own error.
    pub(crate) fn c_read_schema_rows(&mut self, i_db: usize, scan_error: bool) -> Result<Option<crate::db_set::LoadRows>> {
        let Some(slot) = self.db_set.slots_mut().get_mut(i_db) else { return Ok(None) };
        let Some(bt) = slot.btree.as_mut() else { return Ok(None) };
        let opened = bt.transaction_state() == TransactionState::Open;
        if opened {
            if let Err(e) = self.busy_policy.retry_btree(bt, |b| b.begin_read()) {
                // (prepare.c:362: the error of opening the read transaction is the load's)
                return Err(e);
            }
        }
        let rows = crate::db_set::DbSlot::read_schema_rows(bt);
        // prepare.c:392: the schema table is read with sqlite3_exec(); its statement ends the
        // read transaction when it halts (vdbeaux.c sqlite3VdbeHalt -> btreeEndTransaction, no
        // other statement is active)
        let has_stat1 = rows.as_ref().is_ok_and(|(r, _)| {
            r.iter().any(|r| {
                r.ty == "table"
                    && (r.name.eq_ignore_ascii_case("sqlite_stat1")
                        || (cfg!(feature = "stat4") && r.name.eq_ignore_ascii_case("sqlite_stat4")))
            })
        });
        // (not while a statement is running or the user's transaction is open: the halt of the
        // schema exec leaves the transaction to them, vdbeaux.c:3500 db->nVdbeActive>1)
        let own_tx = opened && has_stat1 && !self.in_user_btree_tx && self.activity.has_no_active_tx();
        if own_tx {
            let _ = bt.end_read_if_unused();
        }
        // analyze.c:1979 (prepare.c:411): sqlite3AnalysisLoad() reads sqlite_stat1 with its own
        // sqlite3_exec(): a read transaction of its own where the load's one is over
        let stat_tx = if own_tx { self.busy_policy.retry_btree(bt, |b| b.begin_read()).is_ok() } else { true };
        let (stat, stat_raw) = if stat_tx {
            rows.as_ref().ok().map(|(r, _)| crate::db_set::DbSlot::read_stat1_rows(bt, r)).unwrap_or_default()
        } else {
            Default::default()
        };
        #[cfg(feature = "stat4")]
        let stat4 = if stat_tx {
            rows.as_ref().ok().map(|(r, _)| crate::db_set::DbSlot::read_stat4_rows(bt, r)).unwrap_or_default()
        } else {
            Vec::new()
        };
        // prepare.c:360-368, 410-417: "if( openedTransaction ) sqlite3BtreeCommit(pDb->pBt)"
        if opened {
            let _ = bt.end_read_if_unused();
        }
        let (mut rows, raw) = match rows {
            Ok(rows) => rows,
            Err(e) if scan_error => return Err(e),
            Err(_) => return Ok(None),
        };
        // SQLITE_TESTCTRL_IMPOSTER: a table C links into its schema in memory only
        // (sqlite3EndTable() with db->init.busy); it is no row of the schema table
        for t in slot.schema.tables.iter().filter(|t| t.imposter != 0) {
            rows.push(sqliters_codegen::build_tab::SchemaRow {
                ty: "table".into(),
                name: t.name.clone(),
                tbl_name: t.name.clone(),
                rootpage: t.root_pgno,
                sql: Some(t.raw_sql.clone()),
                ..Default::default()
            });
        }
        Ok(Some(crate::db_set::LoadRows {
            rows,
            stat,
            #[cfg(feature = "stat4")]
            stat4,
            raw,
            stat_raw,
        }))
    }

    /// `schemaIsValid()` for the error of the prepare in progress (prepare.c:818-820): the
    /// schemas are compared with the files once; true when one was reloaded (the statement is
    /// prepared again).
    fn c_schema_valid_check(&mut self) -> Result<bool> {
        self.c_schema_valid_checked = true;
        self.c_schema_cookie_changed = false;
        self.ensure_schemas_loaded_for_prepare(true)?;
        // prepare.c:556-558: "if( DbHasProperty(db, iDb, DB_SchemaLoaded) ) pParse->rc = SQLITE_SCHEMA":
        // only a loaded schema whose cookie differs is SQLITE_SCHEMA (the prepare is then made
        // again, prepare.c:860-875); an unloaded one is read by the next prepare, no retry
        Ok(self.c_schema_cookie_changed)
    }

    fn ensure_schemas_loaded_for_prepare(&mut self, force_recheck_open: bool) -> Result<bool> {
        self.with_all_btrees(|this| this.ensure_schemas_loaded_for_prepare_inner(force_recheck_open))
    }

    fn ensure_schemas_loaded_for_prepare_inner(&mut self, force_recheck_open: bool) -> Result<bool> {
        let mut any_changed = false;
        let slot_cnt = self.db_set.slot_count();
        // prepare.c:459–478: main first, attached databases in reverse order,
        // then TEMP. This also determines which schema error is reported first.
        for idx in std::iter::once(0).chain((1..slot_cnt).rev()) {
            let inst_id = self.db_set.slots()[idx].schema_instance_id;
            let already_loaded = self.db_set.slots()[idx].c_loaded && self.db_set.slots()[idx].schema.loaded;
            // prepare.c:325–330 -> callback.c:181–188: initializing main's
            // recorded encoding expires pending statements even if the encoding
            // stays UTF-8. Statements already running keep their current program.
            let sets_text_encoding = idx == 0 && !already_loaded && !self.db_set.c_encoding_fixed();
            let Some(tx_state) = self.db_set.slots()[idx]
                .btree
                .as_ref()
                .map(|b| b.transaction_state())
            else {
                continue;
            };
            if tx_state == TransactionState::Open && already_loaded && !force_recheck_open {
                continue;
            }
            if tx_state == TransactionState::Open {
                // (rows kept from the load's read transaction, prepare.c:360-417: the read is
                // done and its transaction is over; the catalog is built from those rows)
                let rows_kept = !force_recheck_open && self.db_set.slots()[idx].c_has_schema_rows();
                if !rows_kept {
                    let slot = &mut self.db_set.slots_mut()[idx];
                    let bt = slot.btree.as_mut().unwrap();
                    self.busy_policy.retry_btree(bt, |b| b.begin_read())?;
                }
                // (the load of C's schema reads the schema table in this transaction too,
                // prepare.c:360-417: one read transaction for the load)
                if !rows_kept
                    && self.db_set.c_rows_wanted(idx)
                    && let Ok(Some(rows)) = self.c_read_schema_rows(idx, false)
                {
                    self.db_set.slots_mut()[idx].c_store_schema_rows(rows);
                }
                let can_end = !rows_kept && !self.in_user_btree_tx
                    && self.activity.has_no_active_tx()
                    && !self.activity.has_active_tx_on_instance(inst_id);
                if sets_text_encoding { self.restore_main_schema_encoding(); }
                // prepare.c sqlite3InitOne(): main sets ENC(db) until it is fixed; any other
                // database (and main once DBFLAG_EncodingFixed is set) must use ENC(db)
                let enc_fixed = idx != 0 || self.db_set.c_encoding_fixed();
                let check = self.c_check_schema_load(idx);
                // (the rows of the one read of the load: the catalog is built from them, and the
                // generator takes them again, prepare.c:392)
                let pre = self.c_load_rows_of(idx);
                let in_vacuum = self.db_set.vacuum.is_some();
                let slot = &mut self.db_set.slots_mut()[idx];
                let slot_name = slot.name.clone();
                let bt = slot.btree.as_mut().unwrap();
                let prev_cookie = slot.schema.schema_cookie;
                let prev_loaded = slot.c_loaded && slot.schema.loaded;
                let load_res = match check {
                    Err(e) => Err(e),
                    Ok(()) => {
                        // vacuum.c:218 sets SQLITE_WriteSchema (not SQLITE_NoSchemaError) for
                        // nested VACUUM statements; c_check_schema_load above already validated
                        // the schema under C's exact flags.
                        let prev_ws = bt.writable_schema();
                        if in_vacuum {
                            bt.set_writable_schema(true);
                        }
                        let r = slot.schema.ensure_fresh_with_rows(bt, &slot_name, pre.as_ref());
                        if in_vacuum {
                            bt.set_writable_schema(prev_ws);
                        }
                        r
                    }
                };
                if let Some(rows) = pre {
                    if load_res.is_ok() { self.db_set.slots_mut()[idx].c_store_schema_rows(rows); }
                }
                let slot = &mut self.db_set.slots_mut()[idx];
                let c_loaded_before = slot.c_loaded;
                let bt = slot.btree.as_mut().unwrap();
                // (prepare.c:327-345: the check of the encoding is C's, in c_check_schema_load)
                if bt.pager().page_count() > 0 && !c_loaded_before && idx != 1 && !enc_fixed {
                    self.connection_encoding = bt.encoding();
                }
                let callback_ran = load_res.is_err() && crate::schema::init_callback_ran();
                let end_res = if can_end {
                    bt.end_read_if_unused()
                } else {
                    Ok(())
                };
                let reloaded = !prev_loaded
                    || prev_cookie != slot.schema.schema_cookie;
                // Another connection changed the schema: OP_Transaction / schemaIsValid find
                // the cookie changed and call sqlite3ResetOneSchema.
                let cookie_changed = prev_loaded && prev_cookie != slot.schema.schema_cookie;
                if cookie_changed { self.c_schema_cookie_changed = true; }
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
                if callback_ran {
                    self.db_set.c_set_encoding_fixed();
                }
                if load_res.is_err() {
                    // (prepare.c initone_error_out: a schema whose load failed stays unloaded)
                    self.db_set.slots_mut()[idx].c_clear_schema();
                }
                load_res?;
                end_res?;
                if cookie_changed {
                    self.db_set.c_vtab_schema_clear(idx);
                }
                if reloaded { any_changed = true; }
            } else {
                if sets_text_encoding { self.restore_main_schema_encoding(); }
                let check = self.c_check_schema_load(idx);
                // (the rows of the one read of the load: the catalog is built from them, and the
                // generator takes them again, prepare.c:392)
                let pre = self.c_load_rows_of(idx);
                let in_vacuum = self.db_set.vacuum.is_some();
                let slot = &mut self.db_set.slots_mut()[idx];
                let slot_name = slot.name.clone();
                let bt = slot.btree.as_mut().unwrap();
                let prev_cookie = slot.schema.schema_cookie;
                let prev_loaded = slot.c_loaded && slot.schema.loaded;
                let load_res = match check {
                    Err(e) => Err(e),
                    Ok(()) => {
                        // vacuum.c:218 sets SQLITE_WriteSchema (not SQLITE_NoSchemaError) for
                        // nested VACUUM statements; c_check_schema_load above already validated
                        // the schema under C's exact flags.
                        let prev_ws = bt.writable_schema();
                        if in_vacuum {
                            bt.set_writable_schema(true);
                        }
                        let r = slot.schema.ensure_fresh_with_rows(bt, &slot_name, pre.as_ref());
                        if in_vacuum {
                            bt.set_writable_schema(prev_ws);
                        }
                        r
                    }
                };
                if let Some(rows) = pre {
                    if load_res.is_ok() { self.db_set.slots_mut()[idx].c_store_schema_rows(rows); }
                }
                let slot = &mut self.db_set.slots_mut()[idx];
                let callback_ran = load_res.is_err() && crate::schema::init_callback_ran();
                // (sqlite3InitOne runs only when the schema is loaded afresh)
                let reloaded = !prev_loaded
                    || prev_cookie != slot.schema.schema_cookie;
                let enc_mismatch = reloaded && self.c_init_one_encoding_mismatch(idx);
                if callback_ran {
                    self.db_set.c_set_encoding_fixed();
                }
                if enc_mismatch {
                    // (initone_error_out: the schema is left unloaded)
                    self.db_set.slots_mut()[idx].replace_schema(Schema::default());
                    return Err(SqliteError::new(
                        ErrorCode::Error,
                        "attached databases must use the same text encoding as main database",
                    ));
                }
                if load_res.is_err() {
                    self.db_set.slots_mut()[idx].c_clear_schema();
                }
                load_res?;
                let slot = &mut self.db_set.slots_mut()[idx];
                let cookie_changed = prev_loaded && prev_cookie != slot.schema.schema_cookie;
                if cookie_changed { self.c_schema_cookie_changed = true; }
                if !prev_loaded
                    || prev_cookie != slot.schema.schema_cookie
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
        self.c_schema_read_err = None;
        self.c_prefetch_schema_rows();
        if let Some(e) = self.c_schema_read_err.take() {
            return Err(e);
        }
        Ok(any_changed)
    }

    /// The rows of the load of database `idx`'s schema that were read already: the ones
    /// [`Self::c_check_schema_load`] read just now, or the ones kept from an earlier read that
    /// nothing has changed since.
    fn c_load_rows_of(&mut self, idx: usize) -> Option<crate::db_set::LoadRows> {
        match self.c_checked_rows.take() {
            Some((i, rows)) if i == idx => Some(rows),
            other => {
                self.c_checked_rows = other;
                self.db_set.slots()[idx].c_take_schema_rows()
            }
        }
    }

    /// `sqlite3InitOne()` (prepare.c:392-420) for the load of C's schema of database `idx` that
    /// is due (`DB_SchemaLoaded` is not set, prepare.c:504-520): the rows of
    /// its schema table go through `sqlite3InitCallback()` with `InitData` set up as C does, and
    /// the first error is C's (`corruptSchema()`, "too many schema objects"). The b-tree is in a
    /// read transaction.
    fn c_check_schema_load(&mut self, idx: usize) -> Result<()> {
        let Some(slot) = self.db_set.slots().get(idx) else { return Ok(()) };
        let Some(bt) = slot.btree.as_ref() else { return Ok(()) };
        // (C loads its schema only while DB_SchemaLoaded is not set: the catalog the core
        // keeps may be read again for other reasons, C's schema is not)
        if slot.c_loaded {
            return Ok(());
        }
        // prepare.c:392-415: sqlite3InitOne() runs sqlite3_exec("SELECT*FROM sqlite_schema ..."),
        // which consumes one recursion level in sqlite3LockAndPrepare() (trunk 0fe0bc3).
        // If that exceeds SQLITE_LIMIT_RECURSION, sqlite3InitOne() returns SQLITE_ERROR without
        // marking the schema corrupt or loaded (sqllimits1-20.20..21).
        if self.db_set.recursion.enter_prepare().is_err() {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        }
        self.db_set.recursion.leave_prepare();
        let mx_page = bt.pager().page_count();
        let kept = self.db_set.slots()[idx].c_take_schema_rows();
        let Some(rows) = (match kept { Some(r) => Some(r), None => self.c_read_schema_rows(idx, false)? }) else { return Ok(()) };
        // (the load also loads the schemas of the other databases that are not: prepare.c:472-495)
        self.c_read_pending_schema_rows()?;
        // (prepare.c:104: the callback sets DBFLAG_EncodingFixed on entry, whatever becomes of the row)
        crate::schema::set_init_callback_ran(!rows.rows.is_empty());
        // (the rows of this read are the load's: the generator takes them instead of reading again)
        let check_rows = rows.rows.clone();
        self.c_checked_rows = Some((idx, rows));
        match cgen::run_init_check(&cgen::DbState::of_inner(self), &self.functions, &self.collations, idx, check_rows, 0, mx_page) {
            None => Ok(()),
            Some((rc, msg)) => {
                let msg = msg.unwrap_or_else(|| ErrorCode::from_raw_primary(rc).as_str().to_owned());
                Err(SqliteError::with_extended(rc, msg))
            }
        }
    }

    /// The prepares that only see the connection (`&ConnectionInner`) cannot read the schema
    /// table themselves: the rows a load of C's schema will read (prepare.c:392) are read here
    /// for the databases whose kept schema objects the next prepare cannot use.
    pub(crate) fn c_prefetch_schema_rows(&mut self) {
        for idx in 0..self.db_set.slot_count() {
            if !self.db_set.c_rows_wanted(idx) {
                // (rows read for a load that did not happen are not C's load: a module's connect
                // inside the prepare in progress may still load the schema it sees from them, so
                // they are kept until that prepare ends)
                self.db_set.slots()[idx].c_schema_rows_used.store(true, std::sync::atomic::Ordering::Relaxed);
                continue;
            }
            // (the rows are read once per load: prepare.c:392 runs its SELECT once)
            if self.db_set.slots()[idx].c_has_schema_rows() {
                continue;
            }
            match self.c_read_schema_rows(idx, false) {
                Ok(Some(rows)) => {
                    if let Some(slot) = self.db_set.slots_mut().get_mut(idx) {
                        slot.c_store_schema_rows(rows);
                    }
                }
                Ok(None) => {}
                // (the error of prepare.c:362 reaches the statement that needs the schema)
                Err(e) => {
                    self.c_schema_read_err.get_or_insert(e);
                }
            }
        }
    }

    /// `sqlite3ReadSchema()` of a statement that a running statement prepares on this connection
    /// (`sqlite3_exec()`/`sqlite3_prepare()` of OP_SqlExec, alter.c's checkTypeFunc, the
    /// statements of a module or of VACUUM): a schema that is not loaded (reset by an earlier
    /// statement, or attached since) is read here, where the connection can be lent to the
    /// load (prepare.c:392-404), not by the prepare that only sees it.
    pub(crate) fn c_read_pending_schema_rows(&mut self) -> Result<()> {
        self.c_schema_read_err = None;
        self.c_prefetch_schema_rows();
        match self.c_schema_read_err.take() {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// Returns whether a newly opened TEMP Btree had an old schema cookie in memory.
    fn refresh_open_tx_schemas(&mut self) -> Result<bool> {
        let mut any_changed = false;
        let mut temp_cookie_changed = false;
        // The same sqlite3Init order applies when transactions are already open.
        let slot_cnt = self.db_set.slot_count();
        for idx in std::iter::once(0).chain((1..slot_cnt).rev()) {
            // prepare.c sqlite3InitOne(): main sets ENC(db) until it is fixed; any other
            // database (and main once DBFLAG_EncodingFixed is set) must use ENC(db)
            let enc_fixed = idx != 0 || self.db_set.c_encoding_fixed();
            let slot = &mut self.db_set.slots_mut()[idx];
            let Some(ref mut bt) = slot.btree else {
                continue;
            };
            if !bt.holds_mutex() || bt.transaction_state() == TransactionState::Open {
                continue;
            }
            // A write lock on an empty database allocates page 1 before OP_Transaction
            // reads the schema cookie. A new TEMP Btree may have replaced one whose
            // cookie survived sqlite3SchemaClear.
            let cur_cookie = bt.pager().header().schema_cookie;
            if slot.schema.loaded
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
                || slot.schema.schema_cookie != cur_cookie
            {
                let cookie_changed = slot.schema.loaded && slot.schema.schema_cookie != cur_cookie;
                slot.schema.ensure_fresh_in_tx_for_schema(bt, &slot.name)?;
                if has_pages && idx != DatabaseId::TEMP.index() {
                    if !enc_fixed {
                        self.connection_encoding = bt.encoding();
                    } else if bt.encoding() != self.connection_encoding {
                        // (initone_error_out: the schema is left unloaded)
                        slot.replace_schema(Schema::default());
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
                    // (sqlite3ResetOneSchema, as in refresh_schemas: vdbe.c OP_Transaction 4386
                    // expires the statements that use the database, build.c:661)
                    self.db_set.c_vtab_schema_clear(idx);
                    // (DB_ResetWanted: expired by the statement that found it, build.c:650)
                    self.db_set.c_note_reset_wanted(idx);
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
        let mut busy = crate::busy::CheckpointBusy::new();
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
            // sqlite3BtreeCheckpoint(): "if( pBt->inTransaction!=TRANS_NONE ) rc = SQLITE_LOCKED"
            // for this database's b-tree only
            let active_on_slot = self.activity.has_active_tx_on_instance(inst_id);
            let slot = self.db_set.slot_mut(db_id).unwrap();
            let bt = slot.btree.as_mut().unwrap();
            if bt.transaction_state() != TransactionState::Open || active_on_slot {
                return Err(SqliteError::new(
                    ErrorCode::Locked,
                    "database table is locked",
                ));
            }
            // sqlite3PagerCheckpoint: "if( pPager->pWal==0 && pPager->journalMode==
            // PAGER_JOURNALMODE_WAL )" reads the schema to open the WAL; a connection that has
            // not read the database yet is not in WAL mode as far as its pager knows
            if bt.pager().db_kind() == DatabaseKind::NamedDisk
                && bt.pager().is_header_loaded()
                && bt.pager().journal_mode() == JournalMode::Wal
                && bt.pager().wal().is_none()
            {
                self.busy_policy.retry_btree(bt, |b| b.begin_read())?;
                bt.end_read_if_unused()?;
            }
            if bt.pager().wal().is_none() {
                continue;
            }
            let r = self.busy_policy.checkpoint_btree(bt, mode, &mut busy, None)?;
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
        result.and(cleanup)
    }

    fn finish_activity(
        &mut self,
        hid: HandleId,
        outcome: ActivityFinish,
        shared: &ConnectionShared,
    ) -> Result<()> {
        let _removed = self.activity.remove(hid);
        // (the read transactions the statement's program began itself are ended as those its
        // step began: `vdbe_host::step` recorded them in the statement's activity)
        let outcome = match (outcome, _removed.as_ref()) {
            (ActivityFinish::ReadDone { mut read_instances }, Some(lease)) => {
                read_instances.merge_slice(&lease.read_instances);
                ActivityFinish::ReadDone { read_instances }
            }
            (ActivityFinish::ReadAborted { mut read_instances }, Some(lease)) => {
                read_instances.merge_slice(&lease.read_instances);
                ActivityFinish::ReadAborted { read_instances }
            }
            (outcome, _) => outcome,
        };
        let summary = self.activity.summary_excluding(hid, &self.db_set);
        if summary.other_active == 0 {
            // `sqlite3VdbeHalt` → `closeAllCursors`: the cursors of the statement give their
            // pages back before its transaction (if it owns one) ends.
            for slot in self.db_set.slots_mut() {
                if let Some(ref mut bt) = slot.btree
                    && bt.holds_mutex()
                {
                    bt.statement_end();
                }
            }
            // sqlite3VdbeHalt (vdbeaux.c:3604): "if( db->bPendingSchemaReset && db->nVdbeActive==0 )
            // sqlite3ResetOneSchema(db, -1, 0)": a reset an earlier statement left wanted because
            // a running statement used the database (build.c:651-668) is retried when the last
            // running statement halts; no statement is excepted (pSafe==0)
            self.db_set.c_expire_reset_wanted(0);
        }

        if let Some(sim_err) = self.take_simulated_cleanup_error() {
            return Err(sim_err);
        }

        match outcome {
            ActivityFinish::NoLock => {
                self.finish_deferred_fk_reader(_removed.is_some_and(|l| l.is_reader), summary);
                Ok(())
            }
            ActivityFinish::PendingCommitAborted | ActivityFinish::ExplainHalted => Ok(()),

            ActivityFinish::ReadDone { read_instances }
            | ActivityFinish::ReadAborted { read_instances } => {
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
                                return Err(e);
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
                        let need_all = self.db_set.slots().iter().any(|s| {
                            s.btree.as_ref().is_some_and(|bt| !bt.holds_mutex())
                        });
                        if need_all {
                            self.with_all_btrees(|this| {
                                for slot in this.db_set.slots_mut() {
                                    if let Some(ref mut bt) = slot.btree
                                        && bt.transaction_state() == TransactionState::Read
                                    {
                                        bt.end_read_if_unused()?;
                                    }
                                }
                                Result::Ok(())
                            })?;
                        } else {
                            for slot in self.db_set.slots_mut() {
                                if let Some(ref mut bt) = slot.btree
                                    && bt.holds_mutex()
                                    && bt.transaction_state() == TransactionState::Read
                                    && let Err(e) = bt.end_read_if_unused()
                                {
                                    return Err(e);
                                }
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
                                return Err(e);
                            }
                        }
                        if self.db_set.vtab_registry().has_any_in_tx()
                            && let Err(e) = self.with_default_exec_ctx(shared, summary, |ctx| {
                                crate::vtab::vtab_release_all(ctx, sp_slot)
                            })
                        {
                            return Err(e);
                        }
                    }
                    if summary.other_writers == 0 && summary.other_readers == 0 {
                        for slot in self.db_set.slots_mut() {
                            if let Some(ref mut bt) = slot.btree
                                && bt.holds_mutex()
                                && bt.transaction_state() == TransactionState::Write
                                && let Err(e) = bt.spill_if_over_cache_size()
                            {
                                return Err(e);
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
                                return Err(e);
                            }
                        }
                        if self.db_set.vtab_registry().has_any_in_tx()
                            && let Err(e) = self.with_default_exec_ctx(shared, summary, |ctx| {
                                crate::vtab::vtab_release_all(ctx, sp_slot)
                            })
                        {
                            return Err(e);
                        }
                    }
                    if let Some(n) = pending_changes {
                        self.set_halt_changes(n);
                    }
                    self.publish(shared);
                    return Ok(());
                }

                // Autocommit write completion with no other active writers: run 6-step 2PC coordinator!
                // (vdbeaux.c:3563-3565: the statement is counted in nVdbeActive/nVdbeWrite until
                // sqlite3VdbeHalt is done, so the hooks and xSync/xCommit see it running)
                if let Some(lease) = &_removed {
                    self.activity.leases.push((hid, lease.clone()));
                }
                let mut expire_self_unused = false;
                let mut stmt_tx_unused = StmtTxTracker::default();
                let commit_res = {
                    let (c_strict, c_legacy, c_xprofile) = (self.strict_subtype, self.trace_legacy, self.trace_xprofile);
                    let mut ctx = ExecContext {
                        inner: &mut *self,
                        shared,
                        uri_enabled: shared.open_options.uri,
                        is_connection_readonly: shared.is_readonly,
                        prepared_functions: None,
                        strict_subtype: c_strict,
                        activity: summary,
                        stmt_tx: &mut stmt_tx_unused,
                        expire_self_only: &mut expire_self_unused,
                        trace_legacy: c_legacy,
                        trace_xprofile: c_xprofile,
                    };
                    // vdbeaux.c `sqlite3VdbeHalt`: the statement commits (xSync of the virtual
                    // tables may step nested statements) and only then stores its own row count
                    // with `sqlite3VdbeSetChanges` — a DML statement's `changes()` is its own.
                    let dml_changes = (abort_snapshot.is_dml && pending_changes.is_none())
                        .then_some(ctx.inner.runtime.last_changes);
                    match commit_all_databases(&mut ctx) {
                        Ok(()) => {
                            if let Some(n) = dml_changes {
                                ctx.inner.runtime.last_changes = n;
                            }
                            Ok(())
                        }
                        Err((cm_err, disp)) => {
                            // The statements `xSync` stepped stay counted; what is taken
                            // back below is the failed statement's own row count.
                            if let Some(n) = dml_changes {
                                ctx.inner.runtime.last_changes = n;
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

                self.activity.remove(hid);
                if let Err((cm_err, rb_res)) = commit_res {
                    // sqlite3VdbeHalt: `p->rc = rc` is the commit's error; the result of
                    // sqlite3RollbackAll() is not looked at (vdbeaux.c:3508-3513).
                    let _ = rb_res;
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
                Ok(())
            }
        }
    }

    /// Invokes `xDisconnect` (`disconnect_ctx`) on retired virtual tables with a live host
    /// context so `xDisconnect` may execute recursive SQL (main.c:1257-1260, vtab.c:278-293;
    /// trunk d574594).
    pub(crate) fn disconnect_vtab_entries(
        &mut self,
        shared: &ConnectionShared,
        entries: Vec<crate::vtab::ConnectedVTabEntry>,
    ) {
        for mut entry in entries {
            let db_name = entry.db_name.clone();
            let table_name = entry.table_name.clone();
            if let crate::vtab::VTabInstanceState::Available(ref mut vt) = entry.state {
                self.with_default_exec_ctx(shared, ActivitySummary::default(), |ctx| {
                    let mut host_ctx = crate::vtab::CoreVTabHostContext::new(ctx, &db_name, &table_name);
                    let _ = crate::vtab::catch_callback_panic("vtab xDisconnect", || {
                        vt.disconnect_ctx(&mut host_ctx)
                    });
                });
            }
        }
    }

    /// `sqlite3VtabUnlockList` (prepare.c:812, build.c:696; trunk d574594/416d42e):
    /// unlocks pending retired vtabs and runs `xDisconnect` with host context until drained.
    pub(crate) fn unlock_and_reap_vtabs(&mut self, shared: &ConnectionShared) {
        loop {
            let entries = self.db_set.vtab_registry_mut().take_unlocked_for_disconnect();
            if entries.is_empty() {
                break;
            }
            self.disconnect_vtab_entries(shared, entries);
        }
    }

    /// `disconnectAllVtab(db)` (main.c:1243-1272; trunk d574594):
    /// retires all non-eponymous vtabs first, runs their `xDisconnect` callbacks (which may
    /// execute SQL using eponymous tables or changing the schema), then disconnects eponymous
    /// virtual tables.
    pub(crate) fn disconnect_all_vtabs(&mut self, shared: &ConnectionShared) {
        loop {
            self.db_set.vtab_registry_mut().retire_all_non_eponymous_for_close();
            let entries = self.db_set.vtab_registry_mut().take_unlocked_for_disconnect();
            if entries.is_empty() {
                break;
            }
            self.disconnect_vtab_entries(shared, entries);
        }
        let epo = self.db_set.vtab_registry_mut().take_all_eponymous_for_close();
        self.disconnect_vtab_entries(shared, epo);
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
        self.with_all_btrees(|this| this.abort_read_io_error_inner(hid, err, shared))
    }

    fn abort_read_io_error_inner(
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
        // (sqlite3RollbackAll() returns nothing: a failed rollback leaves the pager's error state)
        let _ = self.with_default_exec_ctx(shared, summary, |ctx| rollback_all_databases(ctx, true));
        self.db_set.set_c_pragma_flags_at_prepare(0, sqliters_codegen::consts::SQLITE_DeferFKs);
        self.deferred_fk_suspects.clear();
        // main.c:1556 calls the hook before VdbeHalt enables autocommit.
        let hook_error = if had_tx { self.call_rollback_hook(Some(shared)).err() } else { None };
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
        self.with_all_btrees(|this| this.abort_write_statement_guarded(hid, err, snap, shared))
    }

    fn abort_write_statement_guarded(
        &mut self,
        hid: HandleId,
        err: &SqliteError,
        mut snap: WriteAbortSnapshot,
        shared: &ConnectionShared,
    ) -> SqliteError {
        // vdbe.c:4392-4395 (OP_Transaction, "database schema has changed"): "Set changeCntOn to 0 to
        // prevent the value returned by sqlite3_changes() from being modified in this case"; the
        // statement did nothing, so its Halt (vdbeaux.c:3566-3573) leaves db->nChange as it was
        if err.code == ErrorCode::Schema {
            snap.is_dml = false;
        }
        let e = self.abort_write_statement_inner(hid, err, snap, shared);
        // vdbe.c:9656 `resetSchemaOnFault`: the schema `sqlite3ResetOneSchema()` cleared while the
        // statement failed (an OP_Destroy moved a root page) is read again, now that the
        // statement's rollback has restored the file.
        for slot in self.db_set.slots_mut() {
            if std::mem::take(&mut slot.reset_on_fault) && slot.btree.is_some() {
                // (sqlite3ResetOneSchema cleared it; the next prepare reads it)
                slot.replace_schema(Schema::default());
                self.schema_generation += 1;
                self.v1_expire_generation += 1;
            }
        }
        e
    }

    /// `sqlite3RollbackAll(db, SQLITE_ABORT_ROLLBACK); sqlite3CloseSavepoints(db);
    /// db->autoCommit = 1;` of `sqlite3VdbeHalt` (vdbeaux.c:3425-3430, 3470-3546): the whole
    /// transaction ends. `forced`: the statement's own rollback failed (vdbeaux.c:3535-3546).
    fn abort_roll_back_all(
        &mut self,
        err: &SqliteError,
        snap: &WriteAbortSnapshot,
        summary: ActivitySummary,
        shared: &ConnectionShared,
        forced: bool,
        halting: &Option<(HandleId, ActiveLease)>,
    ) -> SqliteError {
        let was_autocommit = self.is_autocommit();
        // sqlite3VdbeHalt(): a special error (IOERR, INTERRUPT; NOMEM / FULL without a
        // statement journal) and OE_Rollback inside a transaction call
        // sqlite3RollbackAll(db, SQLITE_ABORT_ROLLBACK); in autocommit mode, with this
        // statement the only writer, the transaction ends with
        // sqlite3RollbackAll(db, SQLITE_OK).
        let special = forced || matches!(
            err.code,
            ErrorCode::IoErr | ErrorCode::Interrupt | ErrorCode::NoMem | ErrorCode::Full | ErrorCode::TooBig
        );
        let trip_code = if !special && was_autocommit && summary.other_writers == 0 {
            0
        } else {
            extended::SQLITE_ABORT_ROLLBACK
        };
        let schema_changed =
            self.schema_changed_in_tx || self.schema_generation != snap.schema_gen_before;
        let mut expire_self_unused = false;
        let mut stmt_tx_unused = StmtTxTracker::default();
        let rb_res = {
            let (c_strict, c_legacy, c_xprofile) = (self.strict_subtype, self.trace_legacy, self.trace_xprofile);
            let mut ctx = ExecContext {
                inner: &mut *self,
                shared,
                uri_enabled: shared.open_options.uri,
                is_connection_readonly: shared.is_readonly,
                prepared_functions: None,
                strict_subtype: c_strict,
                activity: summary,
                stmt_tx: &mut stmt_tx_unused,
                expire_self_only: &mut expire_self_unused,
                trace_legacy: c_legacy,
                trace_xprofile: c_xprofile,
            };
            crate::txn::rollback_all_databases_trip(&mut ctx, false, trip_code)
        };
        // vdbeaux.c sqlite3VdbeHalt -> sqlite3RollbackAll(), which returns nothing: a
        // rollback that fails leaves the pager in its error state, which the next
        // unlock clears; the connection itself goes on
        let _ = rb_res;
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
            // main.c:1548-1550 sqlite3RollbackAll: "if( schemaChange ){
            // sqlite3ExpirePreparedStatements(db, 0); sqlite3ResetAllSchemasOfConnection(db); }";
            // c_reset_all_schemas() also retires virtual tables with unlock_pending=true (build.c:696,
            // trunk 416d42e) so xDisconnect runs at the next prepare when nVdbeActive==0.
            self.db_set.c_reset_all_schemas();
            self.restore_schemas_snapshot(&snap.schemas_before);
            self.db_set.rebind_all_collations(&self.collations);
            let _ = self.db_set.reconcile_temp_triggers();
            self.schema_generation += 1;
            self.v1_expire_generation += 1;
        } else if self.db_set.recursion.n_vdbe_exec() > 0 {
            // main.c:1555 (trunk ddce6cc): an outer statement is still inside sqlite3VdbeExec();
            // expire running writers so they fail with SQLITE_ABORT_ROLLBACK at OP_OpenRead/Write.
            self.db_set.c_expire_running_writers();
        }
        self.publish(shared);
        if let Err(hk_err) = self.call_rollback_hook_halting(shared, halting) {
            return hk_err;
        }
        err.clone()
    }

    fn abort_write_statement_inner(
        &mut self,
        hid: HandleId,
        err: &SqliteError,
        snap: WriteAbortSnapshot,
        shared: &ConnectionShared,
    ) -> SqliteError {
        let halting = self.activity.remove(hid).map(|lease| (hid, lease));
        if self.activity.leases.is_empty() {
            shared.interrupt_flag.store(false, Ordering::SeqCst);
            shared.malloc_failed.store(false, Ordering::SeqCst);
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
            // sqlite3VdbeHalt (vdbeaux.c:3604): "if( db->bPendingSchemaReset && db->nVdbeActive==0 )
            // sqlite3ResetOneSchema(db, -1, 0)": a reset an earlier statement left wanted because
            // a running statement used the database (build.c:651-668) is retried when the last
            // running statement halts; no statement is excepted (pSafe==0)
            self.db_set.c_expire_reset_wanted(0);
        }

        if let Some(sim_err) = self.take_simulated_cleanup_error() {
            return sim_err;
        }

        // vdbeaux.c `sqlite3VdbeHalt` (trunk a82bb00), "special errors": SQLITE_IOERR and
        // SQLITE_INTERRUPT of a write statement roll the whole transaction back; SQLITE_NOMEM,
        // SQLITE_FULL, SQLITE_TOOBIG (trunk 6eaef90), and SQLITE_CORRUPT other than
        // SQLITE_CORRUPT_VTAB (trunk a82bb00) roll back the statement when it has a statement
        // journal (`p->usesStmtJournal`), else the whole transaction. Every other error keeps its
        // action (ABORT unless a constraint or RAISE said FAIL / ROLLBACK); an ABORT without a
        // statement journal rolls nothing back.
        let has_stmt_journal = snap.stmt_sp_slot.is_some_and(|sp| sp != ELIDED_STMT_SP)
            && (!self.is_autocommit() || summary.other_writers > 0);
        let effective_effect = match err.code {
            ErrorCode::IoErr | ErrorCode::Interrupt => ConflictResolutionEffect::Rollback,
            ErrorCode::NoMem | ErrorCode::Full | ErrorCode::TooBig => {
                if has_stmt_journal {
                    ConflictResolutionEffect::Abort
                } else {
                    ConflictResolutionEffect::Rollback
                }
            }
            ErrorCode::Corrupt if err.extended_code != extended::SQLITE_CORRUPT_VTAB => {
                if has_stmt_journal {
                    ConflictResolutionEffect::Abort
                } else {
                    ConflictResolutionEffect::Rollback
                }
            }
            _ => err.conflict_effect,
        };
        // vdbeaux.c:3542 (trunk ddce6cc): while a virtual table xSync, xCommit, or xRollback
        // method is ending the transaction, downgrade OR ROLLBACK to statement-only rollback.
        let effective_effect = if self.db_set.vtab_in_sync()
            && matches!(effective_effect, ConflictResolutionEffect::Rollback)
        {
            ConflictResolutionEffect::Abort
        } else {
            effective_effect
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
                self.abort_roll_back_all(err, &snap, summary, shared, false, &halting)
            }

            ConflictResolutionEffect::Fail => {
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
                                // vdbeaux.c:3535-3546, as for the ABORT case
                                let e = if err.code == ErrorCode::Constraint { sp_err } else { err.clone() };
                                return self.abort_roll_back_all(&e, &snap, summary, shared, true, &halting);
                            }
                        }
                        if self.db_set.vtab_registry().has_any_in_tx()
                            && let Err(sp_err) =
                                self.with_default_exec_ctx(shared, summary, |ctx| {
                                    crate::vtab::vtab_release_all(ctx, sp_slot)
                                })
                        {
                            return sp_err;
                        }
                    }
                    if summary.other_writers == 0 && summary.other_readers == 0 {
                        for slot in self.db_set.slots_mut() {
                            if let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Write
                                && let Err(sp_err) = bt.spill_if_over_cache_size()
                            {
                                return sp_err;
                            }
                        }
                    }
                } else if self.db_set.any_in_transaction() {
                    let mut expire_self_unused = false;
                    let mut stmt_tx_unused = StmtTxTracker::default();
                    let commit_res = {
                        let (c_strict, c_legacy, c_xprofile) = (self.strict_subtype, self.trace_legacy, self.trace_xprofile);
                        let mut ctx = ExecContext {
                            inner: &mut *self,
                            shared,
                            uri_enabled: shared.open_options.uri,
                            is_connection_readonly: shared.is_readonly,
                            prepared_functions: None,
                            strict_subtype: c_strict,
                            activity: summary,
                            stmt_tx: &mut stmt_tx_unused,
                            expire_self_only: &mut expire_self_unused,
                            trace_legacy: c_legacy,
                            trace_xprofile: c_xprofile,
                        };
                        let dml_changes = snap.is_dml.then_some(ctx.inner.runtime.last_changes);
                        match commit_all_databases(&mut ctx) {
                            Ok(()) => {
                                if let Some(n) = dml_changes {
                                    ctx.inner.runtime.last_changes = n;
                                }
                                Ok(())
                            }
                            Err((cm_err, disp)) => {
                                if let Some(n) = dml_changes {
                                    ctx.inner.runtime.last_changes = n;
                                }
                                let rb_res = if disp == CommitFailureDisposition::LeaveOpen {
                                    // vdbeCommit() failed: "sqlite3RollbackAll(db, SQLITE_OK)"
                                    crate::txn::rollback_all_databases_trip(&mut ctx, false, 0)
                                } else {
                                    Ok(())
                                };
                                Err((cm_err, rb_res))
                            }
                        }
                    };
                    if let Err((cm_err, rb_res)) = commit_res {
                        if rb_res.is_err() {
                            // sqlite3VdbeHalt: `p->rc = rc` is the commit's error;
                            // sqlite3RollbackAll() returns nothing (vdbeaux.c:2640-2650).
                            let root_err = cm_err;
                            self.deferred_fk_suspects.clear();
                            self.schema_changed_in_tx = false;
                            self.publish(shared);
                            return root_err;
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
                }
                self.publish(shared);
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
                    self.deferred_fk_suspects = snap.fk_before.clone();
                }

                if let Some(sp_slot) = snap.stmt_sp_slot {
                    // Inside `BEGIN` / `SAVEPOINT` (or concurrent writer): roll back ONLY this
                    // statement's subsavepoint on databases written by this statement!
                    let mut close_fail: Option<SqliteError> = None;
                    for &inst in &snap.touched_write_instances {
                        if let Some(slot) = self.db_set.slot_by_instance_mut(inst)
                            && let Some(ref mut bt) = slot.btree
                        {
                            // vdbeaux.c:3328-3352 (`sqlite3VdbeCloseStatement`), btree.c:4678:
                            // statement rollback saves cursors via sqlite3BtreeSavepoint; only a
                            // schema change trips all cursors with SQLITE_ABORT_ROLLBACK.
                            if stmt_changed_schema {
                                let _ = bt.trip_cursors(
                                    extended::SQLITE_ABORT_ROLLBACK,
                                    false,
                                );
                            }
                            if sp_slot != ELIDED_STMT_SP
                                && bt.transaction_state() == TransactionState::Write
                            {
                                if let Err(rb_err) = bt
                                    .rollback_to_subsavepoint(sp_slot)
                                    .and_then(|()| bt.pager_mut().release_subsavepoint(sp_slot))
                                {
                                    close_fail = Some(rb_err);
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(close_err) = close_fail {
                        // vdbeaux.c:3535-3546: "rc = sqlite3VdbeCloseStatementIfNeeded(p,
                        // eStatementOp); if( rc ){ if( p->rc==SQLITE_OK || (p->rc&0xff)==
                        // SQLITE_CONSTRAINT ){ p->rc = rc; } sqlite3RollbackAll(db,
                        // SQLITE_ABORT_ROLLBACK); sqlite3CloseSavepoints(db); db->autoCommit = 1;"
                        let e = if err.code == ErrorCode::Constraint { close_err } else { err.clone() };
                        return self.abort_roll_back_all(&e, &snap, summary, shared, true, &halting);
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
                    // sqlite3RollbackAll: "if( sqlite3BtreeTxnState(p)==SQLITE_TXN_WRITE ) inTrans = 1;"
                    let mut in_trans = false;
                    for &inst in &snap.touched_write_instances {
                        if let Some(db_id) = self.db_set.find_db_id_by_instance(inst) {
                            let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
                            let retain_read =
                                ((summary.other_read_db_mask & bit) != 0) && write_only;
                            if let Some(slot) = self.db_set.slot_mut(db_id)
                                && let Some(ref mut bt) = slot.btree
                                && bt.transaction_state() == TransactionState::Write
                            {
                                in_trans = true;
                                // autocommit, the only writer: "sqlite3RollbackAll(db, SQLITE_OK)"
                                // (sqlite3RollbackAll() returns nothing: the statement's own error
                                // stays the result, vdbeaux.c:3508)
                                let _ = bt.rollback_with_trip(0, write_only, retain_read);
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
                                return end_err;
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
                    if in_trans {
                        // main.c:1560-1562: "if( db->xRollbackCallback && (inTrans || !db->autoCommit) )"
                        // at the end of sqlite3RollbackAll(db, SQLITE_OK) (vdbeaux.c:3508)
                        self.publish(shared);
                        if let Err(hk_err) = self.call_rollback_hook_halting(shared, &halting) {
                            return hk_err;
                        }
                    }
                }
                if std::mem::take(&mut self.db_set.c_schema_load_failed) {
                    // (see `DatabaseSet::c_schema_load_failed`): every schema is read again
                    // by the next statement.
                    for slot in self.db_set.slots_mut() {
                        if slot.btree.is_some() {
                            slot.replace_schema(Schema::default());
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
        read_instances: SmallInstVec,
    ) -> ActivityFinish {
        if no_lock {
            debug_assert!(read_instances.is_empty());
            ActivityFinish::NoLock
        } else if aborted {
            ActivityFinish::ReadAborted { read_instances }
        } else {
            ActivityFinish::ReadDone { read_instances }
        }
    }

    fn finish_running_exec(
        &mut self,
        hid: HandleId,
        running: RunningExec,
        shared: &ConnectionShared,
    ) -> Result<()> {
        match running {
            RunningExec::Machine {
                mut vm,
                no_lock,
                read_instances,
                ..
            } => {
                vdbe_host::halt(self, &mut vm);
                self.finish_activity(
                    hid,
                    Self::machine_activity_finish(no_lock, false, read_instances),
                    shared,
                )
            }
            RunningExec::MaterializedRead { read_instances, .. } => self.finish_activity(
                hid,
                ActivityFinish::ReadDone { read_instances },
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
                    self.remove_live_stmt(handle_id);
                    #[cfg(feature = "stmt-scanstatus")]
                    shared
                        .live_scan_programs
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .remove(&handle_id.0);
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
                            Some((inst, parked)) => {
                                if let Some(slot) = self.db_set.slot_by_instance_mut(inst)
                                    && let Some(ref mut bt) = slot.btree
                                {
                                    bt.bc_close_parked(parked);
                                }
                                SmallInstVec::single(inst)
                            }
                            None => SmallInstVec::single(main_inst),
                        };
                        let _ = self.finish_activity(
                            handle_id,
                            ActivityFinish::ReadDone {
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

/// The outputs of [`Connection::table_column_metadata`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnMetadata {
    pub data_type: Option<String>,
    pub collation: String,
    pub not_null: bool,
    pub primary_key: bool,
    pub autoincrement: bool,
}

/// `sqlite3_table_column_metadata()` (main.c:4086): the schema lookup is the generator's
/// ([`sqliters_codegen::mainapi`]); `inner`'s schemas are read first if need be.
pub(crate) fn table_column_metadata_in(
    inner: &mut ConnectionInner,
    db_name: Option<&str>,
    table: &str,
    column: Option<&str>,
) -> Result<ColumnMetadata> {
    use sqliters_codegen::mainapi::{TableColumnMetadataError, sqlite3_table_column_metadata};
    let length_limit = inner.runtime.effective_length_limit();
    match crate::cgen::c_generator_scope(inner, |db| sqlite3_table_column_metadata(db, db_name, table, column)) {
        Ok(m) => Ok(ColumnMetadata {
            data_type: m.data_type,
            collation: m.coll_seq,
            not_null: m.not_null,
            primary_key: m.primary_key,
            autoincrement: m.autoinc,
        }),
        Err(TableColumnMetadataError::Init(msg)) => Err(SqliteError::new(ErrorCode::Error, msg)),
        // main.c:4187: sqlite3MPrintf(db, "no such table column: %s.%s", ...) is bounded by
        // aLimit[SQLITE_LIMIT_LENGTH]; TOOBIG leaves zErrMsg NULL and sqlite3ErrorWithMsg(db, rc, 0)
        // then reports sqlite3ErrStr(rc).
        Err(TableColumnMetadataError::NoSuchTableColumn) => Err(SqliteError::new(
            ErrorCode::Error,
            sqliters_vdbe::printf::db_message(
                b"no such table column: %s.%s",
                &sqliters_vdbe::pf![table, column.unwrap_or("(null)")],
                length_limit,
                ErrorCode::Error,
            ),
        )),
    }
}

/// SQLite database connection facade (`sqlite3*` in `sqlite.h.in`).
///
/// Wraps a thread-safe `Arc<ConnectionShared>` (`Connection: Send + Sync`) while [`Statement`]s
/// borrow no `'conn` lifetime and coordinate access through the connection entry gate.
pub struct Connection {
    shared: Arc<ConnectionShared>,
}

impl Connection {
    /// The identity of this connection (`sqliters_types::LentSql::connection_id`).
    pub fn connection_id(&self) -> u64 {
        self.shared.conn_id
    }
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
        crate::uri::uri_selected_vfs_name(uri)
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

    /// `isThreadsafe` recorded when the connection was opened ([`ThreadingMode::is_threadsafe`]).
    pub fn is_threadsafe(&self) -> bool {
        self.shared.is_threadsafe.load(Ordering::Relaxed)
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
        #[cfg(feature = "api-armor")]
        {
            // main.c:3402 (`SQLITE_ENABLE_API_ARMOR`): exactly one of READONLY / READWRITE
            // must be set; READONLY cannot be combined with CREATE.
            let ro = flags.contains(OpenFlags::READONLY);
            let rw = flags.contains(OpenFlags::READWRITE);
            let cr = flags.contains(OpenFlags::CREATE);
            if ro == rw || (ro && cr) {
                return Err(SqliteError::new(
                    ErrorCode::Misuse,
                    "bad parameter or other API misuse",
                ));
            }
        }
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
        let conn = Self::open_with_options_impl(path.as_ref(), flags, options)?;
        conn.shared
            .is_threadsafe
            .store(ThreadingMode::is_threadsafe(flags), Ordering::Relaxed);
        Ok(conn)
    }

    fn open_with_options_impl(
        p: &Path,
        flags: OpenFlags,
        options: ConnectionOpenOptions,
    ) -> Result<Self> {
        #[cfg(feature = "kvvfs")]
        let (p, flags) = match p.to_str() {
            // main.c:3621-3632 (`SQLITE_OS_KV_OPTIONAL`): magic filenames ":localStorage:" and ":sessionStorage:".
            Some(":localStorage:") => (Path::new("file:local?vfs=kvvfs"), flags | OpenFlags::URI),
            Some(":sessionStorage:") => (Path::new("file:session?vfs=kvvfs"), flags | OpenFlags::URI),
            _ => (p, flags),
        };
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
                // btree.c:2640-2650: a URI memory database is sharable by name
                let mem_flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY;
                let btree = if !parsed.path.is_empty()
                    && share_requested(apply_shared_cache_default(flags).0, parsed.cache_shared)
                {
                    Btree::open_memory_sharing(
                        mem_vfs,
                        &parsed.path,
                        Path::new(":memory:"),
                        mem_flags,
                        pager_opts,
                        |_| false,
                    )?
                } else {
                    Btree::open_with_options(mem_vfs, Some(Path::new(":memory:")), mem_flags, pager_opts)?
                };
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
            let share = !parsed.sqlite_memdb
                && share_requested(apply_shared_cache_default(flags).0, parsed.cache_shared);
            let btree = parsed.open_named_btree(
                parsed.named_vfs(&disk_vfs),
                Path::new(&parsed.path),
                effective_flags,
                effective_options.to_pager_options(DatabaseKind::NamedDisk),
                if share { Some(&|_| false) } else { None },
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
            let mem_flags = OpenFlags(flags.0 & !OpenFlags::URI.0) | OpenFlags::MEMORY;
            // btree.c:2640-2650: `isMemdb` stays sharable under SQLITE_OPEN_URI
            let btree = if flags.contains(OpenFlags::URI)
                && share_requested(apply_shared_cache_default(flags).0, None)
            {
                Btree::open_memory_sharing(mem_vfs, ":memory:", p, mem_flags, pager_opts, |_| false)?
            } else {
                Btree::open_with_options(mem_vfs, Some(p), mem_flags, pager_opts)?
            };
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
        let conn = Self::open_with_vfs_and_options_impl(vfs, path, flags, options)?;
        conn.shared
            .is_threadsafe
            .store(ThreadingMode::is_threadsafe(flags), Ordering::Relaxed);
        {
            // `db->openFlags` keeps the cache bits of main.c:3425-3430 for ATTACH (attach.c:203)
            let mut session = conn.shared.enter()?;
            session.inner_mut().db_set.open_cache_flags = apply_shared_cache_default(flags).0
                & (OpenFlags::SHAREDCACHE.0 | OpenFlags::PRIVATECACHE.0);
        }
        if flags.contains(OpenFlags::READONLY) {
            // (db->openFlags keeps SQLITE_OPEN_READONLY for ATTACH, main.c:3392)
            conn.shared.enter()?.inner_mut().db_set.open_readonly = true;
        }
        if flags.contains(OpenFlags::NOFOLLOW) {
            // (db->openFlags keeps SQLITE_OPEN_NOFOLLOW for ATTACH)
            let mut session = conn.shared.enter()?;
            session.inner_mut().db_set.open_nofollow = true;
        }
        Ok(conn)
    }

    fn open_with_vfs_and_options_impl(
        vfs: Arc<dyn Vfs>,
        path: Option<&Path>,
        flags: OpenFlags,
        options: ConnectionOpenOptions,
    ) -> Result<Self> {
        #[cfg(feature = "kvvfs")]
        let (path, flags) = match path.and_then(Path::to_str) {
            // main.c:3621-3632 (`SQLITE_OS_KV_OPTIONAL`): magic filenames ":localStorage:" and ":sessionStorage:".
            Some(":localStorage:") => (Some(Path::new("file:local?vfs=kvvfs")), flags | OpenFlags::URI),
            Some(":sessionStorage:") => (Some(Path::new("file:session?vfs=kvvfs")), flags | OpenFlags::URI),
            _ => (path, flags),
        };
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
                // btree.c:2640-2650: a URI memory database is sharable by name
                let mem_flags = OpenFlags::READWRITE | OpenFlags::CREATE | OpenFlags::MEMORY;
                let btree = if !parsed.path.is_empty()
                    && share_requested(apply_shared_cache_default(flags).0, parsed.cache_shared)
                {
                    Btree::open_memory_sharing(
                        mem_vfs,
                        &parsed.path,
                        Path::new(":memory:"),
                        mem_flags,
                        pager_opts,
                        |_| false,
                    )?
                } else {
                    Btree::open_with_options(mem_vfs, Some(Path::new(":memory:")), mem_flags, pager_opts)?
                };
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
            let share = !parsed.sqlite_memdb
                && share_requested(apply_shared_cache_default(flags).0, parsed.cache_shared);
            let btree = parsed.open_named_btree(
                parsed.named_vfs(&vfs),
                Path::new(&parsed.path),
                effective_flags,
                effective_options.to_pager_options(DatabaseKind::NamedDisk),
                if share { Some(&|_| false) } else { None },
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
            match path {
                Some(p)
                    if inferred_kind == DatabaseKind::NamedDisk
                        && share_requested(apply_shared_cache_default(flags).0, None) =>
                {
                    Btree::open_with_options_sharing(main_vfs, p, effective_flags, pager_opts, |_| false)?
                }
                _ => Btree::open_with_options(main_vfs, path, effective_flags, pager_opts)?,
            }
        };
        Self::from_btree_with_disk_vfs(btree, disk_vfs, effective_options, false)
    }

    fn from_btree_with_disk_vfs(
        mut btree: Btree,
        disk_vfs: Arc<dyn Vfs>,
        open_options: ConnectionOpenOptions,
        main_enable_8_3_names: bool,
    ) -> Result<Self> {
        // a sharable handle is entered until the connection exists (the first session
        // leaves what `sqlite3BtreeEnterAll` entered, the creation is balanced below)
        btree.enter();
        let interrupt_flag = Arc::new(AtomicBool::new(false));
        btree.set_interrupt_flag(Some(Arc::clone(&interrupt_flag)));

        let db_path = btree.pager().db_path().map(Path::to_path_buf);
        let database_kind = btree.pager().db_kind();
        let is_readonly = btree.pager().is_readonly();
        let connection_encoding = btree.encoding();
        // main.c:3666-3670 (`SQLITE_OS_KV || SQLITE_OS_KV_OPTIONAL`): kvvfs forces temp_store=MEMORY.
        #[cfg(feature = "kvvfs")]
        let is_kvvfs = btree.pager().vfs().name().eq_ignore_ascii_case("kvvfs");
        #[cfg(not(feature = "kvvfs"))]
        let is_kvvfs = false;
        let temp_store = if open_options.temp_store_memory || is_kvvfs {
            TempStoreMode::Memory
        } else {
            TempStoreMode::Default
        };
        let mut db_set = DatabaseSet::new(
            btree,
            Schema::default(),
            disk_vfs,
            open_options.default_page_size,
            open_options.lock_geometry,
            temp_store,
            main_enable_8_3_names,
            Arc::clone(&interrupt_flag),
        );
        db_set.slots_mut()[0].opened_with_uri = open_options.uri;

        let fts5_aux = db_set.vtab_registry().fts5_aux_registry();
        let mut functions = FunctionRegistry::new();
        let fts3_tokenizers = db_set.vtab_registry().fts3_tokenizer_registry();
        register_builtin_extension_functions(&mut functions, fts5_aux, fts3_tokenizers);
        functions.mark_builtin_init_complete();

        let inner = ConnectionInner {
            db_set,
            connection_encoding,
            enc_scalar_slots: HashMap::new(),
            state: ConnectionState::Open,
            next_handle_id: 1,
            open_handles: BTreeMap::new(),
            live_stmts: Vec::new(),
            running_stmt_hid: None,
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
            trace_legacy: false,
            trace_v2: None,
            profile_hook: None,
            shared_weak: std::sync::Weak::new(),
            trace_xprofile: false,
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
            wal_hook: None,
            c_error_byte_offset: -1,
            c_test_optimization_disable_mask: 0,
            c_retained_error_message: None,
            c_connection_diagnostic_code: ErrorCode::Ok,
            c_flag_pragma_expire_seq: None,
            c_function_expire_seq: None,
            c_builtin_collation_expire_seq: None,
            default_locking_mode: LockingMode::Normal,
            writable_schema: false,
            load_ext_enabled: false,
            load_ext_sql_enabled: false,
            working_dir: None,
            busy_policy: BusyPolicy::default(),
            #[cfg(feature = "setlk-timeout")]
            setlk_timeout: 0,
            #[cfg(feature = "setlk-timeout")]
            setlk_flags: 0,
            machine_lazy_reads: Vec::new(),
            rollback_count: 0,
            deferred_fk_suspects: crate::txn::FkSuspects::default(),
            schema_generation: 0,
            v1_expire_generation: 0,
            c_schema_read_err: None,
            c_checked_rows: None,
            c_schema_valid_checked: false,
            c_schema_cookie_changed: false,
            advisory_expire_generation: 0,
            simulated_cleanup_io_error: None,
            panic_on_next_pending_drop: false,
        };

        let recursion = Arc::clone(&inner.db_set.recursion);
        let conn_id = NEXT_CONN_ID.fetch_add(1, Ordering::Relaxed);
        #[cfg(any(feature = "unlock-notify", feature = "percentile"))]
        let mut inner = inner;
        #[cfg(feature = "percentile")]
        {
            // func.c:2772, 3607 (`SQLITE_ENABLE_PERCENTILE`): register median/percentile/
            // percentile_cont/percentile_disc as built-in aggregates on new connections.
            percentile::register(&mut inner.functions);
            inner.functions.mark_builtin_init_complete();
        }
        #[cfg(feature = "unlock-notify")]
        inner.db_set.set_owner_conn_id(conn_id);
        let shared = Arc::new_cyclic(|weak_self| ConnectionShared {
            weak_self: weak_self.clone(),
            conn_id,
            db_path,
            database_kind,
            is_readonly,
            open_options,
            interrupt_flag,
            malloc_failed: AtomicBool::new(false),
            in_vfs_callback: AtomicBool::new(false),
            has_external_interrupt: AtomicBool::new(false),
            is_threadsafe: AtomicBool::new(ThreadingMode::is_threadsafe(OpenFlags(0))),
            gate_busy: AtomicBool::new(false),
            gate_waiters: AtomicU32::new(0),
            conn_state: AtomicU8::new(CONN_STATE_OPEN),
            has_pending_drops: AtomicBool::new(false),
            mirror_count_changes: AtomicBool::new(false),
            mirror_last_insert_rowid: AtomicI64::new(0),
            mirror_changes: AtomicU64::new(0),
            mirror_total_changes: AtomicU64::new(0),
            fp_digits: AtomicU8::new(17),
            mirror_autocommit: AtomicBool::new(true),
            mirror_rollback_count: AtomicU64::new(0),
            mirror_attached_limit: AtomicUsize::new(SQLITE_MAX_ATTACHED),
            mirror_length_limit: std::sync::atomic::AtomicI32::new(SQLITE_MAX_LENGTH as i32),
            mirror_error_offset: std::sync::atomic::AtomicI64::new(-1),
            steps_active: AtomicUsize::new(0),
            recursion,
            collation_needed: std::sync::Mutex::new(None),
            mirror_binding_settings: AtomicU64::new(inner.binding_settings().packed()),
            pending_drops: Mutex::new(Vec::new()),
            #[cfg(feature = "stmt-scanstatus")]
            live_scan_programs: Mutex::new(HashMap::new()),
            inner: Mutex::new({
                let mut inner = inner;
                inner.shared_weak = weak_self.clone();
                // balances the `enter` at the top of this function
                inner.db_set.leave_btrees();
                inner
            }),
        });

        let conn = Self { shared };
        #[cfg(feature = "memory-management")]
        register_live_connection_for_memory_mgmt(&conn.shared);
        #[cfg(feature = "vec1")]
        {
            if let Err(err) = crate::vec1::register_vec1(&conn) {
                return Err(SqliteError::with_extended(
                    err.extended_code,
                    format!("automatic extension loading failed: {}", err.message),
                ));
            }
        }
        // openDatabase(): sqlite3AutoLoadExtensions(db) runs the automatic extensions in the
        // order they were registered; the first that fails makes the open fail
        for ext in auto_extensions() {
            if let Err((rc, msg)) = ext(&conn) {
                return Err(SqliteError::with_extended(
                    rc,
                    format!("automatic extension loading failed: {}", msg.unwrap_or_default()),
                ));
            }
        }
        #[cfg(feature = "sqllog")]
        crate::sqllog::on_open(&conn);
        Ok(conn)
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
        // sqlite3Close: "if( db->mTrace & SQLITE_TRACE_CLOSE )" first
        if inner.trace_v2_mask() & TRACE_CLOSE != 0 {
            let _ = inner.call_trace_v2(TraceV2Event::Close { db: shared.conn_id });
        }

        // main.c:1310: disconnectAllVtab(db) runs while the connection is still live so
        // xDisconnect callbacks may run recursive SQL (trunk d574594).
        inner.disconnect_all_vtabs(&self.shared);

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
        let schema_changed = inner.schema_changed_in_tx;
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
        // main.c:1330 (`sqlite3Close` -> `sqlite3RollbackAll` -> `sqlite3ResetAllSchemasOfConnection`):
        // rolling back a schema-changing transaction on close must clear the shared-cache schema
        // before releasing the b-tree mutexes (`sharedA-1.2`).
        if schema_changed && any_in_tx {
            inner.db_set.c_clear_all_schemas();
            inner.schema_changed_in_tx = false;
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
            let _ = inner.call_rollback_hook(Some(&self.shared));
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
        #[cfg(feature = "unlock-notify")]
        sqliters_types::unlock_notify::connection_closed(shared.conn_id);
        Ok(())
    }

    /// Compiles the first SQL statement in `sql` into a steppable [`Statement`] using
    /// [`PrepareMode::V2`] (`sqlite3_prepare_v2`).
    pub fn prepare(&self, sql: &str) -> Result<Statement> {
        self.prepare_with_mode(sql, PrepareMode::V2)
    }

    /// Alias of [`Self::prepare`] matching C's `sqlite3_prepare_v2`.
    #[inline]
    pub fn prepare_v2(&self, sql: &str) -> Result<Statement> {
        self.prepare(sql)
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
        let _preview = cgen::PreviewScope::enter();
        let mut first_prepare = None;
        if let Ok((Some(st), _)) = parse_one_for_prepare(sql) {
            // (as a real prepare: whether C's schema is loaded when the statement starts is
            // known before the generator runs, prepare.c:322-330, 428 take the file's cookie
            // only in a load it makes)
            let unloaded = session.inner_mut().db_set.c_any_schema_unloaded();
            session.inner_mut().db_set.set_c_prepare_unloaded(unloaded);
            let schema_use = select_schema_use_of(session.inner_mut(), &st, sql, None);
            first_prepare = schema_use.prepared.take();
            if schema_use.reads_schema {
                let inner = session.inner_mut();
                inner.refresh_open_tx_schemas().map_err(|e| format!("error: {}", e.message))?;
                inner.ensure_schemas_loaded_for_prepare(false).map_err(|e| format!("error: {}", e.message))?;
                inner.db_set.c_mark_schemas_loaded();
                inner.db_set.c_note_encoding_fixed();
                if unloaded { inner.db_set.c_note_stats(false); }
            }
        }
        // (C connects a virtual table while the generator codes the statement: the generator's
        // host does, `CgenHost::vtab_connect_once`)
        let _vtab_errors = cgen::VtabConnectErrorsScope::enter();
        let r = match first_prepare {
            Some(r) => r,
            None => cgen::c_prepare(session.inner_mut(), sql).0,
        };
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

    /// `sqlite3_open16()` (`main.c:3827-3829`): sets `SCHEMA_ENC(db) = ENC(db) = enc`
    /// when `DB_SchemaLoaded` is not yet set on main, without executing a `PRAGMA` statement.
    pub fn set_initial_encoding(&self, enc: TextEncoding) {
        if let Ok(mut session) = self.shared.enter() {
            let inner = session.inner_mut();
            if !inner.db_set.slots()[0].c_loaded {
                inner.set_prepared_connection_encoding(enc);
            }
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

    /// `sqlite3_prepare_v3()`: [`Connection::prepare`] with `SQLITE_PREPARE_*` flags (prepare.c:994-1011:
    /// `SQLITE_PREPARE_SAVESQL|(prepFlags&SQLITE_PREPARE_MASK)`). `PERSISTENT` only chooses the
    /// lookaside allocator in C (prepare.c:753), which the port does not have; `NO_VTAB`
    /// (build.c:442,465), `FROM_DDL` (expr.c:1310, select.c:6430, delete.c:89) and `DONT_LOG`
    /// (tokenize.c:739) change the code generator's decisions.
    pub fn prepare_v3(&self, sql: &str, flags: u32) -> Result<Statement> {
        self.prepare_with_flags(sql, PrepareMode::V2, flags)
    }

    pub fn prepare_with_mode(&self, sql: &str, mode: PrepareMode) -> Result<Statement> {
        self.prepare_with_flags(sql, mode, 0)
    }

    /// `sqlite3_prepare_v2` over raw SQL bytes that may contain invalid UTF-8 inside string
    /// literals (e.g. `badutf.test` / `badutf2.test` via `sqlite3_exec`).
    pub fn prepare_bytes(&self, sql: &[u8]) -> Result<Statement> {
        self.prepare_bytes_with_mode(sql, PrepareMode::V2)
    }

    /// `sqlite3_prepare` / `sqlite3_prepare_v2` over raw SQL bytes.
    pub fn prepare_bytes_with_mode(&self, sql: &[u8], mode: PrepareMode) -> Result<Statement> {
        if let Ok(s) = std::str::from_utf8(sql) {
            return self.prepare_with_mode(s, mode);
        }
        let aligned = sqliters_codegen::align_utf8_bytes(sql);
        cgen::with_raw_sql_bytes(sql, || self.prepare_with_mode(&aligned, mode))
    }

    /// `prepFlags` of `sqlite3Prepare()` for an interface: v2/v3 add `SQLITE_PREPARE_SAVESQL`.
    fn prepare_with_flags(&self, sql: &str, mode: PrepareMode, flags: u32) -> Result<Statement> {
        let mut prep = (flags & sqliters_codegen::consts::SQLITE_PREPARE_MASK as u32) as u8;
        if mode == PrepareMode::V2 {
            prep |= sqliters_codegen::consts::SQLITE_PREPARE_SAVESQL as u8;
        }
        self.prepare_with_flags_logged(sql, mode, prep)
    }

    fn prepare_with_flags_logged(&self, sql: &str, mode: PrepareMode, prep: u8) -> Result<Statement> {
        // (one sqlite3_prepare: the code generator's sqlite3_log calls of one pass only)
        #[cfg(feature = "test-diagnostics")]
        let capture = sqliters_types::test_diagnostics::begin_codegen_log_capture();
        let res = self.prepare_with_mode_logged(sql, mode, prep);
        #[cfg(feature = "test-diagnostics")]
        if capture {
            sqliters_types::test_diagnostics::end_codegen_log_capture();
        }
        res
    }

    fn prepare_with_mode_logged(&self, sql: &str, mode: PrepareMode, prep: u8) -> Result<Statement> {
        // sqlite3LocateCollSeq() -> callCollNeeded(): the callback runs when the statement
        // needs an undefined collation, and the statement is prepared again with what it
        // defined (once per collation name and prepare)
        let mut tried: Vec<String> = Vec::new();
        let mut res = self.prepare_with_mode_inner(sql, mode, prep);
        loop {
            let Err(ref e) = res else { break };
            let Some(name) = e.message.strip_prefix("no such collation sequence: ") else { break };
            let callback = self.shared.collation_needed.lock().ok().and_then(|g| g.clone());
            let Some(callback) = callback else { break };
            if tried.iter().any(|t| t.eq_ignore_ascii_case(name)) {
                break;
            }
            let name = name.to_string();
            // (callCollNeeded() runs inside sqlite3Prepare(): `db->pParse` is set while the
            // callback does, so a statement that changes the schema is refused, vdbe.c:7193 ...)
            if let Ok(mut session) = self.shared.enter() {
                session.inner_mut().db_set.c_parse_enter();
            }
            callback(&name);
            if let Ok(mut session) = self.shared.enter() {
                session.inner_mut().db_set.c_parse_leave();
            }
            tried.push(name);
            res = self.prepare_with_mode_inner(sql, mode, prep);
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

    fn prepare_with_mode_inner(&self, sql: &str, mode: PrepareMode, prep: u8) -> Result<Statement> {
        let mut session = self.shared.enter()?;
        session.inner().ensure_usable()?;
        Statement::prepare_in_session_flags(&self.shared, session.inner_mut(), sql, mode, prep)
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
        #[cfg(feature = "sqllog")]
        let sqllog_sql = if res.is_ok() { stmt.expanded_sql() } else { None };
        let fin_res = stmt.finalize_in_session(&self.shared, session.inner_mut());
        drop(session);
        res?;
        fin_res?;
        #[cfg(feature = "sqllog")]
        if let Some(expanded) = sqllog_sql {
            crate::sqllog::on_stmt(&self.shared, &expanded);
        }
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
            #[cfg(feature = "sqllog")]
            let sqllog_sql = if step_res.is_ok() {
                stmt.expanded_sql()
            } else {
                None
            };
            let fin_res = stmt.finalize_in_session(&self.shared, session.inner_mut());
            // sqlite3ErrorWithMsg()/sqlite3VdbeTransferError(): the message is stored with
            // sqlite3ValueSetStr() under SQLITE_LIMIT_LENGTH (main.c; vdbemem.c:1331-1358)
            step_res.map_err(|e| self.shared.c_errmsg(e))?;
            fin_res.map_err(|e| self.shared.c_errmsg(e))?;
            #[cfg(feature = "sqllog")]
            if let Some(expanded) = sqllog_sql {
                if expanded.trim_start().len() >= 6
                    && expanded.trim_start()[..6].eq_ignore_ascii_case("ATTACH")
                {
                    drop(session);
                    crate::sqllog::on_stmt(&self.shared, &expanded);
                    session = self.shared.enter()?;
                } else {
                    crate::sqllog::on_stmt(&self.shared, &expanded);
                }
            }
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
        #[cfg(feature = "sqllog")]
        let sqllog_sql = if res.is_ok() { stmt.expanded_sql() } else { None };
        let fin_res = stmt.finalize_in_session(&self.shared, session.inner_mut());
        drop(session);
        let out = res.map_err(|e| self.shared.c_errmsg(e))?;
        fin_res.map_err(|e| self.shared.c_errmsg(e))?;
        #[cfg(feature = "sqllog")]
        if let Some(expanded) = sqllog_sql {
            crate::sqllog::on_stmt(&self.shared, &expanded);
        }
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
        #[cfg(feature = "sqllog")]
        let sqllog_sql = if res.is_ok() { stmt.expanded_sql() } else { None };
        let fin_res = stmt.finalize_in_session(&self.shared, session.inner_mut());
        drop(session);
        let out = res.map_err(|e| self.shared.c_errmsg(e))?;
        fin_res.map_err(|e| self.shared.c_errmsg(e))?;
        #[cfg(feature = "sqllog")]
        if let Some(expanded) = sqllog_sql {
            crate::sqllog::on_stmt(&self.shared, &expanded);
        }
        Ok(out)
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
        if !sqliters_types::omit::has_deserialize() {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "serialize/deserialize omitted at compile time",
            ));
        }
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
        let lock_byte_page = bt.pager().lock_byte_page();
        let mut out = vec![0u8; sz_page * usize::try_from(n_page).unwrap_or(0)];
        for pgno in 1..=n_page {
            let at = sz_page * (pgno as usize - 1);
            match bt.pager_mut().read_page(pgno as u32) {
                Ok(page) => {
                    let n = page.len().min(sz_page);
                    out[at..at + n].copy_from_slice(&page[..n]);
                }
                // "else if( pgno==PENDING_BYTE/szPage+1 ){ memset(pTo, 0, szPage); }" (trunk
                // 3e97799): only the lock-byte page may be left as zeros
                Err(_) if pgno as u32 == lock_byte_page => {}
                // "else{ sqlite3_free(pOut); pOut = 0; nPage = 0; }": an I/O error gives NULL
                Err(_) => {
                    let _ = bt.end_read_if_unused();
                    return Ok(None);
                }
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
        if !sqliters_types::omit::has_deserialize() {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "serialize/deserialize omitted at compile time",
            ));
        }
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        #[cfg(feature = "api-armor")]
        if let Some(sz_buf) = max_size
            && (sz_buf < 0 || (sz_buf as u64) < (data.len() as u64))
        {
            // memdb.c:864-866 (trunk ef1ce9f, SQLITE_ENABLE_API_ARMOR):
            // return SQLITE_MISUSE when szBuf < 0 or szBuf < szDb.
            return Err(SqliteError::new(
                ErrorCode::Misuse,
                "bad parameter or other API misuse",
            ));
        }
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
            slot.replace_schema(Schema::default());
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
        // (the test harness registers its functions with sqlite3_create_function(), as
        // test_func.c does: C's code generator then finds them like any other function)
        for (name, lo, hi) in [
            ("randstr", 2usize, 2usize),
            ("test_set_subtype", 2, 2),
            ("test_bad_subtype", 2, 2),
            ("test_error", 1, 2),
            ("test_plain_arg_subtype", 1, 1),
        ] {
            for argc in lo..=hi {
                if enabled {
                    let flags = sqliters_vdbe::builtin_scalar_flags(name, true).unwrap_or(FunctionFlags::INNOCUOUS);
                    inner.functions.register_scalar(name, Some(argc), flags, move |args| {
                        let ctx = sqliters_vdbe::VmRuntimeContext {
                            enable_test_functions: true,
                            ..sqliters_vdbe::VmRuntimeContext::default()
                        };
                        sqliters_vdbe::eval_scalar_function_rt(name, args, &ctx)
                    });
                } else {
                    inner.functions.unregister_scalar(name, Some(argc));
                }
            }
        }
        Ok(())
    }

    /// Registers median(), percentile(), percentile_cont() and percentile_disc(), which a
    /// build with SQLITE_ENABLE_PERCENTILE (the test fixture) has.
    pub fn register_percentile_functions(&self) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        percentile::register(&mut inner.functions);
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
        // (C registers no application function: SQLITE_TESTCTRL_INTERNAL_FUNCTIONS only sets
        // DBFLAG_InternalFunc, which lets ordinary SQL resolve the internal FuncDefs, alter.c's
        // among them)
        Ok(())
    }

    /// Register the FTS3 test functions of SQLite's test build (`SQLITE_TEST`):
    /// `fts3_exprtest()`, `fts3_exprtest_rebalance()` (fts3_expr.c) and `fts3_tokenizer_test()`
    /// (fts3_tokenizer.c). `quote` makes one element of a Tcl list.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn register_test_fts3_sql_functions(&self, quote: fn(&str) -> String) -> Result<()> {
        let registry = {
            let session = self.shared.enter()?;
            session.inner().db_set.vtab_registry().fts3_tokenizer_registry()
        };
        for (name, rebalance) in [("fts3_exprtest", false), ("fts3_exprtest_rebalance", true)] {
            let registry = Arc::clone(&registry);
            self.create_scalar_function(name, -1, FunctionFlags::NONE, move |args| {
                sqliters_ext::fts3_exprtest(&registry, rebalance, args)
            })?;
        }
        let internal = Arc::clone(&registry);
        self.create_scalar_function("fts3_tokenizer_internal_test", 0, FunctionFlags::DIRECTONLY, move |_args| {
            Ok(RuntimeValue::plain(Value::Text(internal.internal_test().to_owned())))
        })?;
        self.create_scalar_function("fts3_tokenizer_test", -1, FunctionFlags::NONE, move |args| {
            let toks = sqliters_ext::fts3_tokenizer_test_tokens(&registry, args)?;
            let mut out = String::new();
            for (pos, text, orig) in toks {
                for item in [pos.to_string(), String::from_utf8_lossy(&text).into_owned(), String::from_utf8_lossy(&orig).into_owned()] {
                    if !out.is_empty() {
                        out.push(' ');
                    }
                    out.push_str(&quote(&item));
                }
            }
            Ok(RuntimeValue::plain(Value::Text(out)))
        })?;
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
    pub fn test_deferred_fks_pending(&self) -> Result<bool> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let summary = ActivitySummary::default();
        let mut expire_self_only = false;
        let mut stmt_tx = StmtTxTracker::default();
        let res = inner.with_exec_ctx(&self.shared, summary, &mut stmt_tx, &mut expire_self_only, |ctx| {
            crate::txn::check_deferred_fks(ctx)
        });
        match res {
            Ok(()) => Ok(false),
            Err(e) if e.code == ErrorCode::Constraint => Ok(true),
            Err(e) => Err(e),
        }
    }

    /// `db->flags & SQLITE_NullCallback` (`PRAGMA empty_result_callbacks`), read without running
    /// SQL or allocating memory (matching C `sqlite3_exec` / `sqlite3_get_table`, `table.c:130`).
    pub fn empty_result_callbacks(&self) -> bool {
        self.shared.enter().is_ok_and(|s| {
            (s.inner().db_set.c_flags_toggled() & sqliters_codegen::consts::SQLITE_NullCallback)
                != 0
        })
    }

    /// `sqlite3_db_status(db, op, &cur, &hiwtr, resetFlag)` (32-bit wrapper over [`Self::db_status64`]).
    #[inline]
    pub fn db_status(&self, op: i32, reset: bool) -> Result<(i32, i32)> {
        let (cur, hi) = self.db_status64(op, reset)?;
        Ok((cur as i32, hi as i32))
    }

    /// `sqlite3_db_status64(db, op, &cur, &hiwtr, resetFlag)` (status.c): `(current,
    /// highwater)` for a SQLITE_DBSTATUS_* verb, or SQLITE_ERROR for an unknown one.
    pub fn db_status64(&self, op: i32, reset: bool) -> Result<(i64, i64)> {
        const LOOKASIDE_USED: i32 = 0;
        const CACHE_USED: i32 = 1;
        const SCHEMA_USED: i32 = 2;
        const STMT_USED: i32 = 3;
        const LOOKASIDE_HIT: i32 = 4;
        const LOOKASIDE_MISS_FULL: i32 = 6;
        const CACHE_HIT: i32 = 7;
        const CACHE_MISS: i32 = 8;
        const CACHE_WRITE: i32 = 9;
        const DEFERRED_FKS: i32 = 10;
        const CACHE_USED_SHARED: i32 = 11;
        const CACHE_SPILL: i32 = 12;
        const TEMPBUF_SPILL: i32 = 13;
        const RECURSION: i32 = 14;
        match op {
            LOOKASIDE_USED | LOOKASIDE_HIT..=LOOKASIDE_MISS_FULL => Ok((0, 0)),
            SCHEMA_USED => {
                #[cfg(feature = "stat4")]
                {
                    let session = self.shared.enter()?;
                    let used = session
                        .inner()
                        .db_set
                        .c_schema_cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .as_deref()
                        .map_or(0, |c| c.stat4_sample_bytes());
                    return Ok((used as i64, 0));
                }
                #[cfg(not(feature = "stat4"))]
                Ok((0, 0))
            }
            STMT_USED => {
                // status.c:299-307 (`SQLITE_DBSTATUS_STMT_USED`): sum of budgeted heap bytes held
                // by all live prepared statements on this connection; highwater is always 0.
                let session = self.shared.enter()?;
                let used: usize = session
                    .inner()
                    .live_stmts
                    .iter()
                    .map(|(_, _, bytes)| *bytes)
                    .sum();
                Ok((used as i64, 0))
            }
            RECURSION => Ok(self.shared.recursion.db_status(reset)),
            CACHE_USED | CACHE_USED_SHARED => {
                let session = self.shared.enter()?;
                let inner = session.inner();
                // status.c:264-282: SQLITE_DBSTATUS_CACHE_USED_SHARED divides each pager's
                // share by the number of connections on the shared b-tree
                let used: u64 = inner.db_set.slots().iter()
                    .filter_map(|slot| slot.btree.as_ref())
                    .map(|btree| {
                        let n_byte = btree.pager().cache_memory_used();
                        if op == CACHE_USED_SHARED { n_byte / btree.connection_count().max(1) as u64 } else { n_byte }
                    })
                    .sum();
                Ok((used as i64, 0))
            }
            CACHE_HIT | CACHE_MISS | CACHE_WRITE | CACHE_SPILL => {
                let which = match op {
                    CACHE_HIT => sqliters_pager::PAGER_STAT_HIT,
                    CACHE_MISS => sqliters_pager::PAGER_STAT_MISS,
                    CACHE_WRITE => sqliters_pager::PAGER_STAT_WRITE,
                    _ => sqliters_pager::PAGER_STAT_SPILL,
                };
                let mut session = self.shared.enter()?;
                let inner = session.inner_mut();
                let n = inner.db_set.slots_mut().iter_mut()
                    .filter_map(|slot| slot.btree.as_mut())
                    .map(|btree| btree.pager_mut().cache_stat(which, reset))
                    .fold(0u64, u64::wrapping_add);
                Ok((n as i64, 0))
            }
            TEMPBUF_SPILL => Ok((self.test_tempbuf_spill(reset)? as i64, 0)),
            DEFERRED_FKS => Ok((i64::from(self.test_deferred_fks_pending()?), 0)),
            _ => {
                #[cfg(feature = "api-armor")]
                return Err(SqliteError::new(
                    ErrorCode::Misuse,
                    "bad parameter or other API misuse",
                ));
                #[cfg(not(feature = "api-armor"))]
                Err(SqliteError::new(ErrorCode::Error, "SQL logic error"))
            }
        }
    }

    /// `sqlite3_db_release_memory(db)` (`main.c:922`): `sqlite3PagerShrink()` of every open
    /// pager (main, TEMP, attached). Always `SQLITE_OK`.
    pub fn db_release_memory(&self) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        for slot in inner.db_set.slots_mut() {
            if let Some(bt) = slot.btree.as_mut() {
                bt.shrink_memory();
            }
        }
        Ok(())
    }

    /// `sqlite3_release_memory(n)` (`malloc.c:110-124`, `SQLITE_ENABLE_MEMORY_MANAGEMENT`):
    /// releases up to `n` bytes of clean unpinned page-cache memory across open connections
    /// (or all clean unpinned pages when `n < 0`), returning actual bytes freed (`0` when the
    /// `memory-management` feature is disabled).
    #[inline]
    pub fn release_memory(n: i32) -> i32 {
        sqliters_types::membudget::release_memory(n)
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

    /// `SQLITE_DBSTATUS_TEMPBUF_SPILL`: the pages the TEMP database's pager wrote, in bytes,
    /// plus `db->nSpill`.
    pub fn test_tempbuf_spill(&self, reset: bool) -> Result<u64> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let mut total = 0u64;
        if let Some(btree) = inner.db_set.slot_mut(DatabaseId::TEMP).and_then(|slot| slot.btree.as_mut()) {
            let page_size = u64::from(btree.pager().page_size());
            total = btree.pager_mut().cache_stat(sqliters_pager::PAGER_STAT_WRITE, reset)
                .wrapping_mul(page_size);
        }
        let spill = &inner.db_set.sorter_spill;
        total = total.wrapping_add(if reset {
            spill.swap(0, std::sync::atomic::Ordering::Relaxed)
        } else {
            spill.load(std::sync::atomic::Ordering::Relaxed)
        });
        Ok(total)
    }

    /// Resolve a fixture B-tree handle without keeping the connection borrowed.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn test_btree_instance(&self, db: DatabaseId) -> Result<Option<SchemaInstanceId>> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        Ok(inner.db_set.slot(db)
            .filter(|slot| slot.btree.is_some())
            .map(|slot| slot.schema_instance_id))
    }

    /// The fixture's `btree_pager_stats`: `sqlite3PagerStats` of a B-tree's pager.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn test_btree_pager_stats(&self, instance: SchemaInstanceId) -> Result<Option<[i64; 11]>> {
        // (sqlite3PagerStats reads the counters whatever state the pager is in)
        let session = self.shared.enter()?;
        let inner = session.inner();
        Ok(inner.db_set.slots().iter()
            .find(|slot| slot.schema_instance_id == instance)
            .and_then(|slot| slot.btree.as_ref())
            .map(|btree| btree.pager().test_stats()))
    }

    /// test1.c sqlite3_pager_refcounts: the page reference count of each database's pager,
    /// -1 for a database without a b-tree.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn test_pager_refcounts(&self) -> Result<Vec<i64>> {
        // (sqlite3PagerStats reads the counters whatever state the pager is in)
        let session = self.shared.enter()?;
        let inner = session.inner();
        Ok(inner.db_set.slots().iter()
            .map(|slot| slot.btree.as_ref().map_or(-1, |bt| bt.pager().test_stats()[0]))
            .collect())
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

    /// test3.c `btree_set_cache_size`: `sqlite3BtreeSetCacheSize(pBt, nCache)` on the b-tree
    /// of a schema instance. `None` when the instance has no b-tree.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn test_btree_set_cache_size(&self, instance: SchemaInstanceId, n_cache: i32) -> Result<Option<()>> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        Ok(inner.db_set.slots_mut().iter_mut()
            .find(|slot| slot.schema_instance_id == instance)
            .and_then(|slot| slot.btree.as_mut())
            .map(|btree| btree.pager_mut().set_cache_size(n_cache)))
    }

    /// test3.c btree_cursor / btree_first / btree_insert ... on a b-tree obtained with
    /// `btree_from_db`: runs `f` on the b-tree of a schema instance (`None` when it has none).
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn test_with_btree<R>(
        &self,
        instance: SchemaInstanceId,
        f: impl FnOnce(&mut Btree) -> R,
    ) -> Result<Option<R>> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        Ok(inner.db_set.slots_mut().iter_mut()
            .find(|slot| slot.schema_instance_id == instance)
            .and_then(|slot| slot.btree.as_mut())
            .map(f))
    }

    /// `sqlite3_test_control(SQLITE_TESTCTRL_GETOPT)`: the mask of the optimizations that
    /// `SQLITE_TESTCTRL_OPTIMIZATIONS` disabled (`db->dbOptFlags`).
    pub fn test_optimization_mask(&self) -> Result<u64> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        Ok(inner.c_test_optimization_disable_mask)
    }

    /// `sqlite3_test_control(SQLITE_TESTCTRL_OPTIMIZATIONS, db, mask)`: disable the
    /// optimizations in `mask` for the statements prepared from now on.
    pub fn set_test_optimization_mask(&self, mask: u64) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.c_test_optimization_disable_mask = mask;
        Ok(())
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
                let schema = Schema::load_for_schema(bt, Some(&slot.name))?;
                slot.replace_schema(schema);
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

    /// Number of rows modified by the most recent `INSERT`, `UPDATE`, or `DELETE` (`sqlite3_changes`).
    /// Lock-free atomic load safe to call from callbacks/hooks and other threads.
    #[inline]
    pub fn changes(&self) -> u64 {
        self.shared.mirror_changes.load(Ordering::Acquire)
    }

    /// 64-bit signed row count modified by the most recent DML (`sqlite3_changes64`).
    #[inline]
    pub fn changes64(&self) -> i64 {
        self.changes() as i64
    }

    /// Total number of rows modified since this connection was opened (`sqlite3_total_changes`).
    /// Lock-free atomic load safe to call from callbacks/hooks and other threads.
    #[inline]
    pub fn total_changes(&self) -> u64 {
        self.shared.mirror_total_changes.load(Ordering::Acquire)
    }

    /// 64-bit signed total row count modified since this connection was opened (`sqlite3_total_changes64`).
    #[inline]
    pub fn total_changes64(&self) -> i64 {
        self.total_changes() as i64
    }

    /// Returns `true` if the connection is in autocommit mode (`sqlite3_get_autocommit`).
    /// Lock-free atomic load safe to call from callbacks/hooks and other threads.
    #[inline]
    pub fn is_autocommit(&self) -> bool {
        self.shared.mirror_autocommit.load(Ordering::Acquire)
    }

    /// Alias of [`Self::is_autocommit`] matching C's `sqlite3_get_autocommit`.
    #[inline]
    pub fn get_autocommit(&self) -> bool {
        self.is_autocommit()
    }

    /// `sqlite3_db_cacheflush(db)`: writes the unreferenced dirty pages of every database in
    /// a write transaction to its file (sqlite3PagerFlush) without committing. A busy database
    /// does not stop the others; SQLITE_BUSY is returned at the end.
    pub fn db_cacheflush(&self) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let mut seen_busy = false;
        for slot in inner.db_set.slots_mut() {
            let Some(bt) = slot.btree.as_mut() else { continue };
            if bt.transaction_state() != TransactionState::Write {
                continue;
            }
            match bt.pager_mut().flush_unreferenced_dirty() {
                Ok(_) => {}
                Err(e) if e.code == ErrorCode::Busy => seen_busy = true,
                Err(e) => return Err(e),
            }
        }
        if seen_busy {
            return Err(SqliteError::new(ErrorCode::Busy, "database is locked"));
        }
        Ok(())
    }

    /// The connection's identity (stable while it lives); the session extension keys its
    /// per-connection list of sessions (`sqlite3_preupdate_hook`'s context) by it.
    #[doc(hidden)]
    pub fn conn_id(&self) -> u64 {
        self.shared.conn_id
    }

    /// `sqlite3_table_column_metadata(db, zDbName, zTableName, zColumnName, ...)`: the declared
    /// type, collation name, NOT NULL, PRIMARY KEY and AUTOINCREMENT flags of a column of an
    /// ordinary table. A rowid name of a rowid table stands for its INTEGER PRIMARY KEY (or is
    /// "INTEGER", a key column, when there is none); with no column name only the table is
    /// looked up. A missing table or column (or a view) is "no such table column: T.C".
    pub fn table_column_metadata(
        &self,
        db_name: Option<&str>,
        table: &str,
        column: Option<&str>,
    ) -> Result<ColumnMetadata> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.ensure_schemas_loaded_for_prepare(false)?;
        table_column_metadata_in(inner, db_name, table, column)
    }

    /// `sqlite3_txn_state(db, zSchema)`: 0 (SQLITE_TXN_NONE), 1 (READ) or 2 (WRITE) for the
    /// named database, or the highest over all of them; -1 for a schema that does not exist.
    pub fn txn_state(&self, schema: Option<&str>) -> Result<i32> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        let state_of = |slot: &crate::db_set::DbSlot| -> i32 {
            match slot.btree.as_ref().map(|bt| bt.transaction_state()) {
                Some(TransactionState::Write) => 2,
                Some(TransactionState::Read) => 1,
                _ => 0,
            }
        };
        Ok(match schema {
            Some(name) => match inner.db_set.find_db_id(name).and_then(|id| inner.db_set.slot(id)) {
                Some(slot) => state_of(slot),
                None => -1,
            },
            None => inner.db_set.slots().iter().map(state_of).max().unwrap_or(0),
        })
    }

    /// `sqlite3_snapshot_get(db, zDb, &pSnapshot)` (`main.c:5196-5228`, `SQLITE_ENABLE_SNAPSHOT`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_get(&self, db_name: &str) -> Result<WalSnapshot> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        if inner.is_autocommit() {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        }
        let Some(i_db) = inner.db_set.find_db_id(db_name) else {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        };
        if i_db == DatabaseId(1) {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        }
        let Some(bt) = inner.db_set.slot_mut(i_db).and_then(|s| s.btree.as_mut()) else {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        };
        if bt.transaction_state() == TransactionState::Write {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        }
        // main.c:5213-5217: ignore return of dummy snapshot_open (pWal may not exist yet).
        let _ = bt.snapshot_open(Some(WalSnapshot::dummy()));
        let rc = bt.begin_read();
        let _ = bt.snapshot_open(None);
        rc?;
        bt.snapshot_get()
    }

    /// `sqlite3_snapshot_open(db, zDb, pSnapshot)` (`main.c:5234-5282`, `SQLITE_ENABLE_SNAPSHOT`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_open(&self, db_name: &str, snapshot: &WalSnapshot) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        if inner.is_autocommit() {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        }
        let Some(i_db) = inner.db_set.find_db_id(db_name) else {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        };
        if i_db == DatabaseId(1) {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        }
        let n_active = inner
            .activity
            .summary_excluding(HandleId(0), &inner.db_set)
            .other_active;
        let Some(bt) = inner.db_set.slot_mut(i_db).and_then(|s| s.btree.as_mut()) else {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        };
        if bt.transaction_state() == TransactionState::Write {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        }
        let mut b_unlock = false;
        let mut rc: Result<()> = if bt.transaction_state() != TransactionState::Open {
            if n_active == 0 {
                match bt.snapshot_check(snapshot) {
                    Ok(()) => {
                        b_unlock = true;
                        bt.commit()
                    }
                    Err(e) => Err(e),
                }
            } else {
                Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()))
            }
        } else {
            Ok(())
        };
        if rc.is_ok() {
            rc = bt.snapshot_open(Some(*snapshot));
        }
        if rc.is_ok() {
            rc = inner.busy_policy.retry_btree(bt, Btree::begin_read);
            let _ = bt.snapshot_open(None);
        }
        if b_unlock {
            bt.snapshot_unlock();
        }
        rc
    }

    /// `sqlite3_snapshot_recover(db, zDb)` (`main.c:5289-5317`, `SQLITE_ENABLE_SNAPSHOT`).
    #[cfg(feature = "snapshot-code")]
    pub fn snapshot_recover(&self, db_name: &str) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        let Some(i_db) = inner.db_set.find_db_id(db_name) else {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        };
        if i_db == DatabaseId(1) {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        }
        let Some(bt) = inner.db_set.slot_mut(i_db).and_then(|s| s.btree.as_mut()) else {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        };
        if bt.transaction_state() != TransactionState::Open {
            return Err(SqliteError::new(ErrorCode::Error, ErrorCode::Error.as_str()));
        }
        inner.busy_policy.retry_btree(bt, Btree::begin_read)?;
        let rc = bt.snapshot_recover();
        let _ = bt.commit();
        rc
    }

    /// `sqlite3_snapshot_cmp(p1, p2)` (`wal.c:4696-4716`, trunk `e485cae`).
    #[cfg(feature = "snapshot-code")]
    #[inline]
    pub fn snapshot_cmp(p1: &WalSnapshot, p2: &WalSnapshot) -> i32 {
        WalSnapshot::cmp(p1, p2)
    }

    /// `sqlite3_unlock_notify(db, xNotify, pArg)` (`notify.c:148-193`, `SQLITE_ENABLE_UNLOCK_NOTIFY`).
    #[cfg(feature = "unlock-notify")]
    pub fn unlock_notify(&self, reg: Option<UnlockNotifyRegistration>) -> Result<()> {
        let immediate = {
            let _session = self.shared.enter()?;
            match sqliters_types::unlock_notify::register(self.shared.conn_id, reg) {
                Ok(imm) => imm,
                Err(e) => {
                    drop(_session);
                    return Err(self.shared.c_errmsg(e));
                }
            }
        };
        if let Some(imm) = immediate {
            (imm.notify_fn)(&[imm.arg]);
        }
        Ok(())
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

    /// `sqlite3_db_readonly`: 1 if the named database is read-only, 0 if it is writable, -1 if
    /// there is no such database (or its b-tree is not open, as for an unused temp schema).
    pub fn db_readonly(&self, db_name: &str) -> i32 {
        let Ok(session) = self.shared.enter() else {
            return -1;
        };
        let inner = session.inner();
        if inner.ensure_usable().is_err() {
            return -1;
        }
        inner
            .db_set
            .find_db_id(db_name)
            .and_then(|id| inner.db_set.slot(id))
            .and_then(|slot| slot.btree.as_ref())
            .map_or(-1, |bt| i32::from(bt.pager().is_readonly()))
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
                    inner.db_set.c_expire_all();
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
                    inner.db_set.c_expire_all();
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
            inner.db_set.c_expire_all();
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
                    inner.db_set.c_expire_all();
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
            16 => self.shared.recursion.get_or_set_limit(new_limit),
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

    /// Installs or clears the connection commit hook (`sqlite3_commit_hook`).
    /// Returning `true` (non-zero) aborts the commit with `SQLITE_CONSTRAINT_COMMITHOOK` and rolls back.
    pub fn commit_hook(&self, hook: Option<CommitHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.commit_hooks.set_commit_hook(hook);
        Ok(())
    }

    /// Installs a hook of any kind (see [`LentHook`]).
    #[doc(hidden)]
    pub fn set_lent_hook(&self, hook: LentHook) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.apply_lent_hook(hook)
    }

    /// [`Connection::commit_hook`] for a hook that uses the connection: it runs statements on
    /// the session it gets, as C's `xCommitCallback` may call `sqlite3_prepare/step` on `db`.
    #[doc(hidden)]
    pub fn commit_hook_scoped(&self, hook: Option<execution_context::ScopedCommitHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.commit_hooks.set_scoped_commit_hook(hook);
        Ok(())
    }

    /// [`Connection::rollback_hook`] for a hook that uses the connection.
    #[doc(hidden)]
    pub fn rollback_hook_scoped(&self, hook: Option<execution_context::ScopedRollbackHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.commit_hooks.set_scoped_rollback_hook(hook);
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

    /// `sqlite3_preupdate_hook()` (main.c:2447, SQLITE_ENABLE_PREUPDATE_HOOK): installs or clears
    /// the pre-update callback. The callback receives the [`sqliters_types::PreUpdate`] whose
    /// methods are `sqlite3_preupdate_old/new/count/depth/blobwrite()`, the operation, the
    /// database and table names and the two keys.
    pub fn preupdate_hook(&self, hook: Option<sqliters_types::PreUpdateCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.mutation_pipeline.set_preupdate_hook(hook);
        Ok(())
    }

    /// [`Connection::update_hook`] for a hook that uses the connection (see `commit_hook_scoped`).
    #[doc(hidden)]
    pub fn update_hook_scoped(&self, hook: Option<execution_context::ScopedUpdateHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.mutation_pipeline.set_scoped_update_hook(hook);
        Ok(())
    }

    /// [`Connection::preupdate_hook`] for a hook that uses the connection.
    #[doc(hidden)]
    pub fn preupdate_hook_scoped(&self, hook: Option<execution_context::ScopedPreUpdateCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.mutation_pipeline.set_scoped_preupdate_hook(hook);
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
        // ("db->mTrace = mTrace")
        inner.trace_xprofile = false;
        inner.trace_legacy = false;
        inner.trace_v2 = None;
        inner.trace_hook = hook.map(|h| -> execution_context::ScopedTraceHookCallback {
            let h = std::sync::Mutex::new(h);
            Arc::new(move |_, text| (h.lock().unwrap_or_else(std::sync::PoisonError::into_inner))(text))
        });
        Ok(())
    }

    /// [`Connection::trace_hook`] for a hook that uses the connection (see `commit_hook_scoped`).
    #[doc(hidden)]
    pub fn trace_hook_scoped(&self, legacy: bool, hook: Option<execution_context::ScopedTraceHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.trace_xprofile = false;
        inner.trace_legacy = legacy && hook.is_some();
        inner.trace_v2 = None;
        inner.trace_hook = hook;
        Ok(())
    }

    /// [`Connection::trace_v2`] for a callback that uses the connection.
    #[doc(hidden)]
    pub fn trace_v2_scoped(&self, mask: u32, hook: Option<execution_context::ScopedTraceV2Callback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.trace_xprofile = false;
        inner.trace_hook = None;
        inner.trace_legacy = false;
        inner.trace_v2 = hook.filter(|_| mask != 0).map(|h| (mask, h));
        Ok(())
    }

    /// [`Connection::profile_hook`] for a callback that uses the connection.
    #[doc(hidden)]
    pub fn profile_hook_scoped(&self, hook: Option<execution_context::ScopedProfileCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        if inner.trace_legacy {
            inner.trace_legacy = false;
            inner.trace_hook = None;
        }
        inner.trace_xprofile = hook.is_some();
        inner.profile_hook = hook;
        Ok(())
    }

    /// `sqlite3_trace_v2(db, mask, xCallback, pCtx)`: the events of `mask` (TRACE_STMT,
    /// TRACE_PROFILE, TRACE_ROW, TRACE_CLOSE) go to `hook`; it takes the place of any other
    /// trace callback (C keeps one).
    pub fn trace_v2(&self, mask: u32, hook: Option<TraceV2Callback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        // main.c sqlite3_trace_v2: "if( mTrace==0 ) xTrace = 0; if( xTrace==0 ) mTrace = 0;
        // db->mTrace = mTrace;"
        inner.trace_xprofile = false;
        inner.trace_hook = None;
        inner.trace_legacy = false;
        inner.trace_v2 = hook.filter(|_| mask != 0).map(|h| -> (u32, execution_context::ScopedTraceV2Callback) {
            let h = std::sync::Mutex::new(h);
            (mask, Arc::new(move |_, event| (h.lock().unwrap_or_else(std::sync::PoisonError::into_inner))(event)))
        });
        Ok(())
    }

    /// `sqlite3_profile(db, xProfile, pArg)`: called with the statement text and the
    /// nanoseconds since its first step when it finishes (alongside any trace callback).
    pub fn profile_hook(&self, hook: Option<Box<dyn FnMut(&str, i64) + Send>>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        // main.c sqlite3_profile: "db->xProfile = xProfile; db->mTrace &=
        // SQLITE_TRACE_NONLEGACY_MASK; if( db->xProfile ) db->mTrace |= SQLITE_TRACE_XPROFILE;"
        // - a legacy sqlite3_trace() callback is no longer called.
        if inner.trace_legacy {
            inner.trace_legacy = false;
            inner.trace_hook = None;
        }
        inner.trace_xprofile = hook.is_some();
        inner.profile_hook = hook.map(|h| -> execution_context::ScopedProfileCallback {
            let h = std::sync::Mutex::new(h);
            Arc::new(move |_, sql, nanos| (h.lock().unwrap_or_else(std::sync::PoisonError::into_inner))(sql, nanos))
        });
        Ok(())
    }

    /// Installs or clears the legacy trace callback (`sqlite3_trace`): it is given the statement
    /// text with its bound parameters expanded (`sqlite3VdbeExpandSql`).
    pub fn trace_legacy_hook(&self, hook: Option<TraceHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        // main.c sqlite3_trace: "db->mTrace = xTrace ? SQLITE_TRACE_LEGACY : 0;"
        inner.trace_xprofile = false;
        inner.trace_legacy = hook.is_some();
        inner.trace_v2 = None;
        inner.trace_hook = hook.map(|h| -> execution_context::ScopedTraceHookCallback {
            let h = std::sync::Mutex::new(h);
            Arc::new(move |_, text| (h.lock().unwrap_or_else(std::sync::PoisonError::into_inner))(text))
        });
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
        if !sqliters_types::omit::has_authorization() {
            return Ok(());
        }
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.authorizer.set(authorizer);
        inner.advisory_expire_generation += 1;
        Ok(())
    }

    /// [`Connection::set_authorizer`] for an authorizer that is lent the connection while it
    /// runs (it may prepare and step statements: C's `xAuth` runs under the recursive `db->mutex`).
    #[doc(hidden)]
    pub fn set_authorizer_scoped(&self, authorizer: Option<ScopedAuthorizerCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.authorizer.set_scoped(authorizer);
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
        // vdbeapi.c:671-674 (trunk 64d79a5): sqlite3_result_value() does not duplicate
        // pointer values (clears MEM_Term|MEM_Subtype on a pointer NULL).
        self.register_scalar_callback(
            name,
            Self::checked_function_arity(name, num_args)?,
            FunctionFlags::NONE,
            FunctionFlags::SUBTYPE | FunctionFlags::RESULT_SUBTYPE,
            Arc::new(move |args: &[RuntimeValue]| {
                func(args).map(|rv| {
                    if rv.pointer().is_some() {
                        RuntimeValue::null()
                    } else {
                        rv
                    }
                })
            }),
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

    /// Registers a scalar SQL function whose callback reaches the statement's auxiliary data
    /// (`sqlite3_get_auxdata` / `sqlite3_set_auxdata`): per argument at the call site, or under
    /// a negative key for the whole statement.
    pub fn create_scalar_function_with_aux_data(
        &self,
        name: &str,
        num_args: i32,
        flags: FunctionFlags,
        callback: fn(
            &[RuntimeValue],
            &mut sqliters_vdbe::function_aux::FunctionAuxData<'_>,
        ) -> Result<RuntimeValue>,
    ) -> Result<()> {
        self.register_scalar_callback(
            name,
            Self::checked_function_arity(name, num_args)?,
            flags,
            flags,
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
        if !inner.functions.can_insert_name(name) {
            return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
        }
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
        if func.is_some() && !inner.functions.can_insert_name(name) {
            return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
        }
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
        if !inner.functions.can_insert_name(name) {
            return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
        }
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
        let destroys = inner.collations.take_pending_destroy();
        drop(session);
        destroys.iter().for_each(|d| d.fire());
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

    /// `sqlite3_create_collation_v2(db, name, SQLITE_UTF8, .., xCompare, xDel)`: registers a
    /// connection-local collating function (`-> Ordering`, panic-isolated) with the `xDel` C
    /// calls when it is replaced or deleted, or when the connection closes.
    pub fn register_collation_v2(
        &self,
        name: &str,
        cmp: impl Fn(&str, &str) -> std::cmp::Ordering + Send + Sync + 'static,
        destroy: Option<Arc<execution_context::CollationDestroy>>,
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.prepare_collation_change(name)?;
        inner.collations.register_collation_v2(name, cmp, destroy);
        inner.db_set.rebind_all_collations(&inner.collations);
        inner.schema_generation += 1;
        inner.v1_expire_generation += 1;
        let destroys = inner.collations.take_pending_destroy();
        drop(session);
        destroys.iter().for_each(|d| d.fire());
        Ok(())
    }

    /// Idiomatic alias for [`Connection::register_collation_v2`].
    pub fn create_collation_v2(
        &self,
        name: &str,
        cmp: impl Fn(&str, &str) -> std::cmp::Ordering + Send + Sync + 'static,
        destroy: Option<Arc<execution_context::CollationDestroy>>,
    ) -> Result<()> {
        self.register_collation_v2(name, cmp, destroy)
    }

    /// `sqlite3_create_collation(db, zName, eTextRep, ..)` with the numeric `eTextRep` of the C
    /// API: main.c:2928-2937 (`createCollation`) maps SQLITE_UTF16 and SQLITE_UTF16_ALIGNED to
    /// the native order and answers "SQLITE_MISUSE_BKPT" for anything outside UTF8..UTF16BE.
    pub fn create_collation_text_rep(
        &self,
        name: &str,
        text_rep: i32,
        cmp: Option<execution_context::CollationFn>,
    ) -> Result<()> {
        let enc2 = if text_rep == 4 || text_rep == 8 { 2 } else { text_rep };
        let encoding = match enc2 {
            1 => TextEncoding::Utf8,
            2 => TextEncoding::Utf16Le,
            3 => TextEncoding::Utf16Be,
            _ => return Err(SqliteError::misuse("bad parameter or other API misuse")),
        };
        self.create_collation_for_encoding(name, encoding, cmp)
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
        let destroys = inner.collations.take_pending_destroy();
        drop(session);
        destroys.iter().for_each(|d| d.fire());
        Ok(())
    }

    /// [`Self::register_collation_v2`] for a collating function that may run SQL on the
    /// connection that is comparing (C allows it: `xCmp` runs under the recursive `db->mutex`).
    /// Where no connection can be lent the callback gets `None`.
    pub fn register_scoped_collation_v2(
        &self,
        name: &str,
        cmp: execution_context::ScopedCollationCallback,
        destroy: Option<Arc<execution_context::CollationDestroy>>,
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.prepare_collation_change(name)?;
        let plain = Arc::clone(&cmp);
        inner.collations.register_comparator_v2(name, move |a, b| plain(None, a, b), destroy);
        inner.collations.attach_scoped(name, cmp);
        inner.db_set.rebind_all_collations(&inner.collations);
        inner.schema_generation += 1;
        inner.v1_expire_generation += 1;
        let destroys = inner.collations.take_pending_destroy();
        drop(session);
        destroys.iter().for_each(|d| d.fire());
        Ok(())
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
        let destroys = inner.collations.take_pending_destroy();
        drop(session);
        destroys.iter().for_each(|d| d.fire());
        Ok(removed)
    }

    /// Registers or replaces a virtual table module on this connection (`sqlite3_create_module_v2`).
    pub fn create_module(&self, module: Arc<dyn VirtualTableModule>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        if !inner.db_set.vtab_registry().can_insert_module(module.name()) {
            return Err(SqliteError::new(ErrorCode::NoMem, "out of memory"));
        }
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

    /// `sqlite3_drop_modules(db, azNames)` (vtab.c:140): drops all virtual table modules except
    /// those named in `keep` (compared case-sensitively, `strcmp`); `None` drops all.
    pub fn drop_modules(&self, keep: Option<&[String]>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let names = inner.db_set.vtab_registry().module_names_in_hash_order();
        for name in names {
            if keep.is_some_and(|k| k.iter().any(|n| *n == name)) {
                continue;
            }
            if inner.db_set.vtab_registry_mut().unregister_module(&name) {
                inner.schema_generation += 1;
                inner.v1_expire_generation += 1;
            }
        }
        Ok(())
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
            inner.db_set.c_expire_all();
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

    /// `SQLITE_DBCONFIG_MAINDBNAME` (`main.c:977-982`): renames the primary (`main`) database
    /// schema (`aDb[0].zDbSName`). `"main"` remains accepted as a fallback alias (`build.c:1042`).
    pub fn db_config_maindbname(&self, name: &str) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.db_set.set_main_db_name(name.to_owned());
        Ok(())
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
                    inner.db_set.c_expire_all();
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

    /// Queries (`enabled == None`) or sets `SQLITE_DBCONFIG_TRIGGER_EQP`: the
    /// `SQLITE_TriggerEQP` bit of `db->flags` (off by default, `main.c:1010`, `vdbeaux.c:2493`).
    pub fn db_config_trigger_eqp(&self, enabled: Option<bool>) -> bool {
        let bit = sqliters_codegen::consts::SQLITE_TriggerEQP;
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
        }
        inner.db_set.c_flags_toggled() & bit != 0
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
        }
        inner.db_set.c_flags_toggled() & bit != 0
    }

    /// `sqlite3_test_control(SQLITE_TESTCTRL_TUNE, id, &mut value)` (`main.c:4899-4912`,
    /// `SQLITE_DEBUG || SQLITE_ENABLE_TUNING`): read (`id <= 0`) or set (`id > 0`) a query
    /// planner tuning parameter (`1..=27`).
    pub fn test_control_tune(id: i32, value: &mut i32) -> Result<()> {
        if sqliters_types::test_control_tune(id, value) {
            Ok(())
        } else {
            Err(SqliteError::new(ErrorCode::NotFound, "not found"))
        }
    }

    /// Queries (`enabled == None`) or sets `SQLITE_DBCONFIG_STMT_SCANSTATUS`: the
    /// `SQLITE_StmtScanStatus` bit of `db->flags` (`main.c:1020, 3593`). A change expires
    /// prepared statements (`sqlite3ExpirePreparedStatements`).
    pub fn db_config_stmt_scanstatus(&self, enabled: Option<bool>) -> bool {
        if !sqliters_types::stmt_scanstatus_enabled() {
            return false;
        }
        let bit = sqliters_codegen::consts::SQLITE_StmtScanStatus;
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
        }
        inner.db_set.c_flags_toggled() & bit != 0
    }

    /// Lock-free / re-entrant lookup of a live statement's compiled `Program` by `HandleId`
    /// (`SQLITE_ENABLE_STMT_SCANSTATUS`, safe to call from `trace_v2` callbacks).
    #[cfg(feature = "stmt-scanstatus")]
    #[doc(hidden)]
    pub fn stmt_scanstatus_program_by_id(
        &self,
        handle_id: u64,
    ) -> Option<Arc<sqliters_vdbe::vdbeaux::Program>> {
        self.shared
            .live_scan_programs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&handle_id)
            .cloned()
    }

    /// Queries (`None`) or sets the `SQLITE_FkNoAction` bit of `db->flags`
    /// (`sqlite3_test_control(SQLITE_TESTCTRL_FK_NO_ACTION)`, main.c:4350; set by
    /// `sqlite3changeset_apply_v2(SQLITE_CHANGESETAPPLY_FKNOACTION)`, sqlite3session.c:5758).
    /// Since trunk f8cf1de nothing else happens (C dropped the `schema_cookie -= 32` that used
    /// to expire the prepared statements, sqlite3session.c:5758 and :5940).
    #[doc(hidden)]
    pub fn session_fk_no_action(&self, enabled: Option<bool>) -> bool {
        let bit = sqliters_codegen::consts::SQLITE_FkNoAction;
        let Ok(mut session) = self.shared.enter() else {
            return false;
        };
        let inner = session.inner_mut();
        let cur = inner.db_set.c_flags_toggled() & bit != 0;
        if let Some(enabled) = enabled
            && enabled != cur
        {
            inner.db_set.set_c_flag_toggled(bit, enabled);
        }
        inner.db_set.c_flags_toggled() & bit != 0
    }

    /// Queries (`None`) or sets `SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER`; returns the new value.
    pub fn db_config_enable_fts3_tokenizer(&self, enabled: Option<bool>) -> bool {
        let Ok(mut session) = self.shared.enter() else {
            return false;
        };
        let inner = session.inner_mut();
        let reg = inner.db_set.vtab_registry().fts3_tokenizer_registry();
        let cur = reg.db_config_enable_fts3_tokenizer(None);
        match enabled {
            // (sqlite3_db_config flag ops: "if( oldFlags!=db->flags ) sqlite3ExpirePreparedStatements(db, 0)")
            Some(v) if v != cur => {
                reg.db_config_enable_fts3_tokenizer(Some(v));
                inner.db_set.c_expire_all();
                v
            }
            _ => cur,
        }
    }

    /// `sqlite3_db_config(db, SQLITE_DBCONFIG_FP_DIGITS, nIn, &nOut)` (`main.c:991-997`):
    /// deliberate no-op as of SQLite 3.55.0 (2026-11-20); returns `SQLITE_OK` without
    /// changing `db->nFpDigit`. Use [`Self::test_control_fp_digits`] for testing.
    pub fn db_config_fp_digits(&self, _n_in: i32) -> Result<()> {
        let session = self.shared.enter()?;
        session.inner().ensure_usable()
    }

    /// `sqlite3_test_control(SQLITE_TESTCTRL_FP_DIGITS, db, nIn, &nOut)` (main.c:4905): "nIn" in
    /// 4..=23 changes `db->nFpDigit`; returns the value after the call.
    #[doc(hidden)]
    pub fn test_control_fp_digits(&self, n_in: i32) -> i32 {
        if n_in > 3 && n_in < 24 {
            self.shared.fp_digits.store(n_in as u8, Ordering::Relaxed);
        }
        let n = self.shared.fp_digits.load(Ordering::Relaxed);
        sqliters_types::fp::set_fp_digits(n);
        i32::from(n)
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
                slot.replace_schema(crate::schema::Schema::default());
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

    /// Queries or sets `SQLITE_DBCONFIG_LEGACY_FILE_FORMAT`, returning the current setting:
    /// while set, a new database records schema format 1, under which DESC in an index is
    /// ignored.
    pub fn db_config_legacy_file_format(&self, enabled: Option<bool>) -> bool {
        let Ok(mut session) = self.shared.enter() else {
            return false;
        };
        let inner = session.inner_mut();
        if inner.ensure_usable().is_err() {
            return false;
        }
        if let Some(enabled) = enabled
            && inner.db_set.legacy_file_format() != enabled
        {
            inner.db_set.set_legacy_file_format(enabled);
            inner.db_set.c_expire_all();
        }
        inner.db_set.legacy_file_format()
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
                    inner.db_set.c_expire_all();
                    inner.v1_expire_generation += 1;
                }
            }
            session.inner().db_set.writable_schema_flag()
        } else {
            false
        }
    }

    /// Enables or disables extension loading (`sqlite3_enable_load_extension`, loadext.c:833).
    pub fn enable_load_extension(&self, enabled: bool) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.load_ext_enabled = enabled;
        inner.load_ext_sql_enabled = enabled;
        Ok(())
    }

    /// Queries or sets `SQLITE_DBCONFIG_ENABLE_LOAD_EXTENSION` (C API only, main.c:4714).
    pub fn db_config_enable_load_extension(&self, enabled: Option<bool>) -> bool {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return false;
            }
            if let Some(flag) = enabled {
                session.inner_mut().load_ext_enabled = flag;
            }
            session.inner().load_ext_enabled
        } else {
            false
        }
    }

    /// Queries or sets `SQLITE_DBCONFIG_VDBE_TRACE` (`SQLITE_VdbeTrace`, `SQLITE_DEBUG`).
    pub fn db_config_vdbe_trace(&self, enabled: Option<bool>) -> bool {
        if let Ok(mut session) = self.shared.enter() {
            if session.inner().ensure_usable().is_err() {
                return false;
            }
            let mask = sqliters_codegen::consts::SQLITE_VdbeTrace;
            if let Some(flag) = enabled {
                session.inner_mut().db_set.set_c_flag_toggled(mask, flag);
            }
            (session.inner().db_set.c_flags_toggled() & mask) != 0
        } else {
            false
        }
    }

    /// Loads a built-in loadable extension by file path (`sqlite3_load_extension`, loadext.c:800).
    pub fn load_extension(&self, file: &str, proc_name: Option<&str>) -> Result<()> {
        if !sqliters_types::omit::has_load_extension() {
            return Err(SqliteError::new(ErrorCode::Error, "not authorized"));
        }
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        if !inner.load_ext_enabled {
            return Err(SqliteError::new(ErrorCode::Error, "not authorized"));
        }
        load_extension_in_inner(inner, file, proc_name)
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
            inner.db_set.c_expire_all();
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
        if !sqliters_types::omit::has_progress_callback() {
            return Ok(());
        }
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let interval = u32::try_from(period_ops).unwrap_or(0);
        inner.progress.set_handler(interval, handler);
        Ok(())
    }

    /// [`Connection::progress_handler`] for a handler that uses the connection.
    #[doc(hidden)]
    pub fn progress_handler_scoped(
        &self,
        period_ops: i32,
        handler: Option<execution_context::ScopedProgressCallback>,
    ) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let interval = u32::try_from(period_ops).unwrap_or(0);
        inner.progress.set_scoped_handler(interval, handler);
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
        inner.wal_hook = None;
        Ok(())
    }

    /// `sqlite3_wal_hook(db, xCallback, pArg)` (main.c:2556) for a hook that uses the
    /// connection: `hook(session, zDb, nEntry)` runs after the statement that committed the
    /// transaction (`doWalCallbacks`, vdbeapi.c:816, 957) and may run statements on the
    /// session. It replaces the default hook of `sqlite3_wal_autocheckpoint`.
    #[doc(hidden)]
    pub fn wal_hook_scoped(&self, hook: Option<execution_context::ScopedWalHookCallback>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        inner.wal_autocheckpoint_threshold = 0;
        inner.wal_hook = hook;
        Ok(())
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
        #[cfg(feature = "setlk-timeout")]
        {
            let setlk_ms = ms.min(i32::MAX as u64) as i32;
            inner.setlk_timeout = setlk_ms;
            for slot in inner.db_set.slots_mut() {
                if let Some(bt) = slot.btree.as_mut() {
                    bt.set_setlk_timeout(setlk_ms);
                }
            }
        }
        Ok(())
    }

    /// Configures the `SQLITE_ENABLE_SETLK_TIMEOUT` blocking lock timeout and flags
    /// (`sqlite3_setlk_timeout`, `main.c:1909-1934`).
    ///
    /// Passing `ms < -1` returns `ErrorCode::Range`. Passing `0` disables blocking locks;
    /// passing `-1` requests indefinite blocking. `SQLITE_SETLK_BLOCK_ON_CONNECT` (`0x01`)
    /// enables blocking `F_SETLKW` when acquiring the initial `SHARED` lock on database files.
    pub fn setlk_timeout(&self, ms: i32, flags: i32) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        if ms < -1 {
            return Err(SqliteError::new(
                ErrorCode::Range,
                ErrorCode::Range.as_str(),
            ));
        }
        #[cfg(feature = "setlk-timeout")]
        {
            inner.setlk_timeout = ms;
            inner.setlk_flags = flags;
            let b_boc = i32::from((flags & sqliters_types::SQLITE_SETLK_BLOCK_ON_CONNECT) != 0);
            for slot in inner.db_set.slots_mut() {
                if let Some(bt) = slot.btree.as_mut() {
                    bt.set_setlk_timeout(ms);
                    if let Some(file) = bt.pager().backing_file() {
                        let mut arg = b_boc;
                        let _ = file.file_control_int(
                            sqliters_types::SQLITE_FCNTL_BLOCK_ON_CONNECT,
                            &mut arg,
                        );
                    }
                }
            }
        }
        #[cfg(not(feature = "setlk-timeout"))]
        let _ = flags;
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
        #[cfg(feature = "setlk-timeout")]
        {
            inner.setlk_timeout = 0;
            for slot in inner.db_set.slots_mut() {
                if let Some(bt) = slot.btree.as_mut() {
                    bt.set_setlk_timeout(0);
                }
            }
        }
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
        if !sqliters_types::omit::has_incrblob() {
            return Err(SqliteError::new(
                ErrorCode::Error,
                "incremental blob I/O omitted at compile time",
            ));
        }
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
        // sqlite3_file_control(): "else if( fd->pMethods ){ rc = sqlite3OsFileControl(...) }
        // else{ rc = SQLITE_NOTFOUND; }" (an in-memory database has no open file, and
        // memdbFileControl() does not answer SQLITE_FCNTL_PERSIST_WAL)
        if !bt.pager().backing_file_is_open() {
            return Err(SqliteError::new(ErrorCode::NotFound, "not found"));
        }
        if mode < 0 {
            return bt.pager().query_persist_wal(mode);
        }
        bt.pager_mut().set_persist_wal(mode != 0);
        Ok(bt.pager().persist_wal())
    }

    /// test_vfs.c vfs_shmlock: `xShmLock` on the wal-index of `db_name`; the result code.
    #[doc(hidden)]
    /// test_superlock.c: zero the first `n_bytes` of the wal-index of `db_name`; the result code.
    #[doc(hidden)]
    pub fn test_shm_zero_prefix(&self, db_name: &str, n_bytes: usize) -> Result<i32> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let Some(bt) = inner.db_set.find_db_id(db_name)
            .and_then(|id| inner.db_set.slot(id))
            .and_then(|s| s.btree.as_ref())
        else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        Ok(match bt.pager().test_shm_zero_prefix(n_bytes) {
            Ok(()) => 0,
            Err(e) => e.extended_code,
        })
    }

    /// test_vfs.c vfs_set_readmark: `Ok(Ok(Some(mark)))`, `Ok(Ok(None))` when the wal-index is
    /// not mapped, `Ok(Err(rc))` when mapping it failed.
    #[doc(hidden)]
    pub fn test_shm_readmark(&self, db_name: &str, slot: i32, value: Option<u32>) -> Result<std::result::Result<Option<u32>, i32>> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let Some(bt) = inner.db_set.find_db_id(db_name)
            .and_then(|id| inner.db_set.slot(id))
            .and_then(|s| s.btree.as_ref())
        else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        Ok(bt.pager().test_shm_readmark(slot, value).map_err(|e| e.extended_code))
    }

    pub fn test_shm_lock(&self, db_name: &str, ofst: u8, n: u8, exclusive: bool, lock: bool) -> Result<i32> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let Some(bt) = inner.db_set.find_db_id(db_name)
            .and_then(|id| inner.db_set.slot(id))
            .and_then(|s| s.btree.as_ref())
        else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        Ok(match bt.pager().test_shm_lock(ofst, n, exclusive, lock) {
            Ok(()) => 0,
            Err(e) => e.extended_code,
        })
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_RESERVE_BYTES, &n)`: the requested
    /// reserve before the call; an `n` in 0..=255 is then asked for (sqlite3BtreeSetPageSize).
    pub fn file_control_reserve_bytes(&self, db_name: Option<&str>, n: i32) -> Result<i32> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let Some(bt) = id.and_then(|id| inner.db_set.slot_mut(id)).and_then(|s| s.btree.as_mut()) else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        let prev = i32::from(bt.requested_reserve());
        if (0..=255).contains(&n) {
            let _ = bt.set_reserve_wanted(n as u8);
        }
        Ok(prev)
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_NULL_IO, 0)` (`os_unix.c:4179-4183`, trunk `fe0b2bc`):
    /// closes the underlying database OS descriptor without closing the connection.
    pub fn file_control_null_io(&self, db_name: Option<&str>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        }
        .ok_or_else(|| SqliteError::new(ErrorCode::Error, "no such database"))?;
        inner
            .db_set
            .slot(id)
            .and_then(|s| s.btree.as_ref())
            .ok_or_else(|| SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()))?
            .pager()
            .null_io()
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_RESET_CACHE, 0)` (main.c: `sqlite3BtreeClearCache`,
    /// which empties the page cache of a database that has no transaction open).
    pub fn file_control_reset_cache(&self, db_name: Option<&str>) -> Result<()> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let Some(bt) = id.and_then(|id| inner.db_set.slot_mut(id)).and_then(|s| s.btree.as_mut()) else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        if bt.pager().transaction_state() == TransactionState::Open {
            bt.pager_mut().clear_cache();
        }
        Ok(())
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_FILE_POINTER, &pFd)` followed by a change of
    /// `pFd->pMethods` (ext/recover/sqlite3recover.c `recoverInstallWrapper`): the database file
    /// handle is replaced by the one `wrap` builds around it. `false` when there is no such
    /// file.
    pub fn file_control_wrap_file(
        &self,
        db_name: Option<&str>,
        wrap: impl FnOnce(Box<dyn sqliters_vfs::VfsFile>) -> Box<dyn sqliters_vfs::VfsFile>,
    ) -> Result<bool> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let bt = id.and_then(|id| inner.db_set.slot_mut(id)).and_then(|s| s.btree.as_mut());
        Ok(bt.is_some_and(|bt| bt.pager_mut().wrap_db_file(wrap)))
    }

    /// `recoverUninstallWrapper`: the file wrapped by [`Self::file_control_wrap_file`] is put back.
    pub fn file_control_unwrap_file(&self, db_name: Option<&str>) -> Result<bool> {
        let mut session = self.shared.enter()?;
        let inner = session.inner_mut();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let bt = id.and_then(|id| inner.db_set.slot_mut(id)).and_then(|s| s.btree.as_mut());
        Ok(bt.is_some_and(|bt| bt.pager_mut().unwrap_db_file()))
    }

    /// Another handle to this very connection (a copy of the `sqlite3*` pointer): what an
    /// extension keeps when it calls back into the connection later (the user functions of
    /// ext/recover registered on a second connection read the pages of this one).
    #[must_use]
    pub fn share_handle(&self) -> Connection {
        Connection { shared: Arc::clone(&self.shared) }
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_HAS_MOVED, &x)` (`None`: main): the
    /// `fileHasMoved()` answer of the database file, or `None` (SQLITE_NOTFOUND / no b-tree)
    pub fn file_control_has_moved(&self, db_name: Option<&str>) -> Result<Option<bool>> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let file = id.and_then(|id| inner.db_set.slot(id)).and_then(|s| s.btree.as_ref()).and_then(|bt| bt.pager().backing_file());
        Ok(file.and_then(|f| f.has_moved().ok()))
    }

    /// `SQLITE_FCNTL_RBU` (`sqlite3rbu.c:5170`): attaches an RBU bridge to the database's VFS stack.
    #[cfg(feature = "rbu-code")]
    pub(crate) fn file_control_rbu(
        &self,
        db_name: Option<&str>,
        bridge: &Arc<sqliters_vfs::rbu_vfs::RbuVfsBridge>,
    ) -> Result<()> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let Some(file) = id
            .and_then(|id| inner.db_set.slot(id))
            .and_then(|s| s.btree.as_ref())
            .and_then(|bt| bt.pager().backing_file())
        else {
            return Err(SqliteError::new(
                ErrorCode::NotFound,
                ErrorCode::NotFound.as_str(),
            ));
        };
        file.file_control_rbu(bridge)
    }

    /// `SQLITE_FCNTL_RBUCNT` (`sqlite3rbu.c:5196`): counts RBU VFS layers on `db_name` and sets `bNolock`.
    #[cfg(feature = "rbu-code")]
    pub(crate) fn file_control_rbucnt(
        &self,
        db_name: Option<&str>,
        bridge: &Arc<sqliters_vfs::rbu_vfs::RbuVfsBridge>,
    ) -> Result<()> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let Some(file) = id
            .and_then(|id| inner.db_set.slot(id))
            .and_then(|s| s.btree.as_ref())
            .and_then(|bt| bt.pager().backing_file())
        else {
            return Err(SqliteError::new(
                ErrorCode::NotFound,
                ErrorCode::NotFound.as_str(),
            ));
        };
        file.file_control_rbucnt(bridge)
    }

    /// `rbuLockDatabase` (`sqlite3rbu.c:3301-3326`): acquires SHARED then EXCLUSIVE lock on `main`.
    #[cfg(feature = "rbu-code")]
    pub(crate) fn rbu_lock_main_exclusive(&self) -> Result<()> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let Some(file) = inner
            .db_set
            .slot(DatabaseId::MAIN)
            .and_then(|s| s.btree.as_ref())
            .and_then(|bt| bt.pager().backing_file())
        else {
            return Ok(());
        };
        file.lock(sqliters_vfs::LockLevel::Shared)?;
        file.lock(sqliters_vfs::LockLevel::Exclusive)
    }

    /// `rbuDeleteOalFile` (`sqlite3rbu.c:4001-4009`): deletes `path` using the VFS of `main`.
    #[cfg(feature = "rbu-code")]
    pub(crate) fn rbu_vfs_delete(&self, path: &Path) -> Result<()> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        if let Some(bt) = inner
            .db_set
            .slot(DatabaseId::MAIN)
            .and_then(|s| s.btree.as_ref())
        {
            let _ = bt.pager().vfs().delete(path, false);
        }
        Ok(())
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_VFSNAME, &z)` (`None`: main): the stack of
    /// VFS names of the database file ("quota/unix"), or `None` (SQLITE_NOTFOUND).
    #[doc(hidden)]
    pub fn file_control_vfsname(&self, db_name: Option<&str>) -> Result<Option<String>> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let file = id.and_then(|id| inner.db_set.slot(id)).and_then(|s| s.btree.as_ref()).and_then(|bt| bt.pager().backing_file());
        Ok(file.and_then(|f| f.vfs_name_stack()))
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_TEMPFILENAME, &z)` (`None`: main): a new
    /// temporary file name from the VFS of the database file, or `None` (SQLITE_NOTFOUND)
    pub fn file_control_tempfilename(&self, db_name: Option<&str>) -> Result<Option<String>> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let file = id.and_then(|id| inner.db_set.slot(id)).and_then(|s| s.btree.as_ref()).and_then(|bt| bt.pager().backing_file());
        Ok(file.and_then(|f| f.temp_filename()))
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_CHUNK_SIZE, &n)` (`None`: main);
    /// SQLITE_ERROR when the database has no b-tree.
    pub fn file_control_chunk_size(&self, db_name: Option<&str>, size: i32) -> Result<()> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let Some(bt) = id.and_then(|id| inner.db_set.slot(id)).and_then(|s| s.btree.as_ref()) else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        bt.pager().set_chunk_size(size)
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_SIZE_HINT, &n)` (`None`: main): goes to
    /// the database file's xFileControl (main.c sqlite3_file_control); SQLITE_ERROR when the
    /// database has no b-tree, SQLITE_NOTFOUND when the file is not open.
    #[doc(hidden)]
    pub fn file_control_size_hint(&self, db_name: Option<&str>, size: i64) -> Result<()> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let Some(bt) = id.and_then(|id| inner.db_set.slot(id)).and_then(|s| s.btree.as_ref()) else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        let Some(file) = bt.pager().backing_file() else {
            return Err(SqliteError::new(ErrorCode::NotFound, ErrorCode::NotFound.as_str()));
        };
        file.size_hint(size.max(0) as u64)
    }

    /// `sqlite3_file_control(db, zName, op, &int)` for an operation only a VFS shim answers
    /// (main.c sqlite3_file_control): the result code, SQLITE_ERROR for an unknown database,
    /// SQLITE_NOTFOUND when the file has no such file control.
    #[doc(hidden)]
    pub fn file_control_int(&self, db_name: Option<&str>, op: i32, arg: &mut i32) -> Result<i32> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let Some(bt) = id.and_then(|id| inner.db_set.slot(id)).and_then(|s| s.btree.as_ref()) else {
            return Ok(ErrorCode::Error as i32);
        };
        let Some(file) = bt.pager().backing_file() else { return Ok(ErrorCode::NotFound as i32) };
        Ok(match file.file_control_int(op, arg) {
            None => ErrorCode::NotFound as i32,
            Some(Ok(())) => 0,
            Some(Err(e)) => e.extended_code,
        })
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_DATA_VERSION, &iVers)`:
    /// `sqlite3PagerDataVersion()` of the named database (`None`: main); SQLITE_ERROR when
    /// it has no b-tree.
    pub fn file_control_data_version(&self, db_name: Option<&str>) -> Result<u32> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let id = match db_name {
            Some(name) => inner.db_set.find_db_id(name),
            None => Some(DatabaseId::MAIN),
        };
        let Some(bt) = id.and_then(|id| inner.db_set.slot(id)).and_then(|s| s.btree.as_ref()) else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        Ok(bt.pager().raw_data_version())
    }

    /// `sqlite3_file_control(db, zName, SQLITE_FCNTL_EXTERNAL_READER, &iRes)`: 1 when another
    /// process holds a read lock on the database's wal-index, otherwise 0.
    pub fn file_control_external_reader(&self, db_name: &str) -> Result<i32> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let Some(bt) = inner.db_set.find_db_id(db_name)
            .and_then(|id| inner.db_set.slot(id))
            .and_then(|s| s.btree.as_ref())
        else {
            return Err(SqliteError::new(ErrorCode::Error, "SQL logic error"));
        };
        Ok(i32::from(bt.pager().external_wal_reader()?))
    }

    /// `sqlite3_file_control(db, NULL, SQLITE_FCNTL_POWERSAFE_OVERWRITE, &b)` on the main
    /// database file: a negative `b` is replaced by the current flag, otherwise the flag is set.
    pub fn file_control_powersafe_overwrite(&self, b: &mut i32) -> Result<()> {
        let session = self.shared.enter()?;
        let inner = session.inner();
        inner.ensure_usable()?;
        let file = inner
            .db_set
            .slot(DatabaseId::MAIN)
            .and_then(|s| s.btree.as_ref())
            .and_then(|bt| bt.pager().backing_file());
        match file.and_then(|f| f.powersafe_overwrite_mode(b)) {
            Some(r) => r,
            None => Err(SqliteError::new(ErrorCode::NotFound, "unknown operation")),
        }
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
            let bt = inner.db_set.main_btree_mut();
            let mut cur = Box::new(bt.bc_cursor(1, false, false)?);
            if bt.pager().page_count() >= 1 {
                let _ = bt.bc_first(&mut cur);
            }
            let parked = bt.bc_park(&mut cur);
            let hid = inner.register_handle(HandleKind::TestBlob { writable: false });
            inner
                .activity
                .start_with_instances(hid, true, false, vec![main_inst], Vec::new());
            Ok(TestBlobHandle {
                shared: Arc::clone(&self.shared),
                handle_id: Some(hid),
                lease_cursor: Some((main_inst, parked)),
                writable: false,
            })
        }
    }

    /// Injects a one-shot simulated I/O error into the next `finish_activity` / `abort_write_statement`
    /// cleanup path (C: an IO error of the pager's cleanup, `sqlite3VdbeHalt` / `pager_unlock`).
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
            .map(|b| b.open_cursor_count() + b.bc_parked_count())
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
    lease_cursor: Option<(SchemaInstanceId, BcParked)>,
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
                Some((inst, parked)) => {
                    if let Some(slot) = inner.db_set.slot_by_instance_mut(inst)
                        && let Some(ref mut bt) = slot.btree
                    {
                        bt.bc_close_parked(parked);
                    }
                    SmallInstVec::single(inst)
                }
                None => SmallInstVec::single(main_inst),
            };
            inner.finish_activity(
                hid,
                ActivityFinish::ReadDone {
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
    category: Option<StmtCategory>,
    /// Parameter dependencies generated for an Engine LIKE/GLOB virtual-table scan.
    /// `EXPLAIN <stmt>` only: the program C's code generator builds for the statement, when
    /// the port of the generator supports it (its listing is what `EXPLAIN` returns).
    c_explain: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    /// `Vdbe.haveEqpOps` (vdbeapi.c sqlite3_stmt_explain): the program was generated for EXPLAIN
    /// QUERY PLAN, so it holds the OP_Explain opcodes that mode 1 then lists as well.
    c_have_eqp_ops: bool,
    /// The compiled VDBE bytecode program for this statement (see `vdbe_host.rs`).
    c_machine: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    /// The `Vdbe` of the statement while it is not running: kept between executions
    /// (`sqlite3_reset` + `sqlite3_step` run the same `Vdbe` again, `sqlite3VdbeRewind`).
    c_machine_vm: Option<Box<sqliters_vdbe::vdbe::Vdbe>>,
    /// Budget share for the compiled `Program` bytecode (`aOp[]`, `sqlite3VdbeCreate`,
    /// vdbeaux.c:66); returned on drop.
    _program_mem_guard: sqliters_types::membudget::MemGuard,
    /// `Vdbe.aCounter` preserved across generated write executions (`VM_STEP`, `REPREPARE`, `SORT`, ...).
    write_vm_counters: [u32; 9],
    /// Compiled VDBE write/DDL/control program generated for this statement.
    c_machine_write: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    /// SQLITE_SCHEMA retries of the machine's write program in this step
    /// (`sqlite3Step` -> `sqlite3Reprepare`, at most SQLITE_MAX_SCHEMA_RETRY).
    c_write_schema_retries: usize,
    compiled_function_generation: u64,
    compiled_schema_generation: u64,
    compiled_v1_expire_generation: u64,
    compiled_advisory_expire_generation: u64,
    compiled_c_expire_seq: u64,
    /// `sqlite3ExpireStmtsUsingSchema` count of the databases of the program's `btreeMask`
    compiled_c_expire_using: u64,
    op_transaction_db_mask: Option<u32>,
    /// `Mem.uTemp` of each `Vdbe.aVar[]` entry: `VAR_REPREP_*` (vdbeInt.h)
    c_var_rep: Vec<u8>,
    expired: bool,
    c_v1_expired_before_run: bool,
    /// `vdbeapi.c:1453` (`columnMallocFailure`): a `sqlite3_column_*` encoding conversion hit
    /// OOM (`p->rc = SQLITE_NOMEM`), so the next `step`/`reset`/`finalize` reports `NOMEM`
    /// (`SQLITE_ERROR` on V1 `step`, `SQLITE_NOMEM` on `reset`/`finalize`).
    c_column_malloc_failed: bool,
    /// `Vdbe.prepFlags`: the `SQLITE_PREPARE_*` flags the statement was prepared with (also used
    /// when it is prepared again, sqlite3Reprepare: prepare.c:926-934).
    prep_flags: u8,
    c_nested_write_diagnostic: bool,
    c_nested_extended_codes: bool,
    // A bind-triggered generated reprepare may consider a scoped partial-index value.
    c_write_expired_by_binding: bool,
    c_reprepare_count: u32,
    /// `Vdbe.startTime`: when the statement first stepped while SQLITE_TRACE_PROFILE was on.
    profile_start: Option<std::time::Instant>,
    c_reprepare_after_schema_check: bool,
    column_names: Vec<String>,
    /// Names from the current prepare of an ordinary SELECT using column-name flags.
    preserve_prepared_column_names: bool,
    params: Vec<Value>,
    param_text_encodings: Vec<Option<TextEncoding>>,
    /// `sqlite3_bind_zeroblob()`: the length of a parameter held as an unexpanded zero blob
    /// (`MEM_Zero`, `u.nZero`; its `params` slot is an empty blob); 0 for every other value.
    param_zero: Vec<i32>,
    /// `sqlite3_bind_pointer()`: the pointer a parameter holds (its `params` slot is NULL).
    param_ptr: Vec<Option<sqliters_types::RuntimePointer>>,
    named_params: HashMap<String, usize>,
    ignored_fk_parent_tables: Vec<(DatabaseId, String)>,
    unparsed_tail: String,
    lifecycle: StatementLifecycle,
    /// Most recent row yielded by [`Statement::step`] (`sqlite3_column_*` accessors).
    current_row: Option<Row>,
    /// The error of a scan that failed after it had produced rows: reported once the rows
    /// are used up (see `StmtTxTracker::partial_rows`).
    deferred_error: Option<SqliteError>,
    /// Constants frozen by pragma.c at prepare time (flag pragmas and analysis_limit).
    c_prepared_pragma: Option<Box<QueryOutput>>,
    /// default_cache_size changes the cache at prepare; only this cookie is written on step.
    /// C's VACUUM program (`sqlite3Vacuum`), run by the VACUUM lease
    c_vacuum: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    /// C's program of a PRAGMA the no-lock lease runs (journal_mode)
    c_nolock_program: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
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
pub(crate) fn c_list_rows(
    prog: &sqliters_vdbe::vdbeaux::Program,
    enc: TextEncoding,
    trigger_eqp: bool,
) -> Vec<Vec<Value>> {
    let explain = prog.explain.max(1);
    let mut rows = prog.list_with_trigger_eqp(explain, trigger_eqp);
    if explain != 1 || enc == TextEncoding::Utf8 {
        return rows;
    }
    for ((_, op), row) in prog.list_ops_with_trigger_eqp(explain, trigger_eqp).iter().zip(rows.iter_mut()) {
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
/// while the core's own validation rejected the inner statement.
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
        ast_read_db_mask: None,
        column_names: explain_column_names(1),
        max_param,
        named_params,
        ignored_fk_parent_tables: Vec::new(),
    }
}

/// The statement object of a statement C's generator compiled, from its syntax tree only
/// (the machine runs C's program; [`Statement::apply_c_write`] fills in the rest).
fn c_program_artifacts(stmt: Option<Stmt>) -> CompiledArtifacts {
    let mut max_param = 0usize;
    let mut named_params = HashMap::new();
    if let Some(st) = &stmt {
        collect_stmt_params(st, &mut max_param, &mut named_params);
    }
    CompiledArtifacts {
        requires_schema: stmt.as_ref().is_some_and(stmt_requires_schema),
        category: stmt.as_ref().map(classify_stmt_category),
        stmt,
        ast_read_db_mask: None,
        column_names: Vec::new(),
        max_param,
        named_params,
        ignored_fk_parent_tables: Vec::new(),
    }
}

/// The statement object of an INSERT / UPDATE / DELETE that C compiles and the core's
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
        ast_read_db_mask: None,
        column_names: Vec::new(),
        max_param,
        named_params,
        ignored_fk_parent_tables: Vec::new(),
    }
}

/// Statement artifacts for a SELECT compiled by the C codegen port
/// ([`Statement::c_machine_of`] fills in the VDBE program).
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
    /// Databases verified by the legacy compiler when its attached-slot plan must run via AST.
    ast_read_db_mask: Option<u16>,
    column_names: Vec<String>,
    max_param: usize,
    named_params: HashMap<String, usize>,
    ignored_fk_parent_tables: Vec<(DatabaseId, String)>,
}

/// C's prepare of the statement, the first thing a prepare does (sqlite3Prepare -> sqlite3RunParser,
/// prepare.c:741-840): whether the statement reads the schema is where the generator calls
/// sqlite3ReadSchema() (`reads_schema`), the program is the statement's and is handed on to the
/// builders that finish the statement (no second prepare is made).
fn select_schema_use_of(
    inner: &mut ConnectionInner, stmt: &Stmt, sql: &str, bound: Option<&[Value]>,
) -> cgen::SelectSchemaUse {
    inner.c_schema_read_err = None;
    let mut body = stmt;
    while let Stmt::Explain { stmt: nested, .. } = body { body = nested; }
    // (the Btree use and the parameter flags of a SELECT's program decide how the statement
    // runs; those of another statement are not read from here)
    let usage = cgen::select_prepare(inner, sql, bound, matches!(body, Stmt::Pragma { .. }));
    if !matches!(body, Stmt::Select(_)) {
        return cgen::SelectSchemaUse { btree_mask: None, is_reader: None, var_rep: Vec::new(), ..usage };
    }
    usage
}

/// `Mem.uTemp` of `Vdbe.aVar[]` (vdbeInt.h `VAR_REPREP_*`, set by `sqlite3VdbeMakeReady()` from
/// `Parse.aVarRep[]`): the compiled program's own flags; no decision is made here.
fn bind_var_rep(
    programs: [Option<&sqliters_vdbe::vdbeaux::Program>; 3], usage: Option<&cgen::SelectSchemaUse>,
) -> Vec<u8> {
    programs.into_iter().flatten().next().map(|p| p.var_rep.clone())
        .or_else(|| usage.filter(|u| u.btree_mask.is_some()).map(|u| u.var_rep.clone()))
        .unwrap_or_default()
}


#[derive(Default)]
struct VtabReadPrepare {
    machine: Option<sqliters_codegen::PrepareResult>,
}

/// Preserve C's missing-collation and function diagnostics that legacy validation
/// can defer or lose, including the original operator spelling and byte offset.
/// C connects a virtual table while it codes a statement (vtabCallConstructor() from
/// sqlite3ViewGetColumnNames() and sqlite3VtabCallConnect()), the ones the SQL text does not
/// name too: pragma.c's integrity_check connects every virtual table it checks
/// (pragma.c:2230). The port's generator reaches a virtual table through its connected
/// instance: the tables it asked for and did not find (`misses`, not in `tried`) are
/// connected here and the statement is prepared again; a constructor error is the
/// generator's to report then. Returns whether there was one to connect.
pub(crate) fn connect_vtab_misses(
    shared: &Arc<ConnectionShared>,
    inner: &mut ConnectionInner,
    misses: Vec<(usize, String)>,
    tried: &mut Vec<(usize, String)>,
) -> bool {
    let mut any = false;
    for (i_db, table) in misses {
        if tried.contains(&(i_db, table.clone())) || cgen::vtab_constructor_failed(i_db, &table) {
            continue;
        }
        // (sqlite3_declare_vtab() runs the parser, which stops at a pending interrupt)
        let interrupted = inner.default_interrupt_pending(shared);
        // (the constructor's own statements prepare on this connection while the statement being
        // prepared holds the schema objects: the rows a load of C's schema reads are read here,
        // where the connection can be lent to the load, prepare.c:392-404)
        // (the statement that names a virtual table has read the schema by now: sqlite3Init() ran
        // before the generator found the table, and the core's catalog is built from its rows,
        // which the connect looks the table up in)
        let res = inner.c_read_pending_schema_rows().and_then(|()| {
            inner.db_set.c_mark_schemas_loaded();
            inner.ensure_schemas_loaded_for_prepare(false).map(|_| ())
        }).and_then(|()| inner.with_default_exec_ctx(shared, ActivitySummary::default(), |ctx| {
            ctx.stmt_tx.interrupt_vtab_declaration = interrupted;
            crate::vtab::ensure_vtab_connected(ctx, DatabaseId(i_db), &table, true).map(|_| ())
        }));
        if let Err(e) = res {
            cgen::note_vtab_connect_error(i_db, &table, e.extended_code, e.message);
        }
        tried.push((i_db, table));
        any = true;
    }
    any
}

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
        // (the statement was prepared once, first: a missing collating sequence is its error)
        && let Some(usage) = usage
        && let Some(sqliters_codegen::PrepareResult::Error { code, message, offset }) = &*usage.prepared.borrow()
        && *code == sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ
    {
        return Err(SqliteError::with_extended(*code, message.clone())
            .with_offset(if *offset >= 0 { *offset as usize } else { SqliteError::NO_OFFSET }));
    }
    // (this prepare is a run of the generator that is not the statement's: with an authorizer
    // it would be asked a second time, which C does not do - the program run that follows
    // decides the statement and asks it once)
    // (an EXPLAIN is coded once, by `c_explain_of`, which reports C's error itself)
    if matches!(stmt, Some(Stmt::Select(_)))
        && let Some(prepared) = usage.and_then(|u| u.prepared.take())
    {
        // (the statement was prepared once, first: its result is the statement's)
        apply_codegen_pragma_effects(inner)?;
        return match prepared {
            sqliters_codegen::PrepareResult::Error { code, message, offset }
                if code == sqliters_types::extended::SQLITE_ERROR_MISSING_COLLSEQ
                    || message.eq_ignore_ascii_case("wrong number of arguments to function sqlite_compileoption_get()")
                    || message.eq_ignore_ascii_case("wrong number of arguments to function sqlite_compileoption_used()")
                    || message.eq_ignore_ascii_case("no such function: regexp")
                    || message.eq_ignore_ascii_case("wrong number of arguments to function regexp()")
                    || (code == ErrorCode::Error as i32
                        && (message.eq_ignore_ascii_case(
                            "second argument to likelihood() must be a constant between 0.0 and 1.0",
                        ) || message == "ON clause references tables to its right")) =>
            {
                Err(SqliteError::with_extended(code, message)
                    .with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }))
            }
            result => Ok(VtabReadPrepare { machine: Some(result) }),
        };
    }
    // (a SELECT whose one prepare was not made first is prepared by the program run that follows:
    // the statement is never prepared twice, prepare.c sqlite3Prepare)
    let _ = (sql, bound_pattern_values);
    Ok(VtabReadPrepare::default())
}

fn apply_select_schema_use(artifacts: &mut CompiledArtifacts, usage: Option<&cgen::SelectSchemaUse>) {
    if usage.is_some_and(|usage| usage.btree_mask == Some(0)) {
        artifacts.requires_schema = false;
    }
}

/// Use C's result names without changing the execution plan of a legacy read.
fn apply_select_column_names(
    inner: &ConnectionInner,
    artifacts: &mut CompiledArtifacts,
    machine: Option<&sqliters_vdbe::vdbeaux::Program>,
) -> bool {
    use sqliters_codegen::consts::{SQLITE_FullColNames, SQLITE_ShortColNames};

    if inner.db_set.c_flags_toggled() & (SQLITE_FullColNames | SQLITE_ShortColNames) == 0
        || artifacts.category != Some(StmtCategory::Read)
    {
        return false;
    }
    let changed: Option<Vec<bool>> = None;
    // (generateColumnNames: any SELECT, joins and FROM sub-queries included - the `*` of
    // several sources expands to "alias.column" names under full_column_names)
    let Some(Stmt::Select(_)) = artifacts.stmt.as_ref() else {
        return false;
    };

    let names = if let Some(program) = machine {
        vdbe_host::column_names(program)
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
    inner: &mut ConnectionInner, stmt: Option<Stmt>, sql: &str,
) -> Result<Option<(CompiledArtifacts, Arc<sqliters_vdbe::vdbeaux::Program>)>> {
    let mut artifacts = read_artifacts(stmt, Vec::new());
    let Some(program) = vdbe_host::schema_free_read_program(inner, artifacts.stmt.as_ref(), sql, artifacts.max_param)? else {
        return Ok(None);
    };
    artifacts.column_names = vdbe_host::column_names(&program).unwrap_or_default();
    artifacts.requires_schema = false;
    Ok(Some((artifacts, program)))
}

fn refused_read_fallback(
    inner: &mut ConnectionInner,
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
    // (the core's validator refused the SELECT: whether it is valid is decided by C's code
    // generator, for row values, names and every other check of the prepare; a statement it
    // compiles runs its program, one it refuses keeps C's error)
    if error.code != ErrorCode::Error {
        return Ok(None);
    }
    let mut artifacts = read_artifacts(Some(stmt.clone()), Vec::new());
    let Some(program) = vdbe_host::refused_read_program(inner, stmt, sql, artifacts.max_param, bound_values)? else {
        return Ok(None);
    };
    artifacts.column_names = vdbe_host::column_names(&program).unwrap_or_default();
    Ok(Some((artifacts, program)))
}

/// A step of a statement that has no program of C's to run (the core's executor ran these;
/// it is gone, F1.12): the step fails.
fn statement_not_run(stmt: Option<&Stmt>) -> SqliteError {
    let kind = stmt.map_or_else(String::new, |st| {
        let kind = format!("{st:?}");
        match st {
            Stmt::Pragma { name, .. } => format!("Pragma {}", name.to_ascii_lowercase()),
            _ => kind.split(['(', ' ', '{']).next().unwrap_or("").to_owned(),
        }
    });
    SqliteError::new(ErrorCode::Error, format!("not ported: {kind}"))
}

/// `EXPLAIN` of a statement C's generator does not support yet: it fails visibly, the way a
/// statement without a program of C's does (F1.11, F1.12).
fn explain_not_ported(why: &str) -> SqliteError {
    SqliteError::new(ErrorCode::Error, format!("not ported: EXPLAIN {why}"))
}

/// A statement C's generator did not make a program for (the generator reported it as not
/// supported - a part of C the port does not have yet): the prepare fails. (The core's
/// compiler prepared these statements; it is gone, F1.2.) An empty statement has no program.
fn statement_not_prepared(stmt: Option<Stmt>) -> Result<CompiledArtifacts> {
    let Some(st) = &stmt else { return Ok(c_program_artifacts(stmt)) };
    let kind = format!("{st:?}");
    let mut kind = kind.split(['(', ' ', '{']).next().unwrap_or("").to_owned();
    if let Stmt::Pragma { name, .. } = st {
        kind = format!("Pragma {}", name.to_ascii_lowercase());
    }
    Err(SqliteError::new(ErrorCode::Error, format!("not ported: {kind}")))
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
                inner.wal_hook = None;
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
                    // pragma.c:1165: `if( SQLITE_NOMEM==sqlite3BtreeSetPageSize(...) ) sqlite3OomFault(db)`
                    bt.pager_mut().set_pragma_page_size(size)?;
                }
            }
            PrepareEffect::Synchronous { i_db, level } => {
                if let Some(bt) = inner.db_set.slot_mut(DatabaseId(i_db)).and_then(|s| s.btree.as_mut()) {
                    bt.set_synchronous(level);
                }
                apply_all_pragma_pager_flags(inner);
            }
            PrepareEffect::Flags { flags, reset_deferred, reset_schema } => {
                let defaults = sqliters_codegen::Db::new(&sqliters_codegen::NoHost::default()).flags;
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
                        slot.replace_schema(Schema::default());
                    }
                    inner.schema_generation += 1;
                    inner.v1_expire_generation += 1;
                    // sqlite3ResetAllSchemasOfConnection (build.c:687): "db->mDbFlags &=
                    // ~(DBFLAG_SchemaChange|DBFLAG_SchemaKnownOk)": the schema loaded again
                    // is not rolled back with the transaction (corruptN-7.1 .. 7.3)
                    inner.schema_changed_in_tx = false;
                }
            }
        }
    }
    Ok(())
}

#[allow(non_upper_case_globals)]
fn prepare_pragma_program(
    inner: &mut ConnectionInner, usage: Option<&cgen::SelectSchemaUse>, sql: &str,
) -> Result<Option<Box<sqliters_vdbe::vdbeaux::Program>>> {
    // (the statement was prepared once, first: that result is the program)
    let Some(result) = usage.and_then(|u| u.prepared.take()) else { return Ok(None); };
    let _ = sql;
    finish_pragma_prepare(inner, result)
}

/// [`prepare_pragma_program`] for a program the machine runs: the generator also makes
/// sqlite3Pragma's file control call (the core's prepare makes its own otherwise).
fn prepare_machine_pragma_program(
    inner: &mut ConnectionInner, usage: Option<&cgen::SelectSchemaUse>, sql: &str,
) -> Result<Option<Box<sqliters_vdbe::vdbeaux::Program>>> {
    let Some(result) = usage.and_then(|u| u.prepared.take()) else { return Ok(None); };
    let _ = sql;
    finish_pragma_prepare(inner, result)
}

/// The pragma.c programs that write the database header: the PragTyp_HEADER_VALUE setters
/// (`user_version`, `application_id`, `schema_version`), `default_cache_size = N` and
/// `auto_vacuum = N`, and `incremental_vacuum`. C's program is compiled once with its
/// prepare-time effects
/// (`sqlite3BtreeSetCacheSize`, `sqlite3BtreeSetAutoVacuum`, ...) and the machine runs it:
/// a write program when it opens a write transaction, a data-free one otherwise.
fn prepare_header_write_pragma(
    inner: &mut ConnectionInner, stmt: Option<&Stmt>, usage: Option<&cgen::SelectSchemaUse>, sql: &str,
)
    -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>>
{
    let Some(Stmt::Pragma { name, value, .. }) = stmt else { return Ok(None); };
    // (incremental_vacuum: a write transaction and one OP_IncrVacuum step per result row)
    if !(name.eq_ignore_ascii_case("incremental_vacuum")
        || value.is_some()
            && ["user_version", "application_id", "schema_version", "default_cache_size", "auto_vacuum"]
                .iter()
                .any(|n| name.eq_ignore_ascii_case(n)))
    {
        return Ok(None);
    }
    Ok(prepare_machine_pragma_program(inner, usage, sql)?.map(|program| Arc::new(*program)))
}

/// pragma.c's journal_mode program: OP_JournalMode of each database the pragma names, then
/// OP_ResultRow. It runs on the no-lock lease.
fn prepare_nolock_pragma_program(
    inner: &mut ConnectionInner, stmt: Option<&Stmt>, usage: Option<&cgen::SelectSchemaUse>, sql: &str,
)
    -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>>
{
    if !matches!(stmt, Some(Stmt::Pragma { name, .. }) if name.eq_ignore_ascii_case("journal_mode"))
    {
        return Ok(None);
    }
    let Some(program) = prepare_machine_pragma_program(inner, usage, sql)? else { return Ok(None); };
    if sqliters_vdbe::vdbe::unsupported_reason_write(&program).is_some() {
        give_back_prepared(usage, program);
        return Ok(None);
    }
    Ok(Some(Arc::new(*program)))
}

/// `sqlite3Vacuum`: C's VACUUM program (the INTO expression, then OP_Vacuum).
fn prepare_vacuum_program(
    inner: &mut ConnectionInner, stmt: Option<&Stmt>, usage: Option<&cgen::SelectSchemaUse>, sql: &str,
)
    -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>>
{
    if !matches!(stmt, Some(Stmt::Vacuum { .. })) {
        return Ok(None);
    }
    let Some(program) = prepare_pragma_program(inner, usage, sql)? else { return Ok(None); };
    if sqliters_vdbe::vdbe::unsupported_reason_write(&program).is_some() {
        give_back_prepared(usage, program);
        return Ok(None);
    }
    Ok(Some(Arc::new(*program)))
}

/// A builder that does not take the statement's program leaves it for the one that runs it.
fn give_back_prepared(usage: Option<&cgen::SelectSchemaUse>, program: Box<sqliters_vdbe::vdbeaux::Program>) {
    if let Some(u) = usage {
        *u.prepared.borrow_mut() = Some(sqliters_codegen::PrepareResult::Program(program));
    }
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

fn is_function_list_pragma(stmt: Option<&Stmt>) -> bool {
    matches!(stmt, Some(Stmt::Pragma { name, .. }) if name.eq_ignore_ascii_case("function_list"))
}

/// A data-free PRAGMA with multiple frozen rows runs on the C machine in both
/// diagnostic switch states; execution owns progress and runOnlyOnce expiry.
fn prepare_row_pragma(
    inner: &mut ConnectionInner, stmt: Option<&Stmt>, usage: Option<&cgen::SelectSchemaUse>, sql: &str,
)
    -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>>
{
    let defer_query = matches!(stmt, Some(Stmt::Pragma { name, value: None, .. })
        if name.eq_ignore_ascii_case("defer_foreign_keys"));
    let function_list_query = is_function_list_pragma(stmt);
    // The pragmas whose whole program is a frozen row or nothing (pragma.c computes the value
    // while it prepares the statement): the machine runs that program, OP_Expire included.
    let constant_query = matches!(stmt, Some(Stmt::Pragma { name, value, .. })
            if sqliters_codegen::pragma::prepare_constant(name)
                && !(value.is_some() && name.eq_ignore_ascii_case("auto_vacuum")));
    // wal_checkpoint: OP_Checkpoint opens no transaction of its own (sqlite3Checkpoint)
    let checkpoint = matches!(stmt, Some(Stmt::Pragma { name, .. }) if name.eq_ignore_ascii_case("wal_checkpoint"));
    // ATTACH / DETACH (codeAttach): a call of attach.c's sqlite_attach / sqlite_detach and
    // OP_Expire
    // (codeAttach asks the authorizer itself: sqlite3AuthCheck(SQLITE_ATTACH / SQLITE_DETACH))
    let attach = matches!(stmt, Some(Stmt::AttachDatabase { .. } | Stmt::DetachDatabase { .. }));
    // A pragma the build does not know: "No error messages are generated if an unknown pragma
    // is issued" (pragmaLocate() finds nothing; the program does nothing). lock_status is a
    // known pragma only in a SQLITE_TEST build (the `test-diagnostics` feature); the core
    // still answers its own internal pragma.
    // PRAGMA table_info / table_xinfo without a table: the program only expires itself
    let table_info_query = matches!(stmt, Some(Stmt::Pragma { name, value: None, .. })
            if name.eq_ignore_ascii_case("table_info") || name.eq_ignore_ascii_case("table_xinfo"));
    let unknown = matches!(stmt, Some(Stmt::Pragma { name, .. })
            if !sqliters_codegen::pragma::pragma_names().any(|known| known.eq_ignore_ascii_case(name)));
    if !defer_query && !function_list_query && !constant_query && !checkpoint && !attach && !unknown
        && !table_info_query
        && !matches!(stmt, Some(Stmt::Pragma { name, .. }) if name.eq_ignore_ascii_case("database_list") || name.eq_ignore_ascii_case("lock_status") || name.eq_ignore_ascii_case("collation_list") || name.eq_ignore_ascii_case("module_list") || name.eq_ignore_ascii_case("compile_options") || name.eq_ignore_ascii_case("case_sensitive_like") || name.eq_ignore_ascii_case("mmap_size")) {
        return Ok(None);
    }
    let Some(program) = prepare_machine_pragma_program(inner, usage, sql)? else { return Ok(None); };
    if program.btree_mask != 0 || sqliters_vdbe::vdbe::unsupported_reason(&program).is_some() {
        give_back_prepared(usage, program);
        return Ok(None);
    }
    Ok(Some(Arc::new(*program)))
}

fn apply_data_free_program(artifacts: &mut CompiledArtifacts, program: &sqliters_vdbe::vdbeaux::Program) {
    artifacts.category = Some(StmtCategory::Read);
    artifacts.requires_schema = false;
    artifacts.column_names = vdbe_host::column_names(program).unwrap_or_default();
}

#[allow(non_upper_case_globals)]
fn prepare_constant_pragma(
    inner: &mut ConnectionInner, stmt: Option<&Stmt>, usage: Option<&cgen::SelectSchemaUse>, sql: &str,
    row_program: bool,
) -> Result<Option<Box<QueryOutput>>> {
    let Some(Stmt::Pragma { schema, name, value }) = stmt else { return Ok(None); };
    if row_program {
        // (the machine runs C's program; sqlite3Pragma already ran its file control)
        return Ok(None);
    }
    if !inner.authorizer.is_some() {
        let db = match inner.db_set.resolve_schema_or_err(schema.as_deref()) {
            Ok(db) => db,
            Err(error) => {
                // sqlite3Pragma -> sqlite3TwoPartName: "unknown database %T", the qualifier
                // as written (quotes included), at its offset
                let first = usage.and_then(|u| u.prepared.take());
                if let Some(sqliters_codegen::PrepareResult::Error { code, message, offset }) = first
                    && code == error.extended_code
                    && message.starts_with("unknown database ")
                    && let Ok(offset) = usize::try_from(offset)
                {
                    return Err(SqliteError::with_extended(code, message).with_offset(offset));
                }
                return Err(error);
            }
        };
        let value = value.as_ref().map(crate::stmt_class::pragma_to_string);
        // (the generator asked the VFS in the statement's own prepare, once: pragma.c:484-504)
        let answer = match usage {
            Some(u) if u.prepared_first => u.file_control.clone(),
            _ => inner.db_set.pragma_file_control(db, name, value.as_deref())?,
        };
        if let Some(result) = answer {
            return Ok(Some(Box::new(QueryOutput {
                column_names: vec![result.clone()],
                rows: vec![vec![Value::Text(result)]],
            })));
        }
    }
    if name.eq_ignore_ascii_case("function_list") {
        if schema.is_some() {
            // Resolve the qualifier before authorization and preserve its SQL error offset.
            let _ = prepare_pragma_program(inner, usage, sql)?;
        }
        // pragmaFunclistLine emits literal rows as the direct statement is prepared.
        return Ok(Some(Box::new(crate::stmt_class::pragma_function_list(&inner.functions))));
    }
    // (the other constant PRAGMAs: the machine runs pragma.c's program, see prepare_row_pragma)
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

fn creates_temp_table(stmt: &Stmt) -> bool {
    matches!(stmt, Stmt::CreateTable(table)
        if table.temp || table.name.schema.as_deref().is_some_and(|name| name.eq_ignore_ascii_case("temp")))
}

impl ConnectionInner {
    /// The pager savepoint slot a statement that opens its statement journal now takes
    /// (vdbe.c OP_Transaction: `p->iStatement = db->nSavepoint + db->nStatement`, then
    /// `sqlite3BtreeBeginStmt(pBt, p->iStatement)` opens savepoint `iStatement-1`): above the SQL
    /// savepoints and above every statement journal still open, so that a statement a callback
    /// runs inside a running statement (tkt3718) rolls back only its own changes. The statement
    /// journals still open are the pager savepoints beyond the SQL ones.
    fn stmt_journal_slot(&self) -> usize {
        self.savepoints.len().max(self.db_set.max_subsavepoint_depth())
    }

    fn with_exec_ctx<R>(
        &mut self,
        shared: &ConnectionShared,
        summary: ActivitySummary,
        stmt_tx: &mut StmtTxTracker,
        expire_self_only: &mut bool,
        f: impl FnOnce(&mut ExecContext<'_>) -> R,
    ) -> R {
        self.runtime.text_encoding = self.effective_encoding();
        let prepared_functions = stmt_tx.prepared_function_generation
            .and_then(|generation| self.functions.function_registry_at(generation));
        let (c_strict, c_legacy, c_xprofile) = (self.strict_subtype, self.trace_legacy, self.trace_xprofile);
        let mut ctx = ExecContext {
            inner: &mut *self,
            shared,
            uri_enabled: shared.open_options.uri,
            is_connection_readonly: shared.is_readonly,
            prepared_functions,
            strict_subtype: c_strict,
            activity: summary,
            stmt_tx: stmt_tx,
            expire_self_only: expire_self_only,
            trace_legacy: c_legacy,
            trace_xprofile: c_xprofile,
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

    pub(crate) fn end_autocommit_started_reads(&mut self, started_mask: u16, summary: ActivitySummary) {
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

}

/// Outcome of [`Statement::machine_start`].
enum MachineStart {
    /// The machine ran the first step.
    Stepped(Result<StepResult>),
    /// The statement goes to the core's executor; the instances are handed back.
    Fallback(SmallInstVec),
}

impl Statement {
    /// `Mem.uTemp` of `aVar[i]` (0-based): the `VAR_REPREP_*` flags. `sqlite3VdbeMakeReady()`
    /// keeps them only for SQLITE_PREPARE_SAVESQL statements (the V1 prepare API has none).
    fn c_var_rep_of(&self, i: usize) -> u8 {
        if self.mode == PrepareMode::V1 { return 0; }
        self.c_var_rep.get(i).copied().unwrap_or(0)
    }

    /// Any `aVar[]` entry with a nonzero `uTemp` (`sqlite3_transfer_bindings`).
    fn c_any_var_rep(&self) -> bool {
        (0..self.c_var_rep.len()).any(|i| self.c_var_rep_of(i) != 0)
    }

    /// `sqlite3_clear_bindings` (vdbeapi.c:155-185): "if( pVar->uTemp & VAR_REPREP_ANY )
    /// p->expired = 1" for each parameter.
    fn clear_bindings_expires(&self) -> bool {
        (0..self.c_var_rep.len()).any(|i| self.c_var_rep_of(i) & VAR_REPREP_ANY != 0)
    }

    /// The expire check of `vdbeUnbind()` (vdbeapi.c:1757-1763) for a value that is not an
    /// integer (`value` is `None` or a non-integer) and of `sqlite3_bind_int64()`
    /// (vdbeapi.c:1886-1901) for an integer.
    fn expire_for_binding(&mut self, index_1_based: usize, value: Option<&Value>) {
        let flags = self.c_var_rep_of(index_1_based - 1);
        if flags == 0 {
            return;
        }
        let changed = match value {
            Some(Value::Integer(new)) => if flags & VAR_REPREP_ANY != 0 {
                !matches!(&self.params[index_1_based - 1], Value::Integer(old) if old == new)
            } else {
                (0..=1).contains(new) != (flags & VAR_REPREP_WAS01 != 0)
            },
            _ => flags & (VAR_REPREP_ANY | VAR_REPREP_WAS01) != 0,
        };
        if changed {
            self.c_write_expired_by_binding |= !self.expired && self.c_machine_write.is_some();
            self.expired = true;
        }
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

    /// `sqlite3_stmt_explain(pStmt, eMode)` (vdbeapi.c:2160): 0 = normal, 1 = EXPLAIN,
    /// 2 = EXPLAIN QUERY PLAN. Returns the result code: 0, SQLITE_ERROR (1: mode outside 0..2, or
    /// the statement was not prepared with SQLITE_PREPARE_SAVESQL) or SQLITE_BUSY (5: running).
    /// C prepares the statement again with `explain` set (`sqlite3Reprepare`, whose parser
    /// ignores the EXPLAIN keywords of the SQL text: parse.y:173); the parameters stay bound and
    /// `sqlite3_sql()` stays the original text. A failed prepare leaves the statement as it was.
    #[doc(hidden)]
    pub fn c_stmt_explain(&mut self, e_mode: i32) -> i32 {
        if self.c_stmt_isexplain() == e_mode {
            return 0;
        }
        if !(0..=2).contains(&e_mode) {
            return 1;
        }
        if i32::from(self.prep_flags) & sqliters_codegen::consts::SQLITE_PREPARE_SAVESQL == 0 {
            return 1;
        }
        if self.is_busy() {
            return 5;
        }
        // the SQL without the EXPLAIN [QUERY PLAN] of the statement text
        let mut start = 0;
        if let Ok(tokens) = sqliters_syntax::tokenize(&self.raw_sql) {
            let mut it = tokens.iter().peekable();
            if it.peek().is_some_and(|t| t.kind == sqliters_syntax::TokenKind::Explain) {
                start = it.next().map_or(0, |t| t.offset + t.text.len());
                if it.peek().is_some_and(|t| t.kind == sqliters_syntax::TokenKind::Query) {
                    start = it.next().map_or(start, |t| t.offset + t.text.len());
                    if it.peek().is_some_and(|t| t.kind == sqliters_syntax::TokenKind::Plan) {
                        start = it.next().map_or(start, |t| t.offset + t.text.len());
                    }
                }
            }
        }
        let prefix = match e_mode {
            1 => "EXPLAIN ",
            2 => "EXPLAIN QUERY PLAN ",
            _ => "",
        };
        let sql = format!("{prefix}{}", &self.raw_sql[start..]);
        let shared = Arc::clone(&self.shared);
        let prepared = (|| {
            let mut session = shared.enter()?;
            session.inner().ensure_usable()?;
            Statement::prepare_in_session_flags(&shared, session.inner_mut(), &sql, self.mode, self.prep_flags)
        })();
        let mut new = match prepared {
            Ok(new) => new,
            Err(e) => return e.code as i32,
        };
        new.raw_sql = self.raw_sql.clone();
        for (i, v) in self.params.iter().enumerate() {
            if i < new.params.len() {
                new.params[i] = v.clone();
                new.param_text_encodings[i] = self.param_text_encodings[i];
                new.param_zero[i] = self.param_zero[i];
                new.param_ptr[i] = self.param_ptr[i].clone();
            }
        }
        // vdbeapi.c:2159-2172: "v->nMem>=10 && (eMode!=2 || v->haveEqpOps)": no reprepare, the
        // program that holds the OP_Explain opcodes is listed in the other mode as it is;
        // otherwise "v->haveEqpOps = eMode==2"
        let reuse = e_mode != 0 && self.c_have_eqp_ops;
        if reuse && let (Some(old), Some(slot)) = (self.c_explain.as_ref(), new.c_explain.as_mut()) {
            let mut program = (**old).clone();
            program.explain = e_mode as u8;
            program.n_res_column = (12 - 4 * e_mode) as u16;
            *slot = Arc::new(program);
        }
        new.c_have_eqp_ops = if reuse { true } else { e_mode == 2 };
        drop(std::mem::replace(self, new));
        0
    }

    /// Statement-journal flag for DML, exposed to the SQLite test fixture.
    #[doc(hidden)]
    #[cfg(feature = "test-diagnostics")]
    pub fn uses_stmt_journal_for_testing(&self) -> Result<bool> {
        if let Some(program) = self.c_program_for_testing() {
            return Ok(program.uses_stmt_journal);
        }
        Err(SqliteError::misuse("statement journal diagnostics unavailable for this statement"))
    }

    /// `sqlite3_column_text16()` for a live VM result row (`vdbeapi.c:1244`, trunk `fcd110a`):
    /// returns `Some(Some(bytes))` with native UTF-16 bytes through the even-aligned 16-bit NUL
    /// terminator, `Some(None)` if the column is NULL, or `None` if no live VM row is active.
    #[doc(hidden)]
    pub fn column_text16_terminated(&mut self, col_idx: usize) -> Option<Option<Vec<u8>>> {
        let vm = match &self.lifecycle {
            StatementLifecycle::Running(RunningExec::Machine { vm, .. }) => vm.as_ref(),
            StatementLifecycle::Running(RunningExec::ParkedReturningWrite(state)) => state.vm.as_ref(),
            _ => return None,
        };
        let row = vm.result_row();
        let Some(m) = row.get(col_idx) else {
            return Some(None);
        };
        match m.to_utf16_native_terminated() {
            Ok(bytes) => Some(bytes),
            Err(_) => {
                // vdbeapi.c:1453 (`columnMallocFailure`): `p->rc = SQLITE_NOMEM` and return NULL.
                self.c_column_malloc_failed = true;
                Some(None)
            }
        }
    }

    /// `sqlite3_stmt_status(pStmt, op, resetFlg)` for the available execution counters.
    #[doc(hidden)]
    pub fn machine_stmt_status(&mut self, op: usize, reset: bool) -> u32 {
        if let StatementLifecycle::Running(RunningExec::ParkedReturningWrite(state)) =
            &mut self.lifecycle
        {
            let v = state.vm.stmt_status(op, reset);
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
        machine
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
        read_instances: SmallInstVec,
        mapped_program: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
    ) -> MachineStart {
        self.machine_start_inner(hid, shared, inner, read_instances, mapped_program, 0)
    }

    fn machine_start_inner(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        read_instances: SmallInstVec,
        mapped_program: Option<Arc<sqliters_vdbe::vdbeaux::Program>>,
        // sqlite3_step: "while( (rc = sqlite3Step(v))==SQLITE_SCHEMA && cnt++ < SQLITE_MAX_SCHEMA_RETRY )"
        schema_retries: usize,
    ) -> MachineStart {
        let Some(prog) = mapped_program.or_else(|| self.c_machine.clone()) else {
            return MachineStart::Fallback(read_instances);
        };
        let mut vm = match self.c_machine_vm.take() {
            Some(vm) if Arc::ptr_eq(&vm.prog, &prog) => vm,
            _ => Box::new(sqliters_vdbe::vdbe::Vdbe::new(prog)),
        };

        let no_lock = self.category == Some(StmtCategory::NoLockPragma);
        let function_generation = self.compiled_function_generation;
        let (result, pragma_schema_error_offset) =
            vdbe_host::step(inner, shared, hid, &mut vm, (&self.params, &self.param_text_encodings, &self.param_zero, &self.param_ptr), true, &self.raw_sql, function_generation);
        // OP_Expire of this statement ("p->expired = pOp->p2+1"), or of every statement
        if vm.expired_on_reset || vm.expired { self.expired = true; }
        match result {
            Ok(Some(row)) => {
                if vm.prog.uses_vtab() {
                    let keys = vdbe_host::positioned_vtab_keys(inner, &vm);
                    inner.activity.set_vtab_cursors(hid, keys);
                }
                self.lifecycle = StatementLifecycle::Running(RunningExec::Machine {
                    vm,
                    no_lock,
                    read_instances,
                    function_generation,
                });
                MachineStart::Stepped(Ok(StepResult::Row(Row::new(row))))
            }
            Ok(None) => {
                self.c_machine_vm = Some(vm);
                let fin_res = inner.finish_activity(
                    hid,
                    ConnectionInner::machine_activity_finish(no_lock, false, read_instances),
                    shared,
                );
                self.lifecycle = StatementLifecycle::Halted {
                    last_error: fin_res.as_ref().err().cloned(),
                };
                MachineStart::Stepped(fin_res.map(|()| StepResult::Done))
            }
            Err(e) if self.mode == PrepareMode::V1 && !no_lock && e.code == ErrorCode::Schema
                && !vm.has_sort_callback_error() && vm.has_schema_mismatch() =>
            {
                // vdbe.c OP_Transaction: "p->expired = 1; rc = SQLITE_SCHEMA". A statement of
                // sqlite3_prepare() is not prepared again (sqlite3_step reprepares only for
                // SQLITE_SCHEMA, which sqlite3Step returns as SQLITE_ERROR without SAVESQL,
                // vdbeapi.c:848-870, 978-980): the step fails, reset returns SQLITE_SCHEMA.
                self.expired = true;
                self.c_machine_vm = Some(vm);
                // OP_Transaction: "sqlite3ResetOneSchema(db, pOp->p1)": the next prepare reads the
                // schema again (while the read transaction is still open)
                let _ = self.refresh_open_tx_schemas_as_current(inner);
                let _ = inner.finish_activity(
                    hid,
                    ConnectionInner::machine_activity_finish(no_lock, true, read_instances),
                    shared,
                );
                MachineStart::Stepped(Err(self.finish_read_machine_error(inner, e, pragma_schema_error_offset)))
            }
            Err(e) if !no_lock && e.code == ErrorCode::Schema && !vm.has_sort_callback_error()
                && (vm.has_schema_mismatch() || self.mode != PrepareMode::V1) =>
            {
                // SQLITE_SCHEMA from OP_Transaction (the schema cookie or generation is not the
                // one the program was generated for): sqlite3Reprepare, then run again — once.
                // (sqlite3VdbeSwap keeps aCounter and counts the reprepare once, vdbeaux.c:152-153:
                // the compile takes the counters from this machine)
                self.c_machine_vm = Some(vm);
                // vdbe.c OP_Transaction: "sqlite3ResetOneSchema(db, pOp->p1)": the schema whose
                // cookie changed is read again; sqlite3_step then calls sqlite3Reprepare(), which
                // prepares the statement on the new schema (`reprepare_in_open_tx`), and runs it
                // again, at most SQLITE_MAX_SCHEMA_RETRY times (vdbeapi.c sqlite3_step)
                if schema_retries < SQLITE_MAX_SCHEMA_RETRY {
                    // Enter all sharable btrees carefully (btmutex.c:90-136) before refreshing
                    // schemas, repreparing, and retrying, because the initial step may have
                    // entered only `prog.btree_mask` (vdbeaux.c:2125-2142).
                    return inner.with_all_btrees(|inner| {
                        let retry_instances = read_instances.clone();
                        let refreshed = self.refresh_open_tx_schemas_as_current(inner);
                        let _ = inner.finish_activity(
                            hid,
                            ConnectionInner::machine_activity_finish(no_lock, true, read_instances),
                            shared,
                        );
                        let read_instances = retry_instances;
                        if let Err(e) = refreshed.map(|_| ()).and_then(|()| self.reprepare_in_open_tx(inner)) {
                            self.read_io_during_prepare = true;
                            return MachineStart::Stepped(Err(self.finish_read_machine_error(inner, e, None)));
                        }
                        if self.c_machine.is_some() {
                            inner.activity.start_with_instances(hid, self.c_is_reader, false, read_instances.clone(), Vec::new());
                            return self.machine_start_inner(hid, shared, inner, read_instances, None, schema_retries + 1);
                        }
                        MachineStart::Fallback(read_instances)
                    });
                }
                MachineStart::Fallback(read_instances)
            }
            Err(e) => {
                self.c_machine_vm = Some(vm);
                let _ = inner.finish_activity(
                    hid,
                    ConnectionInner::machine_activity_finish(no_lock, true, read_instances),
                    shared,
                );
                MachineStart::Stepped(Err(self.finish_read_machine_error(inner, e, pragma_schema_error_offset)))
            }
        }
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
        if self.mode == PrepareMode::V1 && let Some(offset) = pragma_schema_error_offset {
            error.offset = Some(offset);
            // pragma.c pragmaVtabFilter: the nested `sqlite3_prepare_v2()` failed on this connection,
            // so the connection's own error is the prepare's (message and byte offset); a legacy
            // step reports only the generic code and leaves it there (sqlite3Step, vdbeapi.c)
            inner.record_c_prepare_error(Some(&error));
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
            vdbe_host::step(inner, shared, hid, vm, (&self.params, &self.param_text_encodings, &self.param_zero, &self.param_ptr), false, &self.raw_sql, *function_generation);
        // OP_Expire of this statement ("p->expired = pOp->p2+1"), or of every statement
        if vm.expired_on_reset || vm.expired { self.expired = true; }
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
                    ConnectionInner::machine_activity_finish(no_lock, true, read_instances),
                    shared,
                );
                Err(self.finish_read_machine_error(inner, e, pragma_schema_error_offset))
            }
            _ => {
                let fin_res = inner.finish_activity(
                    hid,
                    ConnectionInner::machine_activity_finish(no_lock, false, read_instances),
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

    /// The program the port of C's virtual machine runs for the statement, if any.
    fn c_machine_of(
        inner: &mut ConnectionInner,
        artifacts: &mut CompiledArtifacts,
        raw_sql: &str,
        is_explain: bool,
        bound_values: Option<&[Value]>,
        prepared_vtab: Option<sqliters_codegen::PrepareResult>,
    ) -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>> {
        // (the machine program of a statement may be generated after sqlite3_prepare returned:
        // the code generator's sqlite3_log calls of one pass only, as for a prepare)
        #[cfg(feature = "test-diagnostics")]
        let capture = sqliters_types::test_diagnostics::begin_codegen_log_capture();
        let res = Self::c_machine_of_logged(
            inner, artifacts, raw_sql, is_explain, bound_values, prepared_vtab,
        );
        #[cfg(feature = "test-diagnostics")]
        if capture {
            sqliters_types::test_diagnostics::end_codegen_log_capture();
        }
        res
    }

    #[allow(clippy::too_many_arguments)]
    fn c_machine_of_logged(
        inner: &mut ConnectionInner,
        artifacts: &mut CompiledArtifacts,
        raw_sql: &str,
        is_explain: bool,
        bound_values: Option<&[Value]>,
        prepared_vtab: Option<sqliters_codegen::PrepareResult>,
    ) -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>> {
        if is_explain || artifacts.category != Some(StmtCategory::Read) {
            return Ok(None);
        }
        // (C's program for the statement; when it is prepared again the values bound so far,
        // which the generator reads where C calls sqlite3VdbeGetBoundValue(): sqlite3Reprepare()
        // sets pParse->pReprepare)
        let program = vdbe_host::machine_program_with_prepare(
            inner, artifacts.stmt.as_ref(), raw_sql, artifacts.max_param, bound_values, prepared_vtab,
        )?;
        let Some(prog) = program else {
            return Ok(None);
        };
        if let Some(names) = vdbe_host::column_names(&prog)
            && (names.len() == artifacts.column_names.len() || artifacts.column_names.is_empty())
        {
            artifacts.column_names = names;
        }
        Ok(Some(prog))
    }



    /// Compiles an INSERT / UPDATE / DELETE / DDL / control statement via the C codegen port.
    /// Returns the compiled VDBE program, propagates any compile error, or returns `None` when
    /// the statement uses another prepare path (e.g., PRAGMA / SELECT).
    fn c_write_of(
        inner: &mut ConnectionInner,
        stmt: Option<&Stmt>,
        raw_sql: &str,
        bound_values: Option<&[Value]>,
        usage: Option<&cgen::SelectSchemaUse>,
    ) -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>> {
        if !matches!(
                stmt,
                Some(
                    Stmt::Insert(_)
                        | Stmt::Update(_)
                        | Stmt::Delete(_)
                        | Stmt::CreateIndex(_)
                        | Stmt::CreateTable(_)
                        | Stmt::DropTable { .. }
                        | Stmt::DropIndex { .. }
                        | Stmt::DropView { .. }
                        | Stmt::DropTrigger { .. }
                        | Stmt::CreateView(_)
                        | Stmt::CreateTrigger(_)
                        | Stmt::CreateTableAs { .. }
                        | Stmt::CreateVirtualTable { .. }
                        | Stmt::Analyze(_)
                        | Stmt::Reindex(_)
                        | Stmt::AlterTable { .. }
                        | Stmt::Begin { .. }
                        | Stmt::Commit
                        | Stmt::Rollback { .. }
                        | Stmt::Savepoint(_)
                        | Stmt::Release(_)
                )
            ) && !vdbe_host::is_optimize_pragma(stmt)
        {
            return Ok(None);
        }
        // (the statement was prepared once, first: that result is the first compile)
        let mut first = usage.and_then(|u| u.prepared.take().map(|r| (r, u.schema_loaded)));
        let mut compile = |inner: &mut ConnectionInner| {
            vdbe_host::machine_write_program(inner, stmt, raw_sql, bound_values, first.take())
        };
        let (mut route, mut loaded) = compile(inner);
        // An error that sets Parse.checkSchema (a missing table or column, ...) makes
        // sqlite3Prepare call schemaIsValid: another connection may have changed the schema
        // since this catalogue was read, and the statement is then prepared once more.
        if sqliters_codegen::peek_check_schema()
            && !inner.c_schema_valid_checked
            && inner.c_schema_valid_check()?
        {
            (route, loaded) = compile(inner);
        }
        match route {
            vdbe_host::WriteRoute::NoProgram => Ok(None),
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

    /// The statement as the core knows it once C's program decides it (see
    /// [`Self::c_write_of`]): result column names (RETURNING) and parameters are C's, and the
    /// engine's compiled forms are dropped.
    fn apply_c_write(artifacts: &mut CompiledArtifacts, prog: &sqliters_vdbe::vdbeaux::Program) {
        // (the core's compiled program goes: its fast write paths run before the machine)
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
    /// yet (the core's own listing is then used), or C's compile error.
    fn c_explain_of(
        inner: &mut ConnectionInner,
        stmt: Option<&Stmt>,
        raw_sql: &str,
        bound_values: Option<&[Value]>,
        usage: Option<&cgen::SelectSchemaUse>,
    ) -> Result<Option<Arc<sqliters_vdbe::vdbeaux::Program>>> {
        let Some(Stmt::Explain { .. }) = stmt else {
            return Ok(None);
        };
        // (the statement was prepared once, first: its result is the listing)
        let explain = match usage.and_then(|u| u.prepared.take()) {
            Some(prepared) => cgen::explain_of_result(prepared, raw_sql),
            None => match bound_values {
                None => cgen::c_explain(inner, raw_sql),
                Some(values) => cgen::c_explain_bound(inner, raw_sql, values),
            },
        };
        match explain {
            cgen::CExplain::Program(p) => Ok(Some(p)),
            cgen::CExplain::Unsupported(why) => Err(explain_not_ported(why)),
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
        let prep = if mode == PrepareMode::V2 { sqliters_codegen::consts::SQLITE_PREPARE_SAVESQL as u8 } else { 0 };
        Self::prepare_in_session_flags(shared, inner, sql, mode, prep)
    }

    /// sqlite3LockAndPrepare() with `prepFlags` (prepare.c:871-939; recursion check trunk 0fe0bc3).
    pub(crate) fn prepare_in_session_flags(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        sql: &str,
        mode: PrepareMode,
        prep: u8,
    ) -> Result<Self> {
        if let Err(err) = shared.recursion.enter_prepare() {
            inner.record_c_prepare_error(Some(&err));
            return Err(err);
        }
        struct PrepareRecursionGuard<'a>(&'a db_set::RecursionState);
        impl Drop for PrepareRecursionGuard<'_> {
            fn drop(&mut self) {
                self.0.leave_prepare();
            }
        }
        let _rec_guard = PrepareRecursionGuard(&shared.recursion);
        let _prep_flags = cgen::PrepFlagsScope::enter(prep);
        let mut result = Self::prepare_in_session_scoped(shared, inner, sql, mode);
        match &mut result {
            Ok(stmt) => {
                stmt.prep_flags = prep;
            }
            Err(e)
                if e.code == ErrorCode::NoMem
                    && shared.in_vfs_callback.load(Ordering::SeqCst) =>
            {
                // malloc.c:836-841 (`sqlite3OomFault`) & wal.c:2397: an OOM during a nested
                // `sqlite3_prepare` inside an active VFS callback (e.g. `walvfs-3.2` `xWrite`
                // during `PRAGMA wal_checkpoint`) leaves `db->mallocFailed = 1` and sets
                // `isInterrupted = 1` until `nVdbeExec == 0`.
                shared.malloc_failed.store(true, Ordering::SeqCst);
                inner.active_interrupt_flag.store(true, Ordering::SeqCst);
            }
            Err(_) => {}
        }
        result
    }

    /// sqlite3Prepare(): `db->pParse` is set for the whole preparation (prepare.c:733-734) and
    /// restored when the parse object is reset (prepare.c:627-628); the callbacks of the prepare
    /// (authorizer, collation_needed, xBestIndex, xConnect) run in between.
    fn prepare_in_session_scoped(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        sql: &str,
        mode: PrepareMode,
    ) -> Result<Self> {
        inner.db_set.c_parse_enter();
        let result = Self::prepare_in_session_parsing(shared, inner, sql, mode);
        inner.db_set.c_parse_leave();
        result
    }

    fn prepare_in_session_parsing(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        sql: &str,
        mode: PrepareMode,
    ) -> Result<Self> {
        // tokenize.c:616–617 clears interruptions only when no VM is active.
        inner.clear_idle_interrupt(shared);
        inner.authorizer.clear_panic();
        // (sqlite3Prepare: sqlite3VtabUnlockList) The virtual tables the new program uses
        // (its `P4_VTAB` operands) are noted for it.
        inner.unlock_and_reap_vtabs(shared);
        let (program, prev_stmt) = inner.db_set.vtab_registry_mut().begin_program();
        let _vtab_errors = cgen::VtabConnectErrorsScope::enter();
        // (C connects a virtual table the generator meets as it codes the statement -
        // vtabCallConstructor(), sqlite3VtabEponymousTableInit() - and goes on: the generator's
        // host does, `CgenHost::vtab_connect_once`; the statement is coded once)
        let result = Self::prepare_program_in_session(shared, inner, sql, mode);
        let registry = inner.db_set.vtab_registry_mut();
        registry.enter_stmt(prev_stmt);
        match result.as_ref().ok().and_then(|stmt| stmt.handle_id) {
            Some(handle) => registry.adopt_program(program, handle.0),
            None => registry.release_stmt(program),
        }
        // sqlite3RunParser(): a failed prepare is logged, with the SQL from the start of the
        // statement ("%s in \"%s\"", pParse->zErrMsg, pParse->zTail)
        if let Err(e) = &result
            && cgen::prep_flags() as i32 & sqliters_codegen::consts::SQLITE_PREPARE_DONT_LOG == 0
        {
            sqliters_types::log::log(e.extended_code, || format!("{} in \"{sql}\"", e.message));
        }
        result
    }

    fn prepare_program_in_session(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        sql: &str,
        mode: PrepareMode,
    ) -> Result<Self> {
        inner.c_schema_valid_checked = false;
        let _ = sqliters_codegen::take_check_schema();
        let result = match Self::compile_in_session(shared, inner, sql, mode) {
            // sqlite3Prepare(): "if( pParse->checkSchema && db->init.busy==0 ){
            // schemaIsValid(pParse); }" - a schema another connection changed is reset
            // (SQLITE_SCHEMA) and sqlite3LockAndPrepare() prepares the statement again
            r if sqliters_codegen::take_check_schema()
                && !inner.c_schema_valid_checked
                && inner.c_schema_valid_check()? =>
            {
                drop(r);
                Self::compile_in_session(shared, inner, sql, mode)
            }
            r => r,
        };
        // (the rows the loads of this prepare read are not kept past it)
        inner.db_set.c_drop_all_kept_schema_rows();
        // prepare.c:821–842 clears the diagnostic on success and copies the parser error otherwise.
        inner.record_c_prepare_error(result.as_ref().err());
        result
    }

    fn compile_in_session(
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
        sql: &str,
        mode: PrepareMode,
    ) -> Result<Self> {
        // `EXPLAIN <stmt>` that the core's parser rejects, while C's parser and code
        // generator (the port) handle it: the listing (or the error) is C's. The statement
        // object is then built around a stand-in parse tree; only C's program is listed.
        let mut rejected_explain_use: Option<cgen::SelectSchemaUse> = None;
        // C's schema-load state (DB_SchemaLoaded) when this prepare starts
        let c_unloaded = inner.db_set.c_any_schema_unloaded();
        // (a database with a b-tree whose schema is not loaded: the load of the catalogue is due)
        let c_unloaded_bt = inner.db_set.slots().iter().any(|s| s.btree.is_some() && !s.c_loaded);
        inner.db_set.c_note_encoding_fixed();
        inner.db_set.set_c_prepare_unloaded(c_unloaded);
        let _ = cgen::take_c_temp_opened();
        let _ = cgen::take_c_rowest_clamped();
        let _ = cgen::take_c_pragma_effects();
        let (stmt_opt, tail) = match parse_one_for_prepare_limited(sql, inner.db_set.function_arg_limit()) {
            Ok(x) => x,
            Err(e) => {
                if !cgen::is_explain(sql) {
                    // A statement the core's parser rejects: when C's parser (the port)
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
                    if let (cgen::CExplain::Error { code, message, offset }, tail_ofs, loaded) = result {
                        if loaded {
                            // C's sqlite3ReadSchema() loaded the schemas before the error
                            inner.db_set.c_mark_schemas_loaded();
                        }
                        // (tokenize.c sqlite3RunParser: `pParse->zTail = zSql` where the parser stopped)
                        let ce = SqliteError::with_extended(code, message).with_tail(tail_ofs.min(sql.len()));
                        return Err(ce.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }));
                    }
                    return Err(e);
                }
                let (prepared, tail_ofs, loaded, reads_schema) = cgen::c_prepare_read(inner, sql, None);
                apply_codegen_pragma_effects(inner)?;
                if matches!(prepared, sqliters_codegen::PrepareResult::Program(_)) {
                    // (the prepare is the statement's: its program is the listing, see `c_explain_of`)
                    rejected_explain_use = Some(cgen::prepared_use(prepared, reads_schema, loaded));
                    let (stand_in, _) = parse_one("EXPLAIN SELECT 1")?;
                    (stand_in, &sql[tail_ofs.min(sql.len())..])
                } else {
                    match cgen::explain_of_result(prepared, sql) {
                        cgen::CExplain::Error { code, message, offset } => {
                            if loaded {
                                // C's sqlite3ReadSchema() loaded the schemas before the error
                                inner.db_set.c_mark_schemas_loaded();
                            }
                            let ce = SqliteError::with_extended(code, message).with_tail(tail_ofs.min(sql.len()));
                            return Err(ce.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }));
                        }
                        cgen::CExplain::Unsupported(why) => return Err(explain_not_ported(why)),
                        cgen::CExplain::Program(_) => unreachable!("a program stays prepared"),
                    }
                }
            }
        };
        let consumed_len = sql.len().saturating_sub(tail.len());
        let mut raw_sql = sql[..consumed_len].to_owned();
        let unparsed_tail = tail.to_owned();
        // SQLITE_TESTCTRL_IMPOSTER: C prepares a CREATE TABLE with db->init.busy set; the
        // parser links the table into the schema (sqlite3EndTable) and codes nothing, so
        // sqlite3_prepare() returns no statement.
        let stmt_opt = match (stmt_opt, inner.db_set.imposter) {
            (Some(Stmt::CreateTable(ct)), Some((db_id, on, tnum))) => {
                match cgen::c_prepare(inner, &raw_sql).0 {
                    sqliters_codegen::PrepareResult::Error { code, message, offset } => {
                        let ce = SqliteError::with_extended(code, message);
                        return Err(ce.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }));
                    }
                    sqliters_codegen::PrepareResult::Unsupported(why) if why != "empty statement" => {
                        return Err(SqliteError::new(ErrorCode::Internal, format!("imposter table: generator: {why}")));
                    }
                    _ => {
                        let slot = inner.db_set.slot_mut(db_id)
                            .ok_or_else(|| SqliteError::misuse("database slot closed"))?;
                        schema::link_imposter_table(&mut slot.schema, &ct, tnum, on as u8)?;
                        inner.schema_generation += 1;
                        raw_sql.clear();
                        None
                    }
                }
            }
            (stmt_opt, _) => stmt_opt,
        };

        inner.c_schema_read_err = None;
        let select_schema_use = match (&stmt_opt, rejected_explain_use) {
            (_, Some(usage)) => Some(usage),
            (Some(st), None) => Some(select_schema_use_of(inner, st, &raw_sql, None)),
            (None, None) => {
                // (tokenize.c:616: sqlite3RunParser() stops at the first token of an empty
                // statement, a comment or ";" too when an interrupt is pending)
                if inner.default_interrupt_pending(shared)
                    && let (sqliters_codegen::PrepareResult::Error { code, message, offset }, ..) =
                        cgen::c_prepare_read(inner, &raw_sql, None)
                {
                    let ce = SqliteError::with_extended(code, message);
                    return Err(ce.with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }));
                }
                None
            }
        };
        if let Some(e) = inner.c_schema_read_err.take() {
            return Err(e);
        }
        // C limits the height of expression trees (sqlite3ExprCheckHeight), the depth of its
        // parser stack ("Recursion limit"), the terms of a compound SELECT, the host parameters,
        // the size of the program and the length of the SQL: these errors are the result of the
        // one prepare of the statement (sqlite3RunParser, tokenize.c), made first above.
        if let Some(usage) = select_schema_use.as_ref()
            && let Some(sqliters_codegen::PrepareResult::Error { code, message, offset }) = &*usage.prepared.borrow()
            && (message == "Recursion limit"
                || message.starts_with("Expression tree is too large")
                || message == "too many terms in compound SELECT"
                || message.starts_with("variable number must be between")
                || message == "too many SQL variables"
                || message == "too many schema objects"
                || *code == sqliters_codegen::sqliteint::SQLITE_NOMEM
                || *code & 0xff == sqliters_codegen::sqliteint::SQLITE_TOOBIG
                || message.contains("string or blob too big"))
        {
            let ce = SqliteError::with_extended(*code, message.clone());
            return Err(ce.with_offset(if *offset >= 0 { *offset as usize } else { SqliteError::NO_OFFSET }));
        }
        // (whether the statement reads the schema is where the generator calls sqlite3ReadSchema():
        // an EXPLAIN of a PRAGMA on a TEMP database that is not open fails before that call)
        let needs_schema = select_schema_use.as_ref().is_some_and(|usage| usage.reads_schema);
        // A statement that writes sqlite_stat1: C's in-memory statistics and the core's may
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
        // (the statement's one prepare failed while it initialised the schema: its error is the
        // result, check_c_prepare_error reports it; a second load here would run after
        // DBFLAG_EncodingFixed was set by the first one's callback, prepare.c:327-345)
        let c_prepare_failed = select_schema_use
            .as_ref()
            .is_some_and(|u| matches!(&*u.prepared.borrow(), Some(sqliters_codegen::PrepareResult::Error { .. })));
        let c_schema_loaded = select_schema_use.as_ref().is_some_and(|u| u.schema_loaded);
        let c_reads_schema = needs_schema;
        let c_first_load = c_reads_schema && c_unloaded && (!c_prepare_failed || c_schema_loaded);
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
            // prepare.c:432-445, 513-520: DB_SchemaLoaded is set only when sqlite3Init()
            // succeeded, not when the schema load itself failed (e.g. SQLITE_CORRUPT).
            if !c_prepare_failed || c_schema_loaded {
                inner.db_set.c_mark_schemas_loaded();
            }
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
        if needs_schema && !c_prepare_failed && c_unloaded_bt
        {
            let _ = inner.ensure_schemas_loaded_for_prepare(false)?;
            inner.db_set.publish_loaded_shared_schemas();
        }

        let VtabReadPrepare { machine: mut prepared_vtab } =
            check_c_prepare_error(inner, stmt_opt.as_ref(), select_schema_use.as_ref(), &raw_sql, None)?;

        if c_first_load {
            // sqlite3Init() -> sqlite3AnalysisLoad() on fresh schema objects
            inner.db_set.c_note_stats(false);
        }

        // `EXPLAIN <stmt>`: C's listing (or C's compile error) when the port of C's code
        // generator supports the statement; "not ported: EXPLAIN ..." otherwise (F1.11).
        if !select_schema_use.as_ref().is_some_and(|u| u.prepared.borrow().is_some()) {
            // (the effects of the statement's own prepare, made first, are the statement's)
            let _ = cgen::take_c_temp_opened();
            let _ = cgen::take_c_rowest_clamped();
            let _ = cgen::take_c_pragma_effects();
        }
        let c_explain = {
            let result = Self::c_explain_of(inner, stmt_opt.as_ref(), &raw_sql, None, select_schema_use.as_ref());
            apply_codegen_pragma_effects(inner)?;
            result?
        };
        let c_row_pragma = prepare_row_pragma(inner, stmt_opt.as_ref(), select_schema_use.as_ref(), &raw_sql)?;
        let mut c_prepared_pragma = prepare_constant_pragma(
            inner, stmt_opt.as_ref(), select_schema_use.as_ref(), &raw_sql, c_row_pragma.is_some(),
        )?;
        let c_vacuum = prepare_vacuum_program(inner, stmt_opt.as_ref(), select_schema_use.as_ref(), &raw_sql)?;
        let c_nolock_program = prepare_nolock_pragma_program(inner, stmt_opt.as_ref(), select_schema_use.as_ref(), &raw_sql)?;
        let c_header_write = prepare_header_write_pragma(inner, stmt_opt.as_ref(), select_schema_use.as_ref(), &raw_sql)?;
        let (c_header_write, c_header_data_free) = match c_header_write {
            Some(program) if program.read_only => (None, Some(program)),
            program => (program, None),
        };
        if cgen::take_c_temp_opened() && !inner.db_set.is_temp_open() {
            let enc = inner.effective_encoding();
            inner.db_set.ensure_temp_open(enc, inner.writable_schema)?;
        }
        for (i_db, t) in cgen::take_c_rowest_clamped() {
            if let Some(slot) = inner.db_set.slot_mut(DatabaseId(i_db)) {
                slot.c_rowest_tables.insert(t);
            }
        }

        // Compile INSERT / UPDATE / DELETE / DDL via the C codegen port (its error is the prepare error).
        let c_write = Self::c_write_of(inner, stmt_opt.as_ref(), &raw_sql, None, select_schema_use.as_ref());
        if cgen::take_c_temp_opened() && !inner.db_set.is_temp_open() {
            let enc = inner.effective_encoding();
            inner.db_set.ensure_temp_open(enc, inner.writable_schema)?;
        }
        for (i_db, t) in cgen::take_c_rowest_clamped() {
            if let Some(slot) = inner.db_set.slot_mut(DatabaseId(i_db)) {
                slot.c_rowest_tables.insert(t);
            }
        }
        let c_write = c_write?;

        // (C's generator compiled the statement and the machine runs its program: the
        // engine's compile of it is not needed - F1.2)
        let c_compiled_write = c_write.is_some();
        // (sqlite3Pragma / sqlite3Attach / sqlite3Detach / sqlite3Vacuum and an EXPLAIN that
        // C lists: the machine runs C's program, the core's compile is not needed either)
        let c_compiled_other = match &stmt_opt {
            Some(Stmt::Explain { .. }) => c_explain.is_some(),
            Some(Stmt::Pragma { .. } | Stmt::AttachDatabase { .. } | Stmt::DetachDatabase { .. } | Stmt::Vacuum { .. }) => true,
            _ => false,
        };
        let try_compile =
            |_inner: &mut ConnectionInner, stmt_opt: Option<Stmt>| -> Result<CompiledArtifacts> {
                if c_compiled_write || c_compiled_other || matches!(stmt_opt, Some(Stmt::Select(_))) {
                    return Ok(c_program_artifacts(stmt_opt));
                }
                statement_not_prepared(stmt_opt)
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
                crate::stmt_class::dtrace_xfer_decision_of_failed_compile(
                    ins,
                    &inner.db_set,
                    inner.foreign_keys,
                    inner.count_changes,
                );
            }
        };
        // Compile SELECT via the C codegen port; its compile error is the prepare error.
        let schema_free_fallback = std::cell::RefCell::new(None);
        let row_case_fallback = std::cell::RefCell::new(None);
        let refused_write = std::cell::RefCell::new(None);
        let c_read_decides = |inner: &mut ConnectionInner, stmt: Option<Stmt>, err: SqliteError| -> Result<CompiledArtifacts> {
            if err.code == ErrorCode::Error && err.message.starts_with("no such table:")
                && select_schema_use.as_ref().is_some_and(|usage| usage.btree_mask == Some(0))
                && let Some((artifacts, program)) = schema_free_read_fallback(inner, stmt.clone(), &raw_sql)?
            {
                schema_free_fallback.replace(Some(program));
                return Ok(artifacts);
            }
            if let Some((artifacts, program)) =
                refused_read_fallback(inner, stmt.as_ref(), &raw_sql, None, &err)?
            {
                row_case_fallback.replace(Some(program));
                return Ok(artifacts);
            }
            if err.code == ErrorCode::Error
                && let Some(program) = vdbe_host::refused_write_program(inner, stmt.as_ref(), &raw_sql)?
            {
                refused_write.replace(Some(program));
                return Ok(write_artifacts(stmt));
            }
            if !matches!(stmt, Some(Stmt::Select(_))) {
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
        // (a parenthesized FROM list of several terms is C's SF_NestedFrom subquery: C's
        // program runs it)
        let nested_from_artifacts = match &stmt_opt {
            Some(st @ Stmt::Select(sel))
                if select_has_right_join_using(sel)
                    || (raw_sql.contains('(') && sqliters_syntax::sql_has_nested_from(&raw_sql)) =>
            {
                let probe = read_artifacts(stmt_opt.clone(), Vec::new());
                match vdbe_host::nested_from_read_program(inner, st, &raw_sql, probe.max_param, prepared_vtab.take()) {
                    Ok(Some(prog)) => {
                        let names = vdbe_host::column_names(&prog).unwrap_or_default();
                        row_case_fallback.replace(Some(prog));
                        Some(Ok(read_artifacts(stmt_opt.clone(), names)))
                    }
                    Ok(None) => None,
                    Err(e) => Some(Err(e)),
                }
            }
            _ => None,
        };
        let mut artifacts = match nested_from_artifacts.unwrap_or_else(|| try_compile(inner, stmt_opt.clone())) {
            Ok(a) => a,
            // CREATE VIRTUAL TABLE with an unknown module: C compiles the statement and fails
            // at OP_VCreate, after OP_ParseSchema changed the schema; in autocommit mode
            // sqlite3RollbackAll() then resets all schemas (the core fails at prepare).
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
            // (C compiles the statement: an error of the core's own validation is the
            // engine's defect, not a reason for EXPLAIN to fail)
            Err(err) if c_explain.is_some() && err.code == ErrorCode::Error => {
                explain_artifacts(stmt_opt.clone())
            }
            // (C compiled the statement and the machine runs C's program: the core's own
            // rejection does not count)
            Err(_) if c_write.is_some() => write_artifacts(stmt_opt.clone()),
            Err(err)
                if needs_schema
                    && err.code == ErrorCode::Error
                    && sqliters_codegen::peek_check_schema()
                    && !inner.c_schema_valid_checked =>
            {
                // Cached schema might be stale due to an external writer: check on-disk cookies once!
                if inner.c_schema_valid_check()? {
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

        // (an INSERT / UPDATE / DELETE the core refused and C's generator compiled)
        let c_write = c_write.or_else(|| refused_write.into_inner()).or(c_header_write);
        if !inner.db_set.is_temp_open()
            && artifacts.stmt.as_ref().is_some_and(creates_temp_table)
        {
            // sqlite3StartTable reads the TEMP schema before opening its Btree
            // in sqlite3BeginWriteOperation. Preparing the DDL creates no table.
            let encoding = inner.effective_encoding();
            let temp = inner.db_set.ensure_temp_open(encoding, inner.writable_schema)?;
            temp.schema.loaded = true;
        }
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

        let c_machine = if let Some(program) = c_row_pragma.or(c_header_data_free)
        {
            apply_data_free_program(&mut artifacts, &program);
            Some(program)
        } else if let Some(program) = row_case_fallback.into_inner() {
            Some(program)
        } else {
            // (a read PRAGMA's program is the statement's first prepare)
            let prepared_vtab = prepared_vtab.or_else(|| select_schema_use.as_ref().and_then(|u| u.prepared.take()));
            Self::c_machine_of(inner, &mut artifacts, &raw_sql, c_explain.is_some(), None, prepared_vtab)?
                .or_else(|| schema_free_fallback.into_inner())
        };
        apply_prepared_pragma(&mut artifacts, &mut c_prepared_pragma, None);
        if let Some(prog) = &c_write
            && artifacts.category != Some(StmtCategory::Control)
        {
            Self::apply_c_write(&mut artifacts, prog);
        }

        // vdbeaux.c:66 (`sqlite3VdbeCreate`) & prepare.c:892 (`sqlite3VdbeMakeReady`):
        // charge the real Program (`aOp[]`) and Vdbe (`aMem[]`/`apCsr[]`/`aVar[]`/`rt[]`)
        // buffers to the process memory budget so OOM / faultsim during prepare returns
        // SQLITE_NOMEM cleanly. Done before registering the handle so OOM leaves no handle.
        let program_mem_guard = if let Some(prog) =
            c_explain.as_ref().or(c_machine.as_ref()).or(c_write.as_ref())
        {
            sqliters_types::membudget::charge(
                prog.memory_used().max(1),
                sqliters_types::membudget::Kind::Heap,
            )
            .map_err(|_| SqliteError::new(ErrorCode::NoMem, "out of memory"))?
        } else {
            sqliters_types::membudget::MemGuard::none()
        };
        let c_machine_vm = if let Some(prog) = c_machine.as_ref().or(c_explain.as_ref()) {
            Some(Box::new(sqliters_vdbe::vdbe::Vdbe::try_new(Arc::clone(prog))?))
        } else {
            None
        };

        let hid = inner.register_handle(HandleKind::Statement);
        apply_select_schema_use(&mut artifacts, select_schema_use.as_ref());
        let preserve_prepared_column_names =
            apply_select_column_names(inner, &mut artifacts, c_machine.as_deref());
        let c_is_reader = c_explain.as_ref().or(c_machine.as_ref()).or(c_write.as_ref())
            .map(|p| p.b_is_reader).or_else(|| select_schema_use.as_ref().and_then(|u| u.is_reader))
            .unwrap_or(artifacts.category.is_some_and(|c| c != StmtCategory::NoLockPragma));
        let c_var_rep = bind_var_rep(
            [c_explain.as_ref(), c_machine.as_ref(), c_write.as_ref()].map(|p| p.map(|b| &**b)),
            select_schema_use.as_ref(),
        );
        let op_transaction_db_mask = compute_op_transaction_db_mask(
            &artifacts,
            select_schema_use.as_ref(),
            c_machine.as_deref(),
            c_write.as_deref(),
        );
        let c_btree_mask = [c_explain.as_deref(), c_machine.as_deref(), c_write.as_deref()]
            .into_iter().flatten().fold(0, |m, p| m | p.btree_mask);
        let stmt = Self {
            shared: Arc::clone(shared),
            handle_id: Some(hid),
            mode,
            raw_sql,
            stmt: artifacts.stmt,
            requires_schema: artifacts.requires_schema,
            read_io_during_prepare: false,
            c_is_reader,
            compiled_defer_fks: inner.db_set.c_defer_foreign_keys(),
            category: artifacts.category,
            c_explain,
            c_have_eqp_ops: false,
            c_machine,
            c_machine_vm,
            _program_mem_guard: program_mem_guard,
            write_vm_counters: [0; 9],
            c_machine_write: c_write,
            c_write_schema_retries: 0,
            compiled_function_generation: inner.functions.function_generation(),
            compiled_schema_generation: inner.schema_generation,
            compiled_v1_expire_generation: inner.v1_expire_generation,
            compiled_advisory_expire_generation: inner.advisory_expire_generation,
            compiled_c_expire_seq: inner.db_set.c_expire_seq(),
            compiled_c_expire_using: inner.db_set.c_expire_using_stamp(c_btree_mask),
            op_transaction_db_mask,
            c_var_rep,
            expired: false,
            c_v1_expired_before_run: false,
            c_column_malloc_failed: false,
            prep_flags: 0,
            c_nested_write_diagnostic: false,
            c_nested_extended_codes: true,
            c_write_expired_by_binding: false,
            c_reprepare_count: 0,
            profile_start: None,
            c_reprepare_after_schema_check: false,
            column_names: artifacts.column_names,
            preserve_prepared_column_names,
            params: vec![Value::Null; artifacts.max_param],
            param_text_encodings: vec![None; artifacts.max_param],
            param_zero: vec![0; artifacts.max_param],
            param_ptr: vec![None; artifacts.max_param],
            named_params: artifacts.named_params,
            ignored_fk_parent_tables: artifacts.ignored_fk_parent_tables,
            unparsed_tail,
            lifecycle: StatementLifecycle::Ready,
            current_row: None,
            deferred_error: None,
            c_prepared_pragma,
            c_vacuum,
            c_nolock_program,
        };
        inner.register_live_stmt(hid, stmt.live_stmt_row(), stmt.budgeted_mem_used());
        #[cfg(feature = "stmt-scanstatus")]
        if let Some(prog) = stmt.compiled_program() {
            shared
                .live_scan_programs
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(hid.0, prog);
        }
        Ok(stmt)
    }

    /// Exact tracked `MemGuard` bytes currently owned by this statement (`SQLITE_DBSTATUS_STMT_USED`).
    fn budgeted_mem_used(&self) -> usize {
        let prog = self._program_mem_guard.tracked_bytes();
        let vm = match &self.lifecycle {
            StatementLifecycle::Running(RunningExec::Machine { vm, .. }) => vm.budgeted_bytes(),
            StatementLifecycle::Running(RunningExec::ParkedReturningWrite(state)) => {
                state.vm.budgeted_bytes()
            }
            _ => self.c_machine_vm.as_ref().map_or(0, |vm| vm.budgeted_bytes()),
        };
        prog + vm
    }

    fn live_stmt_row(&self) -> sqliters_types::StmtVtabRow {
        let (counters, mem) = match &self.lifecycle {
            StatementLifecycle::Running(RunningExec::Machine { vm, .. }) => {
                (&vm.a_counter, vm.memory_used())
            }
            StatementLifecycle::Running(RunningExec::ParkedReturningWrite(state)) => {
                (&state.vm.a_counter, state.vm.memory_used())
            }
            _ => match self.c_machine_vm.as_ref() {
                Some(vm) => (&vm.a_counter, vm.memory_used()),
                None => (
                    &self.write_vm_counters,
                    self.c_machine
                        .as_ref()
                        .or(self.c_machine_write.as_ref())
                        .or(self.c_explain.as_ref())
                        .map_or(0, |p| p.memory_used()),
                ),
            },
        };
        let reprep = if counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_REPREPARE] == 0 {
            self.c_reprepare_count
        } else {
            counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_REPREPARE]
        };
        sqliters_types::StmtVtabRow {
            sql: if self.mode == PrepareMode::V2 || !self.raw_sql.is_empty() {
                Some(self.raw_sql.clone())
            } else {
                None
            },
            ncol: self.column_names.len() as i32,
            ro: i32::from(self.c_stmt_readonly()),
            busy: i32::from(self.is_busy()),
            nscan: counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_FULLSCAN_STEP] as i32,
            nsort: counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_SORT] as i32,
            naidx: counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_AUTOINDEX] as i32,
            nstep: counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP] as i32,
            reprep: reprep as i32,
            run: counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_RUN] as i32,
            mem: i32::try_from(mem).unwrap_or(i32::MAX),
        }
    }

    fn sync_live_stmt(&self, inner: &mut ConnectionInner) {
        if let Some(hid) = self.handle_id {
            let budget = self.budgeted_mem_used();
            if let StatementLifecycle::Running(RunningExec::Machine { vm, .. }) = &self.lifecycle {
                // Fast in-place update while stepping rows: avoids cloning `raw_sql` and
                // rebuilding the full `StmtVtabRow` on every `SQLITE_ROW`.
                inner.update_live_stmt_counters(hid, &vm.a_counter, vm.memory_used(), Some(budget), true);
                return;
            }
            inner.update_live_stmt(hid, self.live_stmt_row(), budget);
        }
    }

    /// Compiled VDBE program for `bytecode()` / `tables_used()` (`vdbevtab.c`).
    pub(crate) fn compiled_program(&self) -> Option<Arc<sqliters_vdbe::vdbeaux::Program>> {
        self.c_explain
            .as_ref()
            .or(self.c_machine.as_ref())
            .or(self.c_machine_write.as_ref())
            .cloned()
    }

    /// Stable connection-unique handle id of this statement (matches `trace_v2` `stmt` id).
    #[doc(hidden)]
    #[inline]
    pub fn handle_id_raw(&self) -> Option<u64> {
        self.handle_id.map(|h| h.0)
    }

    /// `sqlite3_stmt_scanstatus_v2()` (`vdbeapi.c:2624-2771`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
    #[cfg(feature = "stmt-scanstatus")]
    pub fn scanstatus_v2(&self, i_scan: i32, op: i32, flags: i32) -> Option<ScanStatusValue> {
        self.compiled_program()?.scanstatus_v2(i_scan, op, flags)
    }

    /// `sqlite3_stmt_scanstatus()` (`vdbeapi.c:2776-2783`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
    #[cfg(feature = "stmt-scanstatus")]
    pub fn scanstatus(&self, i_scan: i32, op: i32) -> Option<ScanStatusValue> {
        self.scanstatus_v2(i_scan, op, 0)
    }

    /// `sqlite3_stmt_scanstatus_reset()` (`vdbeapi.c:2788-2796`, `SQLITE_ENABLE_STMT_SCANSTATUS`).
    #[cfg(feature = "stmt-scanstatus")]
    pub fn scanstatus_reset(&self) {
        if let Some(prog) = self.compiled_program() {
            prog.scanstatus_reset();
        }
    }

    /// Raw `ScanStatus` debug record at `idx` (`test1.c:2530`, `-flags {complex debug}`).
    #[cfg(feature = "stmt-scanstatus")]
    #[doc(hidden)]
    pub fn scanstatus_debug_entry(&self, idx: i32) -> Option<ScanStatus> {
        let i = usize::try_from(idx).ok()?;
        self.compiled_program()?.a_scan.get(i).cloned()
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

    /// invokeProfileCallback: once a statement that started under profiling stops, db->xProfile
    /// gets its text and SQLITE_TRACE_PROFILE its time.
    fn invoke_profile_callback(&mut self, inner: &mut ConnectionInner) {
        let Some(start) = self.profile_start.take() else { return };
        let nanos = i64::try_from(start.elapsed().as_nanos()).unwrap_or(i64::MAX);
        let _ = inner.call_profile_hook(&self.raw_sql, nanos);
        if inner.trace_v2_mask() & TRACE_PROFILE != 0 {
            let expanded = self.trace_expanded_sql();
            #[cfg(feature = "normalize")]
            let normalized = self.normalized_sql().unwrap_or_default();
            let text = execution_context::TraceStmtText {
                sql: &self.raw_sql,
                expanded: &expanded,
                #[cfg(feature = "normalize")]
                normalized: &normalized,
            };
            let _ = inner.call_trace_v2(TraceV2Event::Profile { stmt: self.handle_id.map_or(0, |h| h.0), nanos, text });
        }
    }

    /// The number standing for this statement in trace events.
    fn trace_stmt_id(&self) -> u64 {
        self.handle_id.map_or(0, |h| h.0)
    }

    /// `sqlite3_expanded_sql(pStmt)` as a trace_v2 callback reads it (the text itself when no
    /// parameter is bound).
    fn trace_expanded_sql(&self) -> std::borrow::Cow<'_, str> {
        // (vdbetrace.c:104 appends the text through the `StrAccum`: C's NULL for a text of `aLimit[LENGTH]` bytes or more)
        if self.params.is_empty() && self.raw_sql.len() < self.connection_length_limit() {
            std::borrow::Cow::Borrowed(self.raw_sql.as_str())
        } else {
            std::borrow::Cow::Owned(self.expanded_sql().unwrap_or_default())
        }
    }

    /// `sqlite3_expanded_sql(pStmt)`: the statement text with each host parameter replaced by
    /// a literal of its bound value (sqlite3VdbeExpandSql).
    pub fn expanded_sql(&self) -> Option<String> {
        expand_sql_z(&self.raw_sql, &self.params, &self.param_zero, &self.named_params, false, self.connection_length_limit())
    }

    /// `sqlite3_normalized_sql(pStmt)` (`vdbeapi.c:2307`, `tokenize.c:786`,
    /// `SQLITE_ENABLE_NORMALIZE`): return the normalized SQL string for this prepared statement.
    #[cfg(feature = "normalize")]
    pub fn normalized_sql(&self) -> Option<String> {
        let prog = self.compiled_program();
        let dbl = prog.as_deref().map_or(&[][..], |p| p.dblquote_strs.as_slice());
        Some(sqliters_codegen::tokenize::sqlite3_normalize(&self.raw_sql, dbl))
    }

    /// `db->aLimit[SQLITE_LIMIT_LENGTH]` of the statement's connection: the largest string an
    /// `sqlite3_str_new(db)` buffer may hold.
    pub fn connection_length_limit(&self) -> usize {
        usize::try_from(self.shared.mirror_length_limit.load(Ordering::Relaxed)).unwrap_or(0)
    }

    /// `sqlite3_stmt_status(pStmt, op, resetFlg)`: the statement's `Vdbe.aCounter[op]`
    /// (FULLSCAN_STEP 1 ... FILTER_HIT 8), cleared after it is read when `reset` is set.
    /// SQLITE_STMTSTATUS_MEMUSED (99) is the bytes the statement's program and registers occupy
    /// (vdbeapi.c:2233-2243 counts what `sqlite3VdbeDelete()` frees); unknown ops report 0.
    pub fn stmt_status(&mut self, op: i32, reset: bool) -> i32 {
        if op == 99 {
            let used = match self.c_machine_vm.as_ref() {
                Some(vm) => vm.memory_used(),
                None => self.c_machine.as_ref().or(self.c_machine_write.as_ref()).map_or(0, |p| p.memory_used()),
            };
            return i32::try_from(used).unwrap_or(i32::MAX);
        }
        let Some(idx) = usize::try_from(op).ok().filter(|i| (1..=8).contains(i)) else {
            return 0;
        };
        let counters: &mut [u32; 9] = match self.c_machine_vm.as_mut() {
            Some(vm) => &mut vm.a_counter,
            None => &mut self.write_vm_counters,
        };
        let mut v = counters[idx];
        if idx == sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_REPREPARE && v == 0 {
            v = self.c_reprepare_count;
        }
        if reset {
            counters[idx] = 0;
            if idx == sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_REPREPARE {
                self.c_reprepare_count = 0;
            }
        }
        v as i32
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
            || self.compiled_c_expire_using != inner.db_set.c_expire_using_stamp(self.program_btree_mask())
            || self.compiled_advisory_expire_generation != inner.advisory_expire_generation
    }

    /// `inner.refresh_open_tx_schemas()` for this statement's own `OP_Transaction`: the reset it
    /// causes expires the other statements that use the database, not this one
    /// (vdbe.c 4387 `sqlite3ResetOneSchema(db, pOp->p1, p)`, build.c:661 `pExcept`).
    fn refresh_open_tx_schemas_as_current(&mut self, inner: &mut ConnectionInner) -> Result<bool> {
        let mask = self.program_btree_mask();
        let in_sync = self.compiled_c_expire_using == inner.db_set.c_expire_using_stamp(mask);
        let res = inner.refresh_open_tx_schemas();
        // sqlite3ResetOneSchema (build.c:651-668): a database a running statement uses is
        // not reset now (sqlite3VdbeSchemaInUse, bPendingSchemaReset): nothing expires
        let in_use = self.handle_id.map_or(0, |hid| {
            let sum = inner.activity.summary_excluding(hid, &inner.db_set);
            u32::from(sum.other_read_db_mask | sum.other_write_db_mask)
        });
        inner.db_set.c_expire_reset_wanted(in_use);
        if in_sync {
            self.compiled_c_expire_using = inner.db_set.c_expire_using_stamp(mask);
        }
        res
    }

    /// `p->btreeMask` of the statement's program.
    fn program_btree_mask(&self) -> u32 {
        [self.c_explain.as_deref(), self.c_machine.as_deref(), self.c_machine_write.as_deref()]
            .into_iter().flatten().fold(0, |m, p| m | p.btree_mask)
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

    /// Whether the next step first resets the statement (vdbeapi.c: a statement in
    /// `VDBE_HALT_STATE` is reset by `sqlite3_step`, and `sqlite3VdbeReset` moves its error to the
    /// connection when `p->pc>=0`).
    #[doc(hidden)]
    pub fn c_step_autoreset_transfers_diagnostic(&self) -> bool {
        matches!(self.lifecycle, StatementLifecycle::Halted { .. }) && !self.c_v1_expired_before_run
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

    /// Name of result column `col_idx` (`sqlite3_column_name`).
    #[inline]
    pub fn column_name(&self, col_idx: usize) -> Option<&str> {
        self.column_names.get(col_idx).map(String::as_str)
    }

    /// Most recent row produced by [`Self::step`] (`Some` while paused on `StepResult::Row`).
    #[inline]
    pub fn current_row(&self) -> Option<&Row> {
        self.current_row.as_ref()
    }

    /// Number of columns in the current result row (`sqlite3_data_count`).
    #[inline]
    pub fn data_count(&self) -> usize {
        self.current_row.as_ref().map_or(0, Row::len)
    }

    /// Fundamental storage class of column `col_idx` in the current row (`sqlite3_column_type`).
    #[inline]
    pub fn column_type(&self, col_idx: usize) -> StorageClass {
        self.current_row
            .as_ref()
            .map_or(StorageClass::Null, |r| r.column_type(col_idx))
    }

    /// Column `col_idx` of the current row as 32-bit signed integer (`sqlite3_column_int`).
    #[inline]
    pub fn column_int(&self, col_idx: usize) -> i32 {
        self.current_row
            .as_ref()
            .map_or(0, |r| r.column_int(col_idx))
    }

    /// Column `col_idx` of the current row as 64-bit signed integer (`sqlite3_column_int64`).
    #[inline]
    pub fn column_int64(&self, col_idx: usize) -> i64 {
        self.current_row
            .as_ref()
            .map_or(0, |r| r.column_int64(col_idx))
    }

    /// Column `col_idx` of the current row as 64-bit IEEE float (`sqlite3_column_double`).
    #[inline]
    pub fn column_double(&self, col_idx: usize) -> f64 {
        self.current_row
            .as_ref()
            .map_or(0.0, |r| r.column_double(col_idx))
    }

    /// Column `col_idx` of the current row as UTF-8 text (`sqlite3_column_text`, lossy for
    /// invalid UTF-8; use [`Self::column_text_bytes`] for lossless raw bytes).
    #[inline]
    pub fn column_text(&self, col_idx: usize) -> Option<String> {
        self.current_row
            .as_ref()
            .and_then(|r| r.column_text(col_idx))
    }

    /// Column `col_idx` of the current row as lossless SQL TEXT bytes (`sqlite3_column_text`
    /// preserving `Value::RawText` without `U+FFFD` corruption, `C-47`).
    #[inline]
    pub fn column_text_bytes(&self, col_idx: usize) -> Option<std::borrow::Cow<'_, [u8]>> {
        self.current_row
            .as_ref()
            .and_then(|r| r.column_text_bytes(col_idx))
    }

    /// Byte length of column `col_idx` in the current row (`sqlite3_column_bytes`).
    #[inline]
    pub fn column_bytes(&self, col_idx: usize) -> usize {
        self.current_row
            .as_ref()
            .map_or(0, |r| r.column_bytes(col_idx))
    }

    /// Column `col_idx` of the current row as raw bytes (`sqlite3_column_blob`).
    #[inline]
    pub fn column_blob(&self, col_idx: usize) -> Option<std::borrow::Cow<'_, [u8]>> {
        self.current_row
            .as_ref()
            .and_then(|r| r.column_blob(col_idx))
    }

    /// Raw [`Value`] reference for column `col_idx` in the current row (`sqlite3_column_value`).
    #[inline]
    pub fn column_value(&self, col_idx: usize) -> Option<&Value> {
        self.current_row
            .as_ref()
            .and_then(|r| r.column_value(col_idx))
    }

    /// Declared column type string (`sqlite3_column_decltype`) for result column `col_idx`, if
    /// the column directly references a table or virtual table column.
    pub fn column_decltype(&self, col_idx: usize) -> Option<String> {
        if !sqliters_types::omit::has_decltype() {
            return None;
        }
        // generateColumnTypes (select.c): the COLNAME_DECLTYPE of C's program
        if let Some(prog) = self.c_machine.as_deref() {
            return vdbe_host::column_decltypes(prog).into_iter().nth(col_idx).flatten();
        }
        None
    }

    /// Origin database name (`sqlite3_column_database_name`, `vdbeapi.c:1681`) for result
    /// column `col_idx`. Available when built with the `column-metadata` feature.
    pub fn column_database_name(&self, col_idx: usize) -> Option<String> {
        #[cfg(feature = "column-metadata")]
        if let Some(prog) = self.c_machine.as_deref() {
            return vdbe_host::column_meta_slot(prog, col_idx, sqliters_vdbe::vdbeaux::COLNAME_DATABASE);
        }
        let _ = col_idx;
        None
    }

    /// Origin table name (`sqlite3_column_table_name`, `vdbeapi.c:1696`) for result column
    /// `col_idx`. Available when built with the `column-metadata` feature.
    pub fn column_table_name(&self, col_idx: usize) -> Option<String> {
        #[cfg(feature = "column-metadata")]
        if let Some(prog) = self.c_machine.as_deref() {
            return vdbe_host::column_meta_slot(prog, col_idx, sqliters_vdbe::vdbeaux::COLNAME_TABLE);
        }
        let _ = col_idx;
        None
    }

    /// Origin column name (`sqlite3_column_origin_name`, `vdbeapi.c:1711`) for result column
    /// `col_idx`. Available when built with the `column-metadata` feature.
    pub fn column_origin_name(&self, col_idx: usize) -> Option<String> {
        #[cfg(feature = "column-metadata")]
        if let Some(prog) = self.c_machine.as_deref() {
            return vdbe_host::column_meta_slot(prog, col_idx, sqliters_vdbe::vdbeaux::COLNAME_COLUMN);
        }
        let _ = col_idx;
        None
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
            self.param_zero[index] = 0;
            self.param_ptr[index] = None;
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
        self.param_zero[index] = 0;
        self.param_ptr[index] = None;
        self.params[index] = value;
        Ok(())
    }

    fn set_bound_text(&mut self, index_1_based: usize, text: &str, settings: BindingSettings) -> Result<()> {
        self.check_bind_index(index_1_based)?;
        self.expire_for_binding(index_1_based, None);
        let index = index_1_based - 1;
        self.check_bind_size(index, text.len(), settings.length_limit)?;
        self.param_text_encodings[index] = Some(settings.encoding);
        self.param_zero[index] = 0;
        self.param_ptr[index] = None;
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
            self.param_zero[i] = 0;
            self.param_ptr[i] = None;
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
            && (!self.shared.gate_busy.load(Ordering::Acquire)
                // a callback binds a statement while its own thread holds the connection
                // (sqlite3_bind_*() under `db->mutex`): only statement-local state changes
                || (LENT_BIND_DEPTH.with(std::cell::Cell::get) > 0
                    && is_conn_active_on_current_thread(self.shared.conn_id)))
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
        // C keeps the value as `MEM_Zero` + `u.nZero` and allocates no buffer for the zeros:
        // the slot holds an empty blob and the length goes into `param_zero`.
        self.bind_unchecked_size(index_1_based, Value::Blob(Vec::new()))?;
        self.param_zero[index_1_based - 1] = i32::try_from(n).unwrap_or(i32::MAX);
        Ok(self)
    }

    /// `sqlite3_bind_pointer()`: a parameter that holds a typed pointer (a NULL that carries it
    /// to the functions and virtual tables that ask for its type with
    /// `sqlite3_value_pointer()`).
    pub fn bind_pointer(&mut self, index_1_based: usize, pointer: sqliters_types::RuntimePointer) -> Result<&mut Self> {
        self.bind_unchecked_size(index_1_based, Value::Null)?;
        self.param_ptr[index_1_based - 1] = Some(pointer);
        Ok(self)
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

    /// Binds `NULL` to a 1-based parameter (`sqlite3_bind_null`).
    #[inline]
    pub fn bind_null(&mut self, index_1_based: usize) -> Result<&mut Self> {
        self.bind(index_1_based, Value::Null)
    }

    /// Binds a 32-bit signed integer to a 1-based parameter (`sqlite3_bind_int`).
    #[inline]
    pub fn bind_int(&mut self, index_1_based: usize, value: i32) -> Result<&mut Self> {
        self.bind(index_1_based, Value::Integer(i64::from(value)))
    }

    /// Binds a 64-bit signed integer to a 1-based parameter (`sqlite3_bind_int64`).
    #[inline]
    pub fn bind_int64(&mut self, index_1_based: usize, value: i64) -> Result<&mut Self> {
        self.bind(index_1_based, Value::Integer(value))
    }

    /// Binds a 64-bit IEEE float to a 1-based parameter (`sqlite3_bind_double`).
    #[inline]
    pub fn bind_double(&mut self, index_1_based: usize, value: f64) -> Result<&mut Self> {
        self.bind(index_1_based, Value::real(value))
    }

    /// Binds raw bytes as a BLOB to a 1-based parameter (`sqlite3_bind_blob`).
    #[inline]
    pub fn bind_blob(&mut self, index_1_based: usize, bytes: impl Into<Vec<u8>>) -> Result<&mut Self> {
        self.bind(index_1_based, Value::Blob(bytes.into()))
    }

    /// Binds raw UTF-8 bytes as SQL TEXT without lossy `U+FFFD` conversion (`sqlite3_bind_text`, `C-47`).
    #[inline]
    pub fn bind_raw_text(&mut self, index_1_based: usize, bytes: impl Into<Vec<u8>>) -> Result<&mut Self> {
        self.bind(index_1_based, Value::from_utf8_or_raw(bytes.into()))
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

    /// `sqlite3_transfer_bindings(pFromStmt, pToStmt)` (vdbeapi.c:2113-2128, deprecated) with
    /// `sqlite3TransferBindings()` (vdbeapi.c:2086-2098): moves every binding of `from` into
    /// `to` (`sqlite3VdbeMemMove`: the source is left NULL). `SQLITE_ERROR` (1) when the
    /// statements have a different number of parameters, else `SQLITE_OK` (0). A statement
    /// whose plan depends on bound values (`uTemp != 0`) is expired.
    pub fn transfer_bindings(from: &mut Statement, to: &mut Statement) -> i32 {
        if from.params.len() != to.params.len() {
            return 1;
        }
        // sqlite3_transfer_bindings (vdbeapi.c:2107-2116)
        if to.c_any_var_rep() {
            to.expired = true;
        }
        if from.c_any_var_rep() {
            from.expired = true;
        }
        for i in 0..from.params.len() {
            to.params[i] = std::mem::replace(&mut from.params[i], Value::Null);
            to.param_text_encodings[i] = from.param_text_encodings[i].take();
            to.param_zero[i] = std::mem::take(&mut from.param_zero[i]);
            to.param_ptr[i] = from.param_ptr[i].take();
        }
        0
    }

    /// Clears all bound parameters to `NULL` (`sqlite3_clear_bindings`).
    ///
    /// Matches C `vdbeapi.c:sqlite3_clear_bindings`: enters the connection gate, does **not**
    /// require `Ready` state (`Ok(())` in `Ready`, `Running`, and `Halted`), and does **not**
    /// reset execution position, close cursors, or end active `ActivityTracker` leases.
    pub fn clear_bindings(&mut self) -> Result<()> {
        if self.can_fast_bind() {
            if self.clear_bindings_expires() { self.expired = true; }
            self.params.fill(Value::Null);
            self.param_text_encodings.fill(None);
            self.param_zero.fill(0);
            self.param_ptr.fill(None);
            return Ok(());
        }
        let shared = Arc::clone(&self.shared);
        let session = shared.enter()?;
        session.inner().ensure_usable()?;
        if self.clear_bindings_expires() { self.expired = true; }
        self.params.fill(Value::Null);
        self.param_text_encodings.fill(None);
        self.param_zero.fill(0);
        self.param_ptr.fill(None);
        Ok(())
    }

    /// vdbeaux.c:3611-3637 `sqlite3VdbeReset`: "If the VDBE has been run even partially, then
    /// transfer the error code and error message from the VDBE into the main database
    /// structure" (`p->pc>=0`; `sqlite3VdbeTransferError`, or `db->errCode = p->rc` when there
    /// is no message). A statement that never executed an instruction leaves the connection's
    /// error alone.
    fn transfer_c_cleanup_diagnostic(
        inner: &mut ConnectionInner,
        started: bool,
        result: &Result<()>,
    ) {
        if started {
            inner.transfer_c_read_error(result.as_ref().err());
        }
    }

    /// Resets execution back to `Ready` while preserving bound parameter values (`sqlite3_reset`).
    ///
    /// Surfaces any error recorded on the prior `step()` or encountered while halting/committing
    /// active execution (`sqlite3VdbeReset`), while leaving the statement rewound to `Ready`
    /// .
    /// [`Statement::reset`] on a connection a callback is lent (`sqlite3_reset()` under `db->mutex`).
    pub(crate) fn reset_lent(&mut self, shared: &Arc<ConnectionShared>, inner: &mut ConnectionInner) -> Result<()> {
        self.c_write_schema_retries = 0;
        self.deferred_error = None;
        if self.profile_start.is_some() {
            self.invoke_profile_callback(inner);
        }
        self.reset_in_session(shared, inner)
    }

    pub fn reset(&mut self) -> Result<()> {
        self.current_row = None;
        self.c_write_schema_retries = 0;
        self.deferred_error = None;
        if self.profile_start.is_some() {
            // sqlite3_reset: checkProfileCallback
            let shared = Arc::clone(&self.shared);
            let mut session = shared.enter()?;
            self.invoke_profile_callback(session.inner_mut());
        }
        if !self.c_column_malloc_failed
            && (matches!(self.lifecycle, StatementLifecycle::Ready)
                || (self.category != Some(StmtCategory::Read)
                    && matches!(self.lifecycle, StatementLifecycle::Halted { last_error: None })))
            && self.can_fast_bind()
        {
            self.lifecycle = StatementLifecycle::Ready;
            self.c_v1_expired_before_run = false;
            return Ok(());
        }
        let shared = Arc::clone(&self.shared);
        let was_running = matches!(self.lifecycle, StatementLifecycle::Running(_));
        let mask = if was_running { None } else { Some(0) };
        let mut session = shared.enter_with_btree_mask(mask)?;
        let res = self.reset_in_session(&shared, session.inner_mut());
        drop(session);
        #[cfg(feature = "unlock-notify")]
        if was_running && shared.mirror_autocommit.load(Ordering::Acquire) {
            sqliters_types::unlock_notify::connection_unlocked(shared.conn_id);
        }
        res
    }

    fn reset_in_session(
        &mut self,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<()> {
        let Some(hid) = self.handle_id else {
            return Err(SqliteError::misuse("statement already finalized"));
        };
        self.current_row = None;
        // (sqlite3VdbeRewind: pc = -1) whether the statement ran an instruction, `p->pc>=0`
        let unstarted = std::mem::take(&mut self.c_v1_expired_before_run);
        let col_oom = std::mem::take(&mut self.c_column_malloc_failed);
        if let StatementLifecycle::Running(RunningExec::ParkedReturningWrite(state)) = &self.lifecycle {
            self.write_vm_counters = state.vm.a_counter;
        }
        inner.ensure_usable()?;

        let prev = std::mem::replace(&mut self.lifecycle, StatementLifecycle::Ready);
        let ran = !matches!(prev, StatementLifecycle::Ready);
        let result = match prev {
            StatementLifecycle::Ready => Ok(()),
            StatementLifecycle::Halted { last_error } => match last_error {
                Some(_) if unstarted => Err(inner.legacy_c_error_with_diagnostic(
                    ErrorCode::Schema, inner.c_connection_diagnostic_code,
                )),
                Some(err) => Err(err),
                None => Ok(()),
            },
            StatementLifecycle::Running(RunningExec::Machine {
                mut vm,
                no_lock,
                read_instances,
                ..
            }) => {
                // sqlite3_reset in the middle of a result: sqlite3VdbeHalt, the Vdbe is kept
                vdbe_host::halt(inner, &mut vm);
                self.c_machine_vm = Some(vm);
                inner.finish_activity(
                    hid,
                    ConnectionInner::machine_activity_finish(no_lock, false, read_instances),
                    shared,
                )
            }
            StatementLifecycle::Running(run) => inner.finish_running_exec(hid, run, shared),
        };
        let result = if col_oom {
            Err(SqliteError::new(ErrorCode::NoMem, "out of memory"))
        } else {
            result
        };
        Self::transfer_c_cleanup_diagnostic(inner, ran && !unstarted, &result);
        self.c_nested_write_diagnostic = false;
        self.sync_live_stmt(inner);
        result
    }

    /// Explicitly finalizes and consumes this [`Statement`] (`sqlite3_finalize`), finishing any
    /// active execution, unregistering the handle from the connection **once** (`Drop` becomes a
    /// no-op), and returning any prior execution or halt/cleanup error.
    pub fn finalize(mut self) -> Result<()> {
        let shared = Arc::clone(&self.shared);
        let was_running = matches!(self.lifecycle, StatementLifecycle::Running(_));
        let mask = if was_running { None } else { Some(0) };
        let mut session = shared.enter_with_btree_mask(mask)?;
        let res = self.finalize_in_session(&shared, session.inner_mut());
        drop(session);
        #[cfg(feature = "unlock-notify")]
        if was_running && shared.mirror_autocommit.load(Ordering::Acquire) {
            sqliters_types::unlock_notify::connection_unlocked(shared.conn_id);
        }
        res
    }

    pub(crate) fn finalize_in_session(
        &mut self,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<()> {
        let Some(hid) = self.handle_id.take() else {
            return Ok(());
        };
        let prev = std::mem::replace(&mut self.lifecycle, StatementLifecycle::Ready);
        let ran = !matches!(prev, StatementLifecycle::Ready);
        let col_oom = std::mem::take(&mut self.c_column_malloc_failed);
        let res = match prev {
            StatementLifecycle::Ready => Ok(()),
            StatementLifecycle::Halted { last_error } => match last_error {
                Some(_) if self.c_v1_expired_before_run => Err(inner.legacy_c_error_with_diagnostic(
                    ErrorCode::Schema, inner.c_connection_diagnostic_code,
                )),
                Some(err) => Err(err),
                None => Ok(()),
            },
            StatementLifecycle::Running(run) => inner.finish_running_exec(hid, run, shared),
        };
        let res = if col_oom {
            Err(SqliteError::new(ErrorCode::NoMem, "out of memory"))
        } else {
            res
        };
        inner.open_handles.remove(&hid);
        inner.remove_live_stmt(hid);
        #[cfg(feature = "stmt-scanstatus")]
        shared
            .live_scan_programs
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&hid.0);
        inner.db_set.vtab_registry_mut().release_stmt(hid.0);
        Self::transfer_c_cleanup_diagnostic(inner, ran && !self.c_v1_expired_before_run, &res);
        res
    }

    fn needs_reprepare(&self, inner: &ConnectionInner) -> bool {
        if self.expired
            || self.compiled_advisory_expire_generation != inner.advisory_expire_generation
            || self.compiled_c_expire_seq != inner.db_set.c_expire_seq()
            || self.compiled_c_expire_using != inner.db_set.c_expire_using_stamp(self.program_btree_mask())
        {
            return true;
        }
        // C detects schema changes only in OP_Transaction (vdbe.c:4366-4398): the cookie and the
        // generation are compared when the program runs, never before. Only the statement's own
        // expiry (above) is known before the first step (vdbeapi.c:795-810).
        false
    }

    fn reprepare_in_open_tx(&mut self, inner: &mut ConnectionInner) -> Result<()> {
        inner.with_all_btrees(|inner| {
            // sqlite3Reprepare() is a sqlite3Prepare(): the generator's sqlite3_log calls of its one
            // pass are written (where.c constructAutomaticIndex, SQLITE_WARNING_AUTOINDEX)
            #[cfg(feature = "test-diagnostics")]
            let capture = sqliters_types::test_diagnostics::begin_codegen_log_capture();
            let res = self.reprepare_in_open_tx_logged(inner);
            #[cfg(feature = "test-diagnostics")]
            if capture {
                sqliters_types::test_diagnostics::end_codegen_log_capture();
            }
            res
        })
    }

    fn reprepare_in_open_tx_logged(&mut self, inner: &mut ConnectionInner) -> Result<()> {
        if let Some(shared) = inner.shared_weak.upgrade() {
            inner.unlock_and_reap_vtabs(&shared);
        } else {
            inner.db_set.vtab_registry_mut().unlock_pending();
        }
        let (program, prev_stmt) = inner.db_set.vtab_registry_mut().begin_program();
        let _vtab_errors = cgen::VtabConnectErrorsScope::enter();
        let _prep_flags = cgen::PrepFlagsScope::enter(self.prep_flags);
        // (sqlite3Prepare: a failed parse that set checkSchema calls schemaIsValid(); a
        // changed cookie resets the schema and the statement is prepared once more)
        let _ = sqliters_codegen::take_check_schema();
        let result = match self.recompile_in_open_tx(inner) {
            Err(e) if sqliters_codegen::peek_check_schema() => {
                match inner.ensure_schemas_loaded_for_prepare(true) {
                    Ok(true) => self.recompile_in_open_tx(inner),
                    Ok(false) => Err(e),
                    Err(e2) => Err(e2),
                }
            }
            r => r,
        };
        let registry = inner.db_set.vtab_registry_mut();
        registry.enter_stmt(prev_stmt);
        match (result.is_ok(), self.handle_id) {
            (true, Some(handle)) => registry.adopt_program(program, handle.0),
            // (sqlite3Reprepare keeps the old program when the new one cannot be built)
            _ => registry.release_stmt(program),
        }
        inner.record_c_prepare_error(result.as_ref().err());
        if result.is_err() {
            // (sqlite3_step: sqlite3Reprepare failed, the step returns its error without
            // running a program.) The statement that detected the stale schema (OP_Transaction,
            // vdbe.c "sqlite3ExpirePreparedStatements(db, 0)") stays expired: the old Vdbe is
            // untouched, so `sqlite3_expired()` still reports 1 (capi3c-19.4.2).
            self.expired = true;
        }
        result
    }

    fn recompile_in_open_tx(&mut self, inner: &mut ConnectionInner) -> Result<()> {
        for _ in 0..SQLITE_MAX_SCHEMA_RETRY {
            let parsed_stmt = match parse_one_for_prepare_limited(&self.raw_sql, inner.db_set.function_arg_limit()) {
                Ok((stmt, _)) => stmt,
                Err(_) if cgen::is_explain(&self.raw_sql) => None,
                Err(error) => return Err(error),
            };
            inner.c_schema_read_err = None;
            let bound_pattern_values = (self.mode == PrepareMode::V2
                && !cgen::prepare_dump_requested(&self.raw_sql))
                .then_some(self.params.as_slice());
            // (OP_Transaction already reset the schema whose cookie changed, sqlite3ResetOneSchema:
            // the catalog is brought up to the file before the generator reads the schema again, so
            // the generation the program is made for is the one it runs against)
            // (an EXPLAIN the core's parser rejects is C's to prepare, once, first, like any statement)
            let rejected_explain = parsed_stmt.is_none() && cgen::is_explain(&self.raw_sql);
            if parsed_stmt.is_some() || rejected_explain {
                inner.refresh_open_tx_schemas()?;
            }
            let select_schema_use = match parsed_stmt.as_ref() {
                Some(st) => Some(select_schema_use_of(inner, st, &self.raw_sql, bound_pattern_values)),
                None if rejected_explain => Some(cgen::select_prepare(inner, &self.raw_sql, Some(&self.params), false)),
                None => None,
            };
            if let Some(e) = inner.c_schema_read_err.take() {
                return Err(e);
            }
            let needs_schema = select_schema_use.as_ref().is_some_and(|usage| usage.reads_schema);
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
            if needs_schema && inner.db_set.slots().iter().any(|s| s.btree.is_some() && !s.c_loaded) {
                let _ = inner.ensure_schemas_loaded_for_prepare(false)?;
            }
            if parsed_stmt.as_ref().is_some_and(creates_temp_table) {
                inner.db_set.c_mark_schemas_loaded();
            }
            // (sqlite3Reprepare() sets pParse->pReprepare: the values bound so far are what
            // sqlite3VdbeGetBoundValue() returns while the statement is coded again)
            let VtabReadPrepare { machine: prepared_vtab, .. }
                = check_c_prepare_error(
                inner, parsed_stmt.as_ref(), select_schema_use.as_ref(), &self.raw_sql,
                bound_pattern_values,
            )?;
            let (parsed_stmt, c_explain) = match parsed_stmt {
                None if rejected_explain => match select_schema_use.as_ref().and_then(|u| u.prepared.take())
                    .map(|prepared| cgen::explain_of_result(prepared, &self.raw_sql))
                    .unwrap_or_else(|| cgen::c_explain_bound(inner, &self.raw_sql, &self.params))
                {
                    cgen::CExplain::Program(prog) => {
                        (parse_one("EXPLAIN SELECT 1").ok().and_then(|(st, _)| st), Some(prog))
                    }
                    // (sqlite3Reprepare: the error of the new prepare is the step's error)
                    cgen::CExplain::Unsupported(why) => return Err(explain_not_ported(why)),
                    cgen::CExplain::Error { code, message, offset } => {
                        return Err(SqliteError::with_extended(code, message)
                            .with_offset(if offset >= 0 { offset as usize } else { SqliteError::NO_OFFSET }));
                    }
                },
                st => {
                    let c = Self::c_explain_of(inner, st.as_ref(), &self.raw_sql, Some(&self.params), select_schema_use.as_ref())?;
                    (st, c)
                }
            };
            apply_codegen_pragma_effects(inner)?;
            let c_row_pragma = prepare_row_pragma(inner, parsed_stmt.as_ref(), select_schema_use.as_ref(), &self.raw_sql)?;
            let mut c_prepared_pragma = prepare_constant_pragma(
                inner, parsed_stmt.as_ref(), select_schema_use.as_ref(), &self.raw_sql, c_row_pragma.is_some(),
            )?;
            self.c_vacuum = prepare_vacuum_program(inner, parsed_stmt.as_ref(), select_schema_use.as_ref(), &self.raw_sql)?;
            self.c_nolock_program = prepare_nolock_pragma_program(inner, parsed_stmt.as_ref(), select_schema_use.as_ref(), &self.raw_sql)?;
            let c_header_write = prepare_header_write_pragma(inner, parsed_stmt.as_ref(), select_schema_use.as_ref(), &self.raw_sql)?;
            let (c_header_write, c_header_data_free) = match c_header_write {
                Some(program) if program.read_only => (None, Some(program)),
                program => (program, None),
            };
            let try_compile = |_inner: &mut ConnectionInner,
                               parsed_stmt: &Option<Stmt>|
             -> Result<CompiledArtifacts> {
                statement_not_prepared(parsed_stmt.clone())
            };
            let c_write = {
                let bound_values = (self.mode == PrepareMode::V2).then_some(self.params.as_slice());
                let _ = cgen::take_c_temp_opened();
                let _ = cgen::take_c_rowest_clamped();
                let res = match c_header_write {
                    Some(program) => Some(program),
                    None => Self::c_write_of(inner, parsed_stmt.as_ref(), &self.raw_sql, bound_values, select_schema_use.as_ref())?,
                };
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
                let Some((artifacts, program)) =
                    refused_read_fallback(inner, parsed_stmt.as_ref(), &self.raw_sql, Some(&self.params), &err)?
                else {
                    return Err(err);
                };
                row_case_fallback = Some(program);
                Ok(artifacts)
            };
            // (as at prepare, F1.2: C's generator made the program the machine runs, the
            // engine's compile is not needed)
            let c_compiled = c_write.is_some()
                || match &parsed_stmt {
                    Some(Stmt::Explain { .. }) => c_explain.is_some(),
                    Some(Stmt::Select(_) | Stmt::Pragma { .. } | Stmt::AttachDatabase { .. }
                        | Stmt::DetachDatabase { .. } | Stmt::Vacuum { .. }) => true,
                    _ => false,
                };
            let compiled = if c_compiled {
                Ok(c_program_artifacts(parsed_stmt.clone()))
            } else {
                try_compile(inner, &parsed_stmt)
            };
            let mut artifacts = match compiled {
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
                    if inner.c_schema_valid_check()? {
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
            apply_prepared_pragma(&mut artifacts, &mut c_prepared_pragma, parsed_stmt.as_ref());
            self.c_prepared_pragma = c_prepared_pragma;
            if let Some(prog) = &c_explain {
                artifacts.category = Some(StmtCategory::NoLockPragma);
                artifacts.requires_schema = false;
                artifacts.column_names = explain_column_names(prog.explain);
            }
            let c_machine = if let Some(program) = c_row_pragma.or(c_header_data_free)
                {
                apply_data_free_program(&mut artifacts, &program);
                Some(program)
            } else if let Some(program) = row_case_fallback {
                Some(program)
            } else {
                let prepared_vtab = prepared_vtab.or_else(|| select_schema_use.as_ref().and_then(|u| u.prepared.take()));
                Self::c_machine_of(inner, &mut artifacts, &self.raw_sql, c_explain.is_some(), Some(&self.params), prepared_vtab)?
                    .or(schema_free_fallback)
            };
            if let Some(prog) = &c_write
                && artifacts.category != Some(StmtCategory::Control)
            {
                Self::apply_c_write(&mut artifacts, prog);
            }
            let mut transferred = vec![Value::Null; artifacts.max_param];
            apply_select_schema_use(&mut artifacts, select_schema_use.as_ref());
            self.preserve_prepared_column_names =
                apply_select_column_names(inner, &mut artifacts, c_machine.as_deref());
            let copy_len = self.params.len().min(artifacts.max_param);
            transferred[..copy_len].clone_from_slice(&self.params[..copy_len]);

            self.compiled_defer_fks = inner.db_set.c_defer_foreign_keys();
            self.c_is_reader = c_explain.as_ref().or(c_machine.as_ref()).or(c_write.as_ref())
                .map(|p| p.b_is_reader).or_else(|| select_schema_use.as_ref().and_then(|u| u.is_reader))
                .unwrap_or(artifacts.category.is_some_and(|c| c != StmtCategory::NoLockPragma));
            self.c_var_rep = bind_var_rep(
                [c_explain.as_ref(), c_machine.as_ref(), c_write.as_ref()].map(|p| p.map(|b| &**b)),
                select_schema_use.as_ref(),
            );
            let op_tx_mask = compute_op_transaction_db_mask(
                &artifacts,
                select_schema_use.as_ref(),
                c_machine.as_deref(),
                c_write.as_deref(),
            );
            self.stmt = artifacts.stmt;
            self.requires_schema = artifacts.requires_schema;
            self.category = artifacts.category;
            self.c_explain = c_explain;
            self.c_machine = c_machine;
            self.c_machine_write = c_write;
            #[cfg(feature = "stmt-scanstatus")]
            if let Some(hid) = self.handle_id {
                let mut map = self
                    .shared
                    .live_scan_programs
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if let Some(prog) = self.compiled_program() {
                    map.insert(hid.0, prog);
                } else {
                    map.remove(&hid.0);
                }
            }
            self.op_transaction_db_mask = op_tx_mask;
            let counters = self
                .c_machine_vm
                .take()
                .map_or(self.write_vm_counters, |vm| vm.a_counter);
            self.reprepare_machine_vm(counters);
            self.column_names = artifacts.column_names;
            self.params = transferred;
            self.param_text_encodings.resize(artifacts.max_param, None);
            self.param_zero.resize(artifacts.max_param, 0);
            self.param_ptr.resize(artifacts.max_param, None);
            self.named_params = artifacts.named_params;
            self.ignored_fk_parent_tables = artifacts.ignored_fk_parent_tables;
            self.compiled_function_generation = inner.functions.function_generation();
            self.compiled_schema_generation = inner.schema_generation;
            self.compiled_v1_expire_generation = inner.v1_expire_generation;
            self.compiled_advisory_expire_generation = inner.advisory_expire_generation;
            self.compiled_c_expire_seq = inner.db_set.c_expire_seq();
            self.compiled_c_expire_using = inner.db_set.c_expire_using_stamp(self.program_btree_mask());
            self.expired = false;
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
        self.current_row = match &res {
            Ok(StepResult::Row(row)) => Some(row.clone()),
            _ => None,
        };
        self.shared.mirror_error_offset.store(-1, Ordering::Relaxed);
        #[cfg(feature = "unlock-notify")]
        if !matches!(res, Ok(StepResult::Row(_)))
            && self.shared.mirror_autocommit.load(Ordering::Acquire)
        {
            sqliters_types::unlock_notify::connection_unlocked(self.shared.conn_id);
        }
        res.map_err(|e| self.shared.c_errmsg(e))
    }

    /// `sqlite3VdbeEnter` (`vdbeaux.c:2125-2142`): returns `Some(btree_mask)` when this step
    /// runs a pure VDBE program that only touches the btrees in `btree_mask`, or `None` when
    /// all sharable btrees should be entered upfront.
    fn step_btree_mask(&self) -> Option<u32> {
        match &self.lifecycle {
            StatementLifecycle::Running(RunningExec::Machine { vm, .. })
                if !vm.prog.needs_connection() =>
            {
                Some(vm.prog.btree_mask)
            }
            StatementLifecycle::Ready | StatementLifecycle::Halted { .. }
                if !self.expired
                    && (self.category == Some(StmtCategory::Read)
                        || (self.category == Some(StmtCategory::Write)
                            && matches!(
                                self.stmt.as_ref(),
                                Some(Stmt::Insert(_) | Stmt::Update(_) | Stmt::Delete(_))
                            ))) =>
            {
                let prog = self.c_machine.as_deref().or(self.c_machine_write.as_deref())?;
                (!prog.needs_connection()).then_some(prog.btree_mask)
            }
            _ => None,
        }
    }

    fn step_inner(&mut self) -> Result<StepResult> {
        let shared = Arc::clone(&self.shared);
        let mask = self.step_btree_mask();
        let res = {
            let mut session = shared.enter_with_btree_mask(mask)?;
            self.step_in_session(&shared, session.inner_mut())
        };
        #[cfg(feature = "sqllog")]
        if matches!(res, Ok(StepResult::Done))
            && let Some(expanded) = self.expanded_sql()
        {
            crate::sqllog::on_stmt(&shared, &expanded);
        }
        res
    }

    /// `sqlite3Step` (vdbeapi.c:~848-905) for the statement's prepare flags: a statement prepared
    /// by the legacy `sqlite3_prepare` (no `SQLITE_PREPARE_SAVESQL`) reports only the generic
    /// SQLITE_ERROR for an error of the program ("There are only a limited number of result
    /// codes allowed from the statements prepared using the legacy sqlite3_prepare()
    /// interface": ROW, DONE, ERROR, BUSY, MISUSE) with `db->errCode = rc`; the statement keeps
    /// the real code and message in `p->rc`/`p->zErrMsg` until `sqlite3VdbeReset` moves them to
    /// the connection. An expired statement returns before it ran (`p->pc` still -1,
    /// vdbeapi.c:795-810) and leaves the connection's error alone.
    fn step_in_session(
        &mut self,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<StepResult> {
        let out = match self.step_in_session_c(shared, inner) {
            Err(error)
                if self.mode == PrepareMode::V1
                    && !self.c_v1_expired_before_run
                    && !matches!(error.code, ErrorCode::Busy | ErrorCode::Misuse) =>
            {
                inner.c_connection_diagnostic_code = ErrorCode::Error;
                Err(inner.legacy_c_step_error().with_conflict_effect(error.conflict_effect))
            }
            // sqlite3Step keeps BUSY (vdbe.c abort_due_to_error: "(rc&0xff)!=SQLITE_BUSY"), but a
            // legacy statement does not transfer the statement's message to the connection
            // (vdbeapi.c:940-952): the message of sqlite3_errmsg() is that of the code
            Err(mut error) if self.mode == PrepareMode::V1 && error.code == ErrorCode::Busy
                && error.message != ErrorCode::Busy.as_str() =>
            {
                error.message = ErrorCode::Busy.as_str().into();
                Err(error)
            }
            result => result,
        };
        self.sync_live_stmt(inner);
        out
    }

    fn step_in_session_c(
        &mut self,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<StepResult> {
        // (db->nVdbeExec)
        struct StepCount<'a>(&'a AtomicUsize);
        impl Drop for StepCount<'_> {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::AcqRel);
            }
        }
        shared.steps_active.fetch_add(1, Ordering::AcqRel);
        let _step_count = StepCount(&shared.steps_active);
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
        // vdbe.c OP_ResultRow: SQLITE_TRACE_ROW; sqlite3Step: the profile callback once the
        // statement stops returning rows
        if matches!(result, Ok(StepResult::Row(_))) {
            if inner.trace_v2_mask() & TRACE_ROW != 0 {
                let expanded = self.trace_expanded_sql();
                #[cfg(feature = "normalize")]
                let normalized = self.normalized_sql().unwrap_or_default();
                let text = execution_context::TraceStmtText {
                    sql: &self.raw_sql,
                    expanded: &expanded,
                    #[cfg(feature = "normalize")]
                    normalized: &normalized,
                };
                let _ = inner.call_trace_v2(TraceV2Event::Row { stmt: self.handle_id.map_or(0, |h| h.0), text });
            }
        } else {
            self.invoke_profile_callback(inner);
        }
        inner.db_set.vtab_registry_mut().enter_stmt(prev_stmt);
        // vdbeapi.c:955: "if( rc==SQLITE_DONE && db->autoCommit ){ p->rc = doWalCallbacks(db); ...}"
        let result = match result {
            Ok(StepResult::Done) if inner.is_autocommit() => inner.do_wal_callbacks(shared).map(|()| StepResult::Done),
            other => other,
        };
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
            && let Err(error) = &result
            // vdbeaux.c:3474-3512 `sqlite3VdbeHalt`: on a read-only statement with `bIsReader`,
            // `SQLITE_NOMEM`, `SQLITE_IOERR`, and `SQLITE_FULL` are special errors that force
            // `sqlite3RollbackAll(db, SQLITE_ABORT_ROLLBACK)` (unlike INTERRUPT/TOOBIG/CORRUPT).
            && matches!(error.code, ErrorCode::IoErr | ErrorCode::NoMem | ErrorCode::Full)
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
                if self.mode != PrepareMode::V1 {
                    inner.transfer_c_read_error(Some(error));
                }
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
        self.stmt.as_ref().is_some_and(crate::stmt_class::is_check_pragma)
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
        if !crate::stmt_class::is_check_pragma(stmt) {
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
        }
        error
    }

    fn read_step_error(
        inner: &mut ConnectionInner,
        shared: &ConnectionShared,
        mode: PrepareMode,
        error: SqliteError,
    ) -> SqliteError {
        if error.code == ErrorCode::TooBig && mode != PrepareMode::V1 {
            inner.transfer_c_read_error(Some(&error));
        }
        // vdbe.c:9501–9510 and vdbeapi.c:951–956: only a saved-SQL statement exposes
        // its execution error at step. Reset/finalize retain the actual interruption.
        if inner.uses_default_interrupt_flag(shared) {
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
        self.current_row = None;

        // vdbeapi.c:838-850 (`sqlite3Step`): if `columnMallocFailure` set `p->rc = SQLITE_NOMEM`
        // during a prior `sqlite3_column_*` call on the current row, halt immediately with NOMEM
        // (V1 `step` translates this to `SQLITE_ERROR` while retaining `SQLITE_NOMEM` for
        // `reset`/`finalize`, matching `malloc4-1.0.5..6`).
        if std::mem::take(&mut self.c_column_malloc_failed) {
            let prev = std::mem::replace(&mut self.lifecycle, StatementLifecycle::Ready);
            if let StatementLifecycle::Running(run) = prev {
                let _ = inner.finish_running_exec(hid, run, shared);
            }
            let nomem = SqliteError::new(ErrorCode::NoMem, "out of memory");
            self.lifecycle = StatementLifecycle::Halted {
                last_error: Some(nomem.clone()),
            };
            return Err(nomem);
        }

        // Autoreset a completed execution while retaining its bindings.
        if let StatementLifecycle::Halted { last_error } = &self.lifecycle {
            // vdbeapi.c (VDBE_HALT_STATE): "sqlite3_reset((sqlite3_stmt*)p)" ->
            // sqlite3VdbeReset (vdbeaux.c:3631 `p->pc>=0`: the error moves to the connection)
            if !self.c_v1_expired_before_run {
                inner.transfer_c_read_error(last_error.as_ref());
            }
            self.lifecycle = StatementLifecycle::Ready;
        }
        self.c_v1_expired_before_run = false;
        self.c_nested_write_diagnostic = false;

        // Empty / comment-only SQL (`stmt.is_none()` with no parsed statement)
        if self.stmt.is_none() && matches!(parse_one(&self.raw_sql), Ok((None, _))) {
            self.lifecycle = StatementLifecycle::Halted { last_error: None };
            return Ok(StepResult::Done);
        }

        if matches!(self.lifecycle, StatementLifecycle::Ready) {
            // vdbeapi.c:865–867: a fresh VM can discard an idle interrupt.
            inner.clear_idle_interrupt(shared);
            let traced = if inner.trace_hook.is_some() && inner.trace_legacy {
                let nested = shared.steps_active.load(Ordering::Acquire) > 1;
                std::borrow::Cow::Owned(expand_sql_z(&self.raw_sql, &self.params, &self.param_zero, &self.named_params, nested, self.connection_length_limit()).unwrap_or_default())
            } else {
                std::borrow::Cow::Borrowed(self.raw_sql.as_str())
            };
            {
                let stmt_id = self.trace_stmt_id();
                if inner.trace_v2_mask() & TRACE_STMT != 0 {
                    let expanded = self.trace_expanded_sql();
                    #[cfg(feature = "normalize")]
                    let normalized = self.normalized_sql().unwrap_or_default();
                    let text = execution_context::TraceStmtText {
                        sql: &self.raw_sql,
                        expanded: &expanded,
                        #[cfg(feature = "normalize")]
                        normalized: &normalized,
                    };
                    let _ = inner.call_trace_v2(TraceV2Event::Stmt { stmt: stmt_id, sql: &self.raw_sql, text });
                }
            }
            // sqlite3Step: startTime for SQLITE_TRACE_PROFILE / SQLITE_TRACE_XPROFILE
            // ("if( (db->mTrace & (SQLITE_TRACE_PROFILE|SQLITE_TRACE_XPROFILE))!=0 ...")
            if inner.trace_xprofile
                || inner.trace_v2.as_ref().is_some_and(|(m, _)| m & TRACE_PROFILE != 0)
            {
                self.profile_start = Some(std::time::Instant::now());
            }
            if let Err(e) = inner.call_trace_hook(&traced) {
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
                } else if vm.prog.b_is_reader
                    && matches!(
                        e.code,
                        ErrorCode::NoMem | ErrorCode::IoErr | ErrorCode::Interrupt | ErrorCode::Full | ErrorCode::TooBig
                    )
                    && (!vm.prog.read_only || !matches!(e.code, ErrorCode::Interrupt | ErrorCode::TooBig))
                {
                    // vdbeaux.c:3409-3436 `sqlite3VdbeHalt`, "special errors": the program has no
                    // statement journal (`p->usesStmtJournal` is 0 for OP_Savepoint and
                    // OP_AutoCommit), so "We are forced to roll back the active transaction":
                    // sqlite3RollbackAll(db, SQLITE_ABORT_ROLLBACK); sqlite3CloseSavepoints(db);
                    // db->autoCommit = 1;
                    let e = inner.abort_read_io_error(hid, &e, shared);
                    self.lifecycle = StatementLifecycle::Halted { last_error: Some(e.clone()) };
                    return Err(e);
                } else if !vm.prog.read_only {
                    // vdbeaux.c:3409-3436: the writer of an autocommit connection rolls back
                    let read_only = vm.prog.read_only;
                    inner.with_default_exec_ctx(shared, summary, |ctx| vdbe_host::rollback_failed_control(ctx, read_only));
                }
                inner.activity.remove(hid);
                inner.finish_deferred_fk_reader(vm.prog.b_is_reader, summary);
                self.lifecycle = StatementLifecycle::Halted { last_error: Some(e.clone()) };
                Err(e)
            }
        }
    }


    fn start_execution_in_session(
        &mut self,
        hid: HandleId,
        shared: &Arc<ConnectionShared>,
        inner: &mut ConnectionInner,
    ) -> Result<StepResult> {
        // (C's program as prepared: the sorter decides at run time, vdbesort.c)
        let mapped_program: Option<Arc<sqliters_vdbe::vdbeaux::Program>> = None;
        let is_advisory_expired = self.expired
            || self.compiled_advisory_expire_generation != inner.advisory_expire_generation;
        if is_advisory_expired
            || (self.category != Some(StmtCategory::Control) && self.needs_reprepare(inner))
        {
            // (what is known before the first step is the statement's own expiry, vdbeapi.c:795-810;
            // a schema cookie is compared by OP_Transaction when the program runs)
            let expired_before_run = true;
            if self.mode == PrepareMode::V1 && expired_before_run {
                // (sqlite3_step of a legacy statement: OP_Transaction's schema check returns
                // SQLITE_SCHEMA, no statement runs)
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
                // vdbeapi.c:795-810: an expired statement returns before it ran (`p->pc` -1)
                // and leaves the connection's error alone; sqlite3_reset and sqlite3_finalize
                // return `p->rc` (SQLITE_SCHEMA) without moving anything to the connection.
                return Err(inner.legacy_c_step_error_with_diagnostic(inner.c_connection_diagnostic_code));
            }
            // (a V1 statement that gets here met a changed schema cookie only: OP_Transaction
            // returns SQLITE_SCHEMA when the program runs, it is not prepared again)
            if self.mode != PrepareMode::V1
                && let Err(e) = self.reprepare_in_open_tx(inner)
            {
                self.read_io_during_prepare = true;
                self.lifecycle = StatementLifecycle::Halted {
                    last_error: Some(e.clone()),
                };
                return Err(e);
            }
            if expired_before_run {
                self.c_reprepare_after_schema_check = false;
            }
        }

        let Some(category) = self.category else {
            self.lifecycle = StatementLifecycle::Halted { last_error: None };
            return Ok(StepResult::Done);
        };

        match category {
            StmtCategory::Control if self.c_machine_write.is_some() => {
                // Run the compiled VDBE control program.
                let prog = Arc::clone(self.c_machine_write.as_ref().expect("checked"));
                let mut vm = Box::new(sqliters_vdbe::vdbe::Vdbe::new(prog));
                // Preserve the machine's handling of a caller-supplied Rust interrupt flag.
                if !inner.uses_default_interrupt_flag(shared)
                    && inner.activity.summary_excluding(hid, &inner.db_set).other_active == 0
                {
                    inner.active_interrupt_flag.store(false, Ordering::SeqCst);
                }
                // (vdbeaux.c:929-933: OP_AutoCommit and OP_Savepoint make the statement a reader,
                // counted in nVdbeRead, vdbeapi.c:894)
                inner.activity.start(hid, true, false);
                self.step_machine_control(hid, shared, inner, &mut vm, true)
            }
            StmtCategory::Control => {
                let stmt_clone = self.stmt.clone().expect("non-empty statement");
                inner.activity.start(hid, true, false); // (a reader: see above)
                let summary = inner.activity.summary_excluding(hid, &inner.db_set);
                let mut expire_self_only = false;
                let mut stmt_tx = StmtTxTracker::default();
                let res = inner.with_exec_ctx(
                    shared,
                    summary,
                    &mut stmt_tx,
                    &mut expire_self_only,
                    |_ctx| Err(statement_not_run(Some(&stmt_clone))),
                );
                match res {
                    Ok(()) => {
                        inner.activity.remove(hid);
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
                match self.machine_start(hid, shared, inner, SmallInstVec::new(), None) {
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
                if self.c_explain.is_some() || self.c_nolock_program.is_some() {
                    // sqlite3Step -> sqlite3VdbeList: the rows are the listing of C's program
                    // (or C's program runs)
                }
                let stmt_clone = self.stmt.clone().expect("non-empty statement");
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
                            let trig_eqp = ctx.inner.db_set.c_flags_toggled()
                                & sqliters_codegen::consts::SQLITE_TriggerEQP
                                != 0;
                            Ok(QueryOutput {
                                column_names: explain_column_names(prog.explain),
                                rows: c_list_rows(prog, ctx.encoding(), trig_eqp),
                            })
                        } else if let Some(out) = &self.c_prepared_pragma {
                            *ctx.expire_self_only = true;
                            if matches!(&stmt_clone, Stmt::Pragma { name, value: Some(_), .. }
                                if sqliters_codegen::pragma::flag_mask(name).is_some())
                            {
                                ctx.inner.db_set.c_expire_all();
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
                        } else if let Some(prog) = &self.c_nolock_program {
                            vdbe_host::run_nolock_pragma_program(
                                ctx, prog, (&self.params, &self.param_text_encodings, &self.param_zero, &self.param_ptr), &self.raw_sql,
                            )
                        } else {
                            Err(statement_not_run(Some(&stmt_clone)))
                        }
                    },
                );
                inner.runtime.stmt_timestamp_ms = prev_ts;
                // attach.c:271 -> sqlite3Init: the newly attached catalog's column CollSeq
                // entries survive a later DETACH.
                for name in std::mem::take(&mut stmt_tx.c_collation_entries) {
                    inner.collations.note_entry(&name);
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
                            if stmt_tx.journal_mode_cleanup_error.is_some() {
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
                    ..
                }) = self.stmt.clone()
                else {
                    unreachable!("StmtCategory::Vacuum requires Stmt::Vacuum");
                };
                inner.activity.start(hid, true, true);
                if self.c_vacuum.is_some() {
                }
                let summary = inner.activity.summary_excluding(hid, &inner.db_set);
                let mut expire_self_only = false;
                let mut stmt_tx = StmtTxTracker::default();
                let res = inner.with_exec_ctx(
                    shared,
                    summary,
                    &mut stmt_tx,
                    &mut expire_self_only,
                    |ctx| match &self.c_vacuum {
                        Some(prog) => vdbe_host::run_vacuum_program(
                            ctx,
                            prog,
                            (&self.params, &self.param_text_encodings, &self.param_zero, &self.param_ptr),
                            &self.raw_sql,
                        ),
                        None => Err(vdbe_host::VacuumFail::Clean(statement_not_run(self.stmt.as_ref()))),
                    },
                );
                inner.activity.remove(hid);
                // sqlite3VdbeHalt (vdbeaux.c): with autoCommit set, the halt of the statement ends
                // the transactions it left open on the databases it touched (the read transaction
                // VACUUM INTO keeps on its source: DETACH would refuse it, attach.c detachFunc).
                if !inner.in_user_btree_tx && inner.is_autocommit() {
                    let sum = inner.activity.summary_excluding(hid, &inner.db_set);
                    let active = sum.other_read_db_mask | sum.other_write_db_mask;
                    for (i, slot) in inner.db_set.slots_mut().iter_mut().enumerate() {
                        let bit = 1u16.checked_shl(i as u32).unwrap_or(0);
                        if (active & bit) == 0
                            && sum.other_writers == 0
                            && let Some(bt) = slot.btree.as_mut()
                            && bt.transaction_state() == TransactionState::Read
                        {
                            let _ = bt.end_read_if_unused();
                        }
                    }
                }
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
                    Err(vdbe_host::VacuumFail::Clean(e))
                        if e.message.starts_with("cannot VACUUM") || e.message == "non-text filename"
                );
                if !early {
                    inner.db_set.c_clear_all_schemas();
                }
                if let Some(sim_err) = inner.take_simulated_cleanup_error() {
                    let p_err = sim_err;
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
                        }
                        self.lifecycle = StatementLifecycle::Halted { last_error: None };
                        Ok(StepResult::Done)
                    }
                    Err(vdbe_host::VacuumFail::Clean(e) | vdbe_host::VacuumFail::LockRecoveryPending(e)) => {
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        Err(e)
                    }
                }
            }

            StmtCategory::Read => {
                // (see the Write branch: the read transaction work before a program runs is not
                // the core's execution)
                // sqlite3Step: "if( p->bIsReader ) db->nVdbeRead++" before the program runs, and
                // `p->btreeMask` (sqlite3VdbeUsesBtree) names the databases it reads: the
                // statement is a reader of them from its first step, so a statement a function of
                // it runs (sqlite3_exec from an xFunc) that commits only downgrades their
                // transactions (btree.c btreeEndTransaction: "db->nVdbeRead>1").
                let mut read_instances = self.c_machine.as_ref()
                    .map_or_else(SmallInstVec::new, |prog| mask_to_instances(&inner.db_set, prog.btree_mask as u16));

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


                // Check both mapped and interpreted reads. Only the connection's default
                // interrupt flag can be cleared when starting an idle statement.
                if let Err(e) = inner.check_any_interrupted() {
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
                            self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        return Err(e);
                    }
                }

                // vdbe.c OP_Transaction begins the read transactions of the program
                // (`MachineHost::begin_read_trans`); a program the machine does not run has no
                // transaction to begin.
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
                    match self.machine_start(hid, shared, inner, read_instances, None) {
                        MachineStart::Stepped(result) => return result,
                        MachineStart::Fallback(instances) => read_instances = instances,
                    }
                }

                // Run the compiled VDBE program one row per step.
                if !point_read && (self.c_machine.is_some() || mapped_program.is_some()) {
                    match self.machine_start(hid, shared, inner, read_instances, mapped_program) {
                        MachineStart::Stepped(r) => return r,
                        // (the program is of another schema version, or names a database the
                        // engine did not put in a transaction: the core's executor)
                        MachineStart::Fallback(ri) => {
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
                    inner.runtime.stmt_timestamp_ms = Some(inner.db_set.current_unix_millis());
                }
                let mut expire_self_only = false;
                let mut stmt_tx = StmtTxTracker {
                    prepared_function_generation: Some(self.compiled_function_generation),
                    ..StmtTxTracker::default()
                };
                let exec_res = inner.with_exec_ctx(
                    shared,
                    summary,
                    &mut stmt_tx,
                    &mut expire_self_only,
                    |_ctx| Err(statement_not_run(Some(stmt_ref))),
                );
                // `EXPLAIN <stmt>` of a statement C's code generator (the port) supports: the
                // rows are C's listing.
                let exec_res = match &self.c_explain {
                    Some(prog) => {
                        let trig_eqp = inner.db_set.c_flags_toggled()
                            & sqliters_codegen::consts::SQLITE_TriggerEQP
                            != 0;
                        Ok(ReadStart::Materialized(crate::exec_ctx::QueryOutput {
                            column_names: explain_column_names(prog.explain),
                            rows: c_list_rows(prog, inner.effective_encoding(), trig_eqp),
                        }))
                    }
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
                    Ok(ReadStart::Materialized(out)) => Ok(out),
                    Err(e) => Err(e),
                };

                // A scan the core stepped row by row failed after it had produced rows:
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
                            self.lifecycle =
                                StatementLifecycle::Running(RunningExec::MaterializedRead {
                                    rows: iter,
                                    vm_steps,
                                    read_instances,
                                });
                            Ok(StepResult::Row(Row::new(first_row)))
                        } else {
                            let fin_res = inner.finish_activity(
                                hid,
                                ActivityFinish::ReadDone { read_instances },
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
                            ActivityFinish::ReadAborted { read_instances },
                            shared,
                        );
                        self.lifecycle = StatementLifecycle::Halted {
                            last_error: Some(e.clone()),
                        };
                        Err(e)
                    }
                }
            }

            StmtCategory::Write => {
                // (the transaction and lock work before the program runs is not the core's
                // execution: an error there is not counted as a statement that ran on it)
                let pre_summary = inner.activity.summary_excluding(hid, &inner.db_set);
                let machine_write_ref = self.c_machine_write.as_ref();
                let machine_write_used = machine_write_ref.is_some();
                // Open an anonymous statement subsavepoint whenever an outer tx or another writer exists!
                let stmt_sp_slot = (!inner.is_autocommit() || pre_summary.other_writers > 0)
                    .then(|| inner.stmt_journal_slot());
                // vdbe.c OP_Init of a sub-program without P4 traces p->zSql: expanded for the
                // legacy trace (sqlite3VdbeExpandSql), as written for SQLITE_TRACE_STMT
                let top_level_sql = if inner.trace_hook.is_some() && inner.trace_legacy {
                    let nested = shared.steps_active.load(Ordering::Acquire) > 1;
                    Some(expand_sql_z(&self.raw_sql, &self.params, &self.param_zero, &self.named_params, nested, self.connection_length_limit()).unwrap_or_default())
                } else {
                    (inner.trace_hook.is_some() || inner.trace_v2.is_some()).then(|| self.raw_sql.clone())
                };
                let mut stmt_tx = StmtTxTracker {
                    prepared_defer_fks: Some(self.compiled_defer_fks),
                    prepared_function_generation: Some(self.compiled_function_generation),
                    stmt_sp_slot,
                    top_level_sql,
                    trace_stmt_id: self.trace_stmt_id(),
                    trace_stmt_text: inner.trace_v2.is_some().then(|| {
                        #[cfg(feature = "normalize")]
                        let norm = self.normalized_sql().unwrap_or_default();
                        #[cfg(not(feature = "normalize"))]
                        let norm = String::new();
                        (self.raw_sql.clone(), self.trace_expanded_sql().into_owned(), norm)
                    }),
                    ignored_fk_parent_tables: self.ignored_fk_parent_tables.clone(),
                    ..StmtTxTracker::default()
                };
                let initial_insts = SmallInstVec::new();
                // The statement uses the databases of its program's `btreeMask` and writes
                // those with an `OP_Transaction` of `P2!=0` (sqlite3VdbeUsesBtree,
                // sqlite3VdbeSchemaInUse): what the other statements of the connection see.
                let (lease_read, lease_write) = machine_write_ref.map_or((0u16, 0u16), |p| {
                    let write = p.a_op.iter()
                        .filter(|op| op.opcode == sqliters_vdbe::opcodes::OP_Transaction && op.p2 != 0)
                        .fold(0u16, |m, op| m | 1u16.checked_shl(op.p1 as u32).unwrap_or(0));
                    (u16::try_from(p.btree_mask & 0xffff).unwrap_or(0) | write, write)
                });
                let lease_read_insts = mask_to_instances(&inner.db_set, lease_read);
                let lease_write_insts = mask_to_instances(&inner.db_set, lease_write);

                let is_dml = self.stmt.as_ref().is_some_and(|st| {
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
                    lease_read_insts,
                    lease_write_insts,
                );
                if let Some(p) = machine_write_ref {
                    inner.activity.set_write_roots(hid, p.open_write_roots());
                }
                stmt_tx.other_write_roots = inner.activity.other_write_roots(hid);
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
                let raw_sql_ref = self.raw_sql.as_str();
                let params_ref = &self.params;
                let param_text_encodings = &self.param_text_encodings;
                let param_zero = &self.param_zero;
                let param_ptr = &self.param_ptr;
                let prev_ts = inner.runtime.stmt_timestamp_ms;
                if prev_ts.is_none() {
                    inner.runtime.stmt_timestamp_ms = Some(inner.db_set.current_unix_millis());
                }
                let mut expire_self_only = false;
                let legacy_view_schema_changed = false;
                let returning_cols = match stmt_ref {
                    Stmt::Insert(insert) => insert.returning.len(),
                    Stmt::Update(update) => update.returning.len(),
                    Stmt::Delete(delete) => delete.returning.len(),
                    _ => 0,
                };
                let returning = returning_cols > 0;
                let step_live_vm = machine_write_ref.is_some_and(|program| {
                        if returning {
                            vdbe_host::has_parkable_returning_tail(program)
                        } else {
                            program.n_res_column == 0
                        }
                    });
                let mut vm_steps = (returning && machine_write_ref.is_some() && !step_live_vm)
                    .then(vdbe_host::ReturningVmSteps::default);
                let prior_write_counters = self.write_vm_counters;
                let mut parked_vm = None;
                let exec_res = {
                    inner.with_exec_ctx(
                    shared,
                    summary,
                    &mut stmt_tx,
                    &mut expire_self_only,
                    |ctx| {
                        if let Some(prog) = machine_write_ref {
                            // (test oracle: C's program for the statement, on the machine)
                            if ctx.inner.runtime.stmt_timestamp_ms.is_none() {
                                ctx.inner.runtime.stmt_timestamp_ms =
                                    Some(ctx.inner.db_set.current_unix_millis());
                            }
                            if step_live_vm {
                                let mut vm = Box::new(vdbe_host::begin_write_vm(
                                    ctx, prog, (params_ref, param_text_encodings, param_zero, param_ptr), raw_sql_ref,
                                )?);
                                vm.a_counter = prior_write_counters;
                                let step = vdbe_host::step_parked_write(ctx, &mut vm, false, raw_sql_ref);
                                parked_vm = Some(vm);
                                return step.map(|row| crate::exec_ctx::QueryOutput {
                                    rows: row.into_iter().collect(),
                                    column_names: Vec::new(),
                                });
                            }
                            return vdbe_host::run_write(
                                ctx, prog, (params_ref, param_text_encodings, param_zero, param_ptr), raw_sql_ref,
                                vm_steps.as_mut(),
                            );
                        }
                        Err(statement_not_run(Some(stmt_ref)))
                    },
                )
                };
                inner.runtime.stmt_timestamp_ms = prev_ts;
                if expire_self_only {
                    // OP_Expire with P1 set ran in C's program (sqlite3VdbeRunOnlyOnce, ATTACH)
                    self.expired = true;
                }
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
                // `the statement-journal policy of the write start`.)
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
                            return self.complete_parked_returning(inner, &mut vm, completion);
                        }
                        if let Some(steps) = &vm_steps {
                            debug_assert_eq!(steps.rows.len(), out.rows.len());
                        }
                        let mut iter = out.rows.into_iter();
                        if let Some(first_row) = iter.next() {
                            // Keep write lease & transaction open while paused at `StepResult::Row`!
                            let delta = vm_steps.as_mut().map_or(0, vdbe_host::ReturningVmSteps::next_row);
                            let step_cnt = &mut self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                            *step_cnt = step_cnt.wrapping_add(delta);
                            self.lifecycle =
                                StatementLifecycle::Running(RunningExec::ReturningWrite {
                                    rows: iter,
                                    vm_steps,
                                    abort_snapshot,
                                    pending_changes: stmt_tx.pending_changes.take(),
                                });
                            Ok(StepResult::Row(Row::new(first_row)))
                        } else {
                            let terminal = vm_steps.as_ref().map_or(0, |steps| steps.terminal);
                            let step_cnt = &mut self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                            *step_cnt = step_cnt.wrapping_add(terminal);
                            let completion = inner.finish_activity(
                                hid,
                                ActivityFinish::WriteCompleted {
                                    abort_snapshot,
                                    pending_changes: None,
                                },
                                shared,
                            );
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
                        let executed = vm_steps.map_or(0, |steps| {
                            steps.rows.into_iter().fold(steps.terminal, u32::wrapping_add)
                        });
                        let step_cnt = &mut self.write_vm_counters[sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                        *step_cnt = step_cnt.wrapping_add(executed);
                        let had_stmt_sp = abort_snapshot.stmt_sp_slot.is_some();
                        let mut final_err =
                            inner.abort_write_statement(hid, &err, abort_snapshot, shared);
                        // C's program changed its in-memory schema (OP_ParseSchema) and only
                        // the statement was rolled back: the in-memory cookie stays ahead of
                        // the file until the next cookie check (vdbeCloseStatement restores
                        // no schema)
                        if machine_write_used
                            && had_stmt_sp
                            && !inner.is_autocommit()
                            && final_err.conflict_effect == ConflictResolutionEffect::Abort
                            && let Some(&i_db) = stmt_tx.c_parsed_schema_dbs.iter().find(|&&i| i != 1)
                                .or(stmt_tx.c_parsed_schema_dbs.first())
                        {
                            inner.db_set.c_note_cookie_ahead(i_db);
                        }
                        if let Some(mut vm) = parked_vm {
                            if err.code != ErrorCode::Interrupt
                                && !vm.not_halted
                                && let Err(int_err) = vdbe_host::complete_parked_write_progress(inner, &mut vm)
                            {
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
                            && let Some(offset) = stmt_tx.legacy_schema_reparse_offset
                            && final_err == err
                        {
                            // V1 step keeps the nested parser's connection offset.
                            // Reset/finalize transfer the outer statement error.
                            inner.c_error_byte_offset = i32::try_from(offset).unwrap_or(-1);
                            return Err(final_err.with_offset(offset));
                        }
                        // OP_Transaction found the schema cookie of the file changed:
                        // sqlite3ResetOneSchema(), then sqlite3_step() prepares the statement
                        // again (sqlite3Reprepare) and runs it once more
                        if machine_write_used
                            && self.mode == PrepareMode::V2
                            && err.code == ErrorCode::Schema
                            && final_err.code == ErrorCode::Schema
                            && self.c_write_schema_retries < SQLITE_MAX_SCHEMA_RETRY
                        {
                            self.c_write_schema_retries += 1;
                            inner.ensure_schemas_loaded_for_prepare(true)?;
                            self.expired = true;
                            self.lifecycle = StatementLifecycle::Ready;
                            return self.start_execution_in_session(hid, shared, inner);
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
        vm: &mut sqliters_vdbe::vdbe::Vdbe,
        completion: Result<()>,
    ) -> Result<StepResult> {
        let progress = vdbe_host::complete_parked_write_progress(inner, vm);
        self.write_vm_counters = vm.a_counter;
        let result = progress.and(completion);
        self.complete_parked_returning_step(result)
    }

    fn complete_parked_returning_step(&mut self, result: Result<()>) -> Result<StepResult> {
        self.lifecycle = StatementLifecycle::Halted {
            last_error: result.as_ref().err().cloned(),
        };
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
            inner.runtime.stmt_timestamp_ms = Some(inner.db_set.current_unix_millis());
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
                self.complete_parked_returning(inner, &mut state.vm, completion)
            }
            Err(error) => {
                let mut final_err = inner.abort_write_statement(hid, &error, state.abort_snapshot, shared);
                if error.code != ErrorCode::Interrupt
                    && !state.vm.not_halted
                    && let Err(int_err) = vdbe_host::complete_parked_write_progress(inner, &mut state.vm)
                {
                    final_err = SqliteError::new(int_err.code, &final_err.message);
                }
                self.write_vm_counters = state.vm.a_counter;
                self.complete_parked_returning_step(Err(final_err))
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

            RunningExec::Machine { .. } => self.machine_advance(hid, shared, inner),


            RunningExec::MaterializedRead {
                rows,
                vm_steps,
                read_instances,
            } => {
                if let Err(e) = inner.check_any_interrupted() {
                    let r_insts = std::mem::take(read_instances);
                    let _ = inner.finish_activity(
                        hid,
                        ActivityFinish::ReadAborted {
                            read_instances: r_insts,
                        },
                        shared,
                    );
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(e.clone()),
                    };
                    return Err(e);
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
                    let r_insts = std::mem::take(read_instances);
                    let _ = inner.finish_activity(
                        hid,
                        ActivityFinish::ReadAborted {
                            read_instances: r_insts,
                        },
                        shared,
                    );
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(e.clone()),
                    };
                    Err(e)
                } else {
                    let r_insts = std::mem::take(read_instances);
                    let fin_res = inner.finish_activity(
                        hid,
                        ActivityFinish::ReadDone {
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
                // sqlite3VdbeList (vdbeaux.c:2526-2538; trunk 1e167bc):
                // advance first (`sqlite3VdbeNextOpcode`); only when another opcode remains
                // (`rc == SQLITE_OK`) check interrupt and `p->expired == 1` so an EXPLAIN
                // already at EOF returns SQLITE_DONE without inspecting P4.
                if let Some(vals) = rows.next() {
                    if let Some(prog) = explain.clone() {
                        if let Err(e) = inner.check_any_interrupted() {
                            let _ = inner.finish_explain(hid, &prog, shared);
                            self.lifecycle = StatementLifecycle::Halted { last_error: Some(e.clone()) };
                            return Err(e);
                        }
                        let expired = self.expired
                            || self.compiled_c_expire_seq != inner.db_set.c_expire_seq()
                            || self.compiled_c_expire_using != inner.db_set.c_expire_using_stamp(prog.btree_mask);
                        if expired {
                            let e = SqliteError::new(ErrorCode::Schema, "database schema has changed");
                            let _ = inner.finish_explain(hid, &prog, shared);
                            self.lifecycle = StatementLifecycle::Halted { last_error: Some(e.clone()) };
                            return Err(e);
                        }
                    }
                    Ok(StepResult::Row(Row::new(vals)))
                } else if explain.is_some() {
                    // sqlite3VdbeNextOpcode returns DONE without sqlite3VdbeHalt.
                    Ok(StepResult::Done)
                } else {
                    let _ = inner.finish_activity(hid, ActivityFinish::NoLock, shared);
                    self.lifecycle = StatementLifecycle::Halted { last_error: None };
                    Ok(StepResult::Done)
                }
            }

            RunningExec::ReturningWrite {
                rows,
                vm_steps,
                abort_snapshot,
                pending_changes,
            } => {
                if let Err(e) = inner.check_any_interrupted() {
                    let snap = abort_snapshot.clone();
                    let final_err = inner.abort_write_statement(hid, &e, snap, shared);
                    self.lifecycle = StatementLifecycle::Halted {
                        last_error: Some(final_err.clone()),
                    };
                    return Err(final_err);
                }

                if let Some(vals) = rows.next() {
                    let delta =
                        vm_steps.as_mut().map_or(0, vdbe_host::ReturningVmSteps::next_row);
                    let step_cnt = &mut self.write_vm_counters
                        [sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP];
                    *step_cnt = step_cnt.wrapping_add(delta);
                    Ok(StepResult::Row(Row::new(vals)))
                } else {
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

impl CompiledArtifacts {
    fn read_db_mask(&self, machine: Option<&sqliters_vdbe::vdbeaux::Program>) -> Option<u32> {
        machine.map(|program| program.btree_mask)
            .or_else(|| self.ast_read_db_mask.map(u32::from))
    }
}

fn compute_op_transaction_db_mask(
    artifacts: &CompiledArtifacts,
    usage: Option<&cgen::SelectSchemaUse>,
    c_machine: Option<&sqliters_vdbe::vdbeaux::Program>,
    c_write: Option<&sqliters_vdbe::vdbeaux::Program>,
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
    None
}

#[cfg(test)]
thread_local! {
    /// Statements completed by a direct point plan on this thread (test instrumentation).
    static POINT_DML_PLAN_RUNS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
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
        Expr::InTable { expr: v, args, .. } => {
            collect_expr_params(v, max_idx, named);
            // parse.y:1563 `expr in_op nm dbnm paren_exprlist`: a parameter in an argument of
            // the table-valued function counts (sqlite3ExprAssignVarNumber)
            for a in args {
                collect_expr_params(a, max_idx, named);
            }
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
                && ast_window::is_window_bound_constant(e)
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

        for with_authorizer in [false, true] {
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
                    if with_authorizer {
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
                    // (an authorizer no longer sends the statement to the core: C's generator asks it, F1.6)
                    assert!(stmt.c_program_for_testing().is_some());
                    db.progress_handler(1, Some(Box::new(|| true))).unwrap();
                    let error = stmt.step().unwrap_err();
                    // sqlite3Step (vdbeapi.c:~903): a legacy statement reports SQLITE_ERROR
                    // whichever way the program was interrupted
                    let legacy = mode == PrepareMode::V1;
                    assert_eq!(
                        error.code,
                        if legacy {
                            ErrorCode::Error
                        } else {
                            ErrorCode::Interrupt
                        }
                    );
                    assert!(stmt.c_step_autoreset_transfers_diagnostic());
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
        // (with and without an authorizer: C's generator asks it, the program is the same)
        for with_authorizer in [false, true] {
            for (cancel_at, terminal_steps, expected_rows) in [(0, 62, 2), (61, 61, 0), (62, 62, 2)]
            {
                let db = Connection::open_in_memory().unwrap();
                db.execute_batch(
                    "PRAGMA foreign_keys=ON;
                     CREATE TABLE item(k INTEGER PRIMARY KEY, label TEXT);",
                )
                .unwrap();
                if with_authorizer {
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

        for with_authorizer in [false, true] {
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
            if with_authorizer {
                db.set_authorizer(Some(Box::new(|_, _, _, _, _| AuthorizerResult::Ok)))
                    .unwrap();
            }
            let mut stmt = db
                .prepare(
                    "INSERT INTO item(id,owner,value) VALUES(?1,1,'one'),(?2,1,'two')
                     RETURNING id AS written,owner;",
                )
                .unwrap();
            // (an authorizer no longer sends the statement to the core: C's generator asks it, F1.6)
                    assert!(stmt.c_program_for_testing().is_some());

            stmt.bind(1, Value::Integer(10)).unwrap();
            stmt.bind(2, Value::Integer(11)).unwrap();
            assert!(matches!(stmt.step().unwrap(), StepResult::Row(_)));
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
        // (SQLITE_TEST only: C without it ignores the unknown pragma)
        assert_eq!(lock_st.rows.len(), if cfg!(feature = "test-diagnostics") { 3 } else { 0 });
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
        // build.c:5857 (`sqlite3KeyInfoOfIndex`): `zColl==sqlite3StrBINARY ? 0 : sqlite3LocateCollSeq`
        // — an explicit `COLLATE BINARY` index resolves the connection's custom `"BINARY"` comparator.
        conn.execute_batch(
            "CREATE TABLE t(x TEXT, y TEXT);
             CREATE INDEX ix ON t(x COLLATE BINARY);
             CREATE INDEX iy ON t(y COLLATE BINARY DESC);
             INSERT INTO t VALUES ('a', 'one'), ('b', 'two'), ('c', 'three');"
        ).unwrap();

        for sql in cases {
            calls.lock().unwrap().clear();
            let mut legacy = conn.prepare_v1(sql).unwrap();
            run(&conn, &mut legacy);
            let pairs = std::mem::take(&mut *calls.lock().unwrap());
            assert_eq!(!pairs.is_empty(), uses_comparator);
            assert!(legacy.c_step_autoreset_transfers_diagnostic());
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
        for use_machine in [true] {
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

            // (every form of the pragma runs C's program)
            for other in ["PRAGMA quick_check(t)", "PRAGMA main.integrity_check(t)",
                          "PRAGMA main.quick_check(typed)"] {
                let mut statement = db.prepare(other).unwrap();
                assert_eq!(statement.c_program_for_testing().is_some(), use_machine);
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
            assert_eq!(program.a_op.len(), 34);
            let op = &program.a_op[17];
            assert_eq!((op.opcode, op.p1, op.p2, op.p3, op.p5), (OP_IsType, 1, 23, 0, 0x1c));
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
            assert_eq!(program.a_op.len(), 37);
            for (pc, p1, p3, p5) in [(17, 1, 0, 0x1b), (20, -1, 3, 0x1c)] {
                let op = &program.a_op[pc];
                assert_eq!((op.opcode, op.p1, op.p2, op.p3, op.p5),
                    (OP_IsType, p1, 26, p3, p5));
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
            assert_eq!(program.a_op.len(), 38);
            for (pc, p1, p3, p5) in [(17, 1, 0, 0x1b), (21, -1, 3, 0x1c)] {
                let op = &program.a_op[pc];
                assert_eq!((op.opcode, op.p1, op.p2, op.p3, op.p5),
                    (OP_IsType, p1, 27, p3, p5));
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
            assert!(sized.c_program_for_testing().is_some());
            assert_eq!(sized.step().unwrap(), StepResult::Row(Row::new(vec![Value::Text("ok".into())])));
            sized.finalize().unwrap();
        }
    }

    #[test]
    fn sized_blob_main_quick_check_uses_resolved_affinity() {
        use sqliters_vdbe::opcodes::{OP_IsType, OP_Next};
        use sqliters_vdbe::vdbe::SQLITE_STMTSTATUS_VM_STEP;

        for (declared, opcodes, type_tests) in [
            ("BLOB(8)", 28, 0),
            ("BLOB(32)", 28, 0),
            ("bLoB ( 16 )", 28, 0),
            ("opaque BLOB", 28, 0),
            ("BLOB TEXT", 34, 1),
            ("BLOB INT", 37, 2),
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

        for declared in ["", "BLOB ", "BLOB(8) "] {
            let db = Connection::open_in_memory().unwrap();
            db.execute_batch(&format!(
                "CREATE TABLE t(x {declared}NOT NULL);
                 INSERT INTO t VALUES (0),(2.5),('3.0'),(x'0102');"
            )).unwrap();
            let mut stmt = db.prepare("PRAGMA main.quick_check(t)").unwrap();
            let program = stmt.c_program_for_testing().unwrap();
            assert_eq!(program.a_op.len(), 36);
            let type_check = &program.a_op[17];
            assert_eq!((type_check.opcode, type_check.p1, type_check.p2, type_check.p3, type_check.p5),
                (OP_IsType, 1, 25, 0, 0x0d));
            assert_eq!(type_check.p4, P4::Int32(5));
            let column = &program.a_op[18];
            assert_eq!((column.opcode, column.p1, column.p2, column.p3, column.p5),
                (OP_Column, 1, 0, 3, 0));
            let not_null = &program.a_op[19];
            assert_eq!((not_null.opcode, not_null.p1, not_null.p2), (OP_NotNull, 3, 25));
            assert_eq!(program.a_op[25].opcode, OP_Next);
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
            assert_eq!(program.a_op.len(), 39);
            for (pc, target, mask) in [(17, 22, 0x0d), (22, 28, 0x1c)] {
                let op = &program.a_op[pc];
                assert_eq!((op.opcode, op.p1, op.p2, op.p3, op.p5),
                    (OP_IsType, 1, target, 0, mask));
                assert_eq!(op.p4, P4::Int32(5));
            }
            assert_eq!(program.a_op[18].opcode, OP_Column);
            assert_eq!((program.a_op[19].opcode, program.a_op[19].p2), (OP_NotNull, 22));
            assert_eq!((program.a_op[21].opcode, program.a_op[21].p2), (OP_Goto, 24));
            assert_eq!(program.a_op[24].opcode, OP_ResultRow);
            assert_eq!(program.a_op[28].opcode, OP_Next);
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
            assert_eq!(program.a_op.len(), 42);
            for (pc, p1, p2, p3, mask) in [(17, 1, 22, 0, 0x0d), (22, 1, 31, 0, 0x1b),
                                          (25, -1, 31, 3, 0x1c)] {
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
            assert_eq!(program.a_op.len(), 44);
            for (pc, p1, p2, p3, mask) in [(17, 1, 23, 0, 0x0d), (23, 1, 33, 0, 0x1b),
                                          (27, -1, 33, 3, 0x1c)] {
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
        assert!(other.c_program_for_testing().is_some());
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
mod c_reference_tests;
#[cfg(test)]
mod c_align_5g_tests;
#[cfg(all(test, feature = "ext-series"))]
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
mod y13_collation_tests;
#[cfg(test)]
mod c_align_h5_tests;
#[cfg(test)]
mod c_align_h6_tests;
#[cfg(test)]
mod c_align_h7_tests;
#[cfg(all(test, feature = "ext-series"))]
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
mod tek_c_yolu_tests;
#[cfg(test)]
mod c_align_m1_tests;
#[cfg(test)]
mod c_align_m2_tests;
#[cfg(test)]
mod c_align_m3_tests;
#[cfg(all(test, feature = "ext-series"))]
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
            ("PRAGMA cell_size_check", Some(i64::from(cfg!(feature = "oversize-cell-check")))),
            ("PRAGMA cell_size_check=1", None),
            ("PRAGMA cell_size_check", Some(1)),
            ("PRAGMA cell_size_check=off", None),
            ("PRAGMA cell_size_check", Some(i64::from(cfg!(feature = "oversize-cell-check")))),
            ("PRAGMA main.cell_size_check=yes", None),
            ("PRAGMA temp.cell_size_check", Some(1)),
            ("PRAGMA cell_size_check=foo", None),
            ("PRAGMA cell_size_check", Some(i64::from(cfg!(feature = "oversize-cell-check")))),
            ("PRAGMA cell_size_check(true)", None),
            ("PRAGMA cell_size_check", Some(1)),
            ("PRAGMA cell_size_check=-1", None),
            ("PRAGMA cell_size_check", Some(i64::from(cfg!(feature = "oversize-cell-check")))),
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

/// sqlite3VdbeExpandSql (vdbetrace.c:70-185): inside a nested execution (`db->nVdbeExec>1`) every line is
/// shown as an SQL comment ("-- "); otherwise each host parameter (findNextHostParameter) is replaced
/// by its value: NULL, an integer, a real ("%!.15g"), a quoted string ("'%q'"), zeroblob(N)
/// or a blob literal. The text is built in a `StrAccum` limited to `limit` (`aLimit[SQLITE_LIMIT_LENGTH]`);
/// `None` is C's NULL (TOOBIG). Also the zero-blob lengths of `Statement::param_zero` ("zeroblob(%d)":
/// vdbetrace.c, `pVar->flags & MEM_Zero`).
pub(crate) fn expand_sql_z(
    raw: &str,
    params: &[Value],
    zero: &[i32],
    named: &HashMap<String, usize>,
    nested: bool,
    limit: usize,
) -> Option<String> {
    use sqliters_codegen::tk::TK_VARIABLE;
    use sqliters_codegen::tokenize::sqlite3_get_token;
    use sqliters_vdbe::printf::{StrAccum, str_vappendf};
    // vdbetrace.c:89 `sqlite3StrAccumInit(&out, 0, 0, 0, db->aLimit[SQLITE_LIMIT_LENGTH])`: every piece is
    // appended through the accumulator, whose `mxAlloc` is the length limit; a TOOBIG result is NULL.
    let mut out = StrAccum::new(0, limit);
    let finish = |out: StrAccum| out.finish().ok().map(|b| String::from_utf8_lossy(&b).into_owned());
    if nested {
        let mut rest = raw;
        while !rest.is_empty() {
            let end = rest.find('\n').map_or(rest.len(), |i| i + 1);
            out.append(b"-- ");
            out.append(rest[..end].as_bytes());
            rest = &rest[end..];
        }
        return finish(out);
    }
    if params.is_empty() {
        out.append(raw.as_bytes());
        return finish(out);
    }
    let z = raw.as_bytes();
    let mut i = 0usize;
    let mut next_index = 1usize;
    while i < z.len() {
        // findNextHostParameter: the text before the next variable token
        let mut n = 0usize;
        let mut ntoken = 0usize;
        while i + n < z.len() {
            let (len, t) = sqlite3_get_token(&z[i + n..]);
            if len == 0 {
                n = z.len() - i;
                break;
            }
            if t == TK_VARIABLE {
                ntoken = len;
                break;
            }
            n += len;
        }
        out.append(&z[i..i + n]);
        i += n;
        if ntoken == 0 || i >= z.len() {
            break;
        }
        let tok = &raw[i..i + ntoken];
        let idx = if tok.starts_with('?') {
            if ntoken > 1 { tok[1..].parse::<usize>().unwrap_or(0) } else { next_index }
        } else {
            named.get(tok).copied().unwrap_or(0)
        };
        i += ntoken;
        next_index = next_index.max(idx + 1);
        match idx.checked_sub(1).and_then(|k| params.get(k)) {
            None | Some(Value::Null) => out.append(b"NULL"),
            Some(Value::Integer(v)) => str_vappendf(&mut out, b"%lld", &[Value::Integer(*v)]),
            Some(Value::Real(r)) => str_vappendf(&mut out, b"%!.15g", &[Value::Real(*r)]),
            Some(Value::Text(t)) => {
                // ("'%.*q'": the text ends at a NUL)
                str_vappendf(&mut out, b"'%.*q'", &[Value::Integer(t.len() as i64), Value::RawText(t.as_bytes().to_vec())]);
            }
            Some(Value::Blob(_)) if idx.checked_sub(1).and_then(|k| zero.get(k)).is_some_and(|&z| z > 0) => {
                str_vappendf(&mut out, b"zeroblob(%d)", &[Value::Integer(i64::from(zero[idx - 1]))]);
            }
            Some(Value::RawText(b)) => {
                str_vappendf(&mut out, b"'%.*q'", &[Value::Integer(b.len() as i64), Value::RawText(b.clone())]);
            }
            Some(Value::Blob(b)) => {
                out.append(b"x'");
                for byte in b {
                    str_vappendf(&mut out, b"%02x", &[Value::Integer(i64::from(*byte))]);
                }
                out.append(b"'");
            }
        }
    }
    finish(out)
}

/// A RIGHT or FULL JOIN with USING / NATURAL in any FROM clause of the SELECT (its CTEs,
/// compound terms and FROM subqueries included). C resolves an unqualified USING column of
/// such a join as the COALESCE of its tables while a qualified one keeps its own table's
/// value; the legacy executor stores one value for both, so C's program runs the statement.
fn select_has_right_join_using(sel: &sqliters_syntax::SelectStmt) -> bool {
    use sqliters_syntax::{JoinConstraint, JoinType, SelectCore, TableOrSubquery};
    fn tos(t: &TableOrSubquery) -> bool {
        match t {
            TableOrSubquery::Subquery { query, .. } => select_has_right_join_using(query),
            _ => false,
        }
    }
    fn core(c: &SelectCore) -> bool {
        let SelectCore::Select { from: Some(fc), .. } = c else { return false };
        tos(&fc.head)
            || fc.joins.iter().any(|j| {
                (matches!(j.join_type, JoinType::Right | JoinType::Full)
                    && (j.natural || matches!(j.constraint, Some(JoinConstraint::Using(_)))))
                    || tos(&j.right)
            })
    }
    sel.ctes.iter().any(|c| select_has_right_join_using(&c.query))
        || core(&sel.body.head)
        || sel.body.compounds.iter().any(|(_, c)| core(c))
}

#[cfg(all(test, any(feature = "filestat", feature = "walstat")))]
mod stat_func_tests {
    use super::*;

    #[cfg(feature = "filestat")]
    #[test]
    fn sqlite_filestat_reports_json_for_db_and_unknown_schema() {
        let dir = std::env::temp_dir().join(format!(
            "sqliters-filestat-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("filestat.db");
        let _ = std::fs::remove_file(&db_path);

        let conn = Connection::open(&db_path).unwrap();
        conn.execute_batch("CREATE TABLE t(x); INSERT INTO t VALUES(1);").unwrap();
        let main_json: String = match conn.query("SELECT sqlite_filestat('main')", &[]).unwrap().rows[0][0].clone() {
            Value::Text(s) => s,
            other => panic!("expected text, got {other:?}"),
        };
        assert!(main_json.starts_with("{\"db\":{"), "unexpected filestat: {main_json}");
        assert!(main_json.contains("\"vfs\":\"unix\"") || main_json.contains("\"h\":"), "{main_json}");

        let unknown_json: String = match conn.query("SELECT sqlite_filestat('nosuch')", &[]).unwrap().rows[0][0].clone() {
            Value::Text(s) => s,
            other => panic!("expected text, got {other:?}"),
        };
        assert_eq!(unknown_json, "{}");

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(feature = "walstat")]
    #[test]
    fn sqlite_walstat_reports_wal_index_state() {
        let dir = std::env::temp_dir().join(format!(
            "sqliters-walstat-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let db_path = dir.join("walstat.db");
        let _ = std::fs::remove_file(&db_path);

        let conn = Connection::open(&db_path).unwrap();
        // Before WAL mode, sqlite_walstat('main') returns "{}"
        let empty: String = match conn.query("SELECT sqlite_walstat('main')", &[]).unwrap().rows[0][0].clone() {
            Value::Text(s) => s,
            other => panic!("expected text, got {other:?}"),
        };
        assert_eq!(empty, "{}");

        conn.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE w(x); INSERT INTO w VALUES(42);").unwrap();
        let wal_json: String = match conn.query("SELECT sqlite_walstat('main')", &[]).unwrap().rows[0][0].clone() {
            Value::Text(s) => s,
            other => panic!("expected text, got {other:?}"),
        };
        assert!(wal_json.starts_with("{hdr0:{"), "unexpected walstat: {wal_json}");
        assert!(wal_json.contains("ckpt:{nBackfill:"), "{wal_json}");
        assert!(wal_json.contains("aReadMark:["), "{wal_json}");
        assert!(wal_json.contains("minFrame:"), "{wal_json}");

        drop(conn);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

