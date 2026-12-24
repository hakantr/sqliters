//! `SQLITE_ENABLE_IOTRACE` (`pager.c` `IOTRACE(...)` and `shell.c.in` `-iotrace FILE`).
#![forbid(unsafe_code)]

use std::fmt::Arguments;
use std::fs::OpenOptions;
use std::io::Write;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

static IOTRACE_ACTIVE: AtomicBool = AtomicBool::new(false);
static IOTRACE_WRITER: Mutex<Option<Box<dyn Write + Send>>> = Mutex::new(None);

/// Returns `true` when an `iotrace` sink is currently installed.
#[inline]
pub fn is_enabled() -> bool {
    IOTRACE_ACTIVE.load(Ordering::Relaxed)
}

/// Opens `path` for writing (creating or truncating it) and installs it as the `IOTRACE` sink
/// (CLI `-iotrace FILE`).
pub fn set_file(path: &str) -> std::io::Result<()> {
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(path)?;
    set_writer(Some(Box::new(file)));
    Ok(())
}

/// Installs (or clears when `None`) a custom `Write` sink for `IOTRACE` lines.
pub fn set_writer(writer: Option<Box<dyn Write + Send>>) {
    let active = writer.is_some();
    let mut guard = IOTRACE_WRITER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    *guard = writer;
    IOTRACE_ACTIVE.store(active, Ordering::Release);
}

/// Clears the active `IOTRACE` sink.
pub fn clear() {
    set_writer(None);
}

/// Emits one `IOTRACE` line (`pager.c` `IOTRACE(...)`) if a sink is active.
pub fn log(args: Arguments<'_>) {
    if !is_enabled() {
        return;
    }
    let mut guard = IOTRACE_WRITER
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(ref mut w) = *guard {
        let _ = w.write_fmt(args);
        let _ = w.flush();
    }
}
