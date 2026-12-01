//! `sqlite3_log()` and the SQLITE_CONFIG_LOG callback (`sqlite3GlobalConfig.xLog`).

use std::sync::{Arc, RwLock};

/// The error log callback: `(iErrCode, zMsg)`.
pub type LogCallback = Arc<dyn Fn(i32, &str) + Send + Sync>;

static LOG_CALLBACK: RwLock<Option<LogCallback>> = RwLock::new(None);

/// `sqlite3_config(SQLITE_CONFIG_LOG, xLog, pArg)`: installs (or with `None` removes) the
/// process-wide error log callback.
pub fn config_log(callback: Option<LogCallback>) {
    *LOG_CALLBACK.write().unwrap_or_else(std::sync::PoisonError::into_inner) = callback;
}

/// Whether a log callback is installed (`sqlite3GlobalConfig.xLog!=0`).
pub fn log_enabled() -> bool {
    LOG_CALLBACK.read().unwrap_or_else(std::sync::PoisonError::into_inner).is_some()
}

thread_local! {
    static SUPPRESSED: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// While the returned guard lives, this thread logs nothing (`SQLITE_PREPARE_DONT_LOG` for a
/// prepare that only re-checks what an earlier one reported).
pub fn suppress() -> LogSuppression {
    SUPPRESSED.with(|c| c.set(c.get() + 1));
    LogSuppression(())
}

/// See [`suppress`].
pub struct LogSuppression(());

impl Drop for LogSuppression {
    fn drop(&mut self) {
        SUPPRESSED.with(|c| c.set(c.get().saturating_sub(1)));
    }
}

/// `sqlite3_log(iErrCode, zFormat, ...)`: hands the message to the log callback; the message
/// is only formatted when there is one.
pub fn log(code: i32, message: impl FnOnce() -> String) {
    if SUPPRESSED.with(std::cell::Cell::get) > 0 {
        return;
    }
    let callback = LOG_CALLBACK.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
    // (a Tcl test runner's sqlite3_config_log callback is kept per thread)
    #[cfg(feature = "test-diagnostics")]
    {
        let Some(callback) = callback else {
            crate::test_diagnostics::log(code, message);
            return;
        };
        let text = message();
        crate::test_diagnostics::log(code, || text.clone());
        callback(code, &text);
    }
    #[cfg(not(feature = "test-diagnostics"))]
    if let Some(callback) = callback {
        callback(code, &message());
    }
}
