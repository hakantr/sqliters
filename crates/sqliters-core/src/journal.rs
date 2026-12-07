//! `PRAGMA journal_mode` coordination and `sqlite3Checkpoint` (pragma.c, main.c).
#![forbid(unsafe_code)]


use sqliters_btree::Btree;
use sqliters_pager::{
    JournalMode, LockingMode, TransactionState,
    WalCheckpointMode, WalCheckpointResult,
};
use sqliters_types::{
    DatabaseId, DatabaseKind, ErrorCode, Result, SqliteError,
};


use crate::exec_ctx::*;
use crate::txn::*;
use crate::busy::CheckpointBusy;

pub(crate) fn can_coordinate_journal_mode(ctx: &ExecContext<'_>, target: JournalMode) -> bool {
    if !is_in_autocommit(ctx) || ctx.activity.other_readers != 0 {
        return false;
    }
    // WAL entry can stage the first page of each empty named database.
    let allow_empty_wal_entry = target == JournalMode::Wal;
    let allow_preserved_off = target == JournalMode::Off && ctx.inner.db_set.attached_count() != 0;
    let mut has_wal_transition = false;
    for slot in ctx.inner.db_set.slots() {
        let Some(bt) = slot.btree.as_ref() else {
            continue;
        };
        let pager = bt.pager();
        // In-memory and private temporary files do not cross the WAL boundary.
        if pager.db_kind() != DatabaseKind::NamedDisk {
            continue;
        }
        let previous = pager.journal_mode();
        let crosses_wal = (previous == JournalMode::Wal) != (target == JournalMode::Wal);
        let mode_after_busy = pager.has_sql_journal_mode_after_busy();
        // A failed WAL entry can invalidate the header. The slot loads it again
        // in execution order when the statement is retried.
        let header_unknown = !pager.is_header_loaded() && !mode_after_busy;
        // A journal-free rollback can invalidate the cached page count. A
        // preserved mode already equal to the target needs no page-one write.
        let allow_zero_pages = allow_empty_wal_entry
            || (allow_preserved_off && mode_after_busy && previous == target);
        if pager.transaction_state() != TransactionState::Open
            || (header_unknown && !allow_empty_wal_entry)
            || (pager.page_count() == 0 && !allow_zero_pages)
            || (pager.is_readonly() && crosses_wal)
            || !pager.ok_to_change_journal_mode()
            || pager.effective_journal_mode_target(target) != target
        {
            return false;
        }
        // OP_JournalMode writes page one only when crossing the WAL boundary.
        has_wal_transition |= header_unknown || crosses_wal;
    }
    has_wal_transition
}

pub(crate) fn apply_journal_mode_on_slot(
    ctx: &mut ExecContext<'_>,
    db_id: DatabaseId,
    target_opt: Option<JournalMode>,
    single_target: bool,
) -> Result<JournalMode> {
    if db_id == DatabaseId::TEMP && !ctx.inner.db_set.is_temp_open() {
        let enc = ctx.encoding();
        ctx.inner.db_set.ensure_temp_open(enc, ctx.inner.writable_schema)?;
    }
    {
        let bt = ctx
            .inner.db_set
            .slot_mut(db_id)
            .and_then(|s| s.btree.as_mut())
            .ok_or_else(|| SqliteError::misuse("database slot closed"))?;
        if bt.pager().transaction_state() == TransactionState::Open
            && !bt.pager().is_header_loaded()
            && !bt.pager().has_sql_journal_mode_after_busy()
            && bt.pager().db_kind() == DatabaseKind::NamedDisk
        {
            ctx.inner.busy_policy
                .retry_btree(bt, |b| b.pager_mut().ensure_header_loaded().map(|_| ()))?;
        }
    }

    let Some(target) = target_opt else {
        let cur = ctx
            .inner.db_set
            .slot(db_id)
            .and_then(|s| s.btree.as_ref())
            .map_or(JournalMode::Delete, |bt| bt.pager().journal_mode());
        return Ok(cur);
    };

    if db_id == DatabaseId::TEMP && target == JournalMode::Wal {
        let cur = ctx
            .inner.db_set
            .slot(db_id)
            .and_then(|s| s.btree.as_ref())
            .map_or(JournalMode::Delete, |bt| bt.pager().journal_mode());
        return Ok(cur);
    }

    let disallow_wal_transition = !is_in_autocommit(ctx) || ctx.activity.other_readers > 0;
    let has_attached = ctx.inner.db_set.attached_count() != 0;
    let slot = ctx
        .inner.db_set
        .slot_mut(db_id)
        .ok_or_else(|| SqliteError::misuse("database slot closed"))?;
    let instance = slot.schema_instance_id;
    let bt = slot.btree.as_mut().ok_or_else(|| SqliteError::misuse("database slot closed"))?;
    let target_mode = bt.pager().effective_journal_mode_target(target);
    if bt.pager().ok_to_change_journal_mode() {
        let old_mode = bt.pager().journal_mode();
        if target_mode != old_mode
            && (old_mode == JournalMode::Wal || target_mode == JournalMode::Wal)
            && disallow_wal_transition
        {
            return Err(SqliteError::new(
                ErrorCode::Error,
                if target_mode == JournalMode::Wal {
                    "cannot change into wal mode from within a transaction"
                } else {
                    "cannot change out of wal mode from within a transaction"
                },
            ));
        }
    }
    // Rollback-only mode changes use the pager's ordinary mode update.
    let previous = bt.journal_mode();
    // pagerExclusiveLock does not invoke the busy handler when leaving WAL.
    let wal_exit = previous == JournalMode::Wal && target != JournalMode::Wal;
    let readonly_wal_exit = wal_exit && bt.pager().is_readonly();
    let coordinated = ctx.stmt_tx.coordinated_journal_mode
        && ((previous == JournalMode::Wal) != (target_mode == JournalMode::Wal));
    if (single_target || coordinated) && !disallow_wal_transition {
        let (active, staged) = if coordinated {
            let mut cleanup_error = None;
            let outcome = ctx.inner.busy_policy.retry_btree(bt, |b| {
                let pager = b.pager_mut();
                let result = if pager.page_count() == 0 {
                    // An empty file uses the pager staging path that initializes page one.
                    pager.stage_single_target_sql_journal_mode(target).map(Ok)
                } else if wal_exit && has_attached {
                    pager.stage_sql_journal_mode_with_busy_retry(target)
                } else {
                    pager.stage_sql_journal_mode(target).map(Ok)
                };
                if let Err(error) | Ok(Err(error)) = &result
                    && let Err(cleanup) = pager.cleanup_failed_sql_journal_mode(previous)
                {
                    cleanup_error = Some(cleanup);
                    // A failed cleanup is terminal even when the original operation was BUSY.
                    return Ok(Err(error.clone()));
                }
                result
            })?;
            ctx.stmt_tx.journal_mode_cleanup_error = cleanup_error;
            outcome?
        } else if readonly_wal_exit {
            bt.pager_mut().stage_single_target_sql_journal_mode(target)?
        } else if wal_exit && bt.pager().db_kind() == DatabaseKind::NamedDisk
            && bt.pager().locking_mode() == LockingMode::Normal
        {
            ctx.inner.busy_policy.retry_btree(bt, |b| {
                b.pager_mut().stage_single_target_sql_journal_mode_with_busy_retry(target)
            })??
        } else {
            ctx.inner.busy_policy
                .retry_btree(bt, |b| b.pager_mut().stage_single_target_sql_journal_mode(target))?
        };
        if staged {
            ctx.stmt_tx.staged_journal_modes.push_unique(instance);
        }
        Ok(active)
    } else if readonly_wal_exit {
        bt.set_journal_mode(target)
    } else {
        ctx.inner.busy_policy
            .retry_btree(bt, |b| b.set_journal_mode(target))
    }
}

/// `sqlite3Checkpoint(db, iDb, eMode, pnLog, pnCkpt)` (main.c): checkpoint database `i_db`, or
/// every database when it is `None` (`SQLITE_MAX_DB`). A database that is busy makes the result
/// busy; the counters are those of the first database checkpointed
/// (`sqlite3BtreeCheckpoint`: SQLITE_LOCKED while a transaction is open on it).
pub(crate) fn sqlite3_checkpoint(
    ctx: &mut ExecContext<'_>,
    i_db: Option<DatabaseId>,
    mode: WalCheckpointMode,
) -> Result<WalCheckpointResult> {
    let all_schemas = i_db.is_none();
    let targets = match i_db {
        None => 0..ctx.inner.db_set.slot_count(),
        Some(db_id) => db_id.index()..db_id.index() + 1,
    };
    let mut res = WalCheckpointResult::not_wal();
    let mut busy = CheckpointBusy::new();
    for db_id in targets.map(DatabaseId) {
        if db_id == DatabaseId::TEMP {
            continue;
        }
        let bit = 1u16.checked_shl(db_id.index() as u32).unwrap_or(0);
        let bt_state = ctx
            .inner.db_set
            .slot(db_id)
            .and_then(|s| s.btree.as_ref())
            .map_or(TransactionState::Open, Btree::transaction_state);
        if bt_state != TransactionState::Open
            || ((ctx.activity.other_read_db_mask | ctx.activity.other_write_db_mask) & bit)
                != 0
        {
            return Err(SqliteError::new(
                ErrorCode::Locked,
                "database table is locked",
            ));
        }
        let Some(bt) = ctx.inner.db_set.slot_mut(db_id).and_then(|s| s.btree.as_mut()) else {
            if all_schemas {
                continue;
            }
            return Err(SqliteError::misuse("database slot closed"));
        };
        if bt.pager().db_kind() == DatabaseKind::NamedDisk
            && (!bt.pager().is_header_loaded()
                || (bt.pager().journal_mode() == JournalMode::Wal
                    && bt.pager().wal().is_none()))
        {
            // (sqlite3PagerCheckpoint opens the WAL with "PRAGMA table_list"; C's
            // pager has opened the WAL by then even when the read lock is busy, and the
            // checkpoint then meets the same lock: SQLITE_BUSY)
            match ctx.inner.busy_policy.retry_btree(bt, |b| b.begin_read()) {
                Ok(()) => bt.end_read_if_unused()?,
                Err(e) if e.code == ErrorCode::Busy => {
                    res.busy = true;
                    continue;
                }
                Err(e) => return Err(e),
            }
        }
        let checkpoint = if bt.pager().wal().is_none() {
            WalCheckpointResult::not_wal()
        } else {
            // sqlite3Checkpoint: "if( rc==SQLITE_BUSY ){ bBusy = 1; rc = SQLITE_OK; }"
            match ctx.inner.busy_policy.checkpoint_btree(bt, mode, &mut busy) {
                Ok(c) => c,
                Err(e) if e.extended_code == ErrorCode::Busy as i32 => {
                    res.busy = true;
                    continue;
                }
                Err(e) => return Err(e),
            }
        };
        res.busy |= checkpoint.busy;
        // sqlite3Checkpoint reports the first schema's counters for an unqualified PRAGMA.
        if !all_schemas || db_id == DatabaseId::MAIN {
            res.n_log = checkpoint.n_log;
            res.n_ckpt = checkpoint.n_ckpt;
        }
    }
    Ok(res)
}

