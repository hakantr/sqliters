//! Transaction ends of a connection: `sqlite3RollbackAll()` (main.c), `vdbeCommit()` and the
//! deferred foreign key checks of `sqlite3VdbeHalt()` (vdbeaux.c), RELEASE of a savepoint (vdbe.c
//! `OP_Savepoint`).

use std::path::{Path};
use std::collections::HashMap;
use std::sync::Arc;
use sqliters_btree::{Btree, commit_btrees_two_phase};
use sqliters_pager::{TransactionState};
use sqliters_types::{ErrorCode, Result, SqliteError, extended};
use crate::exec_ctx::*;
use crate::execution_context::{ExecutionContext};
use crate::db_set::SchemaInstanceId;
use crate::schema::Schema;

/// Rolls back all active `Read` and `Write` transactions across every slot in `ctx.inner.db_set`
/// (`sqlite3RollbackAll(db, SQLITE_ABORT_ROLLBACK)`).
pub(crate) fn rollback_all_databases(
    ctx: &mut ExecContext<'_>,
    reload_schemas_if_changed: bool,
) -> Result<()> {
    rollback_all_databases_trip(ctx, reload_schemas_if_changed, extended::SQLITE_ABORT_ROLLBACK)
}

/// `sqlite3RollbackAll(db, tripCode)`: `trip_code` 0 (SQLITE_OK) saves the cursors of the other
/// statements instead of tripping them (`sqlite3BtreeRollback`), as `sqlite3VdbeHalt` does for
/// a statement that fails in autocommit mode.
pub(crate) fn rollback_all_databases_trip(
    ctx: &mut ExecContext<'_>,
    reload_schemas_if_changed: bool,
    trip_code: i32,
) -> Result<()> {
    // main.c:1522 (`sqlite3RollbackAll`): unconditionally obtain all b-tree mutexes before
    // rolling back any database and hold them through `sqlite3ResetAllSchemasOfConnection`
    // (`main.c:1558`), so no other shared-cache connection can slip in between the page rollback
    // and the shared schema reset (`sharedA-2.4`).
    ctx.inner.db_set.enter_btrees();
    let res = rollback_all_databases_trip_inner(ctx, reload_schemas_if_changed, trip_code);
    ctx.inner.db_set.leave_btrees();
    res
}

fn rollback_all_databases_trip_inner(
    ctx: &mut ExecContext<'_>,
    reload_schemas_if_changed: bool,
    trip_code: i32,
) -> Result<()> {
    // main.c `sqlite3RollbackAll`: `db->flags &= ~(SQLITE_DeferFKs|SQLITE_CorruptRdOnly)`.
    ctx.inner.db_set.set_corrupt_rdonly(false);
    let write_only = !ctx.inner.schema_changed_in_tx;
    // sqlite3RollbackAll: "sqlite3BtreeRollback(p, tripCode, !schemaChange)"; with writeOnly
    // only the cursors that can write are tripped and the others are saved
    if write_only {
        ctx.inner.db_set.save_readonly_blobs_after_rollback();
    } else {
        ctx.inner.db_set.invalidate_all_blobs();
    }
    let mut first_err: Option<SqliteError> = None;

    for idx in 0..ctx.inner.db_set.slot_count() {
        let bit = 1u16.checked_shl(idx as u32).unwrap_or(0);
        let retain_read = ((ctx.activity.other_read_db_mask & bit) != 0) && write_only;
        if let Some(ref mut bt) = ctx.inner.db_set.slots_mut()[idx].btree {
            let res = match bt.transaction_state() {
                TransactionState::Open => Ok(()),
                TransactionState::Read => {
                    let trip_res = if trip_code == 0 {
                        match bt.save_cursors_for_mutation(None, None) {
                            Ok(_) => Ok(()),
                            Err(e) => bt.trip_cursors(e.extended_code, false).and(Err(e)),
                        }
                    } else {
                        bt.trip_cursors(trip_code, write_only)
                    };
                    let end_res = if !retain_read {
                        bt.end_read_if_unused()
                    } else {
                        Ok(())
                    };
                    end_res.and(trip_res)
                }
                TransactionState::Write => {
                    bt.rollback_with_trip(trip_code, write_only, retain_read)
                }
            };
            if let Err(e) = res
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
    }

    if reload_schemas_if_changed && ctx.inner.schema_changed_in_tx {
        // sqlite3RollbackAll(): schemaChange -> sqlite3ResetAllSchemasOfConnection()
        ctx.inner.db_set.c_reset_all_schemas();
        // (the schema is read again by the next sqlite3Init(), prepare.c:459-478, where a failure
        // such as NOMEM is that statement's error: nothing is read here)
        for slot in ctx.inner.db_set.slots_mut() {
            if slot.btree.is_some() {
                slot.replace_schema(Schema::default());
            }
        }
        let _ = ctx.inner.db_set.reconcile_temp_triggers();
        ctx.inner.schema_generation += 1;
        ctx.inner.v1_expire_generation += 1;
    } else if ctx.inner.db_set.recursion.n_vdbe_exec() > 1 {
        // main.c:1555 (trunk ddce6cc): outer statements still inside sqlite3VdbeExec that
        // might write must not continue using the rolled-back transaction.
        ctx.inner.db_set.c_expire_running_writers();
    }
    // Without DBFLAG_SchemaChange (main.c:1534) sqlite3RollbackAll keeps the schema as it is,
    // even one that was loaded inside the transaction after PRAGMA writable_schema=RESET.

    crate::vtab::vtab_rollback_all(ctx);
    // main.c:1551–1553, after xRollback and before the rollback hook.
    ctx.inner.deferred_fk_suspects.clear();
    ctx.inner.db_set.set_c_pragma_flags_at_prepare(0, sqliters_codegen::consts::SQLITE_DeferFKs);

    if let Some(e) = first_err {
        Err(e)
    } else {
        Ok(())
    }
}

/// OP_AutoCommit ROLLBACK (vdbe.c:4181). SQLite runs the rollback hook
/// while autocommit is still off, then the caller ends the SQL transaction.
pub(crate) fn rollback_before_autocommit(ctx: &mut ExecContext<'_>) -> Result<()> {
    let schema_changed = ctx.inner.schema_changed_in_tx;
    let result = rollback_all_databases(ctx, true);
    if schema_changed && result.is_ok() {
        ctx.inner.db_set.c_note_explicit_ddl_rollback();
    }
    ctx.inner.rollback_count += 1;
    ctx.inner.in_user_btree_tx = false;
    ctx.inner.schema_changed_in_tx = false;
    ctx.inner.deferred_fk_suspects.clear();
    ctx.inner.mutation_pipeline.clear();
    #[cfg(feature = "x-cdc")]
    ctx.inner.cdc.clear_staged();
    #[cfg(feature = "x-reader-timeout")]
    ctx.inner.clear_read_tx_started();
    ctx.publish();
    // (the rollback hook is called with the lendable part of the context: Y-13 design B)
    ctx.inner.call_rollback_hook(Some(ctx.shared))
}

/// Whether the commit error leaves the transaction open or already caused a rollback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitFailureDisposition {
    /// Transaction remains open (e.g. `FK` constraint failure or `Busy` on `acquire_exclusive_lock`).
    LeaveOpen,
    /// Transaction was rolled back across all slots (e.g. `SQLITE_CONSTRAINT_COMMITHOOK` or Phase 1 I/O error).
    RolledBack,
}

/// Roll back across all b-trees and expose the autocommit state to the hook.
fn rollback_failed_commit(ctx: &mut ExecContext<'_>) -> Result<()> {
    ctx.inner.explicit_tx = false;
    ctx.inner.implicit_savepoint_tx = false;
    ctx.inner.in_user_btree_tx = false;
    // vdbeaux.c:3554 (sqlite3VdbeHalt after vdbeCommit failure, trunk b99c7b6):
    // sqlite3RollbackAll(db, SQLITE_OK) saves active read cursors instead of tripping them
    // with SQLITE_ABORT_ROLLBACK.
    let _ = rollback_all_databases_trip(ctx, true, 0);
    ctx.inner.schema_changed_in_tx = false;
    ctx.inner.savepoints.clear();
    #[cfg(feature = "x-cdc")]
    ctx.inner.cdc.clear_staged();
    #[cfg(feature = "x-reader-timeout")]
    ctx.inner.clear_read_tx_started();
    ctx.inner.rollback_count += 1;
    ctx.publish();
    // (the rollback hook is called with the lendable part of the context: Y-13 design B)
    ctx.inner.call_rollback_hook(Some(ctx.shared))
}

fn pager_commit_failure(
    ctx: &mut ExecContext<'_>,
    error: SqliteError,
) -> (SqliteError, CommitFailureDisposition) {
    // sqlite3VdbeHalt leaves a COMMIT ready to retry only for SQLITE_BUSY.
    if error.extended_code == ErrorCode::Busy as i32 {
        return (error, CommitFailureDisposition::LeaveOpen);
    }
    // Keep the commit error if rollback also encounters an error.
    let _ = rollback_failed_commit(ctx);
    (error, CommitFailureDisposition::RolledBack)
}

/// Full 6-step multi-database commit coordinator (`vdbeCommit` in `sqlite/src/vdbeaux.c:2940-3190`).
pub(crate) fn commit_all_databases(
    ctx: &mut ExecContext<'_>,
) -> std::result::Result<(), (SqliteError, CommitFailureDisposition)> {
    // Step 1: Deferred foreign key check (`sqlite3VdbeCheckFkDeferred`).
    if let Err(fk_err) = check_deferred_fks(ctx) {
        return Err((fk_err, CommitFailureDisposition::LeaveOpen));
    }

    let has_active_vtabs = !ctx.inner.db_set.vtab_registry().active_tx_vtabs().is_empty();
    let need_xcommit = ctx.inner.db_set.any_in_write_transaction() || has_active_vtabs;

    // Step 2: Virtual table pre-commit sync (`sqlite3VtabSync`).
    if need_xcommit {
        let enc = ctx.encoding();
        let sync_res = {
            let mut exec_svc = ExecutionContext {
                interrupt_flag: &ctx.inner.active_interrupt_flag,
                runtime: &ctx.inner.runtime,
                encoding: enc,
                functions: crate::exec_ctx::ctx_functions!(ctx),
                collations: &ctx.inner.collations,
                progress: &mut ctx.inner.progress,
                strict_subtype: ctx.strict_subtype,
            };
            exec_svc.vtab_sync_all(&mut ctx.inner.commit_hooks)
        };
        if let Err(e) = sync_res {
            return Err((e, CommitFailureDisposition::LeaveOpen));
        }
        // xSync can write ordinary tables. Recheck any deferred references added by it.
        if let Err(e) = crate::vtab::vtab_sync_all(ctx).and_then(|()| check_deferred_fks(ctx)) {
            let _ = rollback_failed_commit(ctx);
            return Err((e, CommitFailureDisposition::RolledBack));
        }
    }

    // Step 3: Acquire EXCLUSIVE lock across all write-transaction pagers in `0..nDb` order using
    // `busy_policy.retry_btree`. If slot `i` returns `Busy`, stop immediately WITHOUT rolling back
    // so `PendingCommit` preserves already-upgraded `Pending` locks (`attach2-4.10.2`).
    if need_xcommit {
        for idx in 0..ctx.inner.db_set.slot_count() {
            if let Some(ref mut bt) = ctx.inner.db_set.slots_mut()[idx].btree
                && bt.transaction_state() == TransactionState::Write
                && let Err(e) = ctx
                    .inner.busy_policy
                    .retry_btree(bt, |b| b.acquire_exclusive_lock())
            {
                return Err(pager_commit_failure(ctx, e));
            }
        }
    }

    // Step 4: Invoke connection commit hook (`xCommitCallback`, `vdbeaux.c:2997-3002`).
    // Non-zero (`true`) aborts with `SQLITE_CONSTRAINT_COMMITHOOK` and rolls back ALL write transactions!
    if need_xcommit {
        ctx.publish();
        let hook_res = ctx.inner.call_commit_hook(&ctx.shared.arc());
        if let Err(e) = hook_res {
            let rb_hook_res = rollback_failed_commit(ctx);
            if e.code == ErrorCode::Constraint
                && let Err(rb_err) = rb_hook_res
            {
                return Err((rb_err, CommitFailureDisposition::RolledBack));
            }
            return Err((e, CommitFailureDisposition::RolledBack));
        }
    }

    // Step 5: Atomic two-phase commit across all open `Btree`s (`commit_btrees_two_phase`).
    // Escalate to hold all btree mutexes (`sqlite3BtreeEnterAll`, vdbeaux.c:2850) when under a
    // partial `lockMask` so unheld sharable btrees are never dereferenced without their mutex.
    let need_escalate = !ctx.inner.db_set.all_btrees_held();
    if need_escalate {
        ctx.inner.db_set.enter_btrees();
    }
    let vfs = Arc::clone(ctx.inner.db_set.disk_vfs());
    let main_db_path = if ctx.inner.db_set.main_btree().holds_mutex() {
        ctx.inner.db_set.main_btree().db_path().map(Path::to_path_buf)
    } else {
        None
    };
    let enable_8_3 = ctx.inner.db_set.slots().iter().any(|s| s.enable_8_3_names);

    let mut open_indices = Vec::with_capacity(ctx.inner.db_set.slot_count());
    let mut retain_reads = Vec::with_capacity(ctx.inner.db_set.slot_count());
    for (idx, slot) in ctx.inner.db_set.slots().iter().enumerate() {
        if slot.btree.as_ref().is_some_and(|bt| bt.holds_mutex()) {
            open_indices.push(idx);
            let bit = 1u16.checked_shl(idx as u32).unwrap_or(0);
            retain_reads.push((ctx.activity.other_read_db_mask & bit) != 0);
        }
    }

    let two_phase_res = {
        let mut bt_refs: Vec<&mut Btree> = ctx
            .inner.db_set
            .slots_mut()
            .iter_mut()
            .filter_map(|s| s.btree.as_mut().filter(|bt| bt.holds_mutex()))
            .collect();
        commit_btrees_two_phase(
            vfs.as_ref(),
            main_db_path.as_deref(),
            enable_8_3,
            &mut bt_refs,
            &retain_reads,
        )
    };
    if need_escalate {
        ctx.inner.db_set.leave_btrees();
    }

    if let Err(e) = two_phase_res {
        return Err(pager_commit_failure(ctx, e));
    }

    // Step 6: Virtual table post-commit notification (`sqlite3VtabCommit`).
    if need_xcommit {
        let enc = ctx.encoding();
        {
            let mut exec_svc = ExecutionContext {
                interrupt_flag: &ctx.inner.active_interrupt_flag,
                runtime: &ctx.inner.runtime,
                encoding: enc,
                functions: crate::exec_ctx::ctx_functions!(ctx),
                collations: &ctx.inner.collations,
                progress: &mut ctx.inner.progress,
                strict_subtype: ctx.strict_subtype,
            };
            exec_svc.vtab_commit_all(&mut ctx.inner.commit_hooks);
        }
        let _ = crate::vtab::vtab_commit_all(ctx);
    }

    // vdbeaux.c:3447–3449: clear only after the full commit succeeds.
    ctx.inner.deferred_fk_suspects.clear();
    ctx.inner.db_set.set_c_pragma_flags_at_prepare(0, sqliters_codegen::consts::SQLITE_DeferFKs);
    #[cfg(feature = "x-cdc")]
    ctx.inner.cdc.flush_commit();
    #[cfg(feature = "x-reader-timeout")]
    ctx.inner.clear_read_tx_started();
    Ok(())
}

/// Checks all outstanding deferred foreign key suspects (`sqlite3VdbeCheckFkDeferred`).
pub(crate) fn check_deferred_fks(ctx: &mut ExecContext<'_>) -> Result<()> {
    // "if( (db->nDeferredCons+db->nDeferredImmCons)==0 ) return SQLITE_OK;" (the counters of
    // the machine; `> 0`: a statement of the core's executor does not count, so a machine
    // statement that resolves its violation can take the sum below zero)
    if ctx.inner.deferred_fk_suspects.n_deferred_cons + ctx.inner.deferred_fk_suspects.n_deferred_imm_cons > 0 {
        return Err(fk_constraint_err());
    }
    Ok(())
}

/// Executes `COMMIT` (`OP_AutoCommit` with `desiredAutoCommit = 1, iRollback = 0`).
/// If `acquire_exclusive_lock` returns `ErrorCode::Busy`, leaves the transaction open so it can be retried.
pub(crate) fn commit_transaction(ctx: &mut ExecContext<'_>) -> Result<()> {
    if !ctx.inner.explicit_tx && !ctx.inner.implicit_savepoint_tx {
        return Err(SqliteError::new(
            ErrorCode::Error,
            "cannot commit - no transaction is active",
        ));
    }
    if ctx.activity.other_writers > 0 {
        return Err(SqliteError::new(
            ErrorCode::Busy,
            "cannot commit transaction - SQL statements in progress",
        ));
    }

    // vdbe.c:4192–4195: check FK before changing autoCommit, then make
    // autoCommit=1 visible during Halt's xSync/commit/rollback callbacks.
    check_deferred_fks(ctx)?;
    let saved_explicit = ctx.inner.explicit_tx;
    let saved_implicit = ctx.inner.implicit_savepoint_tx;
    ctx.inner.explicit_tx = false;
    ctx.inner.implicit_savepoint_tx = false;
    ctx.publish();

    // vdbeaux.c `sqlite3VdbeHalt`: `else if( db->flags & SQLITE_CorruptRdOnly ){ rc =
    // SQLITE_CORRUPT; db->flags &= ~SQLITE_CorruptRdOnly; }` — the commit is not attempted
    // and the transaction is rolled back (`sqlite3RollbackAll`).
    if ctx.inner.db_set.corrupt_rdonly() {
        ctx.inner.db_set.set_corrupt_rdonly(false);
        let rollback_res = rollback_all_databases(ctx, true);
        ctx.inner.rollback_count += 1;
        ctx.inner.explicit_tx = false;
        ctx.inner.implicit_savepoint_tx = false;
        ctx.inner.in_user_btree_tx = false;
        ctx.inner.savepoints.clear();
        ctx.inner.schema_changed_in_tx = false;
        ctx.inner.deferred_fk_suspects.clear();
        ctx.publish();
        rollback_res?;
        return Err(SqliteError::new(
            ErrorCode::Corrupt,
            "database disk image is malformed",
        ));
    }

    match commit_all_databases(ctx) {
        Ok(()) => {
            ctx.inner.explicit_tx = false;
            ctx.inner.implicit_savepoint_tx = false;
            ctx.inner.in_user_btree_tx = false;
            ctx.inner.savepoints.clear();
            ctx.inner.schema_changed_in_tx = false;
            ctx.inner.deferred_fk_suspects.clear();
            ctx.publish();
            Ok(())
        }
        Err((err, CommitFailureDisposition::LeaveOpen)) => {
            ctx.inner.explicit_tx = saved_explicit;
            ctx.inner.implicit_savepoint_tx = saved_implicit;
            ctx.publish();
            Err(err)
        }
        Err((err, CommitFailureDisposition::RolledBack)) => {
            ctx.inner.explicit_tx = false;
            ctx.inner.implicit_savepoint_tx = false;
            ctx.inner.in_user_btree_tx = false;
            ctx.inner.savepoints.clear();
            ctx.inner.schema_changed_in_tx = false;
            ctx.inner.deferred_fk_suspects.clear();
            ctx.publish();
            Err(err)
        }
    }
}

/// Executes `RELEASE [SAVEPOINT] <name>` (`OP_Savepoint` `SAVEPOINT_RELEASE`).
pub(crate) fn release_savepoint_op(ctx: &mut ExecContext<'_>, sp_name: &str) -> Result<()> {
    let Some(pos) = ctx
        .inner.savepoints
        .iter()
        .rposition(|sp| sp.name.eq_ignore_ascii_case(sp_name))
    else {
        return Err(SqliteError::new(
            ErrorCode::Error,
            format!("no such savepoint: {sp_name}"),
        ));
    };
    if ctx.activity.other_writers > 0 {
        return Err(SqliteError::new(
            ErrorCode::Busy,
            "cannot release savepoint - SQL statements in progress",
        ));
    }

    let is_tx_sp = pos == 0 && ctx.inner.savepoints[0].is_transaction_savepoint;
    if is_tx_sp {
        // vdbe.c:4074–4089: a transaction RELEASE temporarily enters
        // autocommit. A failed Halt restores autoCommit=0 and leaves the
        // SQL savepoint chain in place even if the Btrees rolled back.
        check_deferred_fks(ctx)?;
        let saved_explicit = ctx.inner.explicit_tx;
        let saved_implicit = ctx.inner.implicit_savepoint_tx;
        let saved_savepoints = ctx.inner.savepoints.clone();
        ctx.inner.explicit_tx = false;
        ctx.inner.implicit_savepoint_tx = false;
        ctx.publish();
        match commit_all_databases(ctx) {
            Ok(()) => {
                ctx.inner.implicit_savepoint_tx = false;
                ctx.inner.in_user_btree_tx = false;
                ctx.inner.savepoints.clear();
                ctx.inner.schema_changed_in_tx = false;
                ctx.inner.deferred_fk_suspects.clear();
                ctx.inner.mutation_pipeline.clear();
                ctx.publish();
                Ok(())
            }
            Err((err, CommitFailureDisposition::LeaveOpen)) => {
                ctx.inner.explicit_tx = saved_explicit;
                ctx.inner.implicit_savepoint_tx = saved_implicit;
                ctx.publish();
                Err(err)
            }
            Err((err, CommitFailureDisposition::RolledBack)) => {
                ctx.inner.explicit_tx = saved_explicit;
                ctx.inner.implicit_savepoint_tx = saved_implicit;
                ctx.inner.in_user_btree_tx = false;
                ctx.inner.savepoints = saved_savepoints;
                ctx.inner.schema_changed_in_tx = false;
                ctx.inner.deferred_fk_suspects.clear();
                ctx.inner.mutation_pipeline.clear();
                ctx.publish();
                Err(err)
            }
        }
    } else {
        let slot_depth = ctx.inner.savepoints[pos].subsavepoint_depth;
        for db_slot in ctx.inner.db_set.slots_mut() {
            if let Some(ref mut bt) = db_slot.btree
                && bt.transaction_state() == TransactionState::Write
            {
                bt.pager_mut().release_subsavepoint(slot_depth)?;
            }
        }
        // vdbe.c OP_Savepoint: the savepoints are destroyed (`db->nSavepoint--`) before
        // `sqlite3VtabSavepoint(db, SAVEPOINT_RELEASE, ..)` — what a module writes from
        // xRelease (FTS5 flushes there after a nested savepoint) belongs to the enclosing
        // level and must not reopen the released one.
        ctx.inner.savepoints.truncate(pos);
        crate::vtab::vtab_release_all(ctx, slot_depth)?;
        Ok(())
    }
}

/// Executes a `Read` statement body (`SELECT`, `EXPLAIN`, or read `PRAGMA`) lazily opening `Read`
/// transactions on referenced `DatabaseSet` slots without ending them prematurely.
/// vdbe.c `abort_due_to_error`: `if( rc==SQLITE_CORRUPT && db->autoCommit==0 ) db->flags |=
/// SQLITE_CorruptRdOnly` — the result code without extended bits (a module's
/// SQLITE_CORRUPT_VTAB does not count). From then on `OP_Transaction` refuses every write
/// statement with SQLITE_CORRUPT, and COMMIT rolls the transaction back (`sqlite3VdbeHalt`).
#[inline]
pub(crate) fn note_corrupt_in_transaction<T>(ctx: &mut ExecContext<'_>, res: &Result<T>) {
    if let Err(e) = res
        && e.code == ErrorCode::Corrupt
        && e.extended_code == ErrorCode::Corrupt as i32
        && (ctx.inner.explicit_tx || ctx.inner.implicit_savepoint_tx)
    {
        ctx.inner.db_set.set_corrupt_rdonly(true);
    }
}

/// `sqlite3VdbeHalt` → `closeAllCursors`: the statement's cursors give their pages back, before
/// its statement journal is released and before an autocommit transaction ends.
pub(crate) fn c_statement_halt(ctx: &mut ExecContext<'_>) {
    ctx.stmt_tx.exec_depth = ctx.stmt_tx.exec_depth.saturating_sub(1);
    if ctx.stmt_tx.exec_depth == 0 && ctx.stmt_tx.subprogram_stack.is_empty() {
        ctx.stmt_tx.c_rowid_seek = None;
        ctx.stmt_tx.c_rowid_lo = None;
        ctx.stmt_tx.c_rowid_hi = None;
        ctx.stmt_tx.reverse_mixed_scan = false;
        for slot in ctx.inner.db_set.slots_mut() {
            if let Some(ref mut bt) = slot.btree
                && bt.holds_mutex()
            {
                bt.statement_end();
            }
        }
    }
}

/// The deferred foreign key state of the connection: the rows the core's executor
/// suspects (checked again at commit) and C's counters `db->nDeferredCons` /
/// `db->nDeferredImmCons`, which the machine's `OP_FkCounter` keeps. Saved and restored
/// with the suspects (statement rollback, `SAVEPOINT` / `ROLLBACK TO`), reset with them at
/// the end of the transaction.
#[doc(hidden)]
#[derive(Debug, Clone, Default)]
pub struct FkSuspects {
    /// `db->nDeferredCons`
    pub n_deferred_cons: i64,
    /// `db->nDeferredImmCons`
    pub n_deferred_imm_cons: i64,
    machine_debts: HashMap<(SchemaInstanceId, u32), (i64, i64)>,
    machine_schema_generation: Option<u64>,
    unattributed_machine_count: bool,
    #[cfg(feature = "x-detailed-fk-errors")]
    pub(crate) last_detail: Option<String>,
}

impl FkSuspects {
    /// No suspect, counters at zero (`db->nDeferredCons = 0; db->nDeferredImmCons = 0;`).
    pub fn clear(&mut self) {
        self.n_deferred_cons = 0;
        self.n_deferred_imm_cons = 0;
        self.machine_debts.clear();
        self.machine_schema_generation = None;
        self.unattributed_machine_count = false;
        #[cfg(feature = "x-detailed-fk-errors")]
        {
            self.last_detail = None;
        }
    }

    pub(crate) fn add_machine_count(
        &mut self,
        immediate: bool,
        count: i64,
        table: Option<(SchemaInstanceId, u32)>,
        schema_generation: u64,
    ) {
        if immediate {
            self.n_deferred_imm_cons += count;
        } else {
            self.n_deferred_cons += count;
        }
        let Some(table) = table else {
            self.unattributed_machine_count = true;
            return;
        };
        let generation = self.machine_schema_generation.get_or_insert(schema_generation);
        if *generation != schema_generation {
            self.unattributed_machine_count = true;
            return;
        }
        let (deferred, deferred_immediate) = self.machine_debts.entry(table).or_default();
        if immediate {
            *deferred_immediate += count;
        } else {
            *deferred += count;
        }
    }

    /// ROLLBACK TO restores both the debt counters and the saved schema.
    pub(crate) fn restore_machine_schema_generation(&mut self, saved: u64, restored: u64) {
        if self.machine_schema_generation == Some(saved) {
            self.machine_schema_generation = Some(restored);
        }
    }

}

pub(crate) fn fk_constraint_err() -> SqliteError {
    SqliteError::constraint(
        extended::SQLITE_CONSTRAINT_FOREIGNKEY,
        "FOREIGN KEY constraint failed",
    )
}

// ============================================================================
// DML Executors: `INSERT`, `UPDATE`, `DELETE`
// ============================================================================

pub(crate) fn is_in_autocommit(ctx: &ExecContext<'_>) -> bool {
    !ctx.inner.explicit_tx && !ctx.inner.implicit_savepoint_tx
}

/// vdbe.c OP_Trace, and the OP_Init of a sub-program: "if( (db->mTrace &
/// (SQLITE_TRACE_STMT|SQLITE_TRACE_LEGACY))!=0 && (zTrace = (pOp->p4.z ? pOp->p4.z :
/// p->zSql))!=0 )" the legacy trace gets sqlite3VdbeExpandSql(p, zTrace), the
/// SQLITE_TRACE_STMT callback zTrace. `text`: P4 (`-- TRIGGER name`, `-- <step>`); `None`:
/// the statement's own SQL (already expanded for the legacy trace).
pub(crate) fn trace_subprogram(ctx: &mut ExecContext<'_>, text: Option<&str>) -> Result<()> {
    if ctx.inner.trace_hook.is_none() && !ctx.inner.trace_v2.as_ref().is_some_and(|(mask, _)| mask & crate::TRACE_STMT != 0) {
        return Ok(());
    }
    let own;
    let text = match text {
        Some(text) => text,
        None => match ctx.stmt_tx.top_level_sql.clone() {
            Some(sql) => {
                own = sql;
                own.as_str()
            }
            None => return Ok(()),
        },
    };
    ctx.inner.call_trace_hook(text)?;
    let stmt = ctx.stmt_tx.trace_stmt_id;
    if ctx.inner.trace_v2_mask() & crate::TRACE_STMT != 0 {
        let (sql, expanded, _normalized) = ctx
            .stmt_tx
            .trace_stmt_text
            .as_ref()
            .map_or(("", "", ""), |(s, e, n)| (s.as_str(), e.as_str(), n.as_str()));
        let event = crate::TraceV2Event::Stmt {
            stmt,
            sql: text,
            text: crate::TraceStmtText {
                sql,
                expanded,
                #[cfg(feature = "normalize")]
                normalized: _normalized,
            },
        };
        ctx.inner.call_trace_v2(event)?;
    }
    Ok(())
}

