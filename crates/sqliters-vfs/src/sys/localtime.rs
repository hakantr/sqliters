//! Platform C runtime boundary for conversion to local civil time.
#![allow(unsafe_code)]

use std::ffi::c_int;
use std::mem::MaybeUninit;

#[repr(C)]
struct BrokenDownTime {
    second: c_int,
    minute: c_int,
    hour: c_int,
    day: c_int,
    month: c_int,
    year: c_int,
    weekday: c_int,
    yearday: c_int,
    daylight_saving: c_int,
    #[cfg(unix)]
    utc_offset: std::ffi::c_long,
    #[cfg(unix)]
    zone: *const std::ffi::c_char,
}

// SAFETY: Standard POSIX `localtime_r(const time_t *, struct tm *)` C ABI declaration;
// callers pass a valid `i64` timestamp pointer and an aligned `BrokenDownTime` buffer.
#[cfg(unix)]
unsafe extern "C" {
    fn localtime_r(time: *const i64, result: *mut BrokenDownTime) -> *mut BrokenDownTime;
}

// SAFETY: Standard Windows CRT `_localtime64_s(struct tm *, const __time64_t *)` C ABI declaration;
// callers pass valid pointers to an aligned `BrokenDownTime` buffer and a 64-bit timestamp.
#[cfg(windows)]
unsafe extern "C" {
    fn _localtime64_s(result: *mut BrokenDownTime, time: *const i64) -> c_int;
}

/// Converts Unix epoch seconds to local year, month, day, hour, minute and second.
pub fn local_time_parts(unix_seconds: i64) -> Option<(i32, u32, u32, u32, u32, u32)> {
    let mut result = MaybeUninit::<BrokenDownTime>::uninit();
    // SAFETY: `unix_seconds` and `result.as_mut_ptr()` are valid, properly aligned pointers
    // matching the C `time_t`/`struct tm` ABI for the duration of the call.
    #[cfg(unix)]
    let success = unsafe { !localtime_r(&unix_seconds, result.as_mut_ptr()).is_null() };
    // SAFETY: `result.as_mut_ptr()` and `&unix_seconds` are valid, properly aligned pointers
    // matching the Windows CRT `_localtime64_s` ABI for the duration of the call.
    #[cfg(windows)]
    let success = unsafe { _localtime64_s(result.as_mut_ptr(), &unix_seconds) == 0 };
    if !success {
        return None;
    }
    // SAFETY: `localtime_r` / `_localtime64_s` succeeded, so all fields of `result` are initialized.
    let result = unsafe { result.assume_init() };
    Some((
        result.year + 1900,
        result.month as u32 + 1,
        result.day as u32,
        result.hour as u32,
        result.minute as u32,
        result.second as u32,
    ))
}
