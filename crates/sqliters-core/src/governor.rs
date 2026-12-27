//! Opt-in per-query execution resource governor (`x-resource-governor`, K10-2 / U-D09).
#![forbid(unsafe_code)]

use std::time::Duration;

/// Bounded execution limits enforced on queries executed on a [`crate::Connection`].
///
/// Any `None` field is unlimited. Exceeding `max_vm_steps`, `max_elapsed`, or `max_result_rows`
/// halts the statement cleanly with `ErrorCode::Interrupt`; exceeding `max_memory_bytes` halts
/// with `ErrorCode::NoMem`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct QueryLimits {
    /// Maximum VDBE opcode steps per statement execution.
    pub max_vm_steps: Option<u64>,
    /// Maximum wall-clock duration per statement execution.
    pub max_elapsed: Option<Duration>,
    /// Maximum result rows produced (`OP_ResultRow`) per statement execution.
    pub max_result_rows: Option<u64>,
    /// Maximum query memory growth in bytes during statement execution.
    pub max_memory_bytes: Option<usize>,
}
