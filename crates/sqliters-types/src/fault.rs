//! `sqlite3FaultSim()` / `SQLITE_TESTCTRL_FAULT_INSTALL` (`fault.c:119-135`).
//!
//! Always compiled in (matching C's default `#ifndef SQLITE_OMIT_BUILTIN_TEST`), so both the
//! `sqliters` CLI (`.testctrl fault_install`) and `tclsuite` can install fault-injection hooks.

use std::cell::RefCell;

/// The `sqlite3FaultSim()` callback (`SQLITE_TESTCTRL_FAULT_INSTALL`).
pub type FaultSimCallback = std::rc::Rc<dyn Fn(i32) -> i32>;

thread_local! {
    static FAULT_SIM: RefCell<Option<FaultSimCallback>> = const { RefCell::new(None) };
}

/// Installs or removes the `sqlite3FaultSim()` callback.
pub fn set_fault_sim_callback(callback: Option<FaultSimCallback>) {
    FAULT_SIM.with(|slot| *slot.borrow_mut() = callback);
}

/// `sqlite3FaultSim(iTest)`: the installed callback's result, or `0` when none is installed.
pub fn fault_sim(i_test: i32) -> i32 {
    let callback = FAULT_SIM.with(|slot| slot.borrow().clone());
    callback.map_or(0, |cb| cb(i_test))
}
