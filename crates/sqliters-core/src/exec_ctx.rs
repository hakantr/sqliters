//! The state a running statement works on: the `sqlite3` connection object `db` as the VDBE and the
//! transaction code see it (`ExecContext`), the statement transaction of `Vdbe` (`StmtTxTracker`:
//! `p->iStatement`, `p->usesStmtJournal`), `Savepoint` (sqliteInt.h) and the result of a statement.

use std::collections::{HashMap};
use std::rc::Rc;
use sqliters_pager::{LockingMode, TransactionState};
use sqliters_syntax::SelectStmt;
use sqliters_types::{DatabaseId, ErrorCode, Pgno, Result, RuntimeValue, SqliteError, TextEncoding, Value};
use sqliters_vdbe::{VmRuntimeContext};
use crate::txn::*;
use crate::busy::*;
use crate::SmallInstVec;
use crate::db_set::{DatabaseSet, SchemaInstanceId};
use crate::execution_context::{CollationRegistry, CommitCoordinatorHooks, FunctionRegistry, MutationPipeline, ProgressTracker};
use crate::schema::Schema;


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
    /// VM step increments at each row and at completion for a buffered SELECT.
    pub(crate) buffered_scan_vm_steps: Option<Vec<u32>>,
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
    /// (Keyed by address: the core evaluates transient copies of sub-selects too, so an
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
    /// Request to the next virtual-table scan that is opened: 1 = let the cursor step row
    /// by row (`VirtualCursor::set_lazy`), 2 = the same if the scan needs no sorting by
    /// the core. Cleared when the scan is opened; `vtab_lazy_on` says what it got.
    pub vtab_lazy_req: u8,
    pub vtab_lazy_on: bool,
    /// The plan of the virtual-table scan opened last delivers its rows in the order of
    /// the statement's ORDER BY (`orderByConsumed`): no sorting by the core.
    pub vtab_order_consumed: bool,
    /// The result expressions of an aggregate SELECT are being evaluated: its column
    /// references are TK_AGG_COLUMN in C, so `sqlite3VtabOverloadFunction` does not apply
    /// to function calls there (an FTS5 auxiliary function is "unable to use function ...
    /// in the requested context").
    pub vtab_fn_agg: bool,
    /// Address of the SELECT core that is the whole top-level statement (no compound, no
    /// CTE), 0 otherwise: a row-by-row scan of it that fails part-way has delivered the rows
    /// before the failing one (`sqlite3_step` returned SQLITE_ROW for them).
    pub top_core: usize,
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
    /// `OP_Expire 0, 1`: advisory expiration requested for all prepared statements on the connection.
    pub advisory_expired_all: bool,
    /// (attachFunc -> sqlite3Init) the column collating-sequence names of every catalog, for
    /// the connection's registry once the statement is done
    pub c_collation_entries: Vec<String>,
    /// How the VACUUM that OP_Vacuum ran failed (`VacuumFail`): 1 lock recovery pending;
    /// `None` for a clean failure
    pub vacuum_fail: Option<u8>,
}

impl StmtTxTracker {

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

/// Mutable database state passed into statement execution.
pub struct ExecContext<'a> {
    pub db_set: &'a mut DatabaseSet,
    pub connection_encoding: &'a mut TextEncoding,
    pub uri_enabled: bool,
    pub is_connection_readonly: bool,
    pub runtime: &'a mut VmRuntimeContext,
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

/// The part of an [`ExecContext`] that can be handed to ANY callback at any time (Y-13 design B,
/// docs/tasarim/y13-yeniden-giris.md section 7): the registries callbacks are looked up in, the
/// hooks, the interrupt flag and the runtime state (`lastInsertRowid`, change counters). None of
/// it is in use by the code that makes the call, because the callee looks it up first and
/// clones the callback out.
#[allow(dead_code)] // the call sites that read the fields are step S3
pub(crate) struct LendableCtx<'c> {
    pub(crate) functions: &'c FunctionRegistry,
    pub(crate) collations: &'c CollationRegistry,
    pub(crate) interrupt_flag: &'c std::sync::atomic::AtomicBool,
    pub(crate) runtime: &'c mut VmRuntimeContext,
    pub(crate) authorizer: &'c mut crate::driver::AuthorizerSlot,
    pub(crate) progress: &'c mut ProgressTracker,
    pub(crate) commit_hooks: &'c mut CommitCoordinatorHooks,
    pub(crate) mutation_pipeline: &'c mut MutationPipeline,
    pub(crate) trace_hook: &'c mut Option<crate::TraceHookCallback>,
    pub(crate) trace_v2: &'c mut Option<(u32, crate::TraceV2Callback)>,
    pub(crate) profile_hook: &'c mut Option<Box<dyn FnMut(&str, i64) + Send>>,
}

/// The part that can be lent while a statement runs: the counterparts of `db->nVdbeActive/Read/
/// Write` (`activity`), `db->pSavepoint`, the transaction flags and the running VM's `iStatement`
/// (`stmt_tx`). A nested statement works on the same values, as in C.
#[allow(dead_code)] // the call sites that read the fields are step S3
pub(crate) struct StmtLendableCtx<'c> {
    pub(crate) activity: ActivitySummary,
    pub(crate) savepoints: &'c mut Vec<SqlSavepoint>,
    pub(crate) stmt_tx: &'c mut StmtTxTracker,
    pub(crate) explicit_tx: &'c mut bool,
    pub(crate) implicit_savepoint_tx: &'c mut bool,
    pub(crate) in_user_btree_tx: &'c mut bool,
    pub(crate) schema_changed_in_tx: &'c mut bool,
    pub(crate) rollback_count: &'c mut u64,
}

/// What stays with the caller while a callback runs. For VDBE-level callbacks (functions, hooks,
/// collation compares called between opcodes, authorizer, progress, vtab methods) the whole
/// database set is lent as well, so a nested statement uses the same database and even the table
/// the outer statement scans; it is held back only while the pager is inside its own I/O (the VFS
/// case, note U3), where S4 splits the running slot out of it.
#[allow(dead_code)] // the call sites that read the fields are step S3
pub(crate) struct CallerHeldCtx<'c> {
    pub(crate) db_set: &'c mut DatabaseSet,
}

impl<'a> ExecContext<'a> {
    /// Splits the context into its three groups as disjoint borrows (design B). No field is
    /// copied or moved, so the call costs nothing at run time.
    #[inline]
    pub(crate) fn split(&mut self) -> (LendableCtx<'_>, StmtLendableCtx<'_>, CallerHeldCtx<'_>) {
        (
            LendableCtx {
                functions: self.functions,
                collations: self.collations,
                interrupt_flag: self.interrupt_flag,
                runtime: &mut *self.runtime,
                authorizer: &mut *self.authorizer,
                progress: &mut *self.progress,
                commit_hooks: &mut *self.commit_hooks,
                mutation_pipeline: &mut *self.mutation_pipeline,
                trace_hook: &mut *self.trace_hook,
                trace_v2: &mut *self.trace_v2,
                profile_hook: &mut *self.profile_hook,
            },
            StmtLendableCtx {
                activity: self.activity,
                savepoints: &mut *self.savepoints,
                stmt_tx: &mut *self.stmt_tx,
                explicit_tx: &mut *self.explicit_tx,
                implicit_savepoint_tx: &mut *self.implicit_savepoint_tx,
                in_user_btree_tx: &mut *self.in_user_btree_tx,
                schema_changed_in_tx: &mut *self.schema_changed_in_tx,
                rollback_count: &mut *self.rollback_count,
            },
            CallerHeldCtx { db_set: &mut *self.db_set },
        )
    }
}

impl ExecContext<'_> {

    #[inline]
    pub(crate) fn encoding(&self) -> TextEncoding {
        if self.db_set.main_btree().pager().page_count() > 0 {
            self.db_set.main_btree().encoding()
        } else {
            *self.connection_encoding
        }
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

