//! Diagnostics observed by one Tcl test runner on its own thread.

use std::cell::RefCell;
use std::rc::Rc;

pub type LogCallback = Rc<dyn Fn(i32, &str)>;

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
