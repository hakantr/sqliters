//! Diagnostics observed by one Tcl test runner on its own thread.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub type LogCallback = Rc<dyn Fn(i32, &str)>;

#[derive(Clone, Copy, PartialEq, Eq)]
enum WalRecoveryAllocationFault {
    Idle,
    Armed,
    Hit,
}

thread_local! {
    static WAL_RECOVERY_ALLOCATION: Cell<WalRecoveryAllocationFault> =
        const { Cell::new(WalRecoveryAllocationFault::Idle) };
}

/// Arm one readonly WAL frame workspace reservation and return the previous hit.
pub fn configure_wal_recovery_allocation_fault(armed: bool) -> bool {
    let next = if armed {
        WalRecoveryAllocationFault::Armed
    } else {
        WalRecoveryAllocationFault::Idle
    };
    WAL_RECOVERY_ALLOCATION.with(|state| state.replace(next) == WalRecoveryAllocationFault::Hit)
}

pub fn take_wal_recovery_allocation_fault() -> bool {
    WAL_RECOVERY_ALLOCATION.with(|state| {
        if state.get() == WalRecoveryAllocationFault::Armed {
            state.set(WalRecoveryAllocationFault::Hit);
            true
        } else {
            false
        }
    })
}

thread_local! {
    static LOG_CALLBACK: RefCell<Option<LogCallback>> = const { RefCell::new(None) };
}

pub fn set_log_callback(callback: Option<LogCallback>) {
    LOG_CALLBACK.with(|slot| *slot.borrow_mut() = callback);
}

pub fn log(code: i32, message: impl FnOnce() -> String) {
    let callback = LOG_CALLBACK.with(|slot| slot.borrow().clone());
    if let Some(callback) = callback {
        callback(code, &message());
    }
}
