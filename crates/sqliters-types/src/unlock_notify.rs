//! Safe Rust port of `sqlite/src/notify.c` (`SQLITE_ENABLE_UNLOCK_NOTIFY`).
//!
//! Process-wide blocked-connections registry guarded by a single mutex (mirroring
//! `SQLITE_MUTEX_STATIC_MAIN` and `sqlite3BlockedList` in `notify.c:30-335`).
//!
//! Public interfaces matching C:
//! - [`register`] (`sqlite3_unlock_notify`, `notify.c:148-193`)
//! - [`connection_blocked`] (`sqlite3ConnectionBlocked`, `notify.c:201-208`)
//! - [`connection_unlocked`] (`sqlite3ConnectionUnlocked`, `notify.c:227-324`)
//! - [`connection_closed`] (`sqlite3ConnectionClosed`, `notify.c:330-335`)

#![forbid(unsafe_code)]

use std::any::Any;
use std::sync::{Arc, Mutex};

use crate::{ErrorCode, Result, SqliteError};

/// Batch callback invoked with all waiting arguments that share the same `group_id`
/// (`void (*xNotify)(void **apArg, int nArg)` in `notify.c:150`).
pub type UnlockNotifyFn = Arc<dyn Fn(&[Box<dyn Any + Send>]) + Send + Sync>;

type NotifyBatch = (usize, UnlockNotifyFn, Vec<Box<dyn Any + Send>>);

/// Registration payload passed to [`register`] (`sqlite3_unlock_notify`).
pub struct UnlockNotifyRegistration {
    /// Identity of the callback function (`xUnlockNotify` pointer identity in `notify.c:103`),
    /// used to group contiguous entries sharing the same handler into one batch call.
    pub group_id: usize,
    /// Callback function invoked with the slice of boxed per-connection arguments.
    pub notify_fn: UnlockNotifyFn,
    /// Per-connection context argument (`pUnlockArg`).
    pub arg: Box<dyn Any + Send>,
}

struct BlockedEntry {
    conn_id: u64,
    blocking_conn: Option<u64>,
    unlock_conn: Option<u64>,
    reg: Option<UnlockNotifyRegistration>,
}

static BLOCKED_LIST: Mutex<Vec<BlockedEntry>> = Mutex::new(Vec::new());

fn entry_group_id(entry: &BlockedEntry) -> usize {
    entry.reg.as_ref().map_or(0, |r| r.group_id)
}

/// Inserts `entry` into `list` grouped contiguously with entries sharing the same `group_id`
/// (`addToBlockedList`, `notify.c:96-108`).
fn add_to_blocked_list(list: &mut Vec<BlockedEntry>, entry: BlockedEntry) {
    let gid = entry_group_id(&entry);
    if let Some(pos) = list.iter().position(|e| entry_group_id(e) == gid) {
        list.insert(pos, entry);
    } else {
        list.push(entry);
    }
}

/// `sqlite3_unlock_notify(db, xNotify, pArg)` (`notify.c:148-193`).
///
/// - When `reg` is `None`, cancels any pending unlock-notify registration on `conn_id` and
///   returns `Ok(None)`.
/// - When `conn_id` is not currently blocked (`pBlockingConnection == 0`), returns `Ok(Some(reg))`
///   so the caller can invoke the callback immediately outside all mutexes (`notify.c:167-172`).
/// - When registering would create a deadlock cycle along `pUnlockConnection`, returns
///   `Err(SQLITE_LOCKED, "database is deadlocked")` (`notify.c:176-178, 190`).
/// - Otherwise records the registration grouped by `group_id` and returns `Ok(None)`.
pub fn register(
    conn_id: u64,
    reg: Option<UnlockNotifyRegistration>,
) -> Result<Option<UnlockNotifyRegistration>> {
    let mut list = BLOCKED_LIST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let Some(reg) = reg else {
        list.retain(|e| e.conn_id != conn_id);
        return Ok(None);
    };

    let blocking_conn = list
        .iter()
        .find(|e| e.conn_id == conn_id)
        .and_then(|e| e.blocking_conn);

    let Some(blocker) = blocking_conn else {
        // notify.c:167-172: blocking transaction already concluded (or never existed).
        return Ok(Some(reg));
    };

    // notify.c:176: walk pUnlockConnection chain starting from db->pBlockingConnection.
    let mut cur = Some(blocker);
    while let Some(c) = cur {
        if c == conn_id {
            return Err(SqliteError::new(
                ErrorCode::Locked,
                "database is deadlocked",
            ));
        }
        cur = list
            .iter()
            .find(|e| e.conn_id == c)
            .and_then(|e| e.unlock_conn);
    }

    // Remove existing entry for `conn_id`, update unlock fields, and re-insert grouped.
    if let Some(pos) = list.iter().position(|e| e.conn_id == conn_id) {
        let mut entry = list.remove(pos);
        entry.unlock_conn = Some(blocker);
        entry.reg = Some(reg);
        add_to_blocked_list(&mut list, entry);
    } else {
        add_to_blocked_list(
            &mut list,
            BlockedEntry {
                conn_id,
                blocking_conn: Some(blocker),
                unlock_conn: Some(blocker),
                reg: Some(reg),
            },
        );
    }

    Ok(None)
}

/// `sqlite3ConnectionBlocked(db, pBlocker)` (`notify.c:201-208`).
pub fn connection_blocked(waiter_conn_id: u64, blocker_conn_id: u64) {
    if waiter_conn_id == 0 || blocker_conn_id == 0 {
        return;
    }
    let mut list = BLOCKED_LIST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(entry) = list.iter_mut().find(|e| e.conn_id == waiter_conn_id) {
        entry.blocking_conn = Some(blocker_conn_id);
    } else {
        add_to_blocked_list(
            &mut list,
            BlockedEntry {
                conn_id: waiter_conn_id,
                blocking_conn: Some(blocker_conn_id),
                unlock_conn: None,
                reg: None,
            },
        );
    }
}

/// `sqlite3ConnectionUnlocked(db)` (`notify.c:227-324`).
///
/// Clears `pBlockingConnection` for all waiters blocked on `conn_id`, collects grouped
/// `pUnlockConnection` callbacks waiting on `conn_id`, removes cleared entries from the list,
/// releases the global mutex, and invokes each collected callback batch.
pub fn connection_unlocked(conn_id: u64) {
    if conn_id == 0 {
        return;
    }
    let mut batches: Vec<NotifyBatch> = Vec::new();
    {
        let mut list = BLOCKED_LIST
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut i = 0;
        while i < list.len() {
            let entry = &mut list[i];
            // Step 1 (`notify.c:244`).
            if entry.blocking_conn == Some(conn_id) {
                entry.blocking_conn = None;
            }
            // Step 2 (`notify.c:249-309`).
            if entry.unlock_conn == Some(conn_id) {
                entry.unlock_conn = None;
                if let Some(reg) = entry.reg.take() {
                    if let Some(last) = batches.last_mut()
                        && last.0 == reg.group_id
                    {
                        last.2.push(reg.arg);
                    } else {
                        batches.push((reg.group_id, reg.notify_fn, vec![reg.arg]));
                    }
                }
            }
            // Step 3 (`notify.c:312-319`).
            if entry.blocking_conn.is_none() && entry.unlock_conn.is_none() {
                list.remove(i);
            } else {
                i += 1;
            }
        }
    }
    for (_, notify_fn, args) in batches {
        notify_fn(&args);
    }
}

/// `sqlite3ConnectionClosed(db)` (`notify.c:330-335`).
pub fn connection_closed(conn_id: u64) {
    if conn_id == 0 {
        return;
    }
    connection_unlocked(conn_id);
    let mut list = BLOCKED_LIST
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    list.retain(|e| e.conn_id != conn_id);
}
