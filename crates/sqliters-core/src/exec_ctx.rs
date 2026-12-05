//! The state a running statement works on: the `sqlite3` connection object `db` as the VDBE and the
//! transaction code see it (`ExecContext`), the statement transaction of `Vdbe` (`StmtTxTracker`:
//! `p->iStatement`, `p->usesStmtJournal`), `Savepoint` (sqliteInt.h) and the result of a statement.

use std::collections::{HashMap};
use std::rc::Rc;
use std::sync::Arc;
use sqliters_pager::{LockingMode, TransactionState};
use sqliters_syntax::{BindParam, Expr, QualifiedName, SelectStmt};
use sqliters_types::{DatabaseId, ErrorCode, KeySortOrder, Pgno, Result, RuntimeValue, SqliteError, TextEncoding, Value};
use sqliters_vdbe::{VmRuntimeContext};
use crate::engine::*;
use crate::SmallInstVec;
use crate::db_set::{DatabaseSet, SchemaInstanceId};
use crate::execution_context::{CollationRegistry, CommitCoordinatorHooks, ExecutionContext, FunctionRegistry, MutationPipeline, ProgressTracker};
use crate::schema::{Schema, TableRowKey, scan_index_incremental_with_services, scan_table_incremental_with_services};


/// Materialized result set (`column_names` + `rows`) produced by executing a statement.
#[derive(Debug, Clone, Default)]
pub struct QueryOutput {
    pub column_names: Vec<String>,
    pub rows: Vec<Vec<Value>>,
}

/// Connection-level named SQL savepoint (`sqlite/src/vdbe.c` `OP_Savepoint`).
#[doc(hidden)]
#[derive(Debug, Clone)]
pub struct SqlSavepoint {
    pub name: String,
    /// 0-based physical `Pager` subsavepoint slot index corresponding to this savepoint.
    pub subsavepoint_depth: usize,
    /// `true` when opened in autocommit mode (marking an implicit transaction savepoint).
    pub is_transaction_savepoint: bool,
    pub schemas_at_open: Vec<(SchemaInstanceId, Schema)>,
    pub schema_gen_at_open: u64,
    pub v1_expire_gen_at_open: u64,
    pub deferred_fk_suspects: FkSuspects,
    pub mutation_len_at_open: usize,
}

/// Snapshot of other active statements on the connection (excluding the currently executing handle).
#[doc(hidden)]
#[derive(Debug, Clone, Copy, Default)]
pub struct ActivitySummary {
    pub other_active: usize,
    pub other_readers: usize,
    pub other_writers: usize,
    pub other_read_db_mask: u16,
    pub other_write_db_mask: u16,
    /// Keys ([`vtab_cursor_key`]) of the virtual tables other active statements have a
    /// cursor positioned on (0 = unused slot, 1 = "some table": more than fit here).
    pub other_vtab_cursors: [u64; 4],
}

#[derive(Debug, Clone)]
pub(crate) struct UpdateCaseVisits {
    pub(crate) evaluations: usize,
    pub(crate) taken: Vec<usize>,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct DmlScanCounts {
    pub(crate) visited: usize,
    pub(crate) matched: usize,
}

/// Whether a sub-select reads nothing outside itself (C codes such a sub-select under
/// `OP_Once`: it runs once per run of its program frame). Decided once per sub-select.
pub(crate) fn once_select_is_contained(ctx: &mut ExecContext<'_>, sub: &SelectStmt, ctes: &CteStore) -> bool {
    let key = sub as *const SelectStmt as usize;
    if let Some((known_sel, known)) = ctx.stmt_tx.once_select_contained.get(&key)
        && **known_sel == *sub
    {
        return *known;
    }
    let contained = crate::dml_c::select_is_self_contained_in_scope(ctx.db_set, sub, ctes);
    ctx.stmt_tx.once_select_contained.insert(key, (Box::new(sub.clone()), contained));
    contained
}

/// The OP_Once value kept for `sub` in the current program frame, if any.
pub(crate) fn once_select_value(ctx: &ExecContext<'_>, sub: &SelectStmt) -> Option<Value> {
    let key = (sub as *const SelectStmt as usize, ctx.stmt_tx.current_frame_id());
    ctx.stmt_tx.once_select_values.get(&key).filter(|(s, _)| **s == *sub).map(|(_, v)| v.clone())
}

/// Keeps the OP_Once value of `sub` for the current program frame.
pub(crate) fn set_once_select_value(ctx: &mut ExecContext<'_>, sub: &SelectStmt, v: Value) {
    let key = (sub as *const SelectStmt as usize, ctx.stmt_tx.current_frame_id());
    ctx.stmt_tx.once_select_values.insert(key, (Box::new(sub.clone()), v));
}

impl StmtTxTracker {

    /// The current program frame (0: the statement's own program).
    pub(crate) fn current_frame_id(&self) -> u64 {
        self.frame_ids.last().copied().unwrap_or(0)
    }
}

/// A statement run's auxiliary function data (shared by clones of the tracker).
#[derive(Default, Clone)]
pub struct StmtFunctionAux(
    pub(crate) std::sync::Arc<std::sync::Mutex<sqliters_vdbe::function_aux::FunctionAuxDataStore>>,
);

impl std::fmt::Debug for StmtFunctionAux {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("StmtFunctionAux")
    }
}

/// Per-statement tracking of `DatabaseId` slots locked or dirtied during a single execution.
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct StmtTxTracker {
    /// The tables (database, root page) the other running statements' C programs open write
    /// cursors on (`sqlite3VdbeOtherWriter`, OP_NoWriter)
    pub(crate) other_write_roots: Vec<(usize, u32)>,
    /// The databases whose schema an `OP_ParseSchema` of this statement's C program loaded
    /// again (C's in-memory schema, which a statement rollback does not restore)
    pub(crate) c_parsed_schema_dbs: Vec<usize>,
    /// `db->nSqlExec`: the OP_SqlExec of this statement whose sqlite3_exec() is running
    pub(crate) n_sql_exec: u8,
    /// The (database, name, sql) rows a full `OP_ParseSchema` reload of this statement read
    pub(crate) c_reloaded_rows: Vec<(usize, String, Option<String>)>,
    /// Runtime parser offset retained by an executed V1 schema reparse.
    pub(crate) legacy_schema_reparse_offset: Option<usize>,
    /// The inner quick_check error from evaluating a STRICT virtual column.
    pub(crate) add_column_virtual_type_error: Option<SqliteError>,
    /// Instruction/progress tracker for `Engine`-executed writes (`CREATE INDEX`, fallback `RETURNING`).
    pub(crate) engine_vm_tracker: Option<crate::vdbe_host::EngineVmTracker>,
    /// The prepared SELECT scans an RTree before probing an ordinary table by rowid.
    pub(crate) rtree_rowid_join: Option<RtreeRowidJoinPlan>,
    /// The xBestIndex result from preparation of a simple virtual-table scan.
    pub(crate) prepared_vtab_scan: Option<Arc<PreparedVtabScan>>,
    pub(crate) prepared_vtab_scalar_projections: Option<PreparedVtabScalarProjections>,
    /// Plan-based counts for the top-level simple SELECT scan.
    pub(crate) read_scan_vm_steps: Option<crate::vdbe_host::ReadScanVmSteps>,
    /// VM step increments at each row and at completion for a buffered SELECT.
    pub(crate) buffered_scan_vm_steps: Option<Vec<u32>>,
    /// Evaluations and selected result arms of each scalar UPDATE SET CASE, by column.
    pub(crate) update_case_visits: Option<HashMap<usize, UpdateCaseVisits>>,
    /// Rows from the full table scan and rows retained by its WHERE clause.
    pub(crate) update_scan_counts: Option<DmlScanCounts>,
    /// Identity of the active INSERT source table reference, scoped to its SELECT.
    pub(crate) insert_select_source: Option<usize>,
    /// Rows visited and produced by a plain INSERT source SELECT.
    pub(crate) insert_select_scan_counts: Option<DmlScanCounts>,
    /// Late `ALTER TABLE ... DROP COLUMN` failure after `bump_schema_cookie` + `reload_schema`.
    pub(crate) late_drop_failed: Option<(SchemaInstanceId, usize, String, String, String)>,
    /// Compile-time DeferFKs for legacy FK code decisions; counters use the live flag.
    pub prepared_defer_fks: Option<bool>,
    pub(crate) prepared_function_generation: Option<u64>,
    /// Bitmask of `DatabaseId` slots whose `Read` transaction was started from `Open` by this statement.
    pub started_read_mask: u16,
    /// Bitmask of `DatabaseId` slots whose `Write` transaction (and optional `stmt_sp_slot`) was entered in this statement.
    pub touched_write_mask: u16,
    /// Bitmask of `DatabaseId` slots read during this statement.
    pub read_db_mask: u16,
    /// Bitmask of `DatabaseId` slots written during this statement.
    pub write_db_mask: u16,
    /// Statement-level subsavepoint slot index when `!autocommit || other_writers > 0`.
    pub stmt_sp_slot: Option<usize>,
    /// Active `OP_Program` frame stack (`Some((schema_inst, schema_rowid))` for user triggers,
    /// `None` for FK action subprograms; `len()` mirrors `Vdbe::nFrame` in `vdbe.c:7683`).
    pub subprogram_stack: Vec<Option<(SchemaInstanceId, i64)>>,
    /// Set while the transfer optimisation writes a row: the storage form of the source row.
    pub insert_real_as_int: Option<bool>,
    /// Set while an UPDATE writes a row: per secondary index (in the order the statement holds
    /// them), whether C rewrites its entry (`aRegIdx[i] != 0` in update.c). Entries of the
    /// other indexes are left untouched and the table row is overwritten in place.
    pub update_index_rewrite: Option<(Pgno, Vec<bool>)>,
    /// Number of sort operations entered by this write statement's engine path.
    pub(crate) sort_operations: u32,
    /// Set while an UPDATE writes a row: whether this statement stores integral values of
    /// REAL-affinity columns as integers (see `real_cols_stored_as_int_on_update`).
    pub update_real_as_int: Option<bool>,
    /// Set while a one-pass DELETE removes a row: root of the index the scan runs on
    /// (`iIdxNoSeek` of `sqlite3GenerateRowDelete`), whose entry is deleted after the table row.
    pub delete_idx_no_seek: Option<Pgno>,
    /// SQL journal transitions prepared by this result-producing statement.
    pub(crate) staged_journal_modes: SmallInstVec,
    /// The statement's own TEMP SetCookie invalidated other prepared statements.
    pub(crate) temp_ddl_expired: bool,
    /// All participants passed the preflight for a shared journal-mode transition.
    pub(crate) coordinated_journal_mode: bool,
    /// (OP_JournalMode) the program changes the journal mode of one database only
    pub(crate) journal_mode_single_target: bool,
    /// A preparation whose cleanup failed must not be retried or leave the connection usable.
    pub(crate) journal_mode_cleanup_error: Option<SqliteError>,
    /// Inner schema token from an automatic PRAGMA table filter, for legacy sqlite3_step.
    pub(crate) pragma_schema_error_offset: Option<usize>,
    /// A real xConnect reached during preparation with a pending default interrupt.
    pub(crate) interrupt_vtab_declaration: bool,
    /// Statement-local change count for a write suspended at a result row.
    pub pending_changes: Option<i64>,
    /// Nesting of `execute_read_body` / `execute_write_body` (a statement run from inside
    /// another one). The cursors of a statement are closed when the outermost one ends.
    pub exec_depth: u32,
    /// A schema-free SELECT with an explicit registered NOCASE or RTRIM comparison.
    pub(crate) explicit_collation_override: bool,
    /// The rowids a `rowid IN (...)` loop seeks, ascending (left by the access plan for the
    /// replay of the loop's cursor, `cscan.rs`).
    pub c_rowid_in: Option<Vec<i64>>,
    /// The rowid the `rowid = X` loop of the running DELETE / UPDATE seeks — `cscan.rs`.
    pub c_rowid_seek: Option<i64>,
    /// The lower bound the rowid-range loop of the running DELETE / UPDATE seeks
    /// (`Some(None)`: the range has no lower bound, the loop starts with `OP_Rewind`; the
    /// flag: `OP_SeekGT`) — `cscan.rs`.
    pub c_rowid_lo: Option<Option<(i64, bool)>>,
    /// The upper seek bound for a backwards rowid loop. `Some(None)` means `OP_Last`.
    pub(crate) c_rowid_hi: Option<Option<(i64, bool)>>,
    /// Set only for a simple mixed-index write after validating the active snapshot.
    pub(crate) reverse_mixed_scan: bool,
    /// Set when REPLACE resolved a rowid conflict by keeping the table row (only its index
    /// entries are deleted, `insert.c` `case OE_Replace`) on a table without any index:
    /// `(table root, rowid)`. C's data cursor was then only positioned by `OP_NotExists` and
    /// never parsed the old cell (`BtCursor.info.nSize==0`), so `sqlite3BtreeInsert` does not
    /// use `btreeOverwriteCell` for a record of the same size — it builds the new cell and
    /// clears the old one. (With an index, `sqlite3GenerateRowIndexDelete` reads the old row
    /// through the data cursor, which parses the cell.)
    pub replace_unparsed_row: Option<(Pgno, i64)>,
    /// `(sub-program depth, table root, rowid, b-tree serial)` of the table row the statement
    /// running at that depth wrote last, when it replaced an existing row in place (no
    /// rebalance). C's write cursor is still on that row; when the next row to check has the
    /// following rowid, `OP_NotExists` gets to it with `sqlite3BtreeNext` and parses its cell
    /// (`sqlite3BtreeTableMoveto`), so the insert that follows does overwrite a record of the
    /// same size — the "cursor not parsed" cases of `replace_unparsed_row` /
    /// `update_unparsed_cursor` do not apply to that row. One entry per depth (a statement
    /// has one write cursor on its table); dropped when the statement at that depth ends
    /// ([`Self::close_write_cursor`]) and void once the b-tree no longer reports the row
    /// (`Btree::in_place_row`: another cursor wrote to the tree).
    pub in_place_cursors: Vec<(usize, Pgno, i64, u64)>,
    /// `(table root, sub-program depth)` of a running two-pass UPDATE whose second pass reads
    /// no column of the old row before `OP_Insert`: every column is assigned from expressions
    /// without column references, no index is rewritten, no trigger or foreign key needs the
    /// old row. C's data cursor is then only positioned by `OP_NotExists` (cell not parsed),
    /// so a record of the same size is not written over the old one (`btreeOverwriteCell`).
    pub update_unparsed_cursor: Option<(Pgno, usize)>,
    /// `OP_Once`: scalar sub-selects of the running UPDATE's SET expressions that do not refer
    /// to the row being updated (address of the `SelectStmt`, cached value once computed). C
    /// codes such a sub-select so that it runs once, the first time a row needs it; the rows
    /// updated after that see the same value even when the sub-select reads the table being
    /// updated.
    pub once_subqueries: Vec<(usize, Option<Value>)>,
    /// `OP_Once` for an uncorrelated scalar or EXISTS sub-select anywhere in the statement:
    /// its value in this run of the program frame (by sub-select address and frame), and
    /// whether each sub-select was found self-contained.
    /// (Keyed by address: the engine evaluates transient copies of sub-selects too, so an
    /// entry also keeps the sub-select it was made for and is used only for an equal one.)
    pub once_select_values: HashMap<(usize, u64), (Box<SelectStmt>, Value)>,
    pub once_select_contained: HashMap<usize, (Box<SelectStmt>, bool)>,
    /// Ids of the `subprogram_stack` frames (each OP_Program run has fresh OP_Once flags).
    pub frame_ids: Vec<u64>,
    pub next_frame_id: u64,
    /// `OP_Once` at the start of the program: the value of each call of a deterministic
    /// application-defined function whose arguments are constant (address of the call), as C
    /// factors such an expression out of the loops (`sqlite3ExprIsConstant`, okConstFactor).
    pub once_functions: HashMap<usize, RuntimeValue>,
    /// The statement's `Vdbe.pAuxData`: what functions keep with sqlite3_set_auxdata() during
    /// this run (by call site, or statement-wide under a negative key).
    pub function_aux: StmtFunctionAux,
    /// Request to the next virtual-table scan that is opened: 1 = let the cursor step row
    /// by row (`VirtualCursor::set_lazy`), 2 = the same if the scan needs no sorting by
    /// the engine. Cleared when the scan is opened; `vtab_lazy_on` says what it got.
    pub vtab_lazy_req: u8,
    pub vtab_lazy_on: bool,
    /// The plan of the virtual-table scan opened last delivers its rows in the order of
    /// the statement's ORDER BY (`orderByConsumed`): no sorting by the engine.
    pub vtab_order_consumed: bool,
    /// The columns of FROM-subqueries that returned no row, by the address of the subquery,
    /// between the evaluation of a FROM clause and the SELECT that reads it.
    pub(crate) empty_sub_cols: Vec<(usize, Vec<ScopedColumn>)>,
    /// The column names of the dropped ORDER BY of an aggregate query without GROUP BY
    /// (read on the first row of its loop, like C's `OP_VColumn` behind the first-row flag).
    pub(crate) agg_order_cols: Vec<String>,
    /// Result expressions are being checked against an all-NULL row because the scan
    /// produced no row.
    pub(crate) dummy_row_eval: bool,
    /// The row a lazily stepped virtual-table scan is on, handed to the SELECT core that
    /// runs once per row (rows, the WHERE terms the scan's plan covers).
    pub(crate) lazy_vtab_preset: Option<(Vec<EvalRow>, Vec<Expr>)>,
    /// The result expressions of an aggregate SELECT are being evaluated: its column
    /// references are TK_AGG_COLUMN in C, so `sqlite3VtabOverloadFunction` does not apply
    /// to function calls there (an FTS5 auxiliary function is "unable to use function ...
    /// in the requested context").
    pub vtab_fn_agg: bool,
    /// Address of the SELECT core that is the whole top-level statement (no compound, no
    /// CTE), 0 otherwise: a row-by-row scan of it that fails part-way has delivered the rows
    /// before the failing one (`sqlite3_step` returned SQLITE_ROW for them).
    pub top_core: usize,
    /// Completed ORDER BY count for the tracked legacy top-N execution.
    pub(crate) legacy_order_sort: Option<u32>,
    /// Those rows (column names, rows), for the statement object to hand out before the error.
    pub partial_rows: Option<(Vec<String>, Vec<Vec<Value>>)>,
    /// `OP_Once` for the right-hand side of `x IN (SELECT ...)`: C fills the ephemeral index
    /// of a sub-select that does not depend on the row once per run of the statement. Keyed by
    /// the address of the sub-select; `None`: it depends on the row (it is run every time).
    /// Only for the top-level statement (a trigger program runs its `OP_Once` once per
    /// invocation).
    pub once_in_subqueries: Vec<(usize, Option<Rc<QueryOutput>>)>,
    /// `Parse.pAinc` (insert.c `AutoincInfo`): one counter per AUTOINCREMENT table the top-level
    /// statement (or one of its triggers) inserts into. The counter is read from
    /// `sqlite_sequence` once, raised by every rowid the statement computes (`OP_MemMax` /
    /// `OP_NewRowid` P3 — also for rows a constraint then rejects), and written back when the
    /// top-level statement completes (`sqlite3AutoincrementEnd`).
    pub autoinc: Vec<AutoincCounter>,
    /// `Parse.pAinc` as a list: the AUTOINCREMENT tables for which the statement's program holds
    /// an INSERT (triggers included). `sqlite3AutoincrementEnd` stores a `sqlite_sequence` row
    /// for each of them that has none yet, even when the statement inserted nothing.
    pub autoinc_coded: Vec<(DatabaseId, String)>,
    /// fkey.c `fkLookupParent`: "if this is an INSERT statement that will insert exactly one
    /// row into the table, raise a constraint immediately instead of incrementing a counter"
    /// — a top-level INSERT with `isMultiWrite == 0`: an immediate foreign key whose parent
    /// row is missing halts the statement before the row is written.
    pub insert_fk_halts_immediately: bool,
    /// The immediate FK check failed before emitting RETURNING or a count row.
    pub fk_check_before_result: bool,
    /// The statement runs inside a transaction (or beside another active statement) *without*
    /// a statement journal, because C's code generator would not have opened one
    /// (`Vdbe.usesStmtJournal == 0`): an ABORT leaves what the statement has written so far.
    pub no_stmt_journal: bool,
    /// A branch of a MULTI-INDEX OR on a virtual table is being scanned (C's
    /// `WHERE_OR_SUBCLAUSE`): no OR plan is considered inside it.
    pub vtab_or_subclause: bool,
    /// While such a branch is scanned: how many leading conjuncts of the scan's WHERE clause
    /// are the terms of the branch itself (they give no constant for `vtab_fixed_columns`).
    pub vtab_or_branch_terms: usize,
    /// The virtual-table scan being opened is the row scan of an UPDATE / DELETE: its WHERE
    /// clause does not go through `sqlite3Select`, so `propagateConstants` has not run on it.
    pub vtab_dml_scan: bool,
    /// Top-level statement immediate FK suspects (`Vdbe::nFkConstraint` in `vdbeaux.c:3306-3309`).
    pub stmt_fk_suspects: Vec<(SchemaInstanceId, String, TableRowKey, usize)>,
    /// Table roots pinned by `OP_CursorLock` during `UPDATE` `OE_Replace` conflict delete triggers
    /// (`(schema_inst, root_pgno, pin_frame_depth)` per `insert.c:2626-2634` and `btree.c:773-775`).
    pub pinned_table_roots: Vec<(SchemaInstanceId, Pgno, usize)>,
    /// Top-level statement SQL text for subprogram trace hooks (`vdbe.c:9247`).
    pub top_level_sql: Option<String>,
    /// The number standing for the running statement's `sqlite3_stmt*` in trace_v2 events.
    pub trace_stmt_id: u64,
    /// `sqlite3_sql()` and `sqlite3_expanded_sql()` of the running statement for trace_v2 events.
    pub trace_stmt_text: Option<(String, String)>,
    /// Parent tables whose `SQLITE_READ` returned `SQLITE_IGNORE` during compile-time FK check (`fkey.c:984-985`).
    pub ignored_fk_parent_tables: Vec<(DatabaseId, String)>,
    /// default_cache_size's OP_SetCookie operand, frozen by the producer at prepare.
    pub prepared_default_cache_size: Option<i32>,
    pub prepared_incremental_vacuum: Option<i32>,
    /// `OP_Expire 0, 1`: advisory expiration requested for all prepared statements on the connection.
    pub advisory_expired_all: bool,
    /// (attachFunc -> sqlite3Init) the column collating-sequence names of every catalog, for
    /// the connection's registry once the statement is done
    pub c_collation_entries: Vec<String>,
    /// How the VACUUM that OP_Vacuum ran failed (`VacuumFail`): 1 lock recovery pending,
    /// 2 poison; `None` for a clean failure
    pub vacuum_fail: Option<u8>,
}

impl StmtTxTracker {
    pub(crate) fn record_insert_select_scan(&mut self, name: &QualifiedName, visited: usize) {
        if self.insert_select_source == Some(std::ptr::from_ref(name).addr()) {
            self.insert_select_scan_counts = Some(DmlScanCounts { visited, matched: 0 });
        }
    }

}

/// See [`StmtTxTracker::autoinc`].
#[derive(Debug, Clone)]
pub struct AutoincCounter {
    pub db_id: DatabaseId,
    pub table_name: String,
    /// `memId+2`: the `sqlite_sequence.seq` value when the statement started (0 without a row).
    pub orig: i64,
    /// `memId`: the largest rowid so far.
    pub cur: i64,
    /// `memId+1`: rowid of the table's `sqlite_sequence` row, if it has one.
    pub seq_rowid: Option<i64>,
}

#[derive(Clone, Copy)]
pub(crate) struct ReadBindings<'a> {
    pub(crate) values: &'a [Value],
    pub(crate) text_encodings: &'a [Option<TextEncoding>],
}

/// Mutable database state passed into statement execution.
pub struct ExecContext<'a> {
    pub db_set: &'a mut DatabaseSet,
    pub connection_encoding: &'a mut TextEncoding,
    pub uri_enabled: bool,
    pub is_connection_readonly: bool,
    pub runtime: &'a mut VmRuntimeContext,
    pub(crate) datetime_schema_location: Option<&'static str>,
    pub(crate) read_bindings: Option<ReadBindings<'a>>,
    pub interrupt_flag: &'a std::sync::atomic::AtomicBool,
    pub functions: &'a FunctionRegistry,
    pub(crate) current_functions: &'a FunctionRegistry,
    pub(crate) authorizer: &'a mut crate::driver::AuthorizerSlot,
    pub collations: &'a CollationRegistry,
    pub progress: &'a mut ProgressTracker,
    pub commit_hooks: &'a mut CommitCoordinatorHooks,
    pub mutation_pipeline: &'a mut MutationPipeline,
    pub strict_subtype: bool,
    pub explicit_tx: &'a mut bool,
    pub implicit_savepoint_tx: &'a mut bool,
    pub in_user_btree_tx: &'a mut bool,
    pub savepoints: &'a mut Vec<SqlSavepoint>,
    pub schema_generation: &'a mut u64,
    pub v1_expire_generation: &'a mut u64,
    pub expire_self_only: &'a mut bool,
    pub schema_changed_in_tx: &'a mut bool,
    pub activity: ActivitySummary,
    pub stmt_tx: &'a mut StmtTxTracker,
    /// Transferred exactly once to the statement when its join rows are ready.
    pub(crate) staged_scalar_projection: Option<Box<StagedScalarProjection>>,
    pub foreign_keys: &'a mut bool,
    pub recursive_triggers: &'a mut bool,
    pub legacy_alter_table: &'a mut bool,
    pub count_changes: &'a mut bool,
    pub wal_autocheckpoint_threshold: &'a mut i32,
    pub default_locking_mode: &'a mut LockingMode,
    pub writable_schema: &'a mut bool,
    pub working_dir: &'a Option<std::path::PathBuf>,
    pub busy_policy: &'a mut BusyPolicy,
    pub rollback_count: &'a mut u64,
    pub deferred_fk_suspects: &'a mut FkSuspects,
    pub trace_hook: &'a mut Option<crate::TraceHookCallback>,
    /// `sqlite3_trace_v2`: the event mask and the callback (`db->mTrace`, `db->trace.xV2`).
    pub trace_v2: &'a mut Option<(u32, crate::TraceV2Callback)>,
    /// `db->mTrace & SQLITE_TRACE_LEGACY`: `trace_hook` is a legacy sqlite3_trace() callback
    pub trace_legacy: bool,
    /// `db->mTrace & SQLITE_TRACE_XPROFILE`
    pub trace_xprofile: bool,
    /// `db->xProfile`
    pub profile_hook: &'a mut Option<Box<dyn FnMut(&str, i64) + Send>>,
    /// The connection's handle counter: a statement a running one prepares (OP_SqlExec, the
    /// statement of an alter.c function or of a pragma table) takes its trace_v2 id from it.
    pub next_handle_id: &'a mut u64,
    pub publish_mirrors: &'a mut dyn FnMut(&VmRuntimeContext, bool, bool, u64),
}

impl ExecContext<'_> {

    #[inline]
    pub(crate) fn in_trigger_program(&self) -> bool {
        self.stmt_tx.subprogram_stack.iter().any(Option::is_some)
    }

    #[inline]
    pub(crate) fn encoding(&self) -> TextEncoding {
        if self.db_set.main_btree().pager().page_count() > 0 {
            self.db_set.main_btree().encoding()
        } else {
            *self.connection_encoding
        }
    }

    pub(crate) fn bound_value<'p>(&self, parameter: &BindParam, params: &'p [Value]) -> Result<&'p Value> {
        let position = match parameter {
            BindParam::Anonymous(i) | BindParam::Numbered(i) | BindParam::Named(_, i) => *i,
        };
        let index = position.saturating_sub(1);
        let value = params.get(index).unwrap_or(&Value::Null);
        // Nested evaluation can use a different set of parameters in the same execution context.
        let encoding = self.read_bindings.filter(|bindings| std::ptr::eq(bindings.values, params))
            .and_then(|bindings| bindings.text_encodings.get(index).copied().flatten())
            .unwrap_or_else(|| self.encoding());
        self.runtime.check_bound_value_limit(value, encoding)?;
        Ok(value)
    }

    #[inline]
    pub(crate) fn publish(&mut self) {
        (self.publish_mirrors)(
            self.runtime,
            *self.explicit_tx,
            *self.implicit_savepoint_tx,
            *self.rollback_count,
        );
    }

    #[inline]
    pub(crate) fn step_tick(&mut self) -> Result<()> {
        if self
            .interrupt_flag
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(SqliteError::new(ErrorCode::Interrupt, "interrupted"));
        }
        self.progress.tick()
    }

    pub(crate) fn call_scalar_rt(
        &mut self,
        name: &str,
        args: &[RuntimeValue],
    ) -> Result<RuntimeValue> {
        self.publish();
        // (an application function that runs SQL runs it on this statement's connection)
        if let Some(invocation) = self.functions.scoped_scalar(name, args.len()) {
            let strict = self.strict_subtype;
            return invocation.call(args, strict, &mut EngineScopedSql { ctx: self });
        }
        let res = self.functions.call_scalar_in_schema(
            name,
            args,
            self.runtime,
            self.strict_subtype,
            self.datetime_schema_location,
        );
        match res {
            Err(e)
                if e.code == ErrorCode::Internal
                    && e.message == "__sqliters_builtin_rtreecheck__" =>
            {
                eval_rtreecheck_in_engine(self, args)
            }
            Err(e)
                if e.code == ErrorCode::Internal
                    && e.message == "__sqliters_builtin_rename_column__" =>
            {
                rename_column_internal_function(self.db_set, args).map(RuntimeValue::plain)
            }
            Err(e)
                if e.code == ErrorCode::Internal
                    && e.message == "__sqliters_builtin_rename_quotefix__" =>
            {
                rename_quotefix_internal_function(self.db_set, self.functions, args).map(RuntimeValue::plain)
            }
            other => other,
        }
    }

    pub(crate) fn scan_table_in_db(
        &mut self,
        db_id: DatabaseId,
        root_pgno: Pgno,
    ) -> Result<Vec<(i64, Vec<u8>)>> {
        self.scan_table_in_db_ordered(db_id, root_pgno, false)
    }

    pub(crate) fn scan_table_in_db_ordered(
        &mut self,
        db_id: DatabaseId,
        root_pgno: Pgno,
        reverse: bool,
    ) -> Result<Vec<(i64, Vec<u8>)>> {
        if root_pgno == 0 {
            // btreeCursor: a root page below 1 is SQLITE_CORRUPT (a corrupt schema)
            return Err(SqliteError::corrupt("database disk image is malformed"));
        }
        let Some(slot) = self.db_set.slot_mut(db_id) else {
            return Ok(Vec::new());
        };
        let Some(ref mut bt) = slot.btree else {
            return Ok(Vec::new());
        };
        let enc = bt.encoding();
        let mut svc = ExecutionContext {
            interrupt_flag: self.interrupt_flag,
            runtime: self.runtime,
            encoding: enc,
            functions: self.functions,
            collations: self.collations,
            progress: self.progress,
            strict_subtype: self.strict_subtype,
        };
        scan_table_incremental_with_services(bt, root_pgno, reverse, &mut svc)
    }

    pub(crate) fn scan_index_in_db(
        &mut self,
        db_id: DatabaseId,
        root_pgno: Pgno,
        orders: Vec<KeySortOrder>,
        reverse: bool,
    ) -> Result<Vec<Vec<u8>>> {
        if root_pgno == 0 {
            // btreeCursor: a root page below 1 is SQLITE_CORRUPT (a corrupt schema)
            return Err(SqliteError::corrupt("database disk image is malformed"));
        }
        let Some(slot) = self.db_set.slot_mut(db_id) else {
            return Ok(Vec::new());
        };
        let Some(ref mut bt) = slot.btree else {
            return Ok(Vec::new());
        };
        let enc = bt.encoding();
        let mut svc = ExecutionContext {
            interrupt_flag: self.interrupt_flag,
            runtime: self.runtime,
            encoding: enc,
            functions: self.functions,
            collations: self.collations,
            progress: self.progress,
            strict_subtype: self.strict_subtype,
        };
        scan_index_incremental_with_services(bt, root_pgno, orders, reverse, &mut svc)
    }

    /// Ensures `db_id` has at least a `Read` transaction open (`OP_Transaction` `P2 = 0`),
    /// optionally refreshing its cached `Schema` if the schema cookie changed.
    pub(crate) fn ensure_read_db(&mut self, db_id: DatabaseId, check_schema: bool) -> Result<()> {
        let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
        self.stmt_tx.read_db_mask |= bit;
        let autocommit = !*self.explicit_tx && !*self.implicit_savepoint_tx;
        let Some(slot) = self.db_set.slot_mut(db_id) else {
            return Ok(());
        };
        let Some(ref mut bt) = slot.btree else {
            return Ok(());
        };
        if bt.transaction_state() == TransactionState::Open {
            self.busy_policy.retry_btree(bt, |b| b.begin_read())?;
            self.stmt_tx.started_read_mask |= bit;
            if !autocommit {
                *self.in_user_btree_tx = true;
            }
        }
        let reloaded = if check_schema {
            let was_loaded = slot.schema.loaded;
            let prev_cookie = slot.schema.schema_cookie;
            let slot_name = slot.name.clone();
            slot.schema.ensure_fresh_in_tx_for_schema(bt, &slot_name)?;
            !was_loaded || slot.schema.schema_cookie != prev_cookie
        } else {
            false
        };
        // sqlite3InitOne: a database other than TEMP read again once ENC(db) is fixed must
        // use ENC(db) ("attached databases must use the same text encoding as main
        // database"; initone_error_out leaves the schema unloaded).
        if reloaded
            && db_id != DatabaseId::TEMP
            && (db_id != DatabaseId::MAIN || self.db_set.c_encoding_fixed())
        {
            let conn_enc = self.encoding();
            if let Some(slot) = self.db_set.slot_mut(db_id)
                && let Some(bt) = slot.btree.as_ref()
                && bt.pager().page_count() > 0
                && bt.encoding() != conn_enc
            {
                slot.schema = crate::schema::Schema::default();
                return Err(SqliteError::new(
                    ErrorCode::Error,
                    "attached databases must use the same text encoding as main database",
                ));
            }
        }
        if reloaded {
            let Some(slot) = self.db_set.slot_mut(db_id) else {
                return Ok(());
            };
            slot.schema.rebind_collations(self.collations);
            self.db_set.reconcile_temp_triggers()?;
        }
        Ok(())
    }

    /// Ensures `db_id` has an active `Write` transaction (`OP_Transaction` `P2 = 1`) and
    /// initializes any active SQL savepoints + statement subsavepoint on `db_id`'s pager.
    pub(crate) fn ensure_write_db(&mut self, db_id: DatabaseId, check_schema: bool) -> Result<()> {
        // OP_Transaction (P2 != 0): "if( pOp->p2 && (db->flags & SQLITE_QueryOnly)!=0 )"
        if self.db_set.c_query_only() {
            return Err(SqliteError::new(ErrorCode::ReadOnly, "attempt to write a readonly database"));
        }
        if db_id == DatabaseId::TEMP && !self.db_set.is_temp_open() {
            let enc = self.encoding();
            self.db_set.ensure_temp_open(enc, *self.writable_schema)?;
        }
        let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
        self.stmt_tx.write_db_mask |= bit;
        self.stmt_tx.read_db_mask |= bit;
        let autocommit = !*self.explicit_tx && !*self.implicit_savepoint_tx;
        let required_depth = self.stmt_tx.stmt_sp_slot
            .map_or(self.savepoints.len(), |slot| (slot + 1).max(self.savepoints.len()));
        let tx_savepoint = self
            .savepoints
            .first()
            .is_some_and(|sp| sp.is_transaction_savepoint);

        let in_cookie_scope = self.db_set.in_cookie_scope();
        let slot = self
            .db_set
            .slot_mut(db_id)
            .ok_or_else(|| SqliteError::new(ErrorCode::Error, "unknown database slot"))?;
        let bt = slot
            .btree
            .as_mut()
            .ok_or_else(|| SqliteError::new(ErrorCode::Error, "database is not open"))?;

        let was_write = bt.transaction_state() == TransactionState::Write;
        if was_write {
            bt.pager_mut().ensure_subsavepoints(required_depth)?;
        } else {
            bt.pager_mut().set_transaction_savepoint(tx_savepoint);
            self.busy_policy.retry_btree(bt, |b| {
                b.pager_mut()
                    .begin_write_with_savepoint_depth(required_depth)
            })?;
        }
        if in_cookie_scope {
            // The cookie the statement starts from (`pSchema->schema_cookie` when C prepares it).
            bt.capture_cookie_stmt_base();
        }
        self.stmt_tx.touched_write_mask |= bit;
        if !autocommit {
            *self.in_user_btree_tx = true;
        }
        let reloaded = if check_schema {
            let slot_name = slot.name.clone();
            let was_loaded = slot.schema.loaded;
            let prev_cookie = slot.schema.schema_cookie;
            if let Err(e) = slot.schema.ensure_fresh_in_tx_for_schema(bt, &slot_name) {
                if !was_write {
                    let retain = (self.activity.other_read_db_mask & bit) != 0;
                    let _ = bt.pager_mut().rollback_retaining_read(retain);
                    self.stmt_tx.touched_write_mask &= !bit;
                }
                return Err(e);
            }
            !was_loaded || slot.schema.schema_cookie != prev_cookie
        } else {
            false
        };
        if reloaded {
            slot.schema.rebind_collations(self.collations);
            self.db_set.reconcile_temp_triggers()?;
        }
        Ok(())
    }
}

