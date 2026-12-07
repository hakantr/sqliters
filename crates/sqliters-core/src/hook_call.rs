#![forbid(unsafe_code)]
//! Calls of the application's hooks with the connection lent to them (Y-13 S3).
//!
//! C runs every hook under the recursive `db->mutex`, with `db` as a plain pointer: the hook
//! may prepare, step and finalize statements on the connection (`xCommitCallback`,
//! `xRollbackCallback`, ... of sqlite3.h). A hook is taken out of its slot for the call and put
//! back afterwards unless it replaced itself: "the running call finishes with the old pointer".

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
    /// `db->xCommitCallback(db->pCommitArg)` (vdbeaux.c:3027): a hook that returns true vetoes
    /// the commit (`SQLITE_CONSTRAINT_COMMITHOOK`).
    pub(crate) fn call_commit_hook(&mut self, shared: &Arc<ConnectionShared>) -> Result<()> {
        let Some((generation, mut cb)) = self.commit_hooks.take_commit_hook() else {
            return Ok(());
        };
        self.publish(shared);
        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            cb(&mut ScopedScalarSession { shared, inner: &mut *self })
        }));
        self.commit_hooks.restore_commit_hook(generation, cb);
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
        let Some((generation, mut cb)) = self.commit_hooks.take_rollback_hook() else {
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
        self.commit_hooks.restore_rollback_hook(generation, cb);
        outcome
    }
}
