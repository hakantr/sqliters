//! The busy handler of a connection: `sqlite3_busy_timeout()`, `sqlite3_busy_handler()`,
//! `sqliteDefaultBusyCallback()` and `sqlite3InvokeBusyHandler()` (main.c, btree.c `btreeInvokeBusyHandler`).

use std::sync::Arc;
use sqliters_btree::Btree;
use sqliters_pager::{TransactionState, WalCheckpointMode, WalCheckpointResult};
use sqliters_types::{ErrorCode, Result, SqliteError, extended};
use sqliters_vfs::Vfs;
use crate::execution_context::catch_infallible_callback_panic;

/// Default WAL automatic checkpoint threshold (`SQLITE_DEFAULT_WAL_AUTOCHECKPOINT = 1000`).
pub const SQLITE_DEFAULT_WAL_AUTOCHECKPOINT: i32 = 1000;

/// Connection-level busy retry policy (`sqlite3_busy_timeout` / `sqlite3_busy_handler`, `main.c:1765-1955`).
#[derive(Default)]
pub enum BusyPolicy {
    #[default]
    None,
    TimeoutMs(u64, Arc<dyn Vfs>),
    Custom(Box<dyn FnMut(u32) -> bool + Send>),
}

pub(crate) struct CheckpointBusy {
    next_call: Option<u32>,
}

impl CheckpointBusy {
    pub(crate) fn new() -> Self {
        Self { next_call: Some(0) }
    }

    pub(crate) fn call(&mut self, policy: &mut BusyPolicy) -> Result<bool> {
        let Some(count) = self.next_call else {
            return Ok(false);
        };
        let retry = policy.invoke_once_fallible(count)?;
        self.next_call = retry.then_some(count.saturating_add(1));
        Ok(retry)
    }
}

impl BusyPolicy {
    #[inline]
    pub(crate) fn has_handler(&self) -> bool {
        !matches!(self, Self::None)
    }

    pub(crate) fn invoke_once_fallible(&mut self, count: u32) -> Result<bool> {
        const DELAYS_MS: [u64; 12] = [1, 2, 5, 10, 15, 20, 25, 25, 25, 50, 50, 100];
        const PRIOR_MS: [u64; 12] = [0, 1, 3, 8, 18, 33, 53, 78, 103, 128, 178, 228];
        match self {
            Self::None => Ok(false),
            Self::Custom(cb) => catch_infallible_callback_panic("busy_handler", || cb(count)),
            Self::TimeoutMs(timeout, vfs) => {
                let last = DELAYS_MS.len() - 1;
                let step = (count as usize).min(last);
                let before = PRIOR_MS[step] + DELAYS_MS[step] * (u64::from(count) - step as u64);
                let delay = DELAYS_MS[step].min(timeout.saturating_sub(before));
                if delay != 0 {
                    vfs.sleep(delay * 1000);
                }
                Ok(delay != 0)
            }
        }
    }

    /// Retries `op(btree)` on external lock contention (`ErrorCode::Busy` excluding `SQLITE_BUSY_SNAPSHOT`),
    /// matching `btreeBeginTrans` (`btree.c:3040, 3622, 3770`). When upgrading from `TransactionState::Read`
    /// to `TransactionState::Write`, `SQLITE_BUSY` is returned immediately without invoking `busy_handler`
    /// to avoid deadlock (`lock-2.3.2`, `lock-2.4.2`).
    pub(crate) fn retry_btree<T, F>(&mut self, btree: &mut Btree, mut op: F) -> Result<T>
    where
        F: FnMut(&mut Btree) -> Result<T>,
    {
        #[cfg(feature = "setlk-timeout")]
        let normalize_timeout = |res: Result<T>| {
            res.map_err(|mut e| {
                if e.extended_code == extended::SQLITE_BUSY_TIMEOUT {
                    e.extended_code = ErrorCode::Busy as i32;
                    e.message = ErrorCode::Busy.as_str().to_owned();
                }
                e
            })
        };
        if !self.has_handler() || btree.transaction_state() == TransactionState::Read {
            #[cfg(feature = "setlk-timeout")]
            return normalize_timeout(op(btree));
            #[cfg(not(feature = "setlk-timeout"))]
            return op(btree);
        }
        let mut count = 0u32;
        loop {
            match op(btree) {
                Ok(v) => return Ok(v),
                #[cfg(feature = "setlk-timeout")]
                Err(mut e) if e.extended_code == extended::SQLITE_BUSY_TIMEOUT => {
                    // btree.c:3777-3789: a blocking lock timed out — do NOT invoke the busy
                    // handler and convert SQLITE_BUSY_TIMEOUT to plain SQLITE_BUSY.
                    e.extended_code = ErrorCode::Busy as i32;
                    e.message = ErrorCode::Busy.as_str().to_owned();
                    return Err(e);
                }
                Err(e)
                    if e.code == ErrorCode::Busy
                        && e.extended_code != extended::SQLITE_BUSY_SNAPSHOT =>
                {
                    btree.check_interrupted()?;
                    if !self.invoke_once_fallible(count)? {
                        return Err(e);
                    }
                    count = count.saturating_add(1);
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Runs `btree.wal_checkpoint`, passing `busy_handler` only when `mode > Passive` (`pager.c:7608`, `wal.c:4408`).
    /// `lent`, when given, is the connection the VFS callbacks of the database file I/O may run
    /// SQL on (Y-13 S4).
    pub(crate) fn checkpoint_btree(
        &mut self,
        btree: &mut Btree,
        mode: WalCheckpointMode,
        busy: &mut CheckpointBusy,
        lent: Option<(&mut dyn sqliters_types::LentSql, &std::sync::atomic::AtomicBool)>,
    ) -> Result<WalCheckpointResult> {
        if mode > WalCheckpointMode::Passive && self.has_handler() {
            let mut panic_err: Option<SqliteError> = None;
            let res = {
                // sqlite3InvokeBusyHandler shares nBusy across write/read locks and schemas.
                let mut cb = |_| match busy.call(self) {
                    Ok(v) => v,
                    Err(e) => {
                        panic_err = Some(e);
                        false
                    }
                };
                match lent {
                    Some((lent, failed)) => btree.wal_checkpoint_lent(mode, Some(&mut cb), lent, failed),
                    None => btree.wal_checkpoint(mode, Some(&mut cb)),
                }
            };
            if let Some(pe) = panic_err {
                return Err(pe);
            }
            res
        } else {
            match lent {
                Some((lent, failed)) => btree.wal_checkpoint_lent(mode, None, lent, failed),
                None => btree.wal_checkpoint(mode, None),
            }
        }
    }
}
