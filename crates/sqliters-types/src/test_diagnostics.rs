//! Diagnostics observed by one Tcl test runner on its own thread.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

pub type LogCallback = Rc<dyn Fn(i32, &str)>;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WalAllocationSite {
    ReadOnlyRecovery,
    CheckpointIndex,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WalAllocationFault {
    Idle,
    Armed(WalAllocationSite),
    Hit(WalAllocationSite),
}

thread_local! {
    static WAL_ALLOCATION: Cell<WalAllocationFault> =
        const { Cell::new(WalAllocationFault::Idle) };
}

/// Arms one actual workspace reservation and returns the previous hit at that site.
pub fn configure_wal_allocation_fault(site: WalAllocationSite, armed: bool) -> bool {
    WAL_ALLOCATION.with(|state| {
        if armed {
            state.replace(WalAllocationFault::Armed(site)) == WalAllocationFault::Hit(site)
        } else {
            let previous = state.get();
            if previous == WalAllocationFault::Armed(site) || previous == WalAllocationFault::Hit(site) {
                state.set(WalAllocationFault::Idle);
            }
            previous == WalAllocationFault::Hit(site)
        }
    })
}

pub fn take_wal_allocation_fault(site: WalAllocationSite) -> bool {
    WAL_ALLOCATION.with(|state| {
        if state.get() == WalAllocationFault::Armed(site) {
            state.set(WalAllocationFault::Hit(site));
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
