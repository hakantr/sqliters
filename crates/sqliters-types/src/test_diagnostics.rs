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
    /// pager.c `disable_simulated_io_errors` (SQLITE_TEST): "sqlite3_io_error_pending = -1"
    static SIMULATED_IO_ERRORS_DISABLED: Cell<bool> = const { Cell::new(false) };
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

thread_local! {
    /// While a statement is prepared: the sqlite3_log calls of each code generation pass.
    static CODEGEN_LOG_PASSES: RefCell<Option<Vec<Vec<(i32, String)>>>> = const { RefCell::new(None) };
}

/// Starts collecting the code generator's log messages for one sqlite3_prepare.
pub fn begin_codegen_log_capture() -> bool {
    CODEGEN_LOG_PASSES.with(|c| {
        let mut c = c.borrow_mut();
        if c.is_some() {
            return false;
        }
        *c = Some(Vec::new());
        true
    })
}

/// A new code generation pass of the statement being prepared begins.
pub fn new_codegen_log_pass() {
    CODEGEN_LOG_PASSES.with(|c| {
        if let Some(passes) = c.borrow_mut().as_mut() {
            passes.push(Vec::new());
        }
    });
}

/// sqlite3_log from the code generator: one prepare in C, so while a prepare collects them only
/// the messages of its last pass, the program it keeps, are logged (see
/// [`end_codegen_log_capture`]).
pub fn log_codegen(code: i32, message: impl FnOnce() -> String) {
    // (a code generation run outside a prepare or a program build is a probe of a statement
    // that is prepared elsewhere: C runs the generator once, so a probe logs nothing)
    let capturing = CODEGEN_LOG_PASSES.with(|c| c.borrow().is_some());
    if !capturing {
        let _ = (code, message);
        return;
    }
    let msg = message();
    CODEGEN_LOG_PASSES.with(|c| {
        if let Some(passes) = c.borrow_mut().as_mut() {
            if passes.is_empty() {
                passes.push(Vec::new());
            }
            if let Some(p) = passes.last_mut() {
                p.push((code, msg));
            }
        }
    });
}

/// Ends the collection started by [`begin_codegen_log_capture`] and logs the messages of the
/// last pass (earlier passes are probes of the same statement).
pub fn end_codegen_log_capture() {
    let passes = CODEGEN_LOG_PASSES.with(|c| c.borrow_mut().take()).unwrap_or_default();
    if let Some(last) = passes.into_iter().last() {
        for (code, msg) in last {
            log(code, || msg);
        }
    }
}

/// The sqlite3FaultSim() callback (SQLITE_TESTCTRL_FAULT_INSTALL).
pub type FaultSimCallback = std::rc::Rc<dyn Fn(i32) -> i32>;

thread_local! {
    static FAULT_SIM: RefCell<Option<FaultSimCallback>> = const { RefCell::new(None) };
}

/// Installs or removes the sqlite3FaultSim() callback.
pub fn set_fault_sim_callback(callback: Option<FaultSimCallback>) {
    FAULT_SIM.with(|slot| *slot.borrow_mut() = callback);
}

/// `sqlite3FaultSim(iTest)`: the installed callback's result, 0 without one.
pub fn fault_sim(i_test: i32) -> i32 {
    let callback = FAULT_SIM.with(|slot| slot.borrow().clone());
    callback.map_or(0, |cb| cb(i_test))
}

/// pager.c:3952 `disable_simulated_io_errors`: the operation counter of the simulated I/O
/// error stops counting (an already persistent error keeps failing).
pub fn set_simulated_io_errors_disabled(disabled: bool) {
    SIMULATED_IO_ERRORS_DISABLED.with(|state| state.set(disabled));
}

/// Whether `disable_simulated_io_errors` is in effect.
pub fn simulated_io_errors_disabled() -> bool {
    SIMULATED_IO_ERRORS_DISABLED.with(Cell::get)
}
