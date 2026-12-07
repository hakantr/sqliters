#![forbid(unsafe_code)]
//! Calls of the application's hooks with the connection lent to them (Y-13 S3).
//!
//! C runs every hook under the recursive `db->mutex`, with `db` as a plain pointer: the hook
//! may prepare, step and finalize statements on the connection (`xCommitCallback`,
//! `xRollbackCallback`, ... of sqlite3.h). The hook is cloned out of its slot (`Arc`) for the call:
//! a hook that replaces itself finishes with the old one, as C's running call does, and a
//! statement it runs may call it again.

use std::sync::Arc;

use sqliters_types::{Result, SqliteError, extended};

use crate::execution_context::{catch_infallible_callback_panic, panic_payload_message};
use crate::{ConnectionInner, ConnectionShared, QueryResult, ScopedScalarSession, ScopedScalarSql};
use sqliters_types::Value;

/// The session of a hook that runs where no statement can be run (the connection is closing).
pub(crate) struct NoScopedSql;

impl ScopedScalarSql for NoScopedSql {
    fn execute_one(
        &mut self,
        _sql: &str,
        _first_row_only: bool,
        _binding: &mut dyn FnMut(&str) -> Option<Value>,
    ) -> Result<(usize, QueryResult)> {
        Err(SqliteError::misuse("no SQL access here"))
    }
}

impl ConnectionInner {
    /// `db->xProgress(db->pProgressArg)` (vdbe.c:1163, 9686; btree.c:10690): `true` asks for an
    /// interrupt. `shared` is `None` where the connection can not be lent.
    pub(crate) fn call_progress_handler(&mut self, shared: Option<&Arc<ConnectionShared>>) -> Result<bool> {
        let Some(cb) = self.progress.callback() else {
            return Ok(false);
        };
        match shared {
            Some(shared) => {
                self.publish(shared);
                catch_infallible_callback_panic("progress_handler", || {
                    cb(&mut ScopedScalarSession { shared, inner: &mut *self })
                })
            }
            None => catch_infallible_callback_panic("progress_handler", || cb(&mut NoScopedSql)),
        }
    }

    /// `db->xCommitCallback(db->pCommitArg)` (vdbeaux.c:3027): a hook that returns true vetoes
    /// the commit (`SQLITE_CONSTRAINT_COMMITHOOK`).
    pub(crate) fn call_commit_hook(&mut self, shared: &Arc<ConnectionShared>) -> Result<()> {
        let Some(cb) = self.commit_hooks.commit_hook() else {
            return Ok(());
        };
        self.publish(shared);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cb(&mut ScopedScalarSession { shared, inner: &mut *self })
        }));
        match outcome {
            Ok(false) => Ok(()),
            Ok(true) => Err(SqliteError::with_extended(extended::SQLITE_CONSTRAINT_COMMITHOOK, "constraint failed")),
            Err(payload) => Err(SqliteError::with_extended(
                extended::SQLITE_CONSTRAINT_COMMITHOOK,
                format!("commit_hook callback panicked: {}", panic_payload_message(payload.as_ref())),
            )),
        }
    }

    /// [`Self::call_rollback_hook`] while the halting statement still counts as running
    /// (sqlite3VdbeHalt decrements `nVdbeActive` etc. only at its end, vdbeaux.c:3563-3565).
    pub(crate) fn call_rollback_hook_halting(
        &mut self,
        shared: &ConnectionShared,
        halting: &Option<(crate::HandleId, crate::ActiveLease)>,
    ) -> Result<()> {
        if let Some((hid, lease)) = halting {
            self.activity.leases.push((*hid, lease.clone()));
        }
        let r = self.call_rollback_hook(Some(shared));
        if let Some((hid, _)) = halting {
            self.activity.remove(*hid);
        }
        r
    }

    /// `db->xRollbackCallback(db->pRollbackArg)` (main.c:1561, `sqlite3RollbackAll`). `shared`
    /// is `None` where the connection is going away and the hook can not run SQL.
    pub(crate) fn call_rollback_hook(&mut self, shared: Option<&ConnectionShared>) -> Result<()> {
        let Some(cb) = self.commit_hooks.rollback_hook() else {
            return Ok(());
        };
        let outcome = match shared {
            Some(shared) => {
                let shared = shared.arc();
                self.publish(&shared);
                catch_infallible_callback_panic("rollback_hook", || {
                    cb(&mut ScopedScalarSession { shared: &shared, inner: &mut *self })
                })
            }
            None => catch_infallible_callback_panic("rollback_hook", || cb(&mut NoScopedSql)),
        };
        outcome
    }

    /// `db->xUpdateCallback(db->pUpdateArg, op, zDb, zTbl, iRowid)` (vdbe.c:6042 OP_Insert,
    /// 6211 OP_Delete).
    pub(crate) fn call_update_hook(
        &mut self,
        shared: &ConnectionShared,
        op: sqliters_types::RowMutationOp,
        db_name: &str,
        table: &str,
        rowid: i64,
    ) -> Result<()> {
        let Some(cb) = self.mutation_pipeline.update_hook() else {
            return Ok(());
        };
        let shared = shared.arc();
        self.publish(&shared);
        let outcome = catch_infallible_callback_panic("update_hook", || {
            cb(&mut ScopedScalarSession { shared: &shared, inner: &mut *self }, op, db_name, table, rowid)
        });
        outcome
    }

    /// `db->xPreUpdateCallback(db->pPreUpdateArg, db, op, zDb, zTbl, iKey1, iKey2)`
    /// (vdbeaux.c:5862, `sqlite3VdbePreUpdateHook`). A statement run by the hook that needs the
    /// pre-update hook itself (a DML statement) is undefined in C: `assert( db->pPreUpdate==0 )`
    /// (vdbeaux.c:5828); the port refuses it (design note y13-yeniden-giris.md, U1).
    pub(crate) fn call_preupdate_hook(
        &mut self,
        shared: &ConnectionShared,
        db_name: &str,
        table: &str,
        pu: &sqliters_types::PreUpdate,
    ) -> Result<()> {
        if self.mutation_pipeline.preupdate_running {
            return Err(SqliteError::misuse(
                "a pre-update hook can not run a statement that changes a table",
            ));
        }
        let Some(cb) = self.mutation_pipeline.preupdate_hook() else {
            return Ok(());
        };
        let shared = shared.arc();
        self.publish(&shared);
        let was_running = std::mem::replace(&mut self.mutation_pipeline.preupdate_running, true);
        let outcome = catch_infallible_callback_panic("preupdate_hook", || {
            cb(
                &mut ScopedScalarSession { shared: &shared, inner: &mut *self },
                pu,
                pu.op,
                db_name,
                table,
                pu.key1,
                pu.key2,
            )
        });
        self.mutation_pipeline.preupdate_running = was_running;
        outcome
    }

    /// The mask of `db->mTrace` for the `sqlite3_trace_v2` events (0 without a v2 callback).
    pub(crate) fn trace_v2_mask(&self) -> u32 {
        self.trace_v2.as_ref().map_or(0, |(mask, _)| *mask)
    }

    fn lent_shared(&self) -> Option<Arc<ConnectionShared>> {
        let shared = self.shared_weak.upgrade()?;
        self.publish(&shared);
        Some(shared)
    }

    /// `db->trace.xV2(SQLITE_TRACE_*, db->pTraceArg, p, x)` (vdbe.c:1845, 9405/9408,
    /// vdbeapi.c:78/82, main.c:1302).
    pub(crate) fn call_trace_v2(&mut self, event: crate::TraceV2Event<'_>) -> Result<()> {
        let Some((_, cb)) = self.trace_v2.as_ref() else {
            return Ok(());
        };
        let cb = Arc::clone(cb);
        match self.lent_shared() {
            Some(shared) => catch_infallible_callback_panic("trace_v2", || {
                cb(&mut ScopedScalarSession { shared: &shared, inner: &mut *self }, event)
            }),
            None => catch_infallible_callback_panic("trace_v2", || cb(&mut NoScopedSql, event)),
        }
    }

    /// The legacy `db->trace.xLegacy(db->pTraceArg, zSql)` (vdbe.c:9403).
    pub(crate) fn call_trace_hook(&mut self, text: &str) -> Result<()> {
        let Some(cb) = self.trace_hook.clone() else {
            return Ok(());
        };
        match self.lent_shared() {
            Some(shared) => catch_infallible_callback_panic("trace_hook", || {
                cb(&mut ScopedScalarSession { shared: &shared, inner: &mut *self }, text)
            }),
            None => catch_infallible_callback_panic("trace_hook", || cb(&mut NoScopedSql, text)),
        }
    }

    /// `db->xProfile(db->pProfileArg, zSql, iElapse)` (vdbeapi.c:78).
    pub(crate) fn call_profile_hook(&mut self, sql: &str, nanos: i64) -> Result<()> {
        let Some(cb) = self.profile_hook.clone() else {
            return Ok(());
        };
        match self.lent_shared() {
            Some(shared) => catch_infallible_callback_panic("profile_hook", || {
                cb(&mut ScopedScalarSession { shared: &shared, inner: &mut *self }, sql, nanos)
            }),
            None => catch_infallible_callback_panic("profile_hook", || cb(&mut NoScopedSql, sql, nanos)),
        }
    }
}

impl ConnectionInner {
    /// `doWalCallbacks(db)` (vdbeapi.c:816), run where `sqlite3Step` ends a statement that
    /// committed (vdbeapi.c:955): for each database that wrote frames, in order,
    /// `db->xWalCallback(db->pWalArg, db, zDbSName, nEntry)` while the result is still
    /// SQLITE_OK. `sqlite3PagerWalCallback` is read (and reset) for every database whether or
    /// not a hook is set (vdbeapi.c:824). With no hook of `sqlite3_wal_hook`, the default hook
    /// `sqlite3_wal_autocheckpoint` installs (`sqlite3WalDefaultHook`, main.c:2509) runs here,
    /// and only here (C has no other place that checkpoints automatically); a hook of
    /// `sqlite3_wal_hook` replaces it (main.c:2556) and gets the connection lent. A non-zero
    /// result is the statement's error.
    pub(crate) fn do_wal_callbacks(&mut self, shared: &Arc<ConnectionShared>) -> Result<()> {
        let events = self.db_set.take_wal_callback_counts();
        let Some(cb) = self.wal_hook.clone() else {
            if self.wal_autocheckpoint_threshold > 0 {
                for (db_name, n_entry) in events {
                    self.db_set.default_wal_hook(&db_name, n_entry, self.wal_autocheckpoint_threshold, |_, instance| {
                        self.activity.has_active_tx_on_instance(instance)
                    });
                }
            }
            return Ok(());
        };
        let mut rc = 0;
        for (db_name, n_entry) in events {
            if rc != 0 {
                continue;
            }
            self.publish(shared);
            rc = catch_infallible_callback_panic("wal_hook", || {
                cb(&mut ScopedScalarSession { shared, inner: &mut *self }, &db_name, n_entry as i32)
            })?;
        }
        if rc != 0 {
            return Err(SqliteError::with_extended(rc, sqliters_types::ErrorCode::from_raw_primary(rc).as_str()));
        }
        Ok(())
    }
}
