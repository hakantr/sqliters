//! Port of `src/date.c` (SQLite trunk 5af112c8): the date and time SQL functions
//! `julianday()`, `unixepoch()`, `date()`, `time()`, `datetime()`, `strftime()`, `timediff()`,
//! `current_time`, `current_date` and `current_timestamp`.
//!
//! `sqlite3_context` is [`DateCtx`]: the statement time (`sqlite3StmtCurrentTime`), the
//! `OP_PureFunc` context that `sqlite3NotPureFunc()` checks, and the error result. The
//! functions return `Ok(Value::Null)` when C sets no result.
#![allow(non_snake_case)] // (C's names: Y, M, D, iJD, ...)

use std::cell::Cell;

use sqliters_types::{ErrorCode, Result, SqliteError, TextEncoding, Value};

use crate::functions::VmRuntimeContext;
use crate::printf::{StrAccum, sqlite_printf, str_vappendf};

thread_local! {
    /// `sqlite3GlobalConfig.bLocaltimeFault` (0, 1 or 2; 2 also installs the testfixture's
    /// `xAltLocaltime`, `testLocaltime()` of test1.c).
    static LOCALTIME_FAULT: Cell<i32> = const { Cell::new(0) };
}

/// `sqlite3_test_control(SQLITE_TESTCTRL_LOCALTIME_FAULT, mode)` on the calling thread;
/// returns the previous mode.
#[doc(hidden)]
pub fn set_localtime_fault(mode: i32) -> i32 {
    LOCALTIME_FAULT.with(|fault| fault.replace(mode))
}

/// `DateTime`: a single date and time.
#[derive(Clone, Copy, Default)]
struct DateTime {
    iJD: i64,        // The julian day number times 86400000
    Y: i32,          // Year
    M: i32,          // Month
    D: i32,          // Day
    h: i32,          // Hour
    m: i32,          // Minutes
    tz: i32,         // Timezone offset in minutes
    s: f64,          // Seconds
    validJD: bool,   // True if iJD is valid
    validYMD: bool,  // True if Y,M,D are valid
    validHMS: bool,  // True if h,m,s are valid
    nFloor: i32,     // Days to implement "floor"
    rawS: bool,      // Raw numeric value stored in s
    isError: bool,   // An overflow has occurred
    useSubsec: bool, // Display subsecond precision
    isUtc: bool,     // Time is known to be UTC
    isLocal: bool,   // Time is known to be localtime
}

/// The `sqlite3_context` of a date function.
pub struct DateCtx<'a> {
    rt: &'a VmRuntimeContext,
    /// `pCtx->pFunc->zName`
    func: &'a str,
    /// Set when the function runs as `OP_PureFunc`: "a CHECK constraint", "a generated
    /// column" or "an index".
    pure_location: Option<&'a str>,
    error: Option<String>,
    /// `sqlite3_result_error_toobig()`
    toobig: bool,
    /// `sqlite3_result_error_nomem()`
    nomem: bool,
}

impl<'a> DateCtx<'a> {
    pub fn new(rt: &'a VmRuntimeContext, func: &'a str, pure_location: Option<&'a str>) -> Self {
        Self { rt, func, pure_location, error: None, toobig: false, nomem: false }
    }

    /// `sqlite3NotPureFunc(pCtx)`: false (with the error result set) when the function runs
    /// as `OP_PureFunc`.
    fn not_pure_func(&mut self) -> bool {
        if let Some(z_context) = self.pure_location {
            self.error = Some(format!("non-deterministic use of {}() in {}", self.func, z_context));
            return false;
        }
        true
    }

    /// `sqlite3StmtCurrentTime(p)`: the statement time as julian day times 86400000.
    fn stmt_current_time(&self) -> i64 {
        self.rt.effective_timestamp_ms() + 210_866_760_000_000
    }

    fn result_error(&mut self, msg: &str) {
        self.error = Some(msg.to_owned());
    }

    fn finish(self, v: Value) -> Result<Value> {
        match self.error {
            Some(msg) => Err(SqliteError::new(ErrorCode::Error, msg)),
            None if self.nomem => Err(SqliteError::new(ErrorCode::NoMem, "out of memory")),
            None if self.toobig => Err(SqliteError::new(ErrorCode::TooBig, "string or blob too big")),
            None => Ok(v),
        }
    }
}

/// `sqlite3Isspace()`
fn is_space(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `z[i]`, with the C string's NUL terminator at the end of the slice.
fn at(z: &[u8], i: usize) -> u8 {
    z.get(i).copied().unwrap_or(0)
}

/// The C string `z` (up to its first NUL).
fn cstr(z: &[u8]) -> &[u8] {
    &z[..z.iter().position(|&c| c == 0).unwrap_or(z.len())]
}

/// `sqlite3StrICmp(z, lit)==0`
fn str_eq(z: &[u8], lit: &str) -> bool {
    cstr(z).eq_ignore_ascii_case(lit.as_bytes())
}

/// `sqlite3_strnicmp(z, lit, strlen(lit))==0`
fn starts_with_nocase(z: &[u8], lit: &str) -> bool {
    let z = cstr(z);
    z.len() >= lit.len() && z[..lit.len()].eq_ignore_ascii_case(lit.as_bytes())
}

/// `sqlite3AtoF(z, &r)`
fn atof(z: &[u8]) -> (f64, i32) {
    sqliters_types::fp::sqlite_atof(cstr(z))
}

/// `getDigits(zDate, zFormat, ...)`: convert zDate into one or more integers according to
/// the conversion specifier zFormat (4 characters for each integer converted, except for the
/// last integer which is specified by three characters: number of digits, minimum value,
/// maximum value 'a'..'f', separator). Returns the number of successful conversions.
fn get_digits(z_date: &[u8], z_format: &[u8], out: &mut [i32]) -> usize {
    // The aMx[] array translates the 3rd character of each format spec into a max size:
    //    a   b   c   d   e      f
    const A_MX: [i32; 6] = [12, 14, 24, 31, 59, 14712];
    let mut cnt = 0;
    let mut zi = 0usize;
    let mut fi = 0usize;
    loop {
        let mut n = z_format[fi] - b'0';
        let min = i32::from(z_format[fi + 1] - b'0');
        let max = A_MX[usize::from(z_format[fi + 2] - b'a')];
        let next_c = at(z_format, fi + 3);
        let mut val = 0i32;
        while n > 0 {
            n -= 1;
            if !at(z_date, zi).is_ascii_digit() {
                return cnt;
            }
            val = val * 10 + i32::from(at(z_date, zi) - b'0');
            zi += 1;
        }
        if val < min || val > max || (next_c != 0 && next_c != at(z_date, zi)) {
            return cnt;
        }
        out[cnt] = val;
        zi += 1;
        cnt += 1;
        fi += 4;
        if next_c == 0 {
            return cnt;
        }
    }
}

/// `parseTimezone(zDate, p)`: parse a timezone extension "(+/-)HH:MM" or "Z" on the end of a
/// date-time. Returns true on a parse error. A missing specifier is not an error.
fn parse_timezone(z_date: &[u8], p: &mut DateTime) -> bool {
    let mut z = 0usize;
    while is_space(at(z_date, z)) {
        z += 1;
    }
    p.tz = 0;
    let c = at(z_date, z);
    let sgn = if c == b'-' {
        -1
    } else if c == b'+' {
        1
    } else if c == b'Z' || c == b'z' {
        z += 1;
        p.isLocal = false;
        p.isUtc = true;
        // zulu_time:
        while is_space(at(z_date, z)) {
            z += 1;
        }
        return at(z_date, z) != 0;
    } else {
        return c != 0;
    };
    z += 1;
    let mut v = [0i32; 2];
    if get_digits(&z_date[z.min(z_date.len())..], b"20b:20e", &mut v) != 2 {
        return true;
    }
    let (n_hr, n_mn) = (v[0], v[1]);
    z += 5;
    p.tz = sgn * (n_mn + n_hr * 60);
    if p.tz == 0 {
        // Forum post 2025-09-17T10:12:14z
        p.isLocal = false;
        p.isUtc = true;
    }
    // zulu_time:
    while is_space(at(z_date, z)) {
        z += 1;
    }
    at(z_date, z) != 0
}

/// `parseHhMmSs(zDate, p, bAllowTZ)`: parse times of the form HH:MM or HH:MM:SS or
/// HH:MM:SS.FFFF. Returns true on a parsing error.
fn parse_hh_mm_ss(z_date: &[u8], p: &mut DateTime, b_allow_tz: bool) -> bool {
    let mut v = [0i32; 2];
    if get_digits(z_date, b"20c:20e", &mut v) != 2 {
        return true;
    }
    let (h, m) = (v[0], v[1]);
    let mut z = 5usize;
    let s: i32;
    let mut ms = 0.0f64;
    if at(z_date, z) == b':' {
        z += 1;
        let mut sv = [0i32; 1];
        if get_digits(&z_date[z.min(z_date.len())..], b"20e", &mut sv) != 1 {
            return true;
        }
        s = sv[0];
        z += 2;
        if at(z_date, z) == b'.' && at(z_date, z + 1).is_ascii_digit() {
            let mut r_scale = 1.0f64;
            z += 1;
            while at(z_date, z).is_ascii_digit() {
                ms = ms * 10.0 + f64::from(at(z_date, z) - b'0');
                r_scale *= 10.0;
                z += 1;
            }
            ms /= r_scale;
            // Truncate to avoid problems with sub-milliseconds rounding.
            // https://sqlite.org/forum/forumpost/766a2c9231
            if ms > 0.999 {
                ms = 0.999;
            }
        }
    } else {
        s = 0;
    }
    if h == 24 && (m != 0 || s != 0 || ms != 0.0) {
        return true;
    }
    p.validJD = false;
    p.rawS = false;
    p.validHMS = true;
    p.h = h;
    p.m = m;
    p.s = f64::from(s) + ms;
    // (trunk 99d1584) "if( !bAllowTZ && zDate[0] ) return 1;"
    if !b_allow_tz {
        // 082dea3: allow whitespace after a time shift, even if the TZ is disallowed
        while is_space(at(z_date, z)) {
            z += 1;
        }
        if at(z_date, z) != 0 {
            return true;
        }
    }
    parse_timezone(&z_date[z.min(z_date.len())..], p)
}

/// `datetimeError(p)`: put the DateTime object into its error state.
fn datetime_error(p: &mut DateTime) {
    *p = DateTime { isError: true, ..DateTime::default() };
}

/// `computeJD(p)`: convert from YYYY-MM-DD HH:MM:SS to julian day (Gregorian calendar,
/// Meeus page 61).
fn compute_jd(p: &mut DateTime) {
    if p.validJD {
        return;
    }
    let (mut Y, mut M, D);
    if p.validYMD {
        Y = p.Y;
        M = p.M;
        D = p.D;
    } else {
        Y = 2000; // If no YMD specified, assume 2000-Jan-01
        M = 1;
        let mut d = 1;
        if p.validHMS && p.h == 24 {
            p.h = 0;
            d = 2;
        }
        D = d;
    }
    if !(-4713..=9999).contains(&Y) || p.rawS {
        datetime_error(p);
        return;
    }
    if M <= 2 {
        Y -= 1;
        M += 12;
    }
    let A = (Y + 4800) / 100;
    let B = 38 - A + (A / 4);
    let X1 = 36525 * (Y + 4716) / 100;
    let X2 = 306001 * (M + 1) / 10000;
    p.iJD = ((f64::from(X1 + X2 + D + B) - 1524.5) * 86_400_000.0) as i64;
    p.validJD = true;
    if p.validHMS {
        p.iJD += i64::from(p.h * 3_600_000 + p.m * 60_000) + (p.s * 1000.0 + 0.5) as i64;
        if p.tz != 0 {
            p.iJD -= i64::from(p.tz * 60_000);
            p.validYMD = false;
            p.validHMS = false;
            p.tz = 0;
            p.isUtc = true;
            p.isLocal = false;
        }
    }
}

/// `daysOfMonth(Y, M)`
fn days_of_month(Y: i32, M: i32) -> i32 {
    if (1i32.wrapping_shl(M as u32)) & 0x15aa != 0 {
        31
    } else if M != 2 {
        30
    } else if Y % 4 == 0 && (Y % 100 != 0 || Y % 400 == 0) {
        29
    } else {
        28
    }
}

/// `computeFloor(p)`: the number of days of day-of-month overflow.
fn compute_floor(p: &mut DateTime) {
    let mx_d = days_of_month(p.Y, p.M);
    p.nFloor = if p.D > mx_d { p.D - mx_d } else { 0 };
}

/// `parseYyyyMmDd(zDate, p)`: parse dates of the form YYYY-MM-DD HH:MM:SS.FFF,
/// YYYY-MM-DD HH:MM:SS, YYYY-MM-DD HH:MM or YYYY-MM-DD. Returns true if the input string is
/// not a well-formed date.
fn parse_yyyy_mm_dd(z_date: &[u8], p: &mut DateTime) -> bool {
    let (z0, neg) = if at(z_date, 0) == b'-' { (1usize, true) } else { (0usize, false) };
    let z_date = &z_date[z0.min(z_date.len())..];
    let mut v = [0i32; 3];
    if get_digits(z_date, b"40f-21a-21d", &mut v) != 3 {
        return true;
    }
    let (mut Y, mut M, mut D) = (v[0], v[1], v[2]);
    if neg {
        Y = -Y; // (trunk 3bce126)
    }
    let mut z = 10usize;
    while is_space(at(z_date, z)) || at(z_date, z) == b'T' {
        z += 1;
    }
    let tail = &z_date[z.min(z_date.len())..];
    if !parse_hh_mm_ss(tail, p, true) {
        if p.h == 24 {
            let mx_d = days_of_month(Y, M);
            p.h = 0;
            D += 1;
            if D > mx_d {
                D -= mx_d;
                M += 1;
                if M > 12 {
                    M = 1;
                    Y += 1;
                }
            }
        }
    } else if at(tail, 0) == 0 {
        p.validHMS = false;
    } else {
        return true;
    }
    p.validJD = false;
    p.validYMD = true;
    p.Y = Y;
    p.M = M;
    p.D = D;
    compute_floor(p);
    if p.tz != 0 {
        compute_jd(p);
    }
    false
}

/// `setDateTimeToCurrent(context, p)`: set the time to the current time reported by the VFS.
/// Returns true on an error.
fn set_date_time_to_current(ctx: &DateCtx, p: &mut DateTime) -> bool {
    p.iJD = ctx.stmt_current_time();
    if p.iJD > 0 {
        p.validJD = true;
        p.isUtc = true;
        p.isLocal = false;
        clear_ymd_hms_tz(p);
        false
    } else {
        true
    }
}

/// `setRawDateNumber(p, r)`: r might be a julian day number or the number of seconds since
/// 1970.
fn set_raw_date_number(p: &mut DateTime, r: f64) {
    p.s = r;
    p.rawS = true;
    if (0.0..5_373_484.5).contains(&r) {
        p.iJD = (r * 86_400_000.0 + 0.5) as i64;
        p.validJD = true;
    }
}

/// `parseDateOrTime(context, zDate, p)`: parse the given string into a julian day number.
/// Returns true on an error.
fn parse_date_or_time(ctx: &mut DateCtx, z_date: &[u8], p: &mut DateTime) -> bool {
    if !parse_yyyy_mm_dd(z_date, p) {
        return false;
    } else if !parse_hh_mm_ss(z_date, p, true) {
        return false;
    } else if str_eq(z_date, "now") && ctx.not_pure_func() {
        return set_date_time_to_current(ctx, p);
    } else {
        let (r, rc) = atof(z_date);
        if rc > 0 {
            set_raw_date_number(p, r);
            return false;
        } else if (str_eq(z_date, "subsec") || str_eq(z_date, "subsecond")) && ctx.not_pure_func() {
            p.useSubsec = true;
            return set_date_time_to_current(ctx, p);
        }
    }
    true
}

/// The julian day number for 9999-12-31 23:59:59.999 times 86400000.
const INT_464269060799999: i64 = (0x1a640_i64 << 32) | 0x1072fdff;

/// `validJulianDay(iJD)`
fn valid_julian_day(i_jd: i64) -> bool {
    (0..=INT_464269060799999).contains(&i_jd)
}

/// `computeYMD(p)`: compute the Year, Month, and Day from the julian day number.
fn compute_ymd(p: &mut DateTime) {
    if p.validYMD {
        return;
    }
    if !p.validJD && p.validHMS {
        // date.c:498 (trunk 38a4bb5): time-only value with no date defaults to 2000-01-01
        // and must have its julian day computed (including any timezone offset) before
        // computing YMD.
        compute_jd(p);
    }
    if !p.validJD {
        p.Y = 2000;
        p.M = 1;
        p.D = 1;
    } else if !valid_julian_day(p.iJD) {
        datetime_error(p);
        return;
    } else {
        let Z = ((p.iJD + 43_200_000) / 86_400_000) as i32;
        let alpha = ((f64::from(Z) + 32044.75) / 36524.25) as i32 - 52;
        let A = Z + 1 + alpha - ((alpha + 100) / 4) + 25;
        let B = A + 1524;
        let C = ((f64::from(B) - 122.1) / 365.25) as i32;
        let D = (36525 * (C & 32767)) / 100;
        let E = (f64::from(B - D) / 30.6001) as i32;
        let X1 = (30.6001 * f64::from(E)) as i32;
        p.D = B - D - X1;
        p.M = if E < 14 { E - 1 } else { E - 13 };
        p.Y = if p.M > 2 { C - 4716 } else { C - 4715 };
    }
    p.validYMD = true;
}

/// `computeHMS(p)`: compute the Hour, Minute, and Seconds from the julian day number.
fn compute_hms(p: &mut DateTime) {
    if p.validHMS {
        return;
    }
    compute_jd(p);
    let day_ms = ((p.iJD + 43_200_000) % 86_400_000) as i32;
    p.s = f64::from(day_ms % 60_000) / 1000.0;
    let day_min = day_ms / 60_000;
    p.m = day_min % 60;
    p.h = day_min / 60;
    p.rawS = false;
    p.validHMS = true;
}

/// `computeYMD_HMS(p)`
fn compute_ymd_hms(p: &mut DateTime) {
    compute_ymd(p);
    compute_hms(p);
}

/// `clearYMD_HMS_TZ(p)`
fn clear_ymd_hms_tz(p: &mut DateTime) {
    p.validYMD = false;
    p.validHMS = false;
    p.tz = 0;
}

/// `struct tm` fields that date.c reads.
#[derive(Default)]
struct Tm {
    tm_year: i32,
    tm_mon: i32,
    tm_mday: i32,
    tm_hour: i32,
    tm_min: i32,
    tm_sec: i32,
}

/// `testLocaltime(aliasT, aliasTM)` (test1.c): the testfixture's `xAltLocaltime`. Times are
/// 30 minutes later on odd days and 30 minutes earlier on even days; 2000-05-29 14:16:00
/// fails.
fn test_localtime(t: i64, p_tm: &mut Tm) -> bool {
    let alt_t = if (t / 86400) & 1 != 0 { t + 1800 } else { t - 1800 };
    let i_jd = alt_t + 210_866_760_000;
    let Z = ((i_jd + 43200) / 86400) as i32;
    let mut A = ((f64::from(Z) - 1867216.25) / 36524.25) as i32;
    A = Z + 1 + A - (A / 4);
    let B = A + 1524;
    let C = ((f64::from(B) - 122.1) / 365.25) as i32;
    let D = (36525 * (C & 32767)) / 100;
    let E = (f64::from(B - D) / 30.6001) as i32;
    let X1 = (30.6001 * f64::from(E)) as i32;
    p_tm.tm_mday = B - D - X1;
    p_tm.tm_mon = if E < 14 { E - 2 } else { E - 14 };
    p_tm.tm_year = (if p_tm.tm_mon > 1 { C - 4716 } else { C - 4715 }) - 1900;
    let S = ((i_jd + 43200) % 86400) as i32;
    p_tm.tm_hour = S / 3600;
    p_tm.tm_min = (S / 60) % 60;
    p_tm.tm_sec = S % 60;
    t == 959_609_760 // Special case: 2000-05-29 14:16:00 fails
}

/// `osLocaltime(t, pTm)`: `localtime_r()`; true on any kind of error. With
/// `bLocaltimeFault` set it fails, or calls `xAltLocaltime` (mode 2).
fn os_localtime(ctx: &DateCtx, t: i64, p_tm: &mut Tm) -> bool {
    let fault = if ctx.rt.enable_test_functions { LOCALTIME_FAULT.with(Cell::get) } else { 0 };
    if fault != 0 {
        if fault == 2 {
            return test_localtime(t, p_tm);
        }
        return true;
    }
    match sqliters_vfs::local_time_parts(t) {
        Some((year, month, day, hour, minute, second)) => {
            p_tm.tm_year = year - 1900;
            p_tm.tm_mon = month as i32 - 1;
            p_tm.tm_mday = day as i32;
            p_tm.tm_hour = hour as i32;
            p_tm.tm_min = minute as i32;
            p_tm.tm_sec = second as i32;
            false
        }
        None => true,
    }
}

/// `toLocaltime(p, pCtx)`: assuming the input DateTime is UTC, move it to its localtime
/// equivalent. Returns true (SQLITE_ERROR, with the error result set) on an error.
fn to_localtime(p: &mut DateTime, ctx: &mut DateCtx) -> bool {
    let mut s_local = Tm::default();
    compute_jd(p);
    if !valid_julian_day(p.iJD) {
        // There is no local time for a date that is out of range (trunk 00f330b, date.c:650)
        datetime_error(p);
        return false;
    }
    let i_year_diff;
    let t;
    if p.iJD < 2_108_667_600 * 100_000 /* 1970-01-01 */ || p.iJD > 2_130_141_456 * 100_000
    /* 2038-01-18 */
    {
        // The localtime_r() C function normally only works for years between 1970 and 2037.
        // For dates outside this range, SQLite attempts to map the year into an equivalent
        // year within this range, do the calculation, then map the year back.
        let mut x = *p;
        compute_ymd_hms(&mut x);
        i_year_diff = (2000 + x.Y % 4) - x.Y;
        x.Y += i_year_diff;
        x.validJD = false;
        compute_jd(&mut x);
        t = x.iJD / 1000 - 21_086_676 * 10_000;
    } else {
        i_year_diff = 0;
        t = p.iJD / 1000 - 21_086_676 * 10_000;
    }
    if os_localtime(ctx, t, &mut s_local) {
        ctx.result_error("local time unavailable");
        return true;
    }
    p.Y = s_local.tm_year + 1900 - i_year_diff;
    p.M = s_local.tm_mon + 1;
    p.D = s_local.tm_mday;
    p.h = s_local.tm_hour;
    p.m = s_local.tm_min;
    p.s = f64::from(s_local.tm_sec) + (p.iJD % 1000) as f64 * 0.001;
    p.validYMD = true;
    p.validHMS = true;
    p.validJD = false;
    p.rawS = false;
    p.tz = 0;
    p.isError = false;
    false
}

/// `aXformType[]`: the transformations "NNN days" etc. (nName, zName, rLimit, rXform); the
/// limits and constants are C `float`s.
const A_XFORM_TYPE: [(usize, &str, f32, f32); 6] = [
    (6, "second", 4.6427e+14, 1.0),
    (6, "minute", 7.7379e+12, 60.0),
    (4, "hour", 1.2897e+11, 3600.0),
    (3, "day", 5373485.0, 86400.0),
    (5, "month", 176546.0, 2592000.0),
    (4, "year", 14713.0, 31536000.0),
];

/// `autoAdjustDate(p)`: if the DateTime p is raw number, try to figure out if it is a julian
/// day number of a unix timestamp.
fn auto_adjust_date(p: &mut DateTime) {
    if !p.rawS || p.validJD {
        p.rawS = false;
    } else if p.s >= (-21_086_676_i64 * 10_000) as f64 // -4713-11-24 12:00:00
        && p.s <= ((25_340_230_i64 * 10_000) + 799) as f64
    // 9999-12-31 23:59:59
    {
        let r = p.s * 1000.0 + 210_866_760_000_000.0;
        clear_ymd_hms_tz(p);
        p.iJD = (r + 0.5) as i64;
        p.validJD = true;
        p.rawS = false;
    }
}

/// `parseModifier(pCtx, z, n, p, idx)`: process a modifier to a date-time stamp. Returns
/// true on any kind of error; an error in a system call (localtime()) also sets the error
/// result.
fn parse_modifier(ctx: &mut DateCtx, z_in: &[u8], p: &mut DateTime, idx: usize) -> bool {
    let mut z = cstr(z_in);
    let mut rc = true;
    match at(z, 0).to_ascii_lowercase() {
        b'a' => {
            // auto: if rawS is available, then interpret as a julian day number, or a unix
            // timestamp, depending on its magnitude.
            if str_eq(z, "auto") {
                if idx > 1 {
                    return true; // IMP: R-33611-57934
                }
                auto_adjust_date(p);
                rc = false;
            }
        }
        b'c' => {
            // ceiling: resolve day-of-month overflow by rolling forward into the next month.
            if str_eq(z, "ceiling") {
                compute_jd(p);
                clear_ymd_hms_tz(p);
                rc = false;
                p.nFloor = 0;
            }
        }
        b'e' => {
            // end of day / end of month / end of year
            if !starts_with_nocase(z, "end of ") {
                return rc;
            }
            if !p.validJD && !p.validYMD && !p.validHMS {
                return rc;
            }
            z = &z[7..];
            compute_ymd(p);
            p.validHMS = true;
            p.h = 23;
            p.m = 59;
            p.s = 59.999;
            p.rawS = false;
            p.tz = 0;
            p.validJD = false;
            if str_eq(z, "month") {
                // Set the day directly, as the first day of the next month is out of range
                // for December of 9999 (trunk cd8fdd9, date.c:823).
                p.D = days_of_month(p.Y, p.M);
                p.nFloor = 0;
                rc = false;
            } else if str_eq(z, "year") {
                p.M = 12;
                p.D = 31;
                p.nFloor = 0;
                rc = false;
            } else if str_eq(z, "day") {
                rc = false;
            }
        }
        b'f' => {
            // floor: resolve day-of-month overflow by rolling back to the end of the
            // previous month.
            if str_eq(z, "floor") {
                compute_jd(p);
                p.iJD -= i64::from(p.nFloor * 86_400_000);
                p.nFloor = 0;
                clear_ymd_hms_tz(p);
                rc = false;
            }
        }
        b'j' => {
            // julianday: always interpret the prior number as a julian-day value.
            if str_eq(z, "julianday") {
                if idx > 1 {
                    return true; // IMP: R-31176-64601
                }
                if p.validJD && p.rawS {
                    rc = false;
                    p.rawS = false;
                }
            }
        }
        b'l' => {
            // localtime: assuming the current time value is UTC, shift it to show local time.
            if sqliters_types::omit::has_localtime()
                && str_eq(z, "localtime")
                && ctx.not_pure_func()
            {
                rc = if p.isLocal { false } else { to_localtime(p, ctx) };
                p.isUtc = false;
                p.isLocal = true;
            }
        }
        b'u' => {
            // unixepoch: treat the current value of p->s as the number of seconds since 1970.
            if str_eq(z, "unixepoch") && p.rawS {
                if idx > 1 {
                    return true; // IMP: R-49255-55373
                }
                let r = p.s * 1000.0 + 210_866_760_000_000.0;
                if (0.0..464_269_060_800_000.0).contains(&r) {
                    clear_ymd_hms_tz(p);
                    p.iJD = (r + 0.5) as i64;
                    p.validJD = true;
                    p.rawS = false;
                    rc = false;
                }
            } else if str_eq(z, "utc") && ctx.not_pure_func() {
                if !p.isUtc {
                    // (trunk 97ce088) the utc modifier does not cancel subsec
                    let use_subsec = p.useSubsec;
                    compute_jd(p);
                    let i_orig_jd = p.iJD; // Original localtime
                    let mut i_guess = i_orig_jd; // Guess at the corresponding utc time
                    let mut cnt = 0; // Safety to prevent infinite loop
                    let mut i_err = 0i64; // Guess is off by this much
                    loop {
                        let mut new = DateTime::default();
                        i_guess -= i_err;
                        new.iJD = i_guess;
                        new.validJD = true;
                        if to_localtime(&mut new, ctx) {
                            return true;
                        }
                        if new.isError {
                            datetime_error(p);
                            return false;
                        }
                        compute_jd(&mut new);
                        i_err = new.iJD - i_orig_jd;
                        let again = i_err != 0 && cnt < 3;
                        cnt += 1;
                        if !again {
                            break;
                        }
                    }
                    *p = DateTime::default();
                    p.iJD = i_guess;
                    p.validJD = true;
                    p.isUtc = true;
                    p.isLocal = false;
                    p.useSubsec = use_subsec;
                }
                rc = false;
            }
        }
        b'w' => {
            // weekday N: move the date forward (N>=0) or backward (N<=-0) to the same time on
            // the next/previous occurrence of weekday abs(N).
            if starts_with_nocase(z, "weekday ") {
                let (r, arc) = atof(&z[8..]);
                if arc > 0 && (-6.0..=6.0).contains(&r) && {
                    let n = r as i32;
                    crate::vdbemem::sqlite3_real_same_as_int(r, i64::from(n))
                } {
                    let mut n = r as i32;
                    compute_ymd_hms(p);
                    p.tz = 0;
                    p.validJD = false;
                    compute_jd(p);
                    let mut Z = ((p.iJD + 129_600_000) / 86_400_000) % 7;
                    if n < 0 {
                        n = -n;
                    }
                    if Z != i64::from(n) {
                        if Z > i64::from(n) {
                            Z -= 7;
                        }
                        p.iJD += (i64::from(n) - Z) * 86_400_000;
                        // date.c:980 (trunk eb562fa): check leading sign after skipping spaces,
                        // not any '-' anywhere in the string (e.g. 'weekday 1e-0').
                        let first_non_space = z[8..].iter().copied().find(|&c| !is_space(c));
                        if first_non_space == Some(b'-') {
                            p.iJD -= 7 * 86_400_000;
                        }
                    }
                    clear_ymd_hms_tz(p);
                    p.nFloor = 0;
                    rc = false;
                }
            }
        }
        b's' => {
            // start of day / start of month / start of year; subsec / subsecond
            if !starts_with_nocase(z, "start of ") {
                if str_eq(z, "subsec") || str_eq(z, "subsecond") {
                    p.useSubsec = true;
                    rc = false;
                }
                return rc;
            }
            if !p.validJD && !p.validYMD && !p.validHMS {
                return rc;
            }
            z = &z[9..];
            compute_ymd(p);
            p.validHMS = true;
            p.h = 0;
            p.m = 0;
            p.s = 0.0;
            p.rawS = false;
            p.tz = 0;
            p.validJD = false;
            if str_eq(z, "month") {
                p.D = 1;
                p.nFloor = 0;
                rc = false;
            } else if str_eq(z, "year") {
                p.M = 1;
                p.D = 1;
                p.nFloor = 0;
                rc = false;
            } else if str_eq(z, "day") {
                rc = false;
            }
        }
        b'+' | b'-' | b'0'..=b'9' => {
            rc = parse_modifier_number(z, p);
        }
        _ => {}
    }
    rc
}

/// The `case '+': case '-': case '0': ... case '9':` arm of `parseModifier()`: "+NNN days",
/// "(+|-)YYYY-MM-DD [HH:MM]" and "(+|-)HH:MM:SS.FFF". Returns rc.
fn parse_modifier_number(z_in: &[u8], p: &mut DateTime) -> bool {
    let mut z = z_in;
    let mut z2: &[u8] = z;
    let z0 = at(z, 0);
    let mut n = 1usize;
    while at(z, n) != 0 {
        if at(z, n) == b':' {
            break;
        }
        if is_space(at(z, n)) {
            break;
        }
        if at(z, n) == b'-' {
            let mut y = [0i32; 1];
            if n == 5 && get_digits(&z[1..], b"40f", &mut y) == 1 {
                break;
            }
            if n == 6 && get_digits(&z[1..], b"50f", &mut y) == 1 {
                break;
            }
        }
        n += 1;
    }
    // zCopy = sqlite3DbStrNDup(db, z, n); rx = sqlite3AtoF(zCopy, &r)<=0;
    let (mut r, arc) = atof(&z[..n.min(z.len())]);
    if arc <= 0 {
        return true;
    }
    let mut z2_is_z = true;
    if at(z, n) == b'-' {
        // A modifier of the form (+|-)YYYY-MM-DD adds or subtracts the specified number of
        // years, months, and days. MM is limited to the range 0-11 and DD is limited to 0-30.
        if z0 != b'+' && z0 != b'-' {
            return true; // Must start with +/-
        }
        let mut v = [0i32; 3];
        if n == 5 {
            if get_digits(&z[1..], b"40f-20a-20d", &mut v) != 3 {
                return true;
            }
        } else {
            if get_digits(&z[1..], b"50f-20a-20d", &mut v) != 3 {
                return true;
            }
            z = &z[1..];
        }
        let (Y, M, mut D) = (v[0], v[1], v[2]);
        if M >= 12 {
            return true; // M range 0..11
        }
        if D >= 31 {
            return true; // D range 0..30
        }
        compute_ymd_hms(p);
        p.validJD = false;
        if z0 == b'-' {
            p.Y -= Y;
            p.M -= M;
            D = -D;
        } else {
            p.Y += Y;
            p.M += M;
        }
        let x = if p.M > 0 { (p.M - 1) / 12 } else { (p.M - 12) / 12 };
        p.Y += x;
        p.M -= x * 12;
        compute_floor(p);
        compute_jd(p);
        p.validHMS = false;
        p.validYMD = false;
        p.iJD += i64::from(D) * 86_400_000;
        if at(z, 11) == 0 {
            return false;
        }
        let mut hm = [0i32; 2];
        if is_space(at(z, 11)) && get_digits(&z[12.min(z.len())..], b"20c:20e", &mut hm) == 2 {
            z2 = &z[12..];
            z2_is_z = false;
            n = 2;
        } else {
            return true;
        }
    }
    if at(z2, n) == b':' {
        // A modifier of the form (+|-)HH:MM:SS.FFF adds (or subtracts) the specified number
        // of hours, minutes, seconds, and fractional seconds to the time. The ".FFF" may be
        // omitted. The ":SS.FFF" may be omitted.
        //
        // bTimeOnly: this is not the HH:MM tail of a +/-YYYY-MM-DD HH:MM shift, whose own
        // nFloor must survive (e0fe679e7c)
        let b_time_only = z2_is_z;
        if !at(z2, 0).is_ascii_digit() {
            z2 = &z2[1..];
        }
        let mut tx = DateTime::default();
        if parse_hh_mm_ss(z2, &mut tx, false) {
            return true; // HH:MM:SS.FFF failed to parse
        }
        let is24hr = tx.h == 24; // 1 for a shift of exactly 24:00
        compute_jd(&mut tx);
        tx.iJD -= 43_200_000;
        let day = tx.iJD / 86_400_000;
        tx.iJD -= day * 86_400_000;
        if is24hr {
            tx.iJD += 86_400_000;
        }
        if z0 == b'-' {
            tx.iJD = -tx.iJD;
        }
        compute_jd(p);
        clear_ymd_hms_tz(p);
        p.iJD += tx.iJD;
        if b_time_only {
            p.nFloor = 0;
        }
        return false;
    }

    // If control reaches this point, it means the transformation is one of the forms like
    // "+NNN days".
    let mut zu = &z[n.min(z.len())..];
    while is_space(at(zu, 0)) {
        zu = &zu[1..];
    }
    let mut n = cstr(zu).len();
    if !(3..=10).contains(&n) {
        return true;
    }
    if zu[n - 1].to_ascii_lowercase() == b's' {
        n -= 1;
    }
    compute_jd(p);
    let mut rc = true;
    let r_rounder = if r < 0.0 { -0.5 } else { 0.5 };
    p.nFloor = 0;
    for (i, &(n_name, z_name, r_limit, r_xform)) in A_XFORM_TYPE.iter().enumerate() {
        let r_limit = f64::from(r_limit);
        if n_name == n && z_name.as_bytes().eq_ignore_ascii_case(&zu[..n]) && r > -r_limit && r < r_limit {
            match i {
                4 => {
                    // Special processing to add months
                    compute_ymd_hms(p);
                    p.M += r as i32;
                    let x = if p.M > 0 { (p.M - 1) / 12 } else { (p.M - 12) / 12 };
                    p.Y += x;
                    p.M -= x * 12;
                    compute_floor(p);
                    p.validJD = false;
                    r -= f64::from(r as i32);
                }
                5 => {
                    // Special processing to add years
                    let y = r as i32;
                    compute_ymd_hms(p);
                    p.Y += y;
                    compute_floor(p);
                    p.validJD = false;
                    r -= f64::from(r as i32);
                }
                _ => {}
            }
            compute_jd(p);
            p.iJD += (r * 1000.0 * f64::from(r_xform) + r_rounder) as i64;
            rc = false;
            break;
        }
    }
    clear_ymd_hms_tz(p);
    rc
}

/// `sqlite3_value_text(pVal)` of a date function argument: None for NULL. A BLOB is taken
/// as text in the database encoding.
fn value_text(v: &Value, encoding: TextEncoding) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Text(t) => Some(t.as_bytes().to_vec()),
        Value::Blob(b) => Some(if encoding == TextEncoding::Utf8 {
            b.clone()
        } else {
            encoding.decode_bytes(b).into_bytes()
        }),
        other => Some(other.to_text_lossy().into_bytes()),
    }
}

/// `isDate(context, argc, argv, p)`: process time function arguments. argv[0] is a date-time
/// stamp, argv[1] and following are modifiers. Returns true on any error. With no argument
/// the time is "now".
fn is_date(ctx: &mut DateCtx, argv: &[Value], p: &mut DateTime) -> bool {
    *p = DateTime::default();
    if argv.is_empty() {
        if !ctx.not_pure_func() {
            return true;
        }
        return set_date_time_to_current(ctx, p);
    }
    match &argv[0] {
        Value::Real(r) => set_raw_date_number(p, *r),
        Value::Integer(i) => set_raw_date_number(p, *i as f64),
        v => {
            let Some(z) = value_text(v, ctx.rt.text_encoding) else { return true };
            if parse_date_or_time(ctx, &z, p) {
                return true;
            }
        }
    }
    for (i, arg) in argv.iter().enumerate().skip(1) {
        let Some(z) = value_text(arg, ctx.rt.text_encoding) else { return true };
        if parse_modifier(ctx, &z, p, i) {
            return true;
        }
        if p.isError {
            return true;
        }
    }
    compute_jd(p);
    if p.isError || !valid_julian_day(p.iJD) {
        return true;
    }
    // (trunk 781d8c5) "Make sure a YYYY-MM-DD is normalized. Example: 2023-02-31 ->
    // 2023-03-03", for any number of arguments
    if p.validYMD && p.D > 28 {
        p.validYMD = false;
    }
    false
}

/// `'0' + v` as C stores it in a `char`.
fn digit(v: i32) -> u8 {
    (i32::from(b'0') + v) as u8
}

fn text(bytes: Vec<u8>) -> Value {
    Value::Text(match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    })
}

/// `sqlite3_str_appendf(pRes, fmt, ...)`
fn appendf(out: &mut Vec<u8>, fmt: &str, args: &[Value]) {
    if let Ok(b) = sqlite_printf(fmt.as_bytes(), args) {
        out.extend_from_slice(&b);
    }
}

/// `julianday(TIMESTRING, MOD, MOD, ...)`
fn julianday_func(ctx: &mut DateCtx, argv: &[Value]) -> Value {
    let mut x = DateTime::default();
    if !is_date(ctx, argv, &mut x) {
        compute_jd(&mut x);
        return Value::real(x.iJD as f64 / 86_400_000.0);
    }
    Value::Null
}

/// `unixepoch(TIMESTRING, MOD, MOD, ...)`
fn unixepoch_func(ctx: &mut DateCtx, argv: &[Value]) -> Value {
    let mut x = DateTime::default();
    if !is_date(ctx, argv, &mut x) {
        compute_jd(&mut x);
        if x.useSubsec {
            return Value::real((x.iJD - 21_086_676 * 10_000_000) as f64 / 1000.0);
        }
        return Value::Integer(x.iJD / 1000 - 21_086_676 * 10_000);
    }
    Value::Null
}

/// `datetime(TIMESTRING, MOD, MOD, ...)`: YYYY-MM-DD HH:MM:SS
fn datetime_func(ctx: &mut DateCtx, argv: &[Value]) -> Value {
    let mut x = DateTime::default();
    if is_date(ctx, argv, &mut x) {
        return Value::Null;
    }
    let mut z_buf = [0u8; 32];
    compute_ymd_hms(&mut x);
    let Y = if x.Y < 0 { -x.Y } else { x.Y };
    z_buf[1] = digit((Y / 1000) % 10);
    z_buf[2] = digit((Y / 100) % 10);
    z_buf[3] = digit((Y / 10) % 10);
    z_buf[4] = digit(Y % 10);
    z_buf[5] = b'-';
    z_buf[6] = digit((x.M / 10) % 10);
    z_buf[7] = digit(x.M % 10);
    z_buf[8] = b'-';
    z_buf[9] = digit((x.D / 10) % 10);
    z_buf[10] = digit(x.D % 10);
    z_buf[11] = b' ';
    z_buf[12] = digit((x.h / 10) % 10);
    z_buf[13] = digit(x.h % 10);
    z_buf[14] = b':';
    z_buf[15] = digit((x.m / 10) % 10);
    z_buf[16] = digit(x.m % 10);
    z_buf[17] = b':';
    let n;
    if x.useSubsec {
        let s = (1000.0 * x.s + 0.5) as i32;
        z_buf[18] = digit((s / 10000) % 10);
        z_buf[19] = digit((s / 1000) % 10);
        z_buf[20] = b'.';
        z_buf[21] = digit((s / 100) % 10);
        z_buf[22] = digit((s / 10) % 10);
        z_buf[23] = digit(s % 10);
        n = 24;
    } else {
        let s = x.s as i32;
        z_buf[18] = digit((s / 10) % 10);
        z_buf[19] = digit(s % 10);
        n = 20;
    }
    if x.Y < 0 {
        z_buf[0] = b'-';
        text(z_buf[..n].to_vec())
    } else {
        text(z_buf[1..n].to_vec())
    }
}

/// `time(TIMESTRING, MOD, MOD, ...)`: HH:MM:SS
fn time_func(ctx: &mut DateCtx, argv: &[Value]) -> Value {
    let mut x = DateTime::default();
    if is_date(ctx, argv, &mut x) {
        return Value::Null;
    }
    let mut z_buf = [0u8; 16];
    compute_hms(&mut x);
    z_buf[0] = digit((x.h / 10) % 10);
    z_buf[1] = digit(x.h % 10);
    z_buf[2] = b':';
    z_buf[3] = digit((x.m / 10) % 10);
    z_buf[4] = digit(x.m % 10);
    z_buf[5] = b':';
    let n;
    if x.useSubsec {
        let s = (1000.0 * x.s + 0.5) as i32;
        z_buf[6] = digit((s / 10000) % 10);
        z_buf[7] = digit((s / 1000) % 10);
        z_buf[8] = b'.';
        z_buf[9] = digit((s / 100) % 10);
        z_buf[10] = digit((s / 10) % 10);
        z_buf[11] = digit(s % 10);
        n = 12;
    } else {
        let s = x.s as i32;
        z_buf[6] = digit((s / 10) % 10);
        z_buf[7] = digit(s % 10);
        n = 8;
    }
    text(z_buf[..n].to_vec())
}

/// `date(TIMESTRING, MOD, MOD, ...)`: YYYY-MM-DD
fn date_func(ctx: &mut DateCtx, argv: &[Value]) -> Value {
    let mut x = DateTime::default();
    if is_date(ctx, argv, &mut x) {
        return Value::Null;
    }
    let mut z_buf = [0u8; 16];
    compute_ymd(&mut x);
    let Y = if x.Y < 0 { -x.Y } else { x.Y };
    z_buf[1] = digit((Y / 1000) % 10);
    z_buf[2] = digit((Y / 100) % 10);
    z_buf[3] = digit((Y / 10) % 10);
    z_buf[4] = digit(Y % 10);
    z_buf[5] = b'-';
    z_buf[6] = digit((x.M / 10) % 10);
    z_buf[7] = digit(x.M % 10);
    z_buf[8] = b'-';
    z_buf[9] = digit((x.D / 10) % 10);
    z_buf[10] = digit(x.D % 10);
    if x.Y < 0 {
        z_buf[0] = b'-';
        text(z_buf[..11].to_vec())
    } else {
        text(z_buf[1..11].to_vec())
    }
}

/// `daysAfterJan01(pDate)`: the zero-based day number for the current year.
fn days_after_jan01(p_date: &DateTime) -> i32 {
    let mut jan01 = *p_date;
    jan01.validJD = false;
    jan01.M = 1;
    jan01.D = 1;
    compute_jd(&mut jan01);
    ((p_date.iJD - jan01.iJD + 43_200_000) / 86_400_000) as i32
}

/// `daysAfterMonday(pDate)`: 0=Monday, 1=Tuesday, ..., 6=Sunday.
fn days_after_monday(p_date: &DateTime) -> i32 {
    (((p_date.iJD + 43_200_000) / 86_400_000) % 7) as i32
}

/// `daysAfterSunday(pDate)`: 0=Sunday, 1=Monday, ..., 6=Saturday.
fn days_after_sunday(p_date: &DateTime) -> i32 {
    (((p_date.iJD + 129_600_000) / 86_400_000) % 7) as i32
}

/// `appendYear(pStr, Y)` (trunk cc269bf): the year as at least 4 digits, preceded by "-" if
/// negative, as date() and datetime() show it.
fn append_year_acc(out: &mut StrAccum, Y: i32) {
    if Y < 0 {
        appendf_acc(out, "-%04d", &[Value::Integer(-i64::from(Y))]);
    } else {
        appendf_acc(out, "%04d", &[Value::Integer(i64::from(Y))]);
    }
}

/// `sqlite3_str_appendf(pRes, fmt, ...)` on an accumulator
fn appendf_acc(out: &mut StrAccum, fmt: &str, args: &[Value]) {
    str_vappendf(out, fmt.as_bytes(), args);
}

/// `strftime(FORMAT, TIMESTRING, MOD, MOD, ...)`
fn strftime_func(ctx: &mut DateCtx, argv: &[Value]) -> Value {
    if argv.is_empty() {
        return Value::Null;
    }
    let Some(z_fmt) = value_text(&argv[0], ctx.rt.text_encoding) else { return Value::Null };
    let z_fmt = cstr(&z_fmt).to_vec();
    let mut x = DateTime::default();
    if is_date(ctx, &argv[1..], &mut x) {
        return Value::Null;
    }
    // date.c:1544 `pRes = sqlite3_str_new(db)`: mxAlloc = aLimit[SQLITE_LIMIT_LENGTH]
    let mut p_res = StrAccum::str_new(Some(usize::try_from(ctx.rt.effective_length_limit()).unwrap_or(0)));
    let int = |v: i32| Value::Integer(i64::from(v));

    compute_jd(&mut x);
    compute_ymd_hms(&mut x);
    let mut i = 0usize;
    let mut j = 0usize;
    while i < z_fmt.len() {
        if z_fmt[i] != b'%' {
            i += 1;
            continue;
        }
        if j < i {
            p_res.append(&z_fmt[j..i]);
        }
        i += 1;
        j = i + 1;
        let cf = at(&z_fmt, i);
        match cf {
            b'd' | b'e' => appendf_acc(&mut p_res, if cf == b'd' { "%02d" } else { "%2d" }, &[int(x.D)]),
            b'f' => {
                // Fractional seconds. (Non-standard)
                let mut s = x.s;
                if s > 59.999 {
                    s = 59.999;
                }
                appendf_acc(&mut p_res, "%06.3f", &[Value::real(s)]);
            }
            b'F' => {
                append_year_acc(&mut p_res, x.Y);
                appendf_acc(&mut p_res, "-%02d-%02d", &[int(x.M), int(x.D)]);
            }
            b'G' | b'g' => {
                let mut y = x;
                // Move y so that it is the Thursday in the same week as x
                y.iJD += i64::from(3 - days_after_monday(&x)) * 86_400_000;
                y.validYMD = false;
                compute_ymd(&mut y);
                if cf == b'g' {
                    appendf_acc(&mut p_res, "%02d", &[int((if y.Y < 0 { -y.Y } else { y.Y }) % 100)]);
                } else {
                    append_year_acc(&mut p_res, y.Y);
                }
            }
            b'H' | b'k' => appendf_acc(&mut p_res, if cf == b'H' { "%02d" } else { "%2d" }, &[int(x.h)]),
            b'I' | b'l' => {
                let mut h = x.h;
                if h > 12 {
                    h -= 12;
                }
                if h == 0 {
                    h = 12;
                }
                appendf_acc(&mut p_res, if cf == b'I' { "%02d" } else { "%2d" }, &[int(h)]);
            }
            b'j' => {
                // Day of year. Jan01==1, Jan02==2, and so forth
                appendf_acc(&mut p_res, "%03d", &[int(days_after_jan01(&x) + 1)]);
            }
            b'J' => {
                // Julian day number. (Non-standard)
                appendf_acc(&mut p_res, "%.16g", &[Value::real(x.iJD as f64 / 86_400_000.0)]);
            }
            b'm' => appendf_acc(&mut p_res, "%02d", &[int(x.M)]),
            b'M' => appendf_acc(&mut p_res, "%02d", &[int(x.m)]),
            b'p' | b'P' => {
                if x.h >= 12 {
                    p_res.append(if cf == b'p' { b"PM" } else { b"pm" });
                } else {
                    p_res.append(if cf == b'p' { b"AM" } else { b"am" });
                }
            }
            b'R' => appendf_acc(&mut p_res, "%02d:%02d", &[int(x.h), int(x.m)]),
            b's' => {
                if x.useSubsec {
                    appendf_acc(&mut p_res, "%.3f", &[Value::real((x.iJD - 21_086_676 * 10_000_000) as f64 / 1000.0)]);
                } else {
                    let i_s = x.iJD / 1000 - 21_086_676 * 10_000;
                    appendf_acc(&mut p_res, "%lld", &[Value::Integer(i_s)]);
                }
            }
            b'S' => appendf_acc(&mut p_res, "%02d", &[int(x.s as i32)]),
            b'T' => appendf_acc(&mut p_res, "%02d:%02d:%02d", &[int(x.h), int(x.m), int(x.s as i32)]),
            b'u' | b'w' => {
                // Day of week. %u: 1 to 7, Monday==1, Sunday==7; %w: 0 to 6, Sunday==0
                let mut c = (days_after_sunday(&x) as u8).wrapping_add(b'0');
                if c == b'0' && cf == b'u' {
                    c = b'7';
                }
                p_res.append(&[c]);
            }
            b'U' => {
                // Week num. 00-53. First Sun of the year is week 01
                appendf_acc(&mut p_res, "%02d", &[int((days_after_jan01(&x) - days_after_sunday(&x) + 7) / 7)]);
            }
            b'V' => {
                // Week num. 01-53. First week with a Thur is week 01
                let mut y = x;
                // Adjust y so that is the Thursday in the same week as x
                y.iJD += i64::from(3 - days_after_monday(&x)) * 86_400_000;
                y.validYMD = false;
                compute_ymd(&mut y);
                appendf_acc(&mut p_res, "%02d", &[int(days_after_jan01(&y) / 7 + 1)]);
            }
            b'W' => {
                // Week num. 00-53. First Mon of the year is week 01
                appendf_acc(&mut p_res, "%02d", &[int((days_after_jan01(&x) - days_after_monday(&x) + 7) / 7)]);
            }
            b'Y' => append_year_acc(&mut p_res, x.Y),
            b'%' => p_res.append(b"%"),
            _ => return Value::Null,
        }
        i += 1;
    }
    if j < i {
        p_res.append(&z_fmt[j..i]);
    }
    // sqlite3_result_str(context, pRes, SQLITE_FINISH): accError TOOBIG is sqlite3_result_error_toobig()
    match p_res.finish() {
        Ok(b) => text(b),
        Err(e) => {
            if e == crate::printf::ACC_NOMEM {
                ctx.nomem = true;
            } else {
                ctx.toobig = true;
            }
            Value::Null
        }
    }
}

/// `timediff(DATE1, DATE2)`: the amount of time that must be added to DATE2 in order to
/// convert it into DATE1, as +YYYY-MM-DD HH:MM:SS.SSS.
fn timediff_func(ctx: &mut DateCtx, argv: &[Value]) -> Value {
    let mut d1 = DateTime::default();
    let mut d2 = DateTime::default();
    if is_date(ctx, &argv[..1], &mut d1) {
        return Value::Null;
    }
    if is_date(ctx, &argv[1..2], &mut d2) {
        return Value::Null;
    }
    compute_ymd_hms(&mut d1);
    compute_ymd_hms(&mut d2);
    let sign;
    let (mut Y, mut M);
    if d1.iJD >= d2.iJD {
        sign = '+';
        Y = d1.Y - d2.Y;
        if Y != 0 {
            d2.Y = d1.Y;
            d2.validJD = false;
            compute_jd(&mut d2);
        }
        M = d1.M - d2.M;
        if M < 0 {
            Y -= 1;
            M += 12;
        }
        if M != 0 {
            d2.M = d1.M;
            d2.validJD = false;
            compute_jd(&mut d2);
        }
        while d1.iJD < d2.iJD {
            M -= 1;
            if M < 0 {
                M = 11;
                Y -= 1;
            }
            d2.M -= 1;
            if d2.M < 1 {
                d2.M = 12;
                d2.Y -= 1;
            }
            d2.validJD = false;
            compute_jd(&mut d2);
        }
        d1.iJD -= d2.iJD;
        d1.iJD = d1.iJD.wrapping_add(1_486_995_408_i64 * 100_000);
    } else {
        // d1<d2
        sign = '-';
        Y = d2.Y - d1.Y;
        if Y != 0 {
            d2.Y = d1.Y;
            d2.validJD = false;
            compute_jd(&mut d2);
        }
        M = d2.M - d1.M;
        if M < 0 {
            Y -= 1;
            M += 12;
        }
        if M != 0 {
            d2.M = d1.M;
            d2.validJD = false;
            compute_jd(&mut d2);
        }
        while d1.iJD > d2.iJD {
            M -= 1;
            if M < 0 {
                M = 11;
                Y -= 1;
            }
            d2.M += 1;
            if d2.M > 12 {
                d2.M = 1;
                d2.Y += 1;
            }
            d2.validJD = false;
            compute_jd(&mut d2);
        }
        d1.iJD = d2.iJD - d1.iJD;
        d1.iJD = d1.iJD.wrapping_add(1_486_995_408_i64 * 100_000);
    }
    clear_ymd_hms_tz(&mut d1);
    compute_ymd_hms(&mut d1);
    let mut s_res = Vec::new();
    appendf(
        &mut s_res,
        "%c%04d-%02d-%02d %02d:%02d:%06.3f",
        &[
            Value::Text(sign.to_string()),
            Value::Integer(i64::from(Y)),
            Value::Integer(i64::from(M)),
            Value::Integer(i64::from(d1.D - 1)),
            Value::Integer(i64::from(d1.h)),
            Value::Integer(i64::from(d1.m)),
            Value::real(d1.s),
        ],
    );
    text(s_res)
}

/// True for the names `sqlite3RegisterDateTimeFunctions()` registers.
pub fn is_date_function(upper_name: &str) -> bool {
    matches!(
        upper_name,
        "JULIANDAY"
            | "UNIXEPOCH"
            | "DATE"
            | "TIME"
            | "DATETIME"
            | "STRFTIME"
            | "TIMEDIFF"
            | "CURRENT_TIME"
            | "CURRENT_TIMESTAMP"
            | "CURRENT_DATE"
    )
}

/// Calls the date function `upper_name` (see [`is_date_function`]). `pure_location` is set
/// when the call is an `OP_PureFunc` ("a CHECK constraint", "a generated column", "an
/// index").
pub fn call_date_function(
    upper_name: &str,
    argv: &[Value],
    rt: &VmRuntimeContext,
    pure_location: Option<&str>,
) -> Result<Value> {
    let lower = upper_name.to_ascii_lowercase();
    let mut ctx = DateCtx::new(rt, &lower, pure_location);
    let v = match upper_name {
        "JULIANDAY" => julianday_func(&mut ctx, argv),
        "UNIXEPOCH" => unixepoch_func(&mut ctx, argv),
        "DATE" => date_func(&mut ctx, argv),
        "TIME" => time_func(&mut ctx, argv),
        "DATETIME" => datetime_func(&mut ctx, argv),
        "STRFTIME" => strftime_func(&mut ctx, argv),
        "TIMEDIFF" if argv.len() == 2 => timediff_func(&mut ctx, argv),
        // ctimeFunc(), cdateFunc(), ctimestampFunc(): time('now'), date('now'), datetime('now')
        "CURRENT_TIME" => time_func(&mut ctx, &[]),
        "CURRENT_DATE" => date_func(&mut ctx, &[]),
        "CURRENT_TIMESTAMP" => datetime_func(&mut ctx, &[]),
        _ => Value::Null,
    };
    ctx.finish(v)
}
